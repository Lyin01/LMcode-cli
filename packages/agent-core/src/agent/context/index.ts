import { createToolMessage, type ContentPart, type Message } from '@lmcode-cli/liumir';

import type { Agent } from '..';
import type { ExecutableToolResult, LoopRecordedEvent } from '../../loop';
import { estimateTokens, estimateTokensForMessages } from '../../utils/tokens';
import type { CompactionResult } from '../compaction';
import { project } from './projector';
import { MAX_TOOL_RESULT_TOKENS, TOOL_TRUNCATION_NOTICE } from './tool-output-limits';
import {
  USER_PROMPT_ORIGIN,
  type AgentContextData,
  type ContextMessage,
  type PromptOrigin,
} from './types';

export * from './types';

const TOOL_ERROR_STATUS = '<system>ERROR: Tool execution failed.</system>';
const TOOL_EMPTY_STATUS = '<system>Tool output is empty.</system>';
const TOOL_EMPTY_ERROR_STATUS =
  '<system>ERROR: Tool execution failed. Tool output is empty.</system>';
const TOOL_OUTPUT_EMPTY_TEXT = 'Tool output is empty.';

export interface ContextMemorySnapshot {
  readonly history: readonly ContextMessage[];
  readonly tokenCount: number;
  readonly tokenCountCoveredMessageCount: number;
  readonly openSteps: ReadonlyMap<string, ContextMessage>;
  readonly pendingToolResultIds: ReadonlySet<string>;
  readonly deferredMessages: readonly ContextMessage[];
  readonly revision: number;
}

export function createSystemReminderMessage(
  content: string,
  origin: PromptOrigin,
): ContextMessage {
  return {
    role: 'user',
    content: [{ type: 'text', text: `<system-reminder>\n${content}\n</system-reminder>` }],
    toolCalls: [],
    origin,
  };
}

export class ContextMemory {
  private _history: ContextMessage[] = [];
  private _tokenCount = 0;
  private tokenCountCoveredMessageCount = 0;
  private openSteps: Map<string, ContextMessage> = new Map();
  private pendingToolResultIds = new Set<string>();
  private deferredMessages: ContextMessage[] = [];
  private _revision = 0;

  constructor(protected readonly agent: Agent) {}

  snapshot(): ContextMemorySnapshot {
    return {
      history: [...this._history],
      tokenCount: this._tokenCount,
      tokenCountCoveredMessageCount: this.tokenCountCoveredMessageCount,
      openSteps: new Map(this.openSteps),
      pendingToolResultIds: new Set(this.pendingToolResultIds),
      deferredMessages: [...this.deferredMessages],
      revision: this._revision,
    };
  }

  restore(snapshot: ContextMemorySnapshot): void {
    this._history = [...snapshot.history];
    this._tokenCount = snapshot.tokenCount;
    this.tokenCountCoveredMessageCount = snapshot.tokenCountCoveredMessageCount;
    this.openSteps = new Map(snapshot.openSteps);
    this.pendingToolResultIds = new Set(snapshot.pendingToolResultIds);
    this.deferredMessages = [...snapshot.deferredMessages];
    this._revision = snapshot.revision;
  }

  appendUserMessage(
    content: readonly ContentPart[],
    origin: PromptOrigin = USER_PROMPT_ORIGIN,
  ): void {
    this.appendMessage({
      role: 'user',
      content: [...content],
      toolCalls: [],
      origin,
    });
  }

  appendSystemReminder(content: string, origin: PromptOrigin): void {
    this.appendMessage(createSystemReminderMessage(content, origin));
  }

