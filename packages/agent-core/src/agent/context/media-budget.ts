import type { ContentPart, Message } from '@lmcode-cli/liumir';

/**
 * Default per-request budget for inline media payloads, measured in bytes of
 * the base64 data-URL text. Media older than the budget is replaced with a
 * text placeholder before the request leaves the machine, so a conversation
 * that keeps reading large screenshots cannot grow the request body past
 * provider/gateway size limits.
 */
export const DEFAULT_MEDIA_BUDGET_BYTES = 20 * 1024 * 1024;

/**
 * Newest-first cap on inline image parts kept from `tool` messages.
 *
 * Tool results are the volume driver in computer-use and visual-verification
 * sessions — every snapshot is a fresh screenshot, and stale ones can be
 * re-captured. Keeping too many full-resolution PNGs inline inflates every
 * subsequent request body and multiplies time-to-first-token latency, so only
 * the newest few unique tool images stay inline. `0` drops all tool-result
 * images. User-authored media is not capped by count (it is only subject to
 * the byte budget).
 */
export const DEFAULT_MEDIA_TOOL_RESULT_IMAGE_LIMIT = 3;

/**
 * Heal budget used to retry after a provider reports the request body is too
 * large: keep only the most recent inline media within this budget.
 */
export const REQUEST_TOO_LARGE_HEAL_BUDGET_BYTES = 4 * 1024 * 1024;

/**
 * Text that replaces a trimmed media part. The original file is untouched;
 * the surrounding `<image path="...">` text tells the model where to re-read
 * it when the content is needed again.
 */
const MEDIA_OMITTED_PLACEHOLDER =
  '[Media omitted to keep the request under the provider size limit; re-read the original file if it is needed.]';

/**
 * Text that replaces an older tool-result image when a newer tool result
 * already read the same file path (e.g. a re-captured verification screenshot).
 */
const MEDIA_SUPERSEDED_PLACEHOLDER =
  '[Superseded by a newer read of the same image; refer to the latest version below.]';

const IMAGE_TAG_RE = /^<image path="([^"]+)">$/u;

function omittedPlaceholder(): ContentPart {
  return { type: 'text', text: MEDIA_OMITTED_PLACEHOLDER };
}

function supersededPlaceholder(): ContentPart {
  return { type: 'text', text: MEDIA_SUPERSEDED_PLACEHOLDER };
}

function extractPrecedingImagePathKey(
  content: readonly ContentPart[],
  partIndex: number,
): string | undefined {
  const prev = content[partIndex - 1];
  if (prev === undefined || prev.type !== 'text') return undefined;
  const match = IMAGE_TAG_RE.exec(prev.text.trim());
  if (match === null) return undefined;
  const raw = match[1]!.replaceAll('\\', '/');
  return /^[a-zA-Z]:\//.test(raw) ? raw.toLowerCase() : raw;
}

function mediaUrlOf(part: ContentPart): string | undefined {
  switch (part.type) {
    case 'image_url':
      return part.imageUrl.url;
    case 'audio_url':
      return part.audioUrl.url;
    case 'video_url':
      return part.videoUrl.url;
    default:
      return undefined;
  }
}

/**
 * Bytes of inline (data-URL) media across the message list. Base64 data-URL
 * text is ASCII, so its string length equals the serialized byte count.
 */
export function mediaPayloadBytes(messages: readonly Message[]): number {
  let total = 0;
  for (const message of messages) {
    for (const part of message.content) {
      const url = mediaUrlOf(part);
      if (url !== undefined && url.startsWith('data:')) {
        total += url.length;
      }
    }
  }
  return total;
}

interface MediaSlot {
  readonly messageIndex: number;
  readonly partIndex: number;
  readonly bytes: number;
  readonly isImage: boolean;
  readonly fromTool: boolean;
  readonly imagePathKey: string | undefined;
}

