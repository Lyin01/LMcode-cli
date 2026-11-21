import {
  APIConnectionError,
  APITimeoutError,
  ChatProviderError,
  classifyTransportError,
  isContextOverflowErrorCode,
  normalizeAPIStatusError,
  parseRetryAfterMs,
} from '#/errors';
import { extractText } from '#/message';
import type { ContentPart, Message } from '#/message';
import type { FinishReason, ThinkingEffort } from '#/provider';
import type { Tool } from '#/tool';
import type { TokenUsage } from '#/usage';
import {
  APIConnectionError as OpenAIConnectionError,
  APIConnectionTimeoutError as OpenAITimeoutError,
  APIError as OpenAIAPIError,
  OpenAIError,
} from 'openai';
export interface OpenAIContentPart {
  type: string;
  text?: string | undefined;
  image_url?: { url: string; id?: string | null } | undefined;
  audio_url?: { url: string; id?: string | null } | undefined;
  video_url?: { url: string; id?: string | null } | undefined;
}

/**
 * Convert a liumir `ContentPart` to OpenAI-compatible content part.
 * Returns `null` for think parts (handled separately as reasoning_content).
 */
export function convertContentPart(part: ContentPart): OpenAIContentPart | null {
  switch (part.type) {
    case 'text':
      return { type: 'text', text: part.text };
    case 'think':
      // Think parts are handled separately as reasoning_content — skip them here.
      return null;
    case 'image_url':
      return {
        type: 'image_url',
        image_url:
          part.imageUrl.id === undefined
            ? { url: part.imageUrl.url }
            : { url: part.imageUrl.url, id: part.imageUrl.id },
      };
    case 'audio_url':
      return {
        type: 'audio_url',
        audio_url:
          part.audioUrl.id === undefined
            ? { url: part.audioUrl.url }
            : { url: part.audioUrl.url, id: part.audioUrl.id },
      };
    case 'video_url':
      return {
        type: 'video_url',
        video_url:
          part.videoUrl.id === undefined
            ? { url: part.videoUrl.url }
            : { url: part.videoUrl.url, id: part.videoUrl.id },
      };
    default:
      throw new Error(`Unknown content part type: ${(part as ContentPart).type}`);
  }
}
export interface OpenAIToolParam {
  type: string;
  function: {
    name: string;
    description?: string;
    parameters?: Record<string, unknown>;
  };
}

/**
 * Convert a liumir `Tool` to OpenAI tool format.
 */
export function toolToOpenAI(tool: Tool): OpenAIToolParam {
  return {
    type: 'function',
    function: {
      name: tool.name,
      description: tool.description,
      parameters: tool.parameters,
    },
  };
}
// `terminated` is the undici signature for an SSE/HTTP body stream that is
// dropped mid-flight (common with Node's native fetch on long reasoning
// streams). It surfaces as a raw `TypeError: terminated`, so it must be
// recognized here as a transport-layer connection failure.
const NETWORK_RE = /network|connection|connect|disconnect|terminated/i;
const TIMEOUT_RE = /timed?\s*out|timeout|deadline/i;

function classifyBaseApiError(message: string): ChatProviderError {
  if (TIMEOUT_RE.test(message)) {
    return new APITimeoutError(message);
  }
  if (NETWORK_RE.test(message)) {
    return new APIConnectionError(message);
  }
  return new ChatProviderError(`Error: ${message}`);
}

// Statuses outside the HTTP error range are never treated as a status hint:
// an error body or message carrying such a number means something else
// (e.g. a token count).
const STATUS_HINT_MIN = 400;
const STATUS_HINT_MAX = 599;

// Error-body fields gateways commonly use to report the HTTP status.
const STATUS_HINT_BODY_KEYS = [
  'status',
  'status_code',
  'statusCode',
  'http_status',
  'httpStatus',
] as const;

// Explicit HTTP status in an error message: `[500]`, `HTTP 503`,
// `status code 502`, `error code 504`.
const STATUS_HINT_MESSAGE_RE =
  /\[(\d{3})\]|\bHTTP[\s/]?(\d{3})\b|\bstatus(?:\s*code)?[\s:=]+(\d{3})\b|\berror\s*code[\s:=]+(\d{3})\b/i;

