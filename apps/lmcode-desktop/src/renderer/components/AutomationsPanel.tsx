import { useCallback, useEffect, useRef, useState } from 'react'
import type { CronJobInfo } from '@lmcode-cli/lmcode-sdk'
import {
  AlertTriangle,
  CalendarClock,
  Clock3,
  Loader2,
  Pencil,
  Play,
  Plus,
  RefreshCw,
  Repeat2,
  Trash2,
  X,
} from 'lucide-react'
import { useSessionStore } from '@/stores/session-store'
import { createLatestRequestGate } from '@/lib/latest-request'

interface AutomationsPanelProps {
  readonly open: boolean
  readonly onClose: () => void
}

const SCHEDULE_PRESETS = [
  { cron: '*/15 * * * *', label: '每 15 分钟' },
  { cron: '0 * * * *', label: '每小时' },
  { cron: '0 9 * * *', label: '每天 09:00' },
  { cron: '0 9 * * 1-5', label: '工作日 09:00' },
] as const

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error)
}

function formatTime(value: number | null | undefined): string {
  if (value === null || value === undefined) return '暂无'
  return new Intl.DateTimeFormat('zh-CN', {
    month: '2-digit',
    day: '2-digit',
    hour: '2-digit',
    minute: '2-digit',
    second: '2-digit',
  }).format(value)
}

