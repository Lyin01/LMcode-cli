import { homedir } from 'node:os';
import { join } from 'pathe';
import type { Jian } from '@lmcode-cli/jian';

import { ErrorCodes, LmcodeError } from '#/errors';
import { getRootLogger, log } from '#/logging/logger';
import type { Logger, SessionLogHandle } from '#/logging/types';
import type { SDKSessionRPC } from '#/rpc';
import { proxyWithExtraPayload } from '#/rpc/types';

import { Agent, type AgentOptions, type AgentType } from '../agent';
import { ComputerUseController, type ComputerUseProviderId } from '../computer-use';
import { HookEngine, type HookDef } from './hooks';
import type { PermissionManagerOptions, PermissionRule } from '../agent/permission';
import { parseBooleanEnv, resolveConfigValue, type BackgroundConfig, type LmcodeConfig } from '../config';
import { makeErrorPayload } from '../errors';
import {
  McpConnectionManager,
  McpOAuthService,
  type McpServerEntry,
  type SessionMcpConfig,
} from '../mcp';
import type { EnabledPluginSessionStart } from '../plugin';
import {
  DEFAULT_AGENT_PROFILES,
  DEFAULT_INIT_PROMPT,
  loadAgentsMd,
  prepareSystemPromptContext,
  type PreparedSystemPromptContext,
  type ResolvedAgentProfile,
} from '../profile';
import type { ProviderManager } from './provider-manager';
import {
  registerBuiltinSkills,
  resolveSkillRoots,
  SkillRegistry,
  summarizeSkill,
  type SkillRoot,
  type SkillSummary,
} from '../skill';
import { SessionSubagentHost } from './subagent-host';
import type { ToolServices } from '../tools/support/services';
import { reapOrphanedHeadlessBrowsers } from '../utils/headless-reaper';
import { closeAllValidationBrowsers } from '../utils/self-healing';

export interface SessionOptions {
  readonly jian: Jian;
  readonly config?: LmcodeConfig;
  readonly id?: string | undefined;
  readonly homedir: string;
  readonly lmcodeHomeDir?: string;
  readonly rpc: SDKSessionRPC;
  readonly toolServices?: ToolServices;
  readonly initializeMainAgent?: boolean | undefined;
  readonly providerManager?: ProviderManager | undefined;
  readonly background?: BackgroundConfig | undefined;
  readonly hooks?: readonly HookDef[];
  readonly permissionRules?: readonly PermissionRule[];
  readonly skills?: SessionSkillConfig;
  readonly mcpConfig?: SessionMcpConfig;
  readonly pluginSessionStarts?: readonly EnabledPluginSessionStart[];
  readonly additionalSystemPrompt?: string | undefined;
}

export interface SessionSkillConfig {
  readonly userHomeDir?: string;
  readonly explicitDirs?: readonly string[];
  readonly extraDirs?: readonly string[];
  readonly pluginSkillRoots?: readonly SkillRoot[];
  readonly mergeAllAvailableSkills?: boolean;
  readonly builtinDir?: string;
}

export interface AgentMeta {
  readonly homedir: string;
  readonly type: AgentType;
  readonly parentAgentId: string | null;
}

export interface SessionMeta {
  createdAt: string;
  updatedAt: string;
  title: string;
  isCustomTitle: boolean;
  lastPrompt?: string;
  forkedFrom?: string;
  agents: Record<string, AgentMeta>;
  custom: Record<string, any>;
}

const BACKGROUND_KEEP_ALIVE_ON_EXIT_ENV = 'LMCODE_BACKGROUND_KEEP_ALIVE_ON_EXIT';
const ACTIVE_TURN_CLOSE_TIMEOUT_MS = 5_000;

export class Session {
  readonly rpc: SDKSessionRPC;
  readonly skills: SkillRegistry;
  readonly agents: Map<string, Agent> = new Map();
  readonly mcp: McpConnectionManager;
  /**
   * Desktop computer use. Owns the session's single provider slot, so this is
   * one controller per Session regardless of how many agents exist.
   */
  readonly computerUse: ComputerUseController;
  readonly log: Logger;
  private readonly logHandle: SessionLogHandle | undefined;
  readonly hookEngine: HookEngine;
  private agentIdCounter = 0;
  private readonly skillsReady: Promise<void>;
  metadata: SessionMeta = {
    createdAt: new Date().toISOString(),
    updatedAt: new Date().toISOString(),
    title: 'New Session',
    isCustomTitle: false,
    agents: {},
    custom: {},
  };
  private writeMetadataPromise = Promise.resolve();
  private readonly createdAtMs = Date.now();
  private closing: Promise<void> | undefined;
  private closed = false;

