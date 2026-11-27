import { useEffect, useRef, useState } from 'react'
import QRCode from 'qrcode'
import {
  Eye,
  EyeOff,
  KeyRound,
  RefreshCw,
  ShieldAlert,
  Users,
} from 'lucide-react'
import { CopyButton } from '@/components/CopyButton'
import type { RemoteFirewallStatus, RemoteState } from '../../../shared/remote-types'
import { buildPairingUrl, pairingQrUrl } from '../../../shared/remote-pairing'

const inputClass =
  'w-full rounded-lg border border-[var(--lm-border-strong)] bg-[var(--lm-bg-surface)] px-3 py-2 text-[13px] text-[var(--lm-text-primary)] outline-none transition-colors focus:border-[var(--lm-accent)] disabled:cursor-not-allowed disabled:opacity-50'

function Toggle({
  checked,
  onChange,
  disabled,
  label,
}: {
  checked: boolean
  onChange: (checked: boolean) => void
  disabled: boolean
  label: string
}) {
  return (
    <button
      type="button"
      role="switch"
      aria-checked={checked}
      aria-label={label}
      disabled={disabled}
      onClick={() => onChange(!checked)}
      className={
        'relative inline-flex h-6 w-11 shrink-0 items-center rounded-full transition-colors ' +
        (checked ? 'bg-[var(--lm-accent)]' : 'bg-[var(--lm-border-strong)]') +
        (disabled ? ' cursor-not-allowed opacity-50' : '')
      }
    >
      <span
        className={
          'inline-block h-4 w-4 transform rounded-full bg-white transition-transform ' +
          (checked ? 'translate-x-6' : 'translate-x-1')
        }
      />
    </button>
  )
}

