import { describe, expect, it, vi } from 'vitest'
import {
  CANCELLED_APPROVAL,
  InteractionHub,
  type InteractionSurface,
} from '../src/main/remote/interaction-hub'

interface Captured {
  sessionId: string
  requestId: string
  payload: unknown
}

function createSurface(name: string): InteractionSurface & { captured: Captured[] } {
  const captured: Captured[] = []
  return {
    name,
    captured,
    sendApproval: vi.fn((payload: { sessionId: string; requestId: string; request: unknown }) => {
      captured.push({ sessionId: payload.sessionId, requestId: payload.requestId, payload: payload.request })
      return true
    }),
    sendQuestion: vi.fn((payload: { sessionId: string; requestId: string; request: unknown }) => {
      captured.push({ sessionId: payload.sessionId, requestId: payload.requestId, payload: payload.request })
      return true
    }),
    notifySettled: vi.fn(),
  }
}

describe('InteractionHub', () => {
  it('broadcasts an approval to every attached surface', async () => {
    const hub = new InteractionHub()
    const renderer = createSurface('renderer')
    const remote = createSurface('remote')
    hub.attachSurface(renderer)
    hub.attachSurface(remote)

    const promise = hub.requestApproval('session-a', { toolCallId: 't1', toolName: 'Bash', action: 'run test', display: { kind: 'generic', summary: 'run test' } })

    expect(renderer.captured).toHaveLength(1)
    expect(remote.captured).toHaveLength(1)
    expect(renderer.captured[0]?.payload).toEqual({
      toolCallId: 't1',
      toolName: 'Bash',
      action: 'run test',
      display: { kind: 'generic', summary: 'run test' },
    })
    expect(remote.captured[0]?.sessionId).toBe('session-a')

    hub.respondApproval(renderer.captured[0]?.requestId ?? '', { decision: 'approved' })
    await expect(promise).resolves.toEqual({ decision: 'approved' })
    expect(renderer.notifySettled).toHaveBeenCalledOnce()
    expect(remote.notifySettled).toHaveBeenCalledOnce()
  })

  it('settles from whichever surface responds first', async () => {
    const hub = new InteractionHub()
    const renderer = createSurface('renderer')
    const remote = createSurface('remote')
    hub.attachSurface(renderer)
    hub.attachSurface(remote)

    const approval = hub.requestApproval('s', { toolCallId: 't1', toolName: 'Bash', action: 'a', display: { kind: 'generic', summary: 'a' } })
    const question = hub.requestQuestion('s', { questions: [] })

    // The same requestId is broadcast to every surface; surface A and B see
    // the approval first, the question second (same wire requestId each time).
    const approvalId = renderer.captured[0]?.requestId ?? ''
    const questionId = renderer.captured[1]?.requestId ?? ''
    hub.respondApproval(approvalId, { decision: 'rejected' })
    hub.respondQuestion(questionId, { answers: { q: '42' } })

    await expect(approval).resolves.toEqual({ decision: 'rejected' })
    await expect(question).resolves.toEqual({ answers: { q: '42' } })
  })

  it('bindSession installs hub handlers on the session', async () => {
    const hub = new InteractionHub()
    const renderer = createSurface('renderer')
    hub.attachSurface(renderer)
    let approvalHandler: ((request: { action: string }) => Promise<unknown>) | undefined
    const session = {
      id: 'session-bind',
      setApprovalHandler: (handler: typeof approvalHandler) => {
        approvalHandler = handler
      },
      setQuestionHandler: vi.fn(),
    }
    hub.bindSession(session as never)

    const pending = approvalHandler?.({ action: 'run' })
    expect(renderer.captured).toHaveLength(1)
    hub.respondApproval(renderer.captured[0]?.requestId ?? '', { decision: 'approved' })
    await expect(pending).resolves.toEqual({ decision: 'approved' })
  })

  it('cancels pending requests with defaults when no surface delivers', async () => {
    const hub = new InteractionHub()
    const silent = createSurface('silent')
    ;(silent.sendApproval as ReturnType<typeof vi.fn>).mockReturnValue(false)
    ;(silent.sendQuestion as ReturnType<typeof vi.fn>).mockReturnValue(false)
    hub.attachSurface(silent)

    await expect(hub.requestApproval('s', { toolCallId: 't1', toolName: 'Bash', action: 'a', display: { kind: 'generic', summary: 'a' } })).resolves.toEqual(
      CANCELLED_APPROVAL,
    )
    await expect(hub.requestQuestion('s', { questions: [] })).resolves.toBeNull()
  })

  it('expires unanswered requests with default outcomes', async () => {
    vi.useFakeTimers()
    try {
      const hub = new InteractionHub({ timeoutMs: 500 })
      const renderer = createSurface('renderer')
      hub.attachSurface(renderer)

      const approval = hub.requestApproval('s', { toolCallId: 't1', toolName: 'Bash', action: 'slow', display: { kind: 'generic', summary: 'slow' } })
      const question = hub.requestQuestion('s', { questions: [] })
      await vi.advanceTimersByTimeAsync(600)

      await expect(approval).resolves.toEqual(CANCELLED_APPROVAL)
      await expect(question).resolves.toBeNull()
      expect(renderer.notifySettled).toHaveBeenCalledTimes(2)
    } finally {
      vi.useRealTimers()
    }
  })

  it('settles all pending interactions for a session', async () => {
    const hub = new InteractionHub()
    const renderer = createSurface('renderer')
    hub.attachSurface(renderer)

    const approval = hub.requestApproval('s1', { toolCallId: 't1', toolName: 'Bash', action: 'a', display: { kind: 'generic', summary: 'a' } })
    const question = hub.requestQuestion('s1', { questions: [] })
    const otherApproval = hub.requestApproval('s2', { toolCallId: 't2', toolName: 'Bash', action: 'b', display: { kind: 'generic', summary: 'b' } })

    hub.settleSession('s1')

    await expect(approval).resolves.toEqual(CANCELLED_APPROVAL)
    await expect(question).resolves.toBeNull()
    // A different session stays pending.
    await expect(
      Promise.race([
        otherApproval.then(() => 'settled'),
        new Promise((resolve) => setTimeout(() => resolve('pending'), 20)),
      ]),
    ).resolves.toBe('pending')
    hub.settleAll()
    await expect(otherApproval).resolves.toEqual(CANCELLED_APPROVAL)
  })

  it('reports pending interactions per session until they are answered', async () => {
    const hub = new InteractionHub()
    const renderer = createSurface('renderer')
    hub.attachSurface(renderer)

    expect(hub.hasPendingForSession('s1')).toBe(false)
    const approval = hub.requestApproval('s1', { toolCallId: 't1', toolName: 'Bash', action: 'a', display: { kind: 'generic', summary: 'a' } })
    const question = hub.requestQuestion('s2', { questions: [] })
    expect(hub.hasPendingForSession('s1')).toBe(true)
    expect(hub.hasPendingForSession('s2')).toBe(true)
    expect(hub.hasPendingForSession('s3')).toBe(false)

    hub.respondApproval(renderer.captured[0]?.requestId ?? '', { decision: 'approved' })
    await approval
    expect(hub.hasPendingForSession('s1')).toBe(false)
    // The question on s2 is still awaiting an answer.
    expect(hub.hasPendingForSession('s2')).toBe(true)
    hub.respondQuestion(renderer.captured[1]?.requestId ?? '', { answers: {} })
    await question
    expect(hub.hasPendingForSession('s2')).toBe(false)
  })

  it('rejects a duplicate surface name and allows detach/reattach', () => {
    const hub = new InteractionHub()
    const surface = createSurface('renderer')
    hub.attachSurface(surface)
    expect(() => hub.attachSurface(createSurface('renderer'))).toThrow(/already attached/)
    hub.detachSurface('renderer')
    expect(() => hub.attachSurface(createSurface('renderer'))).not.toThrow()
  })

  it('isolates throwing surfaces so healthy surfaces deliver and settled approvals still resolve', async () => {
    const hub = new InteractionHub()
    const broken: InteractionSurface = {
      name: 'broken',
      sendApproval: () => {
        throw new Error('broken sendApproval')
      },
      sendQuestion: () => {
        throw new Error('broken sendQuestion')
      },
      notifySettled: () => {
        throw new Error('broken notifySettled')
      },
    }
    const healthy = createSurface('healthy')
    hub.attachSurface(broken)
    hub.attachSurface(healthy)

    const approval = hub.requestApproval('s1', {
      toolCallId: 't1',
      toolName: 'Bash',
      action: 'echo hi',
      display: { kind: 'generic', summary: 'echo hi' },
    })
    expect(healthy.captured).toHaveLength(1)
    hub.respondApproval(healthy.captured[0]?.requestId ?? '', { decision: 'approved' })
    await expect(approval).resolves.toEqual({ decision: 'approved' })
    expect(hub.hasPendingForSession('s1')).toBe(false)
  })
})
