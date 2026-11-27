import type { TimelineSegment, ToolCallInfo, WorkEntry } from '@/types'
import {
  describeToolIntent,
  summarizeToolArgs,
  summarizeToolOutcome,
  toolFamily,
  toolFilePath,
  type ToolFamily,
} from '@/lib/tool-summary'

export type WorkSegment = Extract<TimelineSegment, { readonly kind: 'work' }>
export type ThinkingWorkEntry = Extract<WorkEntry, { readonly kind: 'thinking' }>

export type WorkflowBucket =
  | 'explore'
  | 'edit'
  | 'bash'
  | 'agent'
  | 'todo'
  | 'web'
  | 'other'

export interface WorkflowRow {
  readonly id: string
  readonly kind: 'overview' | 'group' | 'thinking'
  readonly bucket: WorkflowBucket | 'thinking' | 'mixed'
  readonly label: string
  readonly detail?: string
  readonly status: 'running' | 'completed' | 'failed'
  readonly toolCallIds: readonly string[]
  readonly thinkingEntries: readonly ThinkingWorkEntry[]
  readonly childRows?: readonly WorkflowRow[]
}

export interface WorkflowProjection {
  readonly headerLabel: string
  readonly isRunning: boolean
  readonly hasFailed: boolean
  readonly failedCount: number
  readonly totalToolCount: number
  readonly thinkingEntries: readonly ThinkingWorkEntry[]
  readonly rows: readonly WorkflowRow[]
}

/** Finished phases longer than 14 step rows collapse into a 1-line overview; active phases always stream step-by-step. */
const COMPACT_OVERVIEW_ROW_THRESHOLD = 14

export function formatWorkflowDuration(elapsedMs: number): string {
  const safeMs = Number.isFinite(elapsedMs) ? Math.max(0, elapsedMs) : 0
  if (safeMs < 1000) return '<1s'
  const totalSeconds = Math.floor(safeMs / 1000)
  if (totalSeconds < 60) return `${totalSeconds}s`
  if (safeMs >= 5 * 60_000) {
    return `${Math.round(safeMs / 60_000)}m`
  }
  const minutes = Math.floor(totalSeconds / 60)
  const seconds = totalSeconds % 60
  return seconds === 0 ? `${minutes}m` : `${minutes}m ${seconds}s`
}

function formatThinkingChars(chars: number): string {
  if (chars >= 1000) return `${(chars / 1000).toFixed(1)}k 字`
  return `${chars} 字`
}

function shortBasename(path: string): string {
  const normalized = path.replace(/\\/g, '/')
  const parts = normalized.split('/').filter((segment) => segment.length > 0)
  return parts.at(-1) ?? normalized
}

function bucketForFamily(family: ToolFamily): WorkflowBucket {
  if (family === 'read' || family === 'search') return 'explore'
  if (family === 'write' || family === 'edit') return 'edit'
  return family
}

function bucketStatus(calls: readonly ToolCallInfo[]): 'running' | 'completed' | 'failed' {
  if (calls.some((call) => call.status === 'running' || call.status === 'pending')) {
    return 'running'
  }
  if (calls.some((call) => call.status === 'failed')) {
    return 'failed'
  }
  return 'completed'
}

interface BucketRun {
  readonly bucket: WorkflowBucket
  readonly key: string
  readonly calls: ToolCallInfo[]
}

function splitBucketRuns(calls: readonly ToolCallInfo[]): BucketRun[] {
  const runs: BucketRun[] = []
  for (const call of calls) {
    const family = toolFamily(call.toolName, call.args)
    const bucket = bucketForFamily(family)
    // Keep each Bash and Agent invocation as its own readable milestone row
    // (`运行 检查工作区结构`), matching Antigravity's per-command step clarity.
    if (bucket === 'bash' || bucket === 'agent') {
      runs.push({ bucket, key: `${bucket}:${call.id}`, calls: [call] })
      continue
    }
    const key = bucket === 'other' ? `other:${call.toolName}` : bucket
    const last = runs.at(-1)
    if (last !== undefined && last.key === key) {
      last.calls.push(call)
    } else {
      runs.push({ bucket, key, calls: [call] })
    }
  }
  return runs
}

function summarizeExploreRun(calls: readonly ToolCallInfo[]): string {
  const families = calls.map((call) => toolFamily(call.toolName, call.args))
  const hasRead = families.includes('read')
  if (calls.length === 1) {
    const only = calls[0]!
    return describeToolIntent(only.toolName, only.args).label
  }
  if (!hasRead) {
    return `搜索了 ${calls.length} 次代码`
  }
  const uniquePaths = new Set(
    calls
      .map((call) => toolFilePath(call.toolName, call.args) ?? summarizeToolArgs(call.toolName, call.args))
      .filter((value): value is string => Boolean(value)),
  )
  const count = Math.max(uniquePaths.size, families.filter((f) => f === 'read').length)
  return `浏览了 ${count} 个文件`
}

