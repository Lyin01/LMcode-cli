/**
 * BashTool — execute shell commands.
 *
 * Invokes bash (POSIX) according to an injected `Environment`. On Windows
 * the shell is Git Bash; the path is resolved by `detectEnvironment`.
 *
 * Dependencies injected via constructor:
 *   - `Jian`        — shell execution abstraction (exec / execWithEnv)
 *   - `cwd`         — default working directory for commands
 *   - `Environment` — cross-platform probe (shellName / shellPath)
 *   - `BackgroundProcessManager?` — optional: required iff run_in_background=true
 *
 * Execution goes through Jian, never directly via node:child_process.
 *
 * Hardening:
 *   - `args.timeout` (seconds) and the ambient `signal` both drive
 *     `Promise.race`; fire-a-kill on either edge.
 *   - stdin is closed immediately so interactive commands (`cat`, `read`,
 *     `python -c 'input()'`) receive EOF instead of hanging.
 *   - Two-phase kill: SIGTERM → 5s grace → SIGKILL (Jian honours this
 *     contract cross-platform).
 *   - stdout/stderr stream into ToolResultBuilder; excess is replaced with a
 *     truncation marker so a runaway command cannot OOM the host.
 */

import type { Readable } from 'node:stream';
import { StringDecoder } from 'node:string_decoder';
import { setTimeout as delay } from 'node:timers/promises';

import type { Jian, JianProcess } from '@lmcode-cli/jian';
import { isAbsolute, resolve } from 'pathe';
import { z } from 'zod';

import type { BuiltinTool } from '../../../agent/tool';
import { ToolAccesses } from '../../../loop/tool-access';
import type { ExecutableToolResult, ToolExecution } from '../../../loop/types';
import { isUnrestrictedMode } from '../../../config/unrestricted';
import {
  isHeadlessBrowserCommand,
  reapOrphanedHeadlessBrowsers,
} from '../../../utils/headless-reaper';
import { renderPrompt } from '../../../utils/render-prompt';
import type { BackgroundProcessManager, BackgroundTaskReservation } from '../../background/manager';
import { toInputJsonSchema } from '../../support/input-schema';
import { literalRulePattern, matchesBashRuleSubject } from '../../support/rule-match';
import { ToolResultBuilder } from '../../support/result-builder';
import bashDescriptionTemplate from './bash.md';

const MS_PER_SECOND = 1000;
const DEFAULT_TIMEOUT_S = 60;
const MAX_TIMEOUT_S = 5 * 60;
const DEFAULT_BACKGROUND_TIMEOUT_S = 10 * 60;
const MAX_BACKGROUND_TIMEOUT_S = 24 * 60 * 60;
const SIGTERM_GRACE_MS = 5_000;

export const BashInputSchema = z
  .object({
    command: z.string().min(1, 'Command cannot be empty.').describe('The command to execute.'),
    cwd: z
      .string()
      .optional()
      .describe(
        "The working directory in which to run the command. When omitted, the command runs in the session's working directory.",
      ),
    timeout: z
      .number()
      .int()
      .positive()
      .default(DEFAULT_TIMEOUT_S)
      .describe(
        `Optional timeout in seconds for the command to execute. Foreground default ${String(DEFAULT_TIMEOUT_S)}s, max ${String(MAX_TIMEOUT_S)}s. Background default ${String(DEFAULT_BACKGROUND_TIMEOUT_S)}s, max ${String(MAX_BACKGROUND_TIMEOUT_S)}s. Ignored for background commands when disable_timeout=true.`,
      )
      .optional(),
    description: z
      .string()
      .optional()
      .describe(
        "Brief 2-6 word summary of what this command checks or does (e.g. 'List workspace files', 'Check git status', 'Run unit tests'). Always provide this for both foreground and background commands so the UI shows clear step intent; required when run_in_background is true.",
      ),
    run_in_background: z
      .boolean()
      .optional()
      .describe('Whether to run the command as a background task.'),
    disable_timeout: z
      .boolean()
      .optional()
      .describe(
        'If true, do not apply a timeout to the command. Only applies when run_in_background is true.',
      ),
  })
  .superRefine((val, ctx) => {
    if (val.timeout === undefined) return;
    const isBackground = val.run_in_background === true;
    if (!isValidTimeoutValue(val.timeout, isBackground)) {
      const cap = isBackground ? MAX_BACKGROUND_TIMEOUT_S : MAX_TIMEOUT_S;
      ctx.addIssue({
        code: z.ZodIssueCode.custom,
        path: ['timeout'],
        message: `timeout must be ≤ ${String(cap)}s (${isBackground ? 'background' : 'foreground'})`,
      });
    }
  });

