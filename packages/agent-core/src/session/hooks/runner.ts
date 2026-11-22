import {
  execSync,
  spawn,
  type ChildProcessWithoutNullStreams,
} from 'node:child_process';
import { existsSync } from 'node:fs';

import { z } from 'zod';

import { terminateProcessTree } from '#/utils/spawn-command';

import type { HookResult } from './types';

export interface RunHookOptions {
  readonly timeout: number;
  readonly cwd?: string;
  readonly signal?: AbortSignal;
}

const DEFAULT_TIMEOUT_SECONDS = 30;

// On Windows, cmd.exe doesn't understand POSIX shell syntax (single quotes,
// >&2, exit 2, #!/bin/bash scripts, etc.). Use bash.exe (from Git Bash,
// Cygwin, or WSL) when available for consistent cross-platform behavior.
// Falls back to cmd.exe when bash is not installed.
const WINDOWS_SHELL: string | boolean = (() => {
  if (process.platform !== 'win32') return true;

  // First, check common installation paths to avoid spawning a process (which can hang on some Windows systems)
  const commonPaths = [
    'C:\\Program Files\\Git\\bin\\bash.exe',
    'C:\\Program Files\\Git\\usr\\bin\\bash.exe',
    'C:\\Program Files (x86)\\Git\\bin\\bash.exe',
    'C:\\Program Files (x86)\\Git\\usr\\bin\\bash.exe',
  ];
  if (process.env['ProgramFiles']) {
    commonPaths.push(
      `${process.env['ProgramFiles']}\\Git\\bin\\bash.exe`,
      `${process.env['ProgramFiles']}\\Git\\usr\\bin\\bash.exe`
    );
  }
  if (process.env['ProgramFiles(x86)']) {
    commonPaths.push(
      `${process.env['ProgramFiles(x86)']}\\Git\\bin\\bash.exe`,
      `${process.env['ProgramFiles(x86)']}\\Git\\usr\\bin\\bash.exe`
    );
  }
  if (process.env['LocalAppData']) {
    commonPaths.push(
      `${process.env['LocalAppData']}\\Programs\\Git\\bin\\bash.exe`,
      `${process.env['LocalAppData']}\\Programs\\Git\\usr\\bin\\bash.exe`
    );
  }

  for (const p of commonPaths) {
    if (existsSync(p)) return p;
  }

  try {
    // If not found in common paths, check if 'bash' is on PATH with a short timeout to prevent hangs
    execSync('bash --version', { stdio: 'ignore', windowsHide: true, timeout: 1000 });
    return 'bash.exe';
  } catch {
    return true;
  }
})();
const OptionalStringSchema = z.preprocess(
  (value) => {
    if (value === undefined || value === null) return undefined;
    if (typeof value === 'string') return value;
    if (typeof value === 'number' || typeof value === 'boolean' || typeof value === 'bigint') {
      return String(value);
    }
    return undefined;
  },
  z.string().optional(),
);
const HookSpecificOutputSchema = z.preprocess(
  (value) => (isRecord(value) ? value : undefined),
  z
    .looseObject({
      message: OptionalStringSchema,
      permissionDecision: z.unknown().optional(),
      permissionDecisionReason: OptionalStringSchema,
    })
    .optional(),
);
const HookJsonOutputSchema = z.looseObject({
  message: OptionalStringSchema,
  hookSpecificOutput: HookSpecificOutputSchema,
});