function toStatusHint(value: unknown): number | undefined {
  let parsed: number | undefined;
  if (typeof value === 'number') {
    parsed = value;
  } else if (typeof value === 'string' && /^\d{3}$/.test(value.trim())) {
    parsed = Number(value.trim());
  }
  if (parsed === undefined || !Number.isInteger(parsed)) return undefined;
  return parsed >= STATUS_HINT_MIN && parsed <= STATUS_HINT_MAX ? parsed : undefined;
}

function statusHintFromBody(body: unknown): number | undefined {
  if (typeof body !== 'object' || body === null) return undefined;
  const record = body as Record<string, unknown>;
  for (const key of STATUS_HINT_BODY_KEYS) {
    const status = toStatusHint(record[key]);
    if (status !== undefined) return status;
  }
  const numericCode = toStatusHint(record['code']);
  if (numericCode !== undefined) return numericCode;
  // Map explicit OpenAI/gateway string error `code` values emitted on
  // mid-stream SSE errors (status === undefined), without inventing a status
  // from generic `type: 'server_error'` bodies.
  const nested =
    typeof record['error'] === 'object' && record['error'] !== null
      ? (record['error'] as Record<string, unknown>)
      : record;
  const rawCode = nested['code'];
  if (typeof rawCode === 'string') {
    const lowered = rawCode.toLowerCase();
    if (lowered === 'rate_limit_exceeded' || lowered === 'rate_limit_error') return 429;
    if (
      lowered === 'service_unavailable' ||
      lowered === 'overloaded' ||
      lowered === 'overloaded_error' ||
      lowered === 'slow_down'
    ) {
      return 503;
    }
    if (isContextOverflowErrorCode(lowered)) return 400;
  }
  return undefined;
}

function statusHintFromMessage(message: string): number | undefined {
  const match = STATUS_HINT_MESSAGE_RE.exec(message);
  if (match === null) return undefined;
  return toStatusHint(match[1] ?? match[2] ?? match[3] ?? match[4]);
}

/**
 * Convert an OpenAI SDK error (or raw Error) to a liumir `ChatProviderError`.
 */
export function convertOpenAIError(error: unknown): ChatProviderError {
  if (error instanceof ChatProviderError) {
    return error;
  }
  // v6: APIConnectionTimeoutError extends APIConnectionError, check timeout first
  if (error instanceof OpenAITimeoutError) {
    return new APITimeoutError(error.message);
  }
  if (error instanceof OpenAIConnectionError) {
    return new APIConnectionError(error.message);
  }
  // APIError with a status code => status error
  if (error instanceof OpenAIAPIError && typeof error.status === 'number') {
    const reqId = error.requestID ?? null;
    const retryAfterMs = parseRetryAfterMs(error.headers);
    return normalizeAPIStatusError(error.status, error.message, reqId, { retryAfterMs });
  }
  // APIError without a numeric status but carrying an explicit status hint
  // => status error. SSE error events land here: the SDK wraps the error
  // body (e.g. `Streaming response failed: [500] ...` or `{ code: 'rate_limit_exceeded' }`)
  // without a status, so transient upstream crashes would otherwise be non-retryable.
  if (error instanceof OpenAIAPIError) {
    const hintedStatus = statusHintFromBody(error.error) ?? statusHintFromMessage(error.message);
    if (hintedStatus !== undefined) {
      const reqId = error.requestID ?? null;
      const retryAfterMs = parseRetryAfterMs(error.headers);
      return normalizeAPIStatusError(hintedStatus, error.message, reqId, { retryAfterMs });
    }
  }
  // Base APIError with no status and no body => transport-layer failure.
  // When the error has a body (e.g. SSE error events from the server),
  // skip the heuristic to avoid misclassifying server-side errors.
  if (
    error instanceof OpenAIAPIError &&
    error.constructor === OpenAIAPIError &&
    error.error === undefined
  ) {
    return classifyTransportError(error) ?? classifyBaseApiError(error.message);
  }
  if (error instanceof OpenAIError) {
    return new ChatProviderError(`Error: ${error.message}`);
  }
  // Raw, non-SDK errors (e.g. undici's `TypeError: terminated`, `ECONNRESET`,
  // `BodyTimeoutError`, `TypeError: fetch failed` with `cause`) never get
  // wrapped by the OpenAI SDK during stream iteration.
  if (error instanceof Error) {
    return classifyTransportError(error) ?? classifyBaseApiError(error.message);
  }
  return new ChatProviderError(`Error: ${String(error)}`);
}
/** Shape of a function-type tool call (subset used by the guard). */
export interface FunctionToolCallShape {
  type: 'function';
  id: string;
  function: { name: string; arguments: string | null };
}

