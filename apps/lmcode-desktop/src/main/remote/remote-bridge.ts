import os from 'node:os'
import type {
  LmcodeHarness,
  ResumedSessionState,
  Session,
  SessionSummary,
} from '@lmcode-cli/lmcode-sdk'
import type { MemoryMemoStore } from '@lmcode/memory'
import { isHeadlessBrowserBackgroundCommand } from '@lmcode-cli/lmcode-sdk'
import type { Event } from '@lmcode-cli/lmcode-sdk'
import { restoreRedactedConfigPatch, sanitizeConfigForRenderer } from '../config-security.js'
import { createMainEventBatcher, type MainEventBatcher } from '../ipc/main-event-batcher.js'
import { IdleSessionReaper, type ReapReason } from '../session-reaper.js'
import { isPermissionMode } from '../../shared/permission-mode.js'
import {
  assertRemoteSafeConfigPatch,
  assertRemoteSafeMcpConfig,
  assertRemoteSafePermissionMode,
  isAllowedRemoteWorkDir,
} from './remote-guards.js'
import type {
  RemoteMethod,
  RemoteMethodResult,
  RemoteRequestParams,
  RemoteServerMessage,
  RemoteSystemInfo,
} from '../../shared/remote-types.js'
import type { InteractionHub, InteractionSurface } from './interaction-hub.js'

export interface RemoteConnection {
  /** Send one wire message to the client. Must not throw on a closed socket. */
  send(message: RemoteServerMessage): void
  /** True while the underlying socket is open. */
  readonly isOpen: boolean
}

interface ActiveSessionEntry {
  readonly session: Session
  readonly unsubscribeEvent: () => void
  lastActivityAt: number
  turnActive: boolean
}

function requireString(
  params: Record<string, unknown>,
  key: string,
  method: string,
): string {
  const value = params[key]
  if (typeof value !== 'string' || value.trim().length === 0) {
    throw new Error(`Remote method "${method}": missing required string parameter "${key}"`)
  }
  return value.trim()
}

function optionalString(params: Record<string, unknown>, key: string): string | undefined {
  const value = params[key]
  if (value === undefined) return undefined
  if (typeof value !== 'string') return undefined
  const trimmed = value.trim()
  return trimmed.length > 0 ? trimmed : undefined
}

function requireBoolean(
  params: Record<string, unknown>,
  key: string,
  method: string,
): boolean {
  const value = params[key]
  if (typeof value !== 'boolean') {
    throw new Error(`Remote method "${method}": missing required boolean parameter "${key}"`)
  }
  return value
}

function requireObject(
  params: Record<string, unknown>,
  key: string,
  method: string,
): Record<string, unknown> {
  const value = params[key]
  if (value === null || typeof value !== 'object' || Array.isArray(value)) {
    throw new Error(`Remote method "${method}": missing required object parameter "${key}"`)
  }
  return value as Record<string, unknown>
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
}

function isCachedSessionLive(session: Session): boolean {
  return !session.isClosed
}

const SUBAGENT_DROPPED_EVENT_TYPES: ReadonlySet<Event['type']> = new Set([
  'turn.started',
  'turn.ended',
  'turn.step.started',
  'turn.step.completed',
  'turn.step.retrying',
  'turn.step.interrupted',
  'assistant.delta',
  'thinking.delta',
  'hook.result',
  'tool.call.started',
  'tool.call.delta',
  'tool.result',
  'tool.progress',
  'error',
  'warning',
])

const MAX_REMOTE_INLINE_MEDIA_CHARS = 64 * 1024

/**
 * Strip oversized inline base64 media payloads from history returned to mobile
 * remote clients so screenshot-heavy desktop sessions never exceed the WebSocket
 * frame limit or OOM mobile browsers.
 */
function sanitizeRemoteHistory(raw: unknown): unknown {
  if (!Array.isArray(raw)) return raw
  return raw.map((item) => {
    if (!isRecord(item) || !Array.isArray(item['content'])) return item
    let changed = false
    const nextContent = item['content'].map((part) => {
      if (!isRecord(part)) return part
      const imageUrl = isRecord(part['imageUrl']) ? part['imageUrl']['url'] : undefined
      const videoUrl = isRecord(part['videoUrl']) ? part['videoUrl']['url'] : undefined
      const audioUrl = isRecord(part['audioUrl']) ? part['audioUrl']['url'] : undefined
      const inlineUrl =
        typeof imageUrl === 'string'
          ? imageUrl
          : typeof videoUrl === 'string'
            ? videoUrl
            : typeof audioUrl === 'string'
              ? audioUrl
              : undefined
      if (
        inlineUrl !== undefined &&
        inlineUrl.startsWith('data:') &&
        inlineUrl.length > MAX_REMOTE_INLINE_MEDIA_CHARS
      ) {
        changed = true
        return { type: 'text', text: '[媒体附件已在移动端历史记录中省略]' }
      }
      return part
    })
    return changed ? { ...item, content: nextContent } : item
  })
}