function summarizeEditRun(calls: readonly ToolCallInfo[]): string {
  if (calls.length === 1) {
    const only = calls[0]!
    return describeToolIntent(only.toolName, only.args).label
  }
  const uniqueTargets = new Set<string>()
  for (const call of calls) {
    const path = toolFilePath(call.toolName, call.args)
    const label = path ? shortBasename(path) : summarizeToolArgs(call.toolName, call.args)
    if (label) uniqueTargets.add(label)
  }
  if (uniqueTargets.size === 1) {
    return `编辑了 ${[...uniqueTargets][0]}`
  }
  if (uniqueTargets.size > 1) {
    return `编辑了 ${uniqueTargets.size} 个文件`
  }
  return `修改了 ${calls.length} 处文件`
}

function summarizeSingleRun(run: BucketRun): { label: string; detail?: string } {
  const failedCalls = run.calls.filter((call) => call.status === 'failed')

  if (run.bucket === 'bash' || run.bucket === 'agent') {
    const only = run.calls[0]!
    const intent = describeToolIntent(only.toolName, only.args)
    const detail =
      only.status === 'failed'
        ? summarizeToolOutcome(only.toolName, only.args, only.result, true)
        : undefined
    return { label: intent.label, detail }
  }

  const detail =
    failedCalls.length > 0
      ? run.calls.length === 1
        ? summarizeToolOutcome(failedCalls[0]!.toolName, failedCalls[0]!.args, failedCalls[0]!.result, true)
        : `${failedCalls.length}/${run.calls.length} 失败`
      : run.calls.length > 1
        ? `${run.calls.length} 次`
        : undefined

  switch (run.bucket) {
    case 'explore':
      return { label: summarizeExploreRun(run.calls), detail }
    case 'edit':
      return { label: summarizeEditRun(run.calls), detail }
    case 'todo':
      return { label: '更新了任务清单', detail }
    case 'web': {
      if (run.calls.length === 1) {
        return { label: describeToolIntent(run.calls[0]!.toolName, run.calls[0]!.args).label, detail }
      }
      return { label: `联网查询了 ${run.calls.length} 次`, detail }
    }
    default: {
      if (run.calls.length === 1) {
        return { label: describeToolIntent(run.calls[0]!.toolName, run.calls[0]!.args).label, detail }
      }
      const name = run.calls[0]?.toolName || '工具'
      return { label: `调用了 ${name} ×${run.calls.length}`, detail }
    }
  }
}

function overviewVerb(run: BucketRun): string {
  switch (run.bucket) {
    case 'explore':
      return '浏览文件'
    case 'bash':
      return '运行命令'
    case 'edit':
      return '编辑文件'
    case 'agent':
      return '调度子任务'
    case 'web':
      return '联网查询'
    case 'todo':
      return '更新任务'
    default:
      return run.calls[0]?.toolName || '调用工具'
  }
}

function summarizeHeader(input: {
  segment: WorkSegment
  toolCalls: readonly ToolCallInfo[]
  thinkingEntries: readonly ThinkingWorkEntry[]
  isRunning: boolean
  isActiveSegment: boolean
  now: number
}): string {
  const { segment, toolCalls, thinkingEntries, isRunning, isActiveSegment, now } = input
  const firstToolStart = toolCalls.find((c) => c.startedAt !== undefined)?.startedAt
  const startedAt = segment.startedAt ?? firstToolStart
  const maxToolEnd = toolCalls.reduce<number | undefined>((acc, call) => {
    if (call.endedAt === undefined) return acc
    return acc === undefined ? call.endedAt : Math.max(acc, call.endedAt)
  }, undefined)
  const endedAt = segment.endedAt ?? maxToolEnd

  if (isActiveSegment && isRunning && startedAt !== undefined) {
    const prefix = toolCalls.length === 0 && thinkingEntries.length > 0 ? '正在思考' : '正在工作'
    return `${prefix} · ${formatWorkflowDuration(now - startedAt)}`
  }

  if (startedAt !== undefined && endedAt !== undefined) {
    return `已工作 ${formatWorkflowDuration(endedAt - startedAt)}`
  }

  if (toolCalls.length > 0) {
    return `已执行 ${toolCalls.length} 项操作`
  }

  return isRunning ? '正在思考' : '思考过程'
}

