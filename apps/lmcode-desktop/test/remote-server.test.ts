import { mkdir, mkdtemp, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { WebSocket } from 'ws'
import type { Session } from '@lmcode-cli/lmcode-sdk'
import { InteractionHub } from '../src/main/remote/interaction-hub'
import { RemoteBridge, type RemoteConnection } from '../src/main/remote/remote-bridge'
import { RemoteServer } from '../src/main/remote/remote-server'
import { buildPairingUrl, readPairingToken } from '../src/shared/remote-pairing'
import type { RemoteClientMessage, RemoteServerMessage, RemoteState } from '../src/shared/remote-types'

// ── Minimal fakes ──────────────────────────────────────────────────────

function fakeHarness() {
  const sessions = new Map<string, Session>()
  return {
    configPath: 'C:/fake/.lmcode/config.toml',
    homeDir: 'C:/fake/.lmcode',
    listSessions: async () => [],
    resumeSession: async ({ id }: { id: string }) => {
      const existing = sessions.get(id)
      if (existing) return existing
      const summary = {
        id,
        workDir: 'C:/work',
        sessionDir: 'C:/sessions/' + id,
        createdAt: 1,
        updatedAt: 1,
        title: 'fake',
      }
      const session = {
        id,
        summary,
        workDir: 'C:/work',
        onEvent: () => () => undefined,
        isOpen: true,
        isClosed: false,
        setApprovalHandler: () => undefined,
        setQuestionHandler: () => undefined,
        getContext: async () => ({ history: [{ role: 'user', content: 'hi' }] }),
        getStatus: async () => ({
          thinkingLevel: 'medium',
          permission: 'manual',
          planMode: false,
          contextTokens: 0,
          maxContextTokens: 1000,
          contextUsage: 0,
        }),
        prompt: async () => undefined,
        steer: async () => undefined,
        cancel: async () => undefined,
        setModel: async () => undefined,
        setThinking: async () => undefined,
        setPermission: async () => undefined,
        setPlanMode: async () => undefined,
        getResumeState: () => undefined,
        createGoal: async () => ({
          goalId: 'g1',
          objective: 'test',
          status: 'active',
          turnsUsed: 0,
          tokensUsed: 0,
          wallClockMs: 0,
          budget: null,
          notes: [],
        }),
        getGoal: async () => ({ goal: null }),
        updateGoalStatus: async () => null,
        cancelGoal: async () => null,
        listCronJobs: async () => [],
        createCronJob: async () => ({ id: 'c1', cron: '* * * * *', prompt: 'p' }),
        deleteCronJob: async () => undefined,
        listBackgroundTasks: async () => [],
        stopBackgroundTask: async () => undefined,
        getBackgroundTaskOutput: async () => '',
        listSkills: async () => [],
        activateSkill: async () => undefined,
        listMcpServers: async () => [],
        reconnectMcpServer: async () => undefined,
        addMcpServer: async () => undefined,
        stopMcpServer: async () => undefined,
        removeMcpServer: async () => undefined,
        close: async () => undefined,
      } as unknown as Session
      sessions.set(id, session)
      return session
    },
    createSession: async () => sessions.values().next().value,
    renameSession: async () => undefined,
    deleteSession: async () => undefined,
    closeSession: async () => undefined,
    getConfig: async () => ({}),
    setConfig: async (patch: unknown) => patch,
  }
}

function fakeMemoryStore() {
  return {
    list: async () => ({ memos: [], total: 0 }),
    search: async () => ({ memos: [], total: 0 }),
    delete: async () => true,
    close: async () => undefined,
  } as never
}

interface OpenedServer {
  server: RemoteServer
  bridge: RemoteBridge
  hub: InteractionHub
  url: string
  httpUrl: string
  state: () => RemoteState
  close(): Promise<void>
}

async function openServer(
  token = 'test-token',
  webRoot = join(tmpdir(), 'lmcode-remote-web-absent'),
): Promise<OpenedServer> {
  const hub = new InteractionHub()
  const harness = fakeHarness() as never
  const bridge = new RemoteBridge(harness, hub, 'C:/no-project', fakeMemoryStore())
  const state: RemoteState = {
    enabled: true,
    port: 0,
    token,
    lanUrls: ['http://127.0.0.1:0'],
    clientCount: 0,
    version: 'test',
  }
  const server: RemoteServer = new RemoteServer({
    bridge,
    hub,
    getToken: () => token,
    getState: () => ({ ...state, clientCount: server.clientCount }),
    webRoot,
  })
  await server.listen(0)
  const address = server['httpServer'].address()
  const port = typeof address === 'object' && address !== null ? address.port : 0
  return {
    server,
    bridge,
    hub,
    url: `ws://127.0.0.1:${port}/ws`,
    httpUrl: `http://127.0.0.1:${port}`,
    state: () => ({ ...state, clientCount: server.clientCount }),
    close: async () => {
      await server.close()
      await bridge.close()
    },
  }
}

function connect(url: string): Promise<WebSocket> {
  return new Promise((resolve, reject) => {
    const ws = new WebSocket(url)
    ws.once('open', () => resolve(ws))
    ws.once('error', reject)
  })
}

function nextMessage<T extends { type: string } = RemoteServerMessage>(
  ws: WebSocket,
  type?: string,
): Promise<T> {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error('message timeout')), 2000)
    const onMessage = (data: Buffer): void => {
      const message = JSON.parse(data.toString('utf8')) as RemoteServerMessage
      if (type !== undefined && message.type !== type) return
      clearTimeout(timer)
      ws.off('message', onMessage)
      resolve(message as unknown as T)
    }
    ws.on('message', onMessage)
  })
}

