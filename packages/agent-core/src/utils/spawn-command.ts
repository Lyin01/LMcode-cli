/**
 * Process spawn and termination helpers.
 *
 * Windows command adaptation supports external commands with `shell: false`.
 * Node/libuv cannot execute the `.cmd`/`.bat` shims that npm-installed CLIs
 * resolve to (`npx`, `typescript-language-server`, `pyright-langserver`, …):
 * PATH lookup only appends `.exe`, never the PATHEXT shims, so
 * `spawn('npx')` fails with ENOENT on Windows. Wrapping the command in
 * `cmd.exe /c` lets PATHEXT resolution run. Direct `.exe` targets and every
 * non-Windows platform pass through unchanged.
 *
 * Shared by the MCP stdio client and the LSP client so the two spawn paths
 * cannot drift apart (a past `which`-vs-`where` divergence in the CLI came
 * from exactly this kind of copy).
 */

import { spawn, type ChildProcess } from 'node:child_process';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';
import { lock } from 'proper-lockfile';

const KILL_GRACE_MS = 100;
const PROCESS_TERMINATION_TIMEOUT_MS = 5_000;
const WINDOWS_TASKKILL_TIMEOUT_MS = 1_500;
const WINDOWS_TASKKILL_QUEUE_TIMEOUT_MS = 5_000;
const WINDOWS_TASKKILL_LOCK_RETRY_MS = 50;
const WINDOWS_CHILD_CLOSE_TIMEOUT_MS = 250;
const WINDOWS_TASKKILL_LOCK_TARGET = join(tmpdir(), 'lmcode-taskkill');

/**
 * Map a Jian `Environment.osKind` ('Windows' | 'Linux' | 'macOS' | raw
 * platform string) to the NodeJS.Platform this module branches on. Use this
 * when the command will run inside a Jian, whose host OS may differ from the
 * local `process.platform`.
 */
export function platformFromOsKind(osKind: string): NodeJS.Platform {
  return osKind === 'Windows' ? 'win32' : 'linux';
}

const CMD_METACHAR_RE = /[&|<>^%()!]/g;

function hasUnsafeControlChar(value: string): boolean {
  return value.includes('\r') || value.includes('\n') || value.includes('\0');
}

function escapeCmdArg(value: string): string {
  if (hasUnsafeControlChar(value)) {
    throw new Error('Windows command argument contains disallowed control character');
  }
  return CMD_METACHAR_RE.test(value) ? value.replace(CMD_METACHAR_RE, '^$&') : value;
}

/**
 * Adapt a command + args for spawning on Windows.
 *
 * Non-`.exe` targets (npm `.cmd`/`.bat` shims like `npx` or LSP binaries) go
 * through `cmd.exe /c` so `PATHEXT` resolution runs. Shell metacharacters are
 * caret-escaped and CR/LF/NUL rejected so untrusted MCP/LSP configs or URL
 * query strings containing `&` cannot inject commands into `cmd.exe`.
 */
export function adaptSpawnCommandForWindows(
  command: string,
  args: readonly string[] | undefined,
  platform: NodeJS.Platform = process.platform,
): { command: string; args: string[] } {
  const argv = args === undefined ? [] : [...args];
  if (platform !== 'win32' || /\.exe$/i.test(command)) {
    return { command, args: argv };
  }
  const comspec = process.env['ComSpec'] ?? 'cmd.exe';
  return {
    command: comspec,
    args: ['/c', escapeCmdArg(command), ...argv.map(escapeCmdArg)],
  };
}

/**
 * Terminate a spawned command and its descendants before returning.
 * POSIX callers must spawn the child with `detached: true` so its PID is also
 * the process-group ID; otherwise the fallback can only signal the direct child.
 */
export async function terminateProcessTree(
  child: ChildProcess,
  platform: NodeJS.Platform = process.platform,
): Promise<void> {
  const pid = child.pid;
  if (pid === undefined || pid <= 0) {
    killDirectly(child);
    await waitForChildClose(child);
    return;
  }

  if (platform === 'win32') {
    const killedTree = await runTaskkill(pid);
    if (!killedTree && !hasExited(child)) killDirectly(child);
    await waitForChildClose(child, WINDOWS_CHILD_CLOSE_TIMEOUT_MS);
    return;
  }

  signalProcessGroup(child, pid, 'SIGTERM');
  await sleep(KILL_GRACE_MS);
  signalProcessGroup(child, pid, 'SIGKILL');
  await waitForChildClose(child);
}