/**
 * Trim inline media so the payload fits `budgetBytes`, keeping at most
 * `toolResultImageLimit` inline images from tool results (newest first), and
 * evicting older tool-result copies of the same `<image path="...">` once a
 * newer read is kept.
 *
 * Walks newest first: the most recent media part is always kept (it is the
 * visual context the model is most likely to need right now), and older
 * parts are kept only while they fit the remaining budget. Everything beyond
 * that is replaced with a text placeholder. Non-inline URLs (https,
 * `blobref:`) are left untouched — they add no payload bytes.
 *
 * A budget of zero or less drops every inline media part; a tool-result
 * image limit of zero drops every inline image that came from a tool.
 * Returns the input array when nothing needs to change; never mutates the
 * input.
 */
export interface ApplyMediaBudgetOptions {
  /**
   * Monotonic message-index watermark below which tool-result inline images
   * are always replaced with placeholders so subsequent screenshots do not
   * shift the eviction frontier (and bust the provider KV prefix cache) on
   * every turn.
   */
  readonly evictToolImagesBeforeIndex?: number | undefined;
}

export function applyMediaBudget(
  messages: Message[],
  budgetBytes: number,
  toolResultImageLimit: number = DEFAULT_MEDIA_TOOL_RESULT_IMAGE_LIMIT,
  options?: ApplyMediaBudgetOptions,
): Message[] {
  const evictBefore = options?.evictToolImagesBeforeIndex ?? 0;
  const slots: MediaSlot[] = [];
  for (let messageIndex = messages.length - 1; messageIndex >= 0; messageIndex -= 1) {
    const message = messages[messageIndex]!;
    const content = message.content;
    for (let partIndex = content.length - 1; partIndex >= 0; partIndex -= 1) {
      const part = content[partIndex]!;
      const url = mediaUrlOf(part);
      if (url === undefined || !url.startsWith('data:')) continue;
      const isImage = part.type === 'image_url';
      const fromTool = message.role === 'tool';
      slots.push({
        messageIndex,
        partIndex,
        bytes: url.length,
        isImage,
        fromTool,
        imagePathKey:
          fromTool && isImage ? extractPrecedingImagePathKey(content, partIndex) : undefined,
      });
    }
  }
  if (slots.length === 0) return messages;

  const dropped = new Map<number, Map<number, ContentPart>>();
  const seenToolImagePaths = new Set<string>();
  let remaining = budgetBytes;
  let keptToolImages = 0;
  let keptAny = false;
  for (const slot of slots) {
    const superseded =
      slot.fromTool &&
      slot.isImage &&
      slot.imagePathKey !== undefined &&
      seenToolImagePaths.has(slot.imagePathKey);
    // Record the path as seen for any newer tool image (even if byte-dropped)
    // so an older, smaller screenshot of the same file can never survive when
    // a fresher read was already dropped.
    if (slot.fromTool && slot.isImage && slot.imagePathKey !== undefined) {
      seenToolImagePaths.add(slot.imagePathKey);
    }
    const belowWatermark =
      evictBefore > 0 && slot.fromTool && slot.isImage && slot.messageIndex < evictBefore;
    const eligibleForToolSlot =
      !belowWatermark &&
      (!slot.fromTool || !slot.isImage || keptToolImages < toolResultImageLimit);
    // The newest eligible inline media is exempt from the byte budget so the
    // model keeps sight of the most recent visual state; older parts must fit.
    const keep =
      !superseded &&
      eligibleForToolSlot &&
      budgetBytes > 0 &&
      (!keptAny || slot.bytes <= remaining);
    if (keep) {
      keptAny = true;
      if (slot.fromTool && slot.isImage) {
        keptToolImages += 1;
      }
      remaining = Math.max(0, remaining - slot.bytes);
      continue;
    }
    const parts = dropped.get(slot.messageIndex) ?? new Map<number, ContentPart>();
    parts.set(slot.partIndex, superseded ? supersededPlaceholder() : omittedPlaceholder());
    dropped.set(slot.messageIndex, parts);
  }
  if (dropped.size === 0) return messages;

  return messages.map((message, messageIndex) => {
    const parts = dropped.get(messageIndex);
    if (parts === undefined) return message;
    return {
      ...message,
      content: message.content.map((part, partIndex) => parts.get(partIndex) ?? part),
    };
  });
}
