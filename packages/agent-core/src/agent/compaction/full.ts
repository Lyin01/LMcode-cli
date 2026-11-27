import {
  ErrorCodes,
  LmcodeError,
  isLmcodeError,
  makeErrorPayload,
  toLmcodeErrorPayload,
} from '#/errors';
import {
  APIEmptyResponseError,
  grandTotal,
  isRetryableGenerateError,
  type GenerateResult,
  type Message,
  APIContextOverflowError,
} from '@lmcode-cli/liumir';

import type { Agent } from '..';
import { isAbortError } from '../../loop/errors';
import {
  retryBackoffDelays,
  sleepForRetry,
} from '../../loop/retry';
import { renderPrompt } from '../../utils/render-prompt';
import {
  estimateTokens,
  estimateTokensForMessages,
} from '../../utils/tokens';
import { project } from '../context/projector';
import { isGoalResourceBudgetReached } from '../goal';
import { GENERATE_MODEL_ALIAS } from '../turn/liumir-llm';
import compactionInstructionTemplate from './compaction-instruction.md';
import { renderMessagesToText } from './render-messages';
import type { CompactionBeginData, CompactionResult } from './types';
import { DEFAULT_COMPACTION_CONFIG, DefaultCompactionStrategy, type CompactionStrategy } from './strategy';
import { basename, dirname } from 'pathe';
import { parseMemoryMemos } from '@lmcode/memory';
import type { TodoItem } from '../../tools/builtin/state/todo-list';


export interface CompactedHistory {
  text: string;
}

interface ActiveCompaction {
  readonly abortController: AbortController;
  promise: Promise<void>;
  blockedByTurn: boolean;
  completed: boolean;
}

const MEMORY_MEMO_FENCE_RE = /\n?```memory-memo[\t ]*\r?\n[\s\S]*?```\n?/g;

function stripMemoryMemoBlocks(summary: string): string {
  const stripped = summary.replace(MEMORY_MEMO_FENCE_RE, '\n').trim();
  return stripped.length > 0 ? stripped : summary;
}

export const MAX_COMPACTION_RETRY_ATTEMPTS = 5;

/** Max consecutive compaction failures before auto-compaction is
 *  disabled for the remainder of the turn. Resets each turn. */
const MAX_CONSECUTIVE_FAILURES = 3;

/** Base allowance for one blocked-compaction round-trip. */
const BLOCK_TIMEOUT_BASE_MS = 60_000;
/** Extra allowance per 1K tokens of context being summarized — large
 *  histories take proportionally longer to prefill and summarize, and a
 *  cancelled attempt still bills the full prefill. */
const BLOCK_TIMEOUT_PER_1K_TOKENS_MS = 500;
/** Hard ceiling so a hung provider cannot stall a blocked turn forever. */
const BLOCK_TIMEOUT_MAX_MS = 300_000;
const GOAL_BUDGET_COMPACTION_CANCEL_REASON = '目标预算已用尽，压缩已取消。';

/** Minimal system prompt used during compaction. The full agent system
 *  prompt contains tool descriptions and runtime injections that contradict
 *  the compaction instruction ("DO NOT CALL ANY TOOLS"). This compact prompt
 *  keeps the LLM focused and explicitly references the memory-memo extraction
 *  section inside compaction-instruction.md. */
const COMPACTION_SYSTEM_PROMPT =
  'You are a conversation context compaction assistant. ' +
  'Your job is to summarize the conversation above into a structured summary. ' +
  'Output text only. DO NOT CALL ANY TOOLS. ' +
  'Follow the compaction instruction in the last user message exactly. ' +
  'Pay special attention to the Memory Memo Extraction section — ' +
  'you MUST output memory-memo blocks for every completed task loop.';

export class FullCompaction {
  protected compactionCountInTurn = 0;
  private consecutiveCompactionFailures = 0;
  protected compacting: ActiveCompaction | null = null;
  private readonly workers = new Set<Promise<void>>();
  private closed = false;
  protected _compactedHistory: CompactedHistory[] = [];
  private pendingRestoredCompletion: CompactedHistory | undefined;
  protected readonly strategy: CompactionStrategy;