  /**
   * Refresh a message object created during wire replay without adding a new
   * record. AgentRecords rewrites the replayed wire after this mutation, so
   * compaction record counts and message ordering remain unchanged.
   */
  replaceReplayedMessageContent(
    message: ContextMessage,
    content: readonly ContentPart[],
  ): boolean {
    if (sameContent(message.content, content)) return false;

    const historyIndex = this._history.indexOf(message);
    const previousTokens =
      historyIndex >= 0 && historyIndex < this.tokenCountCoveredMessageCount
        ? estimateTokensForMessages([message])
        : 0;

    message.content.splice(0, message.content.length, ...content);

    if (historyIndex >= 0) {
      if (historyIndex < this.tokenCountCoveredMessageCount) {
        this._tokenCount = Math.max(
          0,
          this._tokenCount - previousTokens + estimateTokensForMessages([message]),
        );
      }
      this._revision += 1;
    }
    return true;
  }

  clear(): void {
    this.agent.records.logRecord({ type: 'context.clear' });
    this._history = [];
    this._tokenCount = 0;
    this.tokenCountCoveredMessageCount = 0;
    this.openSteps.clear();
    this.pendingToolResultIds.clear();
    this.deferredMessages = [];
    this.agent.microCompaction.reset();
    this.agent.sessionMemory.clear();
    this._revision += 1;
    this.agent.goal.onContextClear();
    this.agent.injection.onContextClear();
    this.agent.emitStatusUpdated();
  }

  /**
   * Remove the last N user-prompt turns from the conversation history.
   * This is the core of the `/undo` command: it walks the history backward,
   * removes all messages belonging to each undone turn, and adjusts token
   * accounting and injection positions.
   */
  undo(count: number): void {
    if (count <= 0 || this._history.length === 0) return;

    this.agent.records.logRecord({ type: 'context.undo', count });

    let removedUserCount = 0;
    let removedMessageCount = 0;
    let lowestRemovedIndex = this._history.length;
    let stoppedAtBoundary = false;
    for (let i = this._history.length - 1; i >= 0; i--) {
      const message = this._history[i];
      if (message === undefined) continue;
      // Don't cross injection or compaction summary boundaries.
      if (message.origin?.kind === 'injection') continue;
      if (message.origin?.kind === 'compaction_summary') {
        stoppedAtBoundary = true;
        break;
      }

      this._history.splice(i, 1);
      removedMessageCount += 1;
      if (i < lowestRemovedIndex) lowestRemovedIndex = i;
      this.agent.goal.onContextMessageRemoved(i);
      this.agent.injection.onContextMessageRemoved(i);

      if (i < this.tokenCountCoveredMessageCount) {
        this.tokenCountCoveredMessageCount--;
        // Clamp to zero — the real token count from API usage can differ
        // from estimates, and subtraction could otherwise go negative.
        this._tokenCount = Math.max(
          0,
          this._tokenCount - estimateTokensForMessages([message]),
        );
      }

      if (isRealUserPrompt(message)) {
        removedUserCount++;
        if (removedUserCount >= count) break;
      }
    }

    this.openSteps.clear();
    this.pendingToolResultIds.clear();
    this.deferredMessages = [];
    if (removedMessageCount > 0) {
      this.agent.microCompaction.reset(lowestRemovedIndex);
      this._revision += 1;
    }
    this.agent.emitStatusUpdated();

    if (!this.agent.records.restoring && (stoppedAtBoundary || removedUserCount < count)) {
      // Throw nothing — this is a best-effort operation.  If there aren't
      // enough user prompts to undo, we just undo what we can and stop.
    }
  }

