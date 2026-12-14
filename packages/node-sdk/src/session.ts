import {
  ErrorCodes,
  LmcodeError,
  type AgentContextData,
  type LmcodeErrorCode,
  type RPCCallOptions,
} from '@lmcode-cli/agent-core';
import { type ApprovalHandler, type Event, type QuestionHandler } from './events';
import type { SDKRpcClient } from './rpc';
import type {
  BackgroundTaskInfo,
  CompactOptions,
  ComputerUseStatus,
  CreateCronJobInput,
  CronJobInfo,
  GetGoalResult,
  GoalSnapshotData,
  McpServerInfo,
  McpStartupMetrics,
  McpToolPolicy,
  PermissionMode,
  PluginInfo,
  PluginSummary,
  PromptInput,
  ReloadSummary,
  ResumedSessionState,
  SessionPlan,
  SessionStats,
  SessionStatus,
  SessionSummary,
  SessionUsage,
  SkillSummary,
  Unsubscribe,
} from './types';

const MAIN_AGENT_ID = 'main';
const MEMORY_EXTRACTION_CLOSE_TIMEOUT_MS = 30_000;

export interface SessionOptions {
  readonly id: string;
  readonly workDir: string;
  readonly summary?: SessionSummary | undefined;
  readonly resumeState?: ResumedSessionState | undefined;
  readonly rpc: SDKRpcClient;
  readonly onClose?: (() => void | Promise<void>) | undefined;
}

export class Session {
  readonly id: string;
  readonly workDir: string;
  readonly summary?: SessionSummary | undefined;
  private readonly resumeState: ResumedSessionState | undefined;
  metadata: Record<string, unknown>;

  private readonly rpc: SDKRpcClient;
  private readonly onClose?: (() => void | Promise<void>) | undefined;
  private readonly eventSubscriptions = new Set<Unsubscribe>();
  private closed = false;
  private closing: Promise<void> | undefined;

  /** True once close has started or finished. Closed sessions must not be reused. */
  get isClosed(): boolean {
    return this.closed || this.closing !== undefined;
  }

  constructor(options: SessionOptions) {
    this.id = options.id;
    this.workDir = options.workDir;
    this.summary = options.summary;
    this.resumeState = options.resumeState ?? resumeStateFromSummary(options.summary);
    this.rpc = options.rpc;
    this.onClose = options.onClose;
    const resumedCustom = this.resumeState?.sessionMetadata.custom;
    this.metadata = {
      ...(resumedCustom ?? options.summary?.metadata),
    };
  }

  get isOpen(): boolean {
    return !this.isClosed;
  }

  get interactiveAgentId(): string {
    return this.rpc.getSessionInteractiveAgentId(this.id);
  }

  set interactiveAgentId(agentId: string) {
    this.ensureOpen();
    this.rpc.setSessionInteractiveAgentId(this.id, agentId);
  }

  getResumeState(): ResumedSessionState | undefined {
    this.ensureOpen();
    return this.resumeState;
  }

  onEvent(listener: (event: Event) => void): Unsubscribe {
    this.ensureOpen();
    const unsubscribeRpc = this.rpc.onEvent((event) => {
      if (event.sessionId === this.id) {
        listener(event);
      }
    });
    let subscribed = true;
    const unsubscribe = (): void => {
      if (!subscribed) return;
      subscribed = false;
      this.eventSubscriptions.delete(unsubscribe);
      unsubscribeRpc();
    };
    this.eventSubscriptions.add(unsubscribe);
    return unsubscribe;
  }

  setApprovalHandler(handler: ApprovalHandler | undefined): void {
    this.ensureOpen();
    this.rpc.setApprovalHandler(this.id, handler);
  }

  setQuestionHandler(handler: QuestionHandler | undefined): void {
    this.ensureOpen();
    this.rpc.setQuestionHandler(this.id, handler);
  }

  async prompt(input: string | PromptInput): Promise<void> {
    this.ensureOpen();
    await this.rpc.prompt({
      sessionId: this.id,
      input: normalizePromptInput(input),
    });
  }

  async steer(input: string | PromptInput): Promise<void> {
    this.ensureOpen();
    await this.rpc.steer({
      sessionId: this.id,
      input: normalizePromptInput(input),
    });
  }

  async init(): Promise<void> {
    this.ensureOpen();
    await this.rpc.generateAgentsMd({ sessionId: this.id });
  }

  async cancel(): Promise<void> {
    this.ensureOpen();
    await this.rpc.cancel({ sessionId: this.id });
  }

