import { parseTextAttachmentPart } from '../../shared/file-types'
import type { Message, TimelineSegment, ToolCallInfo, UserAttachment, WorkEntry } from '@/types'
import { projectToolResult } from './tool-result'

interface AssistantTurnAccumulator {
  readonly id: string
  readonly toolCalls: ToolCallInfo[]
  readonly thinkingParts: string[]
  readonly segments: TimelineSegment[]
  workCounter: number
  textCounter: number
}

function appendTurnThinking(acc: AssistantTurnAccumulator, thinking: string): void {
  if (!thinking.trim()) return
  acc.thinkingParts.push(thinking)
  const entry: WorkEntry = {
    kind: 'thinking',
    id: `${acc.id}_w${acc.workCounter++}`,
    text: thinking,
    state: 'complete',
  }
  const last = acc.segments.at(-1)
  if (last?.kind === 'work') {
    acc.segments[acc.segments.length - 1] = {
      ...last,
      entries: [...last.entries, entry],
    }
  } else {
    acc.segments.push({
      kind: 'work',
      id: `${acc.id}_seg${acc.segments.length}`,
      entries: [entry],
    })
  }
}

function appendTurnTools(acc: AssistantTurnAccumulator, calls: readonly ToolCallInfo[]): void {
  if (calls.length === 0) return
  acc.toolCalls.push(...calls)
  const entries: WorkEntry[] = calls.map((call) => ({
    kind: 'tool',
    toolCallId: call.id,
  }))
  const last = acc.segments.at(-1)
  if (last?.kind === 'work') {
    acc.segments[acc.segments.length - 1] = {
      ...last,
      entries: [...last.entries, ...entries],
    }
  } else {
    acc.segments.push({
      kind: 'work',
      id: `${acc.id}_seg${acc.segments.length}`,
      entries,
    })
  }
}

function appendTurnText(acc: AssistantTurnAccumulator, text: string): void {
  if (!text.trim() && acc.segments.length > 0) return
  if (!text) return
  const last = acc.segments.at(-1)
  if (last?.kind === 'text') {
    acc.segments[acc.segments.length - 1] = {
      ...last,
      text: last.text + text,
    }
  } else {
    acc.segments.push({
      kind: 'text',
      id: `${acc.id}_t${acc.textCounter++}`,
      text,
    })
  }
}

function finalizeAssistantTurn(acc: AssistantTurnAccumulator): Message | null {
  const textSegments = acc.segments.filter(
    (segment): segment is Extract<TimelineSegment, { readonly kind: 'text' }> =>
      segment.kind === 'text',
  )
  const content = textSegments.map((segment) => segment.text).join('\n\n')
  const thinking = acc.thinkingParts.join('\n\n')
  if (!content.trim() && !thinking.trim() && acc.toolCalls.length === 0) {
    return null
  }
  return {
    id: acc.id,
    role: 'assistant',
    content,
    timestamp: 0,
    ...(thinking.trim() ? { thinking, thinkingState: 'complete' as const } : {}),
    ...(acc.toolCalls.length > 0 ? { toolCalls: acc.toolCalls } : {}),
    segments: acc.segments,
  }
}

/**
 * Map the SDK's persisted conversation history (`session.getContext().history`,
 * an array of liumir `Message` objects) into the renderer's `Message[]` used
 * for display. Multi-step assistant + tool turns between real user prompts are
 * grouped into one chronological timeline so restored history matches live
 * streaming.
 */