export const BashOutputSchema = z.object({
  exitCode: z.number().int(),
  stdout: z.string(),
  stderr: z.string(),
});

export type BashInput = z.Infer<typeof BashInputSchema>;
export type BashOutput = z.Infer<typeof BashOutputSchema>;

const SHELL_TIMEOUT_VARS = {
  DEFAULT_TIMEOUT_S,
  DEFAULT_BACKGROUND_TIMEOUT_S,
  MAX_TIMEOUT_S,
  MAX_BACKGROUND_TIMEOUT_S,
};

function timeoutCapS(isBackground: boolean): number {
  return isBackground ? MAX_BACKGROUND_TIMEOUT_S : MAX_TIMEOUT_S;
}

function isValidTimeoutValue(timeout: number, isBackground: boolean): boolean {
  return timeout <= timeoutCapS(isBackground);
}

function normalizeTimeoutMs(timeout: number | undefined, isBackground: boolean): number {
  const defaultSeconds = isBackground ? DEFAULT_BACKGROUND_TIMEOUT_S : DEFAULT_TIMEOUT_S;
  const value = timeout ?? defaultSeconds;
  return Math.min(value, timeoutCapS(isBackground)) * MS_PER_SECOND;
}

function renderBashDescription(shellName: string): string {
  return renderPrompt(bashDescriptionTemplate, { ...SHELL_TIMEOUT_VARS, SHELL_NAME: shellName });
}

function withoutBackgroundDescription(description: string): string {
  return description
    .replace(
      /\n\nIf `run_in_background=true`,[\s\S]*?point them to the `\/tasks` command, which opens an interactive panel; it has no subcommands\./,
      '\n\nBackground execution is disabled for this agent. Do not set `run_in_background=true`.',
    )
    .replace(
      ` For possibly long-running foreground commands, set the \`timeout\` argument in seconds. Foreground commands default to ${String(DEFAULT_TIMEOUT_S)}s and allow up to ${String(MAX_TIMEOUT_S)}s.`,
      ` For possibly long-running commands, set the \`timeout\` argument in seconds. The default is ${String(DEFAULT_TIMEOUT_S)}s; foreground commands allow up to ${String(MAX_TIMEOUT_S)}s.`,
    )
    .replace(
      /\n- Prefer `run_in_background=true`[\s\S]*?conversation to continue before the command finishes\./,
      '\n- Do not set `run_in_background=true`; background task management tools are not available.',
    );
}

// Block a command that matches a dangerous self-termination pattern.
function rejectDangerousCommand(
  pattern: string,
  hint: string,
): ExecutableToolResult {
  return {
    isError: true,
    output:
      `LMcode self-protection blocked this command.\n\n` +
      `The command matches a dangerous pattern (${pattern}) that could kill LMcode's own process.\n\n` +
      `Instead: ${hint}`,
  };
}

function stripQuotedLiteralsForValidation(command: string): string {
  // Replace single- and double-quoted literal payloads with empty quotes so
  // commit messages or search patterns like `git commit -m "fix pkill node"`
  // do not trip dangerous-command regex guards.
  let out = '';
  let quote: '"' | "'" | null = null;
  for (let i = 0; i < command.length; i += 1) {
    const ch = command[i]!;
    if (quote === null) {
      if (ch === '"' || ch === "'") {
        quote = ch;
        out += ch;
      } else {
        out += ch;
      }
    } else if (ch === quote) {
      if (quote === '"' && isPrecededByOddBackslashes(command, i)) continue;
      out += ch;
      quote = null;
    }
  }
  return out;
}

function isPrecededByOddBackslashes(text: string, index: number): boolean {
  let count = 0;
  for (let j = index - 1; j >= 0 && text[j] === '\\'; j -= 1) {
    count += 1;
  }
  return count % 2 === 1;
}