  async setModel(model: string): Promise<void> {
    this.ensureOpen();
    const normalized = normalizeRequiredString(
      model,
      'Session model cannot be empty',
      ErrorCodes.SESSION_MODEL_EMPTY,
    );
    await this.rpc.setModel({ sessionId: this.id, model: normalized });
  }

  async setThinking(level: string): Promise<void> {
    this.ensureOpen();
    const normalized = normalizeRequiredString(
      level,
      'Session thinking level cannot be empty',
      ErrorCodes.SESSION_THINKING_EMPTY,
    );
    await this.rpc.setThinking({ sessionId: this.id, level: normalized });
  }

  async setPermission(mode: PermissionMode): Promise<void> {
    this.ensureOpen();
    if (!isPermissionMode(mode)) {
      throw new LmcodeError(
        ErrorCodes.SESSION_PERMISSION_MODE_INVALID,
        'Session permission mode must be yolo, manual, or auto',
      );
    }
    await this.rpc.setPermission({ sessionId: this.id, mode });
  }

  async setActiveTools(names: readonly string[]): Promise<void> {
    this.ensureOpen();
    await this.rpc.setActiveTools({ sessionId: this.id, names });
  }

  async setPlanMode(enabled: boolean): Promise<void> {
    this.ensureOpen();
    if (typeof enabled !== 'boolean') {
      throw new LmcodeError(
        ErrorCodes.SESSION_PLAN_MODE_INVALID,
        'Session plan mode must be a boolean',
      );
    }
    await this.rpc.setPlanMode({ sessionId: this.id, enabled });
  }

  async setWolfpackMode(enabled: boolean): Promise<void> {
    this.ensureOpen();
    if (typeof enabled !== 'boolean') {
      throw new LmcodeError(
        ErrorCodes.SESSION_WOLFPACK_MODE_INVALID,
        'Session wolfpack mode must be a boolean',
      );
    }
    await this.rpc.setWolfpackMode({ sessionId: this.id, enabled });
  }

  async getPlan(): Promise<SessionPlan> {
    this.ensureOpen();
    return this.rpc.getPlan({ sessionId: this.id });
  }

  async clearPlan(): Promise<void> {
    this.ensureOpen();
    await this.rpc.clearPlan({ sessionId: this.id });
  }

  async compact(options: CompactOptions = {}): Promise<void> {
    this.ensureOpen();
    const instruction = normalizeOptionalString(options.instruction);
    await this.rpc.compact({
      sessionId: this.id,
      ...(instruction !== undefined ? { instruction } : {}),
    });
  }

  async cancelCompaction(): Promise<void> {
    this.ensureOpen();
    await this.rpc.cancelCompaction({ sessionId: this.id });
  }

  async getContext(): Promise<AgentContextData> {
    this.ensureOpen();
    return this.rpc.getContext({ sessionId: this.id });
  }

  async getUsage(): Promise<SessionUsage> {
    this.ensureOpen();
    return this.rpc.getUsage({ sessionId: this.id });
  }

  async getStats(): Promise<SessionStats> {
    this.ensureOpen();
    return this.rpc.getStats({ sessionId: this.id });
  }

  async getStatus(): Promise<SessionStatus> {
    this.ensureOpen();
    return this.rpc.getStatus({ sessionId: this.id });
  }

  async listSkills(): Promise<readonly SkillSummary[]> {
    this.ensureOpen();
    return this.rpc.listSkills({ sessionId: this.id });
  }

  async createCronJob(input: CreateCronJobInput): Promise<CronJobInfo> {
    this.ensureOpen();
    return this.rpc.createCronJob({ sessionId: this.id, ...input });
  }

  async listCronJobs(): Promise<readonly CronJobInfo[]> {
    this.ensureOpen();
    return this.rpc.listCronJobs({ sessionId: this.id });
  }

  async deleteCronJob(id: string): Promise<void> {
    this.ensureOpen();
    const normalizedId = normalizeRequiredString(
      id,
      'Cron job id cannot be empty',
      ErrorCodes.REQUEST_INVALID,
    );
    await this.rpc.deleteCronJob({ sessionId: this.id, id: normalizedId });
  }

  /**
   * List background tasks for this session's interactive agent.
   *
   * Defaults to all tasks (including terminal/lost). Pass
   * `{ activeOnly: true }` to filter to non-terminal entries.
   */
  async listBackgroundTasks(
    options: { activeOnly?: boolean; limit?: number } = {},
  ): Promise<readonly BackgroundTaskInfo[]> {
    this.ensureOpen();
    return this.rpc.listBackgroundTasks({
      sessionId: this.id,
      activeOnly: options.activeOnly,
      limit: options.limit,
    });
  }

