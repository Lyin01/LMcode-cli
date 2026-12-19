import { describe, expect, it, vi } from 'vitest';

import {
  isHeadlessBrowserBackgroundCommand,
  isHeadlessBrowserCommand,
  isOrphanedHeadlessProcess,
  parsePosixElapsedSeconds,
  reapOrphanedHeadlessBrowsers,
  selectOrphanedHeadlessRoots,
  type ProcessSnapshotEntry,
} from '../../src/utils/headless-reaper';

describe('headless-reaper: safety classifier', () => {
  const workDir = 'E:\\06-项目代码\\rocket-launch-3d';

  it('matches an orphaned headless Chrome tree targeting the workspace', () => {
    const leakedChrome: ProcessSnapshotEntry = {
      pid: 47244,
      ppid: 14464,
      name: 'chrome.exe',
      commandLine:
        '"C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe" --headless=new --no-first-run --remote-debugging-port=9334 --user-data-dir=E:\\06-项目代码\\rocket-launch-3d\\.chrome-cdp2 about:blank',
      parentAlive: false,
      createdAtMs: 1_000,
    };

    expect(
      isOrphanedHeadlessProcess(leakedChrome, {
        workDirs: [workDir],
        sinceMs: 50_000,
      }),
    ).toBe(true);
  });

  it('matches an orphaned Playwright headless shell created within the active time window', () => {
    const playwrightShell: ProcessSnapshotEntry = {
      pid: 9012,
      ppid: 8888,
      name: 'chrome-headless-shell.exe',
      commandLine:
        '"C:\\Users\\dev\\AppData\\Local\\ms-playwright\\chromium_headless_shell-1155\\chrome-win\\headless_shell.exe" --remote-debugging-pipe',
      parentAlive: false,
      createdAtMs: 100_500,
    };

    expect(
      isOrphanedHeadlessProcess(playwrightShell, {
        sinceMs: 100_000,
      }),
    ).toBe(true);
  });

  it('never matches a normal interactive user browser even with a dead parent', () => {
    const userChrome: ProcessSnapshotEntry = {
      pid: 2001,
      ppid: 1000,
      name: 'chrome.exe',
      commandLine:
        '"C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe" --profile-directory="Default" https://github.com',
      parentAlive: false,
      createdAtMs: 100_500,
    };
    const userEdge: ProcessSnapshotEntry = {
      pid: 2002,
      ppid: 1000,
      name: 'msedge.exe',
      commandLine: '"C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe"',
      parentAlive: false,
      createdAtMs: 100_500,
    };
    const userRemoteDebugChrome: ProcessSnapshotEntry = {
      pid: 2003,
      ppid: 1000,
      name: 'chrome.exe',
      commandLine:
        '"C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe" --remote-debugging-port=9222 --user-data-dir=C:\\Users\\dev\\MyChromeProfile',
      parentAlive: false,
      createdAtMs: 100_500,
    };

    const opts = {
      workDirs: [workDir],
      sinceMs: 100_000,
      tempDir: 'C:\\Users\\dev\\AppData\\Local\\Temp',
    };
    expect(isOrphanedHeadlessProcess(userChrome, opts)).toBe(false);
    expect(isOrphanedHeadlessProcess(userEdge, opts)).toBe(false);
    expect(isOrphanedHeadlessProcess(userRemoteDebugChrome, opts)).toBe(false);
  });

  it('never matches an active headless browser whose parent process is still alive', () => {
    const activePlaywright: ProcessSnapshotEntry = {
      pid: 3001,
      ppid: 3000,
      name: 'chrome.exe',
      commandLine: 'chrome.exe --headless=new --user-data-dir=E:\\06-项目代码\\rocket-launch-3d\\.cdp',
      parentAlive: true,
      createdAtMs: 100_500,
    };

    expect(
      isOrphanedHeadlessProcess(activePlaywright, {
        workDirs: [workDir],
        sinceMs: 100_000,
      }),
    ).toBe(false);
  });

  it('never matches unrelated old orphaned headless browsers outside workDirs and sinceMs', () => {
    const foreignHeadless: ProcessSnapshotEntry = {
      pid: 4001,
      ppid: 3999,
      name: 'chrome.exe',
      commandLine: 'chrome.exe --headless=new --user-data-dir=D:\\other-project\\.cdp',
      parentAlive: false,
      createdAtMs: 50_000,
    };

    expect(
      isOrphanedHeadlessProcess(foreignHeadless, {
        workDirs: [workDir],
        sinceMs: 100_000,
      }),
    ).toBe(false);
  });
});

