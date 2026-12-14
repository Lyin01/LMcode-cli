import {
  createRPC,
  ErrorCodes,
  LmcodeCore,
  log,
  makeErrorPayload,
  resolveLmcodeHome,
  type AgentContextData,
  type ApprovalRequest,
  type ApprovalResponse,
  type CoreAPI,
  type Event,
  type ExperimentalFlagMap,
  type OAuthTokenProviderResolver,
  type QuestionRequest,
  type QuestionResult,
  type GetGoalResult,
  type GoalSnapshotData,
  type RPCCallOptions,
  type RPCMethods,
  type SDKAPI,
  type SessionMeta,
  type ToolCallRequest,
  type ToolCallResponse,
} from '@lmcode-cli/agent-core';
import { createLmcodeDefaultHeaders } from '@lmcode-cli/config';

import type { ApprovalHandler, QuestionHandler } from './events';
import type {
  BackgroundTaskInfo,
  CreateSessionOptions,
  ExportSessionInput,
  ExportSessionResult,
  ForkSessionInput,
  GetConfigOptions,
  LmcodeConfig,
  LmcodeConfigPatch,
  ListSessionsOptions,
  McpServerInfo,
  McpStartupMetrics,
  McpToolPolicy,
  ComputerUseStatus,
  PermissionMode,
  PluginInfo,
  PluginSummary,
  ReloadSummary,
  CompactOptions,
  CreateCronJobInput,
  CronJobInfo,
  SessionPlan,
  SessionStats,
  SessionStatus,
  SessionUsage,
  PromptInput,
  RenameSessionInput,
  ResumeSessionInput,
  ResumedSessionSummary,
  SessionSummary,
  SkillSummary,
  Unsubscribe,
  LmcodeHostIdentity,
} from './types';

const MAIN_AGENT_ID = 'main';

export interface SDKRpcClientOptions {
  readonly homeDir?: string | undefined;
  readonly configPath?: string | undefined;
  readonly identity?: LmcodeHostIdentity | undefined;
  readonly resolveOAuthTokenProvider?: OAuthTokenProviderResolver | undefined;
  readonly skillDirs?: readonly string[];
}

export interface SessionPromptRpcInput {
  readonly sessionId: string;
  readonly input: PromptInput;
}

export interface SessionIdRpcInput {
  readonly sessionId: string;
}

export interface SetSessionModelRpcInput extends SessionIdRpcInput {
  readonly model: string;
}

export interface SetSessionModelRpcResult {
  readonly model: string;
  readonly providerName?: string | undefined;
}

export interface SetSessionThinkingRpcInput extends SessionIdRpcInput {
  readonly level: string;
}

export interface SetSessionPermissionRpcInput extends SessionIdRpcInput {
  readonly mode: PermissionMode;
}

export interface SetSessionPlanModeRpcInput extends SessionIdRpcInput {
  readonly enabled: boolean;
}

export interface SetSessionWolfPackModeRpcInput extends SessionIdRpcInput {
  readonly enabled: boolean;
}

export interface ActivateSkillRpcInput extends SessionIdRpcInput {
  readonly name: string;
  readonly args?: string | undefined;
}

export interface CreateGoalRpcInput extends SessionIdRpcInput {
  readonly objective: string;
  readonly completionCriterion?: string;
  readonly replace?: boolean;
}

export interface UpdateGoalStatusRpcInput extends SessionIdRpcInput {
  readonly status: 'active' | 'complete' | 'paused' | 'blocked';
}

export interface SetGoalBudgetRpcInput extends SessionIdRpcInput {
  readonly value: number;
  readonly unit: 'turns' | 'tokens' | 'milliseconds' | 'seconds' | 'minutes' | 'hours';
}

export interface CreateCronJobRpcInput extends SessionIdRpcInput, CreateCronJobInput {}

export interface DeleteCronJobRpcInput extends SessionIdRpcInput {
  readonly id: string;
}

export interface ReconnectMcpServerRpcInput extends SessionIdRpcInput {
  readonly name: string;
}

export interface AddMcpServerRpcInput extends SessionIdRpcInput {
  readonly name: string;
  readonly config: Record<string, unknown>;
}

