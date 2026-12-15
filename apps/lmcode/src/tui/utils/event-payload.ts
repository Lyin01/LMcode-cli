import { isLmcodeError } from '@lmcode-cli/lmcode-sdk';

import {
  STREAMING_ARGS_FIELD_RE,
  STREAMING_ARGS_PREVIEW_MAX_CHARS,
} from '#/tui/constant/streaming';

export function appendStreamingArgsPreview(
  current: string | undefined,
  next: string | null | undefined,
): string {
  const existing = (current ?? '').slice(0, STREAMING_ARGS_PREVIEW_MAX_CHARS);
  if (next === null || next === undefined || next.length === 0) return existing;
  const remaining = STREAMING_ARGS_PREVIEW_MAX_CHARS - existing.length;
  if (remaining <= 0) return existing;
  return `${existing}${next.slice(0, remaining)}`;
}

function unescapeJsonString(s: string): string {
  return s.replaceAll(/\\(["\\/bfnrt])/g, (_, ch: string) => {
    switch (ch) {
      case 'n':
        return '\n';
      case 't':
        return '\t';
      case 'r':
        return '\r';
      case 'b':
        return '\b';
      case 'f':
        return '\f';
      case '"':
        return '"';
      case '\\':
        return '\\';
      case '/':
        return '/';
      default:
        return ch;
    }
  });
}

export function parseStreamingArgs(argumentsText: string): Record<string, unknown> {
  const previewText = argumentsText.slice(0, STREAMING_ARGS_PREVIEW_MAX_CHARS);
  if (previewText.trim().length === 0) return {};
  if (
    argumentsText.length <= STREAMING_ARGS_PREVIEW_MAX_CHARS &&
    previewText.trimEnd().endsWith('}')
  ) {
    try {
      const parsed = JSON.parse(previewText) as unknown;
      if (typeof parsed === 'object' && parsed !== null && !Array.isArray(parsed)) {
        return parsed as Record<string, unknown>;
      }
    } catch {
      // fall through to partial scan
    }
  }
  const result: Record<string, unknown> = {};
  for (const match of previewText.matchAll(STREAMING_ARGS_FIELD_RE)) {
    const key = match[1];
    const rawValue = match[2];
    if (key === undefined || rawValue === undefined) continue;
    if (!(key in result)) {
      result[key] = unescapeJsonString(rawValue);
    }
  }
  return result;
}

export function argsRecord(args: unknown): Record<string, unknown> {
  return typeof args === 'object' && args !== null && !Array.isArray(args)
    ? (args as Record<string, unknown>)
    : {};
}

const DATA_URL_PREFIX_RE = /^data:([^;,]+);base64,/;
const REDACTED_DATA_URL_RE = /^data:([^;,]+);base64;bytes=(\d+)$/;
const DATA_URL_REDACT_MIN_B64_CHARS = 512;

export function decodedBase64Bytes(b64: string): number {
  let effectiveLen = 0;
  let last1 = '';
  let last2 = '';
  for (let i = 0; i < b64.length; i++) {
    const code = b64.charCodeAt(i);
    if (code === 32 || code === 10 || code === 13 || code === 9) continue;
    effectiveLen++;
    last2 = last1;
    last1 = b64[i] ?? '';
  }
  if (effectiveLen === 0) return 0;
  const padding = last1 === '=' ? (last2 === '=' ? 2 : 1) : 0;
  return Math.max(0, Math.floor((effectiveLen * 3) / 4) - padding);
}

export function parseMediaUrlHolder(
  part: Record<string, unknown>,
  type: 'image_url' | 'video_url',
): { mimeType?: string; bytes?: number; url?: string } {
  const holder = part[type === 'image_url' ? 'imageUrl' : 'videoUrl'] ?? part[type];
  if (typeof holder !== 'object' || holder === null) return {};
  const u = (holder as Record<string, unknown>)['url'];
  if (typeof u !== 'string') return {};
  const redacted = REDACTED_DATA_URL_RE.exec(u);
  if (redacted && redacted[1] !== undefined && redacted[2] !== undefined) {
    return { mimeType: redacted[1], bytes: Number(redacted[2]) };
  }
  const dataPrefix = DATA_URL_PREFIX_RE.exec(u.slice(0, 128));
  if (dataPrefix && dataPrefix[1] !== undefined) {
    return {
      mimeType: dataPrefix[1],
      bytes: decodedBase64Bytes(u.slice(dataPrefix[0].length)),
    };
  }
  return { url: u };
}

function formatMediaBytes(bytes: number): string {
  if (bytes < 1024) return `${String(bytes)} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / 1024 / 1024).toFixed(1)} MB`;
}

/**
 * Formats a JSON-serialized ContentPart[] output containing media parts
 * (e.g. MCP tool screenshots or ComputerUse captures) into compact readable
 * lines so raw base64 or JSON envelopes are never dumped to the terminal.
 */
export function formatMediaContentPartsOutput(output: string): string | null {
  const trimmed = output.trimStart();
  if (!trimmed.startsWith('[')) return null;
  let parsed: unknown;
  try {
    parsed = JSON.parse(trimmed);
  } catch {
    return null;
  }
  if (!Array.isArray(parsed)) return null;

  let hasMedia = false;
  const lines: string[] = [];
  for (const raw of parsed) {
    if (typeof raw !== 'object' || raw === null) return null;
    const part = raw as Record<string, unknown>;
    const type = part['type'];
    if (type === 'text' && typeof part['text'] === 'string') {
      lines.push(part['text']);
    } else if (type === 'image_url' || type === 'video_url') {
      hasMedia = true;
      const kind = type === 'image_url' ? 'image' : 'video';
      const meta = parseMediaUrlHolder(part, type);
      const segs: string[] = [];
      if (meta.mimeType !== undefined) segs.push(meta.mimeType);
      if (meta.bytes !== undefined) segs.push(formatMediaBytes(meta.bytes));
      if (meta.url !== undefined) segs.push(meta.url);
      lines.push(segs.length > 0 ? `[${kind}: ${segs.join(', ')}]` : `[${kind}]`);
    } else {
      return null;
    }
  }
  if (!hasMedia) return null;
  return lines.join('\n');
}

function redactMediaDataUrl(url: string): string {
  if (url.length <= DATA_URL_REDACT_MIN_B64_CHARS) return url;
  const prefix = DATA_URL_PREFIX_RE.exec(url.slice(0, 128));
  if (!prefix || prefix[1] === undefined) return url;
  const payload = url.slice(prefix[0].length);
  if (payload.length <= DATA_URL_REDACT_MIN_B64_CHARS) return url;
  return `data:${prefix[1]};base64;bytes=${String(decodedBase64Bytes(payload))}`;
}

function redactContentPartMedia(part: unknown): unknown {
  if (typeof part !== 'object' || part === null) return part;
  const rec = part as Record<string, unknown>;
  const type = rec['type'];
  if (type === 'image_url' || type === 'video_url') {
    const camelKey = type === 'image_url' ? 'imageUrl' : 'videoUrl';
    const snakeKey = type === 'image_url' ? 'image_url' : 'video_url';
    const prop = camelKey in rec ? camelKey : snakeKey in rec ? snakeKey : null;
    if (prop !== null && typeof rec[prop] === 'object' && rec[prop] !== null) {
      const holder = rec[prop] as Record<string, unknown>;
      if (typeof holder['url'] === 'string') {
        const redacted = redactMediaDataUrl(holder['url']);
        if (redacted !== holder['url']) {
          return { ...rec, [prop]: { ...holder, url: redacted } };
        }
      }
    }
  }
  return part;
}

export function serializeToolResultOutput(output: unknown): string {
  if (typeof output === 'string') return output;
  if (Array.isArray(output)) {
    return JSON.stringify(output.map(redactContentPartMedia), null, 2);
  }
  return JSON.stringify(output, null, 2);
}

export function isTodoItemShape(
  value: unknown,
): value is { title: string; status: 'pending' | 'in_progress' | 'done' } {
  if (typeof value !== 'object' || value === null) return false;
  const rec = value as { title?: unknown; status?: unknown };
  if (typeof rec.title !== 'string' || rec.title.length === 0) return false;
  return rec.status === 'pending' || rec.status === 'in_progress' || rec.status === 'done';
}

export function formatErrorMessage(error: unknown): string {
  if (isLmcodeError(error)) return `[${error.code}] ${error.message}`;
  return error instanceof Error ? error.message : String(error);
}

export function stringValue(value: unknown): string | undefined {
  return typeof value === 'string' ? value : undefined;
}