/**
 * Type guard: narrow a tool call union to the function-type variant.
 * Works with OpenAI SDK's `ChatCompletionMessageToolCall` as well as
 * any object carrying `{ type: string }`.
 */
export function isFunctionToolCall<T extends { type: string }>(
  tc: T,
): tc is T & FunctionToolCallShape {
  return tc.type === 'function';
}
/**
 * Map liumir `ThinkingEffort` to OpenAI `reasoning_effort` string.
 */
export function thinkingEffortToReasoningEffort(effort: ThinkingEffort): string | undefined {
  switch (effort) {
    case 'off':
      return undefined;
    case 'low':
      return 'low';
    case 'medium':
      return 'medium';
    case 'high':
      return 'high';
    case 'xhigh':
    case 'max':
      return 'xhigh';
    default:
      throw new Error(`Unknown thinking effort: ${String(effort)}`);
  }
}

/** True when `model` is a GLM / ChatGLM family id, including routed names. */
export function isGlmModel(model: string | undefined): boolean {
  return /(?:^|[/_.-])glm/i.test(String(model ?? ''));
}

/** True when `model` is GLM-5.x (forced-thinking tiers such as 5.3 / FLASH). */
export function isGlm5Model(model: string | undefined): boolean {
  return /(?:^|[/_.-])glm-?5/i.test(String(model ?? ''));
}

/** True when `model` is a MiMo (Xiaomi) family id, including routed names. */
export function isMimoModel(model: string | undefined): boolean {
  return /(?:^|[/_.-])mimo/i.test(String(model ?? ''));
}

/**
 * Map liumir `ThinkingEffort` to an OpenAI-compatible `reasoning_effort` string,
 * adjusted for the gateway serving `model` at `baseUrl`.
 *
 * - GLM models served via OpenAI-compatible gateways (e.g. opencode-go) only
 *   accept `low`/`high`/`max`; `xhigh`/`medium` are rejected upstream with
 *   error 1210, so they are remapped before sending.
 * - GLM-5.3 / FLASH treat omitted `reasoning_effort` as `max` and will spend
 *   the whole completion budget on thinking. `medium` therefore maps to `low`
 *   (light reasoning) rather than `high` (enhanced), so the desktop default
 *   does not exhaust the output window before a tool call or answer.
 * - MiMo models served via OpenAI-compatible gateways (e.g. opencode-go) only
 *   accept `low`/`medium`/`high`; `xhigh`/`max` are rejected upstream with
 *   HTTP 400 "Invalid request parameters", so they fold onto `high`.
 * - Custom gateways (any host other than api.openai.com) may accept `max`
 *   natively, so it is passed through instead of folding onto the official
 *   OpenAI `xhigh` ceiling.
 */
export function gatewayAwareReasoningEffort(
  effort: ThinkingEffort,
  model: string | undefined,
  baseUrl: string | undefined,
): string | undefined {
  const mapped = thinkingEffortToReasoningEffort(effort);
  if (mapped === undefined) return mapped;
  if (isGlmModel(model)) {
    if (mapped === 'xhigh') return 'max';
    if (mapped === 'medium') return 'low';
    return mapped;
  }
  if (isMimoModel(model)) {
    if (mapped === 'xhigh') return 'high';
    return mapped;
  }
  if (effort === 'max') {
    // An unset baseUrl only happens in direct unit usage (provider
    // constructors default to api.openai.com); keep the official ceiling
    // there. A provided-but-unparseable URL is treated as a custom gateway.
    if (baseUrl === undefined) return mapped;
    let host = '';
    try {
      host = new URL(baseUrl).hostname;
    } catch {
      host = '';
    }
    if (!/(^|\.)api\.openai\.com$/i.test(host)) return 'max';
  }
  return mapped;
}