function isNonMainTranscriptEvent(event: Event): boolean {
  return (
    event.agentId !== undefined &&
    event.agentId !== 'main' &&
    SUBAGENT_DROPPED_EVENT_TYPES.has(event.type)
  )
}

/**
 * Bridges remote client requests to the SDK. Owns:
 *
 * - method dispatch (`invoke`) for the protocol catalog in `remote-types.ts`;
 * - per-session event forwarding from SDK events to every connected client;
 * - an `InteractionSurface` on the shared hub, so approvals/questions raised
 *   by a session reach remote clients (and vice versa: the desktop renderer
 *   and remote clients are surfaces of the same hub, first responder wins).
 *
 * The surface is deliberately read-only + chat/control: no file access, no
 * project terminal, no Git writes and no app quit.
 */
export class RemoteBridge implements InteractionSurface {
  readonly name = 'remote'

  private readonly connections = new Set<RemoteConnection>()
  private readonly activeSessions = new Map<string, ActiveSessionEntry>()
  private readonly resumingSessions = new Map<string, Promise<ActiveSessionEntry>>()
  private readonly tearingDownSessions = new Set<string>()
  private readonly eventBatcher: MainEventBatcher
  private readonly sessionReaper: IdleSessionReaper
  private readonly memoryStore: MemoryMemoStore
  private closing = false

  constructor(
    private readonly harness: LmcodeHarness,
    private readonly hub: InteractionHub,
    private readonly noProjectWorkDir: string,
    memoryStore: MemoryMemoStore,
    private readonly onConfigChanged?: () => void,
    private readonly releaseHostSession?: (sessionId: string) => Promise<void>,
    private readonly isHostSessionActive?: (sessionId: string) => boolean,
  ) {
    this.memoryStore = memoryStore
    this.eventBatcher = createMainEventBatcher((sessionId, event) => {
      this.broadcast({ type: 'event', sessionId, event })
    })
    this.sessionReaper = new IdleSessionReaper(
      {
        listCandidates: () =>
          [...this.activeSessions.entries()]
            .filter(([, entry]) => !entry.session.isClosed)
            .map(([sessionId, entry]) => ({ sessionId, lastActivityAt: entry.lastActivityAt })),
        canReclaim: (sessionId, reason) => this.canReclaimIdleSession(sessionId, reason),
        reclaim: (sessionId) => this.reclaimIdleSession(sessionId),
      },
      {
        idleTtlMs: 10 * 60_000,
        scanIntervalMs: 30_000,
        maxLiveSessions: 4,
      },
    )
    this.sessionReaper.start()
    hub.attachSurface(this)
  }

  get clientCount(): number {
    return this.connections.size
  }

  attachConnection(connection: RemoteConnection): void {
    this.connections.add(connection)
  }

  detachConnection(connection: RemoteConnection): void {
    this.connections.delete(connection)
  }

  // ── InteractionSurface (approvals / questions from sessions) ───────

  sendApproval(payload: {
    readonly sessionId: string
    readonly requestId: string
    readonly request: import('@lmcode-cli/lmcode-sdk').ApprovalRequest
  }): boolean {
    return this.broadcast({
      type: 'approval',
      sessionId: payload.sessionId,
      requestId: payload.requestId,
      request: payload.request,
    })
  }

  sendQuestion(payload: {
    readonly sessionId: string
    readonly requestId: string
    readonly request: import('@lmcode-cli/lmcode-sdk').QuestionRequest
  }): boolean {
    return this.broadcast({
      type: 'question',
      sessionId: payload.sessionId,
      requestId: payload.requestId,
      request: payload.request,
    })
  }

  notifySettled(payload: {
    readonly sessionId: string
    readonly requestId: string
  }): void {
    this.broadcast({
      type: 'settled',
      sessionId: payload.sessionId,
      requestId: payload.requestId,
    })
  }

  // ── Event forwarding ───────────────────────────────────────────────