describe('headless-reaper: deduplication & reaping', () => {
  it('deduplicates matched child processes and only kills root headless PIDs', async () => {
    const processes: ProcessSnapshotEntry[] = [
      {
        pid: 47244,
        ppid: 14464,
        name: 'chrome.exe',
        commandLine: 'chrome.exe --headless=new --user-data-dir=E:\\proj\\.cdp',
        parentAlive: false,
        createdAtMs: 10_000,
      },
      {
        pid: 34344,
        ppid: 47244,
        name: 'chrome.exe',
        commandLine: 'chrome.exe --headless=new --type=renderer --user-data-dir=E:\\proj\\.cdp',
        parentAlive: false,
        createdAtMs: 10_050,
      },
      {
        pid: 55000,
        ppid: 1,
        name: 'chromedriver.exe',
        commandLine: 'chromedriver.exe --port=9515',
        parentAlive: false,
        createdAtMs: 10_200,
      },
    ];

    const roots = selectOrphanedHeadlessRoots(processes, {
      workDirs: ['E:\\proj'],
      sinceMs: 10_000,
    });
    expect(roots.map((proc) => proc.pid)).toEqual([47244, 55000]);

    const terminatePid = vi.fn(async (pid: number) => pid !== 55000);
    const result = await reapOrphanedHeadlessBrowsers({
      workDirs: ['E:\\proj'],
      sinceMs: 10_000,
      listProcesses: async () => processes,
      terminatePid,
    });

    expect(result).toEqual({
      scanned: 3,
      matchedPids: [47244, 55000],
      reapedPids: [47244],
    });
    expect(terminatePid).toHaveBeenCalledTimes(2);
    expect(terminatePid).toHaveBeenNthCalledWith(1, 47244);
    expect(terminatePid).toHaveBeenNthCalledWith(2, 55000);
  });
});

describe('headless-reaper: command classifiers and POSIX etime parsing', () => {
  it('distinguishes strict headless background commands from normal dev servers', () => {
    expect(
      isHeadlessBrowserBackgroundCommand(
        'chrome.exe --headless=new --remote-debugging-port=9334 about:blank',
      ),
    ).toBe(true);
    expect(isHeadlessBrowserBackgroundCommand('chromedriver --port=9515')).toBe(true);
    expect(isHeadlessBrowserBackgroundCommand('npm run dev')).toBe(false);
    expect(isHeadlessBrowserBackgroundCommand('npx vite --port 5173')).toBe(false);
    expect(isHeadlessBrowserBackgroundCommand('python -m http.server 8000')).toBe(false);

    expect(isHeadlessBrowserCommand('npx playwright test')).toBe(true);
    expect(isHeadlessBrowserCommand('git status')).toBe(false);
  });

  it('parses POSIX ps etime values accurately', () => {
    expect(parsePosixElapsedSeconds('02:15')).toBe(135);
    expect(parsePosixElapsedSeconds('01:02:03')).toBe(3723);
    expect(parsePosixElapsedSeconds('2-03:04:05')).toBe(2 * 86_400 + 3 * 3_600 + 4 * 60 + 5);
    expect(parsePosixElapsedSeconds('invalid')).toBeUndefined();
  });
});
