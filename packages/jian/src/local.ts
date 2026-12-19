import { randomUUID } from 'node:crypto';
import type { ChildProcess } from 'node:child_process';
import { spawn } from 'node:child_process';
import { constants as fsConstants, type Dirent } from 'node:fs';
import {
  lstat,
  mkdir,
  open,
  readdir,
  readFile,
  realpath as fsRealpath,
  rename,
  stat,
  unlink,
  writeFile,
} from 'node:fs/promises';
import { homedir } from 'node:os';
import { dirname, isAbsolute, join, normalize } from 'pathe';
import type { Readable, Writable } from 'node:stream';

import { detectEnvironmentFromNode, type Environment } from './environment';
import { JianFileExistsError } from './errors';
import { BufferedReadable, decodeTextWithErrors, globPatternToRegex } from './internal';
import type { Jian } from './jian';
import type { JianProcess } from './process';
import type { StatResult } from './types';

const isWindows: boolean = process.platform === 'win32';
const TASKKILL_TIMEOUT_MS = 3_000;

let taskkillQueue: Promise<void> = Promise.resolve();

function resolveTaskkillExecutable(): string {
  const systemRoot = process.env['SystemRoot']?.trim();
  return systemRoot && systemRoot.length > 0
    ? `${systemRoot}\\System32\\taskkill.exe`
    : 'taskkill';
}

function runTaskkillOnce(args: readonly string[]): Promise<{ code: number | null; errored: boolean }> {
  return new Promise((resolve) => {
    let settled = false;
    const finish = (code: number | null, errored: boolean): void => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      resolve({ code, errored });
    };
    const killer = spawn(resolveTaskkillExecutable(), [...args], {
      stdio: 'ignore',
      windowsHide: true,
    });
    const timer = setTimeout(() => {
      try {
        killer.kill();
      } catch {
        // Best-effort cleanup of a stalled taskkill.exe.
      }
      finish(null, true);
    }, TASKKILL_TIMEOUT_MS);
    timer.unref?.();
    killer.once('error', () => finish(null, true));
    killer.once('close', (code) => finish(code, false));
  });
}

/**
 * Serialize `taskkill.exe` invocations on Windows to prevent known OS-level
 * deadlocks when multiple child process trees are torn down concurrently.
 */
function runTaskkillSerialized(
  args: readonly string[],
): Promise<{ code: number | null; errored: boolean }> {
  const next = taskkillQueue.then(() => runTaskkillOnce(args));
  taskkillQueue = next.then(
    () => undefined,
    () => undefined,
  );
  return next;
}

/**
 * Decide whether a spawn of `command` should pass `windowsVerbatimArguments`.
 *
 * When the command is `cmd.exe`/`cmd` (Windows only), the remaining args
 * usually carry a full command line after `/c` — e.g.
 * `exec('cmd.exe', '/c', 'echo x> "C:\\some path\\f.txt"')`. Node's default
 * argument escaping rewraps that string and corrupts shell metacharacters
 * around quoted redirect targets, so cmd.exe sees mangled `>`/`&` operators
 * and fails with "The filename, directory name, or volume label syntax is
 * incorrect." Verbatim mode hands the args to cmd.exe untouched, which is the
 * only correct way to invoke `cmd.exe /c "<command line>"`.
 *
 * We deliberately scope this to cmd: ordinary programs (e.g. `node -e '<code>'`)
 * still need Node's normal per-arg escaping so that spaces/quotes inside a
 * single argument survive.
 */
function shouldUseVerbatimArgs(command: string): boolean {
  if (!isWindows) return false;
  // Match `cmd` / `cmd.exe`, optionally with a directory prefix, case-insensitive
  // (Windows paths are case-insensitive and callers may pass `CMD.EXE`).
  const base = command.replace(/^.*[\\/]/, '').toLowerCase();
  return base === 'cmd.exe' || base === 'cmd';
}

class LocalProcess implements JianProcess {
  readonly stdin: Writable;
  readonly stdout: Readable;
  readonly stderr: Readable;
  readonly pid: number;

  private readonly _child: ChildProcess;
  private _exitCode: number | null = null;
  private _streamsClosed = false;
  private _groupSignaled = false;
  private readonly _exitPromise: Promise<number>;

