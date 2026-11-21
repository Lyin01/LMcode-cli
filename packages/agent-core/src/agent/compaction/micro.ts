import type { ContentPart } from '@lmcode-cli/liumir';

import type { Agent } from '..';
import type { ContextMessage } from '../context';
import { estimateTokens, estimateTokensForMessage } from '../../utils/tokens';

/**
 * Default absolute cap on micro-compaction's trigger, in estimated tokens.
 *
 * A ratio-only trigger is late on large-window models: with a 1M window the
 * 0.5 ratio trims nothing until half a million tokens, while gateway
 * first-token latency is already multi-second around 200k. The cap only ever
 * lowers the trigger, so windows small enough for the ratio to fire earlier
 * are unaffected. `0` disables the cap.
 */
export const DEFAULT_MICRO_COMPACTION_WORKING_SET_TOKENS = 200_000;

/** Minimum new messages past the active cutoff before advancing it again, to
 *  avoid busting the provider's KV prefix cache on every single step. */
export const DEFAULT_MICRO_COMPACTION_CUTOFF_STEP_BATCH = 16;

/** Reclaimable token threshold that allows advancing the cutoff early even
 *  before `cutoffStepBatch` messages have accumulated. */
export const DEFAULT_MICRO_COMPACTION_CUTOFF_MIN_SAVINGS_TOKENS = 20_000;

export interface MicroCompactionConfig {
  /** Number of most recent messages to always keep untouched. */
  keepRecentMessages: number;
  /** Only truncate tool results with at least this many tokens. */
  minContentTokens: number;
  /** Minimum context usage ratio (0-1) before micro-compaction triggers. */
  minContextUsageRatio: number;
  /** Absolute working-set cap (estimated tokens); `0` disables the cap. */
  workingSetTokens: number;
  /** Hysteresis batch size (in messages) for subsequent cutoff advances. */
  cutoffStepBatch: number;
  /** Reclaimable token threshold that allows an early batch advance. */
  cutoffMinSavingsTokens: number;
  /** Placeholder text for truncated tool results. */
  truncatedMarker: string;
}

const DEFAULT_CONFIG: MicroCompactionConfig = {
  keepRecentMessages: 20,
  minContentTokens: 100,
  minContextUsageRatio: 0.5,
  workingSetTokens: DEFAULT_MICRO_COMPACTION_WORKING_SET_TOKENS,
  cutoffStepBatch: DEFAULT_MICRO_COMPACTION_CUTOFF_STEP_BATCH,
  cutoffMinSavingsTokens: DEFAULT_MICRO_COMPACTION_CUTOFF_MIN_SAVINGS_TOKENS,
  truncatedMarker: '[Old tool result content cleared]',
};

interface ParsedReadCall {
  readonly pathKey: string;
  readonly displayPath: string;
  /** 1-based start line, or `undefined` when reading from start or negative offset. */
  readonly lineOffset: number | undefined;
  /** Line count, or `undefined` when reading default full window. */
  readonly nLines: number | undefined;
}

function normalizeReadPathKey(rawPath: string): string {
  const normalized = rawPath.replaceAll('\\', '/');
  return /^[a-zA-Z]:\//.test(normalized) ? normalized.toLowerCase() : normalized;
}

function parseReadArguments(rawArgs: unknown): ParsedReadCall | undefined {
  let obj: Record<string, unknown> | undefined;
  if (typeof rawArgs === 'string') {
    try {
      const parsed: unknown = JSON.parse(rawArgs);
      if (typeof parsed === 'object' && parsed !== null && !Array.isArray(parsed)) {
        obj = parsed as Record<string, unknown>;
      }
    } catch {
      return undefined;
    }
  } else if (typeof rawArgs === 'object' && rawArgs !== null && !Array.isArray(rawArgs)) {
    obj = rawArgs as Record<string, unknown>;
  }
  if (obj === undefined) return undefined;

  const rawPath = obj['path'] ?? obj['file_path'];
  if (typeof rawPath !== 'string' || rawPath.length === 0) return undefined;

  const rawOffset = obj['line_offset'];
  const rawLines = obj['n_lines'];
  return {
    pathKey: normalizeReadPathKey(rawPath),
    displayPath: rawPath,
    lineOffset: typeof rawOffset === 'number' && Number.isFinite(rawOffset) ? rawOffset : undefined,
    nLines: typeof rawLines === 'number' && Number.isFinite(rawLines) ? rawLines : undefined,
  };
}

