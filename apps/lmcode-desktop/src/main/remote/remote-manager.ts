import { existsSync } from 'node:fs'
import { readFile, writeFile, mkdir, rename } from 'node:fs/promises'
import { dirname, join } from 'node:path'
import os from 'node:os'
import { randomBytes } from 'node:crypto'
import type { LmcodeHarness, Logger } from '@lmcode-cli/lmcode-sdk'
import type { MemoryMemoStore } from '@lmcode/memory'
import type { RemoteConfig, RemoteState } from '../../shared/remote-types.js'
import { RemoteBridge } from './remote-bridge.js'
import { RemoteServer } from './remote-server.js'
import type { InteractionHub } from './interaction-hub.js'

const DEFAULT_PORT = 37_991
const CONFIG_FILENAME = 'remote-config.json'
const MIN_PORT = 1024
const MAX_PORT = 65_535

export interface RemoteManagerOptions {
  readonly harness: LmcodeHarness
  readonly hub: InteractionHub
  readonly memoryStore: MemoryMemoStore
  /** Directory that holds the persisted remote config (the runtime userData). */
  readonly configDir: string
  /** Built-in mobile page served by the remote HTTP server (`out/remote-app/`). */
  readonly webRoot: string
  readonly version: string
  readonly noProjectWorkDir: string
  readonly logger?: Logger | undefined
  /** Notified on every state change (used to push updates to the renderer). */
  readonly onStateChange?: ((state: RemoteState) => void) | undefined
  /** Fired after a remote client persists config (usage cache, etc.). */
  readonly onConfigChanged?: (() => void) | undefined
}

function defaultToken(): string {
  return randomBytes(32).toString('hex')
}

function defaultConfig(): RemoteConfig {
  return { enabled: false, port: DEFAULT_PORT, token: defaultToken() }
}

/**
 * Owns the remote service lifecycle: persisted on/off state, the pairing
 * token, LAN URLs and the HTTP+WebSocket server. The service is opt-in —
 * it stays off until the user enables it in the desktop settings panel.
 *
 * The pairing token is read through `getToken` on every authentication, so
 * regenerating it invalidates previously issued tokens immediately. The
 * memory store is borrowed from the app lifecycle and never closed here.
 */
export class RemoteManager {
  private config: RemoteConfig = defaultConfig()
  private readonly configPath: string
  private bridge: RemoteBridge | undefined
  private server: RemoteServer | undefined
  private starting: Promise<void> | undefined
  private mutationQueue: Promise<void> = Promise.resolve()
  private hostReleaseSession: ((sessionId: string) => Promise<void>) | undefined
  private hostSessionActive: ((sessionId: string) => boolean) | undefined

  private serializeMutation<T>(fn: () => Promise<T>): Promise<T> {
    const run = this.mutationQueue.then(fn, fn)
    this.mutationQueue = run.then(
      () => undefined,
      () => undefined,
    )
    return run
  }

  constructor(private readonly options: RemoteManagerOptions) {
    this.configPath = join(options.configDir, CONFIG_FILENAME)
  }

  get enabled(): boolean {
    return this.config.enabled
  }

  get port(): number {
    return this.config.port
  }

  /** Full state snapshot for the renderer and remote clients. */
  getState(): RemoteState {
    return {
      enabled: this.config.enabled,
      port: this.config.port,
      token: this.config.token,
      lanUrls: this.computeLanUrls(this.config.port),
      clientCount: this.server?.clientCount ?? 0,
      version: this.options.version,
    }
  }

  /** Load persisted config and start the service if it was enabled. */
  async init(): Promise<void> {
    try {
      const raw = await readFile(this.configPath, 'utf8')
      const parsed = JSON.parse(raw) as Partial<RemoteConfig>
      this.config = {
        enabled: parsed.enabled === true,
        port: isFiniteNumber(parsed.port) ? parsed.port : DEFAULT_PORT,
        token:
          typeof parsed.token === 'string' && parsed.token.length > 0
            ? parsed.token
            : defaultToken(),
      }
    } catch {
      // No config yet: defaults apply.
    }
    if (this.config.enabled) {
      try {
        await this.startServer()
      } catch (error) {
        // A port conflict must not take the whole desktop down: fall back to
        // disabled and persist, so the next launch does not retry a broken
        // configuration silently.
        this.options.logger?.error('remote server failed to start during init', {
          port: this.config.port,
          error: error instanceof Error ? error.message : String(error),
        })
        this.config = { ...this.config, enabled: false }
        await this.persist()
      }
    }
  }