  constructor(child: ChildProcess) {
    if (child.stdin === null || child.stdout === null || child.stderr === null) {
      throw new Error('Process must be created with stdin/stdout/stderr pipes.');
    }

    this._child = child;
    this.stdin = child.stdin;
    this.stdout = new BufferedReadable(child.stdout);
    this.stderr = new BufferedReadable(child.stderr);
    this.pid = child.pid ?? -1;

    child.once('close', () => {
      this._streamsClosed = true;
    });

    if (child.exitCode !== null || child.signalCode !== null) {
      this._exitCode = child.exitCode ?? -1;
      this._exitPromise = Promise.resolve(this._exitCode);
    } else {
      this._exitPromise = new Promise<number>((resolve, reject) => {
        child.on('exit', (code: number | null) => {
          this._exitCode = code ?? -1;
          resolve(this._exitCode);
        });
        child.on('error', (error: Error) => {
          reject(error);
        });
      });
      // Prevent unhandled rejection if the child errors before a caller awaits wait().
      this._exitPromise.catch(() => undefined);
    }
  }

  get exitCode(): number | null {
    return this._exitCode;
  }

  async wait(): Promise<number> {
    return this._exitPromise;
  }

  async killProcessGroup(signal?: NodeJS.Signals): Promise<void> {
    if (this.pid <= 0) return;

    if (isWindows) {
      // On Windows, `taskkill /T /PID` can still terminate live children while
      // the root shell is alive. Once the root PID has exited, higher-level
      // orphan sweepers handle detached grandchildren.
      if (
        this._exitCode === null &&
        this._child.exitCode === null &&
        this._child.signalCode === null
      ) {
        await this.kill(signal ?? 'SIGKILL');
      }
      return;
    }

    // On POSIX, `detached: true` made this child a process-group leader
    // (pgid === pid). Signal the group at most once so backgrounded
    // grandchildren (such as headless browsers) cannot outlive the command
    // without risking signaling a later recycled PID.
    if (this._groupSignaled) return;
    this._groupSignaled = true;
    try {
      process.kill(-this.pid, signal ?? 'SIGKILL');
    } catch (error) {
      const err = error as NodeJS.ErrnoException;
      if (err.code === 'ESRCH' || err.code === 'EPERM') return;
      throw error;
    }
  }

  async kill(signal?: NodeJS.Signals): Promise<void> {
    if (this.pid <= 0) {
      return;
    }

    const directChildExited =
      this._exitCode !== null ||
      this._child.exitCode !== null ||
      this._child.signalCode !== null;

    // On POSIX, a shell can exit while a backgrounded grandchild still holds
    // stdout/stderr pipes open (`!this._streamsClosed`). Signal the process
    // group before giving up so leaked grandchildren do not keep the command
    // hanging until timeout or survive after teardown.
    if (directChildExited) {
      if (!isWindows && !this._streamsClosed && !this._groupSignaled) {
        await this.killProcessGroup(signal ?? 'SIGTERM');
      }
      return;
    }

    // On Windows, `ChildProcess.kill()` only signals the shell parent, leaving
    // grandchildren alive. Use serialized `taskkill /T` with a bounded timeout
    // so concurrent teardowns cannot deadlock taskkill.exe.
    if (isWindows) {
      const useForce = signal === 'SIGKILL';
      const taskkillArgs = useForce
        ? ['/T', '/F', '/PID', String(this.pid)]
        : ['/T', '/PID', String(this.pid)];
      const result = await runTaskkillSerialized(taskkillArgs);
      if (
        !useForce &&
        !result.errored &&
        result.code !== 0 &&
        this._exitCode === null &&
        this._child.exitCode === null &&
        this._child.signalCode === null
      ) {
        // Headless console processes (e.g. bash.exe/node.exe with windowsHide)
        // have no window loop and reject graceful `taskkill /T` immediately
        // (exit code 128). Escalate to `/T /F` instead of stalling callers for
        // the full grace period.
        const forced = await runTaskkillSerialized(['/T', '/F', '/PID', String(this.pid)]);
        if (forced.errored) {
          try {
            this._child.kill();
          } catch {
            // Best-effort fallback.
          }
        }
        return;
      }
      if (result.errored) {
        try {
          this._child.kill();
        } catch {
          // Best-effort fallback.
        }
      }
      return;
    }

    // On POSIX, `detached:true` makes the child a process-group leader
    // (pgid === pid). A plain `ChildProcess.kill()` still only signals the
    // direct child, so a shell like `bash -c 'sleep 100 & sleep 100'` leaves
    // grandchildren orphaned. `process.kill(-pid, signal)` signals the group
    // (negative pid = process-group id under POSIX kill(2)).
    const sig = signal ?? 'SIGTERM';
    try {
      process.kill(-this.pid, sig);
      if (sig === 'SIGKILL') this._groupSignaled = true;
    } catch (error) {
      const err = error as NodeJS.ErrnoException;
      // ESRCH = group already gone (child exited + reaped between
      // `wait()` racing spawn + this call). Treat as successful kill.
      if (err.code === 'ESRCH') {
        this._groupSignaled = true;
        return Promise.resolve();
      }
      // EPERM is typically a misconfiguration (e.g. non-detached
      // spawn earlier in the file); fall back to direct `.kill()` so
      // we at least signal the direct child instead of throwing.
      if (err.code === 'EPERM') {
        try {
          this._child.kill(sig);
        } catch {
          /* best effort */
        }
        return Promise.resolve();
      }
      throw error;
    }
    return Promise.resolve();
  }
}