function laterReadCoversEarlier(later: ParsedReadCall, earlier: ParsedReadCall): boolean {
  // Two full/default reads (no explicit line range) supersede each other.
  if (later.lineOffset === undefined && later.nLines === undefined) {
    return earlier.lineOffset === undefined || (earlier.lineOffset >= 1 && earlier.nLines !== undefined);
  }
  // Exact same offset and count (including negative tail reads).
  if (later.lineOffset === earlier.lineOffset && later.nLines === earlier.nLines) {
    return true;
  }
  // Positive windowed reads: later supersedes earlier only if later's range encloses earlier's.
  const laterStart = later.lineOffset ?? 1;
  const earlierStart = earlier.lineOffset ?? 1;
  if (laterStart < 1 || earlierStart < 1) return false;
  if (laterStart > earlierStart) return false;
  if (later.nLines === undefined) return true;
  if (earlier.nLines === undefined) return false;
  return laterStart + later.nLines >= earlierStart + earlier.nLines;
}

/**
 * Walk the message list and find Read tool calls whose file paths and ranges
 * were superseded by a later Read of the same path. Returns a map from the
 * superseded tool call's ID to the file path (for the marker text).
 *
 * Only considers tool results before the cutoff line — newer reads are
 * protected and their results are kept verbatim.
 */
function findSupersededPaths(
  messages: readonly ContextMessage[],
  cutoff: number,
): Map<string, string> {
  const superseded = new Map<string, string>();
  const readCallsByPath = new Map<string, Array<{ id: string; index: number; parsed: ParsedReadCall }>>();

  for (let i = 0; i < messages.length; i++) {
    const msg = messages[i];
    if (msg === undefined) continue;

    if (msg.role === 'assistant' && msg.toolCalls.length > 0) {
      for (const tc of msg.toolCalls) {
        if (tc.name !== 'Read' || tc.id === undefined || tc.arguments === undefined) {
          continue;
        }
        const parsed = parseReadArguments(tc.arguments);
        if (parsed === undefined) continue;
        let priorList = readCallsByPath.get(parsed.pathKey);
        if (priorList !== undefined) {
          for (const prior of priorList) {
            if (prior.index < cutoff && laterReadCoversEarlier(parsed, prior.parsed)) {
              superseded.set(prior.id, prior.parsed.displayPath);
            }
          }
        } else {
          priorList = [];
          readCallsByPath.set(parsed.pathKey, priorList);
        }
        priorList.push({ id: tc.id, index: i, parsed });
      }
    }
  }

  return superseded;
}

/**
 * Lightweight compaction that truncates old tool results without an LLM call.
 *
 * When the context window is filling up (>= 50% or workingSetTokens by default),
 * old tool result messages are replaced with a short placeholder. Cutoff
 * advances are quantized into hysteresis batches so the message prefix stays
 * byte-identical across steps and preserves provider KV prompt caches.
 */
export class MicroCompaction {
  private cutoff = 0;
  private lastMeasuredCutoff = 0;
  private _revision = 0;
  readonly config: MicroCompactionConfig;

  constructor(
    public readonly agent: Agent,
    config?: Partial<MicroCompactionConfig>,
  ) {
    const merged = { ...DEFAULT_CONFIG, ...config };
    this.config = {
      ...merged,
      // A forwarded `undefined` override must not erase the default: callers
      // pass optional file-config values straight through.
      workingSetTokens: merged.workingSetTokens ?? DEFAULT_MICRO_COMPACTION_WORKING_SET_TOKENS,
      cutoffStepBatch: merged.cutoffStepBatch ?? DEFAULT_MICRO_COMPACTION_CUTOFF_STEP_BATCH,
      cutoffMinSavingsTokens:
        merged.cutoffMinSavingsTokens ?? DEFAULT_MICRO_COMPACTION_CUTOFF_MIN_SAVINGS_TOKENS,
    };
  }

  /** Reset the internal cutoff line (e.g. after a full compaction). */
  reset(maxCutoff = 0): void {
    const nextCutoff = Math.min(this.cutoff, maxCutoff);
    this.lastMeasuredCutoff = Math.min(this.lastMeasuredCutoff, nextCutoff);
    if (nextCutoff === this.cutoff) return;
    this.cutoff = nextCutoff;
    this._revision += 1;
  }

  /** Record that provider usage now reflects the current micro-compaction cutoff. */
  markUsageMeasured(): void {
    this.lastMeasuredCutoff = this.cutoff;
  }

  get currentCutoff(): number {
    return this.cutoff;
  }

  get revision(): number {
    return this._revision;
  }

  /** Advance the cutoff line and log the change (no-op when unchanged). */
  private apply(cutoff: number): void {
    if (cutoff <= this.cutoff) return;
    this.agent.records.logRecord({
      type: 'micro_compaction.apply',
      cutoff,
    } as Record<string, unknown> as never);
    this.cutoff = cutoff;
    this._revision += 1;
  }

