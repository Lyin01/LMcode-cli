import { ErrorCodes, LmcodeError } from '#/errors';
import type { McpServerConfig, McpToolPolicy, McpToolPolicyMode } from '#/config/schema';
import { log as defaultLog } from '#/logging/logger';
import type { Logger } from '#/logging/types';
import type { Tool } from '@lmcode-cli/liumir';

import { abortable } from '../utils/abort';
import { HttpMcpClient } from './client-http';
import type { UnexpectedCloseReason } from './client-shared';
import { StdioMcpClient } from './client-stdio';
import type { McpOAuthService } from './oauth';
import { qualifyMcpToolName } from './tool-naming';
import { assertMcpInputSchema, type MCPClient } from './types';

export type McpServerStatus = 'pending' | 'connected' | 'failed' | 'disabled' | 'needs-auth';

export interface McpServerEntry {
  readonly name: string;
  readonly transport: 'stdio' | 'http';
  readonly status: McpServerStatus;
  readonly toolCount: number;
  readonly error?: string;
  /**
   * Approval policy currently attached to the running server. Surfaced so a
   * settings UI can show and edit it without re-reading `mcp.json`.
   */
  readonly toolPolicy?: McpToolPolicy;
}

/** Which approval tier applies to one concrete tool of a running server. */
export interface McpToolPolicyResolution {
  readonly serverName: string;
  readonly toolName: string;
  readonly mode: McpToolPolicyMode;
}

interface InternalEntry {
  readonly name: string;
  readonly config: McpServerConfig;
  attemptId: number;
  attemptAbort?: AbortController;
  status: McpServerStatus;
  tools?: readonly Tool[];
  enabledNames?: ReadonlySet<string>;
  error?: string;
  client?: RuntimeMcpClient;
  cleanup?: Promise<void>;
  connectedAt?: number;
  autoReconnectAttempts: number;
  reconnectTimer?: NodeJS.Timeout;
}

export type McpStatusListener = (entry: McpServerEntry) => void;

const DEFAULT_STARTUP_TIMEOUT_MS = 60_000;
const DEFAULT_AUTO_RECONNECT_MAX_ATTEMPTS = 3;
const DEFAULT_AUTO_RECONNECT_INITIAL_DELAY_MS = 2_000;
const DEFAULT_AUTO_RECONNECT_MAX_DELAY_MS = 20_000;
const DEFAULT_AUTO_RECONNECT_STABLE_UPTIME_MS = 60_000;

export interface McpAutoReconnectOptions {
  /** Maximum consecutive automatic reconnect attempts after an unexpected drop. Defaults to 3. */
  readonly maxAttempts?: number;
  /** Initial delay before the first reconnect attempt, in milliseconds. Defaults to 2000. */
  readonly initialDelayMs?: number;
  /** Ceiling for exponential backoff delay, in milliseconds. Defaults to 20000. */
  readonly maxDelayMs?: number;
  /** Uptime threshold (ms) after which consecutive failure count resets to 0. Defaults to 60000. */
  readonly stableUptimeMs?: number;
}

interface ResolvedAutoReconnectOptions {
  readonly maxAttempts: number;
  readonly initialDelayMs: number;
  readonly maxDelayMs: number;
  readonly stableUptimeMs: number;
}

type RuntimeMcpClient = StdioMcpClient | HttpMcpClient;

export interface McpConnectionManagerOptions {
  readonly envLookup?: (name: string) => string | undefined;
  /**
   * Optional OAuth orchestrator. When provided, HTTP servers without a
   * static bearer token participate in the OAuth-via-synthetic-tool flow:
   *  - If `oauthService.hasTokens(name, url)` is true, the provider is
   *    attached to the transport so the SDK can refresh tokens on 401.
   *  - Connection failures that look like 401 / `UnauthorizedError` flip
   *    the entry into `needs-auth` instead of `failed`; `/mcp`
   *    drives the browser flow through the synthetic auth tool.
   */
  readonly oauthService?: McpOAuthService;
  /**
   * Parent logger. Defaults to the global `log`; Session passes its own
   * `session.log` so MCP events land in the session log too.
   */
  readonly log?: Logger;
  /**
   * Automatically attempt bounded exponential-backoff reconnection when a
   * previously connected MCP server closes unexpectedly. Disabled by default.
   */
  readonly autoReconnect?: boolean | McpAutoReconnectOptions;
}

