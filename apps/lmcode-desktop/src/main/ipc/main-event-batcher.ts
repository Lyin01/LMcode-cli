import type {
  AssistantDeltaEvent,
  Event,
  ThinkingDeltaEvent,
  ToolCallDeltaEvent,
} from '@lmcode-cli/lmcode-sdk'

/**
 * Main-process IPC delta coalescer.
 *
 * Streaming turns emit one `assistant.delta` / `thinking.delta` / `tool.call.delta`
 * per provider chunk. Coalescing adjacent main-agent deltas over one frame window
 * before calling `webContents.send('lmcode:sessionEvent', ...)` cuts cross-process
 * structured-clone IPC traffic by an order of magnitude while preserving strict
 * ordering around every non-delta event.
 */
const DEFAULT_BATCH_WINDOW_MS = 16

type TextDeltaEvent = Event & (AssistantDeltaEvent | ThinkingDeltaEvent)
type BatchableEvent = TextDeltaEvent | (Event & ToolCallDeltaEvent)
type BatchField = 'delta' | 'argumentsPart'

interface PendingSegment {
  readonly key: string
  readonly sessionId: string
  readonly field: BatchField
  event: BatchableEvent
  readonly chunks: string[]
}

export interface MainEventBatcherOptions {
  readonly windowMs?: number
}

export interface MainEventBatcher {
  push: (sessionId: string, event: Event) => void
  /** Synchronously flush every pending segment in arrival order. */
  flush: () => number
  /** Synchronously flush pending segments belonging to `sessionId` (or all preceding). */
  flushSession: (sessionId: string) => number
  /** Cancel any scheduled timer and ignore subsequent events. */
  dispose: () => void
}

function identityPart(value: string | number | null | undefined): string {
  if (value === undefined) return 'undefined'
  if (value === null) return 'null'
  return `${typeof value}:${value}`
}

function segmentKey(sessionId: string, event: BatchableEvent): string {
  const parts = [identityPart(sessionId), event.type, 'main', identityPart(event.turnId)]
  if (event.type === 'tool.call.delta') parts.push(identityPart(event.toolCallId))
  return parts.join('\u0000')
}

function isMainAgent(event: Event): boolean {
  const agentId = event.agentId as string | null | undefined
  return agentId === undefined || agentId === 'main'
}

function isBatchable(event: Event): event is BatchableEvent {
  if (!isMainAgent(event)) return false
  if (event.type === 'assistant.delta' || event.type === 'thinking.delta') {
    return typeof (event as TextDeltaEvent).delta === 'string'
  }
  if (event.type === 'tool.call.delta') {
    return typeof (event as ToolCallDeltaEvent).argumentsPart === 'string'
  }
  return false
}

function chunkOf(event: BatchableEvent): string {
  if (event.type === 'tool.call.delta') return event.argumentsPart ?? ''
  return event.delta
}

function fieldOf(event: BatchableEvent): BatchField {
  return event.type === 'tool.call.delta' ? 'argumentsPart' : 'delta'
}

export function createMainEventBatcher(
  dispatch: (sessionId: string, event: Event) => void,
  options: MainEventBatcherOptions = {},
): MainEventBatcher {
  const windowMs = options.windowMs ?? DEFAULT_BATCH_WINDOW_MS
  const pending: PendingSegment[] = []
  let timer: NodeJS.Timeout | undefined
  let disposed = false

  const clearScheduled = (): void => {
    if (timer === undefined) return
    clearTimeout(timer)
    timer = undefined
  }

  const flushPending = (): number => {
    if (pending.length === 0) return 0
    const segments = pending.splice(0, pending.length)
    for (const segment of segments) {
      dispatch(segment.sessionId, {
        ...segment.event,
        [segment.field]: segment.chunks.join(''),
      } as BatchableEvent)
    }
    return segments.length
  }

  const flush = (): number => {
    clearScheduled()
    return flushPending()
  }

  const flushSession = (sessionId: string): number => {
    if (!pending.some((segment) => segment.sessionId === sessionId)) return 0
    return flush()
  }

  const scheduleFlush = (): void => {
    if (timer !== undefined) return
    const nextTimer = setTimeout(() => {
      if (timer === nextTimer) timer = undefined
      flushPending()
    }, windowMs)
    nextTimer.unref?.()
    timer = nextTimer
  }

  const push = (sessionId: string, event: Event): void => {
    if (disposed) return
    if (!isBatchable(event)) {
      flush()
      dispatch(sessionId, event)
      return
    }

    const key = segmentKey(sessionId, event)
    const current = pending.at(-1)
    const chunk = chunkOf(event)
    if (current?.key === key) {
      current.event = { ...event }
      current.chunks.push(chunk)
    } else {
      pending.push({
        key,
        sessionId,
        field: fieldOf(event),
        event: { ...event },
        chunks: [chunk],
      })
    }
    scheduleFlush()
  }

  const dispose = (): void => {
    if (disposed) return
    disposed = true
    clearScheduled()
    pending.length = 0
  }

  return {
    push,
    flush,
    flushSession,
    dispose,
  }
}