  constructor(public readonly options: SessionOptions) {
    // Attach the per-session log sink up front so the constructor's
    // fire-and-forget `loadSkills` / `loadMcpServers` failures (and
    // anything else that races) land in the session log, not just global.
    this.logHandle =
      options.id === undefined
        ? undefined
        : getRootLogger().attachSession({
            sessionId: options.id,
            sessionDir: options.homedir,
          });
    this.log =
      this.logHandle?.logger ??
      (options.id === undefined ? log : log.createChild({ sessionId: options.id }));
    this.rpc = options.rpc;
    this.hookEngine = new HookEngine(options.hooks, {
      cwd: options.jian.getcwd(),
      sessionId: options.id,
    });
    this.skills = new SkillRegistry({ sessionId: options.id });
    this.mcp = new McpConnectionManager({
      oauthService: new McpOAuthService({ lmcodeHomeDir: options.lmcodeHomeDir }),
      log: this.log,
      autoReconnect: true,
    });
    this.mcp.onStatusChange((entry) => {
      this.onMcpServerStatusChange(entry);
    });
    this.computerUse = new ComputerUseController({
      mcp: this.mcp,
      log: this.log,
      onStatusChange: (status) => {
        void this.rpc.emitEvent({ type: 'computer.use.status', agentId: 'main', status });
      },
    });
    this.skillsReady = this.loadSkills()
      .catch((error: unknown) => {
        this.log.error('skills load failed', error);
      })
      .then(() => {
        this.refreshAgentBuiltinTools();
      });
    void this.loadMcpServers().catch((error: unknown) => {
      this.emitInitialMcpLoadError(error);
    });
    void this.activateConfiguredComputerUse();
  }

  async createMain() {
    this.assertOpen();
    const { agent } = await this.createAgent({ type: 'main' }, DEFAULT_AGENT_PROFILES['agent']);
    this.assertOpen();
    await this.triggerSessionStart('startup');
    return agent;
  }

  async resume(): Promise<{ warning?: string }> {
    this.assertOpen();
    await this.skillsReady;
    this.assertOpen();
    const { agents } = await this.readMetadata();
    this.assertOpen();
    this.agents.clear();
    let warning: string | undefined;
    const contextByCwd = new Map<string, Promise<PreparedSystemPromptContext>>();
    const prepareAgentContext = (agent: Agent) => {
      const cwd = agent.config.cwd;
      let prepared = contextByCwd.get(cwd);
      if (prepared === undefined) {
        prepared = prepareSystemPromptContext(
          agent.jian.withCwd(cwd),
          this.options.lmcodeHomeDir,
        );
        contextByCwd.set(cwd, prepared);
      }
      return prepared;
    };
    const resumeTasks = Object.keys(agents).map(async (id) => {
      const agent = this.ensureResumeAgentInstantiated(id, agents);
      const result = await agent.resume(async () =>
        agent.renderSessionContext(await prepareAgentContext(agent)),
      );
      if (result.warning !== undefined && warning === undefined) {
        warning = result.warning;
      }
    });
    await Promise.all(resumeTasks);
    const resumeWarning = warning;
    // A session migrated from an external tool ships a wire without the
    // `config.update` bootstrap events a natively-created agent writes, so the
    // main agent comes back with an empty system prompt and no tools. Apply the
    // default profile so the resumed session is usable. Native sessions always
    // replay a non-empty system prompt and never enter this branch.
    const main = this.agents.get('main');
    const profile = DEFAULT_AGENT_PROFILES['agent'];
    // Reload AGENTS.md on every resume so edits take effect
    // without requiring session deletion / recreation.
    if (main !== undefined && profile !== undefined) {
      await this.bootstrapAgentProfile(main, profile, await prepareAgentContext(main));
    }
    if (main !== undefined && this.metadata.custom?.['recap']) {
      const recap = this.metadata.custom['recap'] as string;
      // Consume once so subsequent resumes do not duplicate the stale recap
      // into context and wire.jsonl.
      delete this.metadata.custom['recap'];
      main.context.appendSystemReminder(recap, {
        kind: 'injection',
        variant: 'recap',
      });
    }
    await this.triggerSessionStart('resume');
    return { warning: resumeWarning };
  }

