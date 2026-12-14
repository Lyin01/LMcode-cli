import { APIEmptyResponseError, APITimeoutError } from './errors';
import {
  isContentPart,
  isToolCall,
  isToolCallPart,
  mergeInPlace,
  type Message,
  type StreamedMessagePart,
  type ToolCall,
} from './message';
import type { ChatProvider, FinishReason, GenerateOptions, StreamedMessage } from './provider';
import type { Tool } from './tool';
import type { TokenUsage } from './usage';

/** Snapshot of a ToolCall excluding the internal `_streamIndex` routing field. */
type StoredToolCall = Omit<ToolCall, '_streamIndex'>;

/**
 * The result of a single {@link generate} call.
 *
 * Contains the fully-assembled assistant {@link message}, an optional
 * provider-assigned {@link id}, and token {@link usage} statistics.
 */
export interface GenerateResult {
  /** Provider-assigned response identifier, or `null` if unavailable. */
  readonly id: string | null;
  /** The fully-assembled assistant message with merged content parts and tool calls. */
  readonly message: Message;
  /** Token usage for this generation, or `null` if not reported. */
  readonly usage: TokenUsage | null;
  /**
   * Normalized finish reason reported by the provider, or `null` if no
   * finish_reason was emitted (for example, the stream was interrupted
   * before the final event).
   */
  readonly finishReason: FinishReason | null;
  /**
   * Raw provider-specific finish_reason string preserved verbatim.
   * `null` if the provider did not emit one.
   */
  readonly rawFinishReason: string | null;
}

export interface GenerateCallbacks {
  onMessagePart?: (part: StreamedMessagePart) => void | Promise<void>;
  /**
   * Fires once per fully-assembled tool call after the stream drains, in the
   * order tool calls appear in the final assistant message.
   *
   * Tool calls are deliberately deferred until after the stream completes:
   * parallel-tool-call streams may interleave argument deltas across calls
   * (e.g. tc0-header → tc1-header → tc0-args → tc1-args), so firing mid-stream
   * would dispatch a tool with half-parsed arguments and trigger toolParseError.
   */
  onToolCall?: (toolCall: ToolCall) => void | Promise<void>;
}

/**
 * Generate one assistant message by streaming from the given provider.
 *
 * Parts of the message are streamed and merged: consecutive compatible parts
 * (e.g. TextPart + TextPart, ToolCall + ToolCallPart) are merged in-place so
 * the returned message always contains fully-assembled parts.
 *
 * **Tool call completion** is inferred from merge boundaries (a non-merging
 * next part flushes the pending tool call into `message.toolCalls`) and from
 * stream end. Provider adapters translate native "done" signals into this
 * unified form; the generate loop never sees a separate done event.
 *
 * @param provider - The chat provider to generate from.
 * @param systemPrompt - System-level instruction prepended to the request.
 * @param tools - Tool definitions the model may invoke.
 * @param history - The conversation history sent as context.
 * @param callbacks - Optional streaming callbacks.
 * @param options - Optional per-call settings (e.g. an {@link AbortSignal}).
 *
 * @throws {DOMException} with name `"AbortError"` when `options.signal` is
 *   aborted before or during streaming.
 * @throws {APIEmptyResponseError} when the response contains no content and
 *   no tool calls. Think-only responses are returned (not thrown) so the
 *   caller can continue the turn instead of discarding the reasoning.
 */