/**
 * Map OpenAI `reasoning_effort` string back to liumir `ThinkingEffort`.
 */
export function reasoningEffortToThinkingEffort(
  reasoning: string | undefined,
): ThinkingEffort | null {
  if (reasoning === undefined || reasoning === null) {
    return null;
  }
  switch (reasoning) {
    case 'low':
    case 'minimal':
      return 'low';
    case 'medium':
      return 'medium';
    case 'high':
      return 'high';
    case 'xhigh':
      return 'xhigh';
    case 'max':
      return 'max';
    case 'none':
      return 'off';
    default:
      return 'off';
  }
}
/**
 * Extract `TokenUsage` from an OpenAI-compatible usage object.
 */
export function extractUsage(usage: unknown): TokenUsage | null {
  if (usage === null || usage === undefined || typeof usage !== 'object') {
    return null;
  }
  const u = usage as Record<string, unknown>;
  const hasPrompt = typeof u['prompt_tokens'] === 'number' && Number.isFinite(u['prompt_tokens']);
  const hasCompletion =
    typeof u['completion_tokens'] === 'number' && Number.isFinite(u['completion_tokens']);
  if (!hasPrompt && !hasCompletion) {
    return null;
  }
  const promptTokens = hasPrompt ? (u['prompt_tokens'] as number) : 0;
  const completionTokens = hasCompletion ? (u['completion_tokens'] as number) : 0;

  let cached = 0;
  // LmcodeCli proprietary: top-level cached_tokens
  if (typeof u['cached_tokens'] === 'number') {
    cached = u['cached_tokens'];
  } else if (
    typeof u['prompt_tokens_details'] === 'object' &&
    u['prompt_tokens_details'] !== null
  ) {
    const details = u['prompt_tokens_details'] as Record<string, unknown>;
    if (typeof details['cached_tokens'] === 'number') {
      cached = details['cached_tokens'];
    }
  }

  return {
    inputOther: Math.max(0, promptTokens - cached),
    output: completionTokens,
    inputCacheRead: cached,
    inputCacheCreation: 0,
  };
}
/**
 * Normalize an OpenAI Chat Completions–style `finish_reason` string to the
 * unified {@link FinishReason} enum.
 *
 * Used by both the LMcode and OpenAI Legacy adapters because they share the
 * Chat Completions wire format. Returns `{ finishReason: null,
 * rawFinishReason: null }` when the upstream value is missing or `null` so
 * callers can treat "no signal" uniformly.
 *
 * Mapping:
 * - `'stop'` → `'completed'`
 * - `'tool_calls'` → `'tool_calls'`
 * - `'function_call'` → `'tool_calls'` (legacy alias)
 * - `'length'` → `'truncated'`
 * - `'content_filter'` → `'filtered'`
 * - any other non-null string → `'other'`
 */
export function normalizeOpenAIFinishReason(raw: string | null | undefined): {
  finishReason: FinishReason | null;
  rawFinishReason: string | null;
} {
  if (raw === null || raw === undefined) {
    return { finishReason: null, rawFinishReason: null };
  }
  switch (raw) {
    case 'stop':
      return { finishReason: 'completed', rawFinishReason: raw };
    case 'tool_calls':
    case 'function_call':
      return { finishReason: 'tool_calls', rawFinishReason: raw };
    case 'length':
      return { finishReason: 'truncated', rawFinishReason: raw };
    case 'content_filter':
      return { finishReason: 'filtered', rawFinishReason: raw };
    default:
      return { finishReason: 'other', rawFinishReason: raw };
  }
}
/**
 * Strategy for converting tool-role message content.
 *
 * - `'extract_text'`: flatten all content parts into a single text string
 *   (some providers require tool results as plain text).
 * - `null`: convert content parts to the standard OpenAI content-part array.
 */
export type ToolMessageConversion = 'extract_text' | null;

/**
 * Convert tool-role message content according to the chosen strategy.
 */
export function convertToolMessageContent(
  message: Message,
  conversion: ToolMessageConversion,
): string | OpenAIContentPart[] {
  if (conversion === 'extract_text') {
    return extractText(message);
  }
  return message.content
    .map((p) => convertContentPart(p))
    .filter((p): p is OpenAIContentPart => p !== null);
}