/**
 * Owns the lifecycle of every configured MCP server for a Session.
 *
 * Servers are connected in parallel; per-server failures are isolated so a
 * crashed or misconfigured entry never blocks Session startup. State
 * transitions are surfaced through {@link onStatusChange} so callers (the
 * Session) can react — registering tools onto the main agent, emitting
 * wire events, or updating the TUI.
 */
export class McpConnectionManager {
  private readonly entries = new Map<string, InternalEntry>();
  private readonly listeners = new Set<McpStatusListener>();
  private readonly pendingCleanups = new Set<Promise<void>>();
  private readonly autoReconnectConfig: ResolvedAutoReconnectOptions | undefined;
  private initialLoad: Promise<void> = Promise.resolve();
  private initialLoadAttemptId = 0;
  private initialLoadStartedAt: number | undefined;
  private initialLoadFinishedAt: number | undefined;

  /**
   * OAuth orchestrator injected at construction time. Consumed by the
   * {@link ToolManager} `needs-auth` branch to build the synthetic
   * `authenticate` tool.
   */
  readonly oauthService: McpOAuthService | undefined;
  private readonly log: Logger;

  constructor(private readonly options: McpConnectionManagerOptions = {}) {
    this.oauthService = options.oauthService;
    this.log = options.log ?? defaultLog;
    this.autoReconnectConfig = resolveAutoReconnectOptions(options.autoReconnect);
  }

  /**
   * Returns the URL of an HTTP MCP server by name, or `undefined` for
   * unknown / non-HTTP / disabled entries. Used by the synthetic auth tool
   * to drive OAuth discovery against the right base URL.
   */
  getHttpServerUrl(name: string): string | undefined {
    const entry = this.entries.get(name);
    if (entry === undefined) return undefined;
    if (entry.config.transport !== 'http') return undefined;
    return entry.config.url;
  }

  onStatusChange(listener: McpStatusListener): () => void {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  }

  list(): readonly McpServerEntry[] {
    return Array.from(this.entries.values(), toPublicEntry);
  }

  get(name: string): McpServerEntry | undefined {
    const entry = this.entries.get(name);
    return entry !== undefined ? toPublicEntry(entry) : undefined;
  }

  /**
   * Returns the MCP client, the discovered tools, and the allow-list of tool
   * names for a given connected server, or `undefined` if the server is not
   * currently connected. The allow-list combines the server's `enabledTools`
   * and `disabledTools` filters; callers should only register names in the
   * set.
   */
  resolved(
    name: string,
  ):
    | { client: MCPClient; tools: readonly Tool[]; enabledNames: ReadonlySet<string> }
    | undefined {
    const entry = this.entries.get(name);
    if (
      entry?.status !== 'connected' ||
      entry.tools === undefined ||
      entry.client === undefined
    ) {
      return undefined;
    }
    return {
      client: entry.client,
      tools: entry.tools,
      enabledNames: entry.enabledNames ?? new Set(entry.tools.map((t) => t.name)),
    };
  }

  /**
   * Resolve the approval tier configured for one qualified tool name
   * (`mcp__<server>__<tool>`). Returns `undefined` when the name does not
   * belong to a connected server, or when the server configures no
   * `toolPolicy` for it — callers then keep their default behaviour.
   *
   * Per-tool entries win over the server-wide `default`. `blocked` is
   * enforced independently of `enabledTools`/`disabledTools`: those filter
   * what is advertised to the model, this decides what may run.
   */
  resolveToolPolicy(qualifiedName: string): McpToolPolicyResolution | undefined {
    for (const entry of this.entries.values()) {
      const tools = entry.tools;
      if (tools === undefined) continue;
      for (const tool of tools) {
        if (qualifyMcpToolName(entry.name, tool.name) !== qualifiedName) continue;
        const policy = entry.config.toolPolicy;
        const mode = policy?.tools?.[tool.name] ?? policy?.default;
        if (mode === undefined) return undefined;
        return { serverName: entry.name, toolName: tool.name, mode };
      }
    }
    return undefined;
  }