  private broadcastEvent(sessionId: string, event: Event): void {
    if (this.closing || isNonMainTranscriptEvent(event)) return
    const entry = this.activeSessions.get(sessionId)
    if (entry !== undefined) {
      entry.lastActivityAt = Date.now()
      const isMain = event.agentId === undefined || event.agentId === 'main'
      if (isMain && event.type === 'turn.started') {
        entry.turnActive = true
      } else if (isMain && event.type === 'turn.ended') {
        entry.turnActive = false
      }
    }
    this.eventBatcher.push(sessionId, event)
  }

  private broadcast(message: RemoteServerMessage): boolean {
    let delivered = false
    for (const connection of this.connections) {
      if (!connection.isOpen) continue
      connection.send(message)
      delivered = true
    }
    return delivered
  }

  /**
   * Resume a session in this bridge and start forwarding its events. Safe to
   * call concurrently: in-flight resumes are deduplicated by promise.
   */
  async ensureSession(sessionId: string): Promise<Session> {
    if (this.closing) throw new Error('Remote bridge is closed')
    if (this.tearingDownSessions.has(sessionId)) {
      throw new Error(`Session "${sessionId}" is closing`)
    }
    const existing = this.takeLiveEntry(sessionId)
    if (existing !== undefined) {
      existing.lastActivityAt = Date.now()
      this.hub.bindSession(existing.session)
      return existing.session
    }

    const inflight = this.resumingSessions.get(sessionId)
    if (inflight !== undefined) return (await inflight).session

    const pending = (async (): Promise<ActiveSessionEntry> => {
      const session = await this.harness.resumeSession({ id: sessionId })
      if (this.closing) throw new Error('Remote bridge is closed')
      if (this.tearingDownSessions.has(sessionId)) {
        throw new Error(`Session "${sessionId}" is closing`)
      }
      return this.attachSession(session)
    })()
    this.resumingSessions.set(sessionId, pending)
    try {
      return (await pending).session
    } finally {
      this.resumingSessions.delete(sessionId)
    }
  }

  private takeLiveEntry(sessionId: string): ActiveSessionEntry | undefined {
    const existing = this.activeSessions.get(sessionId)
    if (existing === undefined) return undefined
    if (isCachedSessionLive(existing.session)) return existing
    existing.unsubscribeEvent()
    this.activeSessions.delete(sessionId)
    return undefined
  }

  private attachSession(session: Session): ActiveSessionEntry {
    const prior = this.takeLiveEntry(session.id)
    if (prior !== undefined) {
      this.hub.bindSession(prior.session)
      return prior
    }
    this.hub.bindSession(session)
    const unsubscribeEvent = session.onEvent((event: Event) =>
      this.broadcastEvent(session.id, event),
    )
    const entry: ActiveSessionEntry = {
      session,
      unsubscribeEvent,
      lastActivityAt: Date.now(),
      turnActive: false,
    }
    this.activeSessions.set(session.id, entry)
    return entry
  }

  private async canReclaimIdleSession(
    sessionId: string,
    reason: ReapReason = 'idle-ttl',
  ): Promise<boolean> {
    if (this.closing) return false
    const entry = this.activeSessions.get(sessionId)
    if (entry === undefined || entry.session.isClosed) return false
    const minIdleMs = reason === 'capacity' ? 60_000 : this.sessionReaper.idleTtlMs
    if (Date.now() - entry.lastActivityAt < minIdleMs) return false
    if (entry.turnActive) return false
    if (this.hub.hasPendingForSession(sessionId)) return false
    if ((await entry.session.listCronJobs()).length > 0) return false
    const activeBgTasks = await entry.session.listBackgroundTasks({ activeOnly: true })
    if (activeBgTasks.length > 0) {
      const allHeadless = activeBgTasks.every(
        (task) =>
          task.taskId.startsWith('bash-') && isHeadlessBrowserBackgroundCommand(task.command),
      )
      if (!allHeadless && Date.now() - entry.lastActivityAt < 30 * 60_000) return false
    }
    if (this.closing) return false
    const current = this.activeSessions.get(sessionId)
    if (current !== entry || current.session.isClosed) return false
    if (Date.now() - current.lastActivityAt < minIdleMs) return false
    if (current.turnActive) return false
    if (this.hub.hasPendingForSession(sessionId)) return false
    return true
  }

  private async reclaimIdleSession(sessionId: string): Promise<void> {
    if (this.isHostSessionActive?.(sessionId) === true) {
      // Desktop renderer still holds this session; only detach remote forwarding.
      this.dropSession(sessionId)
      return
    }
    await this.closeSession(sessionId)
  }