  /** Check whether micro-compaction is warranted and advance the cutoff. */
  detect(): void {
    const config = this.config;
    const { history } = this.agent.context;
    const maxContextTokens = this.agent.config.modelCapabilities.max_context_tokens;
    const contextTokens = this.agent.context.tokenCountWithPending;
    // Trigger at the smaller of the window-ratio threshold and the absolute
    // working-set cap. An unknown window keeps the historic behavior
    // (the ratio trigger fires at zero tokens).
    const ratioTriggerTokens =
      maxContextTokens !== undefined && maxContextTokens > 0
        ? maxContextTokens * config.minContextUsageRatio
        : 0;
    const triggerTokens =
      config.workingSetTokens > 0
        ? Math.min(ratioTriggerTokens, config.workingSetTokens)
        : ratioTriggerTokens;
    if (contextTokens < triggerTokens) return;

    const nextCutoff = Math.max(0, history.length - config.keepRecentMessages);
    if (nextCutoff <= this.cutoff) return;

    // On subsequent advances after the first trim, wait for a batch of messages
    // or substantial newly reclaimable tokens so interior historical messages
    // stay byte-identical across steps and preserve provider KV prompt caching.
    if (this.cutoff > 0) {
      const messageDelta = nextCutoff - this.cutoff;
      if (messageDelta < config.cutoffStepBatch) {
        const incrementalSavings = this.measureRangeSavings(history, this.cutoff, nextCutoff);
        if (incrementalSavings < config.cutoffMinSavingsTokens) {
          return;
        }
      }
    }

    this.apply(nextCutoff);
  }

  /**
   * Apply micro-compaction to a message list: replace old tool results
   * before the cutoff line with truncated markers. Read results for files
   * that were re-read later get a supersede marker so the model knows
   * the old content is stale.
   */
  compact(messages: readonly ContextMessage[]): readonly ContextMessage[] {
    if (this.cutoff <= 0) return messages;
    const config = this.config;
    const superseded = findSupersededPaths(messages, this.cutoff);
    const result: ContextMessage[] = [];
    let i = 0;
    for (const msg of messages) {
      if (
        i < this.cutoff &&
        msg.role === 'tool' &&
        msg.toolCallId !== undefined &&
        estimateTokensForMessage(msg) >= config.minContentTokens
      ) {
        const marker =
          msg.toolCallId !== undefined && superseded.has(msg.toolCallId)
            ? `[Superseded by a newer read of ${superseded.get(msg.toolCallId)}]`
            : config.truncatedMarker;
        result.push({
          ...msg,
          content: [{ type: 'text', text: marker } as ContentPart],
        } as ContextMessage);
      } else {
        result.push(msg);
      }
      i++;
    }
    return result;
  }

  /**
   * Estimate total tokens saved by micro-compaction across `[0, cutoff)`.
   */
  estimateSavings(messages: readonly ContextMessage[]): number {
    return this.measureRangeSavings(messages, 0, this.cutoff);
  }

  /**
   * Estimate only the *unrealized* savings not yet reflected in the provider's
   * last reported `_tokenCount`.
   *
   * Messages in `[0, min(lastMeasuredCutoff, coveredMessageCount))` were
   * already cleared when the provider computed `usage`, so subtracting them
   * again would double-count savings and blind FullCompaction.
   */
  estimateIncrementalSavings(
    messages: readonly ContextMessage[],
    coveredMessageCount?: number,
  ): number {
    const alreadyMeasured =
      coveredMessageCount === undefined
        ? this.lastMeasuredCutoff
        : Math.min(this.lastMeasuredCutoff, coveredMessageCount);
    if (this.cutoff <= alreadyMeasured) return 0;
    return this.measureRangeSavings(messages, alreadyMeasured, this.cutoff);
  }

  private measureRangeSavings(
    messages: readonly ContextMessage[],
    start: number,
    end: number,
  ): number {
    const { beforeTokens, afterTokens } = this.measureEffect(messages, start, end);
    return beforeTokens - afterTokens;
  }

  private measureEffect(
    messages: readonly ContextMessage[],
    start: number,
    end: number,
  ): { truncatedToolResultCount: number; beforeTokens: number; afterTokens: number } {
    let markerTokenCount: number | undefined;
    let truncatedToolResultCount = 0;
    let beforeTokens = 0;
    let afterTokens = 0;
    const limit = Math.min(messages.length, end);
    for (let i = Math.max(0, start); i < limit; i++) {
      const message = messages[i];
      if (message?.role !== 'tool' || message.toolCallId === undefined) continue;

      const contentTokens = estimateTokensForMessage(message);
      if (contentTokens < this.config.minContentTokens) continue;

      markerTokenCount ??= estimateTokens(this.config.truncatedMarker);
      truncatedToolResultCount += 1;
      beforeTokens += contentTokens;
      afterTokens += markerTokenCount;
    }
    return { truncatedToolResultCount, beforeTokens, afterTokens };
  }
}