/**
 * A JIAN implementation that directly interacts with the local filesystem.
 *
 * Note: LocalJian maintains its own per-instance working directory (`_cwd`)
 * rather than mutating `process.cwd()`. This lets multiple LocalJian instances
 * coexist with independent cwds (e.g. when switching contexts via
 * `runWithJian`) without cross-polluting each other's relative-path resolution.
 */
export class LocalJian implements Jian {
  readonly name: string = 'local';
  readonly osEnv: Environment;
  private _cwd: string;

  private constructor(osEnv: Environment, cwd?: string) {
    // After construction we never touch `process.cwd()` / `process.chdir()`
    // — all path resolution goes through `this._cwd`. The default seeds
    // from `process.cwd()` but callers can pin to anything via `withCwd`
    // (or supplying `cwd` directly).
    this._cwd = normalize(cwd ?? process.cwd());
    this.osEnv = osEnv;
  }

  /**
   * Construct a fresh `LocalJian` after probing the host environment.
   *
   * Each call returns a new instance with its own `_cwd`; concurrent
   * callers can therefore operate on independent working directories
   * without polluting one another.
   */
  static async create(): Promise<LocalJian> {
    const osEnv = await detectEnvironmentFromNode();
    return new LocalJian(osEnv);
  }

  withCwd(cwd: string): LocalJian {
    return new LocalJian(this.osEnv, cwd);
  }

  private _resolvePath(path: string): string {
    if (isAbsolute(path)) return normalize(path);
    return join(this._cwd, path);
  }

  pathClass(): 'posix' | 'win32' {
    return isWindows ? 'win32' : 'posix';
  }

  normpath(path: string): string {
    return normalize(path);
  }

  gethome(): string {
    return normalize(homedir());
  }

  getcwd(): string {
    return this._cwd;
  }

  /**
   * Change the working directory of this LocalJian instance.
   *
   * Unlike Python's `os.chdir`, this is instance-scoped and never touches
   * `process.cwd()`. Child processes spawned via {@link exec} inherit this
   * instance's `_cwd`; concurrent LocalJian instances each carry their own
   * independent cwd. If you need Python-compatible process-global cwd,
   * call `process.chdir(x)` directly.
   */
  async chdir(path: string): Promise<void> {
    const resolved = this._resolvePath(path);
    const s = await stat(resolved);
    if (!s.isDirectory()) {
      throw new Error(`Not a directory: ${resolved}`);
    }
    this._cwd = resolved;
  }

  async stat(path: string, options?: { followSymlinks?: boolean }): Promise<StatResult> {
    const resolved = this._resolvePath(path);
    const followSymlinks = options?.followSymlinks ?? true;
    const s = followSymlinks ? await stat(resolved) : await lstat(resolved);
    return {
      stMode: s.mode,
      stIno: s.ino,
      stDev: s.dev,
      stNlink: s.nlink,
      stUid: s.uid,
      stGid: s.gid,
      stSize: s.size,
      stAtime: s.atimeMs / 1000,
      stMtime: s.mtimeMs / 1000,
      stCtime: isWindows ? s.birthtimeMs / 1000 : s.ctimeMs / 1000,
    };
  }