  async setEnabled(enabled: boolean): Promise<RemoteState> {
    return this.serializeMutation(async () => {
      if (enabled) {
        try {
          await this.startServer()
        } catch (error) {
          this.config = { ...this.config, enabled: false }
          this.emitStateChange()
          throw error
        }
        this.config = { ...this.config, enabled: true }
      } else {
        this.config = { ...this.config, enabled: false }
        await this.stopServer()
      }
      await this.persist()
      this.emitStateChange()
      return this.getState()
    })
  }

  async setPort(port: number): Promise<RemoteState> {
    return this.serializeMutation(async () => {
      const normalized = Math.floor(port)
      if (!isFiniteNumber(normalized) || normalized < MIN_PORT || normalized > MAX_PORT) {
        throw new Error(`Remote port must be between ${MIN_PORT} and ${MAX_PORT}`)
      }
      const wasRunning = this.server !== undefined
      const previousPort = this.config.port
      if (wasRunning) await this.stopServer()
      this.config = { ...this.config, port: normalized }
      if (wasRunning) {
        try {
          await this.startServer()
        } catch (error) {
          // Roll the port back and try to restore the previous server, so the
          // reported state never claims a port that is not actually serving.
          this.config = { ...this.config, port: previousPort }
          try {
            await this.startServer()
          } catch (restoreError) {
            // The old port is gone too (e.g. taken by another process in the
            // meantime). Reporting `enabled` while nothing listens would be a
            // lie, so fall back to disabled exactly like a failed init.
            this.options.logger?.error('remote server failed to restore the previous port', {
              port: previousPort,
              error: restoreError instanceof Error ? restoreError.message : String(restoreError),
            })
            this.config = { ...this.config, enabled: false }
            await this.persist()
            this.emitStateChange()
            throw error
          }
          throw error
        }
      }
      await this.persist()
      this.emitStateChange()
      return this.getState()
    })
  }

  async regenerateToken(): Promise<RemoteState> {
    return this.serializeMutation(async () => {
      this.config = { ...this.config, token: defaultToken() }
      await this.persist()
      this.server?.disconnectAll(4003, 'token rotated')
      this.emitStateChange()
      return this.getState()
    })
  }

  dropSession(sessionId: string): void {
    this.bridge?.dropSession(sessionId)
  }

  setHostReleaseSession(handler: ((sessionId: string) => Promise<void>) | undefined): void {
    this.hostReleaseSession = handler
  }

  setHostSessionActive(checker: ((sessionId: string) => boolean) | undefined): void {
    this.hostSessionActive = checker
  }

  async close(): Promise<void> {
    await this.stopServer()
  }

  // ── Internals ─────────────────────────────────────────────────────

  private async startServer(): Promise<void> {
    if (this.server !== undefined) return
    if (this.starting !== undefined) {
      await this.starting
      if (this.server !== undefined) return
    }
    const run = this.openServer()
    this.starting = run
    try {
      await run
    } finally {
      if (this.starting === run) this.starting = undefined
    }
  }

  private async openServer(): Promise<void> {
    if (this.server !== undefined) return
    if (!existsSync(join(this.options.webRoot, 'index.html'))) {
      this.options.logger?.warn(
        'remote mobile page is missing; run the desktop build to populate out/remote-app',
        { webRoot: this.options.webRoot },
      )
    }
    const bridge = new RemoteBridge(
      this.options.harness,
      this.options.hub,
      this.options.noProjectWorkDir,
      this.options.memoryStore,
      this.options.onConfigChanged,
      (sessionId) => this.hostReleaseSession?.(sessionId) ?? Promise.resolve(),
      (sessionId) => this.hostSessionActive?.(sessionId) ?? false,
    )
    const server = new RemoteServer({
      bridge,
      hub: this.options.hub,
      getToken: () => this.config.token,
      getState: () => this.getState(),
      webRoot: this.options.webRoot,
      onClientsChanged: () => this.emitStateChange(),
      logger: this.options.logger,
    })
    try {
      await server.listen(this.config.port)
    } catch (error) {
      await bridge.close().catch(() => undefined)
      const detail = error instanceof Error ? error.message : String(error)
      throw new Error(`无法启动远程服务（端口 ${this.config.port}）：${detail}`)
    }
    this.bridge = bridge
    this.server = server
  }