  close(): Promise<void> {
    if (this.closed) return Promise.resolve();
    if (this.closing !== undefined) return this.closing;
    const closing = Promise.resolve()
      .then(() => this.closeInternal())
      .finally(() => {
        this.closed = true;
      });
    this.closing = closing;
    return closing;
  }

  private async closeInternal(): Promise<void> {
    try {
      // Stop schedulers before clearing activeTurn so no cron callback can
      // observe an idle agent and launch fresh work during teardown.
      await Promise.allSettled(
        Array.from(this.agents.values(), async (agent) => agent.cron?.stop()),
      );

      // Cancel any in-flight turn (and background in-process subagents) so the
      // session cannot emit late zombie turns/events after close begins.
      const activeTurns: Promise<unknown>[] = [];
      for (const agent of this.agents.values()) {
        agent.subagentHost?.cancelAll(undefined, { includeBackground: true });
        if (agent.turn.hasActiveTurn) {
          activeTurns.push(agent.turn.waitForCurrentTurn());
          agent.turn.cancel();
        }
      }
      await this.waitForActiveTurns(activeTurns);

      const main = this.agents.get('main');
      if (main !== undefined) {
        const recap = main.sessionMemory.getFullRecap();
        if (recap.length > 0) {
          this.metadata.custom = { ...this.metadata.custom, recap };
          this.writeMetadata().catch((error: unknown) => {
            this.log.warn('session metadata write failed', error);
          });
        }
      }
      await this.stopBackgroundTasksOnExit();
      await this.flushMetadata();
      await this.triggerSessionEnd('exit');
    } finally {
      const workDirs = Array.from(
        new Set([
          this.options.jian.getcwd(),
          ...Array.from(this.agents.values(), (agent) => agent.config.cwd),
        ]),
      );
      const hasProcessActivity = Array.from(this.agents.values()).some((agent) => {
        if (agent.background.list(false).length > 0) return true;
        const counts = agent.usage.stats().toolCallsByName;
        return (
          (counts?.['Bash'] ?? 0) > 0 ||
          (counts?.['Write'] ?? 0) > 0 ||
          (counts?.['Edit'] ?? 0) > 0 ||
          (counts?.['MultiEdit'] ?? 0) > 0
        );
      });
      try {
        // Release the computer-use slot before shutting the MCP manager down so
        // a failed teardown cannot leave the registration holding the slot.
        await closeAllValidationBrowsers().catch(() => {});
        await this.computerUse.dispose();
        await this.mcp.shutdown();
      } finally {
        // Close SQLite memo stores so WAL/SHM file locks are released before
        // the caller removes the temp directory. On Windows, failing to close
        // these connections causes EBUSY errors during teardown.
        await Promise.allSettled(
          Array.from(this.agents.values(), (agent) => agent.close()),
        );
        if (this.options.jian.name === 'local' && hasProcessActivity) {
          void reapOrphanedHeadlessBrowsers({
            workDirs,
            sinceMs: this.createdAtMs - 2_000,
            force: true,
          }).catch(() => {});
        }
        await this.logHandle?.close();
      }
    }
  }

  private async stopBackgroundTasksOnExit(): Promise<void> {
    const keepAliveOnExit = resolveConfigValue({
      env: process.env,
      envKey: BACKGROUND_KEEP_ALIVE_ON_EXIT_ENV,
      configValue: this.options.background?.keepAliveOnExit,
      defaultValue: false,
      parseEnv: parseBooleanEnv,
    });
    if (keepAliveOnExit) return;
    await Promise.all(
      Array.from(this.agents.values(), (agent) =>
        agent.background.stopAllSilently('Session closed'),
      ),
    );
  }

