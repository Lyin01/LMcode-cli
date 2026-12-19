/**
 * Safe orphaned headless browser reaper.
 *
 * Headless test runners (Playwright, Puppeteer, raw `chrome --headless` / CDP
 * scripts) frequently spawn multi-process Chromium trees (browser + GPU +
 * renderer + utility + crashpad) that become detached/orphaned when a shell
 * command exits, times out, or a verification script forgets `browser.close()`.
 *
 * Safety invariants — NEVER touch normal interactive user browsers:
 *   1. Binary name MUST be a known browser or WebDriver executable.
 *   2. Command line MUST carry an explicit headless/automation marker
 *      (`--headless`, `chrome-headless-shell`, `ms-playwright`, `puppeteer`,
 *      `--remote-debugging-pipe`, a WebDriver binary, or
 *      `--remote-debugging-port=` scoped to a workspace/temp user-data-dir).
 *   3. Parent process MUST be dead/orphaned (`parentAlive === false` on
 *      Windows; `ppid <= 1` or dead parent on POSIX). Active child browsers
 *      owned by a live test runner are never touched.
 *   4. Scope MUST match either a target workspace path in `workDirs` OR
 *      a process created at/after `sinceMs` (unless `includeAllOrphans` is
 *      explicitly set by the caller).
 */

import { spawn, type ChildProcess } from 'node:child_process';
import { tmpdir } from 'node:os';

import { terminateProcessTreeByPid } from './spawn-command';

const WINDOWS_SCAN_TIMEOUT_MS = 8_000;
const POSIX_SCAN_TIMEOUT_MS = 5_000;
const MAX_SCAN_STDOUT_BYTES = 2 * 1024 * 1024;
const DEFAULT_COALESCE_WINDOW_MS = 1_500;

const HEADLESS_BROWSER_NAMES: ReadonlySet<string> = new Set([
  'chrome',
  'chrome.exe',
  'chromium',
  'chromium.exe',
  'chrome-headless-shell',
  'chrome-headless-shell.exe',
  'msedge',
  'msedge.exe',
  'firefox',
  'firefox.exe',
  'chromedriver',
  'chromedriver.exe',
  'geckodriver',
  'geckodriver.exe',
  'msedgedriver',
  'msedgedriver.exe',
]);

const WEBDRIVER_BINARY_NAMES: ReadonlySet<string> = new Set([
  'chromedriver',
  'chromedriver.exe',
  'geckodriver',
  'geckodriver.exe',
  'msedgedriver',
  'msedgedriver.exe',
]);

const EXPLICIT_HEADLESS_FLAG_RE = /(?:^|\s)(?:--headless(?:=|\s|$)|-headless(?:\s|$))/i;
const REMOTE_DEBUGGING_PIPE_RE = /(?:^|\s)--remote-debugging-pipe(?:\s|$)/i;
const REMOTE_DEBUGGING_PORT_RE = /(?:^|\s)--remote-debugging-port=\d+/i;
const AUTOMATION_CACHE_RE = /(?:chrome-headless-shell|ms-playwright|[\\/]puppeteer[\\/])/i;
const USER_DATA_DIR_RE = /--user-data-dir=(?:"([^"]+)"|'([^']+)'|(\S+))/i;

const BROAD_HEADLESS_COMMAND_RE =
  /(?:--headless|-headless\b|chrome-headless-shell|playwright|puppeteer|selenium|webdriver|chromedriver|geckodriver|msedgedriver|--remote-debugging-(?:port|pipe)|(?:chrome|chromium|msedge)(?:\.exe)?\b)/i;

const STRICT_HEADLESS_BACKGROUND_RE =
  /(?:--headless(?:=|\s|$)|(?:^|\s)-headless(?:\s|$)|chrome-headless-shell|\b(?:chromedriver|geckodriver|msedgedriver)(?:\.exe)?\b|\b(?:chrome|chromium|msedge|firefox)(?:\.exe)?\b[^\n]*--remote-debugging-(?:port|pipe))/i;