  applyCompaction(summary: CompactionResult, emitStatus: boolean = true): void {
    this.agent.records.logRecord({
      type: 'context.apply_compaction',
      ...summary,
    });
    const liveOpenSteps = [...this.openSteps.entries()];
    this._history = [
      {
        role: 'assistant',
        content: [{ type: 'text', text: summary.summary }],
        toolCalls: [],
        origin: { kind: 'compaction_summary' },
      },
      ...this._history.slice(summary.compactedCount),
    ];
    this.openSteps.clear();
    // Compaction may finish while a later step is still streaming. Restore
    // open-step tracking only for placeholders that remained in the suffix.
    // Placeholders that were in the compacted prefix stay summarized — pushing
    // them back would leave a second assistant turn after the summary.
    for (const [uuid, message] of liveOpenSteps) {
      if (this._history.includes(message)) this.openSteps.set(uuid, message);
    }
    this.flushDeferredMessagesIfToolExchangeClosed();
    this._tokenCount = summary.tokensAfter;
    this.tokenCountCoveredMessageCount = this._history.length;
    // The micro cutoff was computed against the pre-compaction history
    // length; keeping it would truncate the tool results this compaction
    // deliberately preserved.
    this.agent.microCompaction.reset();
    this.agent.sessionMemory.markCompacted();
    this.agent.goal.onContextCompacted(summary.compactedCount);
    this.agent.injection.onContextCompacted(summary.compactedCount);
    this._revision += 1;
    if (emitStatus) this.agent.emitStatusUpdated();
  }

  data(): AgentContextData {
    return {
      history: this.history,
      tokenCount: this.tokenCount,
    };
  }

  get tokenCount(): number {
    return this._tokenCount;
  }

  get coveredMessageCount(): number {
    return this.tokenCountCoveredMessageCount;
  }

  get tokenCountWithPending(): number {
    const pendingMessages = this._history.slice(this.tokenCountCoveredMessageCount);
    // The pending suffix can begin with a valid tool result whose assistant
    // call is already covered by the provider usage snapshot. Projecting the
    // suffix in isolation would misclassify that result as orphaned.
    return this._tokenCount + estimateTokensForMessages(pendingMessages);
  }

  get history(): readonly ContextMessage[] {
    return this._history;
  }

  get revision(): number {
    return this._revision;
  }

  get messages(): Message[] {
    // Apply micro-compaction before projecting: old tool results are
    // truncated to a short marker, freeing context tokens without an
    // LLM call.  Detect() is a no-op when the feature flag is off.
    this.agent.microCompaction.detect();
    return project(this.agent.microCompaction.compact(this.history));
  }

  appendLoopEvent(event: LoopRecordedEvent): void {
    this.agent.records.logRecord({
      type: 'context.append_loop_event',
      event,
    });
    switch (event.type) {
      case 'step.begin': {
        const message: ContextMessage = {
          role: 'assistant',
          content: [],
          toolCalls: [],
        };
        this.pushHistory(message);
        this.openSteps.set(event.uuid, message);
        this._revision += 1;
        return;
      }
      case 'step.end': {
        const openStep = this.openSteps.get(event.uuid);
        this.openSteps.delete(event.uuid);
        if (event.usage !== undefined) {
          const openStepIndex = openStep === undefined ? -1 : this._history.indexOf(openStep);
          this._tokenCount =
            event.usage.inputCacheRead +
            event.usage.inputCacheCreation +
            event.usage.inputOther +
            event.usage.output;
          this.tokenCountCoveredMessageCount =
            openStepIndex === -1 ? this._history.length : openStepIndex + 1;
          this.agent.microCompaction.markUsageMeasured();
        }
        this.flushDeferredMessagesIfToolExchangeClosed();
        this._revision += 1;
        return;
      }
      case 'content.part': {
        const openStep = this.ensureOpenStep(event.stepUuid);
        openStep.content.push(event.part);
        this._revision += 1;
        return;
      }
      case 'tool.call': {
        const openStep = this.ensureOpenStep(event.stepUuid);
        openStep.toolCalls.push({
          type: 'function',
          id: event.toolCallId,
          name: event.name,
          arguments: event.args === undefined ? null : JSON.stringify(event.args),
        });
        this.pendingToolResultIds.add(event.toolCallId);
        this._revision += 1;
        return;
      }
      case 'tool.result': {
        const message = createToolMessage(event.toolCallId, toolResultOutputForModel(event.result));
        this.pushHistory({
          ...message,
          role: 'tool',
          isError: event.result.isError,
        });
        this.pendingToolResultIds.delete(event.toolCallId);
        this.flushDeferredMessagesIfToolExchangeClosed();
        this._revision += 1;
        return;
      }
    }
  }