  async createAgent(
    config: Partial<AgentOptions>,
    profile?: ResolvedAgentProfile,
    parentAgentId?: string,
  ): Promise<{ readonly id: string; readonly agent: Agent }> {
    this.assertOpen();
    await this.skillsReady;
    this.assertOpen();
    const type = config.type ?? 'main';
    const id = type === 'main' ? 'main' : this.nextGeneratedAgentId();
    const homedir = config.homedir ?? join(this.options.homedir, 'agents', id);
    const agent = this.instantiateAgent(id, homedir, type, config, parentAgentId ?? null);
    if (profile) {
      await this.bootstrapAgentProfile(agent, profile);
    }

    try {
      this.assertOpen();
    } catch (error) {
      await agent.close();
      throw error;
    }

    this.agents.set(id, agent);
    this.metadata.agents[id] = {
      homedir,
      type,
      parentAgentId: parentAgentId ?? null,
    };
    this.writeMetadata().catch((error: unknown) => {
      this.log.warn('session metadata write failed', error);
    });

    return { id, agent };
  }

  private async waitForActiveTurns(activeTurns: readonly Promise<unknown>[]): Promise<void> {
    if (activeTurns.length === 0) return;

    let timeout: NodeJS.Timeout | undefined;
    let timedOut = false;
    try {
      await Promise.race([
        Promise.allSettled(activeTurns),
        new Promise<void>((resolve) => {
          timeout = setTimeout(() => {
            timedOut = true;
            resolve();
          }, ACTIVE_TURN_CLOSE_TIMEOUT_MS);
        }),
      ]);
    } finally {
      if (timeout !== undefined) clearTimeout(timeout);
    }
    if (timedOut) {
      this.log.warn('active turns did not settle before session close timeout', {
        timeoutMs: ACTIVE_TURN_CLOSE_TIMEOUT_MS,
        activeTurnCount: activeTurns.length,
      });
    }
  }

  assertOpen(): void {
    if (this.closed || this.closing !== undefined) {
      throw new LmcodeError(ErrorCodes.SESSION_CLOSED, 'Session is closed');
    }
  }

  /**
   * Applies a profile's derived config — cwd, system prompt, active tools — to
   * an agent. Fresh creation and resume-of-an-incomplete-wire both route
   * through here so the two paths cannot drift apart.
   */
  private async bootstrapAgentProfile(
    agent: Agent,
    profile: ResolvedAgentProfile,
    preparedContext?: PreparedSystemPromptContext,
  ): Promise<void> {
    const context =
      preparedContext ??
      (await prepareSystemPromptContext(
        agent.jian.withCwd(agent.config.cwd),
        this.options.lmcodeHomeDir,
      ));
    const additionalSystemPrompt = agent.type === 'main' ? this.options.additionalSystemPrompt : undefined;
    agent.useProfile(profile, context, additionalSystemPrompt);
  }

  async generateAgentsMd(): Promise<void> {
    await this.skillsReady;
    const mainAgent = this.requireMainAgent();

    try {
      const handle = await mainAgent.subagentHost!.spawn('coder', {
        parentToolCallId: 'generate-agents-md',
        prompt: DEFAULT_INIT_PROMPT,
        description: 'Initialize AGENTS.md',
        runInBackground: false,
        origin: { kind: 'system_trigger', name: 'init' },
        signal: new AbortController().signal,
      });
      await handle.completion;

      const { content: agentsMdContent } = await loadAgentsMd(
        mainAgent.jian,
        this.options.lmcodeHomeDir,
      );
      mainAgent.context.appendSystemReminder(initCompletionReminder(agentsMdContent), {
        kind: 'injection',
        variant: 'init',
      });
      await mainAgent.records.flush();
    } catch (error) {
      throw new LmcodeError(
        ErrorCodes.SESSION_INIT_FAILED,
        error instanceof Error ? error.message : 'Init failed',
        { cause: error },
      );
    }
  }

  get hasActiveTurn(): boolean {
    for (const agent of this.agents.values()) {
      if (agent.turn.hasActiveTurn) return true;
    }
    return false;
  }

  protected get metadataPath() {
    return join(this.options.homedir, 'state.json');
  }