  constructor(
    protected readonly agent: Agent,
    strategy?: CompactionStrategy,
  ) {
    this.strategy =
      strategy ??
      new DefaultCompactionStrategy(
        () => agent.config.modelCapabilities.max_context_tokens,
        {
          ...DEFAULT_COMPACTION_CONFIG,
          reservedContextSize:
            agent.lmcodeConfig?.loopControl?.reservedContextSize ??
            DEFAULT_COMPACTION_CONFIG.reservedContextSize,
          triggerRatio:
            agent.lmcodeConfig?.loopControl?.compactionTriggerRatio ??
            DEFAULT_COMPACTION_CONFIG.triggerRatio,
        }
      );
  }

  get isCompacting(): boolean {
    return this.compacting !== null;
  }

  get compactedHistory(): readonly CompactedHistory[] {
    return this._compactedHistory;
  }

  begin(data: Readonly<CompactionBeginData>): void {
    if (this.closed) return;
    if (this.compacting) return;
    if (data.source === 'manual') {
      this.compactionCountInTurn = 0;
    }
    if (
      data.source !== 'manual' &&
      this.compactionCountInTurn >= this.strategy.maxCompactionPerTurn
    ) return;
    if (this.agent.records.restoring) {
      return;
    }
    const compactedCount = this.strategy.computeCompactCount(this.agent.context.history, data.source);
    if (compactedCount === 0) {
      throw new LmcodeError(ErrorCodes.COMPACTION_UNABLE, 'No prefix that can be compacted in current history.');
    }
    if (data.source !== 'manual') this.compactionCountInTurn += 1;
    this.agent.records.logRecord({
      type: 'full_compaction.begin',
      ...data,
    });
    this.startCompactionWorker(data, compactedCount);
  }

  private startCompactionWorker(
    data: Readonly<CompactionBeginData>,
    compactedCount: number,
  ): void {
    const abortController = new AbortController();
    this.agent.emitEvent({
      type: 'compaction.started',
      trigger: data.source,
      instruction: data.instruction,
    });
    const active: ActiveCompaction = {
      abortController,
      promise: Promise.resolve(),
      blockedByTurn: false,
      completed: false,
    };
    this.compacting = active;
    active.promise = this.compactionWorker(active, data, compactedCount);
    this.workers.add(active.promise);
    void active.promise.then(
      () => {
        this.workers.delete(active.promise);
      },
      () => {
        this.workers.delete(active.promise);
      },
    );
  }

  cancel(): void {
    this.markCanceled();
  }

  /** Cancel the active worker and wait until it can no longer mutate agent state. */
  async close(): Promise<void> {
    this.closed = true;
    this.markCanceled();
    await Promise.allSettled(this.workers);
  }

  private markCanceled(reason?: string, expected?: ActiveCompaction): void {
    const active = this.compacting;
    if (active === null || (expected !== undefined && active !== expected)) return;
    this.agent.records.logRecord({
      type: 'full_compaction.cancel',
    });
    active.abortController.abort();
    this.compacting = null;
    this.agent.emitEvent({ type: 'compaction.cancelled', reason });
  }

  private prepareCompletion(expected: ActiveCompaction): CompactedHistory | undefined {
    if (this.compacting !== expected) return undefined;
    const compactedHistory = {
      text: renderMessagesToText(this.agent.context.history),
    };
    this.agent.records.logRecord({
      type: 'full_compaction.complete',
    });
    if (this.compacting !== expected) return undefined;
    return compactedHistory;
  }

  private commitCompletion(
    expected: ActiveCompaction,
    compactedHistory: CompactedHistory,
  ): boolean {
    if (this.compacting !== expected) return false;
    expected.completed = true;
    this.agent.usage.recordCompaction();
    this.compacting = null;
    this._compactedHistory.push(compactedHistory);
    return true;
  }

  restoreCompletion(): void {
    this.pendingRestoredCompletion = {
      text: renderMessagesToText(this.agent.context.history),
    };
  }

  restoreCancellation(): void {
    this.pendingRestoredCompletion = undefined;
  }

  restoreAppliedCompaction(): void {
    const compactedHistory = this.pendingRestoredCompletion;
    if (compactedHistory === undefined) return;
    this.pendingRestoredCompletion = undefined;
    this.agent.usage.recordCompaction();
    this._compactedHistory.push(compactedHistory);
  }