  dropSession(sessionId: string): void {
    this.eventBatcher.flushSession(sessionId)
    const entry = this.activeSessions.get(sessionId)
    if (entry !== undefined) {
      entry.unsubscribeEvent()
      this.activeSessions.delete(sessionId)
    }
    this.hub.settleSession(sessionId)
  }

  async closeSession(sessionId: string): Promise<void> {
    this.tearingDownSessions.add(sessionId)
    try {
      const inflight = this.resumingSessions.get(sessionId)
      if (inflight !== undefined) await inflight.catch(() => undefined)
      if (this.releaseHostSession !== undefined) await this.releaseHostSession(sessionId)
      this.dropSession(sessionId)
      await this.harness.closeSession(sessionId)
    } finally {
      this.tearingDownSessions.delete(sessionId)
    }
  }

  // ── Method dispatch ────────────────────────────────────────────────

  async invoke<M extends RemoteMethod>(
    method: M,
    rawParams: RemoteRequestParams,
  ): Promise<RemoteMethodResult<M>> {
    if (this.closing) throw new Error('Remote bridge is closed')
    const params = (isRecord(rawParams) ? rawParams : {}) as Record<string, unknown>
    switch (method) {
      case 'system.info':
        return this.systemInfo() as RemoteMethodResult<M>

      // sessions
      case 'sessions.list':
        return this.harness.listSessions() as RemoteMethodResult<M>
      case 'sessions.projects':
        return this.listProjects() as RemoteMethodResult<M>
      case 'sessions.create':
        return this.createSession(params) as RemoteMethodResult<M>
      case 'sessions.resume':
        return this.resumeSession(requireString(params, 'id', method)) as RemoteMethodResult<M>
      case 'sessions.delete':
        await this.deleteSession(requireString(params, 'id', method))
        return undefined as RemoteMethodResult<M>
      case 'sessions.rename':
        await this.harness.renameSession({
          id: requireString(params, 'id', method),
          title: requireString(params, 'title', method),
        })
        return undefined as RemoteMethodResult<M>
      case 'sessions.close':
        await this.closeSession(requireString(params, 'id', method))
        return undefined as RemoteMethodResult<M>
      case 'sessions.history': {
        const rawHistory = (
          await (await this.ensureSession(requireString(params, 'id', method))).getContext()
        ).history
        return sanitizeRemoteHistory(rawHistory) as RemoteMethodResult<M>
      }
      case 'sessions.status':
        return (await this.ensureSession(requireString(params, 'id', method))).getStatus() as RemoteMethodResult<M>

      // chat
      case 'chat.send': {
        const session = await this.ensureSession(requireString(params, 'sessionId', method))
        const text = requireString(params, 'text', method)
        this.rejectAttachments(params, method)
        await session.prompt(text)
        return undefined as RemoteMethodResult<M>
      }
      case 'chat.steer': {
        const session = await this.ensureSession(requireString(params, 'sessionId', method))
        const text = requireString(params, 'text', method)
        this.rejectAttachments(params, method)
        await session.steer(text)
        return undefined as RemoteMethodResult<M>
      }
      case 'chat.cancel': {
        const session = await this.ensureSession(requireString(params, 'sessionId', method))
        this.hub.settleSession(session.id)
        try {
          await session.cancel()
        } finally {
          this.hub.settleSession(session.id)
        }
        return undefined as RemoteMethodResult<M>
      }

      // session control
      case 'control.model': {
        const session = await this.ensureSession(requireString(params, 'sessionId', method))
        await session.setModel(requireString(params, 'model', method))
        return undefined as RemoteMethodResult<M>
      }
      case 'control.thinking': {
        const session = await this.ensureSession(requireString(params, 'sessionId', method))
        await session.setThinking(requireString(params, 'level', method))
        return undefined as RemoteMethodResult<M>
      }
      case 'control.permission': {
        const session = await this.ensureSession(requireString(params, 'sessionId', method))
        const mode = requireString(params, 'mode', method)
        if (!isPermissionMode(mode)) throw new Error('Invalid permission mode')
        assertRemoteSafePermissionMode(mode)
        await session.setPermission(mode)
        return undefined as RemoteMethodResult<M>
      }
      case 'control.planMode': {
        const session = await this.ensureSession(requireString(params, 'sessionId', method))
        await session.setPlanMode(requireBoolean(params, 'enabled', method))
        return undefined as RemoteMethodResult<M>
      }
      case 'control.goal.get': {
        const session = await this.ensureSession(requireString(params, 'sessionId', method))
        return session.getGoal() as RemoteMethodResult<M>
      }
      case 'control.goal.create': {
        const session = await this.ensureSession(requireString(params, 'sessionId', method))
        const replace = params['replace']
        const goalOptions = replace === undefined ? {} : { replace: replace === true }
        return session.createGoal(requireString(params, 'objective', method), goalOptions) as RemoteMethodResult<M>
      }
      case 'control.goal.status': {
        const session = await this.ensureSession(requireString(params, 'sessionId', method))
        const status = requireString(params, 'status', method) as
          | 'active'
          | 'complete'
          | 'paused'
          | 'blocked'
        if (!['active', 'complete', 'paused', 'blocked'].includes(status)) {
          throw new Error('Invalid goal status')
        }
        return session.updateGoalStatus(status) as RemoteMethodResult<M>
      }
      case 'control.goal.cancel': {
        const session = await this.ensureSession(requireString(params, 'sessionId', method))
        return session.cancelGoal() as RemoteMethodResult<M>
      }

      // automations
      case 'cron.list': {
        const session = await this.ensureSession(requireString(params, 'sessionId', method))
        return session.listCronJobs() as RemoteMethodResult<M>
      }
      case 'cron.create': {
        const session = await this.ensureSession(requireString(params, 'sessionId', method))
        const recurring = params['recurring']
        return session.createCronJob({
          cron: requireString(params, 'cron', method),
          prompt: requireString(params, 'prompt', method),
          ...(recurring === undefined ? {} : { recurring: recurring === true }),
        }) as RemoteMethodResult<M>
      }
      case 'cron.delete': {
        const session = await this.ensureSession(requireString(params, 'sessionId', method))
        await session.deleteCronJob(requireString(params, 'id', method))
        return undefined as RemoteMethodResult<M>
      }

      // background tasks
      case 'tasks.list': {
        const session = await this.ensureSession(requireString(params, 'sessionId', method))
        return session.listBackgroundTasks({ activeOnly: false }) as RemoteMethodResult<M>
      }
      case 'tasks.stop': {
        const session = await this.ensureSession(requireString(params, 'sessionId', method))
        await session.stopBackgroundTask(requireString(params, 'taskId', method), {
          reason: 'Stopped from LMCODE Remote',
        })
        return undefined as RemoteMethodResult<M>
      }
      case 'tasks.output': {
        const session = await this.ensureSession(requireString(params, 'sessionId', method))
        return session.getBackgroundTaskOutput(
          requireString(params, 'taskId', method),
        ) as RemoteMethodResult<M>
      }

      // skills
      case 'skills.list': {
        const session = await this.ensureSession(requireString(params, 'sessionId', method))
        return session.listSkills() as RemoteMethodResult<M>
      }
      case 'skills.activate': {
        const session = await this.ensureSession(requireString(params, 'sessionId', method))
        const args = optionalString(params, 'args')
        await session.activateSkill(requireString(params, 'name', method), args)
        return undefined as RemoteMethodResult<M>
      }

      // MCP
      case 'mcp.list': {
        const session = await this.ensureSession(requireString(params, 'sessionId', method))
        return session.listMcpServers() as RemoteMethodResult<M>
      }
      case 'mcp.reconnect': {
        const session = await this.ensureSession(requireString(params, 'sessionId', method))
        await session.reconnectMcpServer(requireString(params, 'name', method))
        return undefined as RemoteMethodResult<M>
      }
      case 'mcp.add': {
        const session = await this.ensureSession(requireString(params, 'sessionId', method))
        const config = requireObject(params, 'config', method)
        assertRemoteSafeMcpConfig(config)
        await session.addMcpServer(
          requireString(params, 'name', method),
          config,
        )
        return undefined as RemoteMethodResult<M>
      }
      case 'mcp.stop': {
        const session = await this.ensureSession(requireString(params, 'sessionId', method))
        await session.stopMcpServer(requireString(params, 'name', method))
        return undefined as RemoteMethodResult<M>
      }
      case 'mcp.remove': {
        const session = await this.ensureSession(requireString(params, 'sessionId', method))
        await session.removeMcpServer(requireString(params, 'name', method))
        return undefined as RemoteMethodResult<M>
      }

      // config
      case 'config.get':
        return sanitizeConfigForRenderer(await this.harness.getConfig()) as RemoteMethodResult<M>
      case 'config.set': {
        const patch = requireObject(params, 'patch', method)
        assertRemoteSafeConfigPatch(patch)
        const current = await this.harness.getConfig()
        const config = await this.harness.setConfig(
          restoreRedactedConfigPatch(patch as never, current),
        )
        this.onConfigChanged?.()
        return sanitizeConfigForRenderer(config) as RemoteMethodResult<M>
      }

      // memory
      case 'memory.list':
        return (await this.memoryStore.list({ limit: 100 })).memos as RemoteMethodResult<M>
      case 'memory.search':
        return (
          await this.memoryStore.list({ search: requireString(params, 'query', method), limit: 20 })
        ).memos as RemoteMethodResult<M>
      case 'memory.delete':
        await this.memoryStore.delete(requireString(params, 'id', method))
        return undefined as RemoteMethodResult<M>

      default:
        throw new Error(`Unknown remote method: ${String(method)}`)
    }
  }