export interface RemoveMcpServerRpcInput extends SessionIdRpcInput {
  readonly name: string;
}

export interface SetMcpToolPolicyRpcInput extends SessionIdRpcInput {
  readonly name: string;
  readonly policy: McpToolPolicy | undefined;
}

export interface SetComputerUseEnabledRpcInput extends SessionIdRpcInput {
  readonly enabled: boolean;
}

type ResolvedCoreAPI = RPCMethods<CoreAPI>;

export class SDKRpcClient {
  readonly core: LmcodeCore;
  interactiveAgentId = MAIN_AGENT_ID;
  private readonly sessionInteractiveAgents = new Map<string, string>();
  private readonly ready: Promise<void>;
  private rpc: ResolvedCoreAPI | undefined;
  private readonly eventListeners = new Set<(event: Event) => void>();
  private readonly approvalHandlers = new Map<string, ApprovalHandler>();
  private readonly questionHandlers = new Map<string, QuestionHandler>();

  constructor(options: SDKRpcClientOptions = {}) {
    const [coreRpc, sdkRpc] = createRPC<CoreAPI, SDKAPI>();
    const homeDir = resolveLmcodeHome(options.homeDir);
    const lmcodeRequestHeaders =
      options.identity === undefined
        ? undefined
        : createLmcodeDefaultHeaders({ homeDir, ...options.identity });
    this.core = new LmcodeCore(coreRpc, {
      homeDir: options.homeDir,
      configPath: options.configPath,
      lmcodeRequestHeaders,
      resolveOAuthTokenProvider: options.resolveOAuthTokenProvider,
      skillDirs: options.skillDirs,
    });
    this.ready = sdkRpc(new ClientAPI(this)).then((rpc) => {
      this.rpc = rpc;
    });
  }

  get homeDir(): string {
    return this.core.homeDir;
  }

  get configPath(): string {
    return this.core.configPath;
  }

  async preflight(): Promise<void> {
    await this.core.preflight();
  }

  async createSession(input: CreateSessionOptions): Promise<SessionSummary> {
    const rpc = await this.getRpc();
    const { planMode, ...coreInput } = input;
    void planMode;
    return rpc.createSession(coreInput);
  }

  async resumeSession(input: ResumeSessionInput): Promise<ResumedSessionSummary> {
    const rpc = await this.getRpc();
    return rpc.resumeSession({
      sessionId: input.id,
      additionalSystemPrompt: input.additionalSystemPrompt,
    });
  }

  async forkSession(input: ForkSessionInput): Promise<SessionSummary> {
    const rpc = await this.getRpc();
    return rpc.forkSession({
      sessionId: input.id,
      id: input.forkId,
      workDir: input.workDir,
      title: input.title,
      metadata: input.metadata,
    });
  }

  async closeSession(input: SessionIdRpcInput): Promise<void> {
    const rpc = await this.getRpc();
    try {
      return await rpc.closeSession({ sessionId: input.sessionId });
    } finally {
      this.sessionInteractiveAgents.delete(input.sessionId);
    }
  }

  async deleteSession(input: SessionIdRpcInput): Promise<void> {
    const rpc = await this.getRpc();
    return rpc.deleteSession({ sessionId: input.sessionId });
  }

  async listSessions(input: ListSessionsOptions = {}): Promise<readonly SessionSummary[]> {
    const rpc = await this.getRpc();
    return rpc.listSessions(input);
  }

  async renameSession(input: RenameSessionInput): Promise<void> {
    const rpc = await this.getRpc();
    return rpc.renameSession({
      sessionId: input.id,
      title: input.title,
    });
  }

  async exportSession(input: ExportSessionInput): Promise<ExportSessionResult> {
    const rpc = await this.getRpc();
    return rpc.exportSession({
      sessionId: input.id,
      outputPath: input.outputPath,
      includeGlobalLog: input.includeGlobalLog,
      version: input.version,
      installSource: input.installSource,
      shellEnv: input.shellEnv,
    });
  }

  async getConfig(input?: GetConfigOptions): Promise<LmcodeConfig> {
    const rpc = await this.getRpc();
    return rpc.getGlobalConfig(input ?? {});
  }