  async realpath(path: string): Promise<string> {
    return normalize(await fsRealpath(this._resolvePath(path)));
  }

  async *iterdir(path: string): AsyncGenerator<string> {
    const resolved = this._resolvePath(path);
    const entries = await readdir(resolved);
    for (const entry of entries) {
      // Use join so root paths like "/" or "C:\\" don't produce "//entry"
      // or "C:\\\\entry" — join normalizes trailing separators correctly.
      yield join(resolved, entry);
    }
  }

  async *glob(
    path: string,
    pattern: string,
    options?: { caseSensitive?: boolean },
  ): AsyncGenerator<string> {
    const resolved = this._resolvePath(path);
    const caseSensitive = options?.caseSensitive ?? this.pathClass() !== 'win32';
    const normalizedPattern = this.pathClass() === 'win32' ? pattern.replaceAll('\\', '/') : pattern;
    // Strip redundant `.` / empty segments (e.g. `./src/*.ts`, `a//b`, trailing `/`)
    // and collapse consecutive `**` (`**/**` -> `**`) to avoid O(2^depth) traversal.
    const patternParts: string[] = [];
    for (const part of normalizedPattern.split('/')) {
      if (part === '' || part === '.') continue;
      if (part === '**' && patternParts.at(-1) === '**') continue;
      patternParts.push(part);
    }
    yield* this._globWalk(resolved, patternParts, caseSensitive);
  }

  // Directory entries use `withFileTypes: true` so ordinary files avoid a
  // redundant per-entry `lstat()` syscall. Symbolic links are yielded when a
  // terminal pattern matches them, but are never recursed into as directories,
  // preventing symlink cycles and out-of-root escapes.
  private async *_globWalk(
    basePath: string,
    patternParts: string[],
    caseSensitive: boolean,
  ): AsyncGenerator<string> {
    if (patternParts.length === 0) {
      return;
    }

    const [currentPattern, ...remainingParts] = patternParts;

    if (currentPattern === '**') {
      let dirents;
      try {
        dirents = await readdir(basePath, { withFileTypes: true });
      } catch {
        return;
      }

      if (remainingParts.length > 0) {
        // Evaluate zero-directory match against the already-read dirents to
        // avoid reading every directory twice during `**` traversal.
        yield* this._globWalkFromDirents(basePath, dirents, remainingParts, caseSensitive);
      } else {
        yield basePath;
      }

      for (const dirent of dirents) {
        const entry = dirent.name;
        // Skip heavy VCS/build/dependency trees during `**` traversal unless
        // the remaining pattern explicitly targets them.
        if (
          (entry === '.git' ||
            entry === 'node_modules' ||
            entry === 'target' ||
            entry === 'dist' ||
            entry === '.turbo' ||
            entry === '.next' ||
            entry === '.venv' ||
            entry === '__pycache__') &&
          !remainingParts.some((p) => p === entry || p.includes(entry))
        ) {
          continue;
        }
        const fullPath = join(basePath, entry);
        if (dirent.isDirectory() && !dirent.isSymbolicLink()) {
          yield* this._globWalk(fullPath, patternParts, caseSensitive);
        } else if (remainingParts.length === 0) {
          yield fullPath;
        }
      }
    } else {
      let dirents;
      try {
        dirents = await readdir(basePath, { withFileTypes: true });
      } catch {
        return;
      }
      yield* this._globWalkFromDirents(basePath, dirents, patternParts, caseSensitive);
    }
  }

  private async *_globWalkFromDirents(
    basePath: string,
    dirents: readonly Dirent[],
    patternParts: string[],
    caseSensitive: boolean,
  ): AsyncGenerator<string> {
    if (patternParts.length === 0) return;
    const [currentPattern, ...remainingParts] = patternParts;
    if (currentPattern === '**') {
      yield* this._globWalk(basePath, patternParts, caseSensitive);
      return;
    }
    const regex = globPatternToRegex(currentPattern ?? '', caseSensitive);
    for (const dirent of dirents) {
      const entry = dirent.name;
      if (!regex.test(entry)) continue;
      const fullPath = join(basePath, entry);
      if (remainingParts.length === 0) {
        yield fullPath;
      } else if (dirent.isDirectory() && !dirent.isSymbolicLink()) {
        yield* this._globWalk(fullPath, remainingParts, caseSensitive);
      }
    }
  }