  appendMessage(message: ContextMessage): void {
    this.agent.records.logRecord({
      type: 'context.append_message',
      message,
    });
    if (this.hasOpenToolExchange()) {
      this.deferredMessages.push(message);
      this._revision += 1;
      return;
    }
    this.pushHistory(message);
    this._revision += 1;
  }

  private flushDeferredMessagesIfToolExchangeClosed(): void {
    if (this.pendingToolResultIds.size > 0 || this.deferredMessages.length === 0) {
      return;
    }
    this.pushHistory(...this.deferredMessages);
    this.deferredMessages = [];
  }

  /**
   * A content.part / tool.call must land on an assistant placeholder. If the
   * matching step.begin was lost (compaction finishing mid-stream, WAL replay
   * without the begin envelope, provider flush after step.end), open a new
   * placeholder instead of failing the whole turn.
   */
  private ensureOpenStep(stepUuid: string): ContextMessage {
    const existing = this.openSteps.get(stepUuid);
    if (existing !== undefined) return existing;

    this.agent.log.warn('context opened a missing step for streamed content', {
      stepUuid,
    });
    const message: ContextMessage = {
      role: 'assistant',
      content: [],
      toolCalls: [],
    };
    this.pushHistory(message);
    this.openSteps.set(stepUuid, message);
    return message;
  }

  private hasOpenToolExchange(): boolean {
    return this.pendingToolResultIds.size > 0;
  }

  private pushHistory(...messages: ContextMessage[]): void {
    this._history.push(...messages);
    for (const message of messages) {
      if (message.origin?.kind === 'background_task') {
        this.agent.background.markDeliveredNotification(message.origin);
      }
      this.agent.replayBuilder.push({
        type: 'message',
        message,
      });
    }
  }
}

function sameContent(
  current: readonly ContentPart[],
  next: readonly ContentPart[],
): boolean {
  if (current.length !== next.length) return false;
  return current.every((part, index) => JSON.stringify(part) === JSON.stringify(next[index]));
}

function toolResultOutputForModel(result: ExecutableToolResult): string | ContentPart[] {
  const output = result.output;
  if (typeof output === 'string') {
    if (result.isError === true) {
      if (output.length === 0) return TOOL_EMPTY_ERROR_STATUS;
      if (output.trimStart().startsWith('<system>ERROR:')) return output;
      return truncateToolOutput(`${TOOL_ERROR_STATUS}\n${output}`);
    }
    if (isEmptyOutputText(output)) return TOOL_EMPTY_STATUS;
    return truncateToolOutput(output);
  }

  if (output.length === 0) {
    return [
      {
        type: 'text',
        text: result.isError === true ? TOOL_EMPTY_ERROR_STATUS : TOOL_EMPTY_STATUS,
      },
    ];
  }
  if (result.isError === true) {
    return [{ type: 'text', text: TOOL_ERROR_STATUS }, ...truncateContentParts(output)];
  }
  return truncateContentParts(output);
}

/** Return the prefix slice of `text` that fits within `budget` estimated tokens. */
function slicePrefixByTokens(text: string, budget: number): string {
  if (budget <= 0) return '';
  let tokens = 0;
  let i = 0;
  while (i < text.length) {
    const cp = text.codePointAt(i)!;
    const step = cp > 0xffff ? 2 : 1;
    const chTokens = cp <= 127 ? 0.25 : 1;
    if (tokens + chTokens > budget) break;
    tokens += chTokens;
    i += step;
  }
  return text.slice(0, i);
}