  private get tokenCountWithPending(): number {
    return this.agent.context.tokenCountWithPending;
  }

  resetForTurn(): void {
    this.compactionCountInTurn = 0;
    this.consecutiveCompactionFailures = 0;
  }

  async handleOverflowError(signal: AbortSignal, error: unknown) {
    const didStartCompaction = this.beginAutoCompaction();
    const active = this.compacting;
    if ((!didStartCompaction && !active) || active === null) throw error;
    // Always block on overflow errors
    await this.block(signal);
    // If compaction was canceled or timed out before applying, do not silently
    // retry the exact same uncompacted overflowing request.
    if (!active.completed) {
      throw error;
    }
  }

  async beforeStep(signal: AbortSignal): Promise<void> {
    // Stage 1: Run micro compaction first (free, no LLM call).
    // detect() advances the internal cutoff when token usage >= 50%.
    this.agent.microCompaction.detect();

    // Stage 2: Check if full compaction is still needed, accounting for
    // the token savings micro compaction already provides.
    const effectiveTokens = this.effectiveTokenCount;

    // Stage 2a: Proactive check — will the NEXT step overflow?
    // Estimate worst-case token growth before the API call so we can
    // compact BEFORE hitting a 413, not after.
    const shouldCompact = this.strategy.shouldCompact(effectiveTokens);
    const shouldCompactProactively = this.strategy.shouldCompactProactively(
      effectiveTokens,
      this.estimatedMaxOutputTokens,
    );
    const shouldBlock = this.strategy.shouldBlock(effectiveTokens);

    if (shouldCompact) {
      if (shouldBlock) {
        // A blocked step with no legal split point must not fail the turn:
        // `begin()` throws COMPACTION_UNABLE, which would poison the session
        // (every later prompt hits the same history and fails again). Fall
        // through instead — `block()` is a no-op when no compaction started,
        // and the request still has headroom to succeed; a real 413 goes
        // through handleOverflowError as before.
        this.tryBeginAutoCompaction(true);
      } else {
        // Non-blocking branch: an exhausted per-turn compaction budget must
        // not throw CONTEXT_OVERFLOW and fail a turn that still has ~25%
        // headroom. Failure protection stays with the shouldBlock branch
        // above and the real 413 overflow path (handleOverflowError).
        this.tryBeginAutoCompaction(false);
      }
    } else if (shouldCompactProactively) {
      this.tryBeginAutoCompaction(false);
    }

    // Stage 3: Block if we're past the blocking threshold.
    if (shouldBlock) {
      await this.block(signal);
    }
  }

  /** Conservative estimate of max output tokens for one API call. */
  private get estimatedMaxOutputTokens(): number {
    const ctx = this.agent.config.modelCapabilities.max_context_tokens;
    // 5% of context window, bounded between 8K and 32K.
    // For 200K context: 10K; for 32K context: 8K; for 1M: 32K.
    if (ctx > 0) return Math.max(8192, Math.min(32768, Math.floor(ctx * 0.05)));
    return 16384; // unknown context window
  }

  /** Token count adjusted only for *unrealized* micro-compaction savings
   *  not yet reflected in the provider's last reported usage snapshot. */
  private get effectiveTokenCount(): number {
    const raw = this.tokenCountWithPending;
    const savings = this.agent.microCompaction.estimateIncrementalSavings(
      this.agent.context.history,
      this.agent.context.coveredMessageCount,
    );
    return Math.max(0, raw - savings);
  }

  async afterStep(): Promise<void> {
    if (this.strategy.checkAfterStep) {
      this.checkAutoCompaction(false);
    }
    // Do not block after the step
  }

  private checkAutoCompaction(throwOnLimit: boolean = true): boolean {
    if (this.compacting) return true;
    if (!this.strategy.shouldCompact(this.tokenCountWithPending)) return false;

    return this.beginAutoCompaction(throwOnLimit);
  }