  /**
   * Replace the tool approval policy of a running server. Runtime-only: the
   * declaration in `~/.lmcode/mcp.json` (or the plugin manifest) is not
   * rewritten, matching how {@link addServer} treats the rest of the config.
   */
  setToolPolicy(name: string, policy: McpToolPolicy | undefined): void {
    const entry = this.entries.get(name);
    if (entry === undefined) {
      throw new LmcodeError(ErrorCodes.MCP_SERVER_NOT_FOUND, `Unknown MCP server: ${name}`);
    }
    (entry as { config: McpServerConfig }).config = { ...entry.config, toolPolicy: policy };
    this.emit(entry);
  }

  connectAll(configs: Record<string, McpServerConfig>): Promise<void> {
    const attemptId = ++this.initialLoadAttemptId;
    this.initialLoadStartedAt = Date.now();
    this.initialLoadFinishedAt = undefined;
    const initialLoad = this.connectAllNow(configs).finally(() => {
      if (this.initialLoadAttemptId === attemptId) {
        this.initialLoadFinishedAt = Date.now();
      }
    });
    this.initialLoad = initialLoad;
    return initialLoad;
  }

  waitForInitialLoad(signal?: AbortSignal): Promise<void> {
    signal?.throwIfAborted();
    if (signal === undefined) return this.initialLoad;
    return abortable(this.initialLoad, signal);
  }

  initialLoadDurationMs(): number {
    if (this.initialLoadStartedAt === undefined) return 0;
    const endedAt = this.initialLoadFinishedAt ?? Date.now();
    return Math.max(0, endedAt - this.initialLoadStartedAt);
  }

  private async connectAllNow(configs: Record<string, McpServerConfig>): Promise<void> {
    const tasks: Promise<unknown>[] = [];
    for (const [name, config] of Object.entries(configs)) {
      const existing = this.entries.get(name);
      if (existing !== undefined) {
        this.cancelReconnectTimer(existing);
        this.beginConnectAttempt(existing);
        void this.closeClient(existing);
      }
      const disabled = config.enabled === false;
      const entry: InternalEntry = {
        name,
        config,
        attemptId: 0,
        status: disabled ? 'disabled' : 'pending',
        autoReconnectAttempts: 0,
      };
      this.entries.set(name, entry);
      this.emit(entry);
      if (!disabled) {
        tasks.push(this.connectOne(entry, this.beginConnectAttempt(entry)));
      }
    }
    await Promise.allSettled(tasks);
  }

  private readonly inflightReconnects = new Map<string, Promise<void>>();

  async reconnect(name: string): Promise<void> {
    const existingReconnect = this.inflightReconnects.get(name);
    if (existingReconnect !== undefined) {
      return existingReconnect;
    }
    const entry = this.entries.get(name);
    if (entry === undefined) {
      throw new LmcodeError(ErrorCodes.MCP_SERVER_NOT_FOUND, `Unknown MCP server: ${name}`);
    }
    if (entry.config.enabled === false) {
      throw new LmcodeError(ErrorCodes.MCP_SERVER_DISABLED, `MCP server is disabled: ${name}`);
    }
    const task = (async () => {
      this.cancelReconnectTimer(entry);
      entry.autoReconnectAttempts = 0;
      const attemptId = this.beginConnectAttempt(entry);
      await this.closeClient(entry);
      if (!this.isCurrent(entry, attemptId)) return;
      entry.status = 'pending';
      entry.tools = undefined;
      entry.enabledNames = undefined;
      entry.error = undefined;
      this.emit(entry);
      await this.connectOne(entry, attemptId);
    })();
    this.inflightReconnects.set(name, task);
    try {
      await task;
    } finally {
      if (this.inflightReconnects.get(name) === task) {
        this.inflightReconnects.delete(name);
      }
    }
  }