  async getExperimentalFlags(): Promise<ExperimentalFlagMap> {
    const rpc = await this.getRpc();
    return rpc.getExperimentalFlags({});
  }

  async setConfig(input: LmcodeConfigPatch): Promise<LmcodeConfig> {
    const rpc = await this.getRpc();
    return rpc.setGlobalConfig(input);
  }

  async removeProvider(providerId: string): Promise<LmcodeConfig> {
    const rpc = await this.getRpc();
    return rpc.removeProvider({ providerId });
  }

  async removeModel(modelId: string): Promise<LmcodeConfig> {
    const rpc = await this.getRpc();
    return rpc.removeModel({ modelId });
  }

  getSessionInteractiveAgentId(sessionId: string): string {
    return this.sessionInteractiveAgents.get(sessionId) ?? this.interactiveAgentId;
  }

  setSessionInteractiveAgentId(sessionId: string, agentId: string): void {
    this.sessionInteractiveAgents.set(sessionId, agentId);
  }

  async prompt(input: SessionPromptRpcInput): Promise<void> {
    const rpc = await this.getRpc();
    return rpc.prompt({
      sessionId: input.sessionId,
      agentId: this.getSessionInteractiveAgentId(input.sessionId),
      input: input.input,
    });
  }

  async steer(input: SessionPromptRpcInput): Promise<void> {
    const rpc = await this.getRpc();
    return rpc.steer({
      sessionId: input.sessionId,
      agentId: this.getSessionInteractiveAgentId(input.sessionId),
      input: input.input,
    });
  }

  async generateAgentsMd(input: SessionIdRpcInput): Promise<void> {
    const rpc = await this.getRpc();
    return rpc.generateAgentsMd({ sessionId: input.sessionId });
  }

  async cancel(input: SessionIdRpcInput): Promise<void> {
    const rpc = await this.getRpc();
    return rpc.cancel({
      sessionId: input.sessionId,
      agentId: this.getSessionInteractiveAgentId(input.sessionId),
    });
  }

  async setModel(input: SetSessionModelRpcInput): Promise<SetSessionModelRpcResult> {
    const rpc = await this.getRpc();
    return rpc.setModel({
      sessionId: input.sessionId,
      agentId: this.getSessionInteractiveAgentId(input.sessionId),
      model: input.model,
    });
  }

  async setThinking(input: SetSessionThinkingRpcInput): Promise<void> {
    const rpc = await this.getRpc();
    return rpc.setThinking({
      sessionId: input.sessionId,
      agentId: this.getSessionInteractiveAgentId(input.sessionId),
      level: input.level,
    });
  }

  async setPermission(input: SetSessionPermissionRpcInput): Promise<void> {
    const rpc = await this.getRpc();
    return rpc.setPermission({
      sessionId: input.sessionId,
      agentId: this.getSessionInteractiveAgentId(input.sessionId),
      mode: input.mode,
    });
  }

  async setActiveTools(input: SessionIdRpcInput & { names: readonly string[] }): Promise<void> {
    const rpc = await this.getRpc();
    return rpc.setActiveTools({
      sessionId: input.sessionId,
      agentId: this.getSessionInteractiveAgentId(input.sessionId),
      names: [...input.names],
    });
  }

  async createGoal(input: CreateGoalRpcInput): Promise<GoalSnapshotData> {
    const rpc = await this.getRpc();
    return rpc.createGoal({
      sessionId: input.sessionId,
      agentId: this.getSessionInteractiveAgentId(input.sessionId),
      objective: input.objective,
      completionCriterion: input.completionCriterion,
      replace: input.replace,
    });
  }

  async updateGoalStatus(input: UpdateGoalStatusRpcInput): Promise<GoalSnapshotData | null> {
    const rpc = await this.getRpc();
    return rpc.updateGoalStatus({
      sessionId: input.sessionId,
      agentId: this.getSessionInteractiveAgentId(input.sessionId),
      status: input.status,
    });
  }

  async cancelGoal(input: SessionIdRpcInput): Promise<GoalSnapshotData | null> {
    const rpc = await this.getRpc();
    return rpc.cancelGoal({
      sessionId: input.sessionId,
      agentId: this.getSessionInteractiveAgentId(input.sessionId),
    });
  }