  async close(): Promise<void> {
    this.closing = true
    this.sessionReaper.stop()
    this.eventBatcher.dispose()
    this.hub.detachSurface(this.name)
    this.connections.clear()
    for (const pending of this.resumingSessions.values()) {
      await pending.catch(() => undefined)
    }
    this.resumingSessions.clear()
    for (const entry of this.activeSessions.values()) {
      entry.unsubscribeEvent()
    }
    this.activeSessions.clear()
    // The memory store is owned by the app lifecycle (shared with the desktop
    // IPC handlers); this bridge only borrows it and must not close it.
  }

  // ── Private helpers ────────────────────────────────────────────────

  private systemInfo(): RemoteSystemInfo {
    return {
      version: 'desktop',
      platform: process.platform,
      hostname: os.hostname(),
      noProjectWorkDir: this.noProjectWorkDir,
    }
  }

  private async listProjects(): Promise<readonly string[]> {
    const sessions = await this.harness.listSessions()
    const seen = new Set<string>()
    const projects: string[] = []
    for (const summary of sessions) {
      const workDir = summary.workDir
      if (workDir !== undefined && workDir.length > 0 && !seen.has(workDir)) {
        seen.add(workDir)
        projects.push(workDir)
      }
    }
    return projects
  }

  private async createSession(
    params: Record<string, unknown>,
  ): Promise<SessionSummary> {
    if (params['noProject'] === true) {
      const requested = params['workDir']
      if (typeof requested === 'string' && requested.trim().length > 0) {
        throw new Error('A no-project session cannot also specify a project directory')
      }
    }
    const session =
      params['noProject'] === true
        ? await this.harness.createSession({
            workDir: this.noProjectWorkDir,
            permission: 'manual',
          })
        : await this.harness.createSession({
            workDir: await this.requireExistingProjectWorkDir(params),
            permission: 'manual',
          })
    if (!session.summary) {
      throw new Error('Remote session created without a summary')
    }
    return session.summary
  }