export interface ProcessSnapshotEntry {
  readonly pid: number;
  readonly ppid: number;
  readonly name: string;
  readonly commandLine: string;
  readonly parentAlive: boolean;
  readonly createdAtMs?: number | undefined;
}

export interface OrphanHeadlessFilterOptions {
  readonly workDirs?: readonly string[] | undefined;
  readonly sinceMs?: number | undefined;
  readonly includeAllOrphans?: boolean | undefined;
  readonly selfPid?: number | undefined;
  readonly tempDir?: string | undefined;
}

export interface ReapHeadlessOptions extends OrphanHeadlessFilterOptions {
  /** Bypass the short coalescing window (use on session close / app shutdown). */
  readonly force?: boolean | undefined;
  /** Injectable scanner for tests. */
  readonly listProcesses?: (() => Promise<readonly ProcessSnapshotEntry[]>) | undefined;
  /** Injectable tree terminator for tests. */
  readonly terminatePid?: ((pid: number) => Promise<boolean>) | undefined;
}

export interface ReapHeadlessResult {
  readonly scanned: number;
  readonly matchedPids: readonly number[];
  readonly reapedPids: readonly number[];
}

/**
 * Broad detector used after a foreground shell command completes to decide
 * whether an immediate orphan browser sweep is worthwhile.
 */
export function isHeadlessBrowserCommand(command: string): boolean {
  return BROAD_HEADLESS_COMMAND_RE.test(command);
}

/**
 * Strict detector used at turn completion to auto-stop forgotten background
 * `Bash` tasks that are clearly headless browsers or WebDriver servers, while
 * preserving interactive dev servers (`vite`, `next dev`, `http.server`, etc.).
 */
export function isHeadlessBrowserBackgroundCommand(command: string): boolean {
  return STRICT_HEADLESS_BACKGROUND_RE.test(command);
}

function normalizePathForMatch(rawPath: string): string {
  const unified = rawPath.trim().replaceAll('\\', '/').replace(/\/+$/, '');
  return unified.toLowerCase();
}

function normalizedBaseName(name: string): string {
  const trimmed = name.trim();
  const base = trimmed.replace(/^.*[\\/]/, '');
  return base.toLowerCase();
}

function extractUserDataDir(commandLine: string): string | undefined {
  const match = USER_DATA_DIR_RE.exec(commandLine);
  if (!match) return undefined;
  return match[1] ?? match[2] ?? match[3];
}

function commandMentionsAnyPath(commandLine: string, normalizedPaths: readonly string[]): boolean {
  if (normalizedPaths.length === 0) return false;
  const normalizedCmd = commandLine.replaceAll('\\', '/').toLowerCase();
  for (const target of normalizedPaths) {
    if (target.length >= 3 && normalizedCmd.includes(target)) {
      return true;
    }
  }
  return false;
}

function hasAutomationMarker(
  baseName: string,
  commandLine: string,
  normalizedWorkDirs: readonly string[],
  normalizedTempDir: string,
): boolean {
  if (WEBDRIVER_BINARY_NAMES.has(baseName)) return true;
  if (EXPLICIT_HEADLESS_FLAG_RE.test(commandLine)) return true;
  if (AUTOMATION_CACHE_RE.test(commandLine)) return true;
  if (REMOTE_DEBUGGING_PIPE_RE.test(commandLine)) return true;

  if (REMOTE_DEBUGGING_PORT_RE.test(commandLine)) {
    const userDataDir = extractUserDataDir(commandLine);
    if (userDataDir !== undefined) {
      const normalizedProfile = normalizePathForMatch(userDataDir);
      if (
        (normalizedTempDir.length >= 3 && normalizedProfile.startsWith(normalizedTempDir)) ||
        normalizedWorkDirs.some((dir) => dir.length >= 3 && normalizedProfile.startsWith(dir))
      ) {
        return true;
      }
    }
  }

  return false;
}

/**
 * Pure safety classifier deciding whether a single OS process snapshot entry
 * is a leaked, orphaned headless browser/driver process eligible for reaping.
 */