  /**
   * Read a background task's captured output. Returns the in-memory
   * ring buffer if available, otherwise falls back to the persisted
   * `<sessionDir>/tasks/<taskId>/output.log`. `tail` caps the returned
   * string to that many trailing characters.
   */
  async getBackgroundTaskOutput(
    taskId: string,
    options: { tail?: number } = {},
  ): Promise<string> {
    this.ensureOpen();
    const trimmedTaskId = normalizeRequiredString(
      taskId,
      'Task id cannot be empty',
      ErrorCodes.BACKGROUND_TASK_ID_EMPTY,
    );
    return this.rpc.getBackgroundTaskOutput({
      sessionId: this.id,
      taskId: trimmedTaskId,
      tail: options.tail,
    });
  }

  /**
   * Request a running background task to stop. Sends SIGTERM with a
   * grace period (handled by the core BPM); subscribers receive a
   * `background.task.terminated` event when the kill settles. Calls
   * for unknown or already-terminal task ids are no-ops at the core
   * level — this method does not throw in those cases.
   */
  async stopBackgroundTask(
    taskId: string,
    options: { reason?: string } = {},
  ): Promise<void> {
    this.ensureOpen();
    const trimmedTaskId = normalizeRequiredString(
      taskId,
      'Task id cannot be empty',
      ErrorCodes.BACKGROUND_TASK_ID_EMPTY,
    );
    await this.rpc.stopBackgroundTask({
      sessionId: this.id,
      taskId: trimmedTaskId,
      reason: options.reason,
    });
  }

  /**
   * Return the absolute path to the task's `output.log` on disk, or
   * `undefined` when the task is unknown or has no persisted output.
   * Callers can hand the path to an external pager.
   */
  async getBackgroundTaskOutputPath(taskId: string): Promise<string | undefined> {
    this.ensureOpen();
    const trimmedTaskId = normalizeRequiredString(
      taskId,
      'Task id cannot be empty',
      ErrorCodes.BACKGROUND_TASK_ID_EMPTY,
    );
    return this.rpc.getBackgroundTaskOutputPath({
      sessionId: this.id,
      taskId: trimmedTaskId,
    });
  }

  async listMcpServers(): Promise<readonly McpServerInfo[]> {
    this.ensureOpen();
    return this.rpc.listMcpServers({ sessionId: this.id });
  }

  async getMcpStartupMetrics(): Promise<McpStartupMetrics> {
    this.ensureOpen();
    return this.rpc.getMcpStartupMetrics({ sessionId: this.id });
  }

  async reconnectMcpServer(name: string): Promise<void> {
    this.ensureOpen();
    await this.rpc.reconnectMcpServer({ sessionId: this.id, name });
  }

  async addMcpServer(name: string, config: Record<string, unknown>): Promise<void> {
    this.ensureOpen();
    await this.rpc.addMcpServer({ sessionId: this.id, name, config });
  }

  async stopMcpServer(name: string): Promise<void> {
    this.ensureOpen();
    await this.rpc.stopMcpServer({ sessionId: this.id, name });
  }

  async removeMcpServer(name: string): Promise<void> {
    this.ensureOpen();
    await this.rpc.removeMcpServer({ sessionId: this.id, name });
  }

  /**
   * Replace the tool approval policy of a running MCP server.
   *
   * Runtime-only: the declaration in `mcp.json` is left untouched, so the
   * next session starts from the file again. Callers that want the choice to
   * stick must write it to the declaration themselves.
   */
  async setMcpToolPolicy(name: string, policy: McpToolPolicy | undefined): Promise<void> {
    this.ensureOpen();
    await this.rpc.setMcpToolPolicy({ sessionId: this.id, name, policy });
  }

  async getComputerUseStatus(): Promise<ComputerUseStatus> {
    this.ensureOpen();
    return this.rpc.getComputerUseStatus({ sessionId: this.id });
  }

  /**
   * Toggle desktop computer use for this live session.
   *
   * Persisting the preference is the caller's job (`setConfig`); this only
   * changes what the running session serves, so a settings screen can apply a
   * switch without forcing the user to open a new session.
   */
  async setComputerUseEnabled(enabled: boolean): Promise<ComputerUseStatus> {
    this.ensureOpen();
    return this.rpc.setComputerUseEnabled({ sessionId: this.id, enabled });
  }

  async listPlugins(): Promise<readonly PluginSummary[]> {
    this.ensureOpen();
    return this.rpc.listPlugins();
  }