export function AutomationsPanel({ open, onClose }: AutomationsPanelProps) {
  const sessionId = useSessionStore((state) => state.currentSessionId)
  const [jobs, setJobs] = useState<readonly CronJobInfo[]>([])
  const [cron, setCron] = useState('0 9 * * 1-5')
  const [prompt, setPrompt] = useState('')
  const [recurring, setRecurring] = useState(true)
  const [loading, setLoading] = useState(false)
  const [creating, setCreating] = useState(false)
  const [deletingId, setDeletingId] = useState<string | null>(null)
  /** 正在编辑的定时任务；非 null 时表单进入编辑态，保存后删旧建新。 */
  const [editingJob, setEditingJob] = useState<CronJobInfo | null>(null)
  /** 正在"立即执行"的任务 id。 */
  const [runningId, setRunningId] = useState<string | null>(null)
  const [error, setError] = useState<string | null>(null)
  // Latest-wins guard: cron.fired events, create/delete follow-ups and manual
  // refreshes may overlap; a slow stale resolve must not overwrite the list.
  const refreshGateRef = useRef(createLatestRequestGate())
  const activeSessionIdRef = useRef(sessionId)
  activeSessionIdRef.current = sessionId
  const submittingRef = useRef(false)
  const runningIdRef = useRef<string | null>(null)
  const deletingIdRef = useRef<string | null>(null)

  const refresh = useCallback(async () => {
    const gate = refreshGateRef.current
    // Begin before the null check so a deleted session (sessionId -> null)
    // still invalidates its in-flight refresh.
    const ticket = gate.begin()
    if (!sessionId) {
      setJobs([])
      setLoading(false)
      setError(null)
      return
    }
    setLoading(true)
    setError(null)
    try {
      const next = await window.lmcodeAPI.listCronJobs(sessionId)
      if (!gate.isCurrent(ticket)) return
      setJobs(next)
    } catch (reason) {
      if (!gate.isCurrent(ticket)) return
      setJobs([])
      setError(errorMessage(reason))
    } finally {
      if (gate.isCurrent(ticket)) setLoading(false)
    }
  }, [sessionId])

  useEffect(() => {
    setEditingJob(null)
    setJobs([])
    setLoading(false)
    setError(null)
    setCreating(false)
    setDeletingId(null)
    setRunningId(null)
    submittingRef.current = false
    runningIdRef.current = null
    deletingIdRef.current = null
  }, [sessionId])

  useEffect(() => {
    if (!open) return
    void refresh()
  }, [open, refresh])

  useEffect(() => {
    if (!open || !sessionId) return
    return window.lmcodeAPI.onSessionEvent((payload) => {
      if (payload.sessionId === sessionId && payload.event.type === 'cron.fired') {
        void refresh()
      }
    })
  }, [open, refresh, sessionId])

  useEffect(() => {
    if (!open) return
    const handleKeyDown = (event: KeyboardEvent): void => {
      if (event.key === 'Escape') onClose()
    }
    document.addEventListener('keydown', handleKeyDown)
    return () => document.removeEventListener('keydown', handleKeyDown)
  }, [open, onClose])

  const submitJob = async (): Promise<void> => {
    if (!sessionId || !cron.trim() || !prompt.trim() || submittingRef.current) return
    const targetSessionId = sessionId
    const priorEditing = editingJob
    submittingRef.current = true
    setCreating(true)
    setError(null)
    try {
      // Create the replacement BEFORE deleting the previous job so a validation
      // or IPC error never destroys the user's existing automation.
      await window.lmcodeAPI.createCronJob(targetSessionId, {
        cron: cron.trim(),
        prompt: prompt.trim(),
        recurring,
      })
      // Clear editing state as soon as the replacement exists so a partial
      // delete failure cannot cause a retry to create a duplicate job.
      if (activeSessionIdRef.current === targetSessionId) {
        setEditingJob(null)
      }
      if (priorEditing) {
        await window.lmcodeAPI.deleteCronJob(targetSessionId, priorEditing.id)
      }
      if (activeSessionIdRef.current !== targetSessionId) return
      setPrompt('')
      await refresh()
    } catch (reason) {
      if (activeSessionIdRef.current === targetSessionId) {
        setError(errorMessage(reason))
      }
    } finally {
      submittingRef.current = false
      if (activeSessionIdRef.current === targetSessionId) setCreating(false)
    }
  }

  /** 把任务回填到表单并进入编辑态。 */
  const beginEdit = (job: CronJobInfo): void => {
    setEditingJob(job)
    setCron(job.cron)
    setPrompt(job.prompt)
    setRecurring(job.recurring)
  }

  const cancelEdit = (): void => {
    setEditingJob(null)
    setCron('0 9 * * 1-5')
    setPrompt('')
    setRecurring(true)
  }

  /** 立即执行一次该任务：把提示词作为转向消息注入当前会话。 */
  const runNow = async (job: CronJobInfo): Promise<void> => {
    if (!sessionId || runningIdRef.current === job.id) return
    const targetSessionId = sessionId
    runningIdRef.current = job.id
    setRunningId(job.id)
    setError(null)
    try {
      await window.lmcodeAPI.steerMessage(targetSessionId, {
        text: job.prompt,
        attachments: [],
      })
    } catch (reason) {
      if (activeSessionIdRef.current === targetSessionId) setError(errorMessage(reason))
    } finally {
      if (runningIdRef.current === job.id) runningIdRef.current = null
      if (activeSessionIdRef.current === targetSessionId) setRunningId(null)
    }
  }

  const deleteJob = async (id: string): Promise<void> => {
    if (!sessionId || deletingIdRef.current === id) return
    const targetSessionId = sessionId
    deletingIdRef.current = id
    setDeletingId(id)
    setError(null)
    try {
      await window.lmcodeAPI.deleteCronJob(targetSessionId, id)
      if (activeSessionIdRef.current !== targetSessionId) return
      await refresh()
    } catch (reason) {
      if (activeSessionIdRef.current === targetSessionId) setError(errorMessage(reason))
    } finally {
      if (deletingIdRef.current === id) deletingIdRef.current = null
      if (activeSessionIdRef.current === targetSessionId) setDeletingId(null)
    }
  }

  if (!open) return null

  const presetValue = SCHEDULE_PRESETS.some((preset) => preset.cron === cron) ? cron : 'custom'

  return (
    <div className="fixed inset-x-0 top-0 bottom-[var(--lm-global-usage-height)] z-40 flex">
      <div className="absolute inset-0 bg-[rgba(20,20,19,0.18)]" onClick={onClose} />
      <aside className="relative z-10 ml-auto flex h-full w-[500px] flex-col border-l border-[var(--lm-border)] bg-[var(--lm-bg-base)] shadow-[var(--lm-shadow-drawer)]">
        <header className="flex items-center gap-2 border-b border-[var(--lm-border)] px-4 py-3.5">
          <CalendarClock size={16} className="text-[var(--lm-accent-text)]" />
          <div className="min-w-0 flex-1">
            <h2 className="text-[14px] font-semibold text-[var(--lm-text-primary)]">自动化</h2>
            <p className="text-[10px] text-[var(--lm-text-muted)]">按计划把任务重新注入当前会话</p>
          </div>
          <button
            onClick={() => void refresh()}
            disabled={loading}
            className="rounded-md p-1.5 text-[var(--lm-text-muted)] hover:bg-[var(--lm-bg-hover)] hover:text-[var(--lm-text-primary)] disabled:opacity-40"
            title="刷新自动化"
          >
            <RefreshCw size={14} className={loading ? 'lm-spin' : ''} />
          </button>
          <button
            onClick={onClose}
            className="rounded-md p-1.5 text-[var(--lm-text-muted)] hover:bg-[var(--lm-bg-hover)] hover:text-[var(--lm-text-primary)]"
            title="关闭"
          >
            <X size={16} />
          </button>
        </header>

        {error && (
          <div className="flex items-start gap-2 border-b border-[var(--lm-border)] bg-[var(--lm-accent-soft)] px-4 py-2 text-[11px] text-[var(--lm-error)]">
            <AlertTriangle size={13} className="mt-0.5 shrink-0" />
            <span>{error}</span>
          </div>
        )}

        <div className="border-b border-[var(--lm-border)] p-4">
          {editingJob && (
            <div className="mb-2 flex items-center gap-2 text-[11px] text-[var(--lm-accent-text)]">
              <Pencil size={12} />
              正在编辑：{editingJob.humanSchedule}
            </div>
          )}
          <div className="grid grid-cols-[140px_1fr] gap-2">
            <select
              value={presetValue}
              onChange={(event) => {
                if (event.target.value !== 'custom') setCron(event.target.value)
              }}
              className="rounded-lg border border-[var(--lm-border-strong)] bg-[var(--lm-bg-surface)] px-2.5 py-2 text-[11px] text-[var(--lm-text-primary)]"
            >
              {SCHEDULE_PRESETS.map((preset) => (
                <option key={preset.cron} value={preset.cron}>{preset.label}</option>
              ))}
              <option value="custom">自定义 Cron</option>
            </select>
            <input
              value={cron}
              onChange={(event) => setCron(event.target.value)}
              placeholder="分 时 日 月 周"
              className="rounded-lg border border-[var(--lm-border-strong)] bg-[var(--lm-bg-surface)] px-2.5 py-2 font-mono text-[11px] text-[var(--lm-text-primary)] outline-none focus:border-[var(--lm-accent)]"
            />
          </div>
          <textarea
            value={prompt}
            onChange={(event) => setPrompt(event.target.value)}
            maxLength={8_000}
            rows={4}
            placeholder="到点后让 LMCODE 做什么？例如：检查未提交变更并运行相关测试。"
            className="mt-2 w-full resize-none rounded-lg border border-[var(--lm-border-strong)] bg-[var(--lm-bg-surface)] px-2.5 py-2 text-[11px] leading-relaxed text-[var(--lm-text-primary)] outline-none placeholder:text-[var(--lm-text-muted)] focus:border-[var(--lm-accent)]"
          />
          <div className="mt-2 flex items-center gap-3">
            <label className="flex cursor-pointer items-center gap-2 text-[10px] text-[var(--lm-text-secondary)]">
              <input
                type="checkbox"
                checked={recurring}
                onChange={(event) => setRecurring(event.target.checked)}
                className="accent-[var(--lm-accent)]"
              />
              <Repeat2 size={11} /> 重复执行
            </label>
            <span className="text-[9px] text-[var(--lm-text-muted)]">
              使用本机时区；关闭重复后仅在下一次匹配时执行
            </span>
            <button
              onClick={() => void submitJob()}
              disabled={creating || !cron.trim() || !prompt.trim()}
              className="ml-auto flex items-center gap-1.5 rounded-lg bg-[var(--lm-accent)] px-3 py-1.5 text-[10px] font-medium text-[var(--lm-accent-fg)] hover:bg-[var(--lm-accent-hover)] disabled:opacity-40"
            >
              {creating ? <Loader2 size={12} className="lm-spin" /> : <Plus size={12} />}
              {editingJob ? '保存修改' : '创建'}
            </button>
            {editingJob && (
              <button
                onClick={cancelEdit}
                className="flex items-center gap-1.5 rounded-lg border border-[var(--lm-border)] px-3 py-1.5 text-[10px] text-[var(--lm-text-secondary)] transition-colors hover:bg-[var(--lm-bg-hover)] hover:text-[var(--lm-text-primary)]"
              >
                <X size={12} />
                取消编辑
              </button>
            )}
          </div>
        </div>

        <div className="min-h-0 flex-1 overflow-y-auto p-3">
          {loading && jobs.length === 0 ? (
            <div className="flex items-center justify-center gap-2 py-12 text-[12px] text-[var(--lm-text-muted)]">
              <Loader2 size={15} className="lm-spin" /> 正在读取自动化…
            </div>
          ) : jobs.length === 0 ? (
            <div className="flex flex-col items-center gap-2 py-12 text-center">
              <CalendarClock size={26} className="text-[var(--lm-text-muted)]" />
              <p className="text-[13px] text-[var(--lm-text-secondary)]">当前会话暂无自动化</p>
              <p className="max-w-xs text-[11px] text-[var(--lm-text-muted)]">
                创建后任务会持久化，并在桌面端运行期间按计划触发。
              </p>
            </div>
          ) : (
            <div className="space-y-2">
              {jobs.map((job) => (
                <article
                  key={job.id}
                  className="rounded-xl border border-[var(--lm-border)] bg-[var(--lm-bg-surface)] p-3"
                >
                  <div className="flex items-start gap-2">
                    <Clock3 size={14} className="mt-0.5 shrink-0 text-[var(--lm-accent-text)]" />
                    <div className="min-w-0 flex-1">
                      <div className="flex items-center gap-2">
                        <span className="truncate text-[11px] font-medium text-[var(--lm-text-primary)]">
                          {job.humanSchedule}
                        </span>
                        <span className="rounded-full bg-[var(--lm-bg-hover)] px-1.5 py-0.5 text-[9px] text-[var(--lm-text-muted)]">
                          {job.recurring ? '重复' : '单次'}
                        </span>
                        {job.stale && (
                          <span className="rounded-full bg-[var(--lm-accent-soft)] px-1.5 py-0.5 text-[9px] text-[var(--lm-error)]">
                            已过期
                          </span>
                        )}
                      </div>
                      <p className="mt-0.5 font-mono text-[9px] text-[var(--lm-text-muted)]">
                        {job.cron} · {job.id}
                      </p>
                      <p className="mt-2 whitespace-pre-wrap text-[11px] leading-relaxed text-[var(--lm-text-secondary)]">
                        {job.prompt}
                      </p>
                      <div className="mt-2 flex gap-3 text-[9px] text-[var(--lm-text-muted)]">
                        <span>下次：{formatTime(job.nextFireAt)}</span>
                        {job.lastFiredAt !== undefined && <span>上次：{formatTime(job.lastFiredAt)}</span>}
                      </div>
                    </div>
                    <div className="flex shrink-0 items-center gap-0.5">
                      <button
                        onClick={() => void runNow(job)}
                        disabled={runningId === job.id}
                        className="rounded-md p-1.5 text-[var(--lm-text-muted)] hover:bg-[var(--lm-bg-hover)] hover:text-[var(--lm-accent-text)] disabled:opacity-40"
                        title="立即执行一次"
                      >
                        {runningId === job.id ? <Loader2 size={13} className="lm-spin" /> : <Play size={13} />}
                      </button>
                      <button
                        onClick={() => beginEdit(job)}
                        className="rounded-md p-1.5 text-[var(--lm-text-muted)] hover:bg-[var(--lm-bg-hover)] hover:text-[var(--lm-text-primary)]"
                        title="编辑自动化"
                      >
                        <Pencil size={13} />
                      </button>
                      <button
                        onClick={() => void deleteJob(job.id)}
                        disabled={deletingId === job.id}
                        className="rounded-md p-1.5 text-[var(--lm-text-muted)] hover:bg-[var(--lm-bg-hover)] hover:text-[var(--lm-error)] disabled:opacity-40"
                        title="删除自动化"
                      >
                        {deletingId === job.id ? <Loader2 size={13} className="lm-spin" /> : <Trash2 size={13} />}
                      </button>
                    </div>
                  </div>
                </article>
              ))}
            </div>
          )}
        </div>
      </aside>
    </div>
  )
}
