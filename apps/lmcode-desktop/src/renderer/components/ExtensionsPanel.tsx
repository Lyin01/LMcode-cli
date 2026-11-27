import { useEffect, useRef, useState, useCallback } from 'react'
import {
  X, Blocks, Zap, Server, RefreshCw, Square, Trash2, Plus,
  Loader2, AlertTriangle, CheckCircle2, Play,
} from 'lucide-react'
import { cn } from '@/lib/utils'
import { createLatestRequestGate } from '@/lib/latest-request'
import { parseStdioCommandLine } from '@/lib/mcp-stdio-command'
import { activateModalPanel } from '@/lib/modal-panel-controller'
import { useSessionStore } from '@/stores/session-store'

interface ExtensionsPanelProps {
  open: boolean
  onClose: () => void
}

type Tab = 'skills' | 'mcp'

/** Server-card selector values: `inherit` clears the policy back to default. */
type McpPolicyChoice = 'inherit' | 'allow' | 'ask' | 'blocked'

const MCP_POLICY_OPTIONS: ReadonlyArray<{ value: McpPolicyChoice; label: string }> = [
  { value: 'inherit', label: '跟随全局' },
  { value: 'allow', label: '全部放行' },
  { value: 'ask', label: '调用前询问' },
  { value: 'blocked', label: '全部阻止' },
]

const SOURCE_LABEL: Record<SkillSummary['source'], string> = {
  builtin: '内置',
  user: '用户',
  extra: '扩展',
  project: '项目',
}

const MCP_STATUS: Record<
  McpServerInfo['status'],
  { label: string; color: string; dot: string }
> = {
  connected: { label: '已连接', color: 'text-[var(--lm-success)]', dot: 'bg-[var(--lm-success)]' },
  pending: { label: '连接中', color: 'text-[var(--lm-warning)]', dot: 'bg-[var(--lm-warning)]' },
  failed: { label: '失败', color: 'text-[var(--lm-error)]', dot: 'bg-[var(--lm-error)]' },
  disabled: { label: '已禁用', color: 'text-[var(--lm-text-muted)]', dot: 'bg-[var(--lm-text-muted)]' },
  'needs-auth': { label: '需授权', color: 'text-[var(--lm-warning)]', dot: 'bg-[var(--lm-warning)]' },
}