  async installPlugin(source: string): Promise<PluginSummary> {
    this.ensureOpen();
    return this.rpc.installPlugin(source);
  }

  async setPluginEnabled(id: string, enabled: boolean): Promise<void> {
    this.ensureOpen();
    await this.rpc.setPluginEnabled(id, enabled);
  }

  async setPluginMcpServerEnabled(
    id: string,
    server: string,
    enabled: boolean,
  ): Promise<void> {
    this.ensureOpen();
    await this.rpc.setPluginMcpServerEnabled(id, server, enabled);
  }

  async removePlugin(id: string): Promise<void> {
    this.ensureOpen();
    await this.rpc.removePlugin(id);
  }

  async reloadPlugins(): Promise<ReloadSummary> {
    this.ensureOpen();
    return this.rpc.reloadPlugins();
  }

  async getPluginInfo(id: string): Promise<PluginInfo> {
    this.ensureOpen();
    return this.rpc.getPluginInfo(id);
  }

  async activateSkill(name: string, args?: string): Promise<void> {
    this.ensureOpen();
    const skillName = normalizeRequiredString(
      name,
      'Skill name cannot be empty',
      ErrorCodes.SKILL_NAME_EMPTY,
    );
    const skillArgs = normalizeOptionalString(args);
    await this.rpc.activateSkill({
      sessionId: this.id,
      name: skillName,
      ...(skillArgs !== undefined ? { args: skillArgs } : {}),
    });
  }

  /**
   * Remove the last N user-prompt turns from the conversation history.
   * The TUI is responsible for cleaning up the corresponding transcript
   * entries and UI components after this call succeeds.
   */
  async undoHistory(count: number = 1): Promise<void> {
    this.ensureOpen();
    await this.rpc.undoHistory({ sessionId: this.id, count });
  }

  async writeMetadata(): Promise<void> {
    this.ensureOpen();
    await this.rpc.updateSessionMetadata({
      sessionId: this.id,
      metadata: { custom: this.metadata },
    });
  }

  /** Fire-and-forget: extract memory memos on session exit. */
  async extractMemoriesOnExit(options?: RPCCallOptions): Promise<void> {
    this.ensureOpen();
    await this.rpc.extractMemoriesOnExit({ sessionId: this.id }, options);
  }

  async sideQuestion(question: string): Promise<string> {
    this.ensureOpen();
    return this.rpc.sideQuestion(this.id, question);
  }

  async createGoal(objective: string, options?: { completionCriterion?: string; replace?: boolean }): Promise<GoalSnapshotData> {
    this.ensureOpen();
    return this.rpc.createGoal({
      sessionId: this.id,
      objective,
      completionCriterion: options?.completionCriterion,
      replace: options?.replace,
    });
  }

  async updateGoalStatus(status: 'active' | 'complete' | 'paused' | 'blocked'): Promise<GoalSnapshotData | null> {
    this.ensureOpen();
    return this.rpc.updateGoalStatus({ sessionId: this.id, status });
  }

  async cancelGoal(): Promise<GoalSnapshotData | null> {
    this.ensureOpen();
    return this.rpc.cancelGoal({ sessionId: this.id });
  }

  async getGoal(): Promise<GetGoalResult> {
    this.ensureOpen();
    return this.rpc.getGoal({ sessionId: this.id });
  }

  async setGoalBudget(value: number, unit: 'turns' | 'tokens' | 'milliseconds' | 'seconds' | 'minutes' | 'hours'): Promise<GoalSnapshotData> {
    this.ensureOpen();
    return this.rpc.setGoalBudget({ sessionId: this.id, value, unit });
  }

  async close(options: { extractMemories?: boolean } = {}): Promise<void> {
    if (this.closing !== undefined) return this.closing;
    if (this.closed) return;
    const closing = this.closeInternal(options);
    this.closing = closing;
    void closing.then(
      () => {
        if (this.closing === closing) this.closing = undefined;
      },
      () => {
        if (this.closing === closing) this.closing = undefined;
      },
    );
    return closing;
  }

