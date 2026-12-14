import { useCallback, useEffect, useRef, useState, type ReactNode } from 'react'
import { Command, Download, Gauge, RefreshCw, RotateCcw, WalletCards, X } from 'lucide-react'
import { useSessionStore } from '@/stores/session-store'
import {
  buildCommandCodeUsageDisplay,
  buildOpenCodeUsageDisplay,
  buildProviderUsageDisplay,
  formatMoney,
  formatQuotaResetTime,
  type QuotaMeter,
  type QuotaUsageDisplay,
} from '@/lib/provider-usage'
import { cn } from '@/lib/utils'
import type { ProviderUsageSnapshot } from '../../shared/provider-usage-types'
import type { DesktopUpdateState } from '../../shared/update-types'

const REFRESH_INTERVAL_MS = 60_000

function quotaFillClass(remainingPercent: number | null): string {
  if (remainingPercent === null) return 'bg-[var(--lm-text-muted)]'
  if (remainingPercent <= 10) return 'bg-[var(--lm-error)]'
  if (remainingPercent <= 25) return 'bg-[var(--lm-warning)]'
  return 'bg-[var(--lm-accent)]'
}

function quotaMeterTitle(meter: QuotaMeter): string {
  const percent = meter.remainingPercent === null ? '未知' : `${String(meter.remainingPercent)}%`
  const reset = meter.resetAt === undefined
    ? '未提供重置时间'
    : `重置于 ${formatQuotaResetTime(meter.resetAt)}`
  const remaining = formatMeterAmount(meter, meter.remaining)
  const limit = formatMeterAmount(meter, meter.limit)
  return `${meter.label}额度：剩余 ${remaining} / ${limit}（${percent}）\n${reset}`
}

function formatMeterAmount(meter: QuotaMeter, value: number): string {
  return meter.money === true ? formatMoney({ currency: 'USD', available: value }) : String(value)
}

function QuotaMeter({ meter }: { readonly meter: QuotaMeter }) {
  const percent = meter.remainingPercent
  const title = quotaMeterTitle(meter)
  return (
    <div
      role="group"
      className="flex h-7 min-w-0 items-center gap-1.5 rounded-md px-1.5 transition-colors hover:bg-[var(--lm-bg-hover)]"
      title={title}
      aria-label={title}
    >
      <span className="w-7 shrink-0 text-[10px] font-medium text-[var(--lm-text-secondary)]">
        {meter.label}
      </span>
      <span
        aria-hidden="true"
        className="h-1.5 min-w-8 flex-1 overflow-hidden rounded-full bg-[var(--lm-bg-active)]"
      >
        <span
          className={cn('block h-full rounded-full transition-[width] duration-300', quotaFillClass(percent))}
          style={{ width: `${String(percent ?? 0)}%` }}
        />
      </span>
      <span
        className={cn(
          'w-8 shrink-0 text-right text-[10px] font-semibold tabular-nums',
          percent !== null && percent <= 10
            ? 'text-[var(--lm-error)]'
            : percent !== null && percent <= 25
              ? 'text-[var(--lm-warning)]'
              : 'text-[var(--lm-text-secondary)]',
        )}
      >
        {percent === null ? '—' : `${String(percent)}%`}
      </span>
    </div>
  )
}

interface QuotaGroup {
  readonly id: string
  readonly title: string
  readonly icon: ReactNode
  readonly display: QuotaUsageDisplay
}

function QuotaGroupHeader({ group, healthy }: { readonly group: QuotaGroup; readonly healthy: boolean }) {
  const ok = healthy && group.display.issue === null && group.display.meters.length > 0
  const warning = group.display.issue !== null
  return (
    <div className="flex w-[124px] shrink-0 items-center gap-2">
      {group.icon}
      <span className="font-semibold text-[var(--lm-text-primary)]">{group.title}</span>
      <span
        aria-hidden="true"
        className={cn(
          'h-1.5 w-1.5 rounded-full',
          ok
            ? 'bg-[var(--lm-success)]'
            : warning
              ? 'bg-[var(--lm-warning)]'
              : 'bg-[var(--lm-text-muted)]',
        )}
      />
    </div>
  )
}

function QuotaGroupBody({ group }: { readonly group: QuotaGroup }) {
  const { display } = group
  if (display.meters.length === 0) {
    return (
      <span className={display.issue === null ? undefined : 'text-[var(--lm-warning)]'}>
        {display.issue === null ? '未返回可显示的额度' : `${group.title} 额度查询失败`}
      </span>
    )
  }
  return (
    <div className="grid w-full min-w-0 max-w-[440px] flex-1 grid-cols-3 gap-1">
      {display.meters.slice(0, 3).map((meter) => (
        <QuotaMeter key={meter.label} meter={meter} />
      ))}
    </div>
  )
}

