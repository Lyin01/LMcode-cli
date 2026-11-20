import { afterEach, describe, expect, it, vi } from 'vitest'
import type { Event } from '@lmcode-cli/lmcode-sdk'

import { createMainEventBatcher } from '../src/main/ipc/main-event-batcher'

describe('createMainEventBatcher', () => {
  afterEach(() => {
    vi.useRealTimers()
  })

  it('coalesces adjacent main-agent assistant, thinking, and tool-call deltas within one frame window', async () => {
    vi.useFakeTimers()
    const dispatched: Array<{ sessionId: string; event: Event }> = []
    const batcher = createMainEventBatcher((sessionId, event) => {
      dispatched.push({ sessionId, event })
    })

    batcher.push('s1', {
      type: 'assistant.delta',
      sessionId: 's1',
      agentId: 'main',
      turnId: 1,
      delta: 'Hel',
    })
    batcher.push('s1', {
      type: 'assistant.delta',
      sessionId: 's1',
      agentId: 'main',
      turnId: 1,
      delta: 'lo ',
    })
    batcher.push('s1', {
      type: 'assistant.delta',
      sessionId: 's1',
      agentId: 'main',
      turnId: 1,
      delta: 'world',
    })
    batcher.push('s1', {
      type: 'thinking.delta',
      sessionId: 's1',
      agentId: 'main',
      turnId: 1,
      delta: 'a',
    })
    batcher.push('s1', {
      type: 'thinking.delta',
      sessionId: 's1',
      agentId: 'main',
      turnId: 1,
      delta: 'b',
    })
    batcher.push('s1', {
      type: 'tool.call.delta',
      sessionId: 's1',
      agentId: 'main',
      turnId: 1,
      toolCallId: 'tc1',
      name: 'Read',
      argumentsPart: '{"path":',
    })
    batcher.push('s1', {
      type: 'tool.call.delta',
      sessionId: 's1',
      agentId: 'main',
      turnId: 1,
      toolCallId: 'tc1',
      name: 'Read',
      argumentsPart: '"a.ts"}',
    })

    expect(dispatched).toHaveLength(0)

    await vi.advanceTimersByTimeAsync(16)
    expect(dispatched).toHaveLength(3)
    expect(dispatched[0]?.event).toMatchObject({ type: 'assistant.delta', delta: 'Hello world' })
    expect(dispatched[1]?.event).toMatchObject({ type: 'thinking.delta', delta: 'ab' })
    expect(dispatched[2]?.event).toMatchObject({
      type: 'tool.call.delta',
      toolCallId: 'tc1',
      argumentsPart: '{"path":"a.ts"}',
    })

    batcher.dispose()
  })

  it('flushes buffered deltas synchronously before non-delta events and sub-agent deltas', () => {
    const dispatched: Array<{ sessionId: string; event: Event }> = []
    const batcher = createMainEventBatcher((sessionId, event) => {
      dispatched.push({ sessionId, event })
    })

    batcher.push('s1', {
      type: 'assistant.delta',
      sessionId: 's1',
      agentId: 'main',
      turnId: 1,
      delta: 'part1',
    })
    batcher.push('s1', {
      type: 'assistant.delta',
      sessionId: 's1',
      agentId: 'main',
      turnId: 1,
      delta: '+part2',
    })
    // Sub-agent delta is a barrier and must not merge into main stream.
    batcher.push('s1', {
      type: 'assistant.delta',
      sessionId: 's1',
      agentId: 'sub-1',
      turnId: 1,
      delta: 'sub',
    })
    batcher.push('s1', {
      type: 'assistant.delta',
      sessionId: 's1',
      agentId: 'main',
      turnId: 1,
      delta: 'tail',
    })
    batcher.push('s1', {
      type: 'turn.ended',
      sessionId: 's1',
      agentId: 'main',
      turnId: 1,
      reason: 'completed',
    })

    expect(dispatched.map((d) => d.event)).toEqual([
      expect.objectContaining({ type: 'assistant.delta', agentId: 'main', delta: 'part1+part2' }),
      expect.objectContaining({ type: 'assistant.delta', agentId: 'sub-1', delta: 'sub' }),
      expect.objectContaining({ type: 'assistant.delta', agentId: 'main', delta: 'tail' }),
      expect.objectContaining({ type: 'turn.ended', agentId: 'main' }),
    ])

    batcher.dispose()
  })

  it('flushes on flushSession and cancels pending timers on dispose', async () => {
    vi.useFakeTimers()
    const dispatched: Array<{ sessionId: string; event: Event }> = []
    const batcher = createMainEventBatcher((sessionId, event) => {
      dispatched.push({ sessionId, event })
    })

    batcher.push('s1', {
      type: 'assistant.delta',
      sessionId: 's1',
      agentId: 'main',
      turnId: 1,
      delta: 'before-release',
    })
    expect(batcher.flushSession('s2')).toBe(0)
    expect(batcher.flushSession('s1')).toBe(1)
    expect(dispatched).toHaveLength(1)

    batcher.push('s1', {
      type: 'assistant.delta',
      sessionId: 's1',
      agentId: 'main',
      turnId: 1,
      delta: 'after-dispose',
    })
    batcher.dispose()
    await vi.advanceTimersByTimeAsync(100)
    expect(dispatched).toHaveLength(1)
  })
})