  /** Runtime add and connect a new MCP server. Reconnects if already present. */
  async addServer(name: string, config: McpServerConfig): Promise<void> {
    const existing = this.entries.get(name);
    if (existing !== undefined) {
      // Update config and either disable or reconnect with the new config.
      (existing as { config: McpServerConfig }).config = config;
      if (config.enabled === false) {
        await this.stopServer(name);
        return;
      }
      await this.reconnect(name);
      return;
    }
    const disabled = config.enabled === false;
    const entry: InternalEntry = {
      name,
      config,
      attemptId: 0,
      status: disabled ? 'disabled' : 'pending',
      autoReconnectAttempts: 0,
    };
    this.entries.set(name, entry);
    this.emit(entry);
    if (!disabled) {
      await this.connectOne(entry, this.beginConnectAttempt(entry));
    }
  }

  /** Disconnect the client but keep the entry so it can be reconnected later. */
  async stopServer(name: string): Promise<void> {
    const entry = this.entries.get(name);
    if (entry === undefined) return;
    this.cancelReconnectTimer(entry);
    entry.autoReconnectAttempts = 0;
    // Invalidate any in-flight connect attempt before closing the client:
    // otherwise its completion would overwrite the `disabled` status below
    // with `connected`/`failed` and could re-register tools after the stop.
    this.beginConnectAttempt(entry);
    await this.closeClient(entry);
    entry.status = 'disabled';
    entry.tools = undefined;
    entry.enabledNames = undefined;
    entry.error = undefined;
    this.emit(entry);
  }

  /** Runtime disconnect and remove an MCP server. No-op if not found. */
  async removeServer(name: string): Promise<void> {
    const entry = this.entries.get(name);
    if (entry === undefined) return;
    this.cancelReconnectTimer(entry);
    this.beginConnectAttempt(entry);
    await this.closeClient(entry);
    this.entries.delete(name);
    // Emit a synthetic 'disabled' status so listeners (ToolManager) clean up
    // registered tools.
    const view = toPublicEntry(entry);
    view satisfies McpServerEntry;
    const disabledView: McpServerEntry = { ...view, status: 'disabled', error: undefined };
    for (const listener of this.listeners) {
      try { listener(disabledView); } catch { /* noop */ }
    }
  }

  async shutdown(): Promise<void> {
    const entries = Array.from(this.entries.values());
    this.entries.clear();
    for (const entry of entries) {
      this.cancelReconnectTimer(entry);
      this.beginConnectAttempt(entry);
    }
    const tasks = entries.map((entry) => this.closeClient(entry));
    await Promise.allSettled([...tasks, ...this.pendingCleanups]);
  }

  private async connectOne(
    entry: InternalEntry,
    attemptId: number,
    fromAutoReconnect = false,
  ): Promise<void> {
    const timeoutMs = entry.config.startupTimeoutMs ?? DEFAULT_STARTUP_TIMEOUT_MS;
    const attemptAbort = new AbortController();
    entry.attemptAbort = attemptAbort;

    let client: RuntimeMcpClient | undefined;
    try {
      const startupClient = this.createClient(entry.config, entry.name);
      client = startupClient;
      entry.client = startupClient;
      const tools = await withTimeout(
        this.connectAndDiscoverTools(startupClient),
        timeoutMs,
        attemptAbort.signal,
      );
      if (!this.isCurrent(entry, attemptId)) {
        await this.closeRuntimeClient(startupClient);
        return;
      }
      entry.tools = tools;
      entry.enabledNames = computeEnabledNames(entry.config, tools);
      entry.status = 'connected';
      entry.connectedAt = Date.now();
      this.watchForUnexpectedClose(entry, startupClient, attemptId);
      this.emit(entry);
    } catch (error) {
      if (!this.isCurrent(entry, attemptId)) {
        if (client !== undefined) {
          await this.closeRuntimeClient(client);
        }
        return;
      }
      if (this.shouldMarkNeedsAuth(entry, error)) {
        entry.status = 'needs-auth';
        entry.error = `${entry.name} 需要 OAuth 认证，请运行 /mcp 管理`;
      } else {
        entry.status = 'failed';
        entry.error = formatStartupError(error, client);
      }
      entry.tools = undefined;
      entry.enabledNames = undefined;
      // Publish the startup outcome without waiting for OS-level cleanup.
      // Reconnecting and shutting down still wait for the old client to close.
      void this.closeClient(entry);
      if (!this.isCurrent(entry, attemptId)) return;
      this.emit(entry);
      if (fromAutoReconnect && entry.status === 'failed') {
        this.scheduleAutoReconnect(entry);
      }
    } finally {
      if (entry.attemptAbort === attemptAbort) {
        entry.attemptAbort = undefined;
      }
    }
  }