  private async requireExistingProjectWorkDir(
    params: Record<string, unknown>,
  ): Promise<string> {
    const workDir = requireString(params, 'workDir', 'sessions.create')
    const allowed = await this.listProjects()
    if (!isAllowedRemoteWorkDir(workDir, allowed)) {
      throw new Error(
        'Remote sessions.create: workDir must be an existing desktop project directory',
      )
    }
    return workDir
  }

  private async resumeSession(id: string): Promise<{
    readonly summary: SessionSummary
    readonly resumeState: ResumedSessionState | undefined
  }> {
    const session = await this.ensureSession(id)
    if (!session.summary) {
      throw new Error(`Remote session "${id}" resumed without a summary`)
    }
    return {
      summary: session.summary,
      resumeState: session.getResumeState(),
    }
  }

  private async deleteSession(id: string): Promise<void> {
    this.tearingDownSessions.add(id)
    try {
      const inflight = this.resumingSessions.get(id)
      if (inflight !== undefined) await inflight.catch(() => undefined)
      if (this.releaseHostSession !== undefined) await this.releaseHostSession(id)
      this.dropSession(id)
      await this.harness.deleteSession(id)
    } finally {
      this.tearingDownSessions.delete(id)
    }
  }

  private rejectAttachments(params: Record<string, unknown>, method: string): void {
    const attachments = params['attachments']
    if (Array.isArray(attachments) && attachments.length > 0) {
      throw new Error(`Remote method "${method}": file/image attachments are not supported`)
    }
  }
}