  private async stopServer(): Promise<void> {
    // A start that is still inside `listen()` has not published `this.server`
    // yet; wait for it first so disabling cannot race past a server that is
    // about to come up, which would leave a listening port behind a disabled
    // (and persisted) state.
    const starting = this.starting
    if (starting !== undefined) await starting.catch(() => undefined)
    const server = this.server
    const bridge = this.bridge
    this.server = undefined
    this.bridge = undefined
    if (server !== undefined) await server.close()
    if (bridge !== undefined) await bridge.close()
  }

  private async persist(): Promise<void> {
    await mkdir(dirname(this.configPath), { recursive: true })
    const tmpPath = `${this.configPath}.${String(process.pid)}.tmp`
    await writeFile(tmpPath, JSON.stringify(this.config, null, 2), {
      encoding: 'utf8',
      mode: 0o600,
    })
    await rename(tmpPath, this.configPath)
  }

  private emitStateChange(): void {
    this.options.onStateChange?.(this.getState())
  }

  private computeLanUrls(port: number): string[] {
    const candidates: LanCandidate[] = []
    const interfaces = os.networkInterfaces()
    for (const [interfaceName, entries] of Object.entries(interfaces)) {
      if (entries === undefined) continue
      for (const entry of entries) {
        if (entry.family === 'IPv4' && !entry.internal) {
          candidates.push({ address: entry.address, interfaceName })
        }
      }
    }
    // Prefer real LAN addresses: virtual adapters (VPN clients, WSL / Hyper-V
    // switches, etc.) are often listed first by the OS but are unreachable
    // from a phone on the same WiFi.
    return rankLanCandidates(candidates).map((address) => `http://${address}:${port}`)
  }
}

/** True for RFC1918 private IPv4 addresses — the ones a phone can normally reach. */
export function isPrivateIpv4(address: string): boolean {
  const octets = address.split('.')
  if (octets.length !== 4) return false
  const first = Number(octets[0])
  const second = Number(octets[1])
  if (!Number.isInteger(first) || !Number.isInteger(second)) return false
  if (first === 10) return true
  if (first === 192 && second === 168) return true
  if (first === 172 && second >= 16 && second <= 31) return true
  return false
}

export interface LanCandidate {
  readonly address: string
  /** OS adapter name (e.g. "WLAN", "vEthernet (WSL)"); absent when unknown. */
  readonly interfaceName?: string
}

/**
 * Adapter names of host-only virtual networks. Their addresses sit in private
 * ranges (WSL and Hyper-V hand out 172.16/12, Docker 172.17/16, VMware and
 * VirtualBox 192.168.x) so the address alone cannot tell them from the real
 * LAN, yet nothing outside this machine can reach them.
 */
const VIRTUAL_ADAPTER_PATTERN =
  /vethernet|wsl|hyper-v|vmware|vmnet|virtualbox|vboxnet|docker|virbr|^br-|^veth|tailscale|zerotier|wireguard|openvpn|^(?:utun|tun|tap)\d*$/i

export function isVirtualAdapterName(interfaceName: string | undefined): boolean {
  return interfaceName !== undefined && VIRTUAL_ADAPTER_PATTERN.test(interfaceName)
}

/**
 * Order LAN addresses for the pairing QR / address list: private ranges on
 * physical adapters first (reachable from a phone), then private ranges on
 * virtual adapters, then everything else, link-local last. Deterministic for
 * equal ranks so the QR does not flap between restarts.
 */
export function rankLanCandidates(candidates: readonly LanCandidate[]): string[] {
  return [...candidates]
    .sort((left, right) => {
      const rankDifference = lanCandidateRank(left) - lanCandidateRank(right)
      return rankDifference !== 0 ? rankDifference : left.address.localeCompare(right.address)
    })
    .map((candidate) => candidate.address)
}

/** Address-only ranking, for callers that do not know the adapter names. */
export function rankLanAddresses(addresses: readonly string[]): string[] {
  return rankLanCandidates(addresses.map((address) => ({ address })))
}

function lanCandidateRank(candidate: LanCandidate): number {
  if (candidate.address.startsWith('169.254.')) return 3
  if (!isPrivateIpv4(candidate.address)) return 2
  return isVirtualAdapterName(candidate.interfaceName) ? 1 : 0
}

function isFiniteNumber(value: unknown): value is number {
  return typeof value === 'number' && Number.isFinite(value)
}
