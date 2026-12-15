import { create } from 'zustand'
import type {
  Message,
  PendingInteraction,
  QueuedUserMessage,
  SessionInfo,
  TimelineSegment,
  TokenUsageSummary,
  ToolCallInfo,
  UserAttachment,
  WorkEntry,
} from '@/types'
import { summarizeUsage } from '@/lib/usage'
import {
  DEFAULT_THINKING_EFFORT,
  getStoredThinking,
  setStoredThinking,
  type ThinkingEffort,
} from '@/lib/thinking'
import {
  getStoredPermissionPreference,
  setStoredPermissionPreference,
} from '@/lib/permission-preference'
import { buildModelEntries } from '@/lib/models'
import { createDesktopPromptRequest } from '@/lib/prompt-request'
import { clearComposerDraft } from '@/lib/composer-drafts'
import { mergeHydratedHistory } from '@/lib/history'
import { projectToolResult } from '@/lib/tool-result'
import { forgetPendingArtifactReports } from '@/lib/artifact-feed'
import { useConfigStore } from '@/stores/config-store'
import { useTaskStore } from '@/stores/task-store'
import { useSubagentStore } from '@/stores/subagent-store'
import { useGoalStore } from '@/stores/goal-store'
import { useArtifactsStore } from '@/stores/artifacts-store'
import { useInboxStore } from '@/stores/inbox-store'
import type {
  Event,
  TurnEndedEvent,
  AssistantDeltaEvent,
  ThinkingDeltaEvent,
  ToolCallStartedEvent,
  ToolCallDeltaEvent,
  ToolProgressEvent,
  ToolResultEvent,
  AgentStatusUpdatedEvent,
  SessionMetaUpdatedEvent,
  ErrorEvent,
  WarningEvent,
  TurnStepRetryingEvent,
  TurnStepInterruptedEvent,
  PermissionMode,
} from '@lmcode-cli/lmcode-sdk'

let msgCounter = 0
let queuedMessageCounter = 0
function nextMsgId(): string {
  msgCounter += 1
  return `msg_${Date.now()}_${msgCounter}`
}

/**
 * The per-session streaming state. Each session — whether currently in view or
 * running in the background — owns one of these. Keeping them separate is what
 * lets a task started in session A keep streaming (and stay intact) while the
 * user works in session B, instead of the view being wiped on switch.
 */
interface SessionSlice {
  messages: Message[]
  isStreaming: boolean
  streamStatus: string | null
  /**
   * Where the current step started inside the live assistant message. A retry
   * rewinds the message to this snapshot so the failed attempt is not rendered
   * twice next to the retried one.
   */
  stepBaseline?: StepBaseline
}

interface StepBaseline {
  readonly messageId: string
  readonly content: number
  readonly thinking: number
  readonly toolCallIds: readonly string[]
  readonly segmentCount: number
  readonly lastTextLength?: number
  readonly lastWorkEntryCount?: number
  readonly lastWorkThinkingLength?: number
}

/**
 * Transcript-class event types: they feed a session's message stream or its
 * streaming flags, and only the session's main agent may do that. Sub-agents
 * share the session's event stream — their events carry their own agentId —
 * so without this filter a sub-agent's turn would open empty bubbles, patch
 * the main agent's reply, flip `isStreaming` (unlocking the composer), or
 * surface its failure as a parent-session error card.
 *
 * Session-level events (agent.status.updated, session.meta.updated,
 * subagent.*, background.task.*, mcp.server.status, compaction.*, …) are NOT
 * listed here: they always pass through to their stores.
 */