export async function generate(
  provider: ChatProvider,
  systemPrompt: string,
  tools: Tool[],
  history: Message[],
  callbacks?: GenerateCallbacks,
  options?: GenerateOptions,
): Promise<GenerateResult> {
  const message: Message = { role: 'assistant', content: [], toolCalls: [] };
  let pendingPart: StreamedMessagePart | null = null;

  // Map from provider streaming index (e.g. OpenAI Chat `index`, Responses
  // `item_id`) to the position inside `message.toolCalls`. Used to route
  // interleaved argument deltas from parallel tool calls to the correct call.
  const toolCallIndexMap = new Map<number | string, number>();

  // Pre-flight abort check: if the caller's signal is already aborted, we
  // must not issue the provider request at all. Providers that do not
  // themselves honor `signal` would otherwise emit a network call that the
  // caller has explicitly cancelled.
  const callerSignal = options?.signal;
  if (callerSignal?.aborted) {
    throwAbortError();
  }

  const idleTimeoutMs = normalizeTimeoutMs(options?.streamIdleTimeoutMs);
  const firstChunkTimeoutMs =
    options?.firstChunkTimeoutMs === undefined
      ? idleTimeoutMs
      : normalizeTimeoutMs(options.firstChunkTimeoutMs);
  const hasWatchdog = firstChunkTimeoutMs !== undefined || idleTimeoutMs !== undefined;
  const watchdogController = hasWatchdog ? new AbortController() : undefined;
  const providerSignal =
    watchdogController === undefined
      ? callerSignal
      : callerSignal !== undefined
        ? AbortSignal.any([callerSignal, watchdogController.signal])
        : watchdogController.signal;
  const providerOptions: GenerateOptions | undefined =
    providerSignal !== callerSignal
      ? { ...options, signal: providerSignal }
      : options;

  let timedOutError: APITimeoutError | undefined;
  const awaitWithWatchdog = <T>(
    operation: Promise<T>,
    timeoutMs: number | undefined,
    phase: 'first-chunk' | 'stream-idle',
  ): Promise<T> => {
    if (timeoutMs === undefined) return operation;
    let timer: NodeJS.Timeout | undefined;
    const timeoutPromise = new Promise<never>((_resolve, reject) => {
      timer = setTimeout(() => {
        const detail =
          phase === 'first-chunk'
            ? `Timed out waiting for first chunk after ${String(timeoutMs)}ms`
            : `Stream stalled with no chunk received for ${String(timeoutMs)}ms`;
        const err = new APITimeoutError(
          `${detail} (provider: ${provider.name}, model: ${provider.modelName})`,
        );
        timedOutError = err;
        watchdogController?.abort(err);
        reject(err);
      }, timeoutMs);
      timer.unref();
    });
    // Suppress late rejections from the underlying provider call once the
    // watchdog has already settled this race with APITimeoutError.
    void operation.catch(() => {});
    return Promise.race([operation, timeoutPromise]).finally(() => {
      if (timer !== undefined) clearTimeout(timer);
    });
  };

  options?.onRequestStart?.();
  const requestStartedAt = Date.now();
  let stream: StreamedMessage;
  try {
    stream = await awaitWithWatchdog(
      provider.generate(systemPrompt, tools, history, providerOptions),
      firstChunkTimeoutMs,
      'first-chunk',
    );
  } catch (error) {
    if (callerSignal?.aborted) throwAbortError();
    if (timedOutError !== undefined) throw timedOutError;
    throw error;
  }

  // Post-await abort check: `provider.generate()` may have resolved before
  // noticing a mid-flight abort. Reject immediately rather than draining
  // the stream.
  await throwIfAborted(callerSignal, stream);

  const iterator = stream[Symbol.asyncIterator]();
  let receivedAnyPart = false;
  try {
    while (true) {
      let step: IteratorResult<StreamedMessagePart>;
      if (!hasWatchdog) {
        step = await iterator.next();
      } else {
        const stepTimeoutMs = receivedAnyPart
          ? idleTimeoutMs
          : firstChunkTimeoutMs !== undefined
            ? Math.max(1, firstChunkTimeoutMs - (Date.now() - requestStartedAt))
            : undefined;
        step = await awaitWithWatchdog(
          iterator.next(),
          stepTimeoutMs,
          receivedAnyPart ? 'stream-idle' : 'first-chunk',
        );
      }
      if (step.done === true) break;
      receivedAnyPart = true;
      const part = step.value;

      await throwIfAborted(callerSignal, stream, iterator);

      // Notify raw part callback (deep copy to avoid aliasing mutations).
      if (callbacks?.onMessagePart !== undefined) {
        await callbacks.onMessagePart(deepCopyPart(part));
        await throwIfAborted(callerSignal, stream, iterator);
      }

      // Index-based routing for parallel tool call argument deltas.
      // When a ToolCallPart arrives with an index referring to a tool call
      // that is NOT the currently-pending one, append it directly to the
      // correct ToolCall in message.toolCalls instead of relying on sequential
      // merging. This prevents argument cross-contamination across parallel calls.
      if (
        isToolCallPart(part) &&
        part.index !== undefined &&
        !isPendingToolCallAtIndex(pendingPart, part.index)
      ) {
        const arrayIdx = toolCallIndexMap.get(part.index);
        if (arrayIdx !== undefined) {
          const target = message.toolCalls[arrayIdx];
          if (target !== undefined && part.argumentsPart !== null) {
            target.arguments =
              target.arguments === null
                ? part.argumentsPart
                : target.arguments + part.argumentsPart;
          }
          continue;
        }
        // Unknown index (e.g. server_tool_use delta whose block was ignored):
        // drop instead of falling through and corrupting an unrelated ToolCall.
        continue;
      }

      if (pendingPart === null) {
        pendingPart = part;
      } else if (!mergeInPlace(pendingPart, part)) {
        // Could not merge — flush the pending part and start a new one.
        // For parallel tool calls this happens when a new ToolCall header arrives
        // while a previous ToolCall is still pending; the flush finalizes the
        // previous tool call into `message.toolCalls`.
        flushPart(message, pendingPart, toolCallIndexMap);
        pendingPart = part;
      }
    }
  } catch (error) {
    if (callerSignal?.aborted) {
      await cancelStream(stream, iterator, false);
      throwAbortError();
    }
    if (timedOutError !== undefined) {
      await cancelStream(stream, iterator, true);
      throw timedOutError;
    }
    throw error;
  }

  await throwIfAborted(callerSignal, stream, iterator);
  options?.onStreamEnd?.();

  // Flush the last pending part.
  if (pendingPart !== null) {
    flushPart(message, pendingPart, toolCallIndexMap);
  }
  // Stamp origin provider on encrypted reasoning parts so cross-provider
  // switches (e.g. OpenAI Responses -> Anthropic) can safely skip foreign
  // encrypted payloads without emitting unsigned thinking blocks.
  for (const part of message.content) {
    if (part.type === 'think' && part.encrypted !== undefined && part.provider === undefined) {
      part.provider = provider.name;
    }
  }
  const hasMeaningfulContent = message.content.some((part) => {
    if (part.type === 'text') return part.text.length > 0;
    if (part.type === 'think') return part.think.length > 0 || part.encrypted !== undefined;
    return true;
  });
  if (!hasMeaningfulContent && message.toolCalls.length === 0) {
    throw new APIEmptyResponseError(
      `The API returned an empty response (no content, no tool calls). Provider: ${provider.name}, model: ${provider.modelName}`,
    );
  }

  // Fire onToolCall for every fully-assembled tool call, in final order.
  if (callbacks?.onToolCall !== undefined) {
    for (const toolCall of message.toolCalls) {
      await throwIfAborted(callerSignal, stream, iterator);
      await callbacks.onToolCall(toolCall);
    }
  }

  return {
    id: stream.id,
    message,
    usage: stream.usage,
    finishReason: stream.finishReason,
    rawFinishReason: stream.rawFinishReason,
  };
}