  async readBytes(path: string, n?: number): Promise<Buffer> {
    const resolved = this._resolvePath(path);
    if (n === undefined) {
      return Buffer.from(await readFile(resolved));
    }
    const fh = await open(resolved, 'r');
    try {
      const buf = Buffer.alloc(n);
      const { bytesRead } = await fh.read(buf, 0, n, 0);
      return buf.subarray(0, bytesRead);
    } finally {
      await fh.close();
    }
  }

  async readText(
    path: string,
    options?: { encoding?: BufferEncoding; errors?: 'strict' | 'replace' | 'ignore' },
  ): Promise<string> {
    const resolved = this._resolvePath(path);
    const encoding = options?.encoding ?? 'utf-8';
    const errors = options?.errors ?? 'strict';
    const data = await readFile(resolved);
    return decodeTextWithErrors(data, encoding, errors);
  }

  async *readLines(
    path: string,
    options?: { encoding?: BufferEncoding; errors?: 'strict' | 'replace' | 'ignore' },
  ): AsyncGenerator<string> {
    const resolved = this._resolvePath(path);
    const encoding = options?.encoding ?? 'utf-8';
    const errors = options?.errors ?? 'strict';
    const buf = await readFile(resolved);
    const content = decodeTextWithErrors(buf, encoding, errors);
    const lines = content.split('\n');
    for (let i = 0; i < lines.length; i++) {
      const line = lines[i];
      if (line === undefined) continue;
      if (i < lines.length - 1) {
        yield line + '\n';
      } else if (line !== '') {
        yield line;
      }
    }
  }

  async writeBytes(path: string, data: Buffer): Promise<number> {
    const resolved = this._resolvePath(path);
    await writeFile(resolved, data);
    return data.length;
  }

  async writeText(
    path: string,
    data: string,
    options?: { mode?: 'w' | 'a'; encoding?: BufferEncoding },
  ): Promise<number> {
    const resolved = this._resolvePath(path);
    const encoding = options?.encoding ?? 'utf-8';
    const mode = options?.mode ?? 'w';
    const bytes = Buffer.from(data, encoding);
    if (mode === 'a') {
      const noFollow = typeof fsConstants.O_NOFOLLOW === 'number' ? fsConstants.O_NOFOLLOW : 0;
      const flags =
        fsConstants.O_WRONLY | fsConstants.O_CREAT | fsConstants.O_APPEND | noFollow;
      const fh = await open(resolved, flags, 0o666);
      try {
        await fh.writeFile(bytes);
      } finally {
        await fh.close();
      }
      return data.length;
    }

    // Atomic overwrite via temp file in the same directory + fsync + rename:
    // prevents partial truncation on crash/ENOSPC and refuses to follow a
    // leaf symlink swapped into place between approval and write.
    let existingMode: number | undefined;
    try {
      const ls = await lstat(resolved);
      if (ls.isDirectory()) {
        const err = new Error(`EISDIR: illegal operation on a directory, open '${resolved}'`) as NodeJS.ErrnoException;
        err.code = 'EISDIR';
        throw err;
      }
      if (ls.isFile()) {
        existingMode = ls.mode & 0o777;
      }
    } catch (error: unknown) {
      if ((error as NodeJS.ErrnoException | null)?.code !== 'ENOENT') {
        throw error;
      }
    }

    const parent = dirname(resolved);
    const tmp = join(parent, `.lmcode-tmp-${process.pid}-${randomUUID()}`);
    let fh;
    try {
      fh = await open(
        tmp,
        fsConstants.O_WRONLY | fsConstants.O_CREAT | fsConstants.O_EXCL,
        existingMode ?? 0o666,
      );
      await fh.writeFile(bytes);
      await fh.sync();
      await fh.close();
      fh = undefined;
      await rename(tmp, resolved);
    } catch (error) {
      if (fh !== undefined) {
        await fh.close().catch(() => {});
      }
      await unlink(tmp).catch(() => {});
      throw error;
    }
    return data.length;
  }