export function isOrphanedHeadlessProcess(
  proc: ProcessSnapshotEntry,
  options: OrphanHeadlessFilterOptions = {},
): boolean {
  const selfPid = options.selfPid ?? process.pid;
  if (!Number.isInteger(proc.pid) || proc.pid <= 0 || proc.pid === selfPid) {
    return false;
  }

  // Never kill a process whose parent is still alive.
  if (proc.parentAlive) return false;

  const baseName = normalizedBaseName(proc.name);
  if (!HEADLESS_BROWSER_NAMES.has(baseName)) return false;

  const normalizedWorkDirs = (options.workDirs ?? [])
    .map(normalizePathForMatch)
    .filter((dir) => dir.length >= 3);
  const normalizedTempDir = normalizePathForMatch(options.tempDir ?? tmpdir());

  if (!hasAutomationMarker(baseName, proc.commandLine, normalizedWorkDirs, normalizedTempDir)) {
    return false;
  }

  if (options.includeAllOrphans === true) return true;

  const matchesWorkDir = commandMentionsAnyPath(proc.commandLine, normalizedWorkDirs);
  if (matchesWorkDir) return true;

  if (
    options.sinceMs !== undefined &&
    proc.createdAtMs !== undefined &&
    Number.isFinite(proc.createdAtMs) &&
    proc.createdAtMs >= options.sinceMs
  ) {
    return true;
  }

  return false;
}

/**
 * Filter a full process snapshot down to deduplicated root orphaned headless
 * browser PIDs (skipping matched children whose matched parent will already be
 * tree-killed).
 */
export function selectOrphanedHeadlessRoots(
  processes: readonly ProcessSnapshotEntry[],
  options: OrphanHeadlessFilterOptions = {},
): ProcessSnapshotEntry[] {
  const matched = processes.filter((proc) => isOrphanedHeadlessProcess(proc, options));
  if (matched.length <= 1) return matched;
  const matchedPids = new Set<number>(matched.map((proc) => proc.pid));
  return matched.filter((proc) => !matchedPids.has(proc.ppid));
}

function resolvePowerShellExecutable(): string {
  const systemRoot = process.env['SystemRoot']?.trim();
  return systemRoot && systemRoot.length > 0
    ? `${systemRoot}\\System32\\WindowsPowerShell\\v1.0\\powershell.exe`
    : 'powershell.exe';
}

interface RawWindowsProcessRecord {
  readonly pid?: unknown;
  readonly ppid?: unknown;
  readonly name?: unknown;
  readonly cmd?: unknown;
  readonly parentAlive?: unknown;
  readonly createdAtMs?: unknown;
}

const WINDOWS_SCAN_SCRIPT = [
  '$ErrorActionPreference = "SilentlyContinue";',
  '$all = @(Get-CimInstance Win32_Process -Property ProcessId,ParentProcessId,Name,CommandLine,CreationDate);',
  '$live = New-Object "System.Collections.Generic.HashSet[int]";',
  'foreach ($p in $all) { if ($null -ne $p.ProcessId) { [void]$live.Add([int]$p.ProcessId) } };',
  '$re = "^(chrome|chromium|chrome-headless-shell|msedge|firefox|chromedriver|geckodriver|msedgedriver)(\\.exe)?$";',
  '$out = @($all | Where-Object { $_.Name -match $re } | ForEach-Object {',
  '  $created = $null;',
  '  if ($null -ne $_.CreationDate) { try { $created = ([DateTimeOffset]$_.CreationDate).ToUnixTimeMilliseconds() } catch {} };',
  '  [PSCustomObject]@{',
  '    pid = [int]$_.ProcessId;',
  '    ppid = [int]$_.ParentProcessId;',
  '    name = [string]$_.Name;',
  '    cmd = if ($null -ne $_.CommandLine) { [string]$_.CommandLine } else { "" };',
  '    parentAlive = $live.Contains([int]$_.ParentProcessId);',
  '    createdAtMs = $created',
  '  }',
  '});',
  'ConvertTo-Json -InputObject $out -Compress',
].join(' ');

