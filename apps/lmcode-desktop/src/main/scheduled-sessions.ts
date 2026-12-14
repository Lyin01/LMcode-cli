import * as fs from 'node:fs/promises'
import * as path from 'node:path'
import type { SessionSummary } from '@lmcode-cli/lmcode-sdk'

function interruptibleSleep(ms: number, isClosing: () => boolean): Promise<void> {
  return new Promise((resolve) => {
    const deadline = Date.now() + ms
    const tick = (): void => {
      if (isClosing() || Date.now() >= deadline) {
        resolve()
        return
      }
      const timer = setTimeout(tick, Math.min(50, deadline - Date.now()))
      timer.unref()
    }
    tick()
  })
}

/**
 * Cron jobs persist under the main agent's home — `<sessionDir>/agents/main/cron/<id>.json`
 * — because only the main agent owns a cron manager. The session root itself
 * never contains a `cron/` directory, so probing `<sessionDir>/cron` finds
 * nothing and silently disables background resume for every session.
 */
async function hasPersistedCronJob(session: SessionSummary): Promise<boolean> {
  try {
    const entries = await fs.readdir(
      path.join(session.sessionDir, 'agents', 'main', 'cron'),
      { withFileTypes: true },
    )
    return entries.some((entry) => entry.isFile() && entry.name.endsWith('.json'))
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === 'ENOENT') return false
    throw error
  }
}

const SCHEDULED_SCAN_CONCURRENCY = 16

export async function scheduledSessionIds(
  sessions: readonly SessionSummary[],
): Promise<readonly string[]> {
  if (sessions.length === 0) return []
  const scheduledFlags = Array.from({ length: sessions.length }, () => false)
  let nextIndex = 0
  const workerCount = Math.min(SCHEDULED_SCAN_CONCURRENCY, sessions.length)
  const worker = async (): Promise<void> => {
    for (;;) {
      const idx = nextIndex
      if (idx >= sessions.length) return
      nextIndex += 1
      const session = sessions[idx]!
      try {
        scheduledFlags[idx] = await hasPersistedCronJob(session)
      } catch (error) {
        // One corrupted session directory (permission error, invalid path,
        // etc.) must not fail the whole batch: the startup resume caller
        // swallows a rejection, which would silently skip every session's
        // persisted cron jobs. Skip the broken session instead.
        console.warn(
          `[scheduled-sessions] cannot inspect cron jobs for session ${session.id}, skipping`,
          error,
        )
        scheduledFlags[idx] = false
      }
    }
  }
  await Promise.all(Array.from({ length: workerCount }, () => worker()))
  return sessions.filter((_, idx) => scheduledFlags[idx] === true).map((session) => session.id)
}

export async function resumeScheduledSessions(input: {
  readonly listIds: () => Promise<readonly string[]>
  readonly resume: (id: string) => Promise<void>
  readonly isClosing: () => boolean
  readonly retryDelaysMs?: readonly number[]
  readonly sleep?: (ms: number) => Promise<void>
  readonly logWarn?: (message: string, error: unknown) => void
}): Promise<void> {
  const delays = input.retryDelaysMs ?? [0, 1_000, 4_000]
  const sleep = input.sleep ?? ((ms: number) => interruptibleSleep(ms, input.isClosing))
  let lastError: unknown
  let pendingIds: readonly string[] | undefined
  for (const delay of delays) {
    if (input.isClosing()) return
    if (delay > 0) await sleep(delay)
    if (input.isClosing()) return
    if (pendingIds === undefined) {
      try {
        pendingIds = await input.listIds()
      } catch (error) {
        lastError = error
        input.logWarn?.('scheduled session discovery failed, will retry', error)
        continue
      }
    }
    const failedIds: string[] = []
    for (const id of pendingIds) {
      if (input.isClosing()) return
      try {
        await input.resume(id)
      } catch (error) {
        lastError = error
        failedIds.push(id)
        input.logWarn?.(`cannot resume scheduled session ${id}`, error)
      }
    }
    if (failedIds.length === 0) return
    pendingIds = failedIds
  }
  if (lastError !== undefined) {
    input.logWarn?.('scheduled session discovery gave up', lastError)
  }
}
