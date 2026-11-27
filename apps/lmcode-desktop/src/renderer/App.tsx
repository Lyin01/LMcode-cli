import { lazy, Suspense, useEffect, useCallback, useRef, useState } from 'react'
import { useSessionStore } from '@/stores/session-store'
import { useTaskStore } from '@/stores/task-store'
import { useSubagentStore } from '@/stores/subagent-store'
import { useConfigStore } from '@/stores/config-store'
import { useEvents } from '@/hooks/useEvents'
import { useInbox } from '@/hooks/useInbox'
import { useArtifacts } from '@/hooks/useArtifacts'
import { Sidebar } from '@/components/Sidebar'
import { TopBar } from '@/components/TopBar'
import { ChatPanel } from '@/components/ChatPanel'
import { WelcomeScreen } from '@/components/WelcomeScreen'
import { ApprovalDialog } from '@/components/dialogs/ApprovalDialog'
import { QuestionDialog } from '@/components/dialogs/QuestionDialog'
import { ArtifactPanel } from '@/components/ArtifactPanel'
import { ErrorBoundary } from '@/components/ErrorBoundary'
import { UsageFooter } from '@/components/UsageFooter'

const RemoteConnectDialog = lazy(() =>
  import('@/components/dialogs/RemoteConnectDialog').then((m) => ({ default: m.RemoteConnectDialog })),
)
const SettingsPanel = lazy(() =>
  import('@/components/SettingsPanel').then((m) => ({ default: m.SettingsPanel })),
)
const MemoryBrowser = lazy(() =>
  import('@/components/MemoryBrowser').then((m) => ({ default: m.MemoryBrowser })),
)
const TasksPanel = lazy(() =>
  import('@/components/TasksPanel').then((m) => ({ default: m.TasksPanel })),
)
const ExtensionsPanel = lazy(() =>
  import('@/components/ExtensionsPanel').then((m) => ({ default: m.ExtensionsPanel })),
)
const GitReviewPanel = lazy(() =>
  import('@/components/GitReviewPanel').then((m) => ({ default: m.GitReviewPanel })),
)
const TerminalPanel = lazy(() =>
  import('@/components/TerminalPanel').then((m) => ({ default: m.TerminalPanel })),
)
const WorktreesPanel = lazy(() =>
  import('@/components/WorktreesPanel').then((m) => ({ default: m.WorktreesPanel })),
)
const SubagentsPanel = lazy(() =>
  import('@/components/SubagentsPanel').then((m) => ({ default: m.SubagentsPanel })),
)
const AutomationsPanel = lazy(() =>
  import('@/components/AutomationsPanel').then((m) => ({ default: m.AutomationsPanel })),
)
const InboxPanel = lazy(() =>
  import('@/components/InboxPanel').then((m) => ({ default: m.InboxPanel })),
)
const PurgePanel = lazy(() =>
  import('@/components/PurgePanel').then((m) => ({ default: m.PurgePanel })),
)
const KeyboardShortcutsPanel = lazy(() =>
  import('@/components/KeyboardShortcutsPanel').then((m) => ({ default: m.KeyboardShortcutsPanel })),
)
import { applyTheme, getStoredTheme, type ThemePref } from '@/lib/theme'
import { summarizeUsage } from '@/lib/usage'
import { historyToMessages } from '@/lib/history'
import { isNoProjectWorkDir } from '@/lib/projects'
import type { SessionInfo } from '@/types'
import { isThinkingEffort } from '@/lib/thinking'
import { registerPermissionModeShortcut } from '@/lib/permission-shortcut'
import { getStoredSidebarOpen, setStoredSidebarOpen } from '@/lib/sidebar-preference'
import {
  getAdjacentConversationIds,
  type CommandPaletteRequest,
  type ComposerDraftRequest,
  type ConversationFindRequest,
  type RenameConversationRequest,
} from '@/lib/menu-command'
import type { DesktopMenuCommand } from '../shared/menu-types'
import { nextPermissionMode } from '../shared/permission-mode'