export async function runHook(
  command: string,
  input: Record<string, unknown>,
  options: RunHookOptions,
): Promise<HookResult> {
  if (options.signal?.aborted === true) return allowResult({});

  let child: ChildProcessWithoutNullStreams;
  try {
    child = spawn(command, {
      shell: WINDOWS_SHELL,
      cwd: options.cwd,
      stdio: 'pipe',
      detached: process.platform !== 'win32',
      windowsHide: true,
    });
  } catch (error) {
    return allowResult({ stderr: errorMessage(error) });
  }

  return new Promise<HookResult>((resolve) => {
    const MAX_HOOK_OUTPUT_CHARS = 256 * 1024;
    let stdout = '';
    let stderr = '';
    let claimed = false;
    const timeoutMs = timeoutSeconds(options.timeout) * 1000;

    const cleanup = () => {
      clearTimeout(timeout);
      options.signal?.removeEventListener('abort', onAbort);
    };

    const claim = (): boolean => {
      if (claimed) return false;
      claimed = true;
      cleanup();
      return true;
    };

    const settle = (result: HookResult): void => {
      if (!claim()) return;
      resolve(result);
    };

    const terminateAndSettle = (result: HookResult): void => {
      if (!claim()) return;
      child.stdout.destroy();
      child.stderr.destroy();
      void terminateProcessTree(child).then(
        () => {
          resolve(result);
        },
        () => {
          resolve(result);
        },
      );
    };

    const onAbort = (): void => {
      terminateAndSettle(allowResult({ stdout, stderr }));
    };

    const timeout = setTimeout(() => {
      terminateAndSettle(allowResult({ stdout, stderr, timedOut: true }));
    }, timeoutMs);

    child.stdout.setEncoding('utf8');
    child.stderr.setEncoding('utf8');
    child.stdout.on('data', (chunk: string) => {
      if (stdout.length < MAX_HOOK_OUTPUT_CHARS) {
        stdout += chunk.slice(0, MAX_HOOK_OUTPUT_CHARS - stdout.length);
      }
    });
    child.stderr.on('data', (chunk: string) => {
      if (stderr.length < MAX_HOOK_OUTPUT_CHARS) {
        stderr += chunk.slice(0, MAX_HOOK_OUTPUT_CHARS - stderr.length);
      }
    });
    child.on('error', (error) => {
      settle(allowResult({ stdout, stderr: stderr + errorMessage(error) }));
    });
    child.on('close', (code) => {
      // A process terminated by signal (`code === null`) did not exit cleanly;
      // treat as non-zero so truncated stdout is never parsed as exit-0 output.
      settle(resultFromExitCode(code ?? 1, stdout, stderr));
    });

    child.stdin.on('error', () => {});

    options.signal?.addEventListener('abort', onAbort, { once: true });
    if (options.signal?.aborted === true) {
      onAbort();
      return;
    }
    child.stdin.end(JSON.stringify(input));
  });
}

function timeoutSeconds(timeout: number): number {
  return Number.isFinite(timeout) && timeout > 0 ? timeout : DEFAULT_TIMEOUT_SECONDS;
}

function resultFromExitCode(exitCode: number, stdout: string, stderr: string): HookResult {
  if (exitCode === 2) {
    const message = stderr.trim();
    return {
      action: 'block',
      message,
      reason: message,
      stdout,
      stderr,
      exitCode,
    };
  }

  const structured = exitCode === 0 ? structuredOutput(stdout) : undefined;
  if (structured?.action === 'block') {
    return {
      action: 'block',
      message: structured.message ?? structured.reason,
      reason: structured.reason,
      stdout,
      stderr,
      exitCode,
      structuredOutput: structured.structuredOutput,
    };
  }

  return allowResult({
    message: structured?.message,
    stdout,
    stderr,
    exitCode,
    structuredOutput: structured?.structuredOutput,
  });
}

function structuredOutput(
  stdout: string,
): { action?: 'block'; reason?: string; message?: string; structuredOutput: true } | undefined {
  const text = stdout.trim();
  if (text.length === 0) return undefined;

  try {
    const parsed = JSON.parse(text) as unknown;
    const output = HookJsonOutputSchema.safeParse(parsed);
    if (!output.success) return undefined;

    const { message, hookSpecificOutput } = output.data;
    const result = {
      message: message ?? hookSpecificOutput?.message,
      structuredOutput: true as const,
    };
    if (hookSpecificOutput?.permissionDecision !== 'deny') {
      return result;
    }
    return {
      action: 'block',
      message: result.message,
      reason: hookSpecificOutput.permissionDecisionReason,
      structuredOutput: true,
    };
  } catch {
    return undefined;
  }
}

function allowResult(input: {
  readonly message?: string;
  readonly stdout?: string;
  readonly stderr?: string;
  readonly exitCode?: number;
  readonly timedOut?: boolean;
  readonly structuredOutput?: boolean;
}): HookResult {
  return {
    action: 'allow',
    message: input.message,
    stdout: input.stdout,
    stderr: input.stderr,
    exitCode: input.exitCode,
    timedOut: input.timedOut,
    structuredOutput: input.structuredOutput,
  };
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}