async function runTaskkill(pid: number): Promise<boolean> {
  let release: (() => Promise<void>) | undefined;
  try {
    // Concurrent taskkill.exe processes can deadlock each other on Windows.
    // Serialize them across LMcode worker processes. Allow queued kills to
    // wait through an in-flight taskkill before falling back to the direct child.
    release = await lock(WINDOWS_TASKKILL_LOCK_TARGET, {
      realpath: false,
      stale: 2_000,
      update: 1_000,
      retries: {
        retries: WINDOWS_TASKKILL_QUEUE_TIMEOUT_MS / WINDOWS_TASKKILL_LOCK_RETRY_MS,
        factor: 1,
        minTimeout: WINDOWS_TASKKILL_LOCK_RETRY_MS,
        maxTimeout: WINDOWS_TASKKILL_LOCK_RETRY_MS,
      },
    });
  } catch {
    return false;
  }

  try {
    return await runTaskkillUnlocked(pid);
  } finally {
    await release().catch(() => {});
  }
}

/**
 * Terminate a process tree when only its root PID is known — the owning
 * `ChildProcess` handle lives inside a third-party transport (the MCP SDK
 * stdio client wires it internally). Windows-only: without the handle there
 * is no safe way to signal a process group, and the direct-child kill the
 * caller performs afterwards covers the remaining platforms.
 *
 * Launcher shims (uv / npm / cmd) keep the real server alive as a grandchild,
 * so a direct-child kill alone orphans the server on every teardown.
 */
export async function terminateProcessTreeByPid(
  pid: number,
  platform: NodeJS.Platform = process.platform,
): Promise<boolean> {
  if (platform !== 'win32') return false;
  return runTaskkill(pid);
}

function runTaskkillUnlocked(pid: number): Promise<boolean> {
  return new Promise((resolve) => {
    let killer: ChildProcess;
    try {
      killer = spawn('taskkill.exe', ['/T', '/F', '/PID', String(pid)], {
        stdio: 'ignore',
        windowsHide: true,
      });
    } catch {
      resolve(false);
      return;
    }

    let settled = false;
    let timeout: NodeJS.Timeout | undefined;
    const finish = (result: boolean): void => {
      if (settled) return;
      settled = true;
      if (timeout !== undefined) clearTimeout(timeout);
      resolve(result);
    };
    killer.once('error', () => {
      finish(false);
    });
    killer.once('close', (code) => {
      finish(code === 0);
    });
    timeout = setTimeout(() => {
      killDirectly(killer);
      finish(false);
    }, WINDOWS_TASKKILL_TIMEOUT_MS);
    timeout.unref();
  });
}

function signalProcessGroup(child: ChildProcess, pid: number, signal: NodeJS.Signals): void {
  try {
    process.kill(-pid, signal);
  } catch {
    try {
      child.kill(signal);
    } catch {
      // Best effort: the process may already have exited.
    }
  }
}

function killDirectly(child: ChildProcess): void {
  try {
    child.kill('SIGKILL');
  } catch {
    // Best effort: the process may already have exited.
  }
}

async function waitForChildClose(
  child: ChildProcess,
  timeoutMs = PROCESS_TERMINATION_TIMEOUT_MS,
): Promise<void> {
  if (hasExited(child)) return;
  let done!: () => void;
  const closePromise = new Promise<void>((resolve) => {
    done = (): void => {
      resolve();
    };
    child.once('close', done);
    child.once('error', done);
  });
  let timeout: NodeJS.Timeout | undefined;
  const timeoutPromise = new Promise<void>((resolve) => {
    timeout = setTimeout(resolve, timeoutMs);
    timeout.unref();
  });
  try {
    await Promise.race([closePromise, timeoutPromise]);
  } finally {
    if (timeout !== undefined) clearTimeout(timeout);
    child.off('close', done);
    child.off('error', done);
  }
}

function hasExited(child: ChildProcess): boolean {
  return child.exitCode !== null || child.signalCode !== null;
}