  private watchForUnexpectedClose(
    entry: InternalEntry,
    client: RuntimeMcpClient,
    attemptId: number,
  ): void {
    client.onUnexpectedClose((reason) => {
      // The client may have outlived its entry (shutdown / reconnect already
      // moved on). Drop the event if so — the new attempt owns the state.
      if (!this.isCurrent(entry, attemptId)) return;
      if (entry.client !== client) return;
      entry.status = 'failed';
      entry.error = formatUnexpectedCloseError(entry.name, reason);
      entry.tools = undefined;
      entry.enabledNames = undefined;
      // Best-effort close; the transport is already gone, but this lets the
      // SDK release timers and pending request handlers.
      void this.closeClient(entry);
      this.emit(entry);

      if (this.autoReconnectConfig !== undefined) {
        if (
          entry.connectedAt !== undefined &&
          Date.now() - entry.connectedAt >= this.autoReconnectConfig.stableUptimeMs
        ) {
          entry.autoReconnectAttempts = 0;
        }
        this.scheduleAutoReconnect(entry);
      }
    });
  }

  private scheduleAutoReconnect(entry: InternalEntry): void {
    const config = this.autoReconnectConfig;
    if (config === undefined) return;
    if (this.entries.get(entry.name) !== entry) return;
    if (entry.config.enabled === false) return;
    if (entry.status !== 'failed') return;

    this.cancelReconnectTimer(entry);
    if (entry.autoReconnectAttempts >= config.maxAttempts) {
      this.log.warn('mcp server auto-reconnect exhausted', {
        server: entry.name,
        attempts: entry.autoReconnectAttempts,
      });
      return;
    }

    entry.autoReconnectAttempts += 1;
    const attempt = entry.autoReconnectAttempts;
    const delayMs = Math.min(
      config.maxDelayMs,
      config.initialDelayMs * Math.pow(2, attempt - 1),
    );
    this.log.info('scheduling mcp server auto-reconnect', {
      server: entry.name,
      attempt,
      maxAttempts: config.maxAttempts,
      delayMs,
    });
    const timer = setTimeout(() => {
      if (entry.reconnectTimer === timer) {
        entry.reconnectTimer = undefined;
      }
      void this.runAutoReconnect(entry);
    }, delayMs);
    timer.unref?.();
    entry.reconnectTimer = timer;
  }

  private async runAutoReconnect(entry: InternalEntry): Promise<void> {
    if (this.entries.get(entry.name) !== entry) return;
    if (entry.config.enabled === false) return;
    if (entry.status !== 'failed') return;
    const attemptId = this.beginConnectAttempt(entry);
    await this.closeClient(entry);
    if (!this.isCurrent(entry, attemptId)) return;
    entry.status = 'pending';
    entry.tools = undefined;
    entry.enabledNames = undefined;
    entry.error = undefined;
    this.emit(entry);
    await this.connectOne(entry, attemptId, true);
  }

  private cancelReconnectTimer(entry: InternalEntry): void {
    if (entry.reconnectTimer === undefined) return;
    clearTimeout(entry.reconnectTimer);
    entry.reconnectTimer = undefined;
  }

  private beginConnectAttempt(entry: InternalEntry): number {
    entry.attemptAbort?.abort();
    entry.attemptAbort = undefined;
    entry.attemptId += 1;
    return entry.attemptId;
  }

  private createClient(config: McpServerConfig, name: string): RuntimeMcpClient {
    const toolCallTimeoutMs = config.toolTimeoutMs;
    if (config.transport === 'stdio') {
      return new StdioMcpClient(config, { toolCallTimeoutMs });
    }
    return new HttpMcpClient(config, {
      toolCallTimeoutMs,
      envLookup: this.options.envLookup,
      oauthProvider: this.resolveOAuthProvider(config, name),
    });
  }