  async mkdir(path: string, options?: { parents?: boolean; existOk?: boolean }): Promise<void> {
    const resolved = this._resolvePath(path);
    const parents = options?.parents ?? false;
    const existOk = options?.existOk ?? false;

    if (parents) {
      // `fs.mkdir(..., { recursive: true })` silently succeeds when the
      // target already exists — it does NOT raise EEXIST. To honor the
      // `existOk: false` semantics, we must probe for existence ourselves
      // before delegating to the recursive mkdir.
      if (!existOk) {
        try {
          const s = await stat(resolved);
          if (s.isDirectory()) {
            throw new JianFileExistsError(`${resolved} already exists`);
          }
          // Path exists but is not a directory — let `mkdir` surface the
          // appropriate error (EEXIST/ENOTDIR) below.
        } catch (error: unknown) {
          if (error instanceof JianFileExistsError) throw error;
          const err = error as NodeJS.ErrnoException;
          if (err.code !== 'ENOENT') throw error;
          // ENOENT: target doesn't exist yet — proceed to mkdir.
        }
      }
      await mkdir(resolved, { recursive: true });
      return;
    }

    // Non-recursive: fs.mkdir naturally throws EEXIST on collision.
    try {
      await mkdir(resolved);
    } catch (error: unknown) {
      if (
        existOk &&
        error instanceof Error &&
        'code' in error &&
        (error as NodeJS.ErrnoException).code === 'EEXIST'
      ) {
        // `existOk` only applies when the conflicting path is itself a
        // directory. If a regular file (or other non-directory) already
        // occupies the path, silently returning would be a lie — the
        // requested directory still does not exist. Surface the conflict
        // explicitly so callers cannot mistake "file collision" for
        // "directory already present".
        const s = await stat(resolved);
        if (!s.isDirectory()) {
          throw new JianFileExistsError(`${resolved} already exists but is not a directory`);
        }
        return;
      }
      throw error;
    }
  }

  async exec(...args: string[]): Promise<JianProcess> {
    const command = args[0];
    if (command === undefined) {
      throw new Error('LocalJian.exec(): at least one argument (the command to run) is required.');
    }
    const restArgs = args.slice(1);
    const child = spawn(command, restArgs, {
      cwd: this._cwd,
      stdio: ['pipe', 'pipe', 'pipe'],
      // Console processes spawned by the Electron desktop app must not flash
      // a transient terminal window for every Bash tool call on Windows.
      windowsHide: true,
      // POSIX `detached:true` makes the child a process-group leader so
      // `LocalProcess.kill()` can signal the entire tree. No-op on Windows
      // (`taskkill /T` handles the tree there). We do not call `child.unref()`
      // because the parent still waits on the child's exit through `wait()`.
      detached: !isWindows,
      // See shouldUseVerbatimArgs: only enabled for cmd.exe on Windows so a
      // `cmd.exe /c "<command line>"` invocation reaches the shell intact.
      windowsVerbatimArguments: shouldUseVerbatimArgs(command),
    });
    await waitForSpawn(child);
    return new LocalProcess(child);
  }

  async execWithEnv(args: string[], env?: Record<string, string>): Promise<JianProcess> {
    const command = args[0];
    if (command === undefined) {
      throw new Error(
        'LocalJian.execWithEnv(): at least one argument (the command to run) is required.',
      );
    }
    const restArgs = args.slice(1);
    const child = spawn(command, restArgs, {
      cwd: this._cwd,
      stdio: ['pipe', 'pipe', 'pipe'],
      windowsHide: true,
      detached: !isWindows,
      // See shouldUseVerbatimArgs: only enabled for cmd.exe on Windows so a
      // `cmd.exe /c "<command line>"` invocation reaches the shell intact.
      windowsVerbatimArguments: shouldUseVerbatimArgs(command),
      env,
    });
    await waitForSpawn(child);
    return new LocalProcess(child);
  }
}

// Wait for a freshly spawned ChildProcess to either emit 'spawn' (success) or
// 'error' (ENOENT / EACCES / etc.). Until this resolves, callers should not
// assume the child is running — they may otherwise write to the stdin of a
// process that never existed.
function waitForSpawn(child: ChildProcess): Promise<void> {
  return new Promise((resolve, reject) => {
    const onSpawn = (): void => {
      child.off('error', onError);
      resolve();
    };
    const onError = (err: Error): void => {
      child.off('spawn', onSpawn);
      reject(err);
    };
    child.once('spawn', onSpawn);
    child.once('error', onError);
  });
}
