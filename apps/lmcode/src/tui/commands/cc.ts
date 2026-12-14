/**
 * /cc slash command — one-click cc-connect daemon lifecycle management.
 *
 * Typing /cc opens a picker with three options: Start, Stop, Restart.
 * Selecting one runs the appropriate command for the current platform:
 *   - macOS  / Linux               → cc-connect daemon start/stop/restart
 *   - Windows (daemon supported)   → cc-connect daemon start/stop/restart
 *   - Windows (no daemon, pm2)     → pm2 start/stop/restart cc-connect
 */

import { execFile } from 'node:child_process';

import {
  ccConnectSupportsDaemon,
  detectCcConnectEntry,
  detectPm2Entry,
} from '../../cli/cc-connect-daemon';
import { ChoicePickerComponent } from '../components/dialogs/choice-picker';
import type { ChoiceOption } from '../components/dialogs/choice-picker';
import type { SlashCommandHost } from './dispatch';

type Action = 'start' | 'stop' | 'restart';

interface ActionDef {
  label: string;
  action: Action;
  description: string;
}

const ACTIONS: ActionDef[] = [
  { label: '启动', action: 'start', description: '启动 cc-connect 后台守护进程' },
  { label: '关闭', action: 'stop', description: '停止 cc-connect 后台守护进程' },
  { label: '重启', action: 'restart', description: '重启 cc-connect 后台守护进程' },
];

// ── Platform-aware command builder ─────────────────────────────────────

interface DaemonMode {
  method: string;
  run: (action: Action) => Promise<{ ok: boolean; output: string }>;
}

// oxlint-disable-next-line no-control-regex -- rejects NUL and Windows cmd.exe metacharacters
const UNSAFE_WINDOWS_CMD_ARG_RE = /["&|<>^%\r\n!\u0000]/;

function execDirect(
  file: string,
  args: readonly string[],
): Promise<{ ok: boolean; output: string }> {
  return new Promise((resolve) => {
    execFile(
      file,
      [...args],
      { timeout: 15_000, windowsHide: true },
      (error, stdout, stderr) => {
        if (error) {
          resolve({ ok: false, output: stderr.trim() || error.message });
        } else {
          resolve({ ok: true, output: stdout.trim() });
        }
      },
    );
  });
}

function runPm2Args(args: readonly string[]): Promise<{ ok: boolean; output: string }> {
  if (process.platform !== 'win32') {
    return execDirect('pm2', args);
  }
  const pm2Entry = detectPm2Entry();
  if (pm2Entry !== null) {
    return execDirect(process.execPath, [pm2Entry, ...args]);
  }
  // Fallback when pm2 is not in global npm root: refuse any cmd.exe
  // metacharacters before delegating to pm2.cmd.
  if (args.some((arg) => UNSAFE_WINDOWS_CMD_ARG_RE.test(arg))) {
    return Promise.resolve({
      ok: false,
      output: 'Refused to pass unsafe shell characters to pm2',
    });
  }
  return new Promise((resolve) => {
    execFile(
      process.env['ComSpec'] || 'cmd.exe',
      ['/d', '/s', '/c', 'pm2', ...args],
      { timeout: 15_000, windowsHide: true },
      (error, stdout, stderr) => {
        if (error) {
          resolve({ ok: false, output: stderr.trim() || error.message });
        } else {
          resolve({ ok: true, output: stdout.trim() });
        }
      },
    );
  });
}

function runCcConnectDaemon(action: Action): Promise<{ ok: boolean; output: string }> {
  if (process.platform !== 'win32') {
    return execDirect('cc-connect', ['daemon', action]);
  }
  const entry = detectCcConnectEntry();
  if (entry !== null) {
    return execDirect(process.execPath, [entry, 'daemon', action]);
  }
  return new Promise((resolve) => {
    execFile(
      process.env['ComSpec'] || 'cmd.exe',
      ['/d', '/s', '/c', 'cc-connect', 'daemon', action],
      { timeout: 15_000, windowsHide: true },
      (error, stdout, stderr) => {
        if (error) {
          resolve({ ok: false, output: stderr.trim() || error.message });
        } else {
          resolve({ ok: true, output: stdout.trim() });
        }
      },
    );
  });
}

function resolveDaemonMode(): DaemonMode {
  const isWindows = process.platform === 'win32';

  if (!isWindows) {
    // macOS / Linux — native daemon
    return {
      method: process.platform === 'darwin' ? 'launchd' : 'systemd',
      run: (action) => runCcConnectDaemon(action),
    };
  }

  // Windows
  if (ccConnectSupportsDaemon()) {
    return {
      method: 'schtasks (Windows Task Scheduler)',
      run: (action) => runCcConnectDaemon(action),
    };
  }

  // Windows without daemon — fall back to pm2 without shell string interpolation
  const entry = detectCcConnectEntry();
  const target = entry ?? 'cc-connect';
  return {
    method: 'pm2 (Node.js process manager)',
    run: async (action) => {
      if (action === 'stop') {
        return runPm2Args(['stop', 'cc-connect']);
      }
      // Prefer restart for already-registered processes; fall back to fresh
      // start + save without interpolating `target` into a shell string.
      const restarted = await runPm2Args(['restart', 'cc-connect']);
      if (restarted.ok) return restarted;
      const started = await runPm2Args(['start', target, '--name', 'cc-connect']);
      if (!started.ok) return started;
      const saved = await runPm2Args(['save']);
      return saved.ok ? started : saved;
    },
  };
}

// ── Command handler ────────────────────────────────────────────────────

export async function handleCcCommand(host: SlashCommandHost): Promise<void> {
  const daemon = resolveDaemonMode();

  const options: ChoiceOption[] = ACTIONS.map((a) => ({
    label: a.label,
    value: a.action,
    description: a.description,
  }));

  const picker = new ChoicePickerComponent({
    title: `cc-connect 守护进程管理 (${daemon.method})`,
    options,
    colors: host.state.theme.colors,
    onSelect: (value) => {
      const action = value as Action;
      const label = action === 'start' ? '启动' : action === 'stop' ? '关闭' : '重启';

      host.restoreEditor();
      host.showStatus(`正在${label} cc-connect...`);

      void (async () => {
        const { ok, output } = await daemon.run(action);
        if (ok) {
          host.showStatus(
            `✅ cc-connect 已${label}` + (output ? `（${output}）` : ''),
            host.state.theme.colors.success,
          );
          host.refreshCcStatus();
        } else {
          host.showError(`❌ ${label}失败：${output || '未知错误'}`);
        }
      })();
    },
    onCancel: () => {
      host.restoreEditor();
    },
  });

  host.mountEditorReplacement(picker);
}