function formatFetchedAt(fetchedAt: number): string {
  if (!Number.isFinite(fetchedAt)) return '—'
  return new Date(fetchedAt).toLocaleTimeString('zh-CN', {
    hour: '2-digit',
    minute: '2-digit',
  })
}

export function UsageFooter() {
  const isStreaming = useSessionStore((state) => state.isStreaming)
  const [snapshot, setSnapshot] = useState<ProviderUsageSnapshot | null>(null)
  const [loading, setLoading] = useState(true)
  const [ipcError, setIpcError] = useState<string | null>(null)
  const [updateState, setUpdateState] = useState<DesktopUpdateState>({ phase: 'idle' })
  const [updateDismissed, setUpdateDismissed] = useState(false)
  const mountedRef = useRef(false)
  const requestIdRef = useRef(0)
  const previousStreamingRef = useRef(isStreaming)

  useEffect(() => {
    const api = window.lmcodeAPI
    if (typeof api.getUpdateState !== 'function' || typeof api.onUpdateStateChanged !== 'function') {
      return
    }
    let active = true
    void api.getUpdateState().then((initial) => {
      if (active) setUpdateState(initial)
    }).catch(() => {})
    const unsubscribe = api.onUpdateStateChanged((next) => {
      if (!active) return
      setUpdateState(next)
      if (
        next.phase === 'available' ||
        next.phase === 'ready' ||
        next.phase === 'downloading' ||
        (next.phase === 'error' && next.manual === true)
      ) {
        setUpdateDismissed(false)
      }
    })
    return () => {
      active = false
      unsubscribe()
    }
  }, [])

  const refresh = useCallback(async (force: boolean) => {
    const requestId = ++requestIdRef.current
    setLoading(true)
    try {
      const next = await window.lmcodeAPI.getProviderUsage(force)
      if (!mountedRef.current || requestId !== requestIdRef.current) return
      setSnapshot(next)
      setIpcError(null)
    } catch (error) {
      if (!mountedRef.current || requestId !== requestIdRef.current) return
      const message = error instanceof Error ? error.message : String(error)
      setIpcError(message)
    } finally {
      if (mountedRef.current && requestId === requestIdRef.current) setLoading(false)
    }
  }, [])

  useEffect(() => {
    mountedRef.current = true
    void refresh(false)
    const timer = window.setInterval(() => void refresh(false), REFRESH_INTERVAL_MS)
    return () => {
      mountedRef.current = false
      window.clearInterval(timer)
    }
  }, [refresh])

  useEffect(() => {
    const wasStreaming = previousStreamingRef.current
    previousStreamingRef.current = isStreaming
    if (wasStreaming && !isStreaming) void refresh(false)
  }, [isStreaming, refresh])

  const display = snapshot === null ? null : buildProviderUsageDisplay(snapshot)
  const openCode = snapshot === null ? null : buildOpenCodeUsageDisplay(snapshot)
  const commandCode = snapshot === null ? null : buildCommandCodeUsageDisplay(snapshot)
  const title = ipcError === null
    ? display?.title ?? '正在查询账户用量'
    : `刷新失败：${ipcError}${display === null ? '' : `\n${display.title}`}`
  const groups: QuotaGroup[] = []
  if (openCode !== null) {
    groups.push({
      id: 'opencode',
      title: 'OpenCode Go',
      icon: <Gauge size={13} className="text-[var(--lm-accent-text)]" aria-hidden="true" />,
      display: openCode,
    })
  }
  if (commandCode !== null) {
    groups.push({
      id: 'command-code',
      title: 'Command Code',
      icon: <Command size={13} className="text-[var(--lm-accent-text)]" aria-hidden="true" />,
      display: commandCode,
    })
  }

  return (
    <footer
      data-lm-global-usage="true"
      aria-label="订阅额度"
      className="relative z-[60] flex h-[var(--lm-global-usage-height)] w-full shrink-0 items-center gap-2 bg-[var(--lm-bg-base)] px-4 text-[10px] text-[var(--lm-text-muted)]"
      title={title}
    >
      <div className="flex min-w-0 flex-1 items-center gap-2" role="status" aria-live="polite">
        {snapshot === null ? (
          <span className={ipcError === null ? undefined : 'text-[var(--lm-error)]'}>
            {ipcError === null ? '正在读取订阅额度…' : '额度查询失败'}
          </span>
        ) : groups.length === 0 ? (
          <span className={ipcError === null ? undefined : 'text-[var(--lm-error)]'}>
            未配置订阅额度
          </span>
        ) : (
          groups.map((group, index) => (
            <div key={group.id} className="flex min-w-0 flex-1 items-center gap-2">
              {index > 0 && (
                <span className="h-4 w-px shrink-0 bg-[var(--lm-border)]" aria-hidden="true" />
              )}
              <QuotaGroupHeader group={group} healthy={ipcError === null} />
              <span className="h-4 w-px shrink-0 bg-[var(--lm-border)]" aria-hidden="true" />
              <QuotaGroupBody group={group} />
            </div>
          ))
        )}
      </div>

      {!updateDismissed && updateState.phase === 'available' && (
        <div className="flex shrink-0 items-center gap-1 rounded-full border border-[var(--lm-accent)]/40 bg-[var(--lm-accent-soft)] px-2 py-0.5 text-[10px] font-medium text-[var(--lm-accent-text)]">
          <button
            type="button"
            onClick={() => void window.lmcodeAPI.downloadUpdate?.()}
            className="flex items-center gap-1 hover:underline"
            title={`下载新版本 v${updateState.version ?? ''}`}
          >
            <Download size={11} />
            新版本 v{updateState.version} · 下载
          </button>
          <button
            type="button"
            onClick={() => setUpdateDismissed(true)}
            aria-label="忽略更新提示"
            className="rounded p-0.5 hover:bg-[var(--lm-bg-hover)]"
          >
            <X size={10} />
          </button>
        </div>
      )}

      {!updateDismissed && updateState.phase === 'downloading' && (
        <span className="flex shrink-0 items-center gap-1 rounded-full border border-[var(--lm-border)] bg-[var(--lm-bg-surface)] px-2 py-0.5 text-[10px] tabular-nums text-[var(--lm-text-secondary)]">
          <Download size={11} className="lm-spin" />
          下载更新 {Math.round(updateState.percent ?? 0)}%
        </span>
      )}

      {!updateDismissed && updateState.phase === 'ready' && (
        <div className="flex shrink-0 items-center gap-1 rounded-full border border-[var(--lm-success)]/40 bg-[var(--lm-success)]/12 px-2 py-0.5 text-[10px] font-medium text-[var(--lm-success)]">
          <button
            type="button"
            onClick={() => void window.lmcodeAPI.installUpdate?.()}
            className="flex items-center gap-1 hover:underline"
            title={`立即重启安装 v${updateState.version ?? ''}`}
          >
            <RotateCcw size={11} />
            v{updateState.version} 就绪 · 重启安装
          </button>
          <button
            type="button"
            onClick={() => setUpdateDismissed(true)}
            aria-label="稍后安装"
            className="rounded p-0.5 hover:bg-[var(--lm-bg-hover)]"
          >
            <X size={10} />
          </button>
        </div>
      )}

      {!updateDismissed && updateState.phase === 'error' && updateState.manual === true && (
        <div className="flex shrink-0 items-center gap-1 rounded-full border border-[var(--lm-error)]/40 bg-[var(--lm-error)]/10 px-2 py-0.5 text-[10px] text-[var(--lm-error)]">
          <span className="max-w-[180px] truncate" title={updateState.error}>
            更新失败：{updateState.error}
          </span>
          <button
            type="button"
            onClick={() => setUpdateDismissed(true)}
            aria-label="关闭更新错误"
            className="rounded p-0.5 hover:bg-[var(--lm-bg-hover)]"
          >
            <X size={10} />
          </button>
        </div>
      )}

      {display !== null && (
        <div
          className={cn(
            'hidden min-w-0 max-w-[280px] items-center gap-1.5 border-l border-[var(--lm-border)] pl-3 min-[1180px]:flex',
            display.apiHasIssues && 'text-[var(--lm-warning)]',
          )}
        >
          <WalletCards size={12} className="shrink-0" aria-hidden="true" />
          <span className="truncate">{display.apiText}</span>
        </div>
      )}

      {snapshot !== null && (
        <span className="hidden shrink-0 tabular-nums min-[1080px]:inline">
          {formatFetchedAt(snapshot.fetchedAt)} 更新
        </span>
      )}

      <button
        type="button"
        onClick={() => void refresh(true)}
        disabled={loading}
        className="flex h-7 w-7 shrink-0 items-center justify-center rounded-md transition-colors hover:bg-[var(--lm-bg-hover)] hover:text-[var(--lm-text-secondary)] disabled:opacity-50"
        title="刷新账户用量"
        aria-label="刷新订阅额度"
      >
        <RefreshCw size={12} className={loading ? 'lm-spin' : undefined} />
      </button>
    </footer>
  )
}
