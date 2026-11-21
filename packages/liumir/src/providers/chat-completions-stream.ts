import type { StreamedMessagePart, ToolCall } from '#/message';

export interface ChatCompletionStreamToolFunctionDelta {
  readonly name?: string;
  readonly arguments?: string;
}

export interface ChatCompletionStreamToolCallDelta {
  readonly index?: number | string;
  readonly id?: string;
  readonly function?: ChatCompletionStreamToolFunctionDelta | null;
}

export interface BufferedChatCompletionToolCall {
  id?: string;
  arguments: string;
  emitted: boolean;
  /** Active routed index for subsequent deltas (changes if a gateway reuses `index` for a new `id`). */
  activeStreamIndex?: number | string;
  /** Counter for disambiguating gateways that reuse the same `index` across distinct parallel tool calls. */
  duplicateSeq?: number;
}

function nonEmptyId(id: string | undefined): string | undefined {
  return typeof id === 'string' && id.length > 0 ? id : undefined;
}

/**
 * Convert an OpenAI Chat Completions-style streamed tool-call delta into the
 * normalized liumir stream part protocol.
 *
 * OpenAI-compatible providers may emit argument chunks before the function name
 * for a stream index, split `{ index, id }` headers from `function`, emit empty
 * `id: ""` on continuation chunks, or reuse `index: 0` with a new `id` + `name`
 * for parallel calls. All four quirks are normalized here so the shared generate
 * loop receives clean, non-colliding `ToolCall` / `tool_call_part` streams.
 */
export function convertChatCompletionStreamToolCall(
  toolCall: ChatCompletionStreamToolCallDelta,
  bufferedByIndex: Map<number | string, BufferedChatCompletionToolCall>,
): StreamedMessagePart[] {
  const streamIndex = toolCall.index;
  const incomingId = nonEmptyId(toolCall.id);

  // Record a split `{ index, id }` header even before `function` arrives.
  if (toolCall.function === undefined || toolCall.function === null) {
    if (streamIndex !== undefined && incomingId !== undefined) {
      const buffered = bufferedByIndex.get(streamIndex) ?? { arguments: '', emitted: false };
      if (!buffered.emitted) {
        buffered.id = incomingId;
        bufferedByIndex.set(streamIndex, buffered);
      }
    }
    return [];
  }

  const functionName = toolCall.function.name;
  const functionArguments = toolCall.function.arguments;
  const hasConcreteName = typeof functionName === 'string' && functionName.length > 0;
  const hasArguments = typeof functionArguments === 'string' && functionArguments.length > 0;

  if (streamIndex === undefined) {
    if (hasConcreteName) {
      return [
        {
          type: 'function',
          id: incomingId ?? crypto.randomUUID(),
          name: functionName,
          arguments: functionArguments ?? null,
        } satisfies ToolCall,
      ];
    }

    if (hasArguments) {
      return [
        { type: 'tool_call_part', argumentsPart: functionArguments } satisfies StreamedMessagePart,
      ];
    }

    return [];
  }

  const buffered = bufferedByIndex.get(streamIndex) ?? { arguments: '', emitted: false };

  // Some gateways (e.g. Gemini OpenAI-compat) emit multiple parallel tool calls
  // sharing `index: 0` with distinct non-empty `id`s and function names.
  if (
    buffered.emitted &&
    incomingId !== undefined &&
    incomingId !== buffered.id &&
    hasConcreteName
  ) {
    const seq = (buffered.duplicateSeq ?? 0) + 1;
    const syntheticIndex = `${String(streamIndex)}#${String(seq)}`;
    buffered.duplicateSeq = seq;
    buffered.id = incomingId;
    buffered.activeStreamIndex = syntheticIndex;
    bufferedByIndex.set(streamIndex, buffered);

    return [
      {
        type: 'function',
        id: incomingId,
        name: functionName,
        arguments: functionArguments ?? null,
        _streamIndex: syntheticIndex,
      } satisfies ToolCall,
    ];
  }

  if (incomingId !== undefined && !buffered.emitted) {
    buffered.id = incomingId;
  }

  if (!buffered.emitted) {
    if (!hasConcreteName) {
      if (hasArguments) {
        buffered.arguments += functionArguments;
      }
      bufferedByIndex.set(streamIndex, buffered);
      return [];
    }

    buffered.emitted = true;
    const resolvedId = buffered.id ?? incomingId ?? crypto.randomUUID();
    buffered.id = resolvedId;
    buffered.activeStreamIndex = streamIndex;
    const initialArguments =
      buffered.arguments.length > 0
        ? buffered.arguments + (functionArguments ?? '')
        : (functionArguments ?? null);
    buffered.arguments = '';
    bufferedByIndex.set(streamIndex, buffered);

    const toolCallHeader: ToolCall = {
      type: 'function',
      id: resolvedId,
      name: functionName,
      arguments: initialArguments,
      _streamIndex: streamIndex,
    };
    return [toolCallHeader];
  }

  if (!hasArguments) {
    return [];
  }

  const part: StreamedMessagePart & { index: number | string } = {
    type: 'tool_call_part',
    argumentsPart: functionArguments,
    index: buffered.activeStreamIndex ?? streamIndex,
  };
  return [part];
}