function runBoundedStdoutCommand(
  executable: string,
  args: readonly string[],
  timeoutMs: number,
): Promise<string | null> {
  return new Promise((resolve) => {
    let child: ChildProcess;
    try {
      child = spawn(executable, [...args], {
        stdio: ['ignore', 'pipe', 'ignore'],
        windowsHide: true,
      });
    } catch {
      resolve(null);
      return;
    }

    let stdout = '';
    let settled = false;
    let timer: NodeJS.Timeout | undefined;
    const finish = (value: string | null): void => {
      if (settled) return;
      settled = true;
      if (timer !== undefined) clearTimeout(timer);
      resolve(value);
    };

    child.stdout?.setEncoding('utf8');
    child.stdout?.on('data', (chunk: string) => {
      if (stdout.length < MAX_SCAN_STDOUT_BYTES) {
        stdout += chunk.slice(0, MAX_SCAN_STDOUT_BYTES - stdout.length);
      }
    });
    child.once('error', () => finish(null));
    child.once('close', (code) => {
      finish(code === 0 ? stdout : null);
    });
    timer = setTimeout(() => {
      try {
        child.kill('SIGKILL');
      } catch {
        // Best effort.
      }
      finish(null);
    }, timeoutMs);
    timer.unref();
  });
}

async function listWindowsBrowserProcesses(): Promise<ProcessSnapshotEntry[]> {
  const stdout = await runBoundedStdoutCommand(
    resolvePowerShellExecutable(),
    ['-NoProfile', '-NonInteractive', '-Command', WINDOWS_SCAN_SCRIPT],
    WINDOWS_SCAN_TIMEOUT_MS,
  );
  if (stdout === null) return [];
  const trimmed = stdout.trim();
  if (trimmed.length === 0) return [];

  let parsed: unknown;
  try {
    parsed = JSON.parse(trimmed);
  } catch {
    return [];
  }

  const records: readonly RawWindowsProcessRecord[] = Array.isArray(parsed)
    ? (parsed as RawWindowsProcessRecord[])
    : parsed !== null && typeof parsed === 'object'
      ? [parsed as RawWindowsProcessRecord]
      : [];

  const entries: ProcessSnapshotEntry[] = [];
  for (const rec of records) {
    const pid = typeof rec.pid === 'number' ? rec.pid : Number.NaN;
    const ppid = typeof rec.ppid === 'number' ? rec.ppid : Number.NaN;
    const name = typeof rec.name === 'string' ? rec.name : '';
    const commandLine = typeof rec.cmd === 'string' ? rec.cmd : '';
    if (!Number.isInteger(pid) || pid <= 0 || !Number.isInteger(ppid) || name.length === 0) {
      continue;
    }
    const createdAtMs =
      typeof rec.createdAtMs === 'number' && Number.isFinite(rec.createdAtMs)
        ? rec.createdAtMs
        : undefined;
    entries.push({
      pid,
      ppid,
      name,
      commandLine,
      parentAlive: rec.parentAlive === true,
      createdAtMs,
    });
  }
  return entries;
}

/**
 * Parse POSIX `etime` (`[[DD-]HH:]MM:SS`) into elapsed seconds.
 */
export function parsePosixElapsedSeconds(raw: string): number | undefined {
  const trimmed = raw.trim();
  if (trimmed.length === 0) return undefined;
  let days = 0;
  let rest = trimmed;
  const dashIndex = rest.indexOf('-');
  if (dashIndex !== -1) {
    days = Number.parseInt(rest.slice(0, dashIndex), 10);
    if (!Number.isFinite(days) || days < 0) return undefined;
    rest = rest.slice(dashIndex + 1);
  }
  const parts = rest.split(':').map((part) => Number.parseInt(part, 10));
  if (parts.some((n) => !Number.isFinite(n) || n < 0)) return undefined;
  if (parts.length === 2) {
    return days * 86_400 + parts[0]! * 60 + parts[1]!;
  }
  if (parts.length === 3) {
    return days * 86_400 + parts[0]! * 3_600 + parts[1]! * 60 + parts[2]!;
  }
  return undefined;
}