export function historyToMessages(history: unknown[]): Message[] {
  const out: Message[] = []
  let counter = 0
  const nextId = () => `hist_${counter++}`
  let activeTurn: AssistantTurnAccumulator | null = null

  const flushTurn = () => {
    if (activeTurn === null) return
    const msg = finalizeAssistantTurn(activeTurn)
    activeTurn = null
    if (msg !== null) out.push(msg)
  }

  for (const raw of history) {
    const m = raw as {
      role?: string
      content?: Array<{
        type?: string
        text?: string
        think?: string
        imageUrl?: { url?: string; id?: string }
      }>
      toolCalls?: Array<{ id?: string; name?: string; arguments?: string | null }>
      toolCallId?: string
      isError?: boolean
      origin?: { kind?: string }
    }
    const parts = Array.isArray(m.content) ? m.content : []
    const text = parts.filter((p) => p.type === 'text').map((p) => p.text ?? '').join('')
    const thinking = parts.filter((p) => p.type === 'think').map((p) => p.think ?? '').join('')

    if (m.role === 'user') {
      // Only real user prompts. Injected system reminders / tool notifications /
      // background-task wakes carry a non-"user" origin — keep them out of the UI.
      const isRealUser = !m.origin || m.origin.kind === 'user'
      const visibleText: string[] = []
      const attachments: UserAttachment[] = []
      for (const part of parts) {
        if (part.type === 'text') {
          const parsed = parseTextAttachmentPart(part.text ?? '')
          if (parsed) {
            attachments.push({
              id: nextId(),
              kind: 'text',
              name: parsed.metadata.name,
              sizeBytes: parsed.metadata.sizeBytes,
              truncated: parsed.metadata.truncated,
              sourceFormat: parsed.metadata.sourceFormat,
            })
          } else {
            visibleText.push(part.text ?? '')
          }
        } else if (part.type === 'image_url' && part.imageUrl?.url) {
          attachments.push({
            id: nextId(),
            kind: 'image',
            name: part.imageUrl.id?.trim() || '图片附件',
            previewUrl: part.imageUrl.url,
          })
        }
      }
      const userText = visibleText.join('')
      if (isRealUser && (userText.trim() || attachments.length > 0)) {
        flushTurn()
        out.push({
          id: nextId(),
          role: 'user',
          content: userText,
          timestamp: 0,
          attachments,
        })
      }
    } else if (m.role === 'assistant') {
      const toolCalls: ToolCallInfo[] = (m.toolCalls ?? []).map((tc) => ({
        id: tc.id ?? nextId(),
        toolName: tc.name ?? '',
        args: tc.arguments ?? '',
        status: 'completed' as const,
      }))
      if (text.trim() || thinking.trim() || toolCalls.length > 0) {
        if (activeTurn === null) {
          activeTurn = {
            id: nextId(),
            toolCalls: [],
            thinkingParts: [],
            segments: [],
            workCounter: 0,
            textCounter: 0,
          }
        }
        appendTurnThinking(activeTurn, thinking)
        // Preserve chronological interleaving: if prose precedes tool calls on a
        // step, render text before the tool group; final prose without tools comes after tools.
        if (toolCalls.length > 0) {
          appendTurnText(activeTurn, text)
          appendTurnTools(activeTurn, toolCalls)
        } else {
          appendTurnText(activeTurn, text)
        }
      }
    } else if (m.role === 'tool') {
      // Attach the tool result to the matching call on the active (or latest) assistant turn.
      const projection = projectToolResult(parts)
      const patchCall = (calls: ToolCallInfo[] | undefined): boolean => {
        if (!calls) return false
        const tc = calls.find((t) => t.id === m.toolCallId)
        if (!tc) return false
        tc.result = projection.result
        tc.resultImages = projection.resultImages
        if (m.isError === true) {
          tc.status = 'failed'
        }
        return true
      }
      if (!patchCall(activeTurn?.toolCalls)) {
        for (let i = out.length - 1; i >= 0; i--) {
          if (out[i]?.role === 'assistant' && patchCall(out[i]?.toolCalls)) {
            break
          }
        }
      }
    }
    // 'system' messages are internal scaffolding — skip.
  }

  flushTurn()
  return out
}

function sameAttachments(a: Message['attachments'], b: Message['attachments']): boolean {
  const left = a ?? []
  const right = b ?? []
  if (left.length !== right.length) return false
  for (let i = 0; i < left.length; i += 1) {
    if (left[i]?.name !== right[i]?.name || left[i]?.kind !== right[i]?.kind) return false
  }
  return true
}

function messagesOverlap(historic: Message, live: Message): boolean {
  if (historic.role !== live.role) return false
  if (historic.role === 'user') {
    return historic.content === live.content && sameAttachments(historic.attachments, live.attachments)
  }
  if (historic.content === live.content) return true
  // Live may still be an empty/partial assistant bubble while disk already
  // persisted the finished turn.
  return (
    historic.role === 'assistant' &&
    live.content.length < historic.content.length &&
    historic.content.startsWith(live.content)
  )
}

/**
 * Merge on-disk history in front of live messages that arrived while the
 * backfill was in flight. If the snapshot already contains the live prefix
 * (the prompt persisted before `getSessionHistory` resolved), drop the
 * overlapping suffix so the same turn is not rendered twice.
 */
export function mergeHydratedHistory(
  history: readonly Message[],
  live: readonly Message[],
): Message[] {
  if (live.length === 0) return [...history]
  if (history.length === 0) return [...live]

  let overlap = Math.min(history.length, live.length)
  while (overlap > 0) {
    let matches = true
    for (let index = 0; index < overlap; index += 1) {
      const historic = history[history.length - overlap + index]
      const current = live[index]
      if (
        historic === undefined ||
        current === undefined ||
        !messagesOverlap(historic, current)
      ) {
        matches = false
        break
      }
    }
    if (matches) break
    overlap -= 1
  }

  return [
    ...history.slice(0, history.length - overlap),
    ...live.map((current, index) => {
      const historic = history[history.length - overlap + index]
      if (
        historic !== undefined &&
        historic.role === 'assistant' &&
        current.role === 'assistant' &&
        current.content.length < historic.content.length &&
        historic.content.startsWith(current.content)
      ) {
        return {
          ...current,
          content: historic.content,
          ...(historic.segments !== undefined ? { segments: historic.segments } : {}),
          ...(historic.toolCalls !== undefined ? { toolCalls: historic.toolCalls } : {}),
          ...(historic.thinking !== undefined ? { thinking: historic.thinking } : {}),
        }
      }
      return current
    }),
  ]
}