export function RemotePanel() {
  const [state, setState] = useState<RemoteState | null>(null)
  const [portDraft, setPortDraft] = useState('')
  const [error, setError] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  const [qrUrl, setQrUrl] = useState<string | null>(null)
  const [showToken, setShowToken] = useState(false)
  const [firewall, setFirewall] = useState<RemoteFirewallStatus | null>(null)
  const [repairingFirewall, setRepairingFirewall] = useState(false)
  const portInputRef = useRef<HTMLInputElement>(null)

  useEffect(() => {
    let disposed = false
    void window.lmcodeAPI
      .getRemoteState()
      .then((remoteState) => {
        if (disposed) return
        setState(remoteState)
        setPortDraft(String(remoteState.port))
      })
      .catch((err: unknown) => {
        if (!disposed) {
          setError(err instanceof Error ? err.message : '读取远程连接状态失败')
        }
      })
    void window.lmcodeAPI
      .getRemoteFirewallStatus?.()
      .then((status) => {
        if (!disposed) setFirewall(status)
      })
      .catch(() => {
        if (!disposed) setFirewall(null)
      })
    const unsubscribe = window.lmcodeAPI.onRemoteStateChanged((remoteState) => {
      setState(remoteState)
      // Do not clobber an in-progress port edit: only sync the draft when the
      // user is not focused on the input.
      const focused = document.activeElement === portInputRef.current
      if (!focused) {
        setPortDraft(String(remoteState.port))
      }
    })
    return () => {
      disposed = true
      unsubscribe()
    }
  }, [])

  const qrTarget = state === null ? null : pairingQrUrl(state)

  useEffect(() => {
    if (qrTarget === null) {
      setQrUrl(null)
      return
    }
    // The QR points at the LAN base URL with a trailing #token fragment. The
    // page it opens is served by this app and pairs straight from the fragment.
    let disposed = false
    void QRCode.toDataURL(qrTarget, {
      width: 200,
      margin: 1,
      color: { dark: '#1f2937', light: '#ffffff' },
    })
      .then((url) => {
        if (!disposed) setQrUrl(url)
      })
      .catch(() => {
        if (!disposed) setQrUrl(null)
      })
    return () => {
      disposed = true
    }
  }, [qrTarget])

  const runMutation = async (action: () => Promise<RemoteState>): Promise<void> => {
    setBusy(true)
    setError(null)
    try {
      const next = await action()
      setState(next)
      setPortDraft(String(next.port))
    } catch (err) {
      setError(err instanceof Error ? err.message : '操作失败')
    } finally {
      setBusy(false)
    }
  }

  const savePort = async (): Promise<void> => {
    const parsed = Number.parseInt(portDraft, 10)
    if (!Number.isFinite(parsed)) {
      setError('端口必须是数字')
      return
    }
    await runMutation(() => window.lmcodeAPI.setRemotePort(parsed))
  }

  const toggleEnabled = (enabled: boolean): void => {
    void runMutation(() => window.lmcodeAPI.setRemoteEnabled(enabled))
  }

  if (state === null) {
    return (
      <div className="lm-settings-card">
        <div className="lm-settings-value">正在读取远程连接状态…</div>
      </div>
    )
  }

  return (
    <div className="lm-settings-provider-surface lm-remote-surface">
      <section className="lm-settings-section">
        <h2>远程服务</h2>
        <div className="lm-settings-card">
          <div className="lm-settings-row">
            <div className="lm-settings-row-copy">
              <span className="lm-settings-row-title">允许远程连接</span>
              <p>
                开启后，手机 / 其他电脑 / 浏览器扫码或打开下方地址，即可连接这台电脑上的
                LMCODE Desktop，进行对话、审批与任务控制。页面由本应用直接提供，无需安装
                任何 App。
              </p>
            </div>
            <div className="lm-settings-row-control">
              <Toggle
                checked={state.enabled}
                onChange={toggleEnabled}
                disabled={busy}
                label="允许远程连接"
              />
            </div>
          </div>
          {state.enabled && (
            <div className="lm-settings-row">
              <div className="lm-settings-row-copy">
                <span className="lm-settings-row-title">已连接客户端</span>
                <p>当前接入的远程设备数量。</p>
              </div>
              <div className="lm-settings-row-control lm-settings-value">
                <Users size={14} />
                {state.clientCount}
              </div>
            </div>
          )}
        </div>
      </section>

      {state.enabled && (
        <>
          <section className="lm-settings-section">
            <h2>连接地址</h2>
            <div className="lm-settings-card">
              <div className="lm-settings-row lm-settings-row-top">
                <div className="lm-settings-row-copy">
                  <span className="lm-settings-row-title">局域网地址</span>
                  <p>同一 WiFi / 局域网内的设备用浏览器打开以下地址（带 #token 的链接会自动配对；不带令牌时可在页面上手动输入）。</p>
                  {state.lanUrls.length > 0 && (
                    <div className="lm-remote-urls">
                      {state.lanUrls.map((url) => (
                        <div key={url} className="lm-remote-url-row">
                          <code className="lm-settings-path">{url}</code>
                          <CopyButton text={buildPairingUrl(url, state.token)} label={`复制 ${url}`} />
                        </div>
                      ))}
                    </div>
                  )}
                  {state.lanUrls.length === 0 && (
                    <p className="lm-remote-empty">未检测到局域网地址，请检查网络连接。</p>
                  )}
                </div>
              </div>
              {qrUrl && (
                <div className="lm-remote-qr">
                  <img src={qrUrl} alt="远程连接二维码" width={200} height={200} />
                  <p>用手机扫码直接打开远程页面（已含令牌，自动配对）</p>
                </div>
              )}
            </div>
          </section>

          <section className="lm-settings-section">
            <h2>令牌</h2>
            <div className="lm-settings-card">
              <div className="lm-settings-row lm-settings-row-top">
                <div className="lm-settings-row-copy">
                  <span className="lm-settings-row-title">配对令牌</span>
                  <p>令牌即密码：远程客户端用它鉴权。重新生成后，旧令牌立即失效。</p>
                </div>
                <div className="lm-settings-row-control lm-remote-token-control">
                  <div className="lm-remote-token-box">
                    <KeyRound size={14} />
                    <code>
                      {showToken
                        ? state.token
                        : `${state.token.slice(0, 6)}••••••••••••••••${state.token.slice(-4)}`}
                    </code>
                    <button
                      type="button"
                      onClick={() => setShowToken((v) => !v)}
                      aria-label={showToken ? '隐藏令牌' : '显示令牌'}
                      title={showToken ? '隐藏令牌' : '显示令牌'}
                      className="rounded p-0.5 text-[var(--lm-text-muted)] transition-colors hover:text-[var(--lm-text-primary)]"
                    >
                      {showToken ? <EyeOff size={13} /> : <Eye size={13} />}
                    </button>
                  </div>
                  <div className="lm-remote-token-actions">
                    <CopyButton text={state.token} label="复制令牌" />
                    <button
                      type="button"
                      className="lm-settings-action"
                      disabled={busy}
                      onClick={() => void runMutation(() => window.lmcodeAPI.regenerateRemoteToken())}
                    >
                      <RefreshCw size={14} />
                      重新生成
                    </button>
                  </div>
                </div>
              </div>
            </div>
          </section>

          {firewall !== null && firewall.supported && !firewall.allowed && (
            <section className="lm-settings-section">
              <h2>防火墙放行</h2>
              <div className="lm-settings-card">
                <div className="lm-settings-row">
                  <div className="lm-settings-row-copy">
                    <span className="lm-settings-row-title">Windows 防火墙</span>
                    <p>手机扫码无法打开页面时，点击一键添加入站放行规则（需要管理员确认）。</p>
                    {firewall.error !== undefined && (
                      <p className="mt-1 text-[12px] text-[var(--lm-error)]" role="alert">
                        {firewall.error}
                      </p>
                    )}
                  </div>
                  <div className="lm-settings-row-control">
                    <button
                      type="button"
                      className="lm-settings-action"
                      disabled={repairingFirewall}
                      onClick={() => {
                        setRepairingFirewall(true)
                        void window.lmcodeAPI
                          .repairRemoteFirewall()
                          .then((next) => setFirewall(next))
                          .catch((err: unknown) => {
                            setFirewall({
                              supported: true,
                              allowed: false,
                              error: err instanceof Error ? err.message : '修复防火墙失败',
                            })
                          })
                          .finally(() => setRepairingFirewall(false))
                      }}
                    >
                      {repairingFirewall ? '等待授权…' : '一键放行'}
                    </button>
                  </div>
                </div>
              </div>
            </section>
          )}

          <section className="lm-settings-section">
            <h2>端口</h2>
            <div className="lm-settings-card">
              <div className="lm-settings-row">
                <div className="lm-settings-row-copy">
                  <span className="lm-settings-row-title">监听端口</span>
                  <p>远程服务的 HTTP/WebSocket 端口，修改后立即生效。</p>
                </div>
                <div className="lm-settings-row-control lm-remote-port-control">
                  <input
                    ref={portInputRef}
                    className={inputClass}
                    type="number"
                    min={1024}
                    max={65535}
                    value={portDraft}
                    disabled={busy}
                    onChange={(event) => setPortDraft(event.target.value)}
                  />
                  <button
                    type="button"
                    className="lm-settings-action"
                    disabled={busy || portDraft === String(state.port)}
                    onClick={() => void savePort()}
                  >
                    保存
                  </button>
                </div>
              </div>
            </div>
          </section>

          <section className="lm-settings-section">
            <h2>从外网连接（可选）</h2>
            <div className="lm-settings-card">
              <div className="lm-settings-row">
                <div className="lm-settings-row-copy">
                  <span className="lm-settings-row-title">公网穿透</span>
                  <p>
                    想在外面也能连上，请用穿透工具把端口 {state.port} 映射到公网，然后用手机打开
                    映射后的地址（把下面带令牌的链接域名换成穿透地址即可）：
                  </p>
                  <ul className="lm-remote-tunnel-list">
                    <li>
                      <code>Tailscale</code>
                      <span>：两台设备登录同一账号，直接用 Tailscale 分配的地址。</span>
                    </li>
                    <li>
                      <code>ngrok</code>
                      <span>：ngrok http {state.port}，用返回的 https 地址打开（带 #token 链接即可自动配对）。</span>
                    </li>
                    <li>
                      <code>frp</code>
                      <span>：映射 tcp 端口，打开 http://frp地址:端口/#token=… 即可。</span>
                    </li>
                  </ul>
                </div>
              </div>
            </div>
          </section>

          <div className="lm-settings-callout">
            <ShieldAlert size={17} />
            <div>
              <strong>安全提醒</strong>
              <p>
                远程连接会暴露会话、审批和任务控制能力。请勿把令牌发给他人，尽量使用
                wss / 可信网络，并在用完后关闭远程服务。
              </p>
            </div>
          </div>
        </>
      )}

      {error && <div className="lm-settings-callout lm-remote-error">{error}</div>}
    </div>
  )
}
