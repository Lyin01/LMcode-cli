import { describe, expect, it } from 'vitest'
import { formatWorkflowDuration, projectWorkflowSegment, type WorkSegment } from '../src/renderer/lib/workflow'
import type { ToolCallInfo } from '../src/renderer/types'

function tool(overrides: Partial<ToolCallInfo> & { id: string; toolName: string }): ToolCallInfo {
  return {
    args: '{}',
    status: 'completed',
    ...overrides,
  }
}

describe('workflow projection', () => {
  it('formats durations cleanly from sub-second up to rounded multi-minute labels', () => {
    expect(formatWorkflowDuration(420)).toBe('<1s')
    expect(formatWorkflowDuration(6_000)).toBe('6s')
    expect(formatWorkflowDuration(65_000)).toBe('1m 5s')
    expect(formatWorkflowDuration(120_000)).toBe('2m')
    expect(formatWorkflowDuration(8 * 60_000)).toBe('8m')
  })

  it('renders each Bash step with clear intent alongside grouped explore steps', () => {
    const calls = [
      tool({
        id: 't1',
        toolName: 'Bash',
        args: JSON.stringify({ command: 'ls', description: 'List workspace contents' }),
        startedAt: 1_000,
        endedAt: 2_000,
      }),
      tool({
        id: 't2',
        toolName: 'Bash',
        args: JSON.stringify({ command: 'git status' }),
        status: 'failed',
        result: 'Command failed with exit code: 1.',
        startedAt: 2_100,
        endedAt: 3_000,
      }),
      tool({
        id: 't3',
        toolName: 'Read',
        args: JSON.stringify({ path: 'src/a.ts' }),
        startedAt: 3_100,
        endedAt: 5_000,
      }),
      tool({
        id: 't4',
        toolName: 'Grep',
        args: JSON.stringify({ pattern: 'foo' }),
        startedAt: 5_100,
        endedAt: 7_000,
      }),
    ]
    const segment: WorkSegment = {
      kind: 'work',
      id: 'seg_1',
      startedAt: 1_000,
      endedAt: 7_000,
      entries: [
        { kind: 'thinking', id: 'th_1', text: 'Inspect workspace first', state: 'complete' },
        ...calls.map((c) => ({ kind: 'tool' as const, toolCallId: c.id })),
      ],
    }

    const projection = projectWorkflowSegment(
      segment,
      new Map(calls.map((c) => [c.id, c])),
    )

    expect(projection.headerLabel).toBe('已工作 6s')
    expect(projection.hasFailed).toBe(true)
    expect(projection.failedCount).toBe(1)
    expect(projection.rows.map((r) => [r.label, r.detail])).toEqual([
      ['运行 List workspace contents', undefined],
      ['运行 检查 Git 状态', '退出码 1'],
      ['浏览了 2 个文件', '2 次'],
    ])
  })

  it('keeps long active workflows visible step-by-step and collapses >14 completed steps into an expandable overview', () => {
    const calls: ToolCallInfo[] = Array.from({ length: 15 }, (_, idx) =>
      tool({
        id: `t${idx}`,
        toolName: idx === 14 ? 'Edit' : 'Bash',
        args: JSON.stringify(
          idx === 14
            ? { path: 'src/app.ts' }
            : { command: `echo ${idx}`, description: `Step ${idx + 1}` },
        ),
        status: idx === 3 ? 'failed' : 'completed',
        ...(idx === 3 ? { result: 'Command failed with exit code: 2.' } : {}),
      }),
    )
    const segment: WorkSegment = {
      kind: 'work',
      id: 'seg_2',
      startedAt: 0,
      endedAt: 8 * 60_000,
      entries: calls.map((c) => ({ kind: 'tool' as const, toolCallId: c.id })),
    }
    const callMap = new Map(calls.map((c) => [c.id, c]))

    // While live, show every crisp `运行 Step N` row so user always sees current intent.
    const live = projectWorkflowSegment(segment, callMap, { isActiveSegment: true })
    expect(live.rows).toHaveLength(15)
    expect(live.rows[0]?.label).toBe('运行 Step 1')

    // Once finished, collapse >14 rows into one Antigravity overview whose childRows keep crisp per-step labels.
    const finished = projectWorkflowSegment(segment, callMap, { isActiveSegment: false })
    expect(finished.headerLabel).toBe('已工作 8m')
    expect(finished.rows).toHaveLength(1)
    expect(finished.rows[0]?.label).toBe('运行命令、编辑文件')
    expect(finished.rows[0]?.detail).toBe('1 项失败（共 15 步）')
    expect(finished.rows[0]?.childRows).toHaveLength(15)
    expect(finished.rows[0]?.childRows?.[3]).toMatchObject({
      label: '运行 Step 4',
      detail: '退出码 2',
      status: 'failed',
    })
  })

  it('shows honest action counts instead of fake 0s for timestamp-free history segments', () => {
    const calls = [
      tool({ id: 't1', toolName: 'Read', args: JSON.stringify({ path: 'README.md' }) }),
    ]
    const segment: WorkSegment = {
      kind: 'work',
      id: 'hist_seg',
      entries: [{ kind: 'tool', toolCallId: 't1' }],
    }

    const projection = projectWorkflowSegment(segment, new Map(calls.map((c) => [c.id, c])))
    expect(projection.headerLabel).toBe('已执行 1 项操作')
    expect(projection.rows[0]?.label).toBe('读取 README.md')
  })
})