function send(ws: WebSocket, message: RemoteClientMessage): void {
  ws.send(JSON.stringify(message))
}

let servers: OpenedServer[] = []
let tempDirs: string[] = []

afterEach(async () => {
  await Promise.all(servers.map((s) => s.close()))
  servers = []
  await Promise.all(tempDirs.map((dir) => rm(dir, { recursive: true, force: true })))
  tempDirs = []
})

describe('RemoteServer protocol', () => {
  it('does not count or fan out to an unauthenticated socket', async () => {
    const opened = await openServer('secret')
    servers.push(opened)
    await connect(opened.url)
    expect(opened.server.clientCount).toBe(0)

    opened.bridge['broadcastEvent']('session-a', {
      type: 'session.meta.updated',
      sessionId: 'session-a',
      agentId: 'main',
      title: 'renamed',
      patch: { title: 'renamed' },
    } as never)
    expect(opened.server.clientCount).toBe(0)
  })

  it('rejects an oversized payload before authentication', async () => {
    const opened = await openServer()
    servers.push(opened)
    const ws = await connect(opened.url)
    const closed = new Promise<number>((resolve) => ws.on('close', (code) => resolve(code)))
    ws.send(Buffer.alloc(5_000, 0x61))
    await expect(closed).resolves.toBe(1009)
    expect(opened.server.clientCount).toBe(0)
  })

  it('closes the socket when the first frame is JSON null', async () => {
    const opened = await openServer()
    servers.push(opened)
    const ws = await connect(opened.url)
    const closed = new Promise<number>((resolve) => ws.on('close', (code) => resolve(code)))
    ws.send('null')
    await expect(closed).resolves.toBe(1007)
    expect(opened.server.clientCount).toBe(0)
  })

  it('rejects a socket that does not authenticate first', async () => {
    const opened = await openServer()
    servers.push(opened)
    const ws = await connect(opened.url)
    const closed = new Promise<void>((resolve) => ws.on('close', () => resolve()))
    send(ws, { type: 'ping', t: 1 })
    await closed
    expect(ws.readyState).toBe(WebSocket.CLOSED)
  })

  it('rejects an invalid token', async () => {
    const opened = await openServer('secret')
    servers.push(opened)
    const ws = await connect(opened.url)
    const closed = new Promise<void>((resolve) => ws.on('close', () => resolve()))
    send(ws, { type: 'auth', token: 'wrong' })
    await closed
    expect(ws.readyState).toBe(WebSocket.CLOSED)
  })

  it('authenticates with the right token and answers requests', async () => {
    const opened = await openServer('secret')
    servers.push(opened)
    const ws = await connect(opened.url)

    send(ws, { type: 'auth', token: 'secret' })
    const authOk = await nextMessage<{ type: 'auth-ok' }>(ws, 'auth-ok')
    expect(authOk.type).toBe('auth-ok')

    send(ws, {
      type: 'request',
      id: 'req-1',
      method: 'sessions.list',
      params: {},
    })
    const response = await nextMessage<{ type: 'response'; id: string; ok: boolean; result?: unknown }>(
      ws,
      'response',
    )
    expect(response.id).toBe('req-1')
    expect(response.ok).toBe(true)
    expect(response.result).toEqual([])

    send(ws, {
      type: 'request',
      id: 'req-2',
      method: 'sessions.history',
      params: { id: 'session-a' },
    })
    const history = await nextMessage<{ type: 'response'; id: string; ok: boolean; result?: unknown }>(
      ws,
      'response',
    )
    expect(history.ok).toBe(true)
    expect(history.result).toEqual([{ role: 'user', content: 'hi' }])
  })

  it('reports method errors in the response instead of dropping the socket', async () => {
    const opened = await openServer('secret')
    servers.push(opened)
    const ws = await connect(opened.url)
    send(ws, { type: 'auth', token: 'secret' })
    await nextMessage(ws, 'auth-ok')

    send(ws, { type: 'request', id: 'bad', method: 'sessions.history', params: {} })
    const response = await nextMessage<{ type: 'response'; ok: boolean; error?: string }>(
      ws,
      'response',
    )
    expect(response.ok).toBe(false)
    expect(response.error).toMatch(/missing required string parameter "id"/)
    expect(ws.readyState).toBe(WebSocket.OPEN)
  })

  it('rejects unknown methods', async () => {
    const opened = await openServer('secret')
    servers.push(opened)
    const ws = await connect(opened.url)
    send(ws, { type: 'auth', token: 'secret' })
    await nextMessage(ws, 'auth-ok')

    send(ws, { type: 'request', id: 'x', method: 'nope.unknown', params: {} })
    const response = await nextMessage<{ type: 'response'; ok: boolean; error?: string }>(ws, 'response')
    expect(response.ok).toBe(false)
    expect(response.error).toMatch(/Unknown remote method/)
  })

  it('answers ping with pong', async () => {
    const opened = await openServer('secret')
    servers.push(opened)
    const ws = await connect(opened.url)
    send(ws, { type: 'auth', token: 'secret' })
    await nextMessage(ws, 'auth-ok')

    send(ws, { type: 'ping', t: 42 })
    const pong = await nextMessage<{ type: 'pong'; t: number }>(ws, 'pong')
    expect(pong.t).toBe(42)
  })

  it('forwards session events to connected clients', async () => {
    const opened = await openServer('secret')
    servers.push(opened)
    const ws = await connect(opened.url)
    send(ws, { type: 'auth', token: 'secret' })
    await nextMessage(ws, 'auth-ok')

    send(ws, { type: 'request', id: 'h', method: 'sessions.history', params: { id: 'session-a' } })
    await nextMessage(ws, 'response')

    // Emit an event through the bridge as the SDK would.
    opened.bridge['broadcastEvent']('session-a', {
      type: 'session.meta.updated',
      sessionId: 'session-a',
      agentId: 'main',
      title: 'renamed',
      patch: { title: 'renamed' },
    } as never)

    const event = await nextMessage<{ type: 'event'; sessionId: string }>(ws, 'event')
    expect(event.sessionId).toBe('session-a')
  })

  it('broadcasts approval requests and accepts a client response', async () => {
    const opened = await openServer('secret')
    servers.push(opened)
    const ws = await connect(opened.url)
    send(ws, { type: 'auth', token: 'secret' })
    await nextMessage(ws, 'auth-ok')

    // Drive the hub exactly as the SDK's reverse-RPC handler would: the hub
    // fans the request out to the remote surface, which pushes it to the socket.
    const pending = opened.hub.requestApproval('session-a', { toolCallId: 't1', toolName: 'Bash', action: 'run', display: { kind: 'generic', summary: 'run' } })
    const approvalMsg = await nextMessage<{
      type: 'approval'
      requestId: string
      sessionId: string
      request: { action: string }
    }>(ws, 'approval')
    expect(approvalMsg.sessionId).toBe('session-a')
    expect(approvalMsg.request.action).toBe('run')

    send(ws, {
      type: 'approval',
      requestId: approvalMsg.requestId,
      response: { decision: 'approved' },
    })
    await expect(pending).resolves.toEqual({ decision: 'approved' })
  })

  it('settles a question frame without a result as a dismissal', async () => {
    const opened = await openServer('secret')
    servers.push(opened)
    const ws = await connect(opened.url)
    send(ws, { type: 'auth', token: 'secret' })
    await nextMessage(ws, 'auth-ok')

    const pending = opened.hub.requestQuestion('session-a', {
      questions: [{ id: 'q1', question: '继续？' }],
    } as never)
    const questionMessage = await nextMessage<{ type: 'question'; requestId: string }>(ws, 'question')

    // A non-conforming client may omit `result`; it must settle as a
    // dismissal rather than delivering `undefined` to the consumer.
    ws.send(JSON.stringify({ type: 'question', requestId: questionMessage.requestId }))
    await expect(pending).resolves.toBeNull()
  })

  it('tracks and broadcasts client count changes in state', async () => {
    const opened = await openServer('secret')
    servers.push(opened)
    const ws = await connect(opened.url)
    send(ws, { type: 'auth', token: 'secret' })
    await nextMessage(ws, 'auth-ok')
    expect(opened.state().clientCount).toBe(1)

    const ws2 = await connect(opened.url)
    send(ws2, { type: 'auth', token: 'secret' })
    await nextMessage(ws2, 'auth-ok')
    expect(opened.state().clientCount).toBe(2)

    ws2.close()
    await new Promise((resolve) => setTimeout(resolve, 50))
    expect(opened.state().clientCount).toBe(1)
  })

  it('ignores frames from a socket that token rotation disconnected', async () => {
    const opened = await openServer('secret')
    servers.push(opened)
    const ws = await connect(opened.url)
    send(ws, { type: 'auth', token: 'secret' })
    await nextMessage(ws, 'auth-ok')

    const serverSocket = [...(opened.server['sockets'] as Set<WebSocket>)][0]
    if (serverSocket === undefined) throw new Error('expected an accepted socket')
    const invoke = vi.spyOn(opened.bridge, 'invoke')

    opened.server.disconnectAll(4003, 'token rotated')
    // Delivered through the same listener a client that ignores the close
    // frame would hit; a revoked socket must not reach the bridge.
    serverSocket.emit(
      'message',
      Buffer.from(
        JSON.stringify({ type: 'request', id: 'r1', method: 'sessions.list', params: {} }),
      ),
    )
    expect(invoke).not.toHaveBeenCalled()
  })

  it('caps unauthenticated sockets per IP so one host cannot starve pairing', async () => {
    const opened = await openServer('secret')
    servers.push(opened)
    const first = await connect(opened.url)
    const second = await connect(opened.url)

    const third = new WebSocket(opened.url)
    const closed = new Promise<number>((resolve) => third.on('close', (code) => resolve(code)))
    await new Promise<void>((resolve, reject) => {
      third.once('open', () => resolve())
      third.once('error', reject)
    })

    await expect(closed).resolves.toBe(1013)
    expect(first.readyState).toBe(WebSocket.OPEN)
    expect(second.readyState).toBe(WebSocket.OPEN)
  })

  it('refuses to authenticate a socket beyond the client cap', async () => {
    const opened = await openServer('secret')
    servers.push(opened)
    const connections = opened.server['connections']
    const fakeConnection = { isOpen: true, send: () => undefined } as unknown as RemoteConnection
    for (let index = 0; index < 15; index += 1) {
      connections.set({} as WebSocket, fakeConnection)
    }

    const ws = await connect(opened.url)
    // The last slot fills after the transport accepted the socket but before
    // it authenticates; the authenticated set must stay capped.
    connections.set({} as WebSocket, fakeConnection)
    const closed = new Promise<number>((resolve) => ws.on('close', (code) => resolve(code)))
    send(ws, { type: 'auth', token: 'secret' })

    await expect(closed).resolves.toBe(1013)
    expect(opened.server.clientCount).toBe(16)
  })

  it('reaps a socket that never answers the heartbeat ping', async () => {
    vi.useFakeTimers()
    try {
      const opened = await openServer('secret')
      servers.push(opened)
      const ws = await connect(opened.url)
      send(ws, { type: 'auth', token: 'secret' })
      await nextMessage(ws, 'auth-ok')

      const serverSocket = [...(opened.server['sockets'] as Set<WebSocket>)][0]
      if (serverSocket === undefined) throw new Error('expected an accepted socket')
      // Simulate a peer that stopped answering: the ping never reaches the
      // wire, so no pong ever comes back.
      serverSocket.ping = () => undefined
      const closed = new Promise<void>((resolve) => ws.on('close', () => resolve()))

      await vi.advanceTimersByTimeAsync(30_000)
      await vi.advanceTimersByTimeAsync(30_000)
      await closed
      expect(ws.readyState).toBe(WebSocket.CLOSED)
    } finally {
      vi.useRealTimers()
    }
  })

  it('terminates a stalled slow-consumer socket when outbound bufferedAmount exceeds the cap', async () => {
    const opened = await openServer('backpressure-token')
    servers.push(opened)

    const ws = await connect(opened.url)
    send(ws, { type: 'auth', token: 'backpressure-token' })
    await nextMessage(ws, 'auth-ok')
    expect(opened.server.clientCount).toBe(1)

    const serverSocket = [...opened.server['sockets']][0]!
    Object.defineProperty(serverSocket, 'bufferedAmount', {
      configurable: true,
      get: () => 9 * 1024 * 1024,
    })

    const closed = new Promise<void>((resolve) => ws.on('close', () => resolve()))
    opened.server.broadcastState()
    await closed

    expect(ws.readyState).toBe(WebSocket.CLOSED)
    expect(opened.server.clientCount).toBe(0)
  })
})