function appendMenuNotice(sessionId: string, content: string, isError = false): void {
  useSessionStore.getState().addMessageToSession(sessionId, {
    id: `menu_notice_${globalThis.crypto.randomUUID()}`,
    role: 'system',
    content,
    variant: isError ? 'error' : 'notice',
    timestamp: Date.now(),
  })
}

type ActivePanel =
  | 'settings'
  | 'remote-connect'
  | 'memory'
  | 'tasks'
  | 'extensions'
  | 'git-review'
  | 'terminal'
  | 'worktrees'
  | 'subagents'
  | 'automations'
  | 'inbox'
  | 'purge'
  | 'keyboard-shortcuts'

/**
 * Horizontal space each right-side drawer occupies. The main column reserves
 * the same width while such a panel is open, so the transcript re-centres in
 * the visible area instead of being clipped behind the drawer. Wide drawers
 * (git review) are capped at 45% of the window and fall back to overlaying.
 */
const DRAWER_WIDTH: Partial<Record<ActivePanel, number>> = {
  memory: 420,
  extensions: 420,
  inbox: 400,
  purge: 560,
  subagents: 440,
  worktrees: 440,
  automations: 500,
  'git-review': 1040,
}

export default function App() {
  const loadConfig = useConfigStore((s) => s.loadConfig)
  const currentSessionId = useSessionStore((s) => s.currentSessionId)
  // Identity of the session list (not token counters) so agent.status.updated
  // does not re-render the whole shell on every usage tick.
  const conversationOrderKey = useSessionStore((s) =>
    s.sessions.map((session) => session.id).join('\n'),
  )
  const messageCount = useSessionStore((s) => s.messages.length)
  const setSessions = useSessionStore((s) => s.setSessions)
  const createSession = useSessionStore((s) => s.createSession)

  const [activePanel, setActivePanel] = useState<ActivePanel | null>(null)
  const [terminalMounted, setTerminalMounted] = useState(false)
  const [windowWidth, setWindowWidth] = useState(() => window.innerWidth)
  const [sidebarOpen, setSidebarOpen] = useState(() => getStoredSidebarOpen())

  useEffect(() => {
    if (activePanel === 'terminal') setTerminalMounted(true)
  }, [activePanel])

  useEffect(() => {
    const onResize = (): void => setWindowWidth(window.innerWidth)
    window.addEventListener('resize', onResize)
    return () => window.removeEventListener('resize', onResize)
  }, [])
  const [theme, setThemeState] = useState<ThemePref>(() => getStoredTheme())
  const [searchRequestNonce, setSearchRequestNonce] = useState(0)
  const [renameRequest, setRenameRequest] = useState<RenameConversationRequest | null>(null)
  const [findRequest, setFindRequest] = useState<ConversationFindRequest | null>(null)
  const [commandPaletteRequest, setCommandPaletteRequest] =
    useState<CommandPaletteRequest | null>(null)
  const [composerDraftRequest, setComposerDraftRequest] =
    useState<ComposerDraftRequest | null>(null)
  const menuRequestNonceRef = useRef(0)
  const permissionSwitchingRef = useRef(false)

  useEvents()
  useInbox()
  useArtifacts()

  // Apply stored theme once on mount (index.html already set the attribute,
  // this keeps React state and the document in sync).
  useEffect(() => {
    applyTheme(theme)
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [])

  useEffect(() => {
    setStoredSidebarOpen(sidebarOpen)
  }, [sidebarOpen])

  // Shift+Tab is an application shortcut, so listen once at the window capture
  // phase instead of relying on whichever control currently owns focus.
  useEffect(() => {
    return registerPermissionModeShortcut(window, () => {
      if (permissionSwitchingRef.current) return
      permissionSwitchingRef.current = true

      const state = useSessionStore.getState()
      const sessionId = state.currentSessionId
      void state.setPermissionPreference(nextPermissionMode(state.permissionPreference))
        .catch((error: unknown) => {
          if (sessionId === null) return
          const message = error instanceof Error ? error.message : String(error)
          appendMenuNotice(sessionId, `权限模式切换失败：${message}`, true)
        })
        .finally(() => {
          permissionSwitchingRef.current = false
        })
    })
  }, [])

  const setTheme = useCallback((next: ThemePref) => {
    setThemeState(next)
    applyTheme(next)
  }, [])

  const nextMenuRequestNonce = useCallback((): number => {
    menuRequestNonceRef.current += 1
    return menuRequestNonceRef.current
  }, [])

  const handleRenameRequestConsumed = useCallback((nonce: number) => {
    setRenameRequest((current) => current?.nonce === nonce ? null : current)
  }, [])

  const handleCommandPaletteRequestConsumed = useCallback((nonce: number) => {
    setCommandPaletteRequest((current) => current?.nonce === nonce ? null : current)
  }, [])

  const handleComposerDraftRequestConsumed = useCallback((nonce: number) => {
    setComposerDraftRequest((current) => current?.nonce === nonce ? null : current)
  }, [])

  const handleAddReviewCommentsToChat = useCallback((text: string) => {
    setComposerDraftRequest({
      nonce: nextMenuRequestNonce(),
      text,
      mode: 'append',
    })
  }, [nextMenuRequestNonce])

  useEffect(() => {
    const state = useSessionStore.getState()
    const adjacent = getAdjacentConversationIds(state.sessions, state.currentSessionId)
    window.lmcodeAPI.updateMenuState({
      hasActiveSession: state.currentSessionId !== null,
      canFindInConversation: state.currentSessionId !== null && messageCount > 0,
      sidebarOpen,
      canGoPrevious: adjacent.previousId !== null,
      canGoNext: adjacent.nextId !== null,
    })
  }, [conversationOrderKey, currentSessionId, messageCount, sidebarOpen])

  // Load config on mount
  useEffect(() => {
    void loadConfig()
  }, [loadConfig])

  // Resolve the no-project sentinel directory once so the UI can recognize
  // sessions that are not tied to a project.
  useEffect(() => {
    void window.lmcodeAPI.getNoProjectWorkDir()
      .then((workDir) => {
        if (typeof workDir === 'string' && workDir.trim()) {
          useSessionStore.getState().setNoProjectWorkDir(workDir)
        }
      })
      .catch(() => {})
  }, [])

  // Re-hydrate a session's conversation from disk whenever it becomes active
  // (selecting it, or after an app restart) so messages don't vanish.
  useEffect(() => {
    if (!currentSessionId) return
    let cancelled = false
    void (async () => {
      try {
        // The store tracks which sessions were already hydrated — a slow
        // fetch must not be dropped just because the user typed (or a live
        // event landed) while it was in flight, and must never run twice.
        if (useSessionStore.getState().hydratedSessions[currentSessionId]) return
        const raw = await window.lmcodeAPI.getSessionHistory(currentSessionId)
        if (cancelled) return
        const mapped = historyToMessages(raw as unknown[])
        useSessionStore.getState().hydrateSessionHistory(currentSessionId, mapped)
      } catch (err) {
        if (cancelled) return
        console.error('Failed to load session history:', err)
        const message = err instanceof Error ? err.message : String(err)
        useSessionStore.getState().addMessageToSession(currentSessionId, {
          id: `msg_history_err_${Date.now()}`,
          role: 'system',
          variant: 'error',
          content: `无法加载会话历史：${message}`,
          timestamp: Date.now(),
        })
      }
    })()
    return () => {
      cancelled = true
    }
  }, [currentSessionId])

  useEffect(() => {
    if (!currentSessionId) return
    let cancelled = false
    void window.lmcodeAPI.getSessionStatus(currentSessionId)
      .then((status) => {
        if (!cancelled && useSessionStore.getState().currentSessionId === currentSessionId) {
          const thinkingLevel = isThinkingEffort(status.thinkingLevel)
            ? status.thinkingLevel
            : useSessionStore.getState().thinkingLevel
          const state = useSessionStore.getState()
          state.updateSessionStatus({
            model: status.model,
            thinkingLevel,
            permission: status.permission,
            contextTokens: status.contextTokens,
            maxContextTokens: status.maxContextTokens,
            usage: summarizeUsage(status.usage),
          })
          void state.applyPermissionPreference(currentSessionId).catch((error: unknown) => {
            if (cancelled) return
            const message = error instanceof Error ? error.message : String(error)
            appendMenuNotice(currentSessionId, `无法应用全局权限模式：${message}`, true)
          })
        }
      })
      .catch(() => {})
    return () => {
      cancelled = true
    }
  }, [currentSessionId])

  // Rehydrate persisted background work when switching sessions. Live events
  // continue updating the same stores after this snapshot is applied.
  useEffect(() => {
    if (!currentSessionId) return
    let cancelled = false
    void window.lmcodeAPI.listBackgroundTasks(currentSessionId)
      .then((tasks) => {
        if (cancelled) return
        const taskStore = useTaskStore.getState()
        for (const task of tasks) taskStore.addOrUpdateTask(currentSessionId, task)
        useSubagentStore.getState().hydrateTasks(currentSessionId, tasks)
      })
      .catch(() => {})
    return () => {
      cancelled = true
    }
  }, [currentSessionId])

  // Load sessions on mount
  useEffect(() => {
    void (async () => {
      try {
        const rawSessions = await window.lmcodeAPI.listSessions()
        const thinkingLevel = useSessionStore.getState().thinkingLevel
        const mapped: SessionInfo[] = rawSessions.map((s) => ({
          id: s.id,
          title: s.title,
          lastPrompt: s.lastPrompt,
          workDir: s.workDir,
          createdAt: s.createdAt,
          updatedAt: s.updatedAt,
          thinkingLevel,
          permission: 'manual',
          contextTokens: 0,
          maxContextTokens: 128000,
          isStreaming: false,
        }))
        setSessions(mapped)

        // Deliberately do NOT auto-resume the most recent session: launch
        // lands on the welcome screen, and the sidebar remains the way to
        // pick a previous conversation.
      } catch (err) {
        console.error('Failed to load sessions:', err)
      }
    })()
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [])

  const handleOpenSettings = useCallback(() => {
    setActivePanel('settings')
  }, [])

  const handleOpenRemote = useCallback(() => {
    setActivePanel('remote-connect')
  }, [])

  const handleOpenMemory = useCallback(() => {
    setActivePanel('memory')
  }, [])

  const handleOpenExtensions = useCallback(() => {
    setActivePanel('extensions')
  }, [])

  const handleOpenKeyboardShortcuts = useCallback(() => {
    setActivePanel('keyboard-shortcuts')
  }, [])

  const handleToggleTasks = useCallback(() => {
    setActivePanel((current) => current === 'tasks' ? null : 'tasks')
  }, [])

  const handleOpenGitReview = useCallback(() => {
    // No-project sessions live in the sentinel workspace, which is not a git
    // repository — the review/worktree surfaces stay closed for them.
    const store = useSessionStore.getState()
    const current = store.sessions.find((s) => s.id === store.currentSessionId)
    if (isNoProjectWorkDir(current?.workDir, store.noProjectWorkDir)) return
    setActivePanel('git-review')
  }, [])

  const handleOpenTerminal = useCallback(() => {
    setActivePanel('terminal')
  }, [])

  const handleOpenWorktrees = useCallback(() => {
    const store = useSessionStore.getState()
    const current = store.sessions.find((s) => s.id === store.currentSessionId)
    if (isNoProjectWorkDir(current?.workDir, store.noProjectWorkDir)) return
    setActivePanel('worktrees')
  }, [])

  const handleOpenSubagents = useCallback(() => {
    setActivePanel('subagents')
  }, [])

  const handleOpenAutomations = useCallback(() => {
    setActivePanel('automations')
  }, [])

  const handleOpenInbox = useCallback(() => {
    setActivePanel((current) => current === 'inbox' ? null : 'inbox')
  }, [])

  const handleMenuCommand = useCallback(
    (command: DesktopMenuCommand): void => {
      const state = useSessionStore.getState()
      switch (command) {
        case 'new-conversation': {
          // Land on the welcome screen; the session is created when the first
          // message is submitted there.
          state.clearCurrentSession()
          setActivePanel(null)
          break
        }
        case 'open-project':
          setActivePanel(null)
          void createSession().catch((error: unknown) => {
            console.error('Failed to create session:', error)
          })
          break
        case 'rename-conversation':
          if (state.currentSessionId !== null) {
            setSidebarOpen(true)
            setRenameRequest({
              sessionId: state.currentSessionId,
              nonce: nextMenuRequestNonce(),
            })
          }
          break
        case 'export-conversation':
          if (state.currentSessionId !== null) {
            const sessionId = state.currentSessionId
            void window.lmcodeAPI.exportSession(sessionId).then(
              (zipPath) => appendMenuNotice(sessionId, `会话已导出到：\n\n\`${zipPath}\``),
              (error: unknown) =>
                appendMenuNotice(
                  sessionId,
                  `导出会话失败：${error instanceof Error ? error.message : String(error)}`,
                  true,
                ),
            )
          }
          break
        case 'show-settings':
          handleOpenSettings()
          break
        case 'show-remote':
          handleOpenRemote()
          break
        case 'find-in-conversation':
          setFindRequest({ action: 'open', nonce: nextMenuRequestNonce() })
          break
        case 'find-next':
          setFindRequest({ action: 'next', nonce: nextMenuRequestNonce() })
          break
        case 'find-previous':
          setFindRequest({ action: 'previous', nonce: nextMenuRequestNonce() })
          break
        case 'search-conversations':
          setSidebarOpen(true)
          setSearchRequestNonce(nextMenuRequestNonce())
          break
        case 'show-command-palette':
          setCommandPaletteRequest({ nonce: nextMenuRequestNonce() })
          break
        case 'toggle-sidebar':
          setSidebarOpen((open) => !open)
          break
        case 'show-git-review':
          handleOpenGitReview()
          break
        case 'show-terminal':
          handleOpenTerminal()
          break
        case 'show-worktrees':
          handleOpenWorktrees()
          break
        case 'show-subagents':
          handleOpenSubagents()
          break
        case 'show-tasks':
          handleToggleTasks()
          break
        case 'show-automations':
          handleOpenAutomations()
          break
        case 'show-extensions':
          handleOpenExtensions()
          break
        case 'show-memory':
          handleOpenMemory()
          break
        case 'previous-conversation':
        case 'next-conversation': {
          const adjacent = getAdjacentConversationIds(state.sessions, state.currentSessionId)
          const targetId =
            command === 'previous-conversation' ? adjacent.previousId : adjacent.nextId
          if (targetId !== null) state.selectSession(targetId)
          break
        }
        case 'toggle-theme':
          setTheme(theme === 'dark' ? 'light' : 'dark')
          break
        case 'show-keyboard-shortcuts':
          setActivePanel('keyboard-shortcuts')
          break
        default: {
          const unreachable: never = command
          return unreachable
        }
      }
    },
    [
      createSession,
      handleOpenAutomations,
      handleOpenExtensions,
      handleOpenGitReview,
      handleOpenMemory,
      handleOpenRemote,
      handleOpenSettings,
      handleOpenSubagents,
      handleOpenTerminal,
      handleOpenWorktrees,
      handleToggleTasks,
      nextMenuRequestNonce,
      setTheme,
      theme,
    ],
  )

  useEffect(
    () => window.lmcodeAPI.onMenuCommand(({ command }) => handleMenuCommand(command)),
    [handleMenuCommand],
  )

  const drawerWidth = activePanel ? (DRAWER_WIDTH[activePanel] ?? 0) : 0
  // Reserving space only helps while the drawer is narrow enough to leave a
  // usable column; wide drawers keep overlaying instead of squeezing it.
  const drawerInset = drawerWidth > 0 && drawerWidth <= windowWidth * 0.45 ? drawerWidth : 0

  return (
    <div className="flex h-full w-full flex-col overflow-hidden bg-[var(--lm-bg-base)] text-[var(--lm-text-primary)]">
      <div className="flex min-h-0 w-full flex-1 overflow-hidden">
        <ErrorBoundary name="侧边栏" resetKey={currentSessionId}>
          <Sidebar
            open={sidebarOpen}
            onOpenSettings={handleOpenSettings}
            onOpenMemory={handleOpenMemory}
            onOpenExtensions={handleOpenExtensions}
            searchRequestNonce={searchRequestNonce}
            renameRequest={renameRequest}
            onRenameRequestConsumed={handleRenameRequestConsumed}
          />
        </ErrorBoundary>

        <div
          className="flex min-w-0 flex-1 flex-col overflow-hidden transition-[padding] duration-200 ease-out"
          style={{ paddingRight: drawerInset || undefined }}
        >
          <ErrorBoundary name="顶栏" resetKey={currentSessionId}>
            <TopBar
              sidebarOpen={sidebarOpen}
              onToggleSidebar={() => setSidebarOpen((v) => !v)}
              canFindInConversation={messageCount > 0}
              onConversationCommand={handleMenuCommand}
              onOpenInbox={handleOpenInbox}
              onOpenTasks={handleToggleTasks}
              onOpenGitReview={handleOpenGitReview}
              onOpenTerminal={handleOpenTerminal}
              onOpenWorktrees={handleOpenWorktrees}
              onOpenSubagents={handleOpenSubagents}
              onOpenAutomations={handleOpenAutomations}
              onOpenSettings={handleOpenSettings}
              onOpenRemote={handleOpenRemote}
              onOpenPurge={() => setActivePanel((panel) => (panel === 'purge' ? null : 'purge'))}
              theme={theme}
              onToggleTheme={() => setTheme(theme === 'dark' ? 'light' : 'dark')}
            />
          </ErrorBoundary>

          {currentSessionId ? (
            <ErrorBoundary name="对话" resetKey={currentSessionId}>
              <ChatPanel
                onOpenGitReview={handleOpenGitReview}
                findRequest={findRequest}
                commandPaletteRequest={commandPaletteRequest}
                composerDraftRequest={composerDraftRequest}
                onCommandPaletteRequestConsumed={handleCommandPaletteRequestConsumed}
                onComposerDraftRequestConsumed={handleComposerDraftRequestConsumed}
              />
            </ErrorBoundary>
          ) : (
            <ErrorBoundary name="欢迎">
              <WelcomeScreen />
            </ErrorBoundary>
          )}
        </div>

        {/* Overlays — lazily loaded and mounted only when opened to keep startup lean */}
        <Suspense fallback={null}>
          {activePanel === 'settings' && (
            <ErrorBoundary name="设置" resetKey={activePanel} onClose={() => setActivePanel(null)}>
              <SettingsPanel
                open
                onClose={() => setActivePanel(null)}
                onOpenExtensions={handleOpenExtensions}
                onOpenKeyboardShortcuts={handleOpenKeyboardShortcuts}
                theme={theme}
                onThemeChange={setTheme}
              />
            </ErrorBoundary>
          )}
          {activePanel === 'memory' && (
            <ErrorBoundary name="记忆库" resetKey={activePanel} onClose={() => setActivePanel(null)}>
              <MemoryBrowser open onClose={() => setActivePanel(null)} />
            </ErrorBoundary>
          )}
          {activePanel === 'tasks' && (
            <ErrorBoundary name="任务" resetKey={activePanel} onClose={() => setActivePanel(null)}>
              <TasksPanel open onClose={() => setActivePanel(null)} />
            </ErrorBoundary>
          )}
          {activePanel === 'extensions' && (
            <ErrorBoundary name="扩展" resetKey={activePanel} onClose={() => setActivePanel(null)}>
              <ExtensionsPanel open onClose={() => setActivePanel(null)} />
            </ErrorBoundary>
          )}
          {activePanel === 'git-review' && (
            <ErrorBoundary name="Git 审查" resetKey={activePanel} onClose={() => setActivePanel(null)}>
              <GitReviewPanel
                open
                onClose={() => setActivePanel(null)}
                onAddCommentsToChat={handleAddReviewCommentsToChat}
              />
            </ErrorBoundary>
          )}
          {terminalMounted && (
            <ErrorBoundary name="终端" resetKey={activePanel} onClose={() => setActivePanel(null)}>
              <TerminalPanel open={activePanel === 'terminal'} onClose={() => setActivePanel(null)} />
            </ErrorBoundary>
          )}
          {activePanel === 'worktrees' && (
            <ErrorBoundary name="Worktrees" resetKey={activePanel} onClose={() => setActivePanel(null)}>
              <WorktreesPanel open onClose={() => setActivePanel(null)} />
            </ErrorBoundary>
          )}
          {activePanel === 'subagents' && (
            <ErrorBoundary name="子代理" resetKey={activePanel} onClose={() => setActivePanel(null)}>
              <SubagentsPanel open onClose={() => setActivePanel(null)} />
            </ErrorBoundary>
          )}
          {activePanel === 'automations' && (
            <ErrorBoundary name="自动化" resetKey={activePanel} onClose={() => setActivePanel(null)}>
              <AutomationsPanel open onClose={() => setActivePanel(null)} />
            </ErrorBoundary>
          )}
          {activePanel === 'inbox' && (
            <ErrorBoundary name="通知中心" resetKey={activePanel} onClose={() => setActivePanel(null)}>
              <InboxPanel open onClose={() => setActivePanel(null)} />
            </ErrorBoundary>
          )}
          {activePanel === 'purge' && (
            <ErrorBoundary name="规则与技能库" resetKey={activePanel} onClose={() => setActivePanel(null)}>
              <PurgePanel open onClose={() => setActivePanel(null)} />
            </ErrorBoundary>
          )}
          {activePanel === 'keyboard-shortcuts' && (
            <ErrorBoundary name="键盘快捷键" resetKey={activePanel} onClose={() => setActivePanel(null)}>
              <KeyboardShortcutsPanel open onClose={() => setActivePanel(null)} />
            </ErrorBoundary>
          )}
          {activePanel === 'remote-connect' && (
            <ErrorBoundary name="远程连接" resetKey={activePanel} onClose={() => setActivePanel(null)}>
              <RemoteConnectDialog open onClose={() => setActivePanel(null)} />
            </ErrorBoundary>
          )}
        </Suspense>

        <ErrorBoundary name="文档审阅" resetKey={currentSessionId}>
          <ArtifactPanel onSendFeedback={handleAddReviewCommentsToChat} />
        </ErrorBoundary>

        {/* Dialogs */}
        <ErrorBoundary name="审批对话框">
          <ApprovalDialog />
        </ErrorBoundary>
        <ErrorBoundary name="提问对话框">
          <QuestionDialog />
        </ErrorBoundary>
      </div>

      <ErrorBoundary name="额度底栏">
        <UsageFooter />
      </ErrorBoundary>
    </div>
  )
}