/** Return the suffix slice of `text` that fits within `budget` estimated tokens. */
function sliceSuffixByTokens(text: string, budget: number): string {
  if (budget <= 0) return '';
  let tokens = 0;
  let i = text.length;
  while (i > 0) {
    let start = i - 1;
    const code = text.charCodeAt(start);
    // Step back onto the high surrogate if this is a valid surrogate pair.
    if (code >= 0xdc00 && code <= 0xdfff && start > 0) {
      const prev = text.charCodeAt(start - 1);
      if (prev >= 0xd800 && prev <= 0xdbff) start -= 1;
    }
    const cp = text.codePointAt(start)!;
    const chTokens = cp <= 127 ? 0.25 : 1;
    if (tokens + chTokens > budget) break;
    tokens += chTokens;
    i = start;
  }
  return text.slice(i);
}

/** Truncate a plain-text tool output that exceeds MAX_TOOL_RESULT_TOKENS.
 *  Uses head+tail truncation (70% head / 30% tail) so trailing exit codes,
 *  test failure summaries, and `<system>` footers (e.g. Read Anchor) survive. */
function truncateToolOutput(text: string): string {
  if (estimateTokens(text) <= MAX_TOOL_RESULT_TOKENS) return text;
  const noticeTokens = estimateTokens(TOOL_TRUNCATION_NOTICE);
  const budget = MAX_TOOL_RESULT_TOKENS - noticeTokens;
  if (budget <= 0) return TOOL_TRUNCATION_NOTICE.trim();

  const headBudget = Math.floor(budget * 0.7);
  const tailBudget = budget - headBudget;
  const head = slicePrefixByTokens(text, headBudget);
  const tail = sliceSuffixByTokens(text, tailBudget);
  if (head.length + tail.length >= text.length) return text;
  return `${head}${TOOL_TRUNCATION_NOTICE}\n${tail}`;
}

/** Truncate oversized text parts in a ContentPart array while preserving all
 *  non-text media parts (even those appearing after an oversized text block). */
function truncateContentParts(parts: readonly ContentPart[]): ContentPart[] {
  let totalTokens = 0;
  for (const p of parts) {
    if (p.type === 'text') totalTokens += estimateTokens(p.text);
  }
  if (totalTokens <= MAX_TOOL_RESULT_TOKENS) return [...parts];

  const noticeTokens = estimateTokens(TOOL_TRUNCATION_NOTICE);
  const budget = MAX_TOOL_RESULT_TOKENS - noticeTokens;
  if (budget <= 0) {
    return [
      { type: 'text', text: TOOL_TRUNCATION_NOTICE.trim() },
      ...parts.filter((p) => p.type !== 'text'),
    ];
  }

  const result: ContentPart[] = [];
  let used = 0;
  let textExhausted = false;
  for (const p of parts) {
    if (p.type !== 'text') {
      result.push(p);
      continue;
    }
    if (textExhausted) continue;
    const partTokens = estimateTokens(p.text);
    if (used + partTokens <= budget) {
      result.push(p);
      used += partTokens;
    } else {
      const kept = slicePrefixByTokens(p.text, budget - used);
      if (kept.length > 0) result.push({ type: 'text', text: kept });
      result.push({ type: 'text', text: TOOL_TRUNCATION_NOTICE });
      textExhausted = true;
    }
  }
  if (!textExhausted) {
    result.push({ type: 'text', text: TOOL_TRUNCATION_NOTICE });
  }
  return result;
}

function isEmptyOutputText(output: string): boolean {
  return output.length === 0 || output.trim() === TOOL_OUTPUT_EMPTY_TEXT;
}

/**
 * Determines whether a context message counts as a "user prompt" for undo
 * anchoring.  Regular user messages and user-triggered skill activations
 * both count; injections, system reminders, and model-triggered skills don't.
 */
function isRealUserPrompt(message: ContextMessage): boolean {
  if (message.role !== 'user') return false;
  const origin = message.origin;
  if (origin === undefined || origin.kind === 'user') return true;
  if (origin.kind === 'skill_activation') {
    return origin.trigger === 'user-slash';
  }
  return false;
}