function validateCommand(command: string, isWindows: boolean): ExecutableToolResult | null {
  const cmd = stripQuotedLiteralsForValidation(command);

  // kill -9 -1 / kill -KILL -1 — signal all processes (POSIX)
  if (/\bkill\s+-9\s+-1\b/.test(cmd) || /\bkill\s+-KILL\s+-1\b/.test(cmd)) {
    return rejectDangerousCommand(
      'kill -9 -1',
      "Use 'kill <pid>' with a specific PID to terminate the target process.",
    );
  }

  // killall / pkill targeting node or lmcode (POSIX + Git Bash)
  if (/\b(killall|pkill)\b.*\b(node|lmcode)/i.test(cmd)) {
    return rejectDangerousCommand(
      'killall/pkill node',
      "Use 'kill <pid>' with a specific PID, or use the server's own stop command.",
    );
  }

  if (isWindows) {
    // tasklist + grep node/lmcode + taskkill pipeline
    if (
      /\btasklist\b/.test(cmd) &&
      /\bgrep\b.*\b(node|lmcode)/i.test(cmd) &&
      /\b(taskkill|tskill)\b/.test(cmd)
    ) {
      return rejectDangerousCommand(
        'tasklist | grep node | taskkill pipeline',
        "Use 'taskkill /PID <pid>' with the specific preview server PID. First run 'tasklist | grep -i node' to find the exact PID, then kill only that one.",
      );
    }

    // taskkill /IM node.exe (kill by image name)
    if (/\btaskkill\b.*\/IM\s+node/i.test(cmd)) {
      return rejectDangerousCommand(
        'taskkill /IM node.exe',
        "Use 'taskkill /PID <pid>' with a specific PID instead of killing by image name.",
      );
    }

    // wmic process where name='node.exe' delete
    if (/\bwmic\s+process\s+.*where\s+.*name.*=.*node/i.test(cmd) && /\bdelete\b/i.test(cmd)) {
      return rejectDangerousCommand(
        'wmic process delete',
        "Use 'taskkill /PID <pid>' with a specific PID instead.",
      );
    }

    // PowerShell Stop-Process -Name node
    if (/\bstop-process\b.*-Name\s+node/i.test(cmd)) {
      return rejectDangerousCommand(
        'Stop-Process -Name node',
        "Use 'Stop-Process -Id <pid>' with a specific PID instead.",
      );
    }
  } else {
    // ps + grep node/lmcode + xargs kill pipeline (POSIX)
    if (
      /\bps\b/.test(cmd) &&
      /\bgrep\b.*\b(node|lmcode)/i.test(cmd) &&
      /\bxargs\s+kill\b/.test(cmd)
    ) {
      return rejectDangerousCommand(
        'ps | grep node | xargs kill pipeline',
        "Use 'kill <pid>' with a specific PID instead.",
      );
    }

    // pgrep node/lmcode + xargs kill
    if (/\bpgrep\b.*\b(node|lmcode)/i.test(cmd) && /\bxargs\s+kill\b/.test(cmd)) {
      return rejectDangerousCommand(
        'pgrep node | xargs kill',
        "Use 'kill <pid>' with a specific PID instead.",
      );
    }
  }

  return null;
}

function buildWindowsPythonShimPreamble(): string {
  return (
    `_lmcode_windowsapps_python_alias(){ case "$1" in */WindowsApps/python*|*/WindowsApps/python*.exe) return 0;; *) return 1;; esac;};` +
    `python3(){ ` +
    `_p="$(type -P python3 2>/dev/null || true)"; ` +
    `if [ -n "$_p" ] && ! _lmcode_windowsapps_python_alias "$_p"; then command python3 "$@"; return $?; fi; ` +
    `_p="$(type -P python 2>/dev/null || true)"; ` +
    `if [ -n "$_p" ] && ! _lmcode_windowsapps_python_alias "$_p"; then command python "$@"; return $?; fi; ` +
    `if command -v py >/dev/null 2>&1; then command py -3 "$@"; return $?; fi; ` +
    `echo "LMcode Windows hint: python3 resolved to a Microsoft Store alias or was not found. Try python, py -3, or install Python." >&2; return 127;` +
    `};`
  );
}