  private beginAutoCompaction(throwOnLimit: boolean = true): boolean {
    if (this.compacting) return true;
    if (this.consecutiveCompactionFailures >= MAX_CONSECUTIVE_FAILURES) {
      // Circuit breaker open — auto compaction is disabled for this turn.
      // Manual /compact still works via begin() which bypasses this method.
      return false;
    }
    const maxCompactions = this.strategy.maxCompactionPerTurn;
    if (this.compactionCountInTurn >= maxCompactions) {
      if (throwOnLimit) {
        throw new LmcodeError(ErrorCodes.CONTEXT_OVERFLOW, `Compaction limit exceeded (${String(maxCompactions)})`, {
          details: { maxCompactions },
        });
      }
      return false;
    }
    this.begin({ source: 'auto', instruction: undefined });
    return this.compacting !== null;
  }

  private tryBeginAutoCompaction(throwOnLimit: boolean): boolean {
    try {
      return this.beginAutoCompaction(throwOnLimit);
    } catch (error) {
      if (isLmcodeError(error) && error.code === ErrorCodes.COMPACTION_UNABLE) return false;
      throw error;
    }
  }

  /** How long a blocked turn waits for compaction before giving up.
   *  `loopControl.compactionBlockTimeoutMs` wins when set; otherwise the
   *  allowance scales with how much context the summarization call has
   *  to read, capped at BLOCK_TIMEOUT_MAX_MS. */
  private get blockTimeoutMs(): number {
    const configured =
      this.agent.lmcodeConfig?.loopControl?.compactionBlockTimeoutMs;
    if (configured !== undefined) return configured;
    const scaled =
      BLOCK_TIMEOUT_BASE_MS +
      (this.tokenCountWithPending / 1000) * BLOCK_TIMEOUT_PER_1K_TOKENS_MS;
    return Math.min(Math.round(scaled), BLOCK_TIMEOUT_MAX_MS);
  }

  private async block(signal: AbortSignal): Promise<void> {
    const active = this.compacting;
    if (!active) return;

    active.blockedByTurn = true;

    const timeoutMs = this.blockTimeoutMs;

    const timeoutId = setTimeout(() => {
      // Only cancel if this exact compaction is still the active one.
      // It may have completed between the timer firing and this callback
      // executing (race between microtask queue and timer queue).
      if (this.compacting === active) {
        this.markCanceled(
          `压缩超时（${String(Math.round(timeoutMs / 1000))}秒），已取消。请使用 /compact 手动重试。`,
          active,
        );
      }
    }, timeoutMs);

    const onAbort = (): void => {
      clearTimeout(timeoutId);
      if (this.compacting === active) {
        this.cancel();
      }
    };
    signal.addEventListener('abort', onAbort, { once: true });

    this.agent.emitEvent({
      type: 'compaction.blocked',
      turnId: this.agent.turn.currentId,
    });

    try {
      await active.promise;
    } finally {
      clearTimeout(timeoutId);
      signal.removeEventListener('abort', onAbort);
    }
  }