  async getGoal(input: SessionIdRpcInput): Promise<GetGoalResult> {
    const rpc = await this.getRpc();
    return rpc.getGoal({
      sessionId: input.sessionId,
      agentId: this.getSessionInteractiveAgentId(input.sessionId),
    });
  }

  async setGoalBudget(input: SetGoalBudgetRpcInput): Promise<GoalSnapshotData> {
    const rpc = await this.getRpc();
    return rpc.setGoalBudget({
      sessionId: input.sessionId,
      agentId: this.getSessionInteractiveAgentId(input.sessionId),
      value: input.value,
      unit: input.unit,
    });
  }

  async createCronJob(input: CreateCronJobRpcInput): Promise<CronJobInfo> {
    const rpc = await this.getRpc();
    return rpc.createCron({
      sessionId: input.sessionId,
      cron: input.cron,
      prompt: input.prompt,
      recurring: input.recurring,
    });
  }

  async listCronJobs(input: SessionIdRpcInput): Promise<readonly CronJobInfo[]> {
    const rpc = await this.getRpc();
    return rpc.listCron({ sessionId: input.sessionId });
  }

  async deleteCronJob(input: DeleteCronJobRpcInput): Promise<void> {
    const rpc = await this.getRpc();
    return rpc.deleteCron({ sessionId: input.sessionId, id: input.id });
  }

  async setPlanMode(input: SetSessionPlanModeRpcInput): Promise<void> {
    const rpc = await this.getRpc();
    const agentId = this.getSessionInteractiveAgentId(input.sessionId);
    if (!input.enabled) {
      return rpc.cancelPlan({
        sessionId: input.sessionId,
        agentId,
      });
    }
    return rpc.enterPlan({
      sessionId: input.sessionId,
      agentId,
    });
  }

  async setWolfpackMode(input: SetSessionWolfPackModeRpcInput): Promise<void> {
    const rpc = await this.getRpc();
    const agentId = this.getSessionInteractiveAgentId(input.sessionId);
    if (!input.enabled) {
      return rpc.exitWolfpack({
        sessionId: input.sessionId,
        agentId,
      });
    }
    return rpc.enterWolfpack({
      sessionId: input.sessionId,
      agentId,
    });
  }

  async getPlan(input: SessionIdRpcInput): Promise<SessionPlan> {
    const rpc = await this.getRpc();
    return rpc.getPlan({
      sessionId: input.sessionId,
      agentId: this.getSessionInteractiveAgentId(input.sessionId),
    });
  }

  async clearPlan(input: SessionIdRpcInput): Promise<void> {
    const rpc = await this.getRpc();
    await rpc.clearPlan({
      sessionId: input.sessionId,
      agentId: this.getSessionInteractiveAgentId(input.sessionId),
    });
  }

  async compact(input: SessionIdRpcInput & CompactOptions): Promise<void> {
    const rpc = await this.getRpc();
    return rpc.beginCompaction({
      sessionId: input.sessionId,
      agentId: this.getSessionInteractiveAgentId(input.sessionId),
      ...(input.instruction !== undefined ? { instruction: input.instruction } : {}),
    });
  }

  async cancelCompaction(input: SessionIdRpcInput): Promise<void> {
    const rpc = await this.getRpc();
    return rpc.cancelCompaction({
      sessionId: input.sessionId,
      agentId: this.getSessionInteractiveAgentId(input.sessionId),
    });
  }

  async getContext(input: SessionIdRpcInput): Promise<AgentContextData> {
    const rpc = await this.getRpc();
    return rpc.getContext({
      sessionId: input.sessionId,
      agentId: this.getSessionInteractiveAgentId(input.sessionId),
    });
  }

  async getUsage(input: SessionIdRpcInput): Promise<SessionUsage> {
    const rpc = await this.getRpc();
    return rpc.getUsage({
      sessionId: input.sessionId,
      agentId: this.getSessionInteractiveAgentId(input.sessionId),
    });
  }