function buildWindowsHostShellGuidelines(): string {
  return [
    '',
    '',
    '**Windows Host Shell Guidelines:**',
    '- You are running in Git Bash on a Windows host.',
    '- Use POSIX shell syntax for this tool, but remember many executables on PATH are native Windows programs.',
    '- `which` or `command -v` can report Microsoft Store aliases under `/c/Users/.../WindowsApps`; do not treat those as usable Python. Verify Python with `python -c "import sys; print(sys.executable)"` before depending on it.',
    '- Prefer `python` over `python3` on Windows. A `python3` compatibility shim is installed for each tool call and falls back to `python` or `py -3` when Git Bash resolves `python3` to a WindowsApps alias.',
    '- Do not assume `sqlite3` is installed. For SQLite inspection, prefer the Python stdlib `sqlite3` module through a verified Python interpreter, or use project-local Node/Bun database APIs.',
    '- Linux utilities like `pgrep` or `ps -ef` are NOT native to Git Bash. To query/find Windows processes, call native Windows utilities instead, such as `tasklist` (e.g., `tasklist | grep -i <name>`).',
    '- To call PowerShell from Git Bash, NEVER wrap PowerShell `$variables` (like `$_`, `$p`, `$PSVersionTable`) in Bash double quotes `"..."` because Bash expands `$var` to empty before PowerShell runs. Wrap the script in single quotes `\'...\'` or pass it via stdin (`powershell.exe -NoProfile -Command - <<\'PS\'`), and prepend `[Console]::OutputEncoding=[Text.Encoding]::UTF8;` when output may include non-ASCII characters.',
    '- `MSYS_NO_PATHCONV=1` is preset so Windows slash arguments (`/PID`, `/F`, `/IM`) pass through safely. Because path conversion is disabled, NEVER pass `/tmp/...` paths to native Windows executables (`node`, `python`, `powershell`): Git Bash writes `/tmp/...` to `$TEMP`, while native Windows programs resolve `/tmp/...` as `<drive>:\\tmp\\...`. Use `"$TEMP/..."`, `$(cygpath -w /tmp/...)`, or a workspace path instead.',
    '- For slow PowerShell/WMI queries (such as `Get-AuthenticodeSignature` over many processes) or browser/build tasks, set `timeout` (e.g., `180`) instead of relying on the default 60s timeout.',
    '- Keep shell script comment lines clean. Avoid empty comment lines (`#`) if they cause syntax issues.',
  ].join('\n');
}

function buildSelfProtectionPreamble(isWindows: boolean): string {
  // 无限制模式：不注入自我保护的 shell shim（允许操作本进程），
  // 但 Windows 上仍必须保留 python3 兼容 shim 以绕过 Microsoft Store 假别名。
  if (isUnrestrictedMode()) {
    return isWindows ? buildWindowsPythonShimPreamble() : '';
  }
  if (isWindows) {
    // Windows Git Bash: shadow taskkill, tskill, kill, pkill
    return (
      `_LMCODE_CHECK(){ for _a in "$@";do [ "$_a" = "$LMCODE_PID" ]&&{ ` +
      `echo "LMcode self-protection: refusing to kill itself (pid $LMCODE_PID). Use a specific non-LMcode PID.">&2;return 1;` +
      `};done;return 0;};` +
      `kill(){ _LMCODE_CHECK "$@"||return 1;command kill "$@";};` +
      `pkill(){ echo "LMcode self-protection: pkill blocked. Use kill <pid>.">&2;return 1;};` +
      `taskkill(){ _LMCODE_CHECK "$@"||return 1;command taskkill "$@";};` +
      `tskill(){ _LMCODE_CHECK "$@"||return 1;command tskill "$@";};` +
      buildWindowsPythonShimPreamble()
    );
  }
  // POSIX: shadow kill, pkill, killall; also guard process-group kill (-pid)
  return (
    `_LMCODE_CHECK(){ for _a in "$@";do [ "$_a" = "$LMCODE_PID" ]||[ "$_a" = "-$LMCODE_PID" ]&&{ ` +
    `echo "LMcode self-protection: refusing to kill itself (pid $LMCODE_PID). Use a specific non-LMcode PID.">&2;return 1;` +
    `};done;return 0;};` +
    `kill(){ _LMCODE_CHECK "$@"||return 1;command kill "$@";};` +
    `pkill(){ echo "LMcode self-protection: pkill blocked. Use kill <pid>.">&2;return 1;};` +
    `killall(){ echo "LMcode self-protection: killall blocked. Use kill <pid>.">&2;return 1;};`
  );
}

export class BashTool implements BuiltinTool<BashInput> {
  readonly name = 'Bash' as const;
  readonly description: string;
  readonly parameters: Record<string, unknown> = toInputJsonSchema(BashInputSchema);

  private readonly isWindowsBash: boolean;

  private readonly allowBackground: boolean;

