import { useRef, useCallback, useEffect, useMemo, useState } from 'react'
import {
  ArrowDown,
  ArrowUp,
  ChevronDown,
  ChevronUp,
  FileUp,
  Paperclip,
  Square,
  X,
} from 'lucide-react'
import { isQueueDrainPaused, useSessionStore } from '@/stores/session-store'
import { useSession } from '@/hooks/useSession'
import { ModelSwitcher } from '@/components/ModelSwitcher'
import { ThinkingSwitcher } from '@/components/ThinkingSwitcher'
import { ProjectPicker } from '@/components/ProjectPicker'
import { AttachmentStrip } from '@/components/AttachmentStrip'
import { SlashCommandsDialog } from '@/components/SlashCommandsDialog'
import { historyToMessages } from '@/lib/history'
import { compactionNotice } from '@/lib/compaction-notice'
import {
  BUILTIN_SLASH_COMMANDS,
  buildDesktopReviewPrompt,
  clampSlashIndex,
  moveSlashIndex,
  parseDesktopSlashCommand,
  parseSkillSlashCommand,
  rankSlashCommands,
  resolveSlashAccept,
  resolveSlashPalette,
  shouldHandleSlashKeys,
  slashCommandBlockedWhileStreaming,
  type SlashAcceptMode,
  type SlashCandidate,
} from '@/lib/slash-command'
import type { GoalSnapshotData } from '@lmcode-cli/lmcode-sdk'
import { MAX_PROMPT_ATTACHMENTS, type FileAttachmentPreview } from '../../shared/file-types'
import type { QueuedUserMessage, UserAttachment } from '@/types'
import type { CommandPaletteRequest, ComposerDraftRequest } from '@/lib/menu-command'
import { mergeComposerDraft } from '@/lib/composer-draft'
import { isImeConfirmKey, noteCompositionEnd } from '@/lib/ime'
import { filesFromClipboardData, shouldCaptureClipboardFiles } from '@/lib/clipboard-files'
import {
  clearComposerDraft,
  getComposerDraft,
  saveComposerDraft,
} from '@/lib/composer-drafts'
import { defaultPastedImageName } from '@/lib/pasted-image-name'
import { fileToDataUrl } from '@/lib/file-to-data-url'
import { formatUserErrorMessage } from '@/lib/ipc-error'

interface ComposerProps {
  autoFocus?: boolean
  onOpenGitReview?: () => void
  commandPaletteRequest?: CommandPaletteRequest | null
  composerDraftRequest?: ComposerDraftRequest | null
  onCommandPaletteRequestConsumed?: (nonce: number) => void
  onComposerDraftRequestConsumed?: (nonce: number) => void
}

interface ElectronFile extends File {
  readonly path?: string
}

const COMMAND_HELP = [
  '**可用命令**',
  '- `/goal <目标>`：创建目标并开始执行；支持 `status`、`pause`、`resume`、`off`、`replace`。',
  '- `/plan` / `/plan off`：进入或退出规划模式。',
  '- `/compact [说明]`：压缩当前上下文。',
  '- `/revoke [轮数]`：撤销最近的用户轮次。',
  '- `/review`：打开代码审查；支持 `uncommitted`、`base <分支>`、`commit <引用>`、`custom <重点>`。',
  '- `/model`：打开模型选择器。',
  '- `/clear`：在当前项目中新建对话。',
].join('\n')

const EMPTY_QUEUED_MESSAGES: readonly QueuedUserMessage[] = []

function goalStatusText(goal: GoalSnapshotData | null): string {
  if (!goal) return '🎯 当前没有目标。使用 `/goal <目标>` 创建。'
  const remaining = goal.budget.remainingTokens
  const budget = remaining === null ? '' : ` · 剩余 ${remaining.toLocaleString()} tokens`
  return `🎯 **${goal.objective}**\n\n状态：${goal.status} · 已执行 ${goal.turnsUsed} 轮${budget}`
}