type CancelableStream = StreamedMessage & {
  cancel?: () => unknown;
  return?: () => unknown;
};

/**
 * True when the assembled assistant message has reasoning but no user-visible
 * text and no tool calls. Typical of a truncated reasoning stream: the model
 * spent the output budget thinking and never emitted an answer.
 */
export function isThinkOnlyAssistantMessage(message: Message): boolean {
  const hasThink = message.content.some((p) => p.type === 'think');
  const hasText = message.content.some((p) => p.type === 'text' && p.text.trim().length > 0);
  return hasThink && !hasText && message.toolCalls.length === 0;
}

function normalizeTimeoutMs(value: number | undefined): number | undefined {
  if (typeof value !== 'number' || !Number.isFinite(value) || value <= 0) {
    return undefined;
  }
  return value;
}

function throwAbortError(): never {
  throw new DOMException('The operation was aborted.', 'AbortError');
}

async function cancelStream(
  stream: StreamedMessage,
  iterator?: AsyncIterator<StreamedMessagePart>,
  detachIterator = false,
): Promise<void> {
  const cancelable = stream as CancelableStream;

  try {
    await cancelable.cancel?.();
  } catch {}

  if (!detachIterator) {
    try {
      await cancelable.return?.();
    } catch {}
  } else {
    try {
      void Promise.resolve(cancelable.return?.()).catch(() => {});
    } catch {}
  }

  if (iterator !== undefined && (iterator as unknown) !== (stream as unknown)) {
    if (detachIterator) {
      // On a stream stall timeout, `iterator.next()` is still pending inside
      // the generator; awaiting `iterator.return()` would queue behind the
      // stuck `next()` and hang forever. Trigger best-effort cleanup without
      // blocking the timeout error from reaching the retry layer.
      try {
        void Promise.resolve(iterator.return?.()).catch(() => {});
      } catch {}
    } else {
      try {
        await iterator.return?.();
      } catch {}
    }
  }
}

async function throwIfAborted(
  signal?: AbortSignal,
  stream?: StreamedMessage,
  iterator?: AsyncIterator<StreamedMessagePart>,
): Promise<void> {
  if (!signal?.aborted) {
    return;
  }

  if (stream !== undefined) {
    await cancelStream(stream, iterator);
  }

  throwAbortError();
}

/** True when `pending` is a ToolCall whose _streamIndex equals `index`. */
function isPendingToolCallAtIndex(
  pending: StreamedMessagePart | null,
  index: number | string,
): pending is ToolCall {
  return pending !== null && isToolCall(pending) && pending._streamIndex === index;
}

/**
 * Append a fully-merged part to the message.
 *
 * - ContentPart -> message.content
 * - ToolCall    -> message.toolCalls (the `_streamIndex` routing key is
 *                  registered in the map and stripped before storage).
 * - ToolCallPart -> ignored (orphaned delta without a matching pending call)
 */
function flushPart(
  message: Message,
  part: StreamedMessagePart,
  toolCallIndexMap: Map<number | string, number>,
): void {
  if (isContentPart(part)) {
    message.content.push(part);
    return;
  }
  if (isToolCall(part)) {
    const streamIndex = part._streamIndex;
    const stored: StoredToolCall = {
      type: 'function',
      id: part.id,
      name: part.name,
      arguments: part.arguments,
      extras: part.extras,
    };
    const ordinal = message.toolCalls.length;
    message.toolCalls.push(stored as ToolCall);
    if (streamIndex !== undefined) {
      toolCallIndexMap.set(streamIndex, ordinal);
    }
  }
  // ToolCallPart: orphaned delta — silently ignore.
}

/**
 * Produce a shallow-ish copy of a StreamedMessagePart.
 *
 * This is intentionally minimal: we only need isolation for the mutable
 * string fields that `mergeInPlace` mutates (text, think, arguments).
 */
function deepCopyPart(part: StreamedMessagePart): StreamedMessagePart {
  return structuredClone(part);
}