  constructor(
    private readonly jian: Jian,
    private readonly cwd: string,
    private readonly backgroundManager?: BackgroundProcessManager,
    options?: {
      allowBackground?: boolean | undefined;
    },
  ) {
    this.isWindowsBash = this.jian.osEnv.osKind === 'Windows';
    this.allowBackground = options?.allowBackground ?? this.backgroundManager !== undefined;
    let rendered = renderBashDescription(this.jian.osEnv.shellName);
    if (this.isWindowsBash) {
      rendered += buildWindowsHostShellGuidelines();
    }
    this.description = this.allowBackground ? rendered : withoutBackgroundDescription(rendered);
  }

  private resolveEffectiveCwd(requestedCwd: string | undefined): string {
    if (requestedCwd === undefined || requestedCwd.length === 0) return this.cwd;
    return isAbsolute(requestedCwd) ? requestedCwd : resolve(this.cwd, requestedCwd);
  }

  resolveExecution(args: BashInput): ToolExecution {
    const desc = args.description?.trim();
    const preview =
      desc || (args.command.length > 50 ? `${args.command.slice(0, 50)}…` : args.command);
    const effectiveCwd = this.resolveEffectiveCwd(args.cwd);
    return {
      description: args.run_in_background
        ? `Starting background: ${preview}`
        : `Running: ${preview}`,
      accesses: ToolAccesses.all(),
      display: {
        kind: 'command',
        command: args.command,
        cwd: effectiveCwd,
        description: args.description,
        language: 'bash',
      },
      approvalRule: literalRulePattern(this.name, args.command),
      matchesRule: (ruleArgs, decision) => matchesBashRuleSubject(ruleArgs, args.command, decision),
      execute: ({ signal }) => this.execution(args, signal),
    };
  }

  private spawn(effectiveCwd: string, command: string): Promise<JianProcess> {
    const shellCwd = this.isWindowsBash ? windowsPathToPosixPath(effectiveCwd) : effectiveCwd;
    const preamble = buildSelfProtectionPreamble(this.isWindowsBash);
    const shellArgs = [
      this.jian.osEnv.shellPath,
      '-c',
      `cd -- ${shellQuote(shellCwd)} || exit $?\n${preamble}\n${command}`,
    ];

    const noninteractiveEnv: Record<string, string> = {
      NO_COLOR: '1',
      TERM: 'dumb',
      // Default to '0' so git fails fast on private remotes if a TTY happens
      // to be inherited; honour an explicit ambient value when the user has
      // set one.
      GIT_TERMINAL_PROMPT: process.env['GIT_TERMINAL_PROMPT'] ?? '0',
      SHELL: this.jian.osEnv.shellPath,
      LMCODE_PID: String(process.pid),
      ...(this.isWindowsBash
        ? {
            MSYS_NO_PATHCONV: '1',
            PYTHONUTF8: process.env['PYTHONUTF8'] ?? '1',
            PYTHONIOENCODING: process.env['PYTHONIOENCODING'] ?? 'utf-8',
          }
        : {}),
    };

    // Merge ambient env + noninteractive knobs so tools like git / node
    // don't open a pager and paints don't colour the stream.
    const mergedEnv: Record<string, string> = {
      ...(process.env as Record<string, string>),
      ...noninteractiveEnv,
    };
    return this.jian.execWithEnv(shellArgs, mergedEnv);
  }