  async getStats(input: SessionIdRpcInput): Promise<SessionStats> {
    const rpc = await this.getRpc();
    return rpc.getStats({
      sessionId: input.sessionId,
      agentId: this.getSessionInteractiveAgentId(input.sessionId),
    });
  }

  async getSessionMetadata(input: SessionIdRpcInput): Promise<SessionMeta> {
    const rpc = await this.getRpc();
    return rpc.getSessionMetadata({ sessionId: input.sessionId });
  }

  async updateSessionMetadata(
    input: SessionIdRpcInput & { metadata: Partial<Omit<SessionMeta, 'agents'>> },
  ): Promise<void> {
    const rpc = await this.getRpc();
    return rpc.updateSessionMetadata({ sessionId: input.sessionId, metadata: input.metadata });
  }

  async getStatus(input: SessionIdRpcInput): Promise<SessionStatus> {
    const rpc = await this.getRpc();
    const agentId = this.getSessionInteractiveAgentId(input.sessionId);
    const config = await rpc.getConfig({
      sessionId: input.sessionId,
      agentId,
    });
    const context = await rpc.getContext({
      sessionId: input.sessionId,
      agentId,
    });
    const permission = await rpc.getPermission({
      sessionId: input.sessionId,
      agentId,
    });
    const plan = await rpc.getPlan({
      sessionId: input.sessionId,
      agentId,
    });
    const usage = await rpc.getUsage({
      sessionId: input.sessionId,
      agentId,
    });
    const maxContextTokens = config.modelCapabilities?.max_context_tokens ?? 0;
    const contextTokens = context.tokenCount;
    const contextUsage = maxContextTokens > 0 ? contextTokens / maxContextTokens : 0;
    const hasUsage =
      usage.byModel !== undefined || usage.total !== undefined || usage.currentTurn !== undefined;
    return {
      model: config.modelAlias ?? config.provider?.model,
      thinkingLevel: config.thinkingLevel,
      permission: permission.mode,
      planMode: plan !== null,
      contextTokens,
      maxContextTokens,
      contextUsage,
      usage: hasUsage ? usage : undefined,
    };
  }

  async listSkills(input: SessionIdRpcInput): Promise<readonly SkillSummary[]> {
    const rpc = await this.getRpc();
    return rpc.listSkills({ sessionId: input.sessionId });
  }

  async listBackgroundTasks(
    input: SessionIdRpcInput & { activeOnly?: boolean; limit?: number },
  ): Promise<readonly BackgroundTaskInfo[]> {
    const rpc = await this.getRpc();
    return rpc.getBackground({
      sessionId: input.sessionId,
      agentId: this.getSessionInteractiveAgentId(input.sessionId),
      activeOnly: input.activeOnly,
      limit: input.limit,
    });
  }

  async getBackgroundTaskOutput(
    input: SessionIdRpcInput & { taskId: string; tail?: number },
  ): Promise<string> {
    const rpc = await this.getRpc();
    return rpc.getBackgroundOutput({
      sessionId: input.sessionId,
      agentId: this.getSessionInteractiveAgentId(input.sessionId),
      taskId: input.taskId,
      tail: input.tail,
    });
  }

  async getBackgroundTaskOutputPath(
    input: SessionIdRpcInput & { taskId: string },
  ): Promise<string | undefined> {
    const rpc = await this.getRpc();
    return rpc.getBackgroundOutputPath({
      sessionId: input.sessionId,
      agentId: this.getSessionInteractiveAgentId(input.sessionId),
      taskId: input.taskId,
    });
  }

  async stopBackgroundTask(
    input: SessionIdRpcInput & { taskId: string; reason?: string },
  ): Promise<void> {
    const rpc = await this.getRpc();
    return rpc.stopBackground({
      sessionId: input.sessionId,
      agentId: this.getSessionInteractiveAgentId(input.sessionId),
      taskId: input.taskId,
      reason: input.reason,
    });
  }

  async listMcpServers(input: SessionIdRpcInput): Promise<readonly McpServerInfo[]> {
    const rpc = await this.getRpc();
    return rpc.listMcpServers({ sessionId: input.sessionId });
  }