export function ExtensionsPanel({ open, onClose }: ExtensionsPanelProps) {
  const sessionId = useSessionStore((s) => s.currentSessionId)
  const [tab, setTab] = useState<Tab>('skills')

  const [skills, setSkills] = useState<SkillSummary[]>([])
  const [servers, setServers] = useState<McpServerInfo[]>([])
  const [loading, setLoading] = useState(false)
  const [loadError, setLoadError] = useState<string | null>(null)
  const [actionError, setActionError] = useState<string | null>(null)
  const [busy, setBusy] = useState<string | null>(null)
  const [confirmRemoveName, setConfirmRemoveName] = useState<string | null>(null)
  const confirmRemoveTimerRef = useRef<number | null>(null)
  // Latest-wins guard: a slow resolve from a superseded refresh (session or
  // tab switch, manual refresh) must not overwrite newer data.
  const refreshGateRef = useRef(createLatestRequestGate())
  const panelRef = useRef<HTMLDivElement>(null)
  // Stable close callback for the modal controller: the effect below must not
  // tear down (and wrongly restore focus) just because the parent re-rendered
  // and produced a new onClose identity while the panel is open.
  const onCloseRef = useRef(onClose)
  onCloseRef.current = onClose

  useEffect(() => {
    return () => {
      if (confirmRemoveTimerRef.current !== null) {
        window.clearTimeout(confirmRemoveTimerRef.current)
      }
    }
  }, [])

  // Add-server form
  const [showAdd, setShowAdd] = useState(false)
  const [newName, setNewName] = useState('')
  const [newType, setNewType] = useState<'stdio' | 'http'>('stdio')
  const [newTarget, setNewTarget] = useState('')

  const refresh = useCallback(async () => {
    const gate = refreshGateRef.current
    // Begin before the null check: when the session is deleted
    // (sessionId -> null) the old ticket must still be invalidated so a
    // slow in-flight resolve cannot write the deleted session's data.
    const ticket = gate.begin()
    if (!sessionId) {
      setSkills([])
      setServers([])
      setLoadError(null)
      return
    }
    setLoading(true)
    setLoadError(null)
    try {
      if (tab === 'skills') {
        const next = await window.lmcodeAPI.listSkills(sessionId)
        if (!gate.isCurrent(ticket)) return
        setSkills(next)
      } else {
        const next = await window.lmcodeAPI.listMcpServers(sessionId)
        if (!gate.isCurrent(ticket)) return
        setServers(next)
      }
    } catch (err) {
      if (!gate.isCurrent(ticket)) return
      console.error('Failed to load extensions:', err)
      setSkills([])
      setServers([])
      setLoadError(err instanceof Error ? err.message : '无法读取扩展状态')
    } finally {
      if (gate.isCurrent(ticket)) setLoading(false)
    }
  }, [sessionId, tab])

  useEffect(() => {
    if (open) void refresh()
  }, [open, tab, refresh])

  // Modal lifecycle: initial focus lands on the dialog container itself (so
  // the title is announced first), Escape closes, Tab rings inside the panel,
  // and closing restores focus to the sidebar trigger.
  useEffect(() => {
    if (!open || !panelRef.current) return
    return activateModalPanel(panelRef.current, { onClose: () => onCloseRef.current() })
  }, [open])

  const activateSkill = async (name: string) => {
    if (!sessionId) return
    setActionError(null)
    try {
      await window.lmcodeAPI.activateSkill(sessionId, name)
      onClose() // skill runs in the chat — show it
    } catch (err) {
      console.error('Failed to activate skill:', err)
      setActionError(err instanceof Error ? err.message : '无法运行技能')
    }
  }

  const mcpAction = async (
    fn: (sid: string, name: string) => Promise<void>,
    name: string,
  ) => {
    if (!sessionId) return
    setBusy(name)
    setActionError(null)
    try {
      await fn(sessionId, name)
      await refresh()
    } catch (err) {
      console.error('MCP action failed:', err)
      setActionError(err instanceof Error ? err.message : 'MCP 操作失败')
    } finally {
      setBusy(null)
    }
  }

  const setToolPolicy = async (srv: McpServerInfo, mode: McpPolicyChoice) => {
    if (!sessionId) return
    setBusy(srv.name)
    setActionError(null)
    try {
      const existingTools = srv.toolPolicy?.tools
      const hasPerToolOverrides =
        existingTools !== undefined && Object.keys(existingTools).length > 0
      const nextPolicy =
        mode === 'inherit'
          ? hasPerToolOverrides
            ? { tools: existingTools }
            : null
          : hasPerToolOverrides
            ? { default: mode, tools: existingTools }
            : { default: mode }
      await window.lmcodeAPI.setMcpToolPolicy(sessionId, srv.name, nextPolicy)
      await refresh()
    } catch (err) {
      console.error('Failed to set MCP tool policy:', err)
      setActionError(err instanceof Error ? err.message : '无法设置 MCP 工具策略')
    } finally {
      setBusy(null)
    }
  }

  const handleRemoveServerClick = (name: string) => {
    if (confirmRemoveName !== name) {
      setConfirmRemoveName(name)
      if (confirmRemoveTimerRef.current !== null) {
        window.clearTimeout(confirmRemoveTimerRef.current)
      }
      confirmRemoveTimerRef.current = window.setTimeout(() => {
        setConfirmRemoveName(null)
      }, 3000)
      return
    }
    if (confirmRemoveTimerRef.current !== null) {
      window.clearTimeout(confirmRemoveTimerRef.current)
      confirmRemoveTimerRef.current = null
    }
    setConfirmRemoveName(null)
    void mcpAction(window.lmcodeAPI.removeMcpServer, name)
  }

  const addServer = async () => {
    if (!sessionId || !newName.trim() || !newTarget.trim()) return
    setBusy('__add__')
    setActionError(null)
    try {
      const config =
        newType === 'stdio'
          ? (() => {
              const parsed = parseStdioCommandLine(newTarget)
              return parsed.args.length > 0
                ? { command: parsed.command, args: [...parsed.args] }
                : { command: parsed.command }
            })()
          : { url: newTarget.trim() }
      await window.lmcodeAPI.addMcpServer(sessionId, newName.trim(), config)
      setNewName('')
      setNewTarget('')
      setShowAdd(false)
      await refresh()
    } catch (err) {
      console.error('Failed to add MCP server:', err)
      setActionError(err instanceof Error ? err.message : '无法添加 MCP 服务器')
    } finally {
      setBusy(null)
    }
  }

  if (!open) return null

  return (
    <div className="fixed inset-x-0 top-0 bottom-[var(--lm-global-usage-height)] z-40 flex">
      <div aria-hidden="true" className="absolute inset-0 bg-[rgba(20,20,19,0.18)]" onClick={onClose} />

      <div
        ref={panelRef}
        tabIndex={-1}
        role="dialog"
        aria-modal="true"
        aria-labelledby="lm-extensions-panel-title"
        className="relative z-10 ml-auto flex h-full w-[420px] flex-col border-l border-[var(--lm-border)] bg-[var(--lm-bg-base)] shadow-[var(--lm-shadow-drawer)]"
      >
        {/* Header */}
        <div className="flex items-center justify-between border-b border-[var(--lm-border)] px-4 py-3.5">
          <div className="flex items-center gap-2">
            <Blocks size={16} className="text-[var(--lm-accent-text)]" />
            <h2 id="lm-extensions-panel-title" className="text-[14px] font-medium tracking-[-0.01em] text-[var(--lm-text-primary)]">扩展</h2>
          </div>
          <button
            type="button"
            aria-label="关闭扩展"
            title="关闭扩展"
            onClick={onClose}
            className="rounded-md p-1 text-[var(--lm-text-muted)] transition-colors hover:bg-[var(--lm-bg-hover)] hover:text-[var(--lm-text-primary)]"
          >
            <X size={16} />
          </button>
        </div>

        {/* Tabs */}
        <div className="flex gap-1 border-b border-[var(--lm-border)] px-3 pt-2">
          {([['skills', '技能', Zap], ['mcp', 'MCP', Server]] as const).map(([id, label, Icon]) => (
            <button
              key={id}
              onClick={() => setTab(id)}
              className={cn(
                'flex items-center gap-1.5 rounded-t-lg px-3 py-2 text-[13px] font-medium transition-colors',
                tab === id
                  ? 'border-b-2 border-[var(--lm-accent)] text-[var(--lm-text-primary)]'
                  : 'border-b-2 border-transparent text-[var(--lm-text-muted)] hover:text-[var(--lm-text-secondary)]',
              )}
            >
              <Icon size={14} />
              {label}
            </button>
          ))}
          <button
            onClick={refresh}
            className="ml-auto mb-1 self-end rounded-md p-1.5 text-[var(--lm-text-muted)] transition-colors hover:bg-[var(--lm-bg-hover)] hover:text-[var(--lm-text-primary)]"
            title="刷新"
          >
            <RefreshCw size={14} className={loading ? 'lm-spin' : ''} />
          </button>
        </div>

        {/* Body */}
        <div className="flex-1 overflow-y-auto p-3">
          {!sessionId && (
            <p className="px-2 py-8 text-center text-[13px] text-[var(--lm-text-muted)]">
              请先创建或选择一个会话
            </p>
          )}

          {/* ── Skills ── */}
          {sessionId && tab === 'skills' && (
            <>
              {!loading && loadError && (
                <p className="px-2 py-8 text-center text-[13px] text-[var(--lm-error)]">{loadError}</p>
              )}
              {actionError && (
                <p className="mb-2 px-2 text-[12px] text-[var(--lm-error)]">{actionError}</p>
              )}
              {!loading && !loadError && skills.length === 0 && (
                <p className="px-2 py-8 text-center text-[13px] text-[var(--lm-text-muted)]">暂无技能</p>
              )}
              <div className="space-y-1.5">
                {skills.map((sk) => (
                  <div
                    key={`${sk.source}:${sk.name}`}
                    className="group flex items-start gap-2.5 rounded-xl border border-[var(--lm-border)] bg-[var(--lm-bg-surface)] p-3"
                  >
                    <Zap size={15} className="mt-0.5 shrink-0 text-[var(--lm-accent-text)]" />
                    <div className="min-w-0 flex-1">
                      <div className="flex items-center gap-2">
                        <span className="truncate text-[13px] font-medium text-[var(--lm-text-primary)]">
                          /{sk.name}
                        </span>
                        <span className="shrink-0 rounded-full bg-[var(--lm-bg-hover)] px-1.5 py-0.5 text-[10px] text-[var(--lm-text-muted)]">
                          {SOURCE_LABEL[sk.source]}
                        </span>
                      </div>
                      {sk.description && (
                        <p className="mt-0.5 line-clamp-2 text-[12px] text-[var(--lm-text-secondary)]">
                          {sk.description}
                        </p>
                      )}
                    </div>
                    <button
                      onClick={() => activateSkill(sk.name)}
                      className="shrink-0 rounded-lg p-1.5 text-[var(--lm-text-muted)] opacity-0 transition-all hover:bg-[var(--lm-accent-soft)] hover:text-[var(--lm-accent-text)] group-hover:opacity-100 focus-visible:opacity-100"
                      title="运行技能"
                    >
                      <Play size={15} />
                    </button>
                  </div>
                ))}
              </div>
            </>
          )}

          {/* ── MCP ── */}
          {sessionId && tab === 'mcp' && (
            <>
              {/* Add form */}
              {showAdd ? (
                <div className="mb-3 space-y-2 rounded-xl border border-[var(--lm-border)] bg-[var(--lm-bg-surface)] p-3">
                  <input
                    value={newName}
                    onChange={(e) => setNewName(e.target.value)}
                    placeholder="服务器名称"
                    className="w-full rounded-lg border border-[var(--lm-border-strong)] bg-[var(--lm-bg-base)] px-2.5 py-1.5 text-[13px] outline-none focus:border-[var(--lm-accent)]"
                  />
                  <div className="flex gap-1.5 rounded-lg bg-[var(--lm-bg-hover)] p-1">
                    {(['stdio', 'http'] as const).map((t) => (
                      <button
                        key={t}
                        onClick={() => setNewType(t)}
                        className={cn(
                          'flex-1 rounded-md py-1 text-[12px] font-medium transition-colors',
                          newType === t
                            ? 'bg-[var(--lm-bg-surface)] text-[var(--lm-text-primary)] shadow-[var(--lm-shadow-soft)]'
                            : 'text-[var(--lm-text-muted)]',
                        )}
                      >
                        {t === 'stdio' ? 'stdio (命令)' : 'http (URL)'}
                      </button>
                    ))}
                  </div>
                  <input
                    value={newTarget}
                    onChange={(e) => setNewTarget(e.target.value)}
                    placeholder={newType === 'stdio' ? '启动命令，如 npx -y @foo/mcp' : '服务器 URL'}
                    className="w-full rounded-lg border border-[var(--lm-border-strong)] bg-[var(--lm-bg-base)] px-2.5 py-1.5 text-[13px] outline-none focus:border-[var(--lm-accent)]"
                  />
                  {actionError && (
                    <p className="text-[12px] text-[var(--lm-error)]">{actionError}</p>
                  )}
                  <div className="flex justify-end gap-2">
                    <button
                      onClick={() => setShowAdd(false)}
                      className="rounded-lg px-3 py-1.5 text-[12px] text-[var(--lm-text-secondary)] hover:bg-[var(--lm-bg-hover)]"
                    >
                      取消
                    </button>
                    <button
                      onClick={addServer}
                      disabled={!newName.trim() || !newTarget.trim() || busy === '__add__'}
                      className="rounded-lg bg-[var(--lm-accent)] px-3 py-1.5 text-[12px] font-medium text-[var(--lm-accent-fg)] hover:bg-[var(--lm-accent-hover)] disabled:opacity-50"
                    >
                      添加
                    </button>
                  </div>
                </div>
              ) : (
                <button
                  onClick={() => setShowAdd(true)}
                  className="mb-3 flex w-full items-center justify-center gap-1.5 rounded-xl border border-dashed border-[var(--lm-border-strong)] py-2.5 text-[13px] text-[var(--lm-text-secondary)] transition-colors hover:border-[var(--lm-accent)] hover:text-[var(--lm-accent-text)]"
                >
                  <Plus size={15} />
                  添加 MCP 服务器
                </button>
              )}

              {!loading && loadError && (
                <p className="px-2 py-6 text-center text-[13px] text-[var(--lm-error)]">{loadError}</p>
              )}
              {actionError && !showAdd && (
                <p className="mb-2 px-2 text-[12px] text-[var(--lm-error)]">{actionError}</p>
              )}
              {!loading && !loadError && servers.length === 0 && (
                <p className="px-2 py-6 text-center text-[13px] text-[var(--lm-text-muted)]">
                  暂无 MCP 服务器
                </p>
              )}

              <div className="space-y-1.5">
                {servers.map((srv) => {
                  const st = MCP_STATUS[srv.status]
                  const isBusy = busy === srv.name
                  return (
                    <div
                      key={srv.name}
                      className="rounded-xl border border-[var(--lm-border)] bg-[var(--lm-bg-surface)] p-3"
                    >
                      <div className="flex items-center gap-2">
                        <span className={cn('h-2 w-2 shrink-0 rounded-full', st.dot)} />
                        <span className="truncate text-[13px] font-medium text-[var(--lm-text-primary)]">
                          {srv.name}
                        </span>
                        <span className="shrink-0 rounded-full bg-[var(--lm-bg-hover)] px-1.5 py-0.5 text-[10px] text-[var(--lm-text-muted)]">
                          {srv.transport}
                        </span>
                        <span className={cn('ml-auto shrink-0 text-[11px]', st.color)}>{st.label}</span>
                      </div>
                      <div className="mt-1.5 flex items-center gap-3 text-[11px] text-[var(--lm-text-muted)]">
                        <span className="flex items-center gap-1">
                          {srv.status === 'connected' ? (
                            <CheckCircle2 size={11} className="text-[var(--lm-success)]" />
                          ) : srv.error ? (
                            <AlertTriangle size={11} className="text-[var(--lm-error)]" />
                          ) : null}
                          {srv.toolCount} 个工具
                        </span>
                        {isBusy && <Loader2 size={11} className="lm-spin" />}
                      </div>
                      {srv.error && (
                        <p className="mt-1 line-clamp-2 text-[11px] text-[var(--lm-error)]">{srv.error}</p>
                      )}
                      <div className="mt-2 flex items-center gap-2">
                        <label
                          htmlFor={`mcp-policy-${srv.name}`}
                          className="text-[11px] text-[var(--lm-text-muted)]"
                        >
                          工具策略
                        </label>
                        <select
                          id={`mcp-policy-${srv.name}`}
                          value={srv.toolPolicy?.default ?? 'inherit'}
                          disabled={isBusy}
                          onChange={(e) =>
                            void setToolPolicy(srv, e.target.value as McpPolicyChoice)
                          }
                          className="rounded-md border border-[var(--lm-border)] bg-[var(--lm-bg-base)] px-1.5 py-0.5 text-[11px] text-[var(--lm-text-secondary)] outline-none focus:border-[var(--lm-accent)] disabled:opacity-50"
                        >
                          {MCP_POLICY_OPTIONS.map((option) => (
                            <option key={option.value} value={option.value}>
                              {option.label}
                            </option>
                          ))}
                        </select>
                        <span className="text-[10px] text-[var(--lm-text-muted)]">
                          {srv.toolPolicy?.tools !== undefined &&
                          Object.keys(srv.toolPolicy.tools).length > 0
                            ? `含 ${Object.keys(srv.toolPolicy.tools).length} 项单工具覆盖`
                            : 'blocked 任何模式都拦'}
                        </span>
                      </div>
                      <div className="mt-2 flex items-center gap-1">
                        <button
                          onClick={() => mcpAction(window.lmcodeAPI.reconnectMcpServer, srv.name)}
                          disabled={isBusy}
                          className="flex items-center gap-1 rounded-md px-2 py-1 text-[11px] text-[var(--lm-text-secondary)] transition-colors hover:bg-[var(--lm-bg-hover)] disabled:opacity-50"
                        >
                          <RefreshCw size={11} /> 重连
                        </button>
                        <button
                          onClick={() => mcpAction(window.lmcodeAPI.stopMcpServer, srv.name)}
                          disabled={isBusy}
                          className="flex items-center gap-1 rounded-md px-2 py-1 text-[11px] text-[var(--lm-text-secondary)] transition-colors hover:bg-[var(--lm-bg-hover)] disabled:opacity-50"
                        >
                          <Square size={11} /> 停止
                        </button>
                        <button
                          onClick={() => handleRemoveServerClick(srv.name)}
                          disabled={isBusy}
                          className={cn(
                            'ml-auto flex items-center gap-1 rounded-md px-2 py-1 text-[11px] transition-colors disabled:opacity-50',
                            confirmRemoveName === srv.name
                              ? 'bg-[var(--lm-error)]/15 font-medium text-[var(--lm-error)]'
                              : 'text-[var(--lm-text-muted)] hover:bg-[var(--lm-accent-soft)] hover:text-[var(--lm-error)]',
                          )}
                        >
                          <Trash2 size={11} /> {confirmRemoveName === srv.name ? '确认移除？' : '移除'}
                        </button>
                      </div>
                    </div>
                  )
                })}
              </div>
            </>
          )}
        </div>
      </div>
    </div>
  )
}