  private async closeInternal(options: { extractMemories?: boolean }): Promise<void> {
    // Detach host observers and reverse-RPC handlers immediately so no events
    // or approval/question dialogs fire into a session that already reports
    // `isClosed === true` during the up-to-30s exit memory extraction window.
    this.clearEventSubscriptions();
    this.rpc.clearSessionHandlers(this.id);
    const extractionAbortController = new AbortController();
    let extractionTimeout: NodeJS.Timeout | undefined;
    if (options.extractMemories !== false) {
      try {
        // Extract memories before closing — give it enough time for LLM
        const extraction = this.rpc
          .extractMemoriesOnExit(
            { sessionId: this.id },
            { signal: extractionAbortController.signal },
          )
          .catch(() => {});
        await Promise.race([
          extraction,
          new Promise<void>((resolve) => {
            extractionTimeout = setTimeout(() => {
              extractionAbortController.abort();
              resolve();
            }, MEMORY_EXTRACTION_CLOSE_TIMEOUT_MS);
          }),
        ]);
      } catch {
        // Never let extraction failure block session close
      } finally {
        if (extractionTimeout !== undefined) clearTimeout(extractionTimeout);
      }
    }
    this.closed = true;
    try {
      await this.rpc.closeSession({ sessionId: this.id });
    } finally {
      this.clearEventSubscriptions();
      this.rpc.clearSessionHandlers(this.id);
      await this.onClose?.();
    }
  }

  private clearEventSubscriptions(): void {
    for (const unsubscribe of Array.from(this.eventSubscriptions)) {
      try {
        unsubscribe();
      } catch {
        // Listener teardown is best-effort; handler and session cleanup below
        // must still run even if a third-party unsubscribe implementation fails.
      }
    }
    this.eventSubscriptions.clear();
  }

  /** @internal */
  emitMetaUpdated(patch: { readonly title?: string | undefined }): void {
    this.emit({
      type: 'session.meta.updated',
      sessionId: this.id,
      agentId: MAIN_AGENT_ID,
      title: patch.title,
      patch,
    });
  }

  private emit(event: Event): void {
    this.rpc.receiveEvent(event);
  }

  private ensureOpen(): void {
    if (this.closed || this.closing !== undefined) {
      throw new LmcodeError(ErrorCodes.SESSION_CLOSED, 'Session is closed');
    }
  }
}

function normalizePromptInput(input: string | PromptInput): PromptInput {
  if (typeof input === 'string') {
    if (input.trim().length === 0) {
      throw new LmcodeError(ErrorCodes.REQUEST_PROMPT_INPUT_EMPTY, 'Prompt input cannot be empty');
    }
    return [{ type: 'text', text: input }];
  }

  if (input.length === 0) {
    throw new LmcodeError(ErrorCodes.REQUEST_PROMPT_INPUT_EMPTY, 'Prompt input cannot be empty');
  }

  for (const part of input) {
    switch (part.type) {
      case 'text':
        if (part.text.trim().length === 0) {
          throw new LmcodeError(
            ErrorCodes.REQUEST_PROMPT_INPUT_EMPTY,
            'Prompt input cannot contain empty text parts',
          );
        }
        break;
      case 'image_url':
        if (part.imageUrl.url.trim().length === 0) {
          throw new LmcodeError(
            ErrorCodes.REQUEST_PROMPT_INPUT_EMPTY,
            'Prompt input cannot contain empty image URLs',
          );
        }
        break;
      case 'video_url':
        if (part.videoUrl.url.trim().length === 0) {
          throw new LmcodeError(
            ErrorCodes.REQUEST_PROMPT_INPUT_EMPTY,
            'Prompt input cannot contain empty video URLs',
          );
        }
        break;
    }
  }
  return input;
}

function normalizeRequiredString(
  value: string,
  message: string,
  code: LmcodeErrorCode,
): string {
  const normalized = value.trim();
  if (normalized.length === 0) {
    throw new LmcodeError(code, message);
  }
  return normalized;
}

function normalizeOptionalString(value: string | undefined): string | undefined {
  if (value === undefined) return undefined;
  const normalized = value.trim();
  return normalized.length > 0 ? normalized : undefined;
}

function isPermissionMode(value: unknown): value is PermissionMode {
  return value === 'yolo' || value === 'manual' || value === 'auto';
}

function resumeStateFromSummary(
  summary: SessionSummary | undefined,
): ResumedSessionState | undefined {
  if (!hasResumeState(summary)) return undefined;
  return {
    sessionMetadata: summary.sessionMetadata,
    agents: summary.agents,
    warning: summary.warning,
  };
}

function hasResumeState(
  summary: SessionSummary | undefined,
): summary is SessionSummary & ResumedSessionState {
  return (
    summary !== undefined &&
    typeof (summary as { readonly sessionMetadata?: unknown }).sessionMetadata === 'object' &&
    (summary as { readonly sessionMetadata?: unknown }).sessionMetadata !== null &&
    typeof (summary as { readonly agents?: unknown }).agents === 'object' &&
    (summary as { readonly agents?: unknown }).agents !== null
  );
}