  async getMcpStartupMetrics(input: SessionIdRpcInput): Promise<McpStartupMetrics> {
    const rpc = await this.getRpc();
    return rpc.getMcpStartupMetrics({ sessionId: input.sessionId });
  }

  async reconnectMcpServer(input: ReconnectMcpServerRpcInput): Promise<void> {
    const rpc = await this.getRpc();
    return rpc.reconnectMcpServer({ sessionId: input.sessionId, name: input.name });
  }

  async addMcpServer(input: AddMcpServerRpcInput): Promise<void> {
    const rpc = await this.getRpc();
    return rpc.addMcpServer({
      sessionId: input.sessionId,
      name: input.name,
      // config shape is validated by McpServerConfigSchema in the core
      config: input.config as never,
    });
  }

  async stopMcpServer(input: RemoveMcpServerRpcInput): Promise<void> {
    const rpc = await this.getRpc();
    return rpc.stopMcpServer({ sessionId: input.sessionId, name: input.name });
  }

  async removeMcpServer(input: RemoveMcpServerRpcInput): Promise<void> {
    const rpc = await this.getRpc();
    return rpc.removeMcpServer({ sessionId: input.sessionId, name: input.name });
  }

  async setMcpToolPolicy(input: SetMcpToolPolicyRpcInput): Promise<void> {
    const rpc = await this.getRpc();
    return rpc.setMcpToolPolicy({
      sessionId: input.sessionId,
      name: input.name,
      policy: input.policy,
    });
  }

  async getComputerUseStatus(input: SessionIdRpcInput): Promise<ComputerUseStatus> {
    const rpc = await this.getRpc();
    return rpc.getComputerUseStatus({ sessionId: input.sessionId });
  }

  async setComputerUseEnabled(input: SetComputerUseEnabledRpcInput): Promise<ComputerUseStatus> {
    const rpc = await this.getRpc();
    return rpc.setComputerUseEnabled({ sessionId: input.sessionId, enabled: input.enabled });
  }

  async listPlugins(): Promise<readonly PluginSummary[]> {
    const rpc = await this.getRpc();
    return rpc.listPlugins({});
  }

  async installPlugin(source: string): Promise<PluginSummary> {
    const rpc = await this.getRpc();
    return rpc.installPlugin({ source });
  }

  async setPluginEnabled(id: string, enabled: boolean): Promise<void> {
    const rpc = await this.getRpc();
    return rpc.setPluginEnabled({ id, enabled });
  }

  async setPluginMcpServerEnabled(
    id: string,
    server: string,
    enabled: boolean,
  ): Promise<void> {
    const rpc = await this.getRpc();
    return rpc.setPluginMcpServerEnabled({ id, server, enabled });
  }

  async removePlugin(id: string): Promise<void> {
    const rpc = await this.getRpc();
    return rpc.removePlugin({ id });
  }

  async reloadPlugins(): Promise<ReloadSummary> {
    const rpc = await this.getRpc();
    return rpc.reloadPlugins({});
  }

  async getPluginInfo(id: string): Promise<PluginInfo> {
    const rpc = await this.getRpc();
    return rpc.getPluginInfo({ id });
  }

  async activateSkill(input: ActivateSkillRpcInput): Promise<void> {
    const rpc = await this.getRpc();
    return rpc.activateSkill({
      sessionId: input.sessionId,
      agentId: this.getSessionInteractiveAgentId(input.sessionId),
      name: input.name,
      args: input.args,
    });
  }

  async undoHistory(input: { sessionId: string; count: number }): Promise<void> {
    const rpc = await this.getRpc();
    return rpc.undoHistory({
      sessionId: input.sessionId,
      agentId: this.getSessionInteractiveAgentId(input.sessionId),
      count: input.count,
    });
  }

  onEvent(listener: (event: Event) => void): Unsubscribe {
    this.eventListeners.add(listener);
    return () => {
      this.eventListeners.delete(listener);
    };
  }

  receiveEvent(event: Event): void {
    // Host observers are outside the agent's trust boundary. Snapshot the set
    // so subscriptions added while dispatching start with the next event, and
    // isolate each callback so one broken UI/plugin listener cannot starve the
    // remaining observers or reject the core's reverse-RPC notification.
    for (const listener of Array.from(this.eventListeners)) {
      try {
        listener(event);
      } catch (error) {
        log.warn('SDK event listener failed', {
          error,
          eventType: event.type,
          sessionId: event.sessionId,
          agentId: event.agentId,
        });
      }
    }
  }