  private async compactionWorker(
    active: ActiveCompaction,
    data: Readonly<CompactionBeginData>,
    compactedCount: number,
  ): Promise<void> {
    const signal = active.abortController.signal;
    const goalId = this.agent.goal.getActiveGoal()?.goalId;
    const originalHistory = [...this.agent.context.history];
    const tokensBefore = estimateTokensForMessages(originalHistory);
    let retryCount = 0;
    try {
      await this.triggerPreCompactHook(data, tokensBefore, signal);

      const utility = this.agent.config.utility;

      const delays = retryBackoffDelays(MAX_COMPACTION_RETRY_ATTEMPTS);
      let rawSummary: string;
      let summary: string;
      while (true) {
        if (this.cancelForGoalBudget(active, goalId)) return;
        const messagesToCompact = originalHistory.slice(0, compactedCount);
        const microCompacted = this.agent.microCompaction.compact(messagesToCompact);
        const messages = [
          ...project(microCompacted),
          {
            role: 'user',
            content: [
              {
                type: 'text',
                text: COMPACTION_INSTRUCTION(data.instruction),
              },
            ],
            toolCalls: [],
          } satisfies Message,
        ];
        class TruncatedError extends Error {}
        try {
          const response = await this.agent.generate(
            utility.provider,
            COMPACTION_SYSTEM_PROMPT,
            [],
            messages,
            undefined,
            { signal, [GENERATE_MODEL_ALIAS]: utility.model } as Parameters<Agent['generate']>[5],
          );
          if (response.usage !== null) {
            this.agent.usage.record(utility.model, response.usage);
            if (goalId !== undefined) {
              await this.agent.goal.recordTokenUsageForGoal(
                goalId,
                grandTotal(response.usage),
              );
            }
          }
          signal.throwIfAborted();
          if (response.finishReason === 'truncated') {
            throw new TruncatedError();
          }
          rawSummary = extractCompactionSummary(response);
          summary = this.postProcessSummary(stripMemoryMemoBlocks(rawSummary));
          break;
        } catch (error) {
          if (error instanceof APIContextOverflowError || error instanceof TruncatedError) {
            const nextCount = this.strategy.reduceCompactOnOverflow(messagesToCompact);
            if (nextCount >= compactedCount) {
              throw error;
            }
            compactedCount = nextCount;
          }
          else if (!isRetryableGenerateError(error)) {
            throw error;
          }
          if (this.cancelForGoalBudget(active, goalId)) return;
          if (retryCount + 1 >= MAX_COMPACTION_RETRY_ATTEMPTS) {
            throw error;
          }
          await sleepForRetry(delays[retryCount]!, signal);
          retryCount += 1;
        }
      }

      const newHistory = this.agent.context.history;
      for (let i = 0; i < originalHistory.length; i++) {
        if (newHistory[i] !== originalHistory[i]) {
          this.markCanceled('上下文已被更改（如 /revoke），压缩已取消', active);
          return undefined;
        }
      }

      // The unchanged prefix check deliberately permits messages appended
      // while summarization is in flight. They are retained by
      // ContextMemory.applyCompaction, so they must also contribute to the
      // resulting token count.
      const recent = newHistory.slice(compactedCount);
      const tokensAfter = estimateTokens(summary) + estimateTokensForMessages(recent);

      const result: CompactionResult = {
        summary,
        compactedCount,
        tokensBefore,
        tokensAfter,
      };
      const compactedHistory = this.prepareCompletion(active);
      if (compactedHistory === undefined) return;
      // Keep the worker active until both the context record and in-memory
      // replacement succeed. Otherwise an apply failure is mistaken for a
      // completed worker and silently swallowed by the catch below.
      this.agent.context.applyCompaction(result, false);
      if (!this.commitCompletion(active, compactedHistory)) return;
      this.agent.emitStatusUpdated();
      // A completed event is a state observation boundary. Publish it only
      // after the journaled context replacement is visible to consumers.
      this.agent.emitEvent({ type: 'compaction.completed', result });
      // Memo extraction must never sink the completed compaction. At this
      // point `compacting` is already null, so a throw here would miss the
      // catch below (its `this.compacting === active` guard no longer
      // matches) and vanish without even a log line.
      try {
        await this.extractAndStoreMemos(rawSummary);
      } catch (error) {
        this.agent.log.warn('Failed to extract memory memos from compaction', { error });
      }
      this.triggerPostCompactHook(data, result);

      // Compaction succeeded — reset circuit breaker
      this.consecutiveCompactionFailures = 0;
    } catch (error) {
      if (!signal.aborted && !isAbortError(error) && this.compacting === active) {
        const blockedByTurn = active.blockedByTurn;

        // Track consecutive failures for circuit breaker
        this.consecutiveCompactionFailures += 1;
        if (this.consecutiveCompactionFailures >= MAX_CONSECUTIVE_FAILURES) {
          this.agent.emitEvent({
            type: 'warning',
            message:
              `压缩连续失败 ${String(this.consecutiveCompactionFailures)} 次，已自动暂停本回合的自动压缩。使用 /compact 手动重试。`,
            code: 'compaction_circuit_open',
          });
        }

        this.agent.log.error('compaction failed', {
          code: isLmcodeError(error) ? error.code : undefined,
          error,
        });
        this.markCanceled(undefined, active);
        if (!blockedByTurn) {
          const payload =
            isLmcodeError(error) && error.code === ErrorCodes.AUTH_LOGIN_REQUIRED
              ? toLmcodeErrorPayload(error)
              : makeErrorPayload(ErrorCodes.COMPACTION_FAILED, String(error));
          this.agent.emitEvent({
            type: 'error',
            ...payload,
          });
        }
        if (blockedByTurn) {
          if (isLmcodeError(error) && error.code === ErrorCodes.AUTH_LOGIN_REQUIRED) throw error;
          throw new LmcodeError(ErrorCodes.COMPACTION_FAILED, String(error), { cause: error });
        }
      }
    }
  }

