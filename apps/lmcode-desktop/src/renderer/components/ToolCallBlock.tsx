import { memo, useEffect, useMemo, useState } from 'react'
import { createPortal } from 'react-dom'
import { cn } from '@/lib/utils'
import type { ToolCallInfo } from '@/types'
import { artifactIdForToolCall, useArtifactsStore } from '@/stores/artifacts-store'
import { pruneToolOutputCached, formatCharCount } from '@/lib/tool-pruner'
import {
  describeToolIntent,
  summarizeToolArgs,
  summarizeToolOutcome,
  toolFamily,
  toolFilePath,
} from '@/lib/tool-summary'
import { useFileContextMenu, openFileWithSystem, FileOutputCard } from '@/components/FileActionMenu'
import { isSafeInlineRasterImageUrl, resolveOpenTarget } from '@/lib/open-target'
import {
  Loader2,
  CheckCircle2,
  XCircle,
  ChevronDown,
  ChevronRight,
  FileText,
  Terminal,
  FileCode,
  FileEdit,
  Search,
  ListTodo,
  Bot,
  Sparkles,
  Copy,
  Check,
  Code2,
  Maximize2,
  Minimize2,
  Globe,
} from 'lucide-react'

interface ToolCallBlockProps {
  toolCall: ToolCallInfo
  workDir?: string
}

const FAMILY_ICONS = {
  bash: Terminal,
  read: FileText,
  write: FileCode,
  edit: FileEdit,
  search: Search,
  todo: ListTodo,
  agent: Bot,
  web: Globe,
  other: Sparkles,
} as const

const FAMILY_TITLES = {
  bash: 'Bash',
  read: 'Read',
  write: 'Write',
  edit: 'Edit',
  search: 'Search',
  todo: 'TodoList',
  agent: 'Agent',
  web: 'Web',
} as const

interface ToolMeta {
  variant: keyof typeof FAMILY_ICONS
  title: string
  icon: typeof Terminal
}

function classifyTool(toolName: string, argsRaw?: string): ToolMeta {
  const family = toolFamily(toolName, argsRaw)
  const title = family === 'other' ? toolName || 'Tool' : FAMILY_TITLES[family]
  return { variant: family, icon: FAMILY_ICONS[family], title }
}