  setApprovalHandler(sessionId: string, handler: ApprovalHandler | undefined): void {
    if (handler === undefined) {
      this.approvalHandlers.delete(sessionId);
      return;
    }
    this.approvalHandlers.set(sessionId, handler);
  }

  setQuestionHandler(sessionId: string, handler: QuestionHandler | undefined): void {
    if (handler === undefined) {
      this.questionHandlers.delete(sessionId);
      return;
    }
    this.questionHandlers.set(sessionId, handler);
  }

  clearSessionHandlers(sessionId: string): void {
    this.approvalHandlers.delete(sessionId);
    this.questionHandlers.delete(sessionId);
  }

  clearSessionState(sessionId: string): void {
    this.clearSessionHandlers(sessionId);
    this.sessionInteractiveAgents.delete(sessionId);
  }

  async extractMemoriesOnExit(
    input: SessionIdRpcInput,
    options?: RPCCallOptions,
  ): Promise<void> {
    const rpc = await this.getRpc();
    return rpc.extractMemoriesOnExit(
      {
        sessionId: input.sessionId,
        agentId: this.getSessionInteractiveAgentId(input.sessionId),
      },
      options,
    );
  }

  async sideQuestion(sessionId: string, question: string): Promise<string> {
    const rpc = await this.getRpc();
    const result = await rpc.sideQuestion({
      sessionId,
      agentId: this.getSessionInteractiveAgentId(sessionId),
      question,
    });
    return result.answer;
  }

  async requestApproval(
    request: ApprovalRequest & { sessionId: string; agentId: string },
  ): Promise<ApprovalResponse> {
    const handler = this.approvalHandlers.get(request.sessionId);
    if (handler === undefined) {
      return {
        decision: 'cancelled',
        feedback: 'No approval handler registered.',
      };
    }

    try {
      return await handler(request);
    } catch (error) {
      this.receiveEvent({
        type: 'error',
        sessionId: request.sessionId,
        agentId: request.agentId,
        ...makeErrorPayload(ErrorCodes.SESSION_APPROVAL_HANDLER_ERROR, errorMessage(error)),
      });
      return {
        decision: 'cancelled',
        feedback: 'Approval handler failed.',
      };
    }
  }

  async requestQuestion(
    request: QuestionRequest & { sessionId: string; agentId: string },
  ): Promise<QuestionResult> {
    const handler = this.questionHandlers.get(request.sessionId);
    if (handler === undefined) return null;

    try {
      return await handler(request);
    } catch (error) {
      this.receiveEvent({
        type: 'error',
        sessionId: request.sessionId,
        agentId: request.agentId,
        ...makeErrorPayload(ErrorCodes.SESSION_QUESTION_HANDLER_ERROR, errorMessage(error)),
      });
      return null;
    }
  }

  async toolCall(request: ToolCallRequest): Promise<ToolCallResponse> {
    return {
      output: `SDK custom tool calls are not supported: ${request.toolCallId}`,
      isError: true,
    };
  }

  private async getRpc(): Promise<ResolvedCoreAPI> {
    await this.ready;
    if (this.rpc === undefined) {
      throw new Error('SDK RPC client was not initialized.');
    }
    return this.rpc;
  }
}

export class ClientAPI implements SDKAPI {
  constructor(readonly client: SDKRpcClient) {}

  emitEvent(event: Event): void {
    this.client.receiveEvent(event);
  }

  requestApproval(
    request: ApprovalRequest & { sessionId: string; agentId: string },
  ): Promise<ApprovalResponse> {
    return this.client.requestApproval(request);
  }

  requestQuestion(
    request: QuestionRequest & { sessionId: string; agentId: string },
  ): Promise<QuestionResult> {
    return this.client.requestQuestion(request);
  }

  toolCall(request: ToolCallRequest): Promise<ToolCallResponse> {
    return this.client.toolCall(request);
  }
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}