  private cancelForGoalBudget(active: ActiveCompaction, goalId: string | undefined): boolean {
    if (goalId === undefined) return false;
    const goal = this.agent.goal.getGoal().goal;
    if (goal?.goalId !== goalId) return false;
    if (!isGoalResourceBudgetReached(goal)) return false;
    this.markCanceled(GOAL_BUDGET_COMPACTION_CANCEL_REASON, active);
    return true;
  }

  private async triggerPreCompactHook(
    data: Readonly<CompactionBeginData>,
    tokenCount: number,
    signal: AbortSignal,
  ): Promise<void> {
    signal.throwIfAborted();
    await this.agent.hooks?.trigger('PreCompact', {
      matcherValue: data.source,
      signal,
      inputData: {
        trigger: data.source,
        tokenCount,
      },
    });
    signal.throwIfAborted();
  }

  private triggerPostCompactHook(
    data: Readonly<CompactionBeginData>,
    result: CompactionResult,
  ): void {
    void this.agent.hooks?.fireAndForgetTrigger('PostCompact', {
      matcherValue: data.source,
      inputData: {
        trigger: data.source,
        estimatedTokenCount: result.tokensAfter,
      },
    });
  }

  /** Extract memory memos from compaction summary and store them. */
  private async extractAndStoreMemos(summary: string): Promise<void> {
    const memoStore = this.agent.memoStore;
    if (!memoStore) {
      this.agent.log.info('Memory memo store not available, skipping extraction');
      return;
    }

    this.agent.log.info('Scanning compaction summary for memory memos', {
      summaryLen: summary.length,
    });

    const memos = parseMemoryMemos(summary);
    this.agent.log.info('Memory memo parse result', {
      memoCount: memos.length,
    });

    if (memos.length === 0) return;

    // homedir = <projectDir>/<sessionId>/agents/<agentId>
    // sessionId is the second directory up from homedir
    const sessionId = this.agent.homedir
      ? basename(dirname(dirname(this.agent.homedir)))
      : 'unknown';

    const sessionTitle = await this.agent.getSessionTitle();

    const results = await Promise.allSettled(
      memos.map((memo) => {
        memo.sourceSessionId = sessionId;
        memo.sourceSessionTitle = sessionTitle ?? '';
        memo.projectDir = this.agent.config.cwd;
        return memoStore.append(memo);
      }),
    );
    const failed = results.filter((r) => r.status === 'rejected').length;
    if (failed > 0) {
      this.agent.log.warn('Some memory memos failed to store from compaction', {
        failed,
        total: memos.length,
      });
    }

    this.agent.log.info('Extracted memory memos from compaction', {
      count: memos.length,
      sessionId,
    });
  }

  /**
   * Append the current todo list as a markdown section to the compaction
   * summary so active tasks survive compression. This mirrors kimi-code's
   * approach: without it, the todo list is lost after compaction because
   * the original messages containing it are removed from the context window.
   */
  private postProcessSummary(summary: string): string {
    const storeData = this.agent.tools.storeData();
    const todos = (storeData['todo'] as readonly TodoItem[] | undefined) ?? [];
    if (todos.length === 0) return summary;

    const lines = todos.map((t) => {
      const marker = t.status === 'done' ? 'x' : t.status === 'in_progress' ? '-' : ' ';
      return `- [${marker}] ${t.title}`;
    });
    const todoMarkdown = ['## TODO List', '', ...lines].join('\n');
    return `${summary.trim()}\n\n${todoMarkdown}`;
  }
}

function extractCompactionSummary(response: GenerateResult): string {
  const summary =
    typeof response.message.content === 'string'
      ? response.message.content
      : response.message.content.map((part) => (part.type === 'text' ? part.text : '')).join('');

  if (summary.trim().length === 0) {
    throw new APIEmptyResponseError(
      'The compaction response did not contain a non-empty summary.',
    );
  }
  return summary;
}

export const COMPACTION_INSTRUCTION = (customInstruction = ''): string =>
  renderPrompt(compactionInstructionTemplate, { customInstruction });