describe('RemoteServer static mobile page', () => {
  async function makeWebRoot(): Promise<string> {
    const dir = await mkdtemp(join(tmpdir(), 'lmcode-remote-web-'))
    tempDirs.push(dir)
    await writeFile(join(dir, 'index.html'), '<!doctype html><title>LMCODE 远程</title>')
    await writeFile(join(dir, 'app.css'), 'body { color: red }')
    return dir
  }

  it('serves the built-in page while /health and the WebSocket keep working', async () => {
    const opened = await openServer('pairing-token', await makeWebRoot())
    servers.push(opened)

    const page = await fetch(`${opened.httpUrl}/`)
    expect(page.status).toBe(200)
    expect(page.headers.get('content-type')).toContain('text/html')
    expect(page.headers.get('cache-control')).toBe('no-store')
    expect(page.headers.get('content-security-policy')).toContain("default-src 'none'")
    expect(await page.text()).toContain('LMCODE 远程')

    const css = await fetch(`${opened.httpUrl}/app.css`)
    expect(css.status).toBe(200)
    expect(css.headers.get('content-type')).toContain('text/css')

    const health = await fetch(`${opened.httpUrl}/health`)
    expect(health.status).toBe(200)
    expect(await health.json()).toMatchObject({ ok: true })

    // The QR URL carries the pairing token in the fragment; a phone can pair
    // straight from it (fragments never reach the HTTP layer).
    const pairingUrl = buildPairingUrl(opened.httpUrl, 'pairing-token')
    expect(new URL(pairingUrl).hash).toBe('#token=pairing-token')
    const ws = await connect(opened.url)
    send(ws, { type: 'auth', token: readPairingToken(new URL(pairingUrl).hash) ?? '' })
    await expect(nextMessage(ws, 'auth-ok')).resolves.toMatchObject({ type: 'auth-ok' })
    ws.close()
  })

  it('does not expose files outside the web root over HTTP', async () => {
    const parent = await mkdtemp(join(tmpdir(), 'lmcode-remote-web-parent-'))
    tempDirs.push(parent)
    await writeFile(join(parent, 'secret.txt'), 'top-secret')
    const webRoot = join(parent, 'app')
    await mkdir(webRoot)
    await writeFile(join(webRoot, 'index.html'), 'ok')

    const opened = await openServer('secret', webRoot)
    servers.push(opened)
    const response = await fetch(`${opened.httpUrl}/..%5Csecret.txt`)
    expect(response.status).toBe(404)
    expect(await response.text()).not.toContain('top-secret')
  })
})