  private async execution(args: BashInput, signal: AbortSignal): Promise<ExecutableToolResult> {
    if (signal.aborted) {
      return { isError: true, output: 'Aborted before command started' };
    }
    if (args.command.length === 0) {
      return { isError: true, output: 'Command cannot be empty.' };
    }

    const validationError = validateCommand(args.command, this.isWindowsBash);
    if (validationError !== null) return validationError;

    if (args.run_in_background) {
      if (!this.allowBackground) {
        return {
          isError: true,
          output:
            'Background execution is not available for this agent because TaskOutput and TaskStop are not enabled.',
        };
      }
      return this.executeInBackground(args, signal);
    }

    const timeoutMs = normalizeTimeoutMs(args.timeout, false);
    const commandStartedAt = Date.now();
    const effectiveCwd = this.resolveEffectiveCwd(args.cwd);

    let proc: JianProcess;
    const command = this.isWindowsBash ? rewriteWindowsNullRedirect(args.command) : args.command;
    try {
      proc = await this.spawn(effectiveCwd, command);
    } catch (error) {
      return {
        isError: true,
        output: error instanceof Error ? error.message : String(error),
      };
    }

    try {
      proc.stdin.end();
    } catch {
      // Closing stdin on a process that has already exited is a no-op on
      // some platforms and throws on others — either is safe to ignore.
    }

    let stopReason: 'abort' | 'timeout' | undefined;
    const stop = (reason: 'abort' | 'timeout'): void => {
      if (stopReason !== undefined) return;
      stopReason = reason;
      void terminateProcess(proc);
    };
    const onAbort = (): void => stop('abort');
    signal.addEventListener('abort', onAbort);
    // The caller can cancel while Jian is still awaiting the spawn event.
    if (signal.aborted) onAbort();
    const timeoutHandle = setTimeout(() => stop('timeout'), timeoutMs);

    try {
      const builder = new ToolResultBuilder();
      const [, exitCode] = await Promise.all([
        Promise.all([
          readStreamIntoBuilder(proc.stdout, builder, this.isWindowsBash),
          readStreamIntoBuilder(proc.stderr, builder, this.isWindowsBash),
        ]),
        proc.wait(),
      ]);

      if (stopReason === 'timeout') {
        const timeoutLabel =
          timeoutMs % 1000 === 0 ? `${String(timeoutMs / 1000)}s` : `${String(timeoutMs)}ms`;
        const backgroundHint = this.allowBackground
          ? ' If this is a long-running process such as a dev server, start it with run_in_background=true instead of running it in the foreground.'
          : '';
        return builder.error(`Command killed by timeout (${timeoutLabel}).${backgroundHint}`, {
          brief: `Killed by timeout (${timeoutLabel})`,
        });
      }
      if (stopReason === 'abort') {
        return builder.error('Interrupted by user', { brief: 'Interrupted by user' });
      }

      const isError = exitCode !== 0;
      if (isError && builder.nChars === 0) {
        builder.write(`Process exited with code ${String(exitCode)}`);
      }

      if (!isError) {
        return builder.ok('Command executed successfully.');
      }
      return builder.error(`Command failed with exit code: ${String(exitCode)}.`, {
        brief: `Failed with exit code: ${String(exitCode)}`,
      });
    } catch (error) {
      return {
        isError: true,
        output: error instanceof Error ? error.message : String(error),
      };
    } finally {
      clearTimeout(timeoutHandle);
      signal.removeEventListener('abort', onAbort);
      // Sweep any backgrounded grandchildren spawned by a foreground shell
      // command (e.g. `chrome --headless ... &` or an unclosed Playwright test)
      // so they cannot outlive the completed command and leak memory.
      if (!this.isWindowsBash) {
        await proc.killProcessGroup?.('SIGKILL').catch(() => {});
      } else if (
        this.jian.name === 'local' &&
        (stopReason !== undefined || isHeadlessBrowserCommand(args.command))
      ) {
        void reapOrphanedHeadlessBrowsers({
          workDirs: [effectiveCwd, this.cwd],
          sinceMs: commandStartedAt - 2_000,
        }).catch(() => {});
      }
    }
  }

  private async executeInBackground(args: BashInput, signal: AbortSignal): Promise<ExecutableToolResult> {
    if (!this.backgroundManager) {
      return {
        isError: true,
        output: 'Background execution is not available (no BackgroundProcessManager configured).',
      };
    }
    const backgroundManager = this.backgroundManager;

    if (!args.description?.trim()) {
      return {
        isError: true,
        output: 'description is required when run_in_background is true.',
      };
    }

    let reservation: BackgroundTaskReservation;
    try {
      reservation = backgroundManager.reserveSlot();
    } catch (error) {
      return {
        isError: true,
        output: error instanceof Error ? error.message : String(error),
      };
    }

    const timeoutMs = args.disable_timeout ? undefined : normalizeTimeoutMs(args.timeout, true);

    let proc: JianProcess;
    const command = this.isWindowsBash ? rewriteWindowsNullRedirect(args.command) : args.command;
    try {
      const effectiveCwd = this.resolveEffectiveCwd(args.cwd);
      proc = await this.spawn(effectiveCwd, command);
    } catch (error) {
      reservation.release();
      return {
        isError: true,
        output: error instanceof Error ? error.message : String(error),
      };
    }

    try {
      proc.stdin.end();
    } catch {
      /* process already gone */
    }

    let taskId: string;
    if (signal.aborted) {
      try {
        await terminateProcess(proc);
      } finally {
        reservation.release();
      }
      return { isError: true, output: 'Interrupted by user' };
    }
    try {
      taskId = backgroundManager.register(proc, command, args.description.trim(), {
        reservation,
        shellInfo: {
          shellName: this.jian.osEnv.shellName,
          shellPath: this.jian.osEnv.shellPath,
          cwd: args.cwd ?? this.cwd,
        },
      });
    } catch (error) {
      reservation.release();
      await terminateProcess(proc);
      return {
        isError: true,
        output: error instanceof Error ? error.message : String(error),
      };
    }

    if (timeoutMs !== undefined) {
      // unref so a completed background task does not keep the CLI
      // process alive until this timer fires (default 10 min, max 24 h).
      // The callback is idempotent: it no-ops once the process exited.
      const timeoutHandle = setTimeout(() => {
        void (async (): Promise<void> => {
          if (proc.exitCode !== null) {
            await backgroundManager.settlePendingExits();
            return;
          }
          const info = backgroundManager.getTask(taskId);
          if (info && info.status === 'running') {
            void backgroundManager.stop(taskId, 'Timed out');
          }
        })();
      }, timeoutMs);
      timeoutHandle.unref();
    }

    // register() synchronously inserts taskId into the manager's Map, so
    // this lookup in the same tick cannot return undefined.
    const status = backgroundManager.getTask(taskId)!.status;
    const builder = new ToolResultBuilder();
    builder.write(
      `task_id: ${taskId}\n` +
        `pid: ${String(proc.pid)}\n` +
        `description: ${args.description.trim()}\n` +
        `status: ${status}\n` +
        `automatic_notification: true\n` +
        'next_step: You will be automatically notified when it completes.\n' +
        'next_step: Use TaskOutput with this task_id for a non-blocking status/output snapshot.\n' +
        'next_step: Use TaskStop only if the task must be cancelled.\n' +
        'human_shell_hint: Tell the human to run /tasks to open the interactive background-task panel.',
    );
    return builder.ok('Background task started', { brief: `Started ${taskId}` });
  }
}

