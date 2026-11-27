import { ChevronDown, ChevronRight, Loader2, XCircle } from 'lucide-react'
import { memo, useEffect, useMemo, useState } from 'react'
import { ThinkingBlock } from '@/components/ThinkingBlock'
import { ToolCallList } from '@/components/ToolCallList'
import {
  formatWorkflowHeaderLabel,
  projectWorkflowSegment,
  type WorkSegment,
  type WorkflowRow,
} from '@/lib/workflow'
import { cn } from '@/lib/utils'
import type { ToolCallInfo } from '@/types'

interface WorkflowBlockProps {
  readonly segment: WorkSegment
  readonly toolCallsById: ReadonlyMap<string, ToolCallInfo>
  readonly workDir?: string
  readonly isActiveSegment?: boolean
}

const WorkflowRowItem = memo(function WorkflowRowItem({
  row,
  toolCallsById,
  workDir,
}: {
  readonly row: WorkflowRow
  readonly toolCallsById: ReadonlyMap<string, ToolCallInfo>
  readonly workDir?: string
}) {
  const [expanded, setExpanded] = useState(false)

  const rowTools = useMemo(() => {
    const out: ToolCallInfo[] = []
    for (const id of row.toolCallIds) {
      const tc = toolCallsById.get(id)
      if (tc !== undefined) out.push(tc)
    }
    return out
  }, [row.toolCallIds, toolCallsById])

  const combinedThinking = useMemo(
    () => row.thinkingEntries.map((entry) => entry.text.trim()).filter(Boolean).join('\n\n---\n\n'),
    [row.thinkingEntries],
  )
  const thinkingStreaming = row.thinkingEntries.some((entry) => entry.state === 'streaming')

  const isFailed = row.status === 'failed'
  const isRunning = row.status === 'running'

  return (
    <div>
      <button
        type="button"
        onClick={() => setExpanded((current) => !current)}
        aria-expanded={expanded}
        className={cn(
          'flex w-full items-center gap-1.5 rounded-md px-2 py-1 text-left text-[13px] transition-colors hover:bg-[var(--lm-bg-hover)]/75',
          isFailed
            ? 'text-[var(--lm-error)]'
            : 'text-[var(--lm-text-secondary)] hover:text-[var(--lm-text-primary)]',
        )}
      >
        {isRunning && (
          <Loader2 size={12} className="shrink-0 text-[var(--lm-accent-text)] lm-spin" />
        )}
        {!isRunning && isFailed && <XCircle size={12} className="shrink-0 text-[var(--lm-error)]" />}
        <span className="min-w-0 truncate">{row.label}</span>
        {row.detail !== undefined && (
          <span
            className={cn(
              'shrink-0 font-mono text-[11px]',
              isFailed ? 'text-[var(--lm-error)]/90' : 'text-[var(--lm-text-muted)]',
            )}
          >
            · {row.detail}
          </span>
        )}
        {expanded ? (
          <ChevronDown size={13} className="ml-0.5 shrink-0 text-[var(--lm-text-muted)]" />
        ) : (
          <ChevronRight size={13} className="ml-0.5 shrink-0 text-[var(--lm-text-muted)]" />
        )}
      </button>

      {expanded && (
        <div className="ml-2 mt-1 mb-1.5 space-y-1.5 border-l border-[var(--lm-border)] pl-2.5">
          {combinedThinking && (
            <ThinkingBlock
              content={combinedThinking}
              state={thinkingStreaming ? 'streaming' : 'complete'}
            />
          )}
          {row.childRows && row.childRows.length > 0 ? (
            <div className="space-y-0.5">
              {row.childRows.map((child) => (
                <WorkflowRowItem
                  key={child.id}
                  row={child}
                  toolCallsById={toolCallsById}
                  workDir={workDir}
                />
              ))}
            </div>
          ) : (
            rowTools.length > 0 && <ToolCallList toolCalls={rowTools} workDir={workDir} />
          )}
        </div>
      )}
    </div>
  )
})

const WorkflowHeaderLabel = memo(function WorkflowHeaderLabel({
  segment,
  toolCallsById,
  isActiveSegment,
  isRunning,
  fallbackLabel,
}: {
  segment: WorkSegment
  toolCallsById: ReadonlyMap<string, ToolCallInfo>
  isActiveSegment: boolean
  isRunning: boolean
  fallbackLabel: string
}) {
  const [now, setNow] = useState(() => Date.now())

  useEffect(() => {
    if (!isActiveSegment || !isRunning) return undefined
    const timer = window.setInterval(() => setNow(Date.now()), 1000)
    return () => window.clearInterval(timer)
  }, [isActiveSegment, isRunning])

  const label = isActiveSegment && isRunning
    ? formatWorkflowHeaderLabel(segment, toolCallsById, { isActiveSegment, now })
    : fallbackLabel

  return <span>{label}</span>
})

export const WorkflowBlock = memo(function WorkflowBlock({
  segment,
  toolCallsById,
  workDir,
  isActiveSegment = false,
}: WorkflowBlockProps) {
  const [headerExpanded, setHeaderExpanded] = useState(true)

  const projection = useMemo(
    () => projectWorkflowSegment(segment, toolCallsById, { isActiveSegment }),
    [segment, toolCallsById, isActiveSegment],
  )

  return (
    <section
      data-ui="workflow-block"
      aria-label="工作流程阶段"
      className="my-2"
    >
      <div className="flex items-center gap-2">
        <button
          type="button"
          onClick={() => setHeaderExpanded((current) => !current)}
          aria-expanded={headerExpanded}
          className="inline-flex items-center gap-1.5 rounded-md px-1 py-0.5 text-[12.5px] font-medium text-[var(--lm-text-muted)] transition-colors hover:bg-[var(--lm-bg-hover)] hover:text-[var(--lm-text-secondary)]"
        >
          {projection.isRunning && (
            <Loader2 size={12} className="shrink-0 text-[var(--lm-accent-text)] lm-spin" />
          )}
          <WorkflowHeaderLabel
            segment={segment}
            toolCallsById={toolCallsById}
            isActiveSegment={isActiveSegment}
            isRunning={projection.isRunning}
            fallbackLabel={projection.headerLabel}
          />
          {headerExpanded ? (
            <ChevronDown size={13} className="shrink-0 opacity-75" />
          ) : (
            <ChevronRight size={13} className="shrink-0 opacity-75" />
          )}
        </button>

        {projection.hasFailed && (
          <span className="inline-flex items-center gap-1 rounded bg-[var(--lm-error)]/10 px-1.5 py-0.5 text-[10.5px] font-medium text-[var(--lm-error)]">
            <XCircle size={11} />
            <span>{projection.failedCount} 项失败</span>
          </span>
        )}
      </div>

      {headerExpanded && projection.rows.length > 0 && (
        <div className="mt-1 space-y-0.5 pl-2">
          {projection.rows.map((row) => (
            <WorkflowRowItem
              key={row.id}
              row={row}
              toolCallsById={toolCallsById}
              workDir={workDir}
            />
          ))}
        </div>
      )}
    </section>
  )
})