  writeMetadata() {
    const text = JSON.stringify(this.metadata, null, 2);
    const write = async () => {
      await this.options.jian.mkdir(this.options.homedir, { parents: true, existOk: true });
      await this.options.jian.writeText(this.metadataPath, text);
    };
    this.writeMetadataPromise = this.writeMetadataPromise.then(write, write);
    return this.writeMetadataPromise;
  }

  async readMetadata() {
    const text = await this.options.jian.readText(this.metadataPath);
    this.metadata = JSON.parse(text);
    return this.metadata;
  }

  async flushMetadata() {
    await this.skillsReady;
    await this.writeMetadataPromise;
    await Promise.all(Array.from(this.agents.values()).map((agent) => agent.records.flush()));
  }

  async listSkills(): Promise<readonly SkillSummary[]> {
    await this.skillsReady;
    return this.skills.listSkills().map(summarizeSkill);
  }

  private async loadSkills(): Promise<void> {
    const roots = await resolveSkillRoots({
      paths: {
        userHomeDir: this.options.skills?.userHomeDir ?? homedir(),
        workDir: this.options.jian.getcwd(),
      },
      explicitDirs: this.options.skills?.explicitDirs,
      extraDirs: this.options.skills?.extraDirs,
      pluginSkillRoots: this.options.skills?.pluginSkillRoots,
      mergeAllAvailableSkills: this.options.skills?.mergeAllAvailableSkills,
      builtinDir: this.options.skills?.builtinDir,
    });
    await this.skills.loadRoots(roots);
    registerBuiltinSkills(this.skills);
  }

  /**
   * Bring up desktop computer use when the operator enabled it in config.
   *
   * Runs alongside `loadMcpServers` rather than inside it: the capability owns
   * an exclusive reservation and its own failure surface, and a missing driver
   * must not read as a broken MCP configuration. Failures surface through the
   * status event that the settings screen and the model-facing guidance read.
   */
  private async activateConfiguredComputerUse(): Promise<void> {
    const settings = this.options.config?.computerUse;
    if (settings?.enabled !== true) return;
    const status = await this.computerUse.activate({
      providerId: settings.provider as ComputerUseProviderId | undefined,
      command: settings.command,
      args: settings.args,
      permissionMode: settings.permissionMode,
    });
    if (status.phase === 'failed') {
      this.log.warn('computer use unavailable', { error: status.error });
    }
  }

  private async loadMcpServers(): Promise<void> {
    const servers = this.options.mcpConfig?.servers;
    if (servers === undefined || Object.keys(servers).length === 0) return;
    await this.mcp.connectAll(servers);
    const entries = this.mcp.list().filter((entry) => entry.status !== 'disabled');
    const totalCount = entries.length;
    if (totalCount === 0) return;

    const connectedCount = entries.filter((entry) => entry.status === 'connected').length;
    if (connectedCount > 0) {
      this.log.info('mcp servers connected', { connectedCount, totalCount });
    }

    const failedCount = entries.filter((entry) => entry.status === 'failed').length;
    if (failedCount > 0) {
      this.log.warn('mcp servers failed', { failedCount, totalCount });
    }
  }

  private emitInitialMcpLoadError(error: unknown): void {
    const message = error instanceof Error ? error.message : String(error);
    this.log.error('mcp initial load failed', error);
    void this.rpc.emitEvent({
      type: 'error',
      agentId: 'main',
      ...makeErrorPayload(ErrorCodes.MCP_STARTUP_FAILED, message),
    });
  }

  private onMcpServerStatusChange(entry: McpServerEntry): void {
    // Always surface server-level status changes to clients so the TUI/SDK
    // can keep its dashboard in sync, even before the main agent exists.
    void this.rpc.emitEvent({
      type: 'mcp.server.status',
      agentId: 'main',
      server: {
        name: entry.name,
        transport: entry.transport,
        status: entry.status,
        toolCount: entry.toolCount,
        error: entry.error,
      },
    });
  }

  private backgroundTaskTimeoutMs(): number | undefined {
    const timeoutS = this.options.background?.agentTaskTimeoutS;
    return timeoutS === undefined ? undefined : timeoutS * 1000;
  }