export const ToolCallBlock = memo(function ToolCallBlock({ toolCall, workDir }: ToolCallBlockProps) {
  const [expanded, setExpanded] = useState(false)
  const [showFullOutput, setShowFullOutput] = useState(false)
  const [copied, setCopied] = useState(false)
  const [lightboxUrl, setLightboxUrl] = useState<string | null>(null)
  const fileMenu = useFileContextMenu()
  const filePath = useMemo(
    () => toolFilePath(toolCall.toolName, toolCall.args),
    [toolCall.toolName, toolCall.args],
  )
  const fileTarget = useMemo(
    () => (filePath === undefined ? null : resolveOpenTarget(filePath, workDir)),
    [filePath, workDir],
  )
  const fileLabel = useMemo(
    () => (filePath === undefined ? undefined : summarizeToolArgs(toolCall.toolName, toolCall.args) ?? filePath),
    [filePath, toolCall.toolName, toolCall.args],
  )

  const meta = useMemo(() => classifyTool(toolCall.toolName, toolCall.args), [toolCall.toolName, toolCall.args])
  const ToolIcon = meta.icon

  const artifactId = useArtifactsStore((state) =>
    artifactIdForToolCall(state.artifacts, toolCall.id),
  )

  const duration =
    toolCall.startedAt !== undefined && toolCall.endedAt !== undefined
      ? toolCall.endedAt - toolCall.startedAt
      : null
  const durationLabel =
    duration !== null ? (duration < 1000 ? `${duration}ms` : `${(duration / 1000).toFixed(1)}s`) : null

  const isRunning = toolCall.status === 'running'
  const isPending = toolCall.status === 'pending'
  const isFailed = toolCall.status === 'failed'
  const isCompleted = toolCall.status === 'completed'

  // 主标题始终保留清晰意图（如「运行 检查系统服务」「读取 bash.ts」），结果只作次要后缀，不再在完成后把意图擦掉。
  const intent = useMemo(
    () => describeToolIntent(toolCall.toolName, toolCall.args),
    [toolCall.toolName, toolCall.args],
  )
  const outcome = useMemo(() => {
    if (!isCompleted && !isFailed) return undefined
    return summarizeToolOutcome(toolCall.toolName, toolCall.args, toolCall.result, isFailed)
  }, [toolCall.toolName, toolCall.args, toolCall.result, isCompleted, isFailed])

  const prunedResult = useMemo(() => {
    if (!expanded || !toolCall.result) return null
    return pruneToolOutputCached(toolCall.result)
  }, [expanded, toolCall.result])

  // Tool-result images (computer-use screenshots, read_media, …) render as
  // real images beside the text instead of inside it. Filter to inline raster
  // data URLs as defense-in-depth against unsafe remote/file/SVG image URLs.
  const resultImages = useMemo(
    () => (toolCall.resultImages ?? []).filter(isSafeInlineRasterImageUrl),
    [toolCall.resultImages],
  )

  // Escape closes the enlarged preview while it is open.
  useEffect(() => {
    if (lightboxUrl === null) return
    const closeOnEscape = (event: KeyboardEvent): void => {
      if (event.key === 'Escape') setLightboxUrl(null)
    }
    window.addEventListener('keydown', closeOnEscape)
    return () => window.removeEventListener('keydown', closeOnEscape)
  }, [lightboxUrl])

  const handleCopy = (e: React.MouseEvent) => {
    e.stopPropagation()
    void navigator.clipboard.writeText(toolCall.result || toolCall.args || '')
    setCopied(true)
    setTimeout(() => setCopied(false), 1500)
  }

  // 折叠态：无边框单行（ZCode 风格「工具 · 摘要」）；展开态才呈现卡片细节。
  return (
    <div
      className={cn(
        'overflow-hidden rounded-lg text-[12.5px] transition-all duration-150',
        expanded
          ? 'border border-[var(--lm-border)] bg-[var(--lm-bg-surface)]'
          : 'border border-transparent hover:border-[var(--lm-border)] hover:bg-[var(--lm-bg-surface)]/60',
      )}
      onContextMenu={fileTarget === null ? undefined : fileMenu.openFromEvent(fileTarget)}
    >
      {fileMenu.menu}
      <button
        onClick={() => setExpanded((current) => !current)}
        className="flex w-full items-center gap-2 px-2 py-[5px] text-left transition-colors hover:bg-[var(--lm-bg-hover)]"
      >
        {expanded ? (
          <ChevronDown size={13} className="text-[var(--lm-text-muted)] shrink-0 transition-transform" />
        ) : (
          <ChevronRight size={13} className="text-[var(--lm-text-muted)] shrink-0 transition-transform" />
        )}

        <div className="flex min-w-0 flex-1 items-center gap-1.5">
          <ToolIcon size={13} className="text-[var(--lm-text-muted)] shrink-0" />
          <span className="shrink-0 font-medium text-[var(--lm-text-secondary)]">{intent.verb}</span>
          {filePath !== undefined && fileLabel !== undefined ? (
            <>
              <span
                role={fileTarget === null ? undefined : 'button'}
                tabIndex={fileTarget === null ? undefined : 0}
                title={fileTarget === null ? filePath : `点击打开：${fileTarget}`}
                onClick={fileTarget === null ? undefined : (event) => {
                  event.stopPropagation()
                  void openFileWithSystem(fileTarget)
                }}
                onKeyDown={fileTarget === null ? undefined : (event) => {
                  if (event.key === 'Enter') {
                    event.stopPropagation()
                    void openFileWithSystem(fileTarget)
                  }
                }}
                className={cn(
                  'truncate font-mono text-[11.5px]',
                  fileTarget === null
                    ? 'text-[var(--lm-text-muted)]'
                    : 'cursor-pointer text-[var(--lm-accent-text)] underline decoration-dotted decoration-[var(--lm-accent-text)]/45 underline-offset-2 hover:decoration-[var(--lm-accent-text)]',
                )}
              >
                {fileLabel}
              </span>
              {outcome !== undefined && outcome !== fileLabel && (
                <>
                  <span className="shrink-0 text-[var(--lm-text-muted)]/60">·</span>
                  <span className="truncate font-mono text-[11px] text-[var(--lm-text-muted)]">{outcome}</span>
                </>
              )}
            </>
          ) : (
            <>
              {intent.target && (
                <span className="truncate text-[12px] text-[var(--lm-text-secondary)]">{intent.target}</span>
              )}
              {outcome !== undefined && outcome !== intent.target && (
                <>
                  <span className="shrink-0 text-[var(--lm-text-muted)]/60">·</span>
                  <span
                    className={cn(
                      'truncate font-mono text-[11px]',
                      isFailed ? 'text-[var(--lm-error)]' : 'text-[var(--lm-text-muted)]',
                    )}
                  >
                    {outcome}
                  </span>
                </>
              )}
            </>
          )}
        </div>

        <div className="ml-auto flex shrink-0 items-center gap-2">
          {isRunning && (
            <span className="flex items-center gap-1.5 text-[11px] font-medium text-[var(--lm-accent-text)]">
              <Loader2 size={12} className="lm-spin" />
              <span>运行中</span>
            </span>
          )}
          {isPending && (
            <span className="flex items-center gap-1.5 text-[11px] font-medium text-[var(--lm-text-muted)]">
              <span className="h-1.5 w-1.5 rounded-full bg-[var(--lm-text-muted)]/50" />
              <span>等待</span>
            </span>
          )}
          {isCompleted && (
            <span className="flex items-center text-[var(--lm-success)]">
              <CheckCircle2 size={13} />
            </span>
          )}
          {isFailed && (
            <span className="flex items-center gap-1 text-[11px] font-medium text-[var(--lm-error)]">
              <XCircle size={13} />
              <span>失败</span>
            </span>
          )}
          {durationLabel && (
            <span className="font-mono text-[10.5px] text-[var(--lm-text-muted)]/70">
              {durationLabel}
            </span>
          )}
        </div>
      </button>

      {(meta.variant === 'write' || meta.variant === 'edit') && isCompleted && fileTarget !== null && (
        <div className="px-2 pb-1.5">
          <FileOutputCard target={fileTarget} label={fileLabel} />
        </div>
      )}

      {/* Expanded Details Pane */}
      {expanded && (
        <div className="divide-y divide-[var(--lm-border)] border-t border-[var(--lm-border)] bg-[var(--lm-bg-base)]/50">
          {/* Tool Parameters */}
          {toolCall.args && (
            <div className="p-3">
              <div className="mb-1.5 flex items-center justify-between text-[11px] font-medium text-[var(--lm-text-muted)]">
                <span className="flex items-center gap-1">
                  <Code2 size={12} />
                  调用参数
                </span>
              </div>
              <pre className="max-h-48 overflow-auto whitespace-pre-wrap break-all rounded-lg bg-[var(--lm-bg-code)] p-2.5 font-mono text-[11.5px] leading-relaxed text-[var(--lm-text-secondary)] border border-[var(--lm-border)]">
                {toolCall.args}
              </pre>
            </div>
          )}

          {/* Tool Output Result */}
          {(toolCall.result || resultImages.length > 0) && (
            <div className="p-3">
              <div className="mb-1.5 flex items-center justify-between text-[11px] font-medium text-[var(--lm-text-muted)]">
                <span className="flex items-center gap-1">
                  <Terminal size={12} />
                  输出结果
                  {prunedResult?.isPruned && (
                    <span className="ml-1 text-[10px] text-[var(--lm-accent-text)]">
                      (已自动精简 {formatCharCount(prunedResult.prunedChars)})
                    </span>
                  )}
                </span>
                <div className="flex items-center gap-2">
                  {prunedResult?.isPruned && (
                    <button
                      onClick={(e) => {
                        e.stopPropagation()
                        setShowFullOutput((current) => !current)
                      }}
                      className="flex items-center gap-1 text-[11px] text-[var(--lm-accent-text)] hover:underline"
                    >
                      {showFullOutput ? <Minimize2 size={11} /> : <Maximize2 size={11} />}
                      <span>{showFullOutput ? '精简视图' : '查看全量'}</span>
                    </button>
                  )}
                  <button
                    onClick={handleCopy}
                    className="flex items-center gap-1 rounded px-1.5 py-0.5 text-[11px] text-[var(--lm-text-muted)] transition-colors hover:bg-[var(--lm-bg-hover)] hover:text-[var(--lm-text-primary)]"
                    title="复制完整输出"
                  >
                    {copied ? <Check size={11} className="text-[var(--lm-success)]" /> : <Copy size={11} />}
                    <span>{copied ? '已复制' : '复制'}</span>
                  </button>
                </div>
              </div>

              {toolCall.result && (
                <pre className="max-h-64 overflow-auto whitespace-pre-wrap break-all rounded-lg bg-[var(--lm-bg-code)] p-2.5 font-mono text-[11.5px] leading-relaxed text-[var(--lm-text-secondary)] border border-[var(--lm-border)]">
                  {showFullOutput || !prunedResult?.isPruned ? toolCall.result : prunedResult.displayContent}
                </pre>
              )}

              {resultImages.length > 0 && (
                <div className="mt-1.5 flex flex-wrap gap-2">
                  {resultImages.map((url, index) => (
                    <button
                      key={index}
                      type="button"
                      title="点击查看大图"
                      aria-label="查看图片大图"
                      onClick={(event) => {
                        event.stopPropagation()
                        setLightboxUrl(url)
                      }}
                      className="overflow-hidden rounded-lg border border-[var(--lm-border)] bg-[var(--lm-bg-code)] transition-opacity hover:opacity-90"
                    >
                      <img
                        src={url}
                        alt="工具输出图片"
                        loading="lazy"
                        decoding="async"
                        className="max-h-48 max-w-full object-contain"
                      />
                    </button>
                  ))}
                </div>
              )}
            </div>
          )}

          {/* Artifact Link */}
          {artifactId !== null && (
            <button
              type="button"
              aria-label="打开文档审阅"
              title="打开文档审阅"
              onClick={() => useArtifactsStore.getState().openPanel(artifactId)}
              className="flex w-full items-center gap-1.5 px-3 py-2 text-left text-[11.5px] font-medium text-[var(--lm-accent-text)] transition-colors hover:bg-[var(--lm-bg-hover)]"
            >
              <FileText size={13} />
              打开生成的文档/报告审阅
            </button>
          )}

          {/* Progress Stream */}
          {toolCall.progress && isRunning && (
            <div className="px-3 py-1.5 text-[11px] text-[var(--lm-text-muted)]">
              {toolCall.progress}
            </div>
          )}
        </div>
      )}

      {/* Enlarged preview of a tool-result image. */}
      {lightboxUrl !== null &&
        createPortal(
          <div
            role="dialog"
            aria-modal="true"
            aria-label="图片预览"
            title="点击任意位置关闭"
            onClick={() => setLightboxUrl(null)}
            className="fixed inset-0 z-[70] flex cursor-zoom-out items-center justify-center bg-black/75 p-6"
          >
            <img
              src={lightboxUrl}
              alt="工具输出图片"
              className="max-h-full max-w-full rounded-lg object-contain"
            />
          </div>,
          document.body,
        )}
    </div>
  )
})