const TRANSCRIPT_EVENT_TYPES: ReadonlySet<Event['type']> = new Set([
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

const EMPTY_SLICE: SessionSlice = { messages: [], isStreaming: false, streamStatus: null }

const MAX_IDLE_BACKGROUND_SESSIONS = 6

interface BackgroundSessionSlice extends SessionSlice {
  readonly unread: boolean
  readonly parkedAt?: number
}

const EMPTY_BACKGROUND_SLICE: BackgroundSessionSlice = {
  ...EMPTY_SLICE,
  unread: false,
}

const MAX_UNREAD_BACKGROUND_TRANSCRIPTS = 8

/**
 * Bound in-memory background transcripts: keep all actively streaming slices,
 * evict the oldest idle slices beyond `MAX_IDLE_BACKGROUND_SESSIONS`, and trim
 * messages from excess non-streaming unread slices beyond
 * `MAX_UNREAD_BACKGROUND_TRANSCRIPTS` (preserving the `unread` indicator while
 * clearing `hydratedSessions[id]` so revisiting reloads cleanly from disk).
 */
function evictIdleBackgroundSlices(
  bg: Record<string, BackgroundSessionSlice>,
  hydratedSessions: Record<string, boolean>,
): {
  readonly bg: Record<string, BackgroundSessionSlice>
  readonly hydratedSessions: Record<string, boolean>
} {
  const idleEntries: Array<[string, number]> = []
  const unreadEntries: Array<[string, number]> = []
  for (const [id, slice] of Object.entries(bg)) {
    if (slice.isStreaming) continue
    if (!slice.unread) {
      idleEntries.push([id, slice.parkedAt ?? 0])
    } else if (slice.messages.length > 0) {
      unreadEntries.push([id, slice.parkedAt ?? 0])
    }
  }
  const needIdleEvict = idleEntries.length > MAX_IDLE_BACKGROUND_SESSIONS
  const needUnreadTrim = unreadEntries.length > MAX_UNREAD_BACKGROUND_TRANSCRIPTS
  if (!needIdleEvict && !needUnreadTrim) {
    return { bg, hydratedSessions }
  }
  const nextBg = { ...bg }
  const nextHydrated = { ...hydratedSessions }
  if (needIdleEvict) {
    idleEntries.sort((a, b) => a[1] - b[1])
    const removeCount = idleEntries.length - MAX_IDLE_BACKGROUND_SESSIONS
    for (let i = 0; i < removeCount; i += 1) {
      const id = idleEntries[i]![0]
      delete nextBg[id]
      delete nextHydrated[id]
    }
  }
  if (needUnreadTrim) {
    unreadEntries.sort((a, b) => a[1] - b[1])
    const trimCount = unreadEntries.length - MAX_UNREAD_BACKGROUND_TRANSCRIPTS
    for (let i = 0; i < trimCount; i += 1) {
      const id = unreadEntries[i]![0]
      const slice = nextBg[id]
      if (slice !== undefined) {
        nextBg[id] = { ...slice, messages: [] }
      }
      delete nextHydrated[id]
    }
  }
  return { bg: nextBg, hydratedSessions: nextHydrated }
}

/** Strip an attachment down to what the chat UI needs to render its card. */
export function toDisplayAttachment(attachment: UserAttachment): UserAttachment {
  return {
    id: attachment.id,
    kind: attachment.kind,
    name: attachment.name,
    sizeBytes: attachment.sizeBytes,
    truncated: attachment.truncated,
    previewUrl: attachment.previewUrl,
    sourceFormat: attachment.sourceFormat,
    pageCount: attachment.pageCount,
    renderedPageCount: attachment.renderedPageCount,
  }
}

/**
 * Merge a fresh `listSessions` snapshot with the runtime metadata the store
 * already accumulated (model, permission, token counters, streaming flag).
 * A naive remap would reset every surviving session to `manual`/0/not
 * streaming until the next status event trickles in.
 */
export function mergeRefreshedSessions(
  raw: readonly SessionSummary[],
  existing: readonly SessionInfo[],
  thinkingLevel: ThinkingEffort,
): SessionInfo[] {
  const byId = new Map(existing.map((session) => [session.id, session]))
  return raw.map((summary) => {
    const prior = byId.get(summary.id)
    return {
      id: summary.id,
      title: summary.title,
      workDir: summary.workDir,
      createdAt: summary.createdAt,
      updatedAt: summary.updatedAt,
      lastPrompt: summary.lastPrompt,
      model: prior?.model,
      thinkingLevel: prior?.thinkingLevel ?? thinkingLevel,
      permission: prior?.permission ?? 'manual',
      contextTokens: prior?.contextTokens ?? 0,
      maxContextTokens: prior?.maxContextTokens ?? 128_000,
      isStreaming: prior?.isStreaming ?? false,
    }
  })
}

/** Replace the last assistant message in `msgs` with `fn(msg)`, returning a new array. */
function patchLastAssistant(msgs: Message[], fn: (m: Message) => Message): Message[] {
  for (let i = msgs.length - 1; i >= 0; i--) {
    if (msgs[i]!.role === 'assistant') {
      const copy = msgs.slice()
      copy[i] = fn(msgs[i]!)
      return copy
    }
  }
  return msgs
}

let timelineSegSeq = 1
const nextSegId = () => `seg_${timelineSegSeq++}`

type WorkSegment = Extract<TimelineSegment, { readonly kind: 'work' }>

function closeOpenThinking(entries: readonly WorkEntry[]): WorkEntry[] {
  let changed = false
  const next = entries.map((entry) => {
    if (entry.kind === 'thinking' && entry.state === 'streaming') {
      changed = true
      return { ...entry, state: 'complete' as const }
    }
    return entry
  })
  return changed ? next : [...entries]
}

function appendThinkingToSegments(
  segments: readonly TimelineSegment[],
  delta: string,
  now: number,
): TimelineSegment[] {
  if (!delta) return [...segments]
  const next = segments.slice()
  const last = next.at(-1)
  if (last?.kind === 'work') {
    const entries = last.entries.slice()
    const tail = entries.at(-1)
    if (tail?.kind === 'thinking') {
      entries[entries.length - 1] = {
        ...tail,
        text: tail.text + delta,
        state: 'streaming',
      }
    } else {
      entries.push({
        kind: 'thinking',
        id: nextSegId(),
        text: delta,
        state: 'streaming',
      })
    }
    next[next.length - 1] = {
      ...last,
      entries,
      endedAt: undefined,
    }
    return next
  }
  next.push({
    kind: 'work',
    id: nextSegId(),
    entries: [
      {
        kind: 'thinking',
        id: nextSegId(),
        text: delta,
        state: 'streaming',
      },
    ],
    startedAt: now,
  })
  return next
}

function appendToolToSegments(
  segments: readonly TimelineSegment[],
  toolCallId: string,
  now: number,
): TimelineSegment[] {
  const next = segments.slice()
  const last = next.at(-1)
  if (last?.kind === 'work') {
    if (last.entries.some((entry) => entry.kind === 'tool' && entry.toolCallId === toolCallId)) {
      return next
    }
    next[next.length - 1] = {
      ...last,
      entries: [...closeOpenThinking(last.entries), { kind: 'tool', toolCallId }],
      endedAt: undefined,
    }
    return next
  }
  next.push({
    kind: 'work',
    id: nextSegId(),
    entries: [{ kind: 'tool', toolCallId }],
    startedAt: now,
  })
  return next
}

function markToolResultInSegments(
  segments: readonly TimelineSegment[],
  toolCallId: string,
  now: number,
): TimelineSegment[] {
  let changed = false
  const next = segments.map((segment) => {
    if (
      segment.kind === 'work' &&
      segment.entries.some((entry) => entry.kind === 'tool' && entry.toolCallId === toolCallId)
    ) {
      changed = true
      return { ...segment, endedAt: now }
    }
    return segment
  })
  return changed ? next : [...segments]
}

function appendTextToSegments(
  segments: readonly TimelineSegment[],
  delta: string,
  now: number,
): TimelineSegment[] {
  if (!delta) return [...segments]
  const next = segments.slice()
  const last = next.at(-1)
  if (last?.kind === 'work') {
    const entries = closeOpenThinking(last.entries)
    next[next.length - 1] = {
      ...last,
      entries,
      endedAt: last.endedAt ?? now,
    }
  }
  const updatedLast = next.at(-1)
  if (updatedLast?.kind === 'text') {
    next[next.length - 1] = {
      ...updatedLast,
      text: updatedLast.text + delta,
    }
    return next
  }
  // Ignore isolated whitespace deltas before an opening prose block so leading
  // newlines don't split two consecutive work phases into an empty text gap.
  if (!delta.trim()) return next
  next.push({
    kind: 'text',
    id: nextSegId(),
    text: delta,
  })
  return next
}

function finalizeSegmentsOnTurnEnd(
  segments: readonly TimelineSegment[],
  now: number,
): TimelineSegment[] {
  let changed = false
  const next = segments.map((segment) => {
    if (segment.kind !== 'work') return segment
    const closedEntries = closeOpenThinking(segment.entries)
    const entriesChanged = closedEntries.some((entry, idx) => entry !== segment.entries[idx])
    const endedAt = segment.endedAt ?? (segment.startedAt !== undefined ? now : undefined)
    if (!entriesChanged && endedAt === segment.endedAt) return segment
    changed = true
    return {
      ...segment,
      entries: closedEntries,
      ...(endedAt !== undefined ? { endedAt } : {}),
    }
  })
  return changed ? next : [...segments]
}

function rewindSegments(
  segments: readonly TimelineSegment[],
  baseline: StepBaseline,
): TimelineSegment[] {
  const sliced: TimelineSegment[] = segments.slice(0, baseline.segmentCount)
  if (sliced.length === 0) return sliced
  const tailIndex = sliced.length - 1
  const tail = sliced[tailIndex]
  if (tail?.kind === 'text' && baseline.lastTextLength !== undefined) {
    sliced[tailIndex] = { ...tail, text: tail.text.slice(0, baseline.lastTextLength) }
  } else if (tail?.kind === 'work' && baseline.lastWorkEntryCount !== undefined) {
    const entries = tail.entries.slice(0, baseline.lastWorkEntryCount)
    const tailEntry = entries.at(-1)
    if (
      tailEntry?.kind === 'thinking' &&
      baseline.lastWorkThinkingLength !== undefined
    ) {
      entries[entries.length - 1] = {
        ...tailEntry,
        text: tailEntry.text.slice(0, baseline.lastWorkThinkingLength),
      }
    }
    const workTail: WorkSegment = { ...tail, entries }
    sliced[tailIndex] = workTail
  }
  return sliced
}

/**
 * Pure reducer: apply one streaming Event to a session slice and return the new
 * slice. Used for both the in-view session and background sessions, so they
 * render identically whether or not they are the active tab.
 */
function reduceMessageEvent(slice: SessionSlice, event: Event): SessionSlice {
  const msgs = slice.messages

  switch (event.type) {
    case 'turn.started': {
      const last = msgs.at(-1)
      if (
        last?.role === 'assistant' &&
        last.thinkingState === 'streaming' &&
        !last.content.trim() &&
        (last.toolCalls?.length ?? 0) === 0
      ) {
        return { ...slice, isStreaming: true, streamStatus: null }
      }
      const msg: Message = {
        id: nextMsgId(),
        role: 'assistant',
        content: '',
        timestamp: Date.now(),
        thinkingState: 'streaming',
        toolCalls: [],
        segments: [],
      }
      return { messages: [...msgs, msg], isStreaming: true, streamStatus: null }
    }

    case 'turn.step.started': {
      const last = msgs.at(-1)
      if (last?.role !== 'assistant') return slice
      const segments = last.segments ?? []
      const tailSegment = segments.at(-1)
      const tailWorkEntry = tailSegment?.kind === 'work' ? tailSegment.entries.at(-1) : undefined
      return {
        ...slice,
        stepBaseline: {
          messageId: last.id,
          content: last.content.length,
          thinking: last.thinking?.length ?? 0,
          toolCallIds: (last.toolCalls ?? []).map((toolCall) => toolCall.id),
          segmentCount: segments.length,
          ...(tailSegment?.kind === 'text' ? { lastTextLength: tailSegment.text.length } : {}),
          ...(tailSegment?.kind === 'work'
            ? {
                lastWorkEntryCount: tailSegment.entries.length,
                ...(tailWorkEntry?.kind === 'thinking'
                  ? { lastWorkThinkingLength: tailWorkEntry.text.length }
                  : {}),
              }
            : {}),
        },
      }
    }

    case 'assistant.delta': {
      const ev = event as AssistantDeltaEvent
      const now = Date.now()
      return {
        ...slice,
        messages: patchLastAssistant(msgs, (m) => ({
          ...m,
          content: m.content + ev.delta,
          ...(ev.delta.trim() && m.thinkingState === 'streaming'
            ? { thinkingState: m.thinking ? ('complete' as const) : undefined }
            : {}),
          segments: appendTextToSegments(m.segments ?? [], ev.delta, now),
        })),
        streamStatus: null,
      }
    }

    case 'thinking.delta': {
      const ev = event as ThinkingDeltaEvent
      const now = Date.now()
      return {
        ...slice,
        messages: patchLastAssistant(msgs, (m) => ({
          ...m,
          thinking: (m.thinking ?? '') + ev.delta,
          thinkingState: 'streaming',
          segments: appendThinkingToSegments(m.segments ?? [], ev.delta, now),
        })),
        streamStatus: null,
      }
    }

    case 'tool.call.started': {
      const ev = event as ToolCallStartedEvent
      const now = Date.now()
      const toolCall: ToolCallInfo = {
        id: ev.toolCallId,
        toolName: ev.name,
        args: JSON.stringify(ev.args, null, 2),
        status: 'running',
        startedAt: now,
      }
      return {
        ...slice,
        messages: patchLastAssistant(msgs, (m) => ({
          ...m,
          toolCalls: [...(m.toolCalls ?? []), toolCall],
          segments: appendToolToSegments(m.segments ?? [], ev.toolCallId, now),
        })),
      }
    }

    case 'tool.call.delta': {
      const ev = event as ToolCallDeltaEvent
      return {
        ...slice,
        messages: patchLastAssistant(msgs, (m) =>
          m.toolCalls
            ? {
                ...m,
                toolCalls: m.toolCalls.map((tc) =>
                  tc.id === ev.toolCallId
                    ? {
                        ...tc,
                        ...(ev.name ? { toolName: ev.name } : {}),
                        ...(ev.argumentsPart ? { args: tc.args + ev.argumentsPart } : {}),
                      }
                    : tc,
                ),
              }
            : m,
        ),
      }
    }

    case 'tool.result': {
      const ev = event as ToolResultEvent
      const now = Date.now()
      // Text rides in `result` (it is also what the copy button copies) while
      // image parts stay in `resultImages`, so a screenshot never lands in the
      // card body as base64.
      const projection = projectToolResult(ev.output)
      return {
        ...slice,
        messages: patchLastAssistant(msgs, (m) =>
          m.toolCalls
            ? {
                ...m,
                toolCalls: m.toolCalls.map((tc) =>
                  tc.id === ev.toolCallId
                    ? {
                        ...tc,
                        status: ev.isError ? ('failed' as const) : ('completed' as const),
                        ...projection,
                        endedAt: now,
                      }
                    : tc,
                ),
                segments: markToolResultInSegments(m.segments ?? [], ev.toolCallId, now),
              }
            : m,
        ),
      }
    }

    case 'tool.progress': {
      // Long-running tools can report interim updates; surface the latest one
      // on the tool card instead of dropping the event on the floor.
      const ev = event as ToolProgressEvent
      const text =
        ev.update.text ??
        (typeof ev.update.percent === 'number'
          ? `${Math.round(ev.update.percent)}%`
          : undefined)
      if (text === undefined) return slice
      return {
        ...slice,
        messages: patchLastAssistant(msgs, (m) =>
          m.toolCalls
            ? {
                ...m,
                toolCalls: m.toolCalls.map((tc) =>
                  tc.id === ev.toolCallId ? { ...tc, progress: text } : tc,
                ),
              }
            : m,
        ),
      }
    }

    case 'turn.ended': {
      const ev = event as TurnEndedEvent
      const now = Date.now()
      let lastAssistant: Message | undefined
      const patched = patchLastAssistant(msgs, (m) => {
        const u: Message = {
          ...m,
          thinkingState: m.thinking ? 'complete' : undefined,
          ...(m.segments !== undefined
            ? { segments: finalizeSegmentsOnTurnEnd(m.segments, now) }
            : {}),
        }
        lastAssistant = u
        return u
      })
      const extra: Message[] = []
      // A turn can end without the model ever emitting a closing summary — it
      // failed, was cancelled, or (rarely) completed silently. Make that visible
      // rather than leaving an empty assistant bubble that looks "stuck".
      if (ev.reason === 'failed') {
        extra.push({
          id: nextMsgId(),
          role: 'system',
          variant: 'error',
          content: `回合失败：${ev.error?.message ?? '未知错误'}`,
          timestamp: Date.now(),
        })
      } else if (ev.reason === 'cancelled') {
        extra.push({
          id: nextMsgId(),
          role: 'system',
          variant: 'notice',
          content: '已停止生成',
          timestamp: Date.now(),
        })
      } else if (
        ev.reason === 'completed' &&
        lastAssistant &&
        !lastAssistant.content.trim() &&
        (lastAssistant.toolCalls?.length ?? 0) > 0
      ) {
        extra.push({
          id: nextMsgId(),
          role: 'system',
          variant: 'notice',
          content: '（本回合执行了操作，但模型未输出文字总结）',
          timestamp: Date.now(),
        })
      }
      return { messages: [...patched, ...extra], isStreaming: false, streamStatus: null }
    }

    case 'error': {
      const ev = event as ErrorEvent
      const lastMessage = msgs.at(-1)
      if (
        lastMessage?.role === 'system' &&
        lastMessage.variant === 'error' &&
        lastMessage.content === `回合失败：${ev.message}`
      ) {
        return slice
      }
      return {
        messages: [
          ...msgs,
          {
            id: nextMsgId(),
            role: 'system',
            variant: 'error',
            content: `出错了：${ev.message}${ev.retryable ? '（可重试）' : ''}`,
            timestamp: Date.now(),
          },
        ],
        // Keep the turn marked live until turn.ended. Clearing streaming here
        // lets the queue drain into a session that may still be busy.
        isStreaming: slice.isStreaming,
        streamStatus: ev.retryable ? `出错了：${ev.message}` : slice.streamStatus,
      }
    }

    case 'warning': {
      const ev = event as WarningEvent
      const message =
        ev.code === 'post_write_review_limit_reached'
          ? '本轮自动审查已达到上限；后续文件操作可继续，仅跳过额外自动审查。'
          : `提示：${ev.message}`
      return {
        ...slice,
        messages: [
          ...msgs,
          {
            id: nextMsgId(),
            role: 'system',
            variant: 'notice',
            content: message,
            timestamp: Date.now(),
          },
        ],
      }
    }

    case 'turn.step.retrying': {
      const ev = event as TurnStepRetryingEvent
      const baseline = slice.stepBaseline
      const last = msgs.at(-1)
      const messages =
        baseline !== undefined && last?.role === 'assistant' && last.id === baseline.messageId
          ? patchLastAssistant(msgs, (message) => ({
              ...message,
              content: message.content.slice(0, baseline.content),
              thinking: message.thinking?.slice(0, baseline.thinking),
              toolCalls: (message.toolCalls ?? []).filter((toolCall) =>
                baseline.toolCallIds.includes(toolCall.id),
              ),
              ...(message.segments !== undefined
                ? { segments: rewindSegments(message.segments, baseline) }
                : {}),
            }))
          : msgs
      return {
        ...slice,
        messages,
        streamStatus: `网络/模型异常，正在重试（${ev.nextAttempt}/${ev.maxAttempts}）…${
          ev.errorMessage ? ` ${ev.errorMessage}` : ''
        }`,
      }
    }

    case 'turn.step.interrupted': {
      const ev = event as TurnStepInterruptedEvent
      return { ...slice, streamStatus: `已中断：${ev.message ?? ev.reason}` }
    }

    default:
      return slice
  }
}

/**
 * Where a brand-new session should live when the welcome screen submits its
 * first message: an explicit project directory, or the main-process
 * no-project sentinel workspace.
 */
export type NewSessionTarget =
  | { readonly kind: 'project'; readonly workDir: string }
  | { readonly kind: 'no-project' }

/**
 * A slash command picked on the welcome screen. The session does not exist
 * yet, so the command waits here until the composer for the new session
 * mounts and consumes it.
 */
export type PendingComposerCommand =
  | { readonly kind: 'text'; readonly text: string }
  | { readonly kind: 'skill'; readonly name: string }

export interface SessionStore {
  currentSessionId: string | null
  sessions: SessionInfo[]
  /**
   * Main-process sentinel directory backing "不在项目中工作" sessions. Loaded
   * once at startup via IPC; null until then (nothing is treated as sentinel).
   */
  noProjectWorkDir: string | null
  // ── Active (in-view) session slice ──
  messages: Message[]
  isStreaming: boolean
  /** Transient status line shown while streaming (e.g. retry / interrupt notices). */
  streamStatus: string | null
  /** Live-step snapshot backing the retry rewind; null when no step is active. */
  stepBaseline: StepBaseline | null
  /** Parked slices for sessions that are not in view but may still be streaming. */
  bg: Record<string, BackgroundSessionSlice>

  model: string
  thinkingLevel: ThinkingEffort
  /** Persisted app-wide default; also applied to the active session when changed. */
  permissionPreference: PermissionMode
  /** Permission mode currently reported for the active session. */
  permission: PermissionMode
  contextTokens: number
  maxContextTokens: number
  usage: TokenUsageSummary | undefined

  pendingInteractions: PendingInteraction[]
  messageQueue: Record<string, QueuedUserMessage[]>
  /** Slash commands queued on the welcome screen, keyed by the new session id. */
  pendingComposerCommands: Record<string, PendingComposerCommand>
  /**
   * Sessions whose on-disk history has already been merged into the live
   * view. Guards the backfill so a slow `getSessionHistory` can't be dropped
   * just because the user typed first, and can't be applied twice.
   */
  hydratedSessions: Record<string, boolean>

  setSessions: (sessions: SessionInfo[]) => void
  setNoProjectWorkDir: (workDir: string) => void
  removeDeletedSession: (deletedId: string, remaining: SessionInfo[]) => void
  selectSession: (id: string) => void
  /**
   * Leave the current session and return to the welcome screen. The session
   * keeps living (and streaming) in the background slice, exactly as if the
   * user had switched to another session.
   */
  clearCurrentSession: () => void
  createSession: (workDir?: string, options?: { noProject?: boolean }) => Promise<void>
  /**
   * Welcome-screen entry point: create a session for the chosen target, then
   * queue the first message. The message rides the normal send pipeline — the
   * composer's queue drain in `useSession` ships it as soon as the new session
   * mounts, so creation always settles before anything is sent.
   */
  startSessionWithMessage: (
    target: NewSessionTarget,
    text: string,
    attachments?: readonly UserAttachment[],
  ) => Promise<void>
  /**
   * Welcome-screen entry point for slash commands: create the session for the
   * chosen target, then hand the command to the composer that mounts for it.
   * The command never travels through the message queue, so `/plan` is not
   * mistaken for a prompt.
   */
  startSessionWithCommand: (
    target: NewSessionTarget,
    command: PendingComposerCommand,
  ) => Promise<void>
  queueComposerCommand: (sessionId: string, command: PendingComposerCommand) => void
  takeComposerCommand: (sessionId: string) => PendingComposerCommand | null
  adoptSession: (summary: SessionSummary, options?: { readonly hydrated?: boolean }) => void
  addMessage: (msg: Message) => void
  addMessageToSession: (
    sessionId: string,
    msg: Message,
    options?: { markUnread?: boolean },
  ) => void
  setMessages: (msgs: Message[]) => void
  setMessagesForSession: (sessionId: string, msgs: Message[]) => void
  updateLastAssistantMessage: (updates: Partial<Message>) => void
  appendToLastMessage: (text: string) => void
  setSessionStreaming: (sessionId: string, val: boolean) => void
  updateSessionStatus: (status: Partial<SessionInfo>, targetSessionId?: string) => void
  handleEvent: (sessionId: string, event: Event) => void
  clearMessages: () => void
  /** True if the given session is streaming, whether it's in view or backgrounded. */
  isSessionStreaming: (id: string) => boolean

  setThinkingPreference: (level: ThinkingEffort) => Promise<void>
  applyThinkingPreference: (sessionId: string) => Promise<void>
  hydrateThinkingPreference: () => void
  setPermissionPreference: (permission: PermissionMode) => Promise<void>
  applyPermissionPreference: (sessionId: string) => Promise<void>

  enqueuePendingInteraction: (interaction: PendingInteraction) => void
  completePendingInteraction: (requestId: string) => void
  discardPendingInteraction: (requestId: string) => void

  enqueueMessage: (
    sessionId: string,
    text: string,
    attachments?: readonly UserAttachment[],
  ) => string
  updateQueuedMessage: (sessionId: string, messageId: string, text: string) => void
  removeQueuedMessage: (sessionId: string, messageId: string) => void
  moveQueuedMessage: (sessionId: string, messageId: string, direction: -1 | 1) => void
  shiftQueuedMessage: (sessionId: string) => QueuedUserMessage | undefined
  /**
   * Single-owner queue drain: sends the oldest queued message for a session
   * once that session is idle, then re-schedules itself when the turn ends.
   * Works for background sessions too, and is reentrant-safe across any
   * number of mounted hooks.
   */
  drainMessageQueue: (sessionId: string) => void
  /**
   * Merge a session's persisted history ahead of whatever live messages
   * already accumulated (in view or in its background slice). No-ops for
   * sessions that were already hydrated.
   */
  hydrateSessionHistory: (sessionId: string, history: Message[]) => void
}

function createNewSession(sessionId: string, overrides?: Partial<SessionInfo>): SessionInfo {
  return {
    id: sessionId,
    workDir: '',
    createdAt: Date.now(),
    updatedAt: Date.now(),
    thinkingLevel: DEFAULT_THINKING_EFFORT,
    permission: 'manual',
    contextTokens: 0,
    maxContextTokens: 128000,
    usage: undefined,
    isStreaming: false,
    ...overrides,
  }
}

/**
 * Sessions with a queued send currently in flight. Lives outside the store
 * state: it guards against reentrant drains within the same tick, so it must
 * not wait for a React commit (or a second hook instance) to take effect.
 */
const sessionSendInFlight = new Set<string>()
const forgottenSessions = new Set<string>()

/** True when composer send or queue drain already owns this session's outbound turn. */
export function tryBeginSessionSend(sessionId: string): boolean {
  if (sessionSendInFlight.has(sessionId)) return false
  sessionSendInFlight.add(sessionId)
  return true
}

export function endSessionSend(sessionId: string): void {
  sessionSendInFlight.delete(sessionId)
}

/**
 * After the user hits stop, queued follow-ups must stay parked until they
 * enqueue or send again. Otherwise `turn.ended` (cancelled) looks idle and
 * the drain immediately starts the next turn.
 */
const pausedQueueSessions = new Set<string>()

export function pauseQueuedDrain(sessionId: string): void {
  pausedQueueSessions.add(sessionId)
}

export function resumeQueuedDrain(sessionId: string): void {
  pausedQueueSessions.delete(sessionId)
}

export function isQueueDrainPaused(sessionId: string): boolean {
  return pausedQueueSessions.has(sessionId)
}

const lastTurnEndReasons = new Map<string, TurnEndedEvent['reason']>()

export function lastTurnEndReason(sessionId: string): TurnEndedEvent['reason'] | undefined {
  return lastTurnEndReasons.get(sessionId)
}

/**
 * Single-flight latch for `startSessionWithMessage`. Module-level (like
 * `sessionSendInFlight`) so it takes effect synchronously, before any React
 * commit or IPC await can interleave a second call.
 */
let startSessionInFlight = false

const initialPermissionPreference = getStoredPermissionPreference()

export const useSessionStore = create<SessionStore>((set, get) => ({
  currentSessionId: null,
  sessions: [],
  noProjectWorkDir: null,
  messages: [],
  isStreaming: false,
  streamStatus: null,
  stepBaseline: null,
  bg: {},

  model: '',
  thinkingLevel: DEFAULT_THINKING_EFFORT,
  permissionPreference: initialPermissionPreference,
  permission: initialPermissionPreference,
  contextTokens: 0,
  maxContextTokens: 128000,
  usage: undefined,

  pendingInteractions: [],
  messageQueue: {},
  hydratedSessions: {},
  pendingComposerCommands: {},

  setSessions: (sessions) => {
    set({ sessions: sessions.filter((session) => !forgottenSessions.has(session.id)) })
  },

  setNoProjectWorkDir: (workDir) => set({ noProjectWorkDir: workDir }),

  removeDeletedSession: (deletedId, remaining) => {
    pausedQueueSessions.delete(deletedId)
    sessionSendInFlight.delete(deletedId)
    lastTurnEndReasons.delete(deletedId)
    forgottenSessions.add(deletedId)
    const listed = remaining.filter((session) => session.id !== deletedId)
    set((state) => {
      const bg = { ...state.bg }
      const messageQueue = { ...state.messageQueue }
      const hydratedSessions = { ...state.hydratedSessions }
      const pendingInteractions = state.pendingInteractions.filter(
        (interaction) => interaction.payload.sessionId !== deletedId,
      )
      delete bg[deletedId]
      delete messageQueue[deletedId]
      delete hydratedSessions[deletedId]

      if (state.currentSessionId !== deletedId) {
        return { sessions: listed, bg, messageQueue, hydratedSessions, pendingInteractions }
      }

      const next = listed[0]
      if (!next) {
        return {
          sessions: listed,
          bg,
          messageQueue,
          hydratedSessions,
          pendingInteractions,
          currentSessionId: null,
          messages: [],
          isStreaming: false,
          streamStatus: null,
          stepBaseline: null,
          model: '',
          permission: state.permissionPreference,
          contextTokens: 0,
          maxContextTokens: 128000,
          usage: undefined,
        }
      }

      const restored = bg[next.id]
      delete bg[next.id]
      return {
        sessions: listed,
        bg,
        messageQueue,
        hydratedSessions,
        pendingInteractions,
        currentSessionId: next.id,
        messages: restored?.messages ?? [],
        isStreaming: restored?.isStreaming ?? false,
        streamStatus: restored?.streamStatus ?? null,
        stepBaseline: restored?.stepBaseline ?? null,
        model: next.model ?? '',
        permission: next.permission,
        contextTokens: next.contextTokens,
        maxContextTokens: next.maxContextTokens,
        usage: next.usage,
      }
    })
    // The deleted session's background tasks and subagents die with it;
    // drop their records so the panels don't keep showing zombies. Its
    // unsent composer draft goes too — otherwise it would linger in memory
    // for the rest of the renderer's lifetime.
    useTaskStore.getState().removeBySession(deletedId)
    useSubagentStore.getState().removeBySession(deletedId)
    useGoalStore.getState().removeBySession(deletedId)
    useArtifactsStore.getState().removeBySession(deletedId)
    useInboxStore.getState().removeBySession(deletedId)
    forgetPendingArtifactReports(deletedId)
    clearComposerDraft(deletedId)
  },

  selectSession: (id) => {
    const state = get()
    if (id === state.currentSessionId) return
    const session = state.sessions.find((s) => s.id === id)
    if (!session) return

    // Park the session we're leaving so its in-flight stream keeps accumulating
    // (its events route into `bg`) and is restored intact when we come back.
    const rawBg = { ...state.bg }
    if (state.currentSessionId) {
      rawBg[state.currentSessionId] = {
        messages: state.messages,
        isStreaming: state.isStreaming,
        streamStatus: state.streamStatus,
        stepBaseline: state.stepBaseline ?? undefined,
        unread: false,
        parkedAt: Date.now(),
      }
    }
    const restored = rawBg[id]
    delete rawBg[id]
    const { bg, hydratedSessions } = evictIdleBackgroundSlices(rawBg, state.hydratedSessions)

    set({
      bg,
      hydratedSessions,
      currentSessionId: id,
      messages: restored?.messages ?? [],
      isStreaming: restored?.isStreaming ?? false,
      streamStatus: restored?.streamStatus ?? null,
      stepBaseline: restored?.stepBaseline ?? null,
      model: session.model ?? '',
      thinkingLevel: get().thinkingLevel,
      permission: session.permission,
      contextTokens: session.contextTokens,
      maxContextTokens: session.maxContextTokens,
      usage: session.usage,
    })
  },

  clearCurrentSession: () => {
    const state = get()
    if (state.currentSessionId === null) return
    // Park the session we're leaving so its in-flight stream keeps
    // accumulating and is restored intact when the user comes back.
    const rawBg = { ...state.bg }
    rawBg[state.currentSessionId] = {
      messages: state.messages,
      isStreaming: state.isStreaming,
      streamStatus: state.streamStatus,
      stepBaseline: state.stepBaseline ?? undefined,
      unread: false,
      parkedAt: Date.now(),
    }
    const { bg, hydratedSessions } = evictIdleBackgroundSlices(rawBg, state.hydratedSessions)
    set({
      bg,
      hydratedSessions,
      currentSessionId: null,
      messages: [],
      isStreaming: false,
      streamStatus: null,
      stepBaseline: null,
      model: '',
      permission: state.permissionPreference,
      contextTokens: 0,
      maxContextTokens: 128000,
      usage: undefined,
    })
  },

  createSession: async (requestedWorkDir, options) => {
    try {
      const noProject = options?.noProject === true
      let workDir = requestedWorkDir?.trim()
      if (!noProject && !workDir) {
        const current = get().sessions.find((session) => session.id === get().currentSessionId)
        workDir = await window.lmcodeAPI.selectWorkDirectory(current?.workDir)
      }
      if (!noProject && !workDir) return

      const state = get()
      // A fresh session inherits the model of whatever session was current,
      // which is '' on the welcome screen. Fall back to the configured
      // default model, then to any configured model, so a new conversation
      // never starts without a model and fails its first turn.
      const config = useConfigStore.getState().config
      const fallbackModel = config
        ? config.defaultModel?.trim() || buildModelEntries(config)[0]?.id || ''
        : ''
      const model = state.model.trim() || fallbackModel
      const permission = state.permissionPreference
      const summary = await window.lmcodeAPI.createSession({
        // The main process resolves the no-project sentinel directory itself;
        // the renderer never supplies a path for it.
        workDir: noProject ? undefined : workDir,
        noProject: noProject || undefined,
        model: model || undefined,
        thinking: state.thinkingLevel,
        permission,
      })
      get().adoptSession(summary)
    } catch (err) {
      console.error('Failed to create session:', err)
      throw err
    }
  },

  startSessionWithMessage: async (target, text, attachments = []) => {
    // Store-level single-flight: the welcome screen also guards with its own
    // `starting` state, but a future caller without it must not be able to
    // race creation into two sessions.
    if (startSessionInFlight) {
      console.warn('startSessionWithMessage already in flight; ignoring concurrent call')
      return
    }
    startSessionInFlight = true
    try {
      if (target.kind === 'no-project') {
        await get().createSession(undefined, { noProject: true })
      } else {
        await get().createSession(target.workDir)
      }
      const sessionId = get().currentSessionId
      if (sessionId === null) throw new Error('无法创建会话')
      const normalized = text.trim()
      if (!normalized && attachments.length === 0) return
      // The message rides the normal send pipeline: enqueueing triggers the
      // store-level queue drain, which ships it as soon as the (idle) session
      // is ready — creation always settles before anything is sent.
      get().enqueueMessage(sessionId, normalized, attachments)
    } finally {
      startSessionInFlight = false
    }
  },

  startSessionWithCommand: async (target, command) => {
    // Same single-flight latch as startSessionWithMessage: two welcome-screen
    // paths must never race creation into two sessions.
    if (startSessionInFlight) {
      console.warn('startSessionWithCommand already in flight; ignoring concurrent call')
      return
    }
    startSessionInFlight = true
    try {
      if (target.kind === 'no-project') {
        await get().createSession(undefined, { noProject: true })
      } else {
        await get().createSession(target.workDir)
      }
      const sessionId = get().currentSessionId
      if (sessionId === null) throw new Error('无法创建会话')
      get().queueComposerCommand(sessionId, command)
    } finally {
      startSessionInFlight = false
    }
  },

  queueComposerCommand: (sessionId, command) => {
    set((state) => ({
      pendingComposerCommands: { ...state.pendingComposerCommands, [sessionId]: command },
    }))
  },

  takeComposerCommand: (sessionId) => {
    const command = get().pendingComposerCommands[sessionId]
    if (!command) return null
    set((state) => {
      const pendingComposerCommands = { ...state.pendingComposerCommands }
      delete pendingComposerCommands[sessionId]
      return { pendingComposerCommands }
    })
    return command
  },

  adoptSession: (summary, options) => {
    forgottenSessions.delete(summary.id)
    const state = get()
    const hydrated = options?.hydrated ?? true
    const newSession = createNewSession(summary.id, {
      title: summary.title,
      workDir: summary.workDir,
      createdAt: summary.createdAt,
      updatedAt: summary.updatedAt,
      model: state.model,
      thinkingLevel: state.thinkingLevel,
      permission: state.permissionPreference,
    })
    set((current) => {
      const rawBg = { ...current.bg }
      if (current.currentSessionId && current.currentSessionId !== summary.id) {
        rawBg[current.currentSessionId] = {
          messages: current.messages,
          isStreaming: current.isStreaming,
          streamStatus: current.streamStatus,
          stepBaseline: current.stepBaseline ?? undefined,
          unread: false,
          parkedAt: Date.now(),
        }
      }
      delete rawBg[summary.id]
      const rawHydrated = { ...current.hydratedSessions }
      if (hydrated) {
        // A freshly created session has no on-disk history to backfill;
        // marking it hydrated keeps the backfill from duplicating its
        // first turn once that turn is persisted.
        rawHydrated[summary.id] = true
      } else {
        // Forked sessions (e.g. git worktree handoff) carry copied history on
        // disk and must trigger history hydration when activated.
        delete rawHydrated[summary.id]
      }
      const { bg, hydratedSessions } = evictIdleBackgroundSlices(rawBg, rawHydrated)
      return {
        bg,
        sessions: [
          newSession,
          ...current.sessions.filter((session) => session.id !== summary.id),
        ],
        hydratedSessions,
        currentSessionId: summary.id,
        messages: [],
        isStreaming: false,
        streamStatus: null,
        stepBaseline: null,
        model: newSession.model ?? '',
        permission: newSession.permission,
        contextTokens: newSession.contextTokens,
        maxContextTokens: newSession.maxContextTokens,
        usage: newSession.usage,
      }
    })
  },

  addMessage: (msg) => set((state) => ({ messages: [...state.messages, msg] })),

  addMessageToSession: (sessionId, msg, options) =>
    set((state) => {
      if (state.sessions.some((session) => session.id === sessionId)) {
        forgottenSessions.delete(sessionId)
      }
      if (forgottenSessions.has(sessionId)) return state
      if (state.currentSessionId === sessionId) {
        return { messages: [...state.messages, msg] }
      }
      const previous = state.bg[sessionId] ?? EMPTY_BACKGROUND_SLICE
      return {
        bg: {
          ...state.bg,
          [sessionId]: {
            ...previous,
            messages: [...previous.messages, msg],
            unread: options?.markUnread ?? true,
          },
        },
      }
    }),

  setMessages: (msgs) => set({ messages: msgs }),

  setMessagesForSession: (sessionId, msgs) =>
    set((state) => {
      if (state.sessions.some((session) => session.id === sessionId)) {
        forgottenSessions.delete(sessionId)
      }
      if (forgottenSessions.has(sessionId)) return state
      if (state.currentSessionId === sessionId) return { messages: msgs }
      const previous = state.bg[sessionId] ?? EMPTY_BACKGROUND_SLICE
      return {
        bg: {
          ...state.bg,
          [sessionId]: {
            ...previous,
            messages: msgs,
            unread: true,
          },
        },
      }
    }),

  updateLastAssistantMessage: (updates) =>
    set((state) => ({
      messages: patchLastAssistant(state.messages, (m) => ({ ...m, ...updates })),
    })),

  appendToLastMessage: (text) =>
    set((state) => ({
      messages: patchLastAssistant(state.messages, (m) => ({ ...m, content: m.content + text })),
    })),

  setSessionStreaming: (sessionId, val) =>
    set((state) => {
      if (forgottenSessions.has(sessionId)) return state
      if (state.currentSessionId === sessionId) {
        return {
          isStreaming: val,
          ...(!val ? { streamStatus: null } : {}),
        }
      }
      const previous = state.bg[sessionId] ?? EMPTY_BACKGROUND_SLICE
      return {
        bg: {
          ...state.bg,
          [sessionId]: {
            ...previous,
            isStreaming: val,
            ...(!val ? { streamStatus: null } : {}),
          },
        },
      }
    }),

  updateSessionStatus: (status, targetSessionId) =>
    set((state) => {
      const resolvedId = targetSessionId ?? state.currentSessionId
      const isCurrent = targetSessionId === undefined || targetSessionId === state.currentSessionId
      return {
        ...(isCurrent ? status : {}),
        sessions: state.sessions.map((s) =>
          s.id === resolvedId ? { ...s, ...status } : s,
        ),
      }
    }),

  handleEvent: (sessionId, event) => {
    // Sub-agents emit into the same session stream under their own agentId
    // ('main' is the primary agent). Drop their transcript-class traffic so
    // it can't pollute the parent's message flow; session-level events still
    // pass through, and events without an agentId (older main processes) are
    // treated as main for backward compatibility.
    if (
      event.agentId !== undefined &&
      event.agentId !== 'main' &&
      TRANSCRIPT_EVENT_TYPES.has(event.type)
    ) {
      return
    }

    if (event.type === 'turn.ended') {
      const ended = event as TurnEndedEvent
      lastTurnEndReasons.set(sessionId, ended.reason)
      if (ended.reason === 'cancelled') pausedQueueSessions.add(sessionId)
    }

    // ── Session-scoped status/meta: update the sessions list (and the active
    // scalars when it's the in-view session), regardless of which tab is open.
    if (event.type === 'agent.status.updated') {
      const ev = event as AgentStatusUpdatedEvent
      const patch: Partial<SessionInfo> = {}
      if (ev.model !== undefined) patch.model = ev.model
      if (ev.contextTokens !== undefined) patch.contextTokens = ev.contextTokens
      if (ev.maxContextTokens !== undefined) patch.maxContextTokens = ev.maxContextTokens
      if (ev.usage !== undefined) patch.usage = summarizeUsage(ev.usage)
      if (ev.permission !== undefined) patch.permission = ev.permission
      set((s) => {
        const idx = s.sessions.findIndex((sess) => sess.id === sessionId)
        let nextSessions = s.sessions
        if (idx >= 0) {
          const prev = s.sessions[idx]!
          const changed =
            (patch.model !== undefined && patch.model !== prev.model) ||
            (patch.contextTokens !== undefined && patch.contextTokens !== prev.contextTokens) ||
            (patch.maxContextTokens !== undefined &&
              patch.maxContextTokens !== prev.maxContextTokens) ||
            (patch.permission !== undefined && patch.permission !== prev.permission) ||
            (patch.usage !== undefined &&
              (patch.usage.inputTokens !== prev.usage?.inputTokens ||
                patch.usage.outputTokens !== prev.usage?.outputTokens ||
                patch.usage.cacheReadTokens !== prev.usage?.cacheReadTokens ||
                patch.usage.cacheWriteTokens !== prev.usage?.cacheWriteTokens))
          if (changed) {
            nextSessions = s.sessions.slice()
            nextSessions[idx] = { ...prev, ...patch }
          }
        }
        if (nextSessions === s.sessions && s.currentSessionId !== sessionId) {
          return s
        }
        return {
          sessions: nextSessions,
          ...(s.currentSessionId === sessionId ? patch : {}),
        }
      })
      return
    }

    if (event.type === 'session.meta.updated') {
      const ev = event as SessionMetaUpdatedEvent
      if (ev.title) {
        set((s) => ({
          sessions: s.sessions.map((sess) =>
            sess.id === sessionId ? { ...sess, title: ev.title } : sess,
          ),
        }))
      }
      return
    }

    // Activity (sidebar ordering) and transcript reduce used to be two `set`
    // calls on turn start/end, and unhandled session-level events (compaction,
    // MCP status, background-task ticks) still published an identical slice.
    // One reducer keeps React from double-rendering and lets the queue drain
    // skip no-op publications.
    const isTurnBoundary = event.type === 'turn.started' || event.type === 'turn.ended'
    const listedStreaming = event.type === 'turn.started'

    set((state) => {
      const sessions = isTurnBoundary
        ? state.sessions.map((session) =>
            session.id === sessionId
              ? { ...session, updatedAt: Date.now(), isStreaming: listedStreaming }
              : session,
          )
        : state.sessions

      if (sessionId === state.currentSessionId) {
        const next = reduceMessageEvent(
          {
            messages: state.messages,
            isStreaming: state.isStreaming,
            streamStatus: state.streamStatus,
            stepBaseline: state.stepBaseline ?? undefined,
          },
          event,
        )
        if (
          !isTurnBoundary &&
          next.messages === state.messages &&
          next.isStreaming === state.isStreaming &&
          next.streamStatus === state.streamStatus &&
          (next.stepBaseline ?? null) === state.stepBaseline
        ) {
          return state
        }
        return {
          sessions,
          messages: next.messages,
          isStreaming: next.isStreaming,
          streamStatus: next.streamStatus,
          stepBaseline: next.stepBaseline ?? null,
        }
      }

      const listed = state.sessions.some((session) => session.id === sessionId)
      // Deleted ids stay dropped. Unknown ids (cron resume before the session
      // list hydrates) park in the background slice instead of vanishing.
      if (!listed && forgottenSessions.has(sessionId)) {
        return isTurnBoundary ? { sessions } : state
      }
      const prev = state.bg[sessionId] ?? EMPTY_BACKGROUND_SLICE
      const next = reduceMessageEvent(prev, event)
      if (next === prev) {
        return isTurnBoundary ? { sessions } : state
      }
      const rawBg: Record<string, BackgroundSessionSlice> = {
        ...state.bg,
        [sessionId]: { ...next, unread: true, parkedAt: Date.now() },
      }
      const { bg, hydratedSessions } = evictIdleBackgroundSlices(rawBg, state.hydratedSessions)
      return {
        sessions,
        bg,
        hydratedSessions,
      }
    })
  },

  clearMessages: () => set({ messages: [], stepBaseline: null }),

  isSessionStreaming: (id) => {
    const s = get()
    if (id === s.currentSessionId) return s.isStreaming
    return s.bg[id]?.isStreaming ?? false
  },

  setThinkingPreference: async (level) => {
    const sessionId = get().currentSessionId
    if (sessionId !== null) await window.lmcodeAPI.setThinking(sessionId, level)

    setStoredThinking(level)
    set((state) => ({
      thinkingLevel: level,
      sessions: state.sessions.map((session) =>
        session.id === sessionId ? { ...session, thinkingLevel: level } : session,
      ),
    }))
  },

  applyThinkingPreference: async (sessionId) => {
    await window.lmcodeAPI.setThinking(sessionId, get().thinkingLevel)
  },

  hydrateThinkingPreference: () => {
    set({ thinkingLevel: getStoredThinking() })
  },

  setPermissionPreference: async (permission) => {
    const sessionId = get().currentSessionId
    if (sessionId !== null) await window.lmcodeAPI.setPermission(sessionId, permission)

    setStoredPermissionPreference(permission)
    set((state) => ({
      permissionPreference: permission,
      ...(state.currentSessionId === sessionId ? { permission } : {}),
      sessions: state.sessions.map((session) =>
        session.id === sessionId ? { ...session, permission } : session,
      ),
    }))
  },

  applyPermissionPreference: async (sessionId) => {
    const permission = get().permissionPreference
    await window.lmcodeAPI.setPermission(sessionId, permission)
    set((state) => ({
      ...(state.currentSessionId === sessionId ? { permission } : {}),
      sessions: state.sessions.map((session) =>
        session.id === sessionId ? { ...session, permission } : session,
      ),
    }))
  },

  enqueuePendingInteraction: (interaction) =>
    set((state) => {
      if (
        state.pendingInteractions.some(
          (pending) => pending.payload.requestId === interaction.payload.requestId,
        )
      ) {
        return state
      }
      return { pendingInteractions: [...state.pendingInteractions, interaction] }
    }),

  completePendingInteraction: (requestId) =>
    set((state) => ({
      pendingInteractions: state.pendingInteractions.filter(
        (interaction) => interaction.payload.requestId !== requestId,
      ),
    })),

  discardPendingInteraction: (requestId) =>
    set((state) => ({
      pendingInteractions: state.pendingInteractions.filter(
        (interaction) => interaction.payload.requestId !== requestId,
      ),
    })),

  enqueueMessage: (sessionId, text, attachments = []) => {
    if (forgottenSessions.has(sessionId)) return ''
    pausedQueueSessions.delete(sessionId)
    queuedMessageCounter += 1
    const id = `queued_${Date.now()}_${queuedMessageCounter}`
    const message: QueuedUserMessage = {
      id,
      text,
      attachments: [...attachments],
      createdAt: Date.now(),
    }
    set((state) => ({
      messageQueue: {
        ...state.messageQueue,
        [sessionId]: [...(state.messageQueue[sessionId] ?? []), message],
      },
    }))
    return id
  },

  updateQueuedMessage: (sessionId, messageId, text) =>
    set((state) => ({
      messageQueue: {
        ...state.messageQueue,
        [sessionId]: (state.messageQueue[sessionId] ?? []).map((message) =>
          message.id === messageId ? { ...message, text } : message,
        ),
      },
    })),

  removeQueuedMessage: (sessionId, messageId) =>
    set((state) => ({
      messageQueue: {
        ...state.messageQueue,
        [sessionId]: (state.messageQueue[sessionId] ?? []).filter(
          (message) => message.id !== messageId,
        ),
      },
    })),

  moveQueuedMessage: (sessionId, messageId, direction) =>
    set((state) => {
      const queue = [...(state.messageQueue[sessionId] ?? [])]
      const index = queue.findIndex((message) => message.id === messageId)
      const target = index + direction
      if (index < 0 || target < 0 || target >= queue.length) return state
      const current = queue[index]
      const adjacent = queue[target]
      if (!current || !adjacent) return state
      queue[index] = adjacent
      queue[target] = current
      return { messageQueue: { ...state.messageQueue, [sessionId]: queue } }
    }),

  shiftQueuedMessage: (sessionId) => {
    const queue = get().messageQueue[sessionId] ?? []
    const message = queue[0]
    if (!message) return undefined
    set((state) => ({
      messageQueue: {
        ...state.messageQueue,
        [sessionId]: (state.messageQueue[sessionId] ?? []).slice(1),
      },
    }))
    return message
  },

  drainMessageQueue: (sessionId) => {
    const state = get()
    if (pausedQueueSessions.has(sessionId)) return
    if (!state.sessions.some((session) => session.id === sessionId)) return
    if (state.isSessionStreaming(sessionId)) return
    if ((state.messageQueue[sessionId]?.length ?? 0) === 0) return
    if (!tryBeginSessionSend(sessionId)) return

    // Skip entries that carry no content at all.
    let next = get().shiftQueuedMessage(sessionId)
    while (next && !next.text.trim() && next.attachments.length === 0) {
      next = get().shiftQueuedMessage(sessionId)
    }
    if (!next) {
      endSessionSend(sessionId)
      return
    }
    void deliverQueuedMessage(sessionId, next.text, next.attachments).finally(() => {
      endSessionSend(sessionId)
      // The turn this send kicked off ends later (turn.ended flips
      // isStreaming, which re-triggers the drain via the subscription
      // below). Kick once more here in case it ended before we unparked.
      scheduleQueueDrain()
    })
  },

  hydrateSessionHistory: (sessionId, history) =>
    set((state) => {
      // A backfill for a session deleted while getSessionHistory was in
      // flight must not resurrect a ghost background slice or re-mark it
      // hydrated — removeDeletedSession just cleaned both up. Same guard as
      // the streaming-event path in handleEvent.
      if (!state.sessions.some((session) => session.id === sessionId)) return state
      if (state.hydratedSessions[sessionId]) return state
      const hydratedSessions = { ...state.hydratedSessions, [sessionId]: true }
      if (history.length === 0) return { hydratedSessions }
      // Prepend history, dropping any suffix that already landed live (the
      // prompt may have persisted before getSessionHistory resolved).
      if (state.currentSessionId === sessionId) {
        return {
          hydratedSessions,
          messages: mergeHydratedHistory(history, state.messages),
        }
      }
      const previous = state.bg[sessionId] ?? EMPTY_BACKGROUND_SLICE
      return {
        hydratedSessions,
        bg: {
          ...state.bg,
          [sessionId]: {
            ...previous,
            messages: mergeHydratedHistory(history, previous.messages),
          },
        },
      }
    }),
}))

/** Send one queued message through the same pipeline the composer uses. */
async function deliverQueuedMessage(
  sessionId: string,
  text: string,
  attachments: readonly UserAttachment[],
): Promise<void> {
  const store = useSessionStore.getState()
  store.addMessageToSession(
    sessionId,
    {
      id: nextMsgId(),
      role: 'user',
      content: text,
      attachments: attachments.map(toDisplayAttachment),
      timestamp: Date.now(),
    },
    // The user sent this message themselves — a background session must not
    // raise its unread badge for it. The assistant's reply (via handleEvent)
    // still marks the session unread.
    { markUnread: false },
  )
  store.setSessionStreaming(sessionId, true)
  try {
    await window.lmcodeAPI.sendMessage(
      sessionId,
      createDesktopPromptRequest(text, attachments),
    )
  } catch (err) {
    console.error('Failed to send queued message:', err)
    const message = err instanceof Error ? err.message : String(err)
    const current = useSessionStore.getState()
    current.addMessageToSession(sessionId, {
      id: nextMsgId(),
      role: 'system',
      variant: 'error',
      content: `发送失败：${message}`,
      timestamp: Date.now(),
    })
    current.setSessionStreaming(sessionId, false)
  }
}

/**
 * Re-evaluate every session's queue on the next microtask. Deferred so the
 * store subscription never runs drains reentrantly inside a `set`.
 */
function scheduleQueueDrain(): void {
  queueMicrotask(() => {
    const state = useSessionStore.getState()
    for (const sessionId of Object.keys(state.messageQueue)) {
      if ((state.messageQueue[sessionId]?.length ?? 0) > 0) {
        state.drainMessageQueue(sessionId)
      }
    }
  })
}

/**
 * Drain only cares about queue occupancy, listed sessions, and whether a
 * session is busy. Streaming text deltas used to fire this on every batch
 * (one store publication → one microtask that walked every queue).
 */
function queueDrainSignature(state: SessionStore): string {
  const queued: string[] = []
  for (const [sessionId, queue] of Object.entries(state.messageQueue)) {
    const length = queue?.length ?? 0
    if (length > 0) queued.push(`${sessionId}:${length}`)
  }
  queued.sort()
  const streaming: string[] = []
  if (state.currentSessionId && state.isStreaming) streaming.push(state.currentSessionId)
  for (const [sessionId, slice] of Object.entries(state.bg)) {
    if (slice.isStreaming) streaming.push(sessionId)
  }
  streaming.sort()
  const listed = state.sessions.map((session) => session.id).join(',')
  return `${listed}|${queued.join(',')}|${streaming.join(',')}`
}

let lastQueueDrainSignature = queueDrainSignature(useSessionStore.getState())

// The queue drain has exactly one owner — the store itself. Enqueue, turn.ended
// flipping a session idle, cancel, and deletion still change the signature and
// give every session's queue a chance to advance, in view or in the background.
useSessionStore.subscribe((state) => {
  const next = queueDrainSignature(state)
  if (next === lastQueueDrainSignature) return
  lastQueueDrainSignature = next
  scheduleQueueDrain()
})
