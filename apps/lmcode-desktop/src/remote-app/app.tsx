import { useCallback, useEffect, useRef, useState } from 'react'
import type { ReactNode } from 'react'
import type { ApprovalRequest, ApprovalResponse, QuestionRequest, QuestionResult, SessionSummary } from '@lmcode-cli/lmcode-sdk'
import type { RemoteServerMessage } from '../shared/remote-types'
import { RemoteClient, remoteSocketUrl, type ConnectionPhase } from './client'
import { forgetToken, resolveInitialToken, saveToken } from './pairing'
import {
  appendUserItem,
  createTranscript,
  historyToTranscript,
  reduceTranscript,
  type TranscriptState,
} from './transcript'
import { ChatView } from './views/chat'
import { PairingView } from './views/pairing'
import { SessionsView, type CreateSessionParams } from './views/sessions'
import { ApprovalSheet, QuestionSheet } from './views/sheets'

interface PendingApproval {
  readonly requestId: string
  readonly request: ApprovalRequest
}

interface PendingQuestion {
  readonly requestId: string
  readonly request: QuestionRequest
}

export function App() {
  const [token, setToken] = useState<string | null>(() => resolveInitialToken())
  const [connectionNonce, setConnectionNonce] = useState(0)
  const [phase, setPhase] = useState<ConnectionPhase>('connecting')
  const [sessions, setSessions] = useState<readonly SessionSummary[]>([])
  const [projects, setProjects] = useState<readonly string[]>([])
  const [noProjectWorkDir, setNoProjectWorkDir] = useState<string | null>(null)
  const [activeId, setActiveId] = useState<string | null>(null)
  const [activeTitle, setActiveTitle] = useState('')
  const [transcript, setTranscript] = useState<TranscriptState>(() => createTranscript())
  const [transcriptLoading, setTranscriptLoading] = useState(false)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  // Queues, not single slots: the desktop can raise several approvals or
  // questions at once (parallel subagents, wolfpack), and a sheet that gets
  // overwritten here would leave its request unanswerable until the hub's
  // timeout cancels it.
  const [pendingApprovals, setPendingApprovals] = useState<readonly PendingApproval[]>([])
  const [pendingQuestions, setPendingQuestions] = useState<readonly PendingQuestion[]>([])

  const clientRef = useRef<RemoteClient | null>(null)
  const activeIdRef = useRef<string | null>(null)
  const runningRef = useRef(false)
  const openSeqRef = useRef(0)
  const transcriptSeqRef = useRef(0)

  useEffect(() => {
    activeIdRef.current = activeId
  }, [activeId])

  useEffect(() => {
    runningRef.current = transcript.running
  }, [transcript.running])

  const loadTranscript = useCallback(async (sessionId: string) => {
    const client = clientRef.current
    if (client === null) return
    const seq = (transcriptSeqRef.current += 1)
    setTranscriptLoading(true)
    try {
      const [history, statusResult] = await Promise.all([
        client.request('sessions.history', { id: sessionId }),
        client.request('sessions.status', { id: sessionId }).catch(() => null),
      ])
      if (transcriptSeqRef.current !== seq || activeIdRef.current !== sessionId) return
      const hydrated = historyToTranscript(Array.isArray(history) ? history : [])
      const statusRecord = statusResult as { isStreaming?: boolean } | null
      setTranscript(
        statusRecord?.isStreaming === true ? { ...hydrated, running: true } : hydrated,
      )
    } catch (loadError) {
      if (transcriptSeqRef.current === seq && activeIdRef.current === sessionId) {
        setError(errorText(loadError))
      }
    } finally {
      if (transcriptSeqRef.current === seq) {
        setTranscriptLoading(false)
      }
    }
  }, [])

  const refreshSessionList = useCallback(async () => {
    const client = clientRef.current
    if (client === null) return
    try {
      const list = await client.request('sessions.list', {})
      setSessions([...list])
    } catch (refreshError) {
      setError(errorText(refreshError))
    }
  }, [])

  /** Re-pull everything that may have moved while the socket was down. */
  const resync = useCallback(async () => {
    const client = clientRef.current
    if (client === null) return
    try {
      const [list, system, projectList] = await Promise.all([
        client.request('sessions.list', {}),
        client.request('system.info', {}),
        client.request('sessions.projects', {}),
      ])
      setSessions([...list])
      setProjects([...projectList])
      setNoProjectWorkDir(system.noProjectWorkDir ?? null)
      setError(null)
      const active = activeIdRef.current
      if (active !== null) await loadTranscript(active)
    } catch (syncError) {
      setError(errorText(syncError))
    }
  }, [loadTranscript])

  const handleServerMessage = useCallback(
    (message: RemoteServerMessage) => {
      switch (message.type) {
        case 'auth-ok':
          void resync()
          return
        case 'event': {
          const event = message.event
          if (event.type === 'session.meta.updated' && typeof event.title === 'string') {
            const nextTitle = event.title
            setSessions((previous) =>
              previous.map((session) =>
                session.id === message.sessionId ? { ...session, title: nextTitle } : session,
              ),
            )
          }
          if (message.sessionId === activeIdRef.current) {
            setTranscript((previous) => reduceTranscript(previous, event))
          }
          return
        }
        case 'approval':
          setPendingApprovals((previous) =>
            previous.some((pending) => pending.requestId === message.requestId)
              ? previous
              : [...previous, { requestId: message.requestId, request: message.request }],
          )
          return
        case 'question':
          setPendingQuestions((previous) =>
            previous.some((pending) => pending.requestId === message.requestId)
              ? previous
              : [...previous, { requestId: message.requestId, request: message.request }],
          )
          return
        case 'settled':
          setPendingApprovals((previous) =>
            previous.filter((pending) => pending.requestId !== message.requestId),
          )
          setPendingQuestions((previous) =>
            previous.filter((pending) => pending.requestId !== message.requestId),
          )
          return
        default:
          return
      }
    },
    [resync],
  )

  useEffect(() => {
    if (token === null) return
    const client = new RemoteClient(remoteSocketUrl(window.location), token)
    clientRef.current = client
    const unsubscribe = client.subscribe({
      onPhase: (next) => {
        setPhase(next)
        // Drop stale prompt sheets when disconnected; the server replays all
        // still-live approvals/questions immediately after `auth-ok` on reconnect.
        if (next === 'offline' || next === 'unauthorized') {
          setPendingApprovals([])
          setPendingQuestions([])
        }
      },
      onMessage: (message) => handleServerMessage(message),
    })
    client.connect()
    return () => {
      unsubscribe()
      client.close()
      if (clientRef.current === client) clientRef.current = null
    }
  }, [token, connectionNonce, handleServerMessage])

  const openSession = useCallback(
    async (id: string) => {
      const client = clientRef.current
      if (client === null) return
      const seq = (openSeqRef.current += 1)
      setBusy(true)
      setError(null)
      try {
        const resumed = await client.request('sessions.resume', { id })
        if (openSeqRef.current !== seq) return
        activeIdRef.current = id
        setActiveId(id)
        setActiveTitle(
          resumed.summary.title?.trim() || resumed.summary.lastPrompt?.trim() || '会话',
        )
        setTranscript(createTranscript())
        await loadTranscript(id)
      } catch (openError) {
        if (openSeqRef.current === seq) setError(errorText(openError))
      } finally {
        if (openSeqRef.current === seq) setBusy(false)
      }
    },
    [loadTranscript],
  )

  const createSession = useCallback(
    async (params: CreateSessionParams) => {
      const client = clientRef.current
      if (client === null) return
      setBusy(true)
      setError(null)
      try {
        const summary = await client.request('sessions.create', params)
        await openSession(summary.id)
      } catch (createError) {
        setError(errorText(createError))
      } finally {
        setBusy(false)
      }
    },
    [openSession],
  )

  const leaveSession = useCallback(() => {
    activeIdRef.current = null
    setActiveId(null)
    setActiveTitle('')
    setTranscript(createTranscript())
    void refreshSessionList()
  }, [refreshSessionList])

  const sendMessage = useCallback(
    async (text: string) => {
      const client = clientRef.current
      const sessionId = activeIdRef.current
      const trimmed = text.trim()
      if (client === null || sessionId === null || trimmed.length === 0) return
      setError(null)
      setTranscript((previous) => appendUserItem(previous, trimmed))
      try {
        if (runningRef.current) {
          await client.request('chat.steer', { sessionId, text: trimmed })
        } else {
          await client.request('chat.send', { sessionId, text: trimmed })
        }
        void refreshSessionList()
      } catch (sendError) {
        setError(errorText(sendError))
      }
    },
    [refreshSessionList],
  )

  const cancelRun = useCallback(async () => {
    const client = clientRef.current
    const sessionId = activeIdRef.current
    if (client === null || sessionId === null) return
    setError(null)
    try {
      await client.request('chat.cancel', { sessionId })
    } catch (cancelError) {
      setError(errorText(cancelError))
    }
  }, [])

  const respondApproval = useCallback((requestId: string, response: ApprovalResponse) => {
    const sent = clientRef.current?.respondApproval(requestId, response) ?? false
    if (!sent) {
      setError('当前已离线，请等待重连后再提交审批')
      return
    }
    setPendingApprovals((previous) =>
      previous.filter((pending) => pending.requestId !== requestId),
    )
  }, [])

  const respondQuestion = useCallback((requestId: string, result: QuestionResult) => {
    const sent = clientRef.current?.respondQuestion(requestId, result) ?? false
    if (!sent) {
      setError('当前已离线，请等待重连后再提交回答')
      return
    }
    setPendingQuestions((previous) =>
      previous.filter((pending) => pending.requestId !== requestId),
    )
  }, [])

  const submitToken = useCallback((next: string) => {
    const trimmed = next.trim()
    if (trimmed.length === 0) return
    saveToken(trimmed)
    setError(null)
    setPhase('connecting')
    setToken(trimmed)
    setConnectionNonce((value) => value + 1)
  }, [])

  const forgetDevice = useCallback(() => {
    forgetToken()
    activeIdRef.current = null
    setToken(null)
    setPhase('connecting')
    setSessions([])
    setProjects([])
    setActiveId(null)
    setActiveTitle('')
    setTranscript(createTranscript())
  }, [])

  const pairingRequired = token === null || phase === 'unauthorized'
  const showSplash =
    !pairingRequired && activeId === null && sessions.length === 0 && phase !== 'online'
  const showConnectionBanner = !pairingRequired && !showSplash && phase !== 'online'

  let body: ReactNode
  if (pairingRequired) {
    body = (
      <PairingView
        error={
          phase === 'unauthorized'
            ? '配对令牌已失效，请重新扫码，或在电脑上复制新的令牌。'
            : error
        }
        busy={false}
        canForget={token !== null}
        onSubmit={submitToken}
        onForget={forgetDevice}
      />
    )
  } else if (showSplash) {
    body = (
      <div className="rm-splash">
        <div className="rm-logo">LMCODE</div>
        <p className="rm-muted">{phase === 'offline' ? '连接断开，正在重连…' : '正在连接电脑…'}</p>
      </div>
    )
  } else if (activeId === null) {
    body = (
      <SessionsView
        sessions={sessions}
        projects={projects}
        noProjectWorkDir={noProjectWorkDir}
        busy={busy}
        onOpen={(id) => void openSession(id)}
        onRefresh={() => void refreshSessionList()}
        onCreate={(params) => void createSession(params)}
      />
    )
  } else {
    body = (
      <ChatView
        title={activeTitle}
        phase={phase}
        running={transcript.running}
        loading={transcriptLoading}
        items={transcript.items}
        onBack={leaveSession}
        onSend={(text) => void sendMessage(text)}
        onCancel={() => void cancelRun()}
      />
    )
  }

  const activeApproval = pendingApprovals[0]
  const activeQuestion = pendingQuestions[0]

  return (
    <div className="rm-app">
      {showConnectionBanner && (
        <div className="rm-banner">
          {phase === 'connecting' ? '正在连接电脑…' : '连接断开，正在重连…'}
        </div>
      )}
      {error !== null && !pairingRequired && (
        <div className="rm-banner rm-banner-error">
          <span>{error}</span>
          <button className="rm-ghost" type="button" onClick={() => setError(null)}>
            知道了
          </button>
        </div>
      )}
      {body}
      {activeApproval !== undefined && (
        <ApprovalSheet
          key={activeApproval.requestId}
          request={activeApproval.request}
          onRespond={(response) => respondApproval(activeApproval.requestId, response)}
        />
      )}
      {activeQuestion !== undefined && (
        <QuestionSheet
          key={activeQuestion.requestId}
          request={activeQuestion.request}
          onSubmit={(result) => respondQuestion(activeQuestion.requestId, result)}
        />
      )}
    </div>
  )
}

function errorText(error: unknown): string {
  return error instanceof Error ? error.message : String(error)
}
