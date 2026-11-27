import { Component, type ErrorInfo, type ReactNode } from 'react'
import { AlertTriangle, Check, Copy, X } from 'lucide-react'

interface ErrorBoundaryProps {
  children: ReactNode
  /** Label used in logs and the fallback UI to identify which panel crashed. */
  name?: string
  /** When this key changes (e.g. switching sessions or reopening a panel), reset the error state automatically. */
  resetKey?: string | number | null
  /** Optional handler to close a crashed drawer/overlay so the user is never trapped. */
  onClose?: () => void
}

interface ErrorBoundaryState {
  error: Error | null
  copied: boolean
}

/**
 * Contains render errors to a single panel. Without this, any malformed IPC
 * payload crashing one panel would unmount the whole app tree (and drop all
 * event subscriptions with it).
 */
export class ErrorBoundary extends Component<ErrorBoundaryProps, ErrorBoundaryState> {
  override state: ErrorBoundaryState = { error: null, copied: false }

  static getDerivedStateFromError(error: Error): Partial<ErrorBoundaryState> {
    return { error, copied: false }
  }

  override componentDidUpdate(prevProps: ErrorBoundaryProps): void {
    if (this.state.error !== null && prevProps.resetKey !== this.props.resetKey) {
      this.setState({ error: null, copied: false })
    }
  }

  override componentDidCatch(error: Error, info: ErrorInfo): void {
    console.error(`[ErrorBoundary${this.props.name ? `: ${this.props.name}` : ''}]`, error, info)
  }

  private readonly handleRetry = () => {
    this.setState({ error: null, copied: false })
  }

  private readonly handleCopyError = () => {
    const { error } = this.state
    if (!error) return
    const text = `[${this.props.name ?? 'App'}] ${error.message}\n${error.stack ?? ''}`
    void navigator.clipboard?.writeText(text).then(() => {
      this.setState({ copied: true })
    }).catch(() => {})
  }

  private readonly handleClose = () => {
    this.setState({ error: null, copied: false })
    this.props.onClose?.()
  }

  override render(): ReactNode {
    const { error, copied } = this.state
    if (error) {
      return (
        <div
          role="alert"
          className="flex flex-1 flex-col items-center justify-center gap-3 p-6 text-center"
        >
          <AlertTriangle size={22} className="text-[var(--lm-error)]" />
          <p className="max-w-md text-[13px] text-[var(--lm-text-secondary)]">
            {this.props.name ? `「${this.props.name}」` : ''}渲染出错：{error.message}
          </p>
          <div className="flex items-center gap-2">
            <button
              type="button"
              onClick={this.handleRetry}
              className="rounded-lg border border-[var(--lm-border-strong)] bg-[var(--lm-bg-surface)] px-3 py-1.5 text-[13px] text-[var(--lm-text-secondary)] transition-colors hover:bg-[var(--lm-bg-hover)] hover:text-[var(--lm-text-primary)]"
            >
              重试
            </button>
            <button
              type="button"
              onClick={this.handleCopyError}
              className="flex items-center gap-1 rounded-lg border border-[var(--lm-border)] px-2.5 py-1.5 text-[12px] text-[var(--lm-text-muted)] transition-colors hover:bg-[var(--lm-bg-hover)] hover:text-[var(--lm-text-primary)]"
            >
              {copied ? <Check size={13} /> : <Copy size={13} />}
              {copied ? '已复制错误' : '复制错误'}
            </button>
            {this.props.onClose && (
              <button
                type="button"
                onClick={this.handleClose}
                className="flex items-center gap-1 rounded-lg border border-[var(--lm-border)] px-2.5 py-1.5 text-[12px] text-[var(--lm-text-muted)] transition-colors hover:bg-[var(--lm-bg-hover)] hover:text-[var(--lm-text-primary)]"
              >
                <X size={13} />
                关闭面板
              </button>
            )}
          </div>
        </div>
      )
    }
    return this.props.children
  }
}