  private resolveOAuthProvider(
    config: McpServerConfig,
    name: string,
  ): ReturnType<McpOAuthService['getProvider']> | undefined {
    const oauthService = this.oauthService;
    if (oauthService === undefined) return undefined;
    if (config.transport !== 'http') return undefined;
    if (config.bearerTokenEnvVar !== undefined) return undefined;
    // Only attach the provider once tokens have been minted; before that,
    // the transport should propagate a clean 401 so we can flip the entry
    // into `needs-auth` rather than getting tangled in the SDK's auth()
    // flow (which would try DCR before we have an active redirect URL).
    if (!oauthService.hasTokens(name, config.url)) return undefined;
    return oauthService.getProvider(name, config.url);
  }

  private shouldMarkNeedsAuth(entry: InternalEntry, error: unknown): boolean {
    if (this.oauthService === undefined) return false;
    if (entry.config.transport !== 'http') return false;
    if (entry.config.bearerTokenEnvVar !== undefined) return false;
    // If the user pinned a static `headers` block, treat 401s as a bad header
    // rather than hijacking them into the OAuth flow — the real error is more
    // actionable than "/mcp" for a server that doesn't speak
    // OAuth.
    if (entry.config.headers !== undefined) return false;
    return isUnauthorizedLikeError(error);
  }

  private async connectAndDiscoverTools(client: RuntimeMcpClient): Promise<Tool[]> {
    await client.connect();
    const mcpTools = await client.listTools();
    const validTools: Tool[] = [];
    for (const mcpTool of mcpTools) {
      try {
        validTools.push({
          name: mcpTool.name,
          description: mcpTool.description,
          parameters: assertMcpInputSchema(mcpTool.name, mcpTool.inputSchema),
        });
      } catch (error) {
        // Isolate a single malformed tool schema instead of failing every valid
        // tool exposed by the server.
        this.log.warn('Skipping MCP tool with invalid inputSchema', {
          tool: mcpTool.name,
          error,
        });
      }
    }
    return validTools;
  }

  private closeClient(entry: InternalEntry): Promise<void> {
    const client = entry.client;
    if (client === undefined) return entry.cleanup ?? Promise.resolve();
    entry.client = undefined;
    const cleanup = this.closeRuntimeClient(client);
    entry.cleanup = cleanup;
    this.pendingCleanups.add(cleanup);
    void cleanup.then(() => {
      this.pendingCleanups.delete(cleanup);
      if (entry.cleanup === cleanup) entry.cleanup = undefined;
    });
    return cleanup;
  }

  private async closeRuntimeClient(client: RuntimeMcpClient): Promise<void> {
    try {
      await client.close();
    } catch {
      // Suppress close errors — the server is going away regardless and we
      // don't want them masking the original startup failure.
    }
  }

  private isCurrent(entry: InternalEntry, attemptId: number): boolean {
    return this.entries.get(entry.name) === entry && entry.attemptId === attemptId;
  }

  private emit(entry: InternalEntry): void {
    const view = toPublicEntry(entry);
    if (view.status === 'failed' || view.status === 'needs-auth') {
      this.log.error('mcp server unavailable', {
        server: view.name,
        transport: view.transport,
        status: view.status,
        reason: view.error,
      });
    }
    for (const listener of this.listeners) {
      try {
        listener(view);
      } catch {
        // Listener faults must not break the connection manager.
      }
    }
  }
}

function resolveAutoReconnectOptions(
  option: boolean | McpAutoReconnectOptions | undefined,
): ResolvedAutoReconnectOptions | undefined {
  if (option === undefined || option === false) return undefined;
  const opts: McpAutoReconnectOptions = option === true ? {} : option;
  const maxAttempts = opts.maxAttempts ?? DEFAULT_AUTO_RECONNECT_MAX_ATTEMPTS;
  if (maxAttempts <= 0) return undefined;
  const initialDelayMs = Math.max(10, opts.initialDelayMs ?? DEFAULT_AUTO_RECONNECT_INITIAL_DELAY_MS);
  const maxDelayMs = Math.max(initialDelayMs, opts.maxDelayMs ?? DEFAULT_AUTO_RECONNECT_MAX_DELAY_MS);
  const stableUptimeMs = Math.max(
    0,
    opts.stableUptimeMs ?? DEFAULT_AUTO_RECONNECT_STABLE_UPTIME_MS,
  );
  return { maxAttempts, initialDelayMs, maxDelayMs, stableUptimeMs };
}

