/**
 * Low-level POSIX durability primitives.
 *
 * Two concerns that every durable write must handle:
 *   1. file *contents* — solved by `fh.sync()` after the write
 *   2. directory *entries* — solved by opening the parent directory and
 *      calling `fh.sync()` on the directory handle
 *
 * `fh.sync()` on a file does NOT guarantee that the directory entry
 * pointing at that file has been committed. On POSIX a crash between
 * the file-content fsync and the parent-directory fsync can leave the
 * file's bytes on disk with no visible name. The primary durable path
 * is POSIX; Windows is best-effort — NTFS's MoveFileEx commits the
 * dirent inside the file fsync, so a separate directory fsync is a
 * no-op (and EISDIR-fails on `open(dir, 'r')`).
 */
import { randomBytes } from 'node:crypto';
import * as nodeFs from 'node:fs';
import { open, rename, unlink } from 'node:fs/promises';

/**
 * Open a directory read-only and fsync it, then close. Used to make a
 * freshly-created or renamed file's directory entry durable.
 *
 * Windows: noop. `open(dir, 'r')` throws EISDIR, and NTFS commits the
 * dirent transaction inside the file fsync anyway — the separate dir
 * fsync would buy nothing even if we could issue it.
 */
export async function syncDir(dirPath: string): Promise<void> {
  if (process.platform === 'win32') return;
  const dirFh = await open(dirPath, 'r');
  try {
    await dirFh.sync();
  } finally {
    await dirFh.close();
  }
}

/**
 * atomicWrite — cross-platform atomic file replacement.
 *
 * Guarantees that readers never observe a half-written file:
 *   1. Write content to a uniquely-named temp file in the same directory.
 *   2. fsync the temp file so the bytes are durable.
 *   3. rename(tmp, target) — atomic on POSIX.
 *   4. On any failure before the rename, unlink the temp file (best effort).
 *
 * Does NOT fsync the parent directory; callers that need full POSIX
 * crash durability should `await syncDir(dirname(path))` after this call.
 *
 * NOT suitable for append-only paths (wire.jsonl). Those use
 * `JournalWriter.append()` which writes at the current file position.
 */

/**
 * fsync a file descriptor using the callback-based `fs.fsync`. We go
 * through the module namespace (`nodeFs.fsync`) rather than
 * `FileHandle.sync()` so vitest's `vi.spyOn(fs, 'fsync')` can
 * intercept the call for fault-injection tests.
 */
function syncFd(fd: number): Promise<void> {
  return new Promise<void>((resolve, reject) => {
    nodeFs.fsync(fd, (err) => {
      if (err) {
        reject(err);
        return;
      }
      resolve();
    });
  });
}

const WINDOWS_RENAME_RETRY_DELAYS_MS = [15, 40, 100, 200] as const;

function isTransientWindowsRenameError(error: unknown): boolean {
  const code = (error as NodeJS.ErrnoException | null)?.code;
  return code === 'EPERM' || code === 'EACCES' || code === 'EBUSY';
}

function delayMs(ms: number): Promise<void> {
  return new Promise((resolve) => {
    setTimeout(resolve, ms);
  });
}

async function renameWithWindowsRetry(
  tmpPath: string,
  filePath: string,
  platform: NodeJS.Platform = process.platform,
): Promise<void> {
  if (platform !== 'win32') {
    await rename(tmpPath, filePath);
    return;
  }

  // Node/libuv `fs.rename` on Windows maps to `MoveFileExW(..., MOVEFILE_REPLACE_EXISTING)`,
  // which atomically replaces an existing destination without deleting it first.
  // Pre-unlinking `filePath` would create a crash/race window where the live file
  // vanishes completely. Instead, rename directly and retry transient Windows
  // sharing locks (antivirus scanners, search indexers, concurrent readers).
  for (let attempt = 0; ; attempt += 1) {
    try {
      await rename(tmpPath, filePath);
      return;
    } catch (error) {
      const waitMs = WINDOWS_RENAME_RETRY_DELAYS_MS[attempt];
      if (!isTransientWindowsRenameError(error) || waitMs === undefined) {
        throw error;
      }
      await delayMs(waitMs);
    }
  }
}

/**
 * Atomically write `content` to `filePath`. If the target already exists
 * it is replaced; if it does not exist it is created.
 *
 * @param filePath — absolute or relative path to the target file.
 * @param content  — string or binary payload to write.
 * @param _syncOverride — test seam: override the fsync implementation for
 *   fault injection. Production callers must never supply this.
 */
export interface AtomicWriteOptions {
  readonly mode?: number;
}

export async function atomicWrite(
  filePath: string,
  content: string | Uint8Array,
  _syncOverride?: (fd: number) => Promise<void>,
  options?: AtomicWriteOptions,
): Promise<void> {
  const hex = randomBytes(4).toString('hex');
  const tmpPath = `${filePath}.tmp.${process.pid}.${hex}`;
  let renamed = false;
  try {
    const fh =
      options?.mode !== undefined ? await open(tmpPath, 'w', options.mode) : await open(tmpPath, 'w');
    try {
      if (options?.mode !== undefined && process.platform !== 'win32') {
        await fh.chmod(options.mode);
      }
      await fh.writeFile(content);
      await (_syncOverride ?? syncFd)(fh.fd);
    } finally {
      await fh.close();
    }
    await renameWithWindowsRetry(tmpPath, filePath);
    renamed = true;
  } finally {
    if (!renamed) {
      try {
        await unlink(tmpPath);
      } catch {
        /* ignore — file may not exist if open itself failed */
      }
    }
  }
}
