import { describe, expect, it, vi } from 'vitest'

import { InteractionHub } from '../src/main/remote/interaction-hub'
import { useSessionStore } from '../src/renderer/stores/session-store'

describe('Wave 4 Step 4 Desktop perf, LRU memory, and Remote v2 contracts', () => {
  it('InteractionHub.listPending exposes active prompts and clears them upon settlement', async () => {
    const hub = new InteractionHub({ timeoutMs: 5_000 })
    hub.attachSurface({
      name: 'test-surface',
      sendApproval: () => true,
      sendQuestion: () => true,
      notifySettled: () => {},
    })

    const approvalPromise = hub.requestApproval('sess-1', {
      id: 'tool-1',
      sender: 'Bash',
      action: 'run command',
      description: 'ls',
    } as never)

    const before = hub.listPending()
    expect(before.approvals).toHaveLength(1)
    expect(before.approvals[0]?.sessionId).toBe('sess-1')

    const settled = hub.respondApproval(before.approvals[0]!.requestId, { decision: 'approved' })
    expect(settled).toBe(true)
    await expect(approvalPromise).resolves.toEqual({ decision: 'approved' })
    expect(hub.listPending().approvals).toHaveLength(0)
  })

  it('session-store evicts oldest idle background slices past 6 while keeping streaming & unread slices', () => {
    vi.useFakeTimers()
    try {
      const store = useSessionStore.getState()
      const sessions = Array.from({ length: 10 }, (_, idx) => ({
        id: `s-${idx}`,
        workDir: '/repo',
        createdAt: idx,
        updatedAt: idx,
        thinkingLevel: 'off' as const,
        permission: 'manual' as const,
        contextTokens: 0,
        maxContextTokens: 128000,
        isStreaming: false,
      }))
      useSessionStore.setState({
        sessions,
        currentSessionId: null,
        messages: [],
        bg: {},
        hydratedSessions: {},
      })

      // Visit and hydrate sessions s-0..s-8 sequentially so s-0..s-7 park as idle slices.
      for (let i = 0; i <= 8; i += 1) {
        vi.advanceTimersByTime(10)
        store.selectSession(`s-${i}`)
        useSessionStore.setState((s) => ({
          messages: [{ id: `m-${i}`, role: 'user', content: `hi ${i}`, timestamp: i }],
          hydratedSessions: { ...s.hydratedSessions, [`s-${i}`]: true },
        }))
      }
      // Also verify an active streaming session in bg is NEVER evicted
      useSessionStore.setState((s) => ({
        bg: {
          ...s.bg,
          's-streaming': {
            messages: [{ id: 'ms', role: 'user', content: 'live', timestamp: 1 }],
            isStreaming: true,
            streamStatus: 'thinking',
            unread: false,
            parkedAt: 0,
          },
        },
        hydratedSessions: { ...s.hydratedSessions, 's-streaming': true },
      }))
      vi.advanceTimersByTime(10)
      store.selectSession('s-9')

      const finalState = useSessionStore.getState()
      const idleBgIds = Object.entries(finalState.bg)
        .filter(([, slice]) => !slice.isStreaming && !slice.unread)
        .map(([id]) => id)
      expect(idleBgIds.length).toBeLessThanOrEqual(6)
      expect(finalState.bg['s-streaming']).toBeDefined()
      // Oldest idle sessions s-0, s-1, s-2 were evicted and cleared from hydratedSessions
      expect(finalState.bg['s-0']).toBeUndefined()
      expect(finalState.hydratedSessions['s-0']).toBeUndefined()
    } finally {
      vi.useRealTimers()
    }
  })
})