async function listPosixBrowserProcesses(): Promise<ProcessSnapshotEntry[]> {
  const stdout = await runBoundedStdoutCommand(
    'ps',
    ['-eo', 'pid=,ppid=,etime=,comm=,args='],
    POSIX_SCAN_TIMEOUT_MS,
  );
  if (stdout === null) return [];

  const nowMs = Date.now();
  const parsedRows: Array<{
    pid: number;
    ppid: number;
    name: string;
    commandLine: string;
    createdAtMs: number | undefined;
  }> = [];
  const livePids = new Set<number>();

  for (const line of stdout.split('\n')) {
    const match = /^\s*(\d+)\s+(\d+)\s+(\S+)\s+(\S+)\s+(.*)$/.exec(line);
    if (!match) continue;
    const pid = Number.parseInt(match[1]!, 10);
    const ppid = Number.parseInt(match[2]!, 10);
    const etime = match[3]!;
    const name = match[4]!;
    const commandLine = match[5]!;
    if (!Number.isInteger(pid) || pid <= 0 || !Number.isInteger(ppid)) continue;
    livePids.add(pid);
    if (!HEADLESS_BROWSER_NAMES.has(normalizedBaseName(name))) continue;
    const elapsedSec = parsePosixElapsedSeconds(etime);
    const createdAtMs = elapsedSec !== undefined ? nowMs - elapsedSec * 1000 : undefined;
    parsedRows.push({ pid, ppid, name, commandLine, createdAtMs });
  }

  return parsedRows.map((row) => ({
    pid: row.pid,
    ppid: row.ppid,
    name: row.name,
    commandLine: row.commandLine,
    // On POSIX, orphaned processes are reparented to PID 1 (`init`/`launchd`).
    parentAlive: row.ppid > 1 && livePids.has(row.ppid),
    createdAtMs: row.createdAtMs,
  }));
}

async function listBrowserProcesses(): Promise<ProcessSnapshotEntry[]> {
  return process.platform === 'win32'
    ? listWindowsBrowserProcesses()
    : listPosixBrowserProcesses();
}

let inFlightReap: Promise<ReapHeadlessResult> | null = null;
let lastReapCompletedAt = 0;

/**
 * Scan the host process table for orphaned headless browser/driver trees
 * matching the given workspace/time scope and forcefully terminate their
 * process trees.
 *
 * Concurrent non-forced sweeps coalesce onto the in-flight scan so rapid
 * completions (e.g. parallel subagents or Bash + turn end) never pile up
 * redundant OS process-table scans.
 */
export async function reapOrphanedHeadlessBrowsers(
  options: ReapHeadlessOptions = {},
): Promise<ReapHeadlessResult> {
  const customHooks =
    options.listProcesses !== undefined || options.terminatePid !== undefined;

  if (!customHooks && !options.force) {
    if (inFlightReap !== null) {
      return inFlightReap;
    }
    if (Date.now() - lastReapCompletedAt < DEFAULT_COALESCE_WINDOW_MS) {
      return { scanned: 0, matchedPids: [], reapedPids: [] };
    }
  }

  const run = async (): Promise<ReapHeadlessResult> => {
    const scan = options.listProcesses ?? listBrowserProcesses;
    const killPid = options.terminatePid ?? ((pid: number) => terminateProcessTreeByPid(pid));

    let processes: readonly ProcessSnapshotEntry[];
    try {
      processes = await scan();
    } catch {
      return { scanned: 0, matchedPids: [], reapedPids: [] };
    }

    const roots = selectOrphanedHeadlessRoots(processes, options);
    const matchedPids = roots.map((proc) => proc.pid);
    const reapedPids: number[] = [];

    for (const root of roots) {
      try {
        const killed = await killPid(root.pid);
        if (killed) reapedPids.push(root.pid);
      } catch {
        // Best-effort per-PID cleanup; never abort remaining orphans.
      }
    }

    if (!customHooks) {
      lastReapCompletedAt = Date.now();
    }
    return {
      scanned: processes.length,
      matchedPids,
      reapedPids,
    };
  };

  if (customHooks) {
    return run();
  }

  const pending = inFlightReap !== null ? inFlightReap.then(run, run) : run();
  inFlightReap = pending;
  try {
    return await pending;
  } finally {
    if (inFlightReap === pending) {
      inFlightReap = null;
    }
  }
}