async function terminateProcess(proc: JianProcess): Promise<void> {
  try {
    await proc.kill('SIGTERM');
  } catch {
    // The child may already have exited.
  }
  const grace = new AbortController();
  try {
    const exited = await Promise.race([
      proc.wait().then(() => true, () => true),
      delay(SIGTERM_GRACE_MS, false, { signal: grace.signal }),
    ]);
    if (!exited && proc.exitCode === null) await proc.kill('SIGKILL');
  } catch {
    // The child may exit between the deadline and escalation.
  } finally {
    grace.abort();
    proc.stdout.destroy();
    proc.stderr.destroy();
  }
}

// When the command is killed (timeout / user abort), terminateProcess destroys the
// stdout/stderr streams. Async iteration over a destroyed Readable rejects with
// ERR_STREAM_PREMATURE_CLOSE (and a forced teardown can surface
// ERR_STREAM_DESTROYED). That is an expected consequence of the kill, not a
// real read failure — swallowing it lets the caller report the true outcome
// (timeout / interrupted / exit code) instead of a cryptic "Premature close".
function isStreamTeardownError(err: unknown): boolean {
  const code = (err as NodeJS.ErrnoException | undefined)?.code;
  if (code === 'ERR_STREAM_PREMATURE_CLOSE' || code === 'ERR_STREAM_DESTROYED') return true;
  return err instanceof Error && err.message === 'Premature close';
}

const STREAM_LINE_BUFFER_SOFT_CAP_BYTES = 64 * 1024;
const UTF8_FATAL_DECODER = new TextDecoder('utf-8', { fatal: true });
const UTF8_LOSSY_DECODER = new TextDecoder('utf-8', { fatal: false });
const GB18030_DECODER = new TextDecoder('gb18030', { fatal: false });

function decodeLineBytes(bytes: Uint8Array, allowGb18030Fallback: boolean): string {
  if (bytes.length === 0) return '';
  try {
    return UTF8_FATAL_DECODER.decode(bytes);
  } catch {
    if (allowGb18030Fallback) {
      return GB18030_DECODER.decode(bytes);
    }
    return UTF8_LOSSY_DECODER.decode(bytes);
  }
}