function toPublicEntry(entry: InternalEntry): McpServerEntry {
  return {
    name: entry.name,
    transport: entry.config.transport,
    status: entry.status,
    toolCount:
      entry.status === 'connected' && entry.enabledNames !== undefined
        ? entry.enabledNames.size
        : 0,
    error: entry.error,
    toolPolicy: entry.config.toolPolicy,
  };
}

function computeEnabledNames(config: McpServerConfig, tools: readonly Tool[]): Set<string> {
  const all = tools.map((t) => t.name);
  const enabledFilter =
    config.enabledTools !== undefined ? new Set(config.enabledTools) : undefined;
  const disabledFilter =
    config.disabledTools !== undefined ? new Set(config.disabledTools) : undefined;
  const allowed = new Set<string>();
  for (const name of all) {
    if (enabledFilter !== undefined && !enabledFilter.has(name)) continue;
    if (disabledFilter !== undefined && disabledFilter.has(name)) continue;
    allowed.add(name);
  }
  return allowed;
}

function isUnauthorizedLikeError(error: unknown): boolean {
  if (!(error instanceof Error)) return false;
  if (error.name === 'UnauthorizedError') return true;
  // SDK transport errors typically expose the HTTP status as `.code`.
  const code = (error as { code?: unknown }).code;
  if (typeof code === 'number' && code === 401) return true;
  if (typeof code === 'string' && code === '401') return true;
  // Fall back to a message sniff so server-specific error shapes still flip
  // us into needs-auth instead of failed.
  return /\b401\b/.test(error.message) || /unauthorized/i.test(error.message);
}

function formatStartupError(error: unknown, client: RuntimeMcpClient | undefined): string {
  const base = error instanceof Error ? error.message : String(error);
  const tail = stderrTail(client);
  if (tail === undefined) return base;
  return `${base}\nstderr: ${tail}`;
}

function formatUnexpectedCloseError(name: string, reason: UnexpectedCloseReason): string {
  const parts = [`MCP server "${name}" closed unexpectedly`];
  if (reason.error !== undefined) {
    parts.push(reason.error.message);
  }
  if (reason.stderr !== undefined && reason.stderr.length > 0) {
    parts.push(`stderr: ${reason.stderr.trimEnd()}`);
  }
  return parts.join('\n');
}

function stderrTail(client: RuntimeMcpClient | undefined): string | undefined {
  if (client === undefined) return undefined;
  if (!(client instanceof StdioMcpClient)) return undefined;
  const snapshot = client.stderrSnapshot();
  if (snapshot.length === 0) return undefined;
  return snapshot.trimEnd();
}

async function withTimeout<T>(
  promise: Promise<T>,
  timeoutMs: number,
  signal?: AbortSignal,
): Promise<T> {
  // Suppress unhandled rejection if timeout or abort wins before `promise` settles.
  void promise.catch(() => undefined);
  let timer: NodeJS.Timeout | undefined;
  let onAbort: (() => void) | undefined;
  try {
    return await new Promise<T>((resolve, reject) => {
      if (signal?.aborted === true) {
        reject(new Error('MCP startup cancelled'));
        return;
      }
      timer = setTimeout(() => {
        reject(new Error(`Timed out after ${timeoutMs}ms`));
      }, timeoutMs);
      if (signal !== undefined) {
        onAbort = () => {
          reject(new Error('MCP startup cancelled'));
        };
        signal.addEventListener('abort', onAbort, { once: true });
      }
      promise.then(resolve, reject);
    });
  } finally {
    if (timer !== undefined) clearTimeout(timer);
    if (signal !== undefined && onAbort !== undefined) {
      signal.removeEventListener('abort', onAbort);
    }
  }
}
