import * as fs from 'node:fs/promises'
import * as path from 'node:path'

const RESERVATION_DIRECTORY = '.lmcode-worktree-reservations'
const MAX_CANDIDATES = 1_000
const STALE_LOCK_TTL_MS = 5 * 60_000
const WINDOWS_RESERVED_DEVICE_RE = /^(?:con|prn|aux|nul|com[1-9]|lpt[1-9])(?:\.|$)/i

export interface WorktreePathReservation {
  readonly path: string
  readonly release: () => Promise<void>
}

export function worktreeSlug(branchName: string): string {
  const sanitized = branchName
    .replace(/[^a-zA-Z0-9._-]+/g, '-')
    .replace(/^[-.]+|[-.\s]+$/g, '')
    .slice(0, 80)
    .replace(/[-.\s]+$/g, '')
  if (!sanitized || sanitized === '.' || sanitized === '..') return 'worktree'
  if (WINDOWS_RESERVED_DEVICE_RE.test(sanitized)) {
    return `wt-${sanitized}`.slice(0, 80).replace(/[-.\s]+$/g, '') || 'worktree'
  }
  return sanitized
}

function isProcessAlive(pid: number): boolean {
  if (!Number.isInteger(pid) || pid <= 0) return false
  try {
    process.kill(pid, 0)
    return true
  } catch (error) {
    return errorCode(error) !== 'ESRCH'
  }
}

async function tryReclaimStaleLock(lockPath: string): Promise<boolean> {
  let stale = false
  try {
    const [raw, stat] = await Promise.all([
      fs.readFile(lockPath, 'utf8').catch(() => ''),
      fs.stat(lockPath),
    ])
    const ageMs = Date.now() - stat.mtimeMs
    if (ageMs > STALE_LOCK_TTL_MS) {
      stale = true
    } else if (raw.trim().length > 0) {
      try {
        const parsed: unknown = JSON.parse(raw)
        if (typeof parsed === 'object' && parsed !== null) {
          const record = parsed as { pid?: unknown; createdAt?: unknown }
          if (
            typeof record.createdAt === 'number' &&
            Number.isFinite(record.createdAt) &&
            Date.now() - record.createdAt > STALE_LOCK_TTL_MS
          ) {
            stale = true
          } else if (
            typeof record.pid === 'number' &&
            record.pid !== process.pid &&
            !isProcessAlive(record.pid)
          ) {
            stale = true
          }
        }
      } catch {
        // Ignore unparseable metadata while the lock is still fresh.
      }
    }
  } catch {
    return false
  }
  if (!stale) return false
  try {
    await fs.unlink(lockPath)
    return true
  } catch {
    return false
  }
}

function errorCode(error: unknown): string | undefined {
  if (typeof error !== 'object' || error === null) return undefined
  const code = (error as { code?: unknown }).code
  return typeof code === 'string' ? code : undefined
}

/**
 * Atomically reserve a candidate worktree directory below `baseDir` by
 * exclusively creating a lock file (`wx`) in a per-repository reservation
 * container. The caller holds the reservation until Git registration and
 * discovery finish; a concurrent request colliding on the same slug moves on
 * to a suffixed candidate instead of sharing the path. A candidate that
 * already exists on disk is skipped without touching its contents.
 */
export async function reserveWorktreePath(
  baseDir: string,
  branchName: string,
): Promise<WorktreePathReservation> {
  const slug = worktreeSlug(branchName)
  const reservationDir = path.join(baseDir, RESERVATION_DIRECTORY)
  await fs.mkdir(reservationDir, { recursive: true })

  for (let suffix = 1; suffix <= MAX_CANDIDATES; suffix += 1) {
    const candidateName = suffix === 1 ? slug : `${slug}-${suffix}`
    const candidatePath = path.join(baseDir, candidateName)
    const lockPath = path.join(reservationDir, `${candidateName}.lock`)
    let lockHandle: fs.FileHandle | undefined
    for (let attempt = 0; attempt < 2; attempt += 1) {
      try {
        lockHandle = await fs.open(lockPath, 'wx')
        break
      } catch (error) {
        if (errorCode(error) === 'EEXIST') {
          if (attempt === 0 && (await tryReclaimStaleLock(lockPath))) continue
          break
        }
        throw error
      }
    }
    if (lockHandle === undefined) continue

    await lockHandle
      .writeFile(JSON.stringify({ pid: process.pid, createdAt: Date.now() }), 'utf8')
      .catch(() => undefined)

    let released = false
    const release = async (): Promise<void> => {
      if (released) return
      released = true
      await lockHandle.close().catch(() => undefined)
      await fs.unlink(lockPath).catch((error: unknown) => {
        if (errorCode(error) !== 'ENOENT') throw error
      })
    }

    try {
      await fs.lstat(candidatePath)
      // The candidate already exists on disk; skip it and leave whatever it
      // contains to its owner.
      await release()
    } catch (error) {
      if (errorCode(error) === 'ENOENT') return { path: candidatePath, release }
      await release()
      throw error
    }
  }
  throw new Error('无法为工作树分配目录')
}

/**
 * Failure cleanup for a worktree path Git never populated: remove the
 * directory only while it is still empty, so a concurrent request that has
 * already checked out files into it is never deleted. Returns whether the
 * directory was removed.
 */
export async function removeEmptyWorktreeDirectory(targetPath: string): Promise<boolean> {
  try {
    await fs.rmdir(targetPath)
    return true
  } catch (error) {
    const code = errorCode(error)
    if (code === 'ENOENT' || code === 'ENOTEMPTY' || code === 'EEXIST') return false
    throw error
  }
}
