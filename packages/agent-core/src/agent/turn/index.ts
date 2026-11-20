import {
  APIContextOverflowError,
  grandTotal as liumirGrandTotal,
  type ContentPart,
  type Message,
  type TokenUsage,
} from '@lmcode-cli/liumir';

import { existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';

import type { Agent } from '..';
import {
  ErrorCodes,
  type LmcodeErrorPayload,
  isLmcodeError,
  makeErrorPayload,
  toLmcodeErrorPayload,
} from '#/errors';
import { isAbortError, isMaxStepsExceededError } from '../../loop/errors';
import {
  createLoopEventDispatcher,
  runTurn,
  type ExecutableToolResult,
  type LoopEvent,
  type LoopRecordedEvent,
  type LoopTurnStopReason,
} from '../../loop/index';
import type { ExecutableToolOutput } from '../../loop/types';
import type { AgentEvent, TurnEndedEvent } from '../../rpc';
import {
  abortable,
  createDeadlineAbortSignal,
  userCancellationReason,
} from '../../utils/abort';
import { USER_PROMPT_ORIGIN, type ContextMessage, type PromptOrigin } from '../context';
import { GOAL_BUDGET_REACHED_REASON, isGoalResourceBudgetReached } from '../goal';
import type { UsageRecordScope } from '../usage';
import { renderUserPromptHookBlockResult, renderUserPromptHookResult } from '../../session/hooks';
import { isBlobContentHash } from '../records/blobref';
import { ToolCallDeduplicator } from './tool-dedup';
import CRITIC_SYSTEM_PROMPT from './critic-system.md';
import SPEC_CRITIC_CONTINUATION_PROMPT from './spec-critic-continuation.md';
import SPEC_CRITIC_SYSTEM_PROMPT from './spec-critic-system.md';
import THINKING_TRUNCATED_CONTINUATION_PROMPT from './thinking-truncated-continuation.md';
import VISUAL_AUDITOR_SYSTEM_PROMPT from './visual-auditor-system.md';
import { resolveRealPathAccessPath } from '../../tools/policies/path-access';
import {
  MAX_SELF_HEALING_SOURCE_BYTES,
  validateFileSyntaxWithScreenshots,
} from '../../utils/self-healing';

interface ActiveTurn {
  controller: AbortController;
  promise: Promise<TurnEndResult>;
}

interface BufferedSteer {
  readonly input: readonly ContentPart[];
  readonly origin: PromptOrigin;
}

function isTextOnlyContent(content: readonly ContentPart[]): boolean {
  return content.length > 0 && content.every((part) => part.type === 'text');
}

function steerMatchesMessage(steer: BufferedSteer, message: ContextMessage): boolean {
  if (message.role !== 'user') return false;
  if (JSON.stringify(steer.origin) !== JSON.stringify(message.origin)) return false;
  if (steer.input.length !== message.content.length) return false;
  if (!isTextOnlyContent(steer.input) || !isTextOnlyContent(message.content)) return false;
  return steer.input.every((part, index) => {
    const other = message.content[index];
    return part.type === 'text' && other?.type === 'text' && part.text === other.text;
  });
}

export interface TurnEndResult {
  readonly event: TurnEndedEvent;
  readonly stopReason?: LoopTurnStopReason;
}

const GOAL_CONTINUATION_PROMPT = [
  'Continue working toward the active goal.',
  'Keep the self-audit brief. Do not explore unrelated interpretations once the goal can be',
  'decided. If the objective is simple, already answered, impossible, unsafe, or contradictory,',
  'do not run another goal turn. Explain briefly if useful, then call UpdateGoal with `complete`',
  'or `blocked` in the same turn. Otherwise, weigh the objective and any completion criteria',
  'against the work done so far. Goal mode is iterative: do one coherent slice of work, then',
  'reassess. Call UpdateGoal with `complete` only when all required work is done, any stated',
  'validation has passed, and there is no useful next action. Do not mark complete after only',
  'producing a plan, summary, first pass, or partial result. If an external condition or required',
  'user input prevents progress, or the objective cannot be completed as stated, call UpdateGoal',
  'with `blocked`. Otherwise keep going — use the existing conversation context and your tools,',
  'and do not ask the user for input unless a real blocker prevents progress.',
].join(' ');

const GOAL_CONTINUATION_ORIGIN: PromptOrigin = {
  kind: 'system_trigger',
  name: 'goal_continuation',
};

const GOAL_CHANGED_TOOL_RESULT: ExecutableToolResult = {
  isError: true,
  output: 'Tool skipped because the active goal changed after the model request started.',
  stopTurn: true,
};

const SPEC_CRITIC_MAX_REQUEST_CHARS = 32_000;
const SPEC_CRITIC_MAX_RESPONSE_CHARS = 16_000;
const SPEC_CRITIC_MAX_VALIDATION_CHARS = 8_000;
const SPEC_CRITIC_MAX_FILES = 80;
const SPEC_CRITIC_MAX_COMPLETION_TOKENS = 8_192;
const DIRECT_ANSWER_REVIEW_MIN_LENGTH = 20;
const DIRECT_ANSWER_FIDELITY_MAX_CONTINUATIONS = 3;
const DEFAULT_MAX_POST_WRITE_REVIEWS_PER_TURN = 2;
const POST_WRITE_STAGE_TIMEOUT_MS = 30_000;

async function withPostWriteStageDeadline<T>(
  sourceSignal: AbortSignal,
  review: (signal: AbortSignal) => Promise<T>,
): Promise<T> {
  const deadline = createDeadlineAbortSignal(sourceSignal, POST_WRITE_STAGE_TIMEOUT_MS);
  try {
    return await abortable(review(deadline.signal), deadline.signal);
  } catch (error) {
    if (sourceSignal.aborted) sourceSignal.throwIfAborted();
    if (deadline.timedOut()) {
      throw new Error('Automatic post-write stage timed out after 30 seconds', { cause: error });
    }
    if (isAbortError(error)) {
      throw new Error('Automatic post-write stage was aborted unexpectedly', { cause: error });
    }
    throw error;
  } finally {
    deadline.clear();
  }
}

const DIRECT_ANSWER_OBSERVABLE_OR_CONTROL_PATTERN =
  /(?:\u53ef\u5206\u8fa8|\u624b\u611f|\u80fd\u6478\u51fa|\u53ef\u6478\u51fa|\u80fd\u770b\u5230|\u770b\u5f97\u89c1|\u53ef\u89c2\u5bdf|\u53ef\u68c0\u6d4b|\u53ef\u9009\u62e9|\u80fd\u9009\u62e9|\u53ef\u63a7\u5236|\u63d0\u524d\u51b3\u5b9a)/u;
const DIRECT_ANSWER_GUARANTEE_PATTERN =
  /(?:\u6700\u5c11|\u6700\u591a|\u4fdd\u8bc1|\u5fc5\u7136|\u4e00\u5b9a|\u65e0\u8bba|\u81f3\u5c11|\u81f3\u591a)/u;
const DIRECT_ANSWER_DRAWING_OR_SAMPLING_PATTERN =
  /(?:\u6478\u51fa|\u53d6\u51fa|\u62bd\u53d6|\u62ff\u51fa|\u7cd6\u679c|\u888b\u5b50|draw|pick|sample)/iu;
const DIRECT_ANSWER_ATTRIBUTE_DECISION_PATTERN =
  /(?:\br\b[\s\S]*\bs\b|\bs\b[\s\S]*\br\b|\u5706\u5f62[\s\S]*\u4e94\u89d2\u661f|\u4e94\u89d2\u661f[\s\S]*\u5706\u5f62|\u6309\u5f62\u72b6|\u5206\u522b\u53d6)/iu;
const ACTION_MODEL_NAME = '\u884c\u52a8\u6a21\u578b';
const ACTION_MODEL_LABEL = `${ACTION_MODEL_NAME}\uff1a`;
const DRAW_BY_ATTRIBUTE_EXAMPLE =
  '\u53d6 r \u4e2a\u5706\u5f62\u3001s \u4e2a\u4e94\u89d2\u661f\u5f62';
const DIRECT_ANSWER_REQUIREMENT_REMINDER = [
  'Requirement-fidelity reminder for this answer:',
  '- The user request contains observable/controllable conditions and a guarantee/minimum style question.',
  `- Before solving, write "${ACTION_MODEL_LABEL}..." and identify what can be controlled versus what remains random.`,
  `- For drawing/sampling problems, if an attribute can be distinguished by touch/observation, solve over separate decision counts such as "${DRAW_BY_ATTRIBUTE_EXAMPLE}"; do not collapse the whole population into one fully blind pool.`,
  '- Use variables for those decision counts, derive the guarantee conditions per observable class, then minimize the total.',
  '- If the blind-pool answer differs from the controllable-strategy answer, use the controllable strategy and briefly explain why.',
  'Do not mention this reminder itself.',
].join('\n');
const DIRECT_ANSWER_REQUIREMENT_GAP_PROMPT = [
  'Requirement-fidelity check: the answer above does not visibly account for an observable/controllable condition in the original request.',
  `Re-solve from scratch. Start with "${ACTION_MODEL_LABEL}" and separate what the user can control from what remains random.`,
  `For drawing/sampling problems, if an attribute is distinguishable by touch/observation, use separate decision counts such as "${DRAW_BY_ATTRIBUTE_EXAMPLE}" instead of one blind-pool count.`,
  'Set variables for those counts, derive the guarantee conditions per observable class, and minimize their sum.',
  'A max-unsafe-set / 28+1 style blind-pool answer is not valid when the observable attribute can be selected or controlled.',
  'Do not defend the previous blind-pool answer if the controllable-strategy model changes the result.',
].join('\n');

export class TurnFlow {
  private steerBuffer: BufferedSteer[] = [];
  private turnId = -1;
  private activeTurn: 'resuming' | ActiveTurn | null = null;
  private readonly currentStepByTurn = new Map<number, number>();
  private currentStep = 0;

  constructor(protected readonly agent: Agent) {}

  // Returns the new turnId, or null if the turn was marked as resuming.
  prompt(input: readonly ContentPart[], origin: PromptOrigin = USER_PROMPT_ORIGIN): number | null {
    this.agent.records.logRecord({
      type: 'turn.prompt',
      input,
      origin,
    });
    return this.launch(this.degradeImagesForModel(input), origin);
  }

  // Returns the new turnId, or null if the input was buffered as a steer
  // message or the turn was marked as resuming.
  steer(input: readonly ContentPart[], origin: PromptOrigin = USER_PROMPT_ORIGIN): number | null {
    this.agent.records.logRecord({
      type: 'turn.steer',
      input,
      origin,
    });
    const degraded = this.degradeImagesForModel(input);
    if (this.activeTurn) {
      this.steerBuffer.push({ input: degraded, origin });
      return null;
    }
    return this.launch(degraded, origin);
  }

  /**
   * 当模型没有视觉能力（image_in=false）时，把用户输入里的图片 part 落盘到
   * 会话 attachments 目录，并在文本中提示 agent 用 visual-mcp 查看。
   *
   * 背景：粘贴图片在桌面端/CLI 会以 image_url part 进入输入，序列化后发给
   * provider。若模型不支持图像（如 DeepSeek V4 Flash），远端代理会丢弃图片
   * 或替换成占位符（表现为 `[Unsupported Image]`），模型永远看不到内容。
   * 这里在本地把图片保存为可读文件，让无视觉模型也能通过 visual-mcp 这类
   * 视觉 MCP 工具补上「看图」能力。
   *
   * 有视觉能力的模型（image_in=true）原样返回，不做任何处理。
   */
  private degradeImagesForModel(input: readonly ContentPart[]): readonly ContentPart[] {
    const capabilities = this.agent.config.modelCapabilities;
    if (capabilities.image_in) return input;

    let hasImage = false;
    for (const part of input) {
      if (part.type === 'image_url') {
        hasImage = true;
        break;
      }
    }
    if (!hasImage) return input;

    const kept: ContentPart[] = [];
    const savedPaths: string[] = [];
    for (const part of input) {
      if (part.type !== 'image_url') {
        kept.push(part);
        continue;
      }
      const filePath = this.persistImagePart(part);
      if (filePath !== null) savedPaths.push(filePath);
    }

    if (savedPaths.length === 0) {
      // 一张都没保存成功：保留原输入（至少记录还在，供有视觉的重放场景使用）
      return kept.length > 0 ? kept : input;
    }

    const note: ContentPart = {
      type: 'text',
      text:
        `[用户粘贴了 ${savedPaths.length} 张图片。当前模型无视觉能力，图片未随消息发送，已保存到：\n` +
        savedPaths.map((p) => `- ${p}`).join('\n') +
        `\n如需查看图片内容，请调用 visual-mcp 的 analyze_image 工具，传入上述文件路径（每张图一次调用）。]`,
    };
    kept.push(note);
    return kept;
  }

  /** 图片 MIME → 扩展名 */
  private static readonly IMAGE_MIME_TO_EXT: Record<string, string> = {
    'image/png': '.png',
    'image/jpeg': '.jpg',
    'image/gif': '.gif',
    'image/webp': '.webp',
  };

  /**
   * 把 image_url part 的图片（data URL 或 blobref）落盘到
   * `<homedir>/attachments/<name>`，返回绝对路径；失败返回 null。
   */
  private persistImagePart(part: Extract<ContentPart, { type: 'image_url' }>): string | null {
    const homedir = this.agent.homedir;
    if (!homedir) return null;

    const url = part.imageUrl.url;
    let mime = 'image/png';
    let buffer: Buffer;

    if (url.startsWith('blobref:')) {
      const rest = url.slice('blobref:'.length);
      const semi = rest.indexOf(';');
      if (semi === -1) return null;
      mime = rest.slice(0, semi);
      const hash = rest.slice(semi + 1);
      if (!isBlobContentHash(hash)) return null;
      try {
        buffer = readFileSync(join(homedir, 'blobs', hash));
      } catch {
        return null;
      }
    } else {
      const match = /^data:([^;]+);base64,(.+)$/.exec(url);
      if (match === null) return null;
      mime = match[1] ?? 'image/png';
      buffer = Buffer.from(match[2] ?? '', 'base64');
      if (buffer.length === 0) return null;
    }

    const ext = TurnFlow.IMAGE_MIME_TO_EXT[mime] ?? '.png';
    const rawName = typeof part.imageUrl.id === 'string' ? part.imageUrl.id : 'pasted-image';
    const baseName = rawName.replace(/\.[a-z0-9]+$/i, '').replace(/[^a-zA-Z0-9._-]/g, '_').slice(0, 80) || 'pasted-image';

    const dir = join(homedir, 'attachments');
    try {
      mkdirSync(dir, { recursive: true });
    } catch {
      return null;
    }

    let target = join(dir, `${baseName}${ext}`);
    let suffix = 1;
    while (existsSync(target)) {
      target = join(dir, `${baseName}-${suffix}${ext}`);
      suffix += 1;
    }
    try {
      writeFileSync(target, buffer);
    } catch {
      return null;
    }
    return target;
  }

  private launch(input: readonly ContentPart[], origin: PromptOrigin): number | null {
    if (this.activeTurn) {
      this.agent.emitEvent({
        type: 'error',
        ...makeErrorPayload(
          'turn.agent_busy',
          `Cannot launch a new turn while another turn (ID ${this.turnId}) is active`,
          { details: { turnId: this.turnId } },
        ),
      });
      return null;
    }

    // Initialize dream tracker and record new session on first turn.
    // Subagents share the same dream-lock.json — counting their first turns
    // as sessions would inflate the consolidation reminder counter.
    if (this.turnId === -1 && this.agent.type === 'main') {
      void this.agent.dreamTracker.init().then(() =>
        this.agent.dreamTracker.recordNewSession(),
      );
    }

    // Per-turn setup (usage window, `turn.started`, appending the prompt)
    // lives in `runOneTurn`, so a goal-driven run emits a clean start/end
    // pair per continuation turn rather than one mega-turn.
    const turnId = this.allocateTurnId();
    const controller = new AbortController();
    const promise = this.turnWorker(turnId, input, origin, controller);
    this.activeTurn = { controller, promise };
    return turnId;
  }

  restorePrompt(): void {
    if (this.activeTurn) {
      return;
    }
    this.turnId += 1;
    this.activeTurn = 'resuming';
  }

  restoreSteer(input: readonly ContentPart[], origin: PromptOrigin): void {
    if (this.activeTurn) {
      this.steerBuffer.push({ input, origin });
      return;
    }
    this.turnId += 1;
    this.activeTurn = 'resuming';
  }

  cancel(turnId?: number, reason?: unknown): void {
    this.agent.records.logRecord({ type: 'turn.cancel', turnId });
    if (turnId !== undefined && turnId !== this.currentId) {
      return; // Ignore cancel for non-active turn
    }
    // A direct cancel (RPC / replay) is the user pressing stop. When the cancel
    // is propagated from an aborting signal (e.g. a subagent's deadline via
    // waitForCurrentTurn), carry that original reason instead so a timeout is
    // not mislabeled to the model as a deliberate user interruption.
    const cancelReason = reason ?? userCancellationReason();
    this.abortTurn(cancelReason);
    this.agent.subagentHost?.cancelAll(cancelReason);
  }

  get currentId() {
    return this.turnId;
  }

  get hasActiveTurn(): boolean {
    return this.activeTurn !== null && this.activeTurn !== 'resuming';
  }

  waitForCurrentTurn(signal?: AbortSignal): Promise<TurnEndResult> {
    const active = this.activeTurn;
    if (active === null || active === 'resuming') {
      return Promise.reject(new Error('No active turn'));
    }
    signal?.throwIfAborted();
    if (signal === undefined) return active.promise;

    const turnId = this.currentId;
    const onAbort = (): void => {
      this.agent.turn.cancel(turnId, signal.reason);
    };
    signal.addEventListener('abort', onAbort, { once: true });

    return abortable(active.promise, signal).finally(() => {
      signal.removeEventListener('abort', onAbort);
    });
  }

  private abortTurn(reason: unknown) {
    if (this.activeTurn !== 'resuming') {
      // The reason (a user cancellation by default, or the originating signal's
      // reason when propagated) travels as signal.reason so tools settling on
      // this signal can report a deliberate user interruption distinctly from a
      // timeout/system abort. linkAbortSignal forwards it to linked subagents.
      this.activeTurn?.controller.abort(reason);
    }
    this.activeTurn = null;
  }

  private flushSteerBuffer(): boolean {
    const steers = this.steerBuffer;
    if (steers.length === 0) return false;
    for (const steer of steers) {
      this.agent.context.appendUserMessage(steer.input, steer.origin);
    }
    steers.length = 0;
    return true;
  }

  finishResume(): void {
    if (this.activeTurn === 'resuming') {
      this.activeTurn = null;
    }
    this.flushRestoredSteers();
  }

  /**
   * Replay hook: a `context.append_message` record matching a buffered steer
   * proves that steer made it into the context before the crash, so drop it
   * from the pending list instead of appending it a second time.
   */
  consumeRestoredSteer(message: ContextMessage): void {
    for (let index = 0; index < this.steerBuffer.length; index += 1) {
      const steer = this.steerBuffer[index];
      if (steer !== undefined && steerMatchesMessage(steer, message)) {
        this.steerBuffer.splice(index, 1);
        return;
      }
    }
  }

  /**
   * Steers recorded on the wire but never flushed (crash between `turn.steer`
   * and the next step boundary) would otherwise be dropped silently. Deliver
   * the text-only ones now; non-text steers cannot be matched reliably against
   * their degraded live form, so they stay dropped rather than risk duplicate
   * image messages.
   */
  private flushRestoredSteers(): void {
    const steers = this.steerBuffer;
    if (steers.length === 0) return;
    for (const steer of steers) {
      if (isTextOnlyContent(steer.input)) {
        this.agent.context.appendUserMessage(steer.input, steer.origin);
      }
    }
    steers.length = 0;
  }

  private async turnWorker(
    turnId: number,
    input: readonly ContentPart[],
    origin: PromptOrigin,
    controller: AbortController,
  ): Promise<TurnEndResult> {
    const signal = controller.signal;
    const ownsActiveTurn = (): boolean =>
      this.activeTurn !== null &&
      this.activeTurn !== 'resuming' &&
      this.activeTurn.controller.signal === signal;
    try {
      const initialGoalStatus = this.agent.goal.getGoal().goal?.status;
      if (initialGoalStatus === 'active') {
        return await this.driveGoal(turnId, input, origin, signal);
      }
      const end = await this.runOneTurn(turnId, input, origin, signal, true);
      const currentGoalStatus = this.agent.goal.getGoal().goal?.status;
      if (
        currentGoalStatus === 'active' &&
        end.event.reason !== 'cancelled' &&
        end.event.reason !== 'failed'
      ) {
        // A goal can become active by being created or resumed during this
        // standalone turn. The turn released activeTurn when it ended, so
        // re-establish it before driving the goal to keep the drive cancellable
        // and the session observably busy. Otherwise a steer/RPC/cron prompt
        // could start a concurrent turn writing to the same context.
        const drivePromise = this.driveGoal(
          this.allocateTurnId(),
          [{ type: 'text', text: GOAL_CONTINUATION_PROMPT }],
          GOAL_CONTINUATION_ORIGIN,
          signal,
        );
        this.activeTurn = { controller, promise: drivePromise };
        return await drivePromise;
      }
      return end;
    } finally {
      if (ownsActiveTurn()) {
        this.activeTurn = null;
      }
    }
  }

  /**
   * Drives an active goal as a sequence of ordinary turns. Each iteration runs
   * one full turn, then reads the goal status the model set via UpdateGoal.
   */
  private async driveGoal(
    firstTurnId: number,
    input: readonly ContentPart[],
    origin: PromptOrigin,
    signal: AbortSignal,
  ): Promise<TurnEndResult> {
    let turnId = firstTurnId;
    let turnInput = input;
    let turnOrigin = origin;
    while (true) {
      const goalBeforeTurn = this.agent.goal.getGoal().goal;
      if (goalBeforeTurn?.status === 'active' && goalBeforeTurn.budget.overBudget) {
        await this.agent.goal.markBlocked({ reason: GOAL_BUDGET_REACHED_REASON });
        const ended = await this.endGoalTurnWithoutModel(turnId, turnInput, turnOrigin);
        return { event: ended };
      }

      await this.agent.goal.incrementTurn();
      const end = await this.runOneTurn(turnId, turnInput, turnOrigin, signal, false);

      if (this.agent.isClosing) return end;

      if (end.event.reason === 'cancelled') {
        await this.agent.goal.pauseOnInterrupt({ reason: 'Paused after interruption' });
        return end;
      }
      if (end.event.reason === 'failed') {
        const reason = end.event.error?.message ?? 'Turn failed';
        await this.agent.goal.pauseActiveGoal({ reason });
        return end;
      }

      const goal = this.agent.goal.getGoal().goal;
      if (goal === null || goal.status !== 'active') {
        return end;
      }
      if (goal.budget.overBudget) {
        await this.agent.goal.markBlocked({ reason: GOAL_BUDGET_REACHED_REASON });
        return end;
      }

      turnId = this.allocateTurnId();
      turnInput = [{ type: 'text', text: GOAL_CONTINUATION_PROMPT }];
      turnOrigin = GOAL_CONTINUATION_ORIGIN;
    }
  }

  private async endGoalTurnWithoutModel(
    turnId: number,
    input: readonly ContentPart[],
    origin: PromptOrigin,
  ): Promise<TurnEndedEvent> {
    this.agent.usage.beginTurn();
    this.agent.emitEvent({ type: 'turn.started', turnId, origin });
    this.agent.context.appendUserMessage(input, origin);
    const ended: TurnEndedEvent = { type: 'turn.ended', turnId, reason: 'completed' };
    this.agent.usage.endTurn();
    this.agent.emitEvent(ended);
    return ended;
  }

  private allocateTurnId(): number {
    this.turnId += 1;
    return this.turnId;
  }

  /**
   * Runs exactly one logical turn end to end: per-turn bookkeeping,
   * `turn.started`, the prompt + goal reminder, the step loop, and `turn.ended`.
   * Goal-agnostic — the driver layers goal semantics on top. Never throws;
   * abnormal ends are mapped to a `cancelled`/`failed` `turn.ended` and returned.
   */
  private async runOneTurn(
    turnId: number,
    input: readonly ContentPart[],
    origin: PromptOrigin,
    signal: AbortSignal,
    standalone: boolean,
  ): Promise<TurnEndResult> {
    this.currentStep = 0;
    this.agent.workingSet.decay(turnId);
    this.currentStepByTurn.set(turnId, 0);
    this.agent.fullCompaction.resetForTurn();
    this.agent.injection.resetForTurn();
    this.agent.usage.beginTurn();
    this.agent.emitEvent({ type: 'turn.started', turnId, origin });
    this.agent.context.appendUserMessage(input, origin);
    const requirementReminder =
      origin.kind === 'user' ? directAnswerRequirementReminder(input) : undefined;
    if (requirementReminder !== undefined) {
      this.agent.context.appendSystemReminder(requirementReminder, {
        kind: 'injection',
        variant: 'direct_answer_requirement_fidelity',
      });
    }

    let ended: TurnEndedEvent;
    let completedStopReason: LoopTurnStopReason | undefined;
    let errorEvent: AgentEvent | undefined;
    try {
      const promptHookEnded = await this.applyUserPromptHook(
        turnId,
        input,
        origin,
        signal,
      );
      if (promptHookEnded !== undefined) {
        ended = promptHookEnded;
      } else {
        const stopReason = await this.runTurn(turnId, signal, input, origin);
        completedStopReason = stopReason;
        ended = {
          type: 'turn.ended',
          turnId,
          reason: stopReason === 'aborted' ? 'cancelled' : 'completed',
        };
      }
    } catch (error) {
      if (isAbortError(error)) {
        ended = {
          type: 'turn.ended',
          turnId,
          reason: 'cancelled',
        };
      } else {
        const summary = summarizeTurnError(error, turnId);
        this.agent.sessionMemory.recordError(
          `${summary.name}: ${summary.message}`,
          this.currentStep,
        );
        void this.agent.hooks?.fireAndForgetTrigger('StopFailure', {
          matcherValue: summary.name,
          inputData: {
            errorType: summary.name,
            errorMessage: summary.message,
          },
        });
        ended = {
          type: 'turn.ended',
          turnId,
          reason: 'failed',
          error: summary,
        };
        errorEvent = { type: 'error', ...summary };
      }
    }
    // Emit the terminal turn.ended and (for a standalone turn) release the active
    // turn in the SAME synchronous frame, so the session is observably idle the
    // instant turn.ended fires. A goal drive keeps the active turn across its
    // continuation turns and releases it in `turnWorker` instead (`standalone`
    // is false for those).
    if (this.currentId === turnId) {
      this.agent.usage.endTurn();
    }
    this.agent.emitEvent(ended);
    if (standalone && this.currentId === turnId) {
      this.activeTurn = null;
    }
    if (errorEvent !== undefined) {
      this.agent.emitEvent(errorEvent);
    }
    this.currentStepByTurn.delete(turnId);
    return {
      event: ended,
      stopReason: completedStopReason,
    };
  }

  private async applyUserPromptHook(
    turnId: number,
    input: readonly ContentPart[],
    origin: PromptOrigin,
    signal: AbortSignal,
  ): Promise<TurnEndedEvent | undefined> {
    if (origin.kind !== 'user') return undefined;
    signal.throwIfAborted();
    const promptHookResults = await this.agent.hooks?.trigger('UserPromptSubmit', {
      matcherValue: input,
      signal,
      inputData: { prompt: input },
    });
    signal.throwIfAborted();
    const blockResult = renderUserPromptHookBlockResult(promptHookResults);
    if (blockResult !== undefined) {
      this.agent.context.appendMessage({
        role: 'assistant',
        content: [{ type: 'text', text: blockResult.text }],
        toolCalls: [],
        origin: { kind: 'hook_result', event: 'UserPromptSubmit', blocked: true },
      });
      this.agent.emitEvent({
        type: 'hook.result',
        turnId,
        hookEvent: blockResult.event,
        content: blockResult.message,
        blocked: true,
      });
      return {
        type: 'turn.ended',
        turnId,
        reason: 'completed',
      };
    }

    const hookResult = renderUserPromptHookResult(promptHookResults);
    if (hookResult === undefined) return undefined;

    this.agent.context.appendUserMessage([{ type: 'text', text: hookResult.text }], {
      kind: 'hook_result',
      event: 'UserPromptSubmit',
    });
    this.agent.emitEvent({
      type: 'hook.result',
      turnId,
      hookEvent: hookResult.event,
      content: hookResult.message,
    });
    return undefined;
  }

  /**
   * Runs a one-shot spec-consistency review over the finished turn on the
   * utility model. Returns the critic's list of unaddressed requirements,
   * or `undefined` when the work passes. An inconclusive review gets one
   * main-model self-check, guarded by the same once-per-turn latch.
   */
  private async runSpecCritic(
    signal: AbortSignal,
    input: readonly ContentPart[],
    mutatedPaths: ReadonlySet<string>,
    validationLimitations: ReadonlyMap<string, string>,
  ): Promise<string | undefined> {
    const requestText = input
      .map((part) => (part.type === 'text' ? part.text : ''))
      .filter((text) => text.length > 0)
      .join('\n')
      .slice(0, SPEC_CRITIC_MAX_REQUEST_CHARS);
    if (requestText.trim().length === 0) return undefined;

    const finalText = lastAssistantText(this.agent.context.history).slice(
      0,
      SPEC_CRITIC_MAX_RESPONSE_CHARS,
    );
    const files = [...mutatedPaths].slice(0, SPEC_CRITIC_MAX_FILES).join('\n');
    const limitations = [...validationLimitations.values()]
      .join('\n')
      .slice(0, SPEC_CRITIC_MAX_VALIDATION_CHARS);

    try {
      const utility = this.agent.config.utility;
      const goalId = this.agent.goal.getActiveGoal()?.goalId;
      const thinkingProvider = utility.provider.withThinking(this.agent.config.thinkingLevel);
      const criticProvider =
        thinkingProvider.withMaxCompletionTokens?.(SPEC_CRITIC_MAX_COMPLETION_TOKENS) ??
        thinkingProvider;
      const response = await this.agent.generate(
        criticProvider,
        SPEC_CRITIC_SYSTEM_PROMPT,
        [],
        [
          {
            role: 'user',
            content: [
              {
                type: 'text',
                text: [
                  '## Original user request',
                  requestText,
                  '',
                  '## Files the agent changed',
                  files.length > 0 ? files : '(none)',
                  '',
                  '## Automatic validation evidence',
                  limitations.length > 0
                    ? limitations
                    : '(none recorded; absence is not evidence that validation ran)',
                  '',
                  '## Agent final response',
                  finalText.length > 0 ? finalText : '(no final text)',
                ].join('\n'),
              },
            ],
            toolCalls: [],
          } satisfies Message,
        ],
        undefined,
        { signal },
      );
      await this.recordTurnUtilityUsage(utility.model, goalId, response.usage);
      signal.throwIfAborted();
      const verdict = generateResultText(response).trim();
      const markerIndex = verdict.indexOf('SPEC_MISSING');
      if (markerIndex >= 0) {
        const missing = verdict
          .slice(markerIndex + 'SPEC_MISSING'.length)
          .replace(/^[:\s]+/, '')
          .trim();
        if (missing.length > 0) return missing;
      }
      // SPEC_OK, empty, or any non-protocol verdict: do not invent a
      // self-check loop. An inconclusive utility-model reply is not evidence
      // of a missed requirement.
      return undefined;
    } catch (error) {
      if (isAbortError(error)) throw error;
      this.agent.log.warn('spec critic failed; leaving the turn complete', { error });
      return undefined;
    }
  }

  private async recordTurnUtilityUsage(
    model: string,
    goalId: string | undefined,
    usage: TokenUsage | null,
    scope: UsageRecordScope = 'turn',
  ): Promise<void> {
    if (usage === null) return;
    this.agent.usage.record(model, usage, scope);
    if (goalId !== undefined) {
      await this.agent.goal.recordTokenUsageForGoal(goalId, liumirGrandTotal(usage));
    }
  }

  private async runTurn(
    turnId: number,
    signal: AbortSignal,
    input: readonly ContentPart[],
    origin: PromptOrigin,
  ): Promise<LoopTurnStopReason> {
    let stopHookContinuationUsed = false;
    // Think-only / truncated-reasoning continuation: one extra step so a
    // model that burned the output budget on thinking can emit the answer
    // or tool call instead of failing the turn.
    let thinkingTruncationContinuationUsed = false;
    // Spec-consistency critic bookkeeping: paths successfully written this
    // turn, and a once-per-turn latch so a critic that keeps finding gaps
    // cannot loop the turn forever.
    let specCriticUsed = false;
    let directAnswerFidelityContinuationCount = 0;
    let postWriteReviewsUsed = 0;
    let postWriteReviewLimitNotified = false;
    const maxPostWriteReviews =
      this.agent.lmcodeConfig?.loopControl?.maxPostWriteReviewsPerTurn ??
      DEFAULT_MAX_POST_WRITE_REVIEWS_PER_TURN;
    const specMutatedPaths = new Set<string>();
    const validationLimitations = new Map<string, string>();
    const deduper = new ToolCallDeduplicator(
      this.agent.config.cwd,
      this.agent.jian.pathClass(),
      this.agent.jian.gethome(),
    );
    let dedupContextHistory = this.agent.context.history;
    let dedupMicroCompactionRevision = this.agent.microCompaction.revision;
    let dedupHookExecutionRevision = this.agent.hooks?.executionRevision ?? 0;
    let dedupBackgroundRevision = this.agent.background.workspaceSideEffectRevision;
    const refreshDedupContext = (): void => {
      const currentContextHistory = this.agent.context.history;
      const currentMicroCompactionRevision = this.agent.microCompaction.revision;
      const currentHookExecutionRevision = this.agent.hooks?.executionRevision ?? 0;
      const currentBackgroundRevision = this.agent.background.workspaceSideEffectRevision;
      if (
        currentContextHistory !== dedupContextHistory ||
        currentMicroCompactionRevision !== dedupMicroCompactionRevision ||
        currentHookExecutionRevision !== dedupHookExecutionRevision ||
        currentBackgroundRevision !== dedupBackgroundRevision
      ) {
        deduper.clearReadCoverage();
      }
      dedupContextHistory = currentContextHistory;
      dedupMicroCompactionRevision = currentMicroCompactionRevision;
      dedupHookExecutionRevision = currentHookExecutionRevision;
      dedupBackgroundRevision = currentBackgroundRevision;
      if (
        this.agent.hooks?.hasActiveExecutions === true ||
        this.agent.background.hasActiveWorkspaceTasks
      ) {
        deduper.disableReadCoverage();
      }
    };
    await this.agent.mcp?.waitForInitialLoad(signal);
    while (true) {
      signal.throwIfAborted();
      const model = this.agent.config.model;
      const loopControl = this.agent.lmcodeConfig?.loopControl;
      let pendingStepUsage: TokenUsage | undefined;
      let stepGoalId: string | undefined;
      let stepGoalTransitionSignal: AbortSignal | undefined;
      let stepGoalCaptured = false;
      let inTurnBudgetGoalId: string | undefined;
      let inTurnBudgetStopped = false;
      const stepGoalStillActive = (): boolean =>
        this.agent.goal.getActiveGoal()?.goalId === stepGoalId;
      const detectInTurnBudgetReached = (): boolean => {
        const goal = this.agent.goal.getActiveGoal();
        if (goal === null) return false;
        if (inTurnBudgetGoalId !== undefined && goal.goalId !== inTurnBudgetGoalId) {
          inTurnBudgetGoalId = undefined;
        }
        if (isGoalResourceBudgetReached(goal)) {
          inTurnBudgetGoalId = goal.goalId;
        }
        return inTurnBudgetGoalId === goal.goalId;
      };
      const stopForInTurnBudget = async (): Promise<boolean> => {
        if (inTurnBudgetStopped) return true;
        if (!detectInTurnBudgetReached()) return false;
        const goal = this.agent.goal.getActiveGoal();
        if (goal === null || goal.goalId !== inTurnBudgetGoalId) return false;
        const blocked = await this.agent.goal.markBlocked({
          reason: GOAL_BUDGET_REACHED_REASON,
        });
        inTurnBudgetStopped = blocked?.goalId === goal.goalId;
        return inTurnBudgetStopped;
      };
      const flushPendingStepUsage = (): void => {
        if (pendingStepUsage === undefined) return;
        const usage = pendingStepUsage;
        pendingStepUsage = undefined;
        try {
          this.agent.usage.record(model, usage, 'turn');
          this.agent.usage.recordLlmStep();
        } catch {
          // Accounting observers must not replace the turn's actual result.
        }
      };
      try {
        // Snapshot the tool catalog once per turn so mid-turn config changes
        // (e.g. setActiveTools) only take effect on the next turn. Anchored
        // Bootstrap then filters this snapshot per request, so a mid-turn
        // promotion still unlocks the full turn-start catalog from request #2.
        const turnTools = this.agent.tools.loopTools;
        const result = await runTurn({
          turnId: String(turnId),
          signal,
          llm: this.agent.llm,
          buildMessages: () => this.agent.bootstrap.messages(),
          dispatchEvent: this.buildDispatchEvent(turnId, signal),
          tools: () => this.agent.bootstrap.resolvedTools(turnTools),
          log: this.agent.log,
          maxSteps: loopControl?.maxStepsPerTurn,
          maxRetryAttempts: loopControl?.maxRetriesPerStep,
          hooks: {
            beforeStep: async ({ signal: stepSignal, stepNumber }) => {
              this.flushSteerBuffer();
              if (stepGoalCaptured && !stepGoalStillActive()) return { endTurn: true };
              const goalIdBeforeCompaction = this.agent.goal.getActiveGoal()?.goalId;
              await this.agent.fullCompaction.beforeStep(stepSignal);
              if (this.agent.goal.getActiveGoal()?.goalId !== goalIdBeforeCompaction) {
                return { endTurn: true };
              }
              if (await stopForInTurnBudget()) return { endTurn: true };
              refreshDedupContext();

              // Only inject on the first step of each turn to preserve
              // the prefix-cache across steps within the same turn.
              // Session-memory, dream-suggestions, and injection-manager
              // content is turn-scoped and rarely changes mid-turn.
              if (stepNumber === 1) {
                // Inject session memory summary so the model retains context
                // after compaction strips detailed tool-call history.
                const sessionSummary = this.agent.sessionMemory.getSessionSummary();
                if (sessionSummary.length > 0) {
                  this.agent.context.appendSystemReminder(sessionSummary, {
                    kind: 'injection',
                    variant: 'session_memory',
                  });
                }

                // Suggest /dream on the first step when conditions are met.
                // Await the tracker load started at Agent construction so
                // the check reads persisted counters, not defaults. Main
                // agents only — the reminder is user-facing noise in a
                // subagent's context.
                if (this.agent.type === 'main') {
                  await this.agent.dreamTracker.init();
                  if (this.agent.dreamTracker.shouldSuggest()) {
                    this.agent.context.appendSystemReminder(
                      this.agent.dreamTracker.getSuggestionMessage(),
                      { kind: 'injection', variant: 'dream_suggestion' },
                    );
                  }
                }

                await this.agent.injection.inject();
              }

              stepGoalId = this.agent.goal.getActiveGoal()?.goalId;
              stepGoalTransitionSignal = this.agent.goal.transitionSignal;
              stepGoalCaptured = true;
              deduper.beginStep();
              return;
            },
            recordStepUsage: async ({ usage }) => {
              pendingStepUsage = usage;
              if (stepGoalId === undefined) return;
              const goal = await this.agent.goal.recordTokenUsageForGoal(
                stepGoalId,
                liumirGrandTotal(usage),
              );
              if (goal !== null && isGoalResourceBudgetReached(goal)) {
                inTurnBudgetGoalId = goal.goalId;
              }
            },
            afterStep: async () => {
              flushPendingStepUsage();
              const stoppedForBudget = await stopForInTurnBudget();
              if (!stoppedForBudget && stepGoalStillActive()) {
                await this.agent.fullCompaction.afterStep();
              }
              deduper.endStep();
            },
            // oxlint-disable-next-line no-loop-func -- stop hook continuation state is scoped to this turn.
            shouldContinueAfterStop: async ({ signal, stopReason }) => {
              const flushedSteer = this.flushSteerBuffer();
              if (await stopForInTurnBudget()) return { continue: false };
              if (!stepGoalStillActive()) return { continue: false };
              if (flushedSteer) return { continue: true };
              signal.throwIfAborted();

              // Stop hooks get one continuation; otherwise a hook that always blocks would loop forever.
              if (!stopHookContinuationUsed) {
                const stopBlock = await this.agent.hooks?.triggerBlock('Stop', {
                  signal,
                  inputData: { stopHookActive: stopHookContinuationUsed },
                });
                signal.throwIfAborted();
                if (await stopForInTurnBudget()) return { continue: false };
                if (!stepGoalStillActive()) return { continue: false };
                if (stopBlock !== undefined) {
                  stopHookContinuationUsed = true;
                  this.agent.context.appendUserMessage(
                    [{ type: 'text', text: stopBlock.reason }],
                    {
                      kind: 'system_trigger',
                      name: 'stop_hook',
                    },
                  );
                  return { continue: true };
                }
              }

              if (
                !thinkingTruncationContinuationUsed &&
                this.agent.type === 'main' &&
                (stopReason === 'max_tokens' || stopReason === 'end_turn') &&
                lastAssistantIsThinkOnly(this.agent.context.history)
              ) {
                thinkingTruncationContinuationUsed = true;
                this.agent.context.appendSystemReminder(THINKING_TRUNCATED_CONTINUATION_PROMPT, {
                  kind: 'system_trigger',
                  name: 'thinking_truncated',
                });
                return { continue: true };
              }

              // ── Spec-consistency critic ──
              // One cheap utility-model pass when a user-driven turn that
              // changed files, or a high-constraint direct-answer request,
              // stops naturally: catch explicit requirements the final
              // response left unaddressed before declaring the turn done.
              // Latched to once per turn, main agent only — subagents are
              // reviewed by their parent.
              const directAnswerRequirementGap =
                directAnswerFidelityContinuationCount <
                  DIRECT_ANSWER_FIDELITY_MAX_CONTINUATIONS &&
                stopReason === 'end_turn' &&
                origin.kind === 'user' &&
                this.agent.type === 'main'
                  ? directAnswerRequirementFidelityGap(
                      input,
                      lastAssistantText(this.agent.context.history),
                    )
                  : undefined;
              if (directAnswerRequirementGap !== undefined) {
                directAnswerFidelityContinuationCount += 1;
                this.agent.context.appendSystemReminder(
                  directAnswerRequirementGap,
                  { kind: 'system_trigger', name: 'direct_answer_requirement_fidelity' },
                );
                return { continue: true };
              }

              if (
                stopReason === 'end_turn' &&
                !specCriticUsed &&
                origin.kind === 'user' &&
                this.agent.type === 'main' &&
                this.agent.lmcodeConfig?.enableSpecCritic !== false &&
                (specMutatedPaths.size > 0 ||
                  shouldReviewDirectAnswerForRequirementFidelity(input))
              ) {
                specCriticUsed = true;
                const missing = await this.runSpecCritic(
                  signal,
                  input,
                  specMutatedPaths,
                  validationLimitations,
                );
                signal.throwIfAborted();
                if (await stopForInTurnBudget()) return { continue: false };
                if (!stepGoalStillActive()) return { continue: false };
                if (missing !== undefined) {
                  this.agent.context.appendSystemReminder(
                    SPEC_CRITIC_CONTINUATION_PROMPT.replace(
                      '__MISSING_REQUIREMENTS__',
                      escapeXmlText(missing),
                    ),
                    { kind: 'system_trigger', name: 'spec_critic' },
                  );
                  return { continue: true };
                }
              }
              return { continue: false };
            },
            prepareToolExecution: async (ctx) => {
              if (!stepGoalStillActive()) {
                return { syntheticResult: GOAL_CHANGED_TOOL_RESULT };
              }
              refreshDedupContext();
              const cached = deduper.checkSameStep(
                ctx.toolCall.id,
                ctx.toolCall.name,
                ctx.args,
              );
              if (cached !== null) return { syntheticResult: cached };
              return undefined;
            },
            authorizeToolExecution: async (ctx) => {
              if (!stepGoalStillActive()) {
                return { syntheticResult: GOAL_CHANGED_TOOL_RESULT };
              }
              const goalTransitionSignal = stepGoalTransitionSignal;
              const authorizationSignal =
                goalTransitionSignal === undefined
                  ? ctx.signal
                  : AbortSignal.any([ctx.signal, goalTransitionSignal]);
              const authorization = await this.agent.permission.beforeToolCall({
                ...ctx,
                signal: authorizationSignal,
              });
              refreshDedupContext();
              if (!stepGoalStillActive()) {
                return { syntheticResult: GOAL_CHANGED_TOOL_RESULT };
              }
              if (
                authorization?.block !== true &&
                authorization?.syntheticResult === undefined
              ) {
                const argRecord =
                  typeof ctx.args === 'object' && ctx.args !== null
                    ? (ctx.args as Record<string, unknown>)
                    : undefined;
                const hasAsynchronousWorkspaceSideEffects =
                  ctx.toolCall.name === 'Agent' ||
                  ctx.toolCall.name === 'WolfPack' ||
                  (ctx.toolCall.name === 'Bash' && argRecord?.['run_in_background'] === true);
                if (hasAsynchronousWorkspaceSideEffects) {
                  deduper.disableReadCoverage();
                } else {
                  deduper.observeAuthorizedExecution(
                    ctx.toolCall.id,
                    ctx.execution.accesses,
                  );
                }
              }
              return authorization;
            },
            finalizeToolResult: async (ctx) => {
              const sameStepDuplicate = deduper.isSameStepDuplicate(ctx.toolCall.id);
              let finalResult = await deduper.finalizeResult(
                ctx.toolCall.id,
                ctx.toolCall.name,
                ctx.args,
                ctx.result,
              );
              if (sameStepDuplicate) {
                ctx.signal.throwIfAborted();
                finalResult = deduper.finalResultForCall(ctx.toolCall.id, finalResult);
              }

              // Track successful file mutations for the spec-consistency
              // critic that runs when the turn stops.
              if (
                !sameStepDuplicate &&
                finalResult.isError !== true &&
                (ctx.toolCall.name === 'Write' ||
                  ctx.toolCall.name === 'Edit' ||
                  ctx.toolCall.name === 'MultiEdit')
              ) {
                const argRecord = ctx.args as Record<string, unknown>;
                const pathArg = argRecord['path'] ?? argRecord['file_path'];
                if (typeof pathArg === 'string' && pathArg.length > 0) {
                  specMutatedPaths.add(pathArg);
                }
              }

              const postWritePath =
                !sameStepDuplicate &&
                finalResult.isError !== true &&
                this.agent.lmcodeConfig?.enableSelfHealing !== false &&
                (ctx.toolCall.name === 'Write' ||
                  ctx.toolCall.name === 'Edit' ||
                  ctx.toolCall.name === 'MultiEdit')
                  ? pathArgFromToolArgs(ctx.args)
                  : undefined;
              let postWriteReviewNumber: number | undefined;
              if (postWritePath !== undefined && postWriteReviewsUsed < maxPostWriteReviews) {
                postWriteReviewsUsed += 1;
                postWriteReviewNumber = postWriteReviewsUsed;
              }

              // ── Post-write self-healing validation ──
              if (postWritePath !== undefined && postWriteReviewNumber !== undefined) {
                const path = postWritePath;
                this.agent.emitEvent({
                  type: 'tool.progress',
                  turnId,
                  toolCallId: ctx.toolCall.id,
                  update: {
                    kind: 'status',
                    text: `Automatic review ${postWriteReviewNumber}/${maxPostWriteReviews}: checking syntax and runtime`,
                  },
                });
                const validationNotices: string[] = [];
                let validationPath = path;
                let validationPathKey = path;
                try {
                    const workspace = {
                      workspaceDir: this.agent.config.cwd,
                      additionalDirs: [],
                    };
                    const resolvedPath = await resolveRealPathAccessPath(path, {
                      jian: this.agent.jian,
                      workspace,
                      operation: 'write',
                    });
                    validationPath = resolvedPath;
                    validationPathKey =
                      this.agent.jian.pathClass() === 'win32'
                        ? resolvedPath.toLowerCase()
                        : resolvedPath;
                    const visualAuditEnabled =
                      this.agent.lmcodeConfig?.enableVisualAudit === true;
                    const { content, validationRes } = await withPostWriteStageDeadline(
                      signal,
                      async (validationSignal) => {
                        const content = await abortable(
                          this.agent.jian.readText(resolvedPath),
                          validationSignal,
                        );
                        const validationRes = await validateFileSyntaxWithScreenshots(
                          resolvedPath,
                          content,
                          {
                            signal: validationSignal,
                            captureScreenshots: visualAuditEnabled,
                          },
                        );
                        return { content, validationRes };
                      },
                    );
                    clearValidationLimitation(
                      validationLimitations,
                      validationPathKey,
                      'overall',
                    );

                    if (validationRes.syntax?.status === 'passed') {
                      clearValidationLimitation(
                        validationLimitations,
                        validationPathKey,
                        'syntax',
                      );
                    } else if (validationRes.syntax?.status === 'skipped') {
                      this.agent.log.warn('Static syntax validation skipped', {
                        path,
                        reason: validationRes.syntax.reason,
                        detail: validationRes.syntax.detail,
                      });
                      addValidationLimitation(
                        validationNotices,
                        validationLimitations,
                        validationPathKey,
                        validationPath,
                        'syntax',
                        `Automatic syntax validation was skipped (${validationRes.syntax.reason}). ` +
                          'Do not claim that syntax was verified unless a separate parser or build check succeeds.',
                      );
                    }

                    if (validationRes.runtime?.status === 'passed') {
                      clearValidationLimitation(
                        validationLimitations,
                        validationPathKey,
                        'runtime',
                      );
                    } else if (validationRes.runtime?.status === 'skipped') {
                      this.agent.log.warn('HTML runtime validation skipped', {
                        path,
                        reason: validationRes.runtime.reason,
                        detail: validationRes.runtime.detail,
                      });
                      addValidationLimitation(
                        validationNotices,
                        validationLimitations,
                        validationPathKey,
                        validationPath,
                        'runtime',
                        `Automatic browser validation was skipped (${validationRes.runtime.reason}). ` +
                          'Runtime behavior and visual output were not verified. ' +
                          'Do not claim browser or visual verification unless a separate observable browser check succeeds.',
                      );
                    }

                    if (validationRes.error) {
                      const failureKind: ValidationLimitationKind =
                        validationRes.syntax?.status === 'failed'
                          ? 'syntax'
                          : validationRes.runtime?.status === 'failed'
                            ? 'runtime'
                            : 'overall';
                      addValidationLimitation(
                        validationNotices,
                        validationLimitations,
                        validationPathKey,
                        validationPath,
                        failureKind,
                        `Automatic ${failureKind} validation failed: ${summarizeValidationFailure(validationRes.error)}`,
                      );
                      finalResult = {
                        isError: true,
                        output: `Code validation failed. Please fix the following issue:\n${validationRes.error}`,
                      };
                    } else {
                      // Visual review is opt-in: it costs an extra multimodal model call
                      // with keyframes attached, and its verdict is advisory only.
                      const screenshots = validationRes.screenshots;
                      if (!visualAuditEnabled) {
                        if (
                          validationRes.runtime?.status === 'passed' ||
                          (screenshots !== undefined && screenshots.length > 0)
                        ) {
                          recordValidationLimitation(
                            validationLimitations,
                            validationPathKey,
                            validationPath,
                            'visual',
                            'Visual review is disabled (enableVisualAudit is not true). ' +
                              'Do not claim that visual compliance was verified.',
                          );
                        }
                      } else if (screenshots !== undefined && screenshots.length > 0) {
                        if (validationRes.framesNearlyBlank === true) {
                          addValidationLimitation(
                            validationNotices,
                            validationLimitations,
                            validationPathKey,
                            validationPath,
                            'visual',
                            'Every captured keyframe is a nearly uniform image (blank page or loading veil), ' +
                              'so visual review was skipped as inconclusive instead of rejecting the file.',
                          );
                        } else if (!this.agent.config.modelCapabilities.image_in) {
                          addValidationLimitation(
                            validationNotices,
                            validationLimitations,
                            validationPathKey,
                            validationPath,
                            'visual',
                            'Browser runtime validation passed and keyframe screenshots were captured, ' +
                              'but visual compliance was not reviewed because the active model cannot inspect images. ' +
                              'Do not claim that appearance, animation timing, or the terminal frame was visually verified.',
                          );
                        } else {
                          try {
                            this.agent.emitEvent({
                              type: 'tool.progress',
                              turnId,
                              toolCallId: ctx.toolCall.id,
                              update: {
                                kind: 'status',
                                text: `Automatic review ${postWriteReviewNumber}/${maxPostWriteReviews}: inspecting rendered keyframes`,
                              },
                            });
                            // Label each frame by its capture time; the last one
                            // is the terminal/end state where uncleared-buffer
                            // ghosts and never-ending particle fields surface.
                            const keyTimes = validationRes.keyframeTimesMs;
                            const frameLines = screenshots
                              .map((_, i) => {
                                const isTerminal =
                                  screenshots.length > 1 && i === screenshots.length - 1;
                                const at =
                                  keyTimes && keyTimes[i] != null
                                    ? `${(keyTimes[i] / 1000).toFixed(1)}s`
                                    : `frame ${i + 1}`;
                                return `- Screenshot ${i + 1}: ${at}${isTerminal ? ' — TERMINAL / end state' : ''}`;
                              })
                              .join('\n');

                            const visualSystemPrompt = VISUAL_AUDITOR_SYSTEM_PROMPT.replace(
                              '{{FRAME_LINES}}',
                              frameLines,
                            );

                            const { project: projectVisual } = await import('../context/projector');
                            const visualHistory = [...projectVisual(this.agent.context.history)];
                            const contentParts: ContentPart[] = [
                              {
                                type: 'text',
                                text: 'Here are the rendered keyframe screenshots, in order. Verify them against the user request above.',
                              },
                            ];
                            for (const base64Img of screenshots) {
                              contentParts.push({
                                type: 'image_url',
                                imageUrl: {
                                  url: `data:image/png;base64,${base64Img}`,
                                },
                              });
                            }
                            visualHistory.push({
                              role: 'user',
                              content: contentParts,
                              toolCalls: [],
                            });

                            const visualModel = this.agent.config.model;
                            const visualGoalId = this.agent.goal.getActiveGoal()?.goalId;
                            const visualResponse = await withPostWriteStageDeadline(
                              signal,
                              async (reviewSignal) => {
                                const response = await this.agent.generate(
                                  this.agent.config.provider,
                                  visualSystemPrompt,
                                  [],
                                  visualHistory,
                                  undefined,
                                  { signal: reviewSignal },
                                );
                                await this.recordTurnUtilityUsage(
                                  visualModel,
                                  visualGoalId,
                                  response.usage,
                                  reviewSignal.aborted ? 'session' : 'turn',
                                );
                                reviewSignal.throwIfAborted();
                                return response;
                              },
                            );
                            const visualText = contentPartsText(
                              visualResponse.message.content,
                            ).trim();

                            if (visualText.startsWith('VISUAL_REJECT:')) {
                              const rejection = visualText.substring(14).trim();
                              addValidationLimitation(
                                validationNotices,
                                validationLimitations,
                                validationPathKey,
                                validationPath,
                                'visual',
                                'Automatic visual review flagged issues (advisory; the write still succeeded): ' +
                                  summarizeValidationFailure(rejection),
                              );
                            } else if (visualText.startsWith('VISUAL_APPROVE')) {
                              clearValidationLimitation(
                                validationLimitations,
                                validationPathKey,
                                'visual',
                              );
                              const notes = extractReviewNotes(visualText);
                              if (notes !== undefined) {
                                validationNotices.push(
                                  `File ${JSON.stringify(validationPath)}: Automatic visual review passed with non-blocking polish notes: ${notes}. ` +
                                    'Treat them as optional: mention the worthwhile ones to the user in one line in your final reply; ' +
                                    'apply them directly only when small and clearly correct.',
                                );
                              }
                            } else {
                              addValidationLimitation(
                                validationNotices,
                                validationLimitations,
                                validationPathKey,
                                validationPath,
                                'visual',
                                'Browser runtime validation passed, but the visual auditor returned an inconclusive verdict. ' +
                                  'Do not claim that visual compliance was verified.',
                              );
                            }
                          } catch (error) {
                            if (signal.aborted) signal.throwIfAborted();
                            if (isAbortError(error)) throw error;
                            this.agent.log.warn('LMM Visual Auditor failed or timed out', {
                              error: errorMessage(error),
                            });
                            addValidationLimitation(
                              validationNotices,
                              validationLimitations,
                              validationPathKey,
                              validationPath,
                              'visual',
                              'Browser runtime validation passed, but the visual auditor failed or timed out. ' +
                                'Do not claim that visual compliance was verified.',
                            );
                          }
                        }
                      }

                      if (Buffer.byteLength(content, 'utf8') > MAX_SELF_HEALING_SOURCE_BYTES) {
                        addValidationLimitation(
                          validationNotices,
                          validationLimitations,
                          validationPathKey,
                          validationPath,
                          'source',
                          'Automatic source review was skipped because the file exceeds the safe validation size limit. ' +
                            'Do not describe automated code review as passed.',
                        );
                      } else if (this.agent.lmcodeConfig?.enableSourceCritic === true) {
                        // Run a source review independently of runtime and visual evidence.
                        try {
                          this.agent.emitEvent({
                            type: 'tool.progress',
                            turnId,
                            toolCallId: ctx.toolCall.id,
                            update: {
                              kind: 'status',
                              text: `Automatic review ${postWriteReviewNumber}/${maxPostWriteReviews}: reviewing source`,
                            },
                          });
                          const prompt = `File Path: ${resolvedPath}

Please review the current content of this file:
\`\`\`
${content}
\`\`\`

Reject only concrete blocking defects that make the file incorrect, broken, unsafe, or materially incomplete for the original request. Treat optional polish and subjective improvements as non-blocking. Reply with APPROVE or REJECT.`;

                          const { project } = await import('../context/projector');
                          const history = [...project(this.agent.context.history)];
                          history.push({
                            role: 'user',
                            content: [{ type: 'text', text: prompt }],
                            toolCalls: [],
                          });

                          const criticModel = this.agent.config.model;
                          const criticGoalId = this.agent.goal.getActiveGoal()?.goalId;
                          const criticResponse = await withPostWriteStageDeadline(
                            signal,
                            async (reviewSignal) => {
                              const response = await this.agent.generate(
                                this.agent.config.provider,
                                CRITIC_SYSTEM_PROMPT,
                                [],
                                history,
                                undefined,
                                { signal: reviewSignal },
                              );
                              await this.recordTurnUtilityUsage(
                                criticModel,
                                criticGoalId,
                                response.usage,
                                reviewSignal.aborted ? 'session' : 'turn',
                              );
                              reviewSignal.throwIfAborted();
                              return response;
                            },
                          );
                          const criticText = contentPartsText(
                            criticResponse.message.content,
                          ).trim();

                          if (criticText.startsWith('REJECT:')) {
                            const rejection = criticText.substring(7).trim();
                            addValidationLimitation(
                              validationNotices,
                              validationLimitations,
                              validationPathKey,
                              validationPath,
                              'source',
                              'Automatic source review flagged issues (advisory; the write still succeeded): ' +
                                summarizeValidationFailure(rejection),
                            );
                          } else if (criticText.startsWith('APPROVE')) {
                            clearValidationLimitation(
                              validationLimitations,
                              validationPathKey,
                              'source',
                            );
                            const notes = extractReviewNotes(criticText);
                            if (notes !== undefined) {
                              validationNotices.push(
                                `File ${JSON.stringify(validationPath)}: Automatic source review passed with non-blocking improvement notes: ${notes}. ` +
                                  'Treat them as optional: complete small, clearly-correct improvements directly; mention the worthwhile ones ' +
                                  'to the user in one line in your final reply; ignore the rest.',
                              );
                            }
                          } else {
                            addValidationLimitation(
                              validationNotices,
                              validationLimitations,
                              validationPathKey,
                              validationPath,
                              'source',
                              'Automatic source review returned an inconclusive verdict. ' +
                                'Do not describe automated code review as passed.',
                            );
                          }
                        } catch (error) {
                          if (signal.aborted) signal.throwIfAborted();
                          if (isAbortError(error)) throw error;
                          this.agent.log.warn('Automatic source review failed or timed out', {
                            error: errorMessage(error),
                            path,
                          });
                          addValidationLimitation(
                            validationNotices,
                            validationLimitations,
                            validationPathKey,
                            validationPath,
                            'source',
                            'Automatic source review failed or timed out. ' +
                              'Do not describe automated code review as passed.',
                          );
                        }
                      } else {
                        recordValidationLimitation(
                          validationLimitations,
                          validationPathKey,
                          validationPath,
                          'source',
                          'Source review is disabled (enableSourceCritic is not true). ' +
                            'Do not describe automated code review as passed.',
                        );
                      }
                    }
                  } catch (error) {
                    if (signal.aborted) signal.throwIfAborted();
                    if (isAbortError(error)) throw error;
                    this.agent.log.warn('Self-healing code validation skipped or failed internally', {
                      error: errorMessage(error),
                      path,
                    });
                    addValidationLimitation(
                      validationNotices,
                      validationLimitations,
                      validationPathKey,
                      validationPath,
                      'overall',
                      'Automatic post-write validation did not complete, so its overall result is inconclusive. ' +
                        'Do not claim syntax, runtime, or visual verification based on this check.',
                    );
                }
                for (const notice of validationNotices) {
                  finalResult = appendToolResultNotice(finalResult, notice);
                }
              } else if (postWritePath !== undefined) {
                const notice =
                  `File ${JSON.stringify(postWritePath)}: Automatic post-write review was skipped because ` +
                  `this turn reached its ${maxPostWriteReviews}-review limit. The write remains successful. ` +
                  'Do not rewrite the file solely to trigger another automatic review; use a targeted build or test if more evidence is required.';
                validationLimitations.set(`${postWritePath}\0overall`, notice);
                if (!postWriteReviewLimitNotified) {
                  postWriteReviewLimitNotified = true;
                  // One notice is enough to stop review-driven rewrites. Later
                  // writes remain fully available for legitimate multi-file
                  // work and are merely recorded as unreviewed evidence.
                  finalResult = appendToolResultNotice(finalResult, notice);
                  this.agent.emitEvent({
                    type: 'warning',
                    code: 'post_write_review_limit_reached',
                    message:
                      `Automatic post-write review stopped after ${maxPostWriteReviews} complete ` +
                      `${maxPostWriteReviews === 1 ? 'pass' : 'passes'} in this turn. ` +
                      'Later writes remain available but will not trigger another automatic review.',
                  });
                }
              }

              if (detectInTurnBudgetReached()) {
                finalResult = { ...finalResult, stopTurn: true };
              }
              if (!stepGoalStillActive()) {
                finalResult = { ...finalResult, stopTurn: true };
              }
              deduper.recordFinalResult(ctx.toolCall.id, finalResult);
              const { isError, output } = finalResult;

              // Count the tool execution for session stats.
              this.agent.usage.recordToolCall(ctx.toolCall.name);

              // Record in session memory for post-compaction context injection
              this.agent.sessionMemory.recordToolExecution(
                ctx.toolCall.name,
                summarizeToolArgs(ctx.args),
                isError === true,
                ctx.stepNumber,
              );

              // Track accessed files for the working-set reminder.
              this.recordWorkingSetPaths(
                ctx.toolCall.name,
                ctx.args,
                Number(ctx.turnId),
              );

              const event = isError === true ? 'PostToolUseFailure' : 'PostToolUse';
              void this.agent.hooks?.fireAndForgetTrigger(event, {
                matcherValue: ctx.toolCall.name,
                inputData: {
                  toolName: ctx.toolCall.name,
                  toolInput: toolInputRecord(ctx.args),
                  toolCallId: ctx.toolCall.id,
                  error: isError === true ? toLmcodeErrorPayload(toolOutputText(output)) : undefined,
                  toolOutput: isError === true ? undefined : toolOutputText(output).slice(0, 2000),
                },
              });
              refreshDedupContext();
              return finalResult;
            },
          },
        }).finally(() => {
          // A provider response may be followed by an abort or tool failure
          // before step.end. Its usage was still spent and must be retained.
          flushPendingStepUsage();
        });

        return result.stopReason;
      } catch (error) {
        if (
          error instanceof APIContextOverflowError ||
          (isLmcodeError(error) && error.code === ErrorCodes.CONTEXT_OVERFLOW)
        ) {
          await this.agent.fullCompaction.handleOverflowError(signal, error);
          continue; // Retry with compacted context
        }
        if (isMaxStepsExceededError(error)) {
          this.agent.log.warn('turn hit max steps', {
            turnId,
            steps: this.currentStepByTurn.get(turnId) ?? this.currentStep,
            limit: isLmcodeError(error) ? error.details?.['maxSteps'] : undefined,
          });
        } else {
          this.agent.log.error('turn failed', { turnId, error });
        }
        throw error;
      }
    }
  }

  private recordWorkingSetPaths(toolName: string, args: unknown, turnId: number): void {
    const workingSet = this.agent.workingSet;
    if (toolName === 'Read' || toolName === 'Edit' || toolName === 'Grep' || toolName === 'Write' || toolName === 'ReadMediaFile') {
      const record = (args as { path?: string }).path;
      if (record !== undefined) workingSet.touch(record, turnId);
    }
    if (toolName === 'ReadGroup') {
      const paths = (args as { paths?: string[] }).paths;
      if (Array.isArray(paths)) {
        for (const path of paths) workingSet.touch(path, turnId);
      }
    }
  }

  private buildDispatchEvent(turnId: number, signal: AbortSignal) {
    return createLoopEventDispatcher({
      appendTranscriptRecord: async (event: LoopRecordedEvent) => {
        if (this.agent.isClosing && signal.aborted) return;
        this.agent.context.appendLoopEvent(event);
      },
      emitLiveEvent: (event: LoopEvent) => {
        if (this.agent.isClosing && signal.aborted) return;
        this.updateCurrentStepFromLoopEvent(event, turnId);
        const mapped = mapLoopEvent(event, turnId);
        if (mapped !== undefined) this.agent.emitEvent(mapped);
      },
    });
  }

  private updateCurrentStepFromLoopEvent(event: LoopEvent, turnId: number): void {
    if (event.type === 'step.begin') {
      this.beginTrackedStep(turnId, event.step);
      return;
    }
    if (event.type === 'step.retrying') {
      this.agent.usage.recordRetry();
      return;
    }
  }

  private beginTrackedStep(turnId: number, step: number): void {
    this.currentStepByTurn.set(turnId, step);
    this.currentStep = step;
  }

}

function mapLoopEvent(event: LoopEvent, turnId: number): AgentEvent | undefined {
  switch (event.type) {
    case 'step.begin':
      return {
        type: 'turn.step.started',
        turnId,
        step: event.step,
        stepId: event.uuid,
      };
    case 'step.end':
      return {
        type: 'turn.step.completed',
        turnId,
        step: event.step,
        stepId: event.uuid,
        usage: event.usage,
        finishReason: event.finishReason,
        llmFirstTokenLatencyMs: event.llmFirstTokenLatencyMs,
        llmStreamDurationMs: event.llmStreamDurationMs,
        providerFinishReason: event.providerFinishReason,
        rawFinishReason: event.rawFinishReason,
      };
    case 'step.retrying':
      return {
        type: 'turn.step.retrying',
        turnId,
        step: event.step,
        stepId: event.stepUuid,
        failedAttempt: event.failedAttempt,
        nextAttempt: event.nextAttempt,
        maxAttempts: event.maxAttempts,
        delayMs: event.delayMs,
        errorName: event.errorName,
        errorMessage: event.errorMessage,
        statusCode: event.statusCode,
      };
    case 'content.part':
      return undefined;
    case 'tool.call':
      return {
        type: 'tool.call.started',
        turnId,
        toolCallId: event.toolCallId,
        name: event.name,
        args: event.args,
        description: event.description,
        display: event.display,
      };
    case 'tool.result':
      return {
        type: 'tool.result',
        turnId,
        toolCallId: event.toolCallId,
        output: event.result.output,
        isError: event.result.isError,
      };
    case 'turn.interrupted':
      if (event.activeStep === undefined) return undefined;
      return {
        type: 'turn.step.interrupted',
        turnId,
        step: event.activeStep,
        reason: event.reason,
        message: event.message,
      };
    case 'text.delta':
      return {
        type: 'assistant.delta',
        turnId,
        delta: event.delta,
      };
    case 'thinking.delta':
      return {
        type: 'thinking.delta',
        turnId,
        delta: event.delta,
      };
    case 'tool.call.delta':
      return {
        type: 'tool.call.delta',
        turnId,
        toolCallId: event.toolCallId,
        name: event.name,
        argumentsPart: event.argumentsPart,
      };
    case 'tool.progress':
      return {
        type: 'tool.progress',
        turnId,
        toolCallId: event.toolCallId,
        update: event.update,
      };
  }
}

const LLM_NOT_SET_MESSAGE =
  'No model configured. Run `lm config` or use `/model` to set a default model.';

function summarizeTurnError(error: unknown, turnId: number): LmcodeErrorPayload {
  const payload = toLmcodeErrorPayload(error);
  const details = { ...payload.details, turnId };

  // Substitute a friendlier TUI-aware message for model-not-configured.
  // The raw "Model not set" / "Provider not set" text is not actionable;
  // this string points the user at the login flow.
  if (payload.code === 'model.not_configured') {
    return { ...payload, message: LLM_NOT_SET_MESSAGE, details };
  }

  return { ...payload, details };
}

function toolInputRecord(args: unknown): Record<string, unknown> {
  return typeof args === 'object' && args !== null && !Array.isArray(args)
    ? (args as Record<string, unknown>)
    : {};
}

function toolOutputText(output: ExecutableToolResult['output']): string {
  if (typeof output === 'string') return output;
  return output
    .filter((part): part is Extract<(typeof output)[number], { type: 'text' }> => {
      return typeof part === 'object' && part !== null && part.type === 'text';
    })
    .map((part) => part.text)
    .join('');
}



/** Extract a short human-readable summary from tool arguments. */
function summarizeToolArgs(args: unknown): string {
  if (typeof args !== 'object' || args === null) return '';
  const a = args as Record<string, unknown>;
  // Common tool arg patterns — try each in priority order
  if (typeof a['file_path'] === 'string') return a['file_path'];
  if (typeof a['path'] === 'string') return a['path'];
  if (typeof a['description'] === 'string') return truncateArg(a['description']);
  if (typeof a['subject'] === 'string') return a['subject'];
  if (typeof a['command'] === 'string') return truncateArg(a['command']);
  if (typeof a['query'] === 'string') return truncateArg(a['query']);
  if (typeof a['url'] === 'string') return a['url'];
  return '';
}

function truncateArg(s: string): string {
  return s.length > 80 ? s.slice(0, 77) + '...' : s;
}

function pathArgFromToolArgs(args: unknown): string | undefined {
  if (typeof args !== 'object' || args === null) return undefined;
  const record = args as Record<string, unknown>;
  const path = record['path'] ?? record['file_path'];
  return typeof path === 'string' && path.length > 0 ? path : undefined;
}

function contentPartsText(content: readonly ContentPart[]): string {
  return content
    .map((part) => (part.type === 'text' ? part.text : ''))
    .join('');
}

function shouldReviewDirectAnswerForRequirementFidelity(input: readonly ContentPart[]): boolean {
  // Only the observable+guarantee pair is a real Q&A fidelity problem.
  // "do not" / "必须" alone is common in coding prompts and must not start
  // a spec-critic or action-model loop on a turn that never mutated files.
  return hasDirectAnswerRequirementFidelityTrigger(contentPartsText(input));
}

function directAnswerRequirementReminder(
  input: readonly ContentPart[],
): string | undefined {
  const text = contentPartsText(input).trim();
  return hasDirectAnswerRequirementFidelityTrigger(text)
    ? DIRECT_ANSWER_REQUIREMENT_REMINDER
    : undefined;
}

function directAnswerRequirementFidelityGap(
  input: readonly ContentPart[],
  finalText: string,
): string | undefined {
  const requestText = contentPartsText(input).trim();
  if (!hasDirectAnswerRequirementFidelityTrigger(requestText)) return undefined;
  const answerText = finalText.trim();
  if (answerText.length === 0) return DIRECT_ANSWER_REQUIREMENT_GAP_PROMPT;
  const hasActionModel =
    answerText.includes(ACTION_MODEL_NAME) || /action model/i.test(answerText);
  if (!hasActionModel) return DIRECT_ANSWER_REQUIREMENT_GAP_PROMPT;
  if (
    DIRECT_ANSWER_DRAWING_OR_SAMPLING_PATTERN.test(requestText) &&
    !DIRECT_ANSWER_ATTRIBUTE_DECISION_PATTERN.test(answerText)
  ) {
    return DIRECT_ANSWER_REQUIREMENT_GAP_PROMPT;
  }
  return undefined;
}

function hasDirectAnswerRequirementFidelityTrigger(text: string): boolean {
  if (text.length < DIRECT_ANSWER_REVIEW_MIN_LENGTH) return false;
  return (
    DIRECT_ANSWER_OBSERVABLE_OR_CONTROL_PATTERN.test(text) &&
    DIRECT_ANSWER_GUARANTEE_PATTERN.test(text)
  );
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

/** True when the latest non-empty assistant message is reasoning with no answer. */
function lastAssistantIsThinkOnly(history: readonly ContextMessage[]): boolean {
  for (let i = history.length - 1; i >= 0; i--) {
    const message = history[i];
    if (message === undefined || message.role !== 'assistant') continue;
    const hasThink = message.content.some(
      (part) => part.type === 'think' && part.think.trim().length > 0,
    );
    const hasText = message.content.some(
      (part) => part.type === 'text' && part.text.trim().length > 0,
    );
    const hasTools = message.toolCalls.length > 0;
    if (!hasThink && !hasText && !hasTools) continue;
    return hasThink && !hasText && !hasTools;
  }
  return false;
}

/** Text of the most recent assistant message that has any, for the spec critic. */
function lastAssistantText(history: readonly Message[]): string {
  for (let i = history.length - 1; i >= 0; i--) {
    const message = history[i];
    if (message === undefined || message.role !== 'assistant') continue;
    const text = messageContentText(message.content);
    if (text.trim().length > 0) return text;
  }
  return '';
}

function generateResultText(result: { message: Message }): string {
  return messageContentText(result.message.content);
}

function messageContentText(content: Message['content']): string {
  if (typeof content === 'string') return content;
  return content
    .map((part) => (part.type === 'text' ? part.text : ''))
    .join('');
}

type ValidationLimitationKind = 'syntax' | 'runtime' | 'visual' | 'source' | 'overall';

function addValidationLimitation(
  notices: string[],
  limitations: Map<string, string>,
  pathKey: string,
  displayPath: string,
  kind: ValidationLimitationKind,
  notice: string,
): void {
  const rendered = `File ${JSON.stringify(displayPath)}: ${notice}`;
  limitations.set(`${pathKey}\0${kind}`, rendered);
  notices.push(rendered);
}

/**
 * Record a limitation for later consumers (the spec critic) without appending a
 * tool-result notice when an optional review stage is switched off.
 */
function recordValidationLimitation(
  limitations: Map<string, string>,
  pathKey: string,
  displayPath: string,
  kind: ValidationLimitationKind,
  notice: string,
): void {
  limitations.set(`${pathKey}\0${kind}`, `File ${JSON.stringify(displayPath)}: ${notice}`);
}

function clearValidationLimitation(
  limitations: Map<string, string>,
  pathKey: string,
  kind: ValidationLimitationKind,
): void {
  limitations.delete(`${pathKey}\0${kind}`);
}

function summarizeValidationFailure(error: string): string {
  const oneLine = error.replaceAll(/\s+/g, ' ').trim();
  return oneLine.length > 500 ? `${oneLine.slice(0, 497)}...` : oneLine;
}

/** The optional `NOTES:` line a reviewer appends after an approval; carries non-blocking improvement ideas. */
function extractReviewNotes(text: string): string | undefined {
  const match = /^\s*NOTES:\s*(.+)$/mu.exec(text);
  if (match?.[1] === undefined) return undefined;
  const note = summarizeValidationFailure(match[1]);
  return note.length === 0 ? undefined : note;
}

function appendToolResultNotice(
  result: ExecutableToolResult,
  notice: string,
): ExecutableToolResult {
  const suffix = `\n\n<system>Automatic validation notice: ${escapeXmlText(notice)}</system>`;
  const output: ExecutableToolOutput =
    typeof result.output === 'string'
      ? `${result.output}${suffix}`
      : [...result.output, { type: 'text', text: suffix }];
  return { ...result, output };
}

function escapeXmlText(input: string): string {
  return input
    .replaceAll('&', '&amp;')
    .replaceAll('<', '&lt;')
    .replaceAll('>', '&gt;')
    .replaceAll('"', '&quot;')
    .replaceAll("'", '&apos;');
}