  private refreshAgentBuiltinTools(): void {
    for (const agent of this.agents.values()) {
      if (!agent.config.hasProvider) continue;
      agent.tools.initializeBuiltinTools();
    }
  }

  private instantiateAgent(
    id: string,
    homedir: string,
    type: AgentType,
    config: Partial<AgentOptions> = {},
    parentAgentId: string | null = null,
  ): Agent {
    const parentAgent = parentAgentId !== null ? this.agents.get(parentAgentId) : undefined;
    const cwd = parentAgent?.config.cwd ?? this.options.jian.getcwd();
    return new Agent({
      ...config,
      type,
      jian: this.options.jian.withCwd(cwd),
      toolServices: this.options.toolServices,
      config: this.options.config,
      homedir,
      lmcodeHomeDir: this.options.lmcodeHomeDir,
      skills: this.skills,
      rpc: proxyWithExtraPayload(this.rpc, { agentId: id }),
      modelProvider: this.options.providerManager,
      hookEngine: config.hookEngine ?? this.hookEngine,
      subagentHost:
        config.subagentHost ?? new SessionSubagentHost(this, id, this.backgroundTaskTimeoutMs()),
      mcp: this.mcp,
      computerUse: this.computerUse,
      parentPlanMode: parentAgent?.planMode,
      permission: this.permissionOptions(parentAgentId, config.permission),
      log: this.log.createChild({ agentId: id }),
      pluginSessionStarts: type === 'main' ? this.options.pluginSessionStarts : undefined,
    });
  }

  private permissionOptions(
    parentAgentId: string | null,
    input?: PermissionManagerOptions,
  ): PermissionManagerOptions {
    if (parentAgentId === null) {
      return {
        ...input,
        initialRules: input?.initialRules ?? this.options.permissionRules,
      };
    }
    return {
      ...input,
      parent: input?.parent ?? this.agents.get(parentAgentId)?.permission,
    };
  }

  private ensureResumeAgentInstantiated(
    id: string,
    agents: Record<string, AgentMeta>,
    stack: readonly string[] = [],
  ): Agent {
    const existing = this.agents.get(id);
    if (existing !== undefined) return existing;
    if (stack.includes(id)) {
      throw new LmcodeError(
        ErrorCodes.SESSION_STATE_INVALID,
        `Session agent parent chain contains a cycle: ${[...stack, id].join(' -> ')}`,
      );
    }

    const meta = agents[id];
    if (meta === undefined) {
      throw new LmcodeError(ErrorCodes.SESSION_STATE_INVALID, `Session agent "${id}" is missing`);
    }

    const parentAgentId = meta.parentAgentId ?? null;
    if (parentAgentId !== null) {
      this.ensureResumeAgentInstantiated(parentAgentId, agents, [...stack, id]);
    }

    const agent = this.instantiateAgent(id, meta.homedir, meta.type, {}, parentAgentId);
    this.agents.set(id, agent);
    return agent;
  }

  private nextGeneratedAgentId(): string {
    while (true) {
      const id = `agent-${this.agentIdCounter++}`;
      if (this.agents.has(id)) continue;
      if (this.metadata.agents[id] !== undefined) continue;
      return id;
    }
  }

  private requireMainAgent(): Agent {
    const agent = this.agents.get('main');
    if (agent === undefined) {
      throw new LmcodeError(ErrorCodes.AGENT_NOT_FOUND, 'Main agent was not found');
    }
    return agent;
  }

  private async triggerSessionStart(source: 'startup' | 'resume'): Promise<void> {
    await this.hookEngine.trigger('SessionStart', {
      matcherValue: source,
      inputData: { source },
    });
  }

  private async triggerSessionEnd(reason: 'exit'): Promise<void> {
    await this.hookEngine.trigger('SessionEnd', {
      matcherValue: reason,
      inputData: { reason },
    });
  }
}

export * from './subagent-host';

function initCompletionReminder(agentsMd: string): string {
  const latest =
    agentsMd.trim().length === 0
      ? 'No AGENTS.md content was found after `/init` completed.'
      : agentsMd;
  return [
    'The user just ran `/init` slash command.',
    'The system has analyzed the codebase and generated an `AGENTS.md` file.',
    '',
    'Latest AGENTS.md file content:',
    latest,
  ].join('\n');
}
