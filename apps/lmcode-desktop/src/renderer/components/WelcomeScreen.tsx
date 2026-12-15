import { useMemo, useRef, useState } from 'react'
import * as DropdownMenu from '@radix-ui/react-dropdown-menu'
import {
  ArrowUp,
  Check,
  ChevronDown,
  FileUp,
  Folder,
  FolderOpen,
  FolderX,
} from 'lucide-react'
import { cn } from '@/lib/utils'
import { useSessionStore, type NewSessionTarget } from '@/stores/session-store'
import {
  collectProjects,
  projectDisplayName,
  truncateProjectPath,
} from '@/lib/projects'
import {
  briefingSummary,
  buildReturnBriefing,
  type BriefingState,
} from '@/lib/return-briefing'
import { AgentWelcome } from '@/components/AgentWelcome'
import { SlashCommandsDialog } from '@/components/SlashCommandsDialog'
import { ModelSwitcher } from '@/components/ModelSwitcher'
import { ThinkingSwitcher } from '@/components/ThinkingSwitcher'
import { AttachmentStrip } from '@/components/AttachmentStrip'
import { defaultPastedImageName } from '@/lib/pasted-image-name'
import { fileToDataUrl } from '@/lib/file-to-data-url'
import { formatUserErrorMessage } from '@/lib/ipc-error'
import { MAX_PROMPT_ATTACHMENTS, type FileAttachmentPreview } from '../../shared/file-types'
import type { UserAttachment } from '@/types'
import { isImeConfirmKey, noteCompositionEnd } from '@/lib/ime'
import { filesFromClipboardData, shouldCaptureClipboardFiles } from '@/lib/clipboard-files'
import {
  BUILTIN_SLASH_COMMANDS,
  clampSlashIndex,
  moveSlashIndex,
  parseDesktopSlashCommand,
  rankSlashCommands,
  resolveSlashAccept,
  resolveSlashPalette,
  shouldHandleSlashKeys,
  type SlashAcceptMode,
  type SlashCandidate,
} from '@/lib/slash-command'

const NO_PROJECT_LABEL = '不关联项目'
const targetMenuItemClass =
  'flex cursor-default items-center gap-2.5 rounded-lg px-2.5 py-2 text-left text-[12px] text-[var(--lm-text-secondary)] outline-none data-[highlighted]:bg-[var(--lm-bg-hover)] data-[highlighted]:text-[var(--lm-text-primary)]'

const BRIEFING_STATE_DOT: Record<BriefingState, string> = {
  running: 'bg-[var(--lm-accent)]',
  unread: 'bg-[var(--lm-success)]',
  idle: 'bg-[var(--lm-border-strong)]',
}

const BRIEFING_STATE_LABEL: Record<Exclude<BriefingState, 'idle'>, string> = {
  running: '运行中',
  unread: '未读',
}

/**
 * Start surface for a new task. The project, model, prompt and submit action
 * live in one composition so the launch context is obvious before creation.
 */