export function Composer({
  autoFocus,
  onOpenGitReview,
  commandPaletteRequest,
  composerDraftRequest,
  onCommandPaletteRequestConsumed,
  onComposerDraftRequestConsumed,
}: ComposerProps) {
  const textareaRef = useRef<HTMLTextAreaElement>(null)
  /**
   * Mirrors the textarea text. React detaches `textareaRef` while unmounting,
   * before passive-effect cleanups run, so the draft save below must read this
   * mirror instead of the (already null) DOM ref.
   */
  const draftTextRef = useRef('')
  const fileInputRef = useRef<HTMLInputElement>(null)
  const currentSessionId = useSessionStore((s) => s.currentSessionId)
  const addMessageToSession = useSessionStore((s) => s.addMessageToSession)
  const setMessagesForSession = useSessionStore((s) => s.setMessagesForSession)
  const queuedMessages = useSessionStore((s) =>
    currentSessionId ? s.messageQueue[currentSessionId] ?? EMPTY_QUEUED_MESSAGES : EMPTY_QUEUED_MESSAGES,
  )
  const updateQueuedMessage = useSessionStore((s) => s.updateQueuedMessage)
  const removeQueuedMessage = useSessionStore((s) => s.removeQueuedMessage)
  const moveQueuedMessage = useSessionStore((s) => s.moveQueuedMessage)
  const {
    sendMessage,
    steerMessage,
    queueMessage,
    cancel,
    createSession,
    isStreaming,
  } = useSession()

  const [slashOpen, setSlashOpen] = useState(false)
  const [slashQuery, setSlashQuery] = useState('')
  const [slashIndex, setSlashIndex] = useState(0)
  const [skills, setSkills] = useState<readonly SkillSummary[]>([])
  /** Token the user escaped from: keeps Escape from reopening on the next key. */
  const slashDismissedRef = useRef<string | null>(null)
  const slashTokenRef = useRef('')
  const [modelMenuOpen, setModelMenuOpen] = useState(false)
  const [isDragging, setIsDragging] = useState(false)
  const [hasDraft, setHasDraft] = useState(false)
  const [attachments, setAttachments] = useState<UserAttachment[]>([])
  const [attachmentError, setAttachmentError] = useState<string | null>(null)
  const [attachmentLoadCount, setAttachmentLoadCount] = useState(0)
  const attachmentsRef = useRef<UserAttachment[]>([])
  const attachmentGenerationRef = useRef(0)
  const mountedRef = useRef(true)
  const dragCounter = useRef(0)

  useEffect(() => {
    mountedRef.current = true
    return () => {
      mountedRef.current = false
    }
  }, [])

  // Skills double as slash commands (Claude lists them in the same palette).
  // A missing/older bridge must not break the built-in command list, so a
  // failed load simply leaves the skills group empty.
  useEffect(() => {
    if (!currentSessionId) {
      setSkills([])
      return
    }
    let active = true
    const loadSkills = window.lmcodeAPI.listSkills
    if (typeof loadSkills !== 'function') {
      setSkills([])
      return
    }
    void loadSkills(currentSessionId)
      .then((next) => {
        if (active) setSkills(next)
      })
      .catch(() => {
        if (active) setSkills([])
      })
    return () => {
      active = false
    }
  }, [currentSessionId])

  useEffect(() => {
    if ((autoFocus || currentSessionId) && textareaRef.current) {
      textareaRef.current.focus()
    }
  }, [currentSessionId, autoFocus])

  useEffect(() => {
    attachmentGenerationRef.current += 1
    attachmentsRef.current = []
    setAttachments([])
    setAttachmentError(null)
    setAttachmentLoadCount(0)
    setIsDragging(false)
    dragCounter.current = 0
  }, [currentSessionId])

  const autoGrow = useCallback(() => {
    const ta = textareaRef.current
    if (!ta) return
    ta.style.height = 'auto'
    ta.style.height = Math.min(ta.scrollHeight, 220) + 'px'
  }, [])

  /** Writes the uncontrolled textarea and keeps the draft mirror in sync. */
  const writeDraftText = useCallback((value: string): void => {
    const ta = textareaRef.current
    if (ta) ta.value = value
    draftTextRef.current = value
  }, [])

  // Restore the per-session text draft. The textarea is uncontrolled and
  // ChatPanel remounts the composer keyed by session id, so without this the
  // unsent text would be silently discarded on every session switch.
  useEffect(() => {
    const ta = textareaRef.current
    if (!ta || !currentSessionId) return
    const draft = getComposerDraft(currentSessionId)
    writeDraftText(draft)
    setHasDraft(Boolean(draft.trim()))
    autoGrow()
  }, [currentSessionId, autoGrow, writeDraftText])

  // Save the draft for the outgoing session before switching away or
  // unmounting; the cleanup runs before the restore effect above re-runs.
  // It reads the mirror: by cleanup time React has already detached the DOM
  // ref, so `textareaRef.current` would always be null here.
  useEffect(() => {
    return () => {
      if (currentSessionId) {
        saveComposerDraft(currentSessionId, draftTextRef.current)
      }
    }
  }, [currentSessionId])

  useEffect(() => {
    if (!commandPaletteRequest) return
    const textarea = textareaRef.current
    if (!textarea) return
    writeDraftText('/')
    textarea.setSelectionRange(1, 1)
    setHasDraft(true)
    setSlashQuery('')
    setSlashIndex(0)
    slashDismissedRef.current = null
    setSlashOpen(true)
    setModelMenuOpen(false)
    autoGrow()
    textarea.focus()
    onCommandPaletteRequestConsumed?.(commandPaletteRequest.nonce)
  }, [autoGrow, commandPaletteRequest, onCommandPaletteRequestConsumed, writeDraftText])

  useEffect(() => {
    if (!composerDraftRequest) return
    const textarea = textareaRef.current
    if (!textarea) return
    const next = mergeComposerDraft(textarea.value, composerDraftRequest)
    writeDraftText(next)
    textarea.setSelectionRange(next.length, next.length)
    setHasDraft(Boolean(next.trim()))
    setSlashOpen(false)
    setSlashQuery('')
    setModelMenuOpen(false)
    autoGrow()
    textarea.focus()
    onComposerDraftRequestConsumed?.(composerDraftRequest.nonce)
  }, [autoGrow, composerDraftRequest, onComposerDraftRequestConsumed, writeDraftText])

  // ── Attach a file (shared by drop + file picker) ───────────────────
  const removeAttachment = useCallback((id: string) => {
    const next = attachmentsRef.current.filter((attachment) => attachment.id !== id)
    attachmentsRef.current = next
    setAttachments(next)
    setAttachmentError(null)
  }, [])

  const attachFile = useCallback(
    async (file: File) => {
      const attachmentGeneration = attachmentGenerationRef.current
      const filePath = window.lmcodeAPI.getPathForFile(file) || (file as ElectronFile).path
      if (
        filePath &&
        attachmentsRef.current.some((attachment) => attachment.filePath === filePath)
      ) return
      if (attachmentsRef.current.length >= MAX_PROMPT_ATTACHMENTS) {
        setAttachmentError(`每条消息最多附加 ${MAX_PROMPT_ATTACHMENTS} 个文件`)
        return
      }

      setAttachmentError(null)
      setAttachmentLoadCount((count) => count + 1)
      try {
        let preview: FileAttachmentPreview
        if (filePath) {
          preview = await window.lmcodeAPI.readFileAttachment(filePath)
        } else {
          if (!file.type.startsWith('image/')) {
            throw new Error(`无法读取“${file.name || '剪贴板文件'}”的本地路径`)
          }
          const dataUrl = await fileToDataUrl(file)
          preview = await window.lmcodeAPI.readInlineImageAttachment(
            file.name || defaultPastedImageName(file.type),
            dataUrl,
          )
        }
        if (
          !mountedRef.current ||
          attachmentGeneration !== attachmentGenerationRef.current
        ) return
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
            current.some((item) => item.previewUrl === preview.dataUrl)
        if (isDuplicate || current.length >= MAX_PROMPT_ATTACHMENTS) return
        const next = [...current, attachment]
        attachmentsRef.current = next
        setAttachments(next)
      } catch (error) {
        if (
          !mountedRef.current ||
          attachmentGeneration !== attachmentGenerationRef.current
        ) return
        setAttachmentError(
          formatUserErrorMessage(error, `无法附加“${file.name}”`),
        )
      } finally {
        if (
          mountedRef.current &&
          attachmentGeneration === attachmentGenerationRef.current
        ) {
          setAttachmentLoadCount((count) => Math.max(0, count - 1))
        }
      }
    },
    [],
  )

  // ── Drag-and-drop ──────────────────────────────────────────────────
  const handleDragEnter = useCallback((e: React.DragEvent) => {
    e.preventDefault()
    e.stopPropagation()
    dragCounter.current++
    if (e.dataTransfer.items && e.dataTransfer.items.length > 0) setIsDragging(true)
  }, [])

  const handleDragLeave = useCallback((e: React.DragEvent) => {
    e.preventDefault()
    e.stopPropagation()
    dragCounter.current--
    if (dragCounter.current === 0) setIsDragging(false)
  }, [])

  const handleDragOver = useCallback((e: React.DragEvent) => {
    e.preventDefault()
    e.stopPropagation()
  }, [])

  const handleDrop = useCallback(
    async (e: React.DragEvent) => {
      e.preventDefault()
      e.stopPropagation()
      setIsDragging(false)
      dragCounter.current = 0
      const files = Array.from(e.dataTransfer.files)
      for (const file of files.slice(0, MAX_PROMPT_ATTACHMENTS)) {
        await attachFile(file)
      }
    },
    [attachFile],
  )

  const handleFilePick = useCallback(
    async (e: React.ChangeEvent<HTMLInputElement>) => {
      const files = Array.from(e.target.files ?? [])
      for (const file of files) await attachFile(file)
      e.target.value = ''
    },
    [attachFile],
  )

  const handlePaste = useCallback(
    (event: React.ClipboardEvent<HTMLTextAreaElement>) => {
      const files = filesFromClipboardData(event.clipboardData)
      if (files.length === 0) return
      if (shouldCaptureClipboardFiles(event.clipboardData)) event.preventDefault()
      void (async () => {
        for (const file of files.slice(0, MAX_PROMPT_ATTACHMENTS)) {
          await attachFile(file)
        }
      })()
    },
    [attachFile],
  )

  // ── Slash commands ─────────────────────────────────────────────────
  const skillCandidates = useMemo<SlashCandidate[]>(
    () =>
      skills.map((skill) => ({
        id: `skill:${skill.name}`,
        label: `/${skill.name}`,
        description: skill.description || '技能',
        source: 'skill',
        skillName: skill.name,
      })),
    [skills],
  )

  /**
   * Built-ins first, skills after: the palette paints group headers by source
   * and the highlight walks this exact array, so the two must never interleave.
   */
  const slashMatches = useMemo(
    () => [
      ...rankSlashCommands(BUILTIN_SLASH_COMMANDS, slashQuery),
      ...rankSlashCommands(skillCandidates, slashQuery),
    ],
    [skillCandidates, slashQuery],
  )

  useEffect(() => {
    setSlashIndex(0)
  }, [slashQuery])

  const showNotice = useCallback(
    (content: string, variant: 'notice' | 'error' = 'notice') => {
      if (!currentSessionId) return
      addMessageToSession(currentSessionId, {
        id: `notice_${globalThis.crypto.randomUUID()}`,
        role: 'system',
        content,
        variant,
        timestamp: Date.now(),
      })
    },
    [addMessageToSession, currentSessionId],
  )

  const executeSlashCommand = useCallback(
    async (input: string): Promise<boolean> => {
      const skillCommand = parseSkillSlashCommand(input, skills)
      if (skillCommand !== null) {
        if (!currentSessionId) return true
        if (isStreaming) {
          showNotice('请先停止当前生成再运行技能。', 'error')
          return true
        }
        try {
          await window.lmcodeAPI.activateSkill(currentSessionId, skillCommand.name, skillCommand.args)
        } catch (error) {
          const message = error instanceof Error ? error.message : String(error)
          showNotice(`运行技能 /${skillCommand.name} 失败：${message}`, 'error')
        }
        return true
      }

      const command = parseDesktopSlashCommand(input)
      if (command === null) return false
      if (!currentSessionId) return true
      if (isStreaming && slashCommandBlockedWhileStreaming(command.kind)) {
        showNotice('请先停止当前生成再执行该命令。', 'error')
        return true
      }

      try {
        switch (command.kind) {
          case 'error':
            showNotice(command.message, 'error')
            break
          case 'goal-status': {
            const result = await window.lmcodeAPI.getGoal(currentSessionId)
            showNotice(goalStatusText(result.goal))
            break
          }
          case 'goal-create':
            await window.lmcodeAPI.createGoal(
              currentSessionId,
              command.objective,
              command.replace,
            )
            showNotice(`🎯 目标已设置：${command.objective}`)
            await sendMessage(command.objective)
            break
          case 'goal-pause': {
            const result = await window.lmcodeAPI.getGoal(currentSessionId)
            if (!result.goal) {
              showNotice('🎯 当前没有可暂停的目标。')
              break
            }
            await window.lmcodeAPI.updateGoalStatus(currentSessionId, 'paused')
            showNotice('🎯 目标已暂停。使用 `/goal resume` 恢复。')
            break
          }
          case 'goal-resume': {
            const result = await window.lmcodeAPI.getGoal(currentSessionId)
            if (!result.goal) {
              showNotice('🎯 当前没有可恢复的目标。')
              break
            }
            await window.lmcodeAPI.updateGoalStatus(currentSessionId, 'active')
            showNotice('🎯 目标已恢复。')
            await sendMessage('继续执行当前目标。')
            break
          }
          case 'goal-cancel': {
            const result = await window.lmcodeAPI.getGoal(currentSessionId)
            if (!result.goal) {
              showNotice('🎯 当前没有目标。')
              break
            }
            await window.lmcodeAPI.cancelGoal(currentSessionId)
            showNotice('🎯 目标已取消。')
            break
          }
          case 'plan':
            await window.lmcodeAPI.setPlanMode(currentSessionId, command.enabled)
            showNotice(command.enabled ? '规划模式已开启。' : '规划模式已关闭。')
            break
          case 'compact': {
            showNotice('正在压缩当前会话上下文…')
            // The main process only resolves this once the session reports the
            // real outcome, so the notice never claims a false completion.
            const outcome = await window.lmcodeAPI.compactSession(
              currentSessionId,
              command.instruction,
            )
            const notice = compactionNotice(outcome)
            showNotice(notice.content, notice.variant)
            break
          }
          case 'revoke': {
            await window.lmcodeAPI.undoHistory(currentSessionId, command.count)
            const history = await window.lmcodeAPI.getSessionHistory(currentSessionId)
            setMessagesForSession(currentSessionId, historyToMessages(history))
            showNotice(`已撤销最近 ${command.count} 轮对话。`)
            break
          }
          case 'review-open':
            onOpenGitReview?.()
            break
          case 'review-run':
            await sendMessage(buildDesktopReviewPrompt(command))
            break
          case 'model':
            setModelMenuOpen(true)
            break
          case 'clear': {
            const state = useSessionStore.getState()
            const workDir = state.sessions.find(
              (session) => session.id === currentSessionId,
            )?.workDir
            await createSession(workDir)
            break
          }
          case 'help':
            showNotice(COMMAND_HELP)
            break
        }
      } catch (error) {
        const message = error instanceof Error ? error.message : String(error)
        showNotice(`命令执行失败：${message}`, 'error')
      }
      return true
    },
    [
      createSession,
      currentSessionId,
      isStreaming,
      onOpenGitReview,
      sendMessage,
      setMessagesForSession,
      showNotice,
      skills,
    ],
  )

  const takeComposerCommand = useSessionStore((s) => s.takeComposerCommand)
  const pendingCommand = useSessionStore((s) =>
    currentSessionId ? s.pendingComposerCommands[currentSessionId] : undefined,
  )

  // A slash command picked on the welcome screen arrives right after the
  // session is created — possibly after this composer already mounted, so we
  // subscribe to the slot instead of taking it once on mount.
  useEffect(() => {
    if (!currentSessionId || !pendingCommand) return
    const pending = takeComposerCommand(currentSessionId)
    if (!pending) return
    if (pending.kind === 'skill') {
      void window.lmcodeAPI
        .activateSkill(currentSessionId, pending.name)
        .catch((error: unknown) => {
          const message = error instanceof Error ? error.message : String(error)
          showNotice(`技能启动失败：${message}`, 'error')
        })
      return
    }
    void executeSlashCommand(pending.text).then((handled) => {
      if (!handled) {
        void sendMessage(pending.text, [])
      }
    })
  }, [
    currentSessionId,
    executeSlashCommand,
    pendingCommand,
    sendMessage,
    showNotice,
    takeComposerCommand,
  ])

  // ── Send / Cancel ──────────────────────────────────────────────────
  const handleSend = useCallback((delivery: 'default' | 'steer' = 'default') => {
    const ta = textareaRef.current
    if (!ta) return
    const text = ta.value
    const pendingAttachments = attachmentsRef.current
    if ((!text.trim() && pendingAttachments.length === 0) || attachmentLoadCount > 0) return
    const isSlashCommand =
      parseSkillSlashCommand(text, skills) !== null || parseDesktopSlashCommand(text) !== null
    if (isSlashCommand && pendingAttachments.length > 0) {
      setAttachmentError('斜杠命令不能携带附件，请先移除附件或发送普通消息')
      return
    }
    writeDraftText('')
    ta.style.height = 'auto'
    setHasDraft(false)
    setSlashOpen(false)
    setSlashQuery('')
    setAttachmentError(null)
    attachmentsRef.current = []
    setAttachments([])
    if (currentSessionId) clearComposerDraft(currentSessionId)
    if (isSlashCommand) {
      void executeSlashCommand(text)
    } else if (isStreaming && delivery === 'steer') {
      void steerMessage(text, pendingAttachments)
    } else if (isStreaming) {
      queueMessage(text, pendingAttachments)
    } else {
      void sendMessage(text, pendingAttachments)
    }
  }, [
    attachmentLoadCount,
    currentSessionId,
    executeSlashCommand,
    isStreaming,
    queueMessage,
    sendMessage,
    skills,
    steerMessage,
  ])

  const handleInput = useCallback(() => {
    const ta = textareaRef.current
    if (!ta) return
    draftTextRef.current = ta.value
    setHasDraft(Boolean(ta.value.trim()))
    autoGrow()
    const palette = resolveSlashPalette(
      ta.value,
      ta.selectionStart,
      slashDismissedRef.current,
    )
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
  }, [autoGrow, slashOpen])

  /** Tab completes, Enter runs (or inserts `/goal ` so the argument can be typed). */
  const acceptSlash = useCallback(
    (candidate: SlashCandidate, mode: SlashAcceptMode) => {
      const action = resolveSlashAccept(candidate, mode)
      const ta = textareaRef.current
      setSlashOpen(false)
      setSlashQuery('')
      slashDismissedRef.current = null
      slashTokenRef.current = ''

      if (action.kind === 'complete') {
        writeDraftText(action.text)
        setHasDraft(Boolean(action.text.trim()))
        ta?.setSelectionRange(action.text.length, action.text.length)
        autoGrow()
        ta?.focus()
        return
      }

      if (attachmentsRef.current.length > 0) {
        setAttachmentError('斜杠命令不能携带附件，请先移除附件或发送普通消息')
        ta?.focus()
        return
      }

      if (action.kind === 'skill') {
        if (isStreaming) {
          showNotice('请先停止当前生成再运行技能。', 'error')
          ta?.focus()
          return
        }
        writeDraftText('')
        setHasDraft(false)
        if (ta) ta.style.height = 'auto'
        if (currentSessionId) clearComposerDraft(currentSessionId)
        ta?.focus()
        if (!currentSessionId) return
        void window.lmcodeAPI
          .activateSkill(currentSessionId, action.name)
          .catch((error: unknown) => {
            const message = error instanceof Error ? error.message : String(error)
            showNotice(`技能启动失败：${message}`, 'error')
          })
        return
      }

      writeDraftText('')
      setHasDraft(false)
      if (ta) ta.style.height = 'auto'
      if (currentSessionId) clearComposerDraft(currentSessionId)
      ta?.focus()
      void executeSlashCommand(action.command)
    },
    [autoGrow, currentSessionId, executeSlashCommand, isStreaming, showNotice, writeDraftText],
  )

  const handleKeyDown = useCallback(
    (e: React.KeyboardEvent<HTMLTextAreaElement>) => {
      if (slashOpen) {
        if (shouldHandleSlashKeys(slashOpen, slashMatches.length)) {
          const highlighted = slashMatches[clampSlashIndex(slashIndex, slashMatches.length)]
          if (e.key === 'ArrowDown') {
            e.preventDefault()
            setSlashIndex((index) => moveSlashIndex(index, 1, slashMatches.length))
            return
          }
          if (e.key === 'ArrowUp') {
            e.preventDefault()
            setSlashIndex((index) => moveSlashIndex(index, -1, slashMatches.length))
            return
          }
          if (e.key === 'Tab') {
            e.preventDefault()
            if (highlighted) acceptSlash(highlighted, 'complete')
            return
          }
          if (e.key === 'Enter' && !e.shiftKey) {
            if (isImeConfirmKey(e)) return
            e.preventDefault()
            if (highlighted) acceptSlash(highlighted, 'run')
            return
          }
        }
        if (e.key === 'Escape') {
          e.preventDefault()
          slashDismissedRef.current = slashTokenRef.current || null
          setSlashOpen(false)
          setSlashQuery('')
          return
        }
      }
      if (e.key === 'Enter' && !e.shiftKey) {
        if (isImeConfirmKey(e)) return
        e.preventDefault()
        handleSend(isStreaming && (e.ctrlKey || e.metaKey) ? 'steer' : 'default')
      }
    },
    [acceptSlash, handleSend, isStreaming, slashIndex, slashMatches, slashOpen],
  )

  const canSend = hasDraft || attachments.length > 0
  const isAttaching = attachmentLoadCount > 0

  if (!currentSessionId) return null

  return (
    <div
      className="relative"
      onDragEnter={handleDragEnter}
      onDragLeave={handleDragLeave}
      onDragOver={handleDragOver}
      onDrop={handleDrop}
    >
      {/* Drag overlay */}
      {isDragging && (
        <div className="absolute inset-0 z-50 flex items-center justify-center rounded-2xl border-2 border-dashed border-[var(--lm-accent)] bg-[var(--lm-accent-soft)] backdrop-blur-sm">
          <div className="flex flex-col items-center gap-2 text-[var(--lm-accent-text)]">
            <FileUp size={32} strokeWidth={1.5} />
            <span className="text-sm font-medium">释放文件以添加附件</span>
          </div>
        </div>
      )}

      {/* Slash palette: opens as soon as the message starts with "/". */}
      {slashOpen && (
        <SlashCommandsDialog
          matches={slashMatches}
          selectedIndex={clampSlashIndex(slashIndex, slashMatches.length)}
          query={slashQuery}
          onHover={setSlashIndex}
          onSelect={(candidate) => acceptSlash(candidate, 'run')}
        />
      )}

      {queuedMessages.length > 0 && (
        <div className="mb-2 overflow-hidden rounded-xl border border-[var(--lm-border)] bg-[var(--lm-bg-elevated)] shadow-[var(--lm-shadow-soft)]">
          <div className="flex items-center gap-1.5 border-b border-[var(--lm-border)] px-3 py-1.5 text-[10px] font-medium text-[var(--lm-text-muted)]">
            <ArrowDown size={11} />
            待发送队列 · {queuedMessages.length}
            <span className="ml-auto font-normal">
              {currentSessionId && isQueueDrainPaused(currentSessionId)
                ? '已停止，发送或再排队后继续'
                : '回合结束后自动发送'}
            </span>
          </div>
          <div className="max-h-32 overflow-y-auto">
            {queuedMessages.map((message, index) => (
              <div
                key={message.id}
                className="flex items-center gap-1 border-b border-[var(--lm-border)] px-2 py-1.5 last:border-b-0"
              >
                <span className="w-5 shrink-0 text-center font-mono text-[9px] text-[var(--lm-text-muted)]">
                  {index + 1}
                </span>
                <input
                  value={message.text}
                  placeholder={message.attachments.length > 0 ? '仅发送附件' : undefined}
                  onChange={(event) => {
                    if (currentSessionId) {
                      updateQueuedMessage(currentSessionId, message.id, event.target.value)
                    }
                  }}
                  className="min-w-0 flex-1 bg-transparent text-[11px] text-[var(--lm-text-secondary)]"
                  aria-label={`编辑队列消息 ${index + 1}`}
                />
                {message.attachments.length > 0 && (
                  <span
                    className="flex shrink-0 items-center gap-1 rounded-full bg-[var(--lm-bg-hover)] px-1.5 py-0.5 text-[9px] text-[var(--lm-text-muted)]"
                    title={message.attachments.map((attachment) => attachment.name).join('、')}
                  >
                    <Paperclip size={9} />
                    {message.attachments.length}
                  </span>
                )}
                <button
                  type="button"
                  onClick={() => currentSessionId && moveQueuedMessage(currentSessionId, message.id, -1)}
                  disabled={index === 0}
                  className="rounded p-1 text-[var(--lm-text-muted)] hover:bg-[var(--lm-bg-hover)] disabled:opacity-25"
                  title="上移"
                  aria-label={`上移队列消息 ${index + 1}`}
                >
                  <ChevronUp size={12} />
                </button>
                <button
                  type="button"
                  onClick={() => currentSessionId && moveQueuedMessage(currentSessionId, message.id, 1)}
                  disabled={index === queuedMessages.length - 1}
                  className="rounded p-1 text-[var(--lm-text-muted)] hover:bg-[var(--lm-bg-hover)] disabled:opacity-25"
                  title="下移"
                  aria-label={`下移队列消息 ${index + 1}`}
                >
                  <ChevronDown size={12} />
                </button>
                <button
                  type="button"
                  onClick={() => currentSessionId && removeQueuedMessage(currentSessionId, message.id)}
                  className="rounded p-1 text-[var(--lm-text-muted)] hover:bg-[var(--lm-bg-hover)] hover:text-[var(--lm-error)]"
                  title="移除"
                  aria-label={`移除队列消息 ${index + 1}`}
                >
                  <X size={12} />
                </button>
              </div>
            ))}
          </div>
        </div>
      )}

      <div
        data-ui="composer"
        className="lm-composer-surface"
      >
        {attachments.length > 0 && (
          <div className="px-3 pt-3">
            <AttachmentStrip attachments={attachments} onRemove={removeAttachment} />
          </div>
        )}
        {(attachmentError || isAttaching) && (
          <div
            className={`px-4 pt-2 text-[10px] ${
              attachmentError ? 'text-[var(--lm-error)]' : 'text-[var(--lm-text-muted)]'
            }`}
            role={attachmentError ? 'alert' : 'status'}
          >
            {attachmentError ?? '正在读取附件…'}
          </div>
        )}
        <textarea
          ref={textareaRef}
          data-lm-composer="true"
          onInput={handleInput}
          onKeyDown={handleKeyDown}
          onCompositionEnd={noteCompositionEnd}
          onPaste={handlePaste}
          placeholder={
            isStreaming
              ? '继续输入…（Enter 排队，Ctrl+Enter 立即转向）'
              : '给 LMCODE 发消息…  输入 / 查看命令'
          }
          rows={1}
          className="block max-h-[220px] w-full resize-none bg-transparent px-4 pt-3.5 pb-2.5 text-[16px] leading-[1.55] text-[var(--lm-text-primary)] placeholder-[var(--lm-text-muted)] outline-none"
        />

        {/* Toolbar */}
        <div className="flex items-center gap-1.5 px-2.5 pb-2.5 pt-0.5">
          <button
            type="button"
            onClick={() => fileInputRef.current?.click()}
            disabled={isAttaching || attachments.length >= MAX_PROMPT_ATTACHMENTS}
            className="flex h-7 w-7 items-center justify-center rounded-lg text-[var(--lm-text-muted)] transition-colors hover:bg-[var(--lm-bg-hover)] hover:text-[var(--lm-text-secondary)]"
            title="附加文件（文本、图片、Excel、Word、PDF）"
            aria-label="附加文件（文本、图片、Excel、Word、PDF）"
          >
            <Paperclip size={16} />
          </button>

          <ProjectPicker display="name" />
          <ModelSwitcher open={modelMenuOpen} onOpenChange={setModelMenuOpen} />
          <ThinkingSwitcher />

          <div className="flex-1" />

          {isStreaming ? (
            <div className="flex items-center gap-1.5">
              <span className="hidden text-[9px] text-[var(--lm-text-muted)] sm:inline">
                Ctrl+Enter 转向
              </span>
              <button
                type="button"
                onClick={() => handleSend()}
                disabled={!canSend || isAttaching}
                className="flex h-[34px] w-[34px] items-center justify-center rounded-lg bg-[var(--lm-accent)] text-[var(--lm-accent-fg)] transition-colors duration-150 hover:bg-[var(--lm-accent-hover)] disabled:bg-[var(--lm-bg-active)] disabled:text-[var(--lm-text-muted)]"
                title="加入待发送队列"
                aria-label="加入待发送队列"
              >
                <ArrowUp size={17} strokeWidth={2.4} />
              </button>
              <button
                type="button"
                onClick={cancel}
                className="flex h-[34px] w-[34px] items-center justify-center rounded-lg bg-[var(--lm-bg-active)] text-[var(--lm-text-secondary)] transition-colors duration-150 hover:bg-[var(--lm-error)] hover:text-white"
                title="停止"
                aria-label="停止生成"
              >
                <Square size={14} fill="currentColor" />
              </button>
            </div>
          ) : (
            <button
              type="button"
              onClick={() => handleSend()}
              disabled={!canSend || isAttaching}
              className="flex h-[34px] w-[34px] items-center justify-center rounded-lg bg-[var(--lm-accent)] text-[var(--lm-accent-fg)] transition-colors duration-150 hover:bg-[var(--lm-accent-hover)] disabled:bg-[var(--lm-bg-active)] disabled:text-[var(--lm-text-muted)]"
              title="发送"
              aria-label="发送消息"
            >
              <ArrowUp size={17} strokeWidth={2.4} />
            </button>
          )}
        </div>
      </div>

      <input
        ref={fileInputRef}
        type="file"
        multiple
        className="hidden"
        onChange={handleFilePick}
      />
    </div>
  )
}