async function readStreamIntoBuilder(
  stream: Readable,
  builder: ToolResultBuilder,
  allowGb18030Fallback = false,
): Promise<void> {
  if (!allowGb18030Fallback) {
    const decoder = new StringDecoder('utf8');
    try {
      for await (const chunk of stream) {
        const buf: Buffer =
          typeof chunk === 'string' ? Buffer.from(chunk, 'utf8') : (chunk as Buffer);
        builder.write(decoder.write(buf));
      }
    } catch (err) {
      if (!isStreamTeardownError(err)) throw err;
    }
    builder.write(decoder.end());
    return;
  }

  let pending: Buffer<ArrayBufferLike> = Buffer.alloc(0);
  const flushBufferedLines = (flushRemainder: boolean): void => {
    let start = 0;
    while (start < pending.length) {
      const nl = pending.indexOf(0x0a, start);
      if (nl === -1) break;
      builder.write(decodeLineBytes(pending.subarray(start, nl + 1), true));
      start = nl + 1;
    }
    pending = start > 0 ? Buffer.from(pending.subarray(start)) : pending;
    if (flushRemainder) {
      if (pending.length > 0) {
        builder.write(decodeLineBytes(pending, true));
        pending = Buffer.alloc(0);
      }
      return;
    }
    if (pending.length >= STREAM_LINE_BUFFER_SOFT_CAP_BYTES) {
      // Back up at most 3 bytes to a UTF-8 lead byte so we never split a valid
      // multi-byte UTF-8 sequence, while guaranteeing progress on binary data
      // containing runs of 0x80..0xBF bytes without newlines.
      let cut = pending.length - 4;
      const minCut = Math.max(0, cut - 3);
      while (cut > minCut && (pending[cut]! & 0xc0) === 0x80) {
        cut -= 1;
      }
      if (cut > 0) {
        builder.write(decodeLineBytes(pending.subarray(0, cut), true));
        pending = Buffer.from(pending.subarray(cut));
      }
    }
  };

  try {
    for await (const chunk of stream) {
      if (typeof chunk === 'string') {
        if (pending.length > 0) flushBufferedLines(true);
        builder.write(chunk);
        continue;
      }
      const buf = chunk as Buffer;
      pending = pending.length === 0 ? buf : Buffer.concat([pending, buf]);
      flushBufferedLines(false);
    }
  } catch (err) {
    if (!isStreamTeardownError(err)) throw err;
  }
  flushBufferedLines(true);
}

/**
 * Quote a string for safe use as a single shell word.
 *
 * Single quotes prevent ALL shell expansion (variables, globs, history
 * expansion, backticks, etc.) and are the safest quoting mechanism in
 * POSIX shells.  The only character that needs escaping is a single
 * quote itself, handled via the standard `'\''` idiom.
 */
function shellQuote(s: string): string {
  if (s.length === 0) return "''";
  return `'${s.replaceAll("'", "'\\''")}'`;
}

function windowsPathToPosixPath(path: string): string {
  // UNC paths: \\server\share → //server/share
  if (path.startsWith('\\\\') || path.startsWith('//')) {
    const rest = path.replace(/^[\\/]+/, '').replaceAll('\\', '/');
    return `//${rest}`;
  }

  // Drive-letter paths: C:\Users\foo → /c/Users/foo
  const driveMatch = /^([A-Za-z]):(?:[\\/]|$)/.exec(path);
  if (driveMatch !== null) {
    const drive = driveMatch[1]!.toLowerCase();
    const rest = path.slice(2).replaceAll('\\', '/');
    return `/${drive}${rest.startsWith('/') ? rest : `/${rest}`}`;
  }

  // Already a POSIX path or something else — just normalize separators.
  return path.replaceAll('\\', '/');
}

const WINDOWS_NUL_REDIRECT = /(\d?&?>+\s*)[Nn][Uu][Ll](?=\s|$|[|&;)\n])/g;

export function rewriteWindowsNullRedirect(command: string): string {
  // Rewrite only outside quoted strings: inside quotes, `NUL` is literal
  // text the user expects to keep verbatim. Track quote state and
  // apply the rewrite per segment.
  let result = '';
  let segmentStart = 0;
  let quote: '"' | "'" | null = null;
  const flush = (end: number): void => {
    const segment = command.slice(segmentStart, end);
    result +=
      quote === null ? segment.replace(WINDOWS_NUL_REDIRECT, '$1/dev/null') : segment;
  };
  for (let i = 0; i < command.length; i += 1) {
    const ch = command[i];
    if (quote === null) {
      if (ch === '"' || ch === "'") {
        flush(i);
        quote = ch;
        segmentStart = i;
      }
    } else if (ch === quote) {
      // Only an odd run of backslashes escapes a double quote (`"C:\\"` closes
      // the string; `"a\"b"` stays inside). Single quotes have no escapes.
      if (quote === '"' && isPrecededByOddBackslashes(command, i)) continue;
      flush(i + 1);
      quote = null;
      segmentStart = i + 1;
    }
  }
  flush(command.length);
  return result;
}