export function formatWorkflowHeaderLabel(
  segment: WorkSegment,
  toolCallsById: ReadonlyMap<string, ToolCallInfo>,
  options: {
    readonly isActiveSegment?: boolean
    readonly now?: number
  } = {},
): string {
  const thinkingEntries: ThinkingWorkEntry[] = []
  const toolCalls: ToolCallInfo[] = []

  for (const entry of segment.entries) {
    if (entry.kind === 'thinking') {
      if (entry.text.trim().length > 0 || entry.state === 'streaming') {
        thinkingEntries.push(entry)
      }
    } else {
      const tc = toolCallsById.get(entry.toolCallId)
      if (tc !== undefined) toolCalls.push(tc)
    }
  }

  const hasActiveTool = toolCalls.some((call) => call.status === 'running' || call.status === 'pending')
  const hasStreamingThinking = thinkingEntries.some((entry) => entry.state === 'streaming')
  const isActiveSegment = options.isActiveSegment === true
  const isRunning = isActiveSegment && (hasActiveTool || hasStreamingThinking)

  return summarizeHeader({
    segment,
    toolCalls,
    thinkingEntries,
    isRunning,
    isActiveSegment,
    now: options.now ?? Date.now(),
  })
}

/**
 * Project one chronological `WorkSegment` into an Antigravity-style workflow header
 * and clickable phase/command summary rows (`›`).
 */
export function projectWorkflowSegment(
  segment: WorkSegment,
  toolCallsById: ReadonlyMap<string, ToolCallInfo>,
  options: {
    readonly isActiveSegment?: boolean
    readonly now?: number
  } = {},
): WorkflowProjection {
  const thinkingEntries: ThinkingWorkEntry[] = []
  const toolCalls: ToolCallInfo[] = []

  for (const entry of segment.entries) {
    if (entry.kind === 'thinking') {
      if (entry.text.trim().length > 0 || entry.state === 'streaming') {
        thinkingEntries.push(entry)
      }
    } else {
      const tc = toolCallsById.get(entry.toolCallId)
      if (tc !== undefined) toolCalls.push(tc)
    }
  }

  const failedCount = toolCalls.filter((call) => call.status === 'failed').length
  const hasFailed = failedCount > 0
  const hasActiveTool = toolCalls.some((call) => call.status === 'running' || call.status === 'pending')
  const hasStreamingThinking = thinkingEntries.some((entry) => entry.state === 'streaming')
  const isActiveSegment = options.isActiveSegment === true
  const isRunning = isActiveSegment && (hasActiveTool || hasStreamingThinking)

  const runs = splitBucketRuns(toolCalls)
  const detailedRows: WorkflowRow[] = runs.map((run, index) => {
    const summary = summarizeSingleRun(run)
    return {
      id: `${segment.id}:run:${index}`,
      kind: 'group',
      bucket: run.bucket,
      label: summary.label,
      detail: summary.detail,
      status: bucketStatus(run.calls),
      toolCallIds: run.calls.map((call) => call.id),
      // Attach thinking to the first step row inside expanded view when no overview wraps them.
      thinkingEntries: index === 0 ? thinkingEntries : [],
    }
  })

  let rows: WorkflowRow[]
  if (detailedRows.length === 0) {
    const totalChars = thinkingEntries.reduce((sum, entry) => sum + entry.text.length, 0)
    rows = [
      {
        id: `${segment.id}:thinking`,
        kind: 'thinking',
        bucket: 'thinking',
        label: hasStreamingThinking && isActiveSegment ? '正在组织思路…' : '深度思考过程',
        detail: totalChars > 0 ? formatThinkingChars(totalChars) : undefined,
        status: hasStreamingThinking && isActiveSegment ? 'running' : 'completed',
        toolCallIds: [],
        thinkingEntries,
      },
    ]
  } else if (!isActiveSegment && detailedRows.length > COMPACT_OVERVIEW_ROW_THRESHOLD) {
    const verbs: string[] = []
    for (const run of runs) {
      const verb = overviewVerb(run)
      if (!verbs.includes(verb)) verbs.push(verb)
    }
    rows = [
      {
        id: `${segment.id}:overview`,
        kind: 'overview',
        bucket: 'mixed',
        label: verbs.join('、'),
        detail:
          failedCount > 0
            ? `${failedCount} 项失败（共 ${detailedRows.length} 步）`
            : `${detailedRows.length} 步`,
        status: bucketStatus(toolCalls),
        toolCallIds: toolCalls.map((call) => call.id),
        thinkingEntries,
        childRows: detailedRows.map((row, idx) =>
          idx === 0 ? { ...row, thinkingEntries: [] } : row,
        ),
      },
    ]
  } else {
    rows = detailedRows
  }

  return {
    headerLabel: summarizeHeader({
      segment,
      toolCalls,
      thinkingEntries,
      isRunning,
      isActiveSegment,
      now: options.now ?? Date.now(),
    }),
    isRunning,
    hasFailed,
    failedCount,
    totalToolCount: toolCalls.length,
    thinkingEntries,
    rows,
  }
}