export function WelcomeScreen() {
  const sessions = useSessionStore((state) => state.sessions)
  const background = useSessionStore((state) => state.bg)
  const selectSession = useSessionStore((state) => state.selectSession)
  const noProjectWorkDir = useSessionStore((state) => state.noProjectWorkDir)
  const startSessionWithMessage = useSessionStore((state) => state.startSessionWithMessage)
  const startSessionWithCommand = useSessionStore((state) => state.startSessionWithCommand)
  const projects = useMemo(
    () => collectProjects(sessions, noProjectWorkDir),
    [noProjectWorkDir, sessions],
  )
  const briefing = useMemo(
    () => buildReturnBriefing({ sessions, background, noProjectWorkDir }),
    [background, noProjectWorkDir, sessions],
  )

  const [chosenTarget, setChosenTarget] = useState<NewSessionTarget | null>(null)
  const [pickerOpen, setPickerOpen] = useState(false)
  const [draft, setDraft] = useState('')
  const [starting, setStarting] = useState(false)
  const [attachments, setAttachments] = useState<UserAttachment[]>([])
  const [attachmentLoadCount, setAttachmentLoadCount] = useState(0)
  const [attachmentError, setAttachmentError] = useState<string | null>(null)
  const [isDragging, setIsDragging] = useState(false)
  const [slashOpen, setSlashOpen] = useState(false)
  const [slashQuery, setSlashQuery] = useState('')
  const [slashIndex, setSlashIndex] = useState(0)
  /** Token the user escaped from: keeps Escape from reopening on the next key. */
  const slashDismissedRef = useRef<string | null>(null)
  const slashTokenRef = useRef('')
  const attachmentsRef = useRef<UserAttachment[]>([])
  const startingRef = useRef(false)
  const dragCounter = useRef(0)
  const textareaRef = useRef<HTMLTextAreaElement>(null)

  const target: NewSessionTarget =
    chosenTarget ??
    (projects[0]
      ? { kind: 'project', workDir: projects[0].workDir }
      : { kind: 'no-project' })
  const targetLabel =
    target.kind === 'no-project' ? NO_PROJECT_LABEL : projectDisplayName(target.workDir)
  const targetTitle = target.kind === 'no-project' ? NO_PROJECT_LABEL : target.workDir

  const autoGrow = (): void => {
    const textarea = textareaRef.current
    if (!textarea) return
    textarea.style.height = 'auto'
    textarea.style.height = `${Math.min(textarea.scrollHeight, 220)}px`
  }

  const slashMatches = useMemo(
    () => rankSlashCommands(BUILTIN_SLASH_COMMANDS, slashQuery),
    [slashQuery],
  )

  const syncSlashPalette = (value: string, caret: number): void => {
    const palette = resolveSlashPalette(value, caret, slashDismissedRef.current)
    if (palette.open) {
      slashTokenRef.current = palette.token
      if (!slashOpen) {
        setSlashIndex(0)
        setSlashOpen(true)
      }
      setSlashQuery(palette.query)
      return
    }
    slashTokenRef.current = ''
    if (slashOpen) {
      setSlashOpen(false)
      setSlashQuery('')
    }
  }

  const closeSlashPalette = (): void => {
    setSlashOpen(false)
    setSlashQuery('')
    slashDismissedRef.current = null
    slashTokenRef.current = ''
  }

  /**
   * Accepting a command on the welcome screen cannot run it yet — there is no
   * session. Completions stay in the draft; runs create the session and hand
   * the command to the composer that mounts for it.
   */
  const acceptSlash = (candidate: SlashCandidate, mode: SlashAcceptMode): void => {
    if (starting || startingRef.current) return
    const action = resolveSlashAccept(candidate, mode)
    closeSlashPalette()
    const textarea = textareaRef.current

    if (action.kind === 'complete') {
      setDraft(action.text)
      if (textarea) {
        textarea.setSelectionRange(action.text.length, action.text.length)
        textarea.focus()
      }
      window.requestAnimationFrame(autoGrow)
      return
    }

    if (attachmentsRef.current.length > 0) {
      setAttachmentError('斜杠命令不能携带附件，请先移除附件或发送普通消息')
      textarea?.focus()
      return
    }

    setDraft('')
    startingRef.current = true
    setStarting(true)
    const command =
      action.kind === 'skill'
        ? ({ kind: 'skill', name: action.name } as const)
        : ({ kind: 'text', text: action.command } as const)
    void startSessionWithCommand(target, command)
      .catch((error: unknown) => {
        setAttachmentError(formatUserErrorMessage(error, '无法创建会话'))
      })
      .finally(() => {
        startingRef.current = false
        setStarting(false)
      })
  }

  const handlePickFolder = async (): Promise<void> => {
    try {
      const workDir = await window.lmcodeAPI.selectWorkDirectory()
      if (workDir) setChosenTarget({ kind: 'project', workDir })
    } catch (error) {
      setAttachmentError(formatUserErrorMessage(error, '无法选择文件夹'))
    }
  }

  const attachFile = async (file: File): Promise<void> => {
    if (attachmentsRef.current.length >= MAX_PROMPT_ATTACHMENTS) {
      setAttachmentError(`每条消息最多附加 ${MAX_PROMPT_ATTACHMENTS} 个文件`)
      return
    }
    setAttachmentError(null)
    setAttachmentLoadCount((count) => count + 1)
    try {
      const filePath = window.lmcodeAPI.getPathForFile(file) || undefined
      let preview: FileAttachmentPreview
      if (filePath) {
        if (attachmentsRef.current.some((item) => item.filePath === filePath)) return
        preview = await window.lmcodeAPI.readFileAttachment(filePath)
      } else {
        if (!file.type.startsWith('image/')) return
        const dataUrl = await fileToDataUrl(file)
        preview = await window.lmcodeAPI.readInlineImageAttachment(
          file.name || defaultPastedImageName(file.type),
          dataUrl,
        )
      }
      const attachment: UserAttachment = {
        id: `attachment_${globalThis.crypto.randomUUID()}`,
        kind: preview.kind,
        name: preview.name,
        filePath,
        sizeBytes: preview.sizeBytes,
        truncated: preview.truncated ?? false,
        previewUrl: preview.kind === 'image' ? preview.dataUrl : undefined,
        sourceFormat: preview.sourceFormat,
        pageCount: preview.kind === 'image' ? preview.pageCount : undefined,
        renderedPageCount: preview.kind === 'image' ? preview.renderedPageCount : undefined,
      }
      const current = attachmentsRef.current
      const isDuplicate = filePath
        ? current.some((item) => item.filePath === filePath)
        : preview.kind === 'image' &&
          current.some((item) => item.previewUrl === attachment.previewUrl)
      if (isDuplicate || current.length >= MAX_PROMPT_ATTACHMENTS) return
      const next = [...current, attachment]
      attachmentsRef.current = next
      setAttachments(next)
    } catch (error) {
      setAttachmentError(
        formatUserErrorMessage(error, `无法附加“${file.name || '剪贴板文件'}”`),
      )
    } finally {
      setAttachmentLoadCount((count) => Math.max(0, count - 1))
    }
  }

  const removeAttachment = (id: string): void => {
    const next = attachmentsRef.current.filter((attachment) => attachment.id !== id)
    attachmentsRef.current = next
    setAttachments(next)
    setAttachmentError(null)
  }

  const handlePaste = (event: React.ClipboardEvent<HTMLTextAreaElement>): void => {
    const files = filesFromClipboardData(event.clipboardData)
    if (files.length === 0) return
    if (shouldCaptureClipboardFiles(event.clipboardData)) event.preventDefault()
    void (async () => {
      for (const file of files.slice(0, MAX_PROMPT_ATTACHMENTS)) {
        await attachFile(file)
      }
    })()
  }

  // ── Drag-and-drop (mirrors the in-session composer) ────────────────
  const handleDragEnter = (event: React.DragEvent): void => {
    event.preventDefault()
    event.stopPropagation()
    dragCounter.current++
    if (event.dataTransfer.items && event.dataTransfer.items.length > 0) setIsDragging(true)
  }

  const handleDragLeave = (event: React.DragEvent): void => {
    event.preventDefault()
    event.stopPropagation()
    dragCounter.current--
    if (dragCounter.current === 0) setIsDragging(false)
  }

  const handleDragOver = (event: React.DragEvent): void => {
    event.preventDefault()
    event.stopPropagation()
  }

  const handleDrop = (event: React.DragEvent): void => {
    event.preventDefault()
    event.stopPropagation()
    setIsDragging(false)
    dragCounter.current = 0
    const files = Array.from(event.dataTransfer.files)
    void (async () => {
      for (const file of files.slice(0, MAX_PROMPT_ATTACHMENTS)) {
        await attachFile(file)
      }
    })()
  }

  const handleSubmit = (): void => {
    const text = draft.trim()
    const pendingAttachments = attachmentsRef.current
    if (
      (!text && pendingAttachments.length === 0) ||
      starting ||
      startingRef.current ||
      attachmentLoadCount > 0
    ) return
    if (parseDesktopSlashCommand(text) !== null) {
      if (pendingAttachments.length > 0) {
        setAttachmentError('斜杠命令不能携带附件，请先移除附件或发送普通消息')
        return
      }
      setDraft('')
      closeSlashPalette()
      startingRef.current = true
      setStarting(true)
      void startSessionWithCommand(target, { kind: 'text', text })
        .catch((error: unknown) => {
          setDraft(text)
          setAttachmentError(formatUserErrorMessage(error, '无法创建会话'))
        })
        .finally(() => {
          startingRef.current = false
          setStarting(false)
        })
      return
    }
    startingRef.current = true
    setStarting(true)
    attachmentsRef.current = []
    setAttachments([])
    setAttachmentError(null)
    void startSessionWithMessage(target, text, pendingAttachments)
      .catch((error: unknown) => {
        attachmentsRef.current = pendingAttachments
        setAttachments(pendingAttachments)
        setAttachmentError(formatUserErrorMessage(error, '无法创建会话'))
      })
      .finally(() => {
        startingRef.current = false
        setStarting(false)
      })
  }

  return (
    <main className="lm-conversation flex min-h-0 flex-1 flex-col overflow-y-auto py-10">
      <div className="lm-conversation-content my-auto shrink-0">
        <AgentWelcome />

        <div
          data-ui="composer"
          className="lm-composer-surface relative"
          onDragEnter={handleDragEnter}
          onDragLeave={handleDragLeave}
          onDragOver={handleDragOver}
          onDrop={handleDrop}
        >
          {slashOpen && (
            <SlashCommandsDialog
              matches={slashMatches}
              selectedIndex={clampSlashIndex(slashIndex, slashMatches.length)}
              query={slashQuery}
              onHover={setSlashIndex}
              onSelect={(candidate) => acceptSlash(candidate, 'run')}
            />
          )}
          {isDragging && (
            <div className="absolute inset-0 z-50 flex items-center justify-center rounded-[18px] border-2 border-dashed border-[var(--lm-accent)] bg-[var(--lm-accent-soft)] backdrop-blur-sm">
              <div className="flex flex-col items-center gap-2 text-[var(--lm-accent-text)]">
                <FileUp size={32} strokeWidth={1.5} />
                <span className="text-sm font-medium">释放文件以添加附件</span>
              </div>
            </div>
          )}
          <textarea
            ref={textareaRef}
            value={draft}
            data-lm-welcome-composer="true"
            autoFocus
            onChange={(event) => {
              setDraft(event.target.value)
              autoGrow()
              syncSlashPalette(event.target.value, event.target.selectionStart)
            }}
            onCompositionEnd={noteCompositionEnd}
            onKeyDown={(event) => {
              if (slashOpen) {
                if (shouldHandleSlashKeys(slashOpen, slashMatches.length)) {
                  const highlighted =
                    slashMatches[clampSlashIndex(slashIndex, slashMatches.length)]
                  if (event.key === 'ArrowDown') {
                    event.preventDefault()
                    setSlashIndex((index) =>
                      moveSlashIndex(index, 1, slashMatches.length),
                    )
                    return
                  }
                  if (event.key === 'ArrowUp') {
                    event.preventDefault()
                    setSlashIndex((index) =>
                      moveSlashIndex(index, -1, slashMatches.length),
                    )
                    return
                  }
                  if (event.key === 'Tab') {
                    event.preventDefault()
                    if (highlighted) acceptSlash(highlighted, 'complete')
                    return
                  }
                  if (event.key === 'Enter' && !event.shiftKey) {
                    if (isImeConfirmKey(event)) return
                    event.preventDefault()
                    if (highlighted) acceptSlash(highlighted, 'run')
                    return
                  }
                }
                if (event.key === 'Escape') {
                  event.preventDefault()
                  slashDismissedRef.current = slashTokenRef.current || null
                  setSlashOpen(false)
                  setSlashQuery('')
                  return
                }
              }
              if (event.key === 'Enter' && !event.shiftKey) {
                if (isImeConfirmKey(event)) return
                event.preventDefault()
                handleSubmit()
              }
            }}
            onPaste={handlePaste}
            placeholder="描述你想交给 Agent 完成的任务…"
            rows={2}
            className="block max-h-[220px] min-h-[78px] w-full resize-none bg-transparent px-4 pb-2.5 pt-3.5 text-[16px] leading-[1.55] text-[var(--lm-text-primary)] placeholder:text-[var(--lm-text-muted)]"
          />

          {attachments.length > 0 && (
            <div className="px-3 pb-1">
              <AttachmentStrip attachments={attachments} onRemove={removeAttachment} />
            </div>
          )}

          <div className="flex items-center gap-1 border-t border-transparent px-2.5 pb-2.5 pt-1">
            <DropdownMenu.Root open={pickerOpen} onOpenChange={setPickerOpen}>
              <DropdownMenu.Trigger asChild>
                <button
                  type="button"
                  title={targetTitle}
                  aria-label={`任务位置：${targetTitle}`}
                  className="flex max-w-[190px] items-center gap-1.5 rounded-lg px-2.5 py-1.5 text-[11px] font-medium text-[var(--lm-text-secondary)] outline-none transition-colors hover:bg-[var(--lm-bg-hover)] hover:text-[var(--lm-text-primary)] focus-visible:outline-2 focus-visible:outline-[var(--lm-accent)]"
                >
                  {target.kind === 'no-project' ? (
                    <FolderX size={14} className="shrink-0 text-[var(--lm-text-muted)]" />
                  ) : (
                    <Folder size={14} className="shrink-0 text-[var(--lm-text-muted)]" />
                  )}
                  <span className="min-w-0 truncate">{targetLabel}</span>
                  <ChevronDown
                    size={12}
                    className={cn('shrink-0 text-[var(--lm-text-muted)] transition-transform', pickerOpen && 'rotate-180')}
                  />
                </button>
              </DropdownMenu.Trigger>
              <DropdownMenu.Portal>
                <DropdownMenu.Content
                  side="bottom"
                  align="start"
                  sideOffset={6}
                  className="z-50 w-80 rounded-xl border border-[var(--lm-border)] bg-[var(--lm-bg-elevated)] p-1 shadow-[var(--lm-shadow-pop)]"
                >
                  <DropdownMenu.Label className="px-2.5 py-1.5 text-[9px] font-semibold uppercase tracking-[0.14em] text-[var(--lm-text-muted)]">
                    任务位置
                  </DropdownMenu.Label>
                  <div className="max-h-60 overflow-y-auto">
                    {projects.length === 0 && (
                      <p className="px-2.5 py-3 text-[11px] text-[var(--lm-text-muted)]">
                        暂无最近项目
                      </p>
                    )}
                    {projects.map((project) => {
                      const selected =
                        target.kind === 'project' && project.workDir === target.workDir
                      return (
                        <DropdownMenu.Item
                          key={project.workDir}
                          onSelect={() => setChosenTarget({ kind: 'project', workDir: project.workDir })}
                          title={project.workDir}
                          className={cn(targetMenuItemClass, selected && 'bg-[var(--lm-bg-active)] text-[var(--lm-text-primary)]')}
                        >
                          <Folder size={14} className="shrink-0 text-[var(--lm-text-muted)]" />
                          <span className="flex min-w-0 flex-1 flex-col">
                            <span className="truncate font-medium">{projectDisplayName(project.workDir)}</span>
                            <span className="truncate text-[9px] text-[var(--lm-text-muted)]">
                              {truncateProjectPath(project.workDir, 42)}
                            </span>
                          </span>
                          <span className="shrink-0 text-[9px] text-[var(--lm-text-muted)]">
                            {project.sessionCount}
                          </span>
                          {selected && <Check size={13} className="shrink-0 text-[var(--lm-accent-text)]" />}
                        </DropdownMenu.Item>
                      )
                    })}
                  </div>
                  <DropdownMenu.Separator className="my-1 h-px bg-[var(--lm-border)]" />
                  <DropdownMenu.Item
                    onSelect={() => void handlePickFolder()}
                    className={targetMenuItemClass}
                  >
                    <FolderOpen size={14} />
                    选择文件夹…
                  </DropdownMenu.Item>
                  <DropdownMenu.Item
                    onSelect={() => setChosenTarget({ kind: 'no-project' })}
                    className={cn(
                      targetMenuItemClass,
                      target.kind === 'no-project' && 'bg-[var(--lm-bg-active)] text-[var(--lm-text-primary)]',
                    )}
                  >
                    <FolderX size={14} />
                    <span className="flex-1">{NO_PROJECT_LABEL}</span>
                    {target.kind === 'no-project' && (
                      <Check size={13} className="text-[var(--lm-accent-text)]" />
                    )}
                  </DropdownMenu.Item>
                </DropdownMenu.Content>
              </DropdownMenu.Portal>
            </DropdownMenu.Root>

            <ModelSwitcher />
            <ThinkingSwitcher />
            <div className="flex-1" />
            <span className="hidden text-[9px] text-[var(--lm-text-muted)] sm:inline">
              Enter 发送 · Shift+Enter 换行
            </span>
            <button
              type="button"
              onClick={handleSubmit}
              disabled={
                (!draft.trim() && attachments.length === 0) ||
                starting ||
                attachmentLoadCount > 0
              }
              className="ml-1 flex h-[34px] w-[34px] shrink-0 items-center justify-center rounded-lg bg-[var(--lm-accent)] text-[var(--lm-accent-fg)] transition-colors duration-150 hover:bg-[var(--lm-accent-hover)] disabled:bg-[var(--lm-bg-active)] disabled:text-[var(--lm-text-muted)]"
              title={
                attachmentLoadCount > 0
                  ? '正在解析附件…'
                  : starting
                    ? '正在创建任务…'
                    : '开始任务'
              }
              aria-label="开始任务"
            >
              <ArrowUp size={16} strokeWidth={2.3} />
            </button>
          </div>
        </div>

        {attachmentLoadCount > 0 && (
          <p className="mt-2 text-center text-[11px] text-[var(--lm-text-muted)]">
            正在解析附件（扫描件 PDF 将自动转为图片页）…
          </p>
        )}

        {attachmentError && (
          <p className="mt-2 text-center text-[11px] text-[var(--lm-error)]">
            {attachmentError}
          </p>
        )}

        {briefing !== null && (
          <section className="mt-4 rounded-[14px] border border-[var(--lm-border)] bg-[var(--lm-bg-surface)] p-3 text-left">
            <div className="flex items-baseline justify-between gap-3">
              <span className="text-[11.5px] font-medium text-[var(--lm-text-secondary)]">欢迎回来</span>
              <span className="text-[10.5px] text-[var(--lm-text-muted)]">{briefingSummary(briefing)}</span>
            </div>
            <ul className="mt-1.5 space-y-0.5">
              {briefing.entries.map((entry) => (
                <li key={entry.id}>
                  <button
                    type="button"
                    onClick={() => selectSession(entry.id)}
                    title={`${entry.title} · ${entry.project}`}
                    className="flex w-full items-center gap-2 rounded-lg px-2 py-1.5 text-left transition-colors hover:bg-[var(--lm-bg-hover)]"
                  >
                    <span
                      className={cn('h-1.5 w-1.5 shrink-0 rounded-full', BRIEFING_STATE_DOT[entry.state])}
                      aria-hidden="true"
                    />
                    <span className="min-w-0 flex-1 truncate text-[12px] text-[var(--lm-text-primary)]">
                      {entry.title}
                    </span>
                    {entry.state !== 'idle' && (
                      <span className="shrink-0 rounded bg-[var(--lm-bg-hover)] px-1.5 py-0.5 text-[9.5px] text-[var(--lm-text-secondary)]">
                        {BRIEFING_STATE_LABEL[entry.state]}
                      </span>
                    )}
                    <span className="shrink-0 text-[10px] text-[var(--lm-text-muted)]">
                      {entry.project} · {entry.activity}
                    </span>
                  </button>
                </li>
              ))}
            </ul>
          </section>
        )}

        <p className="mt-3 text-center text-[10px] text-[var(--lm-text-muted)]">
          Agent 默认只在所选工作区内操作，需要额外权限时会向你确认。
        </p>
      </div>
    </main>
  )
}
