import { visibleWidth } from '@earendil-works/pi-tui';
import chalk, { chalkStderr } from 'chalk';
import {
  LmcodeHarness,
  log,
  normalizeWorkDir,
  resolveLmcodeHome,
  type Event,
  type HookResultEvent,
  type Session,
  type SessionStatus,
} from '@lmcode-cli/lmcode-sdk';

import type { CLIOptions, PromptOutputFormat } from './options';
import { createLmcodeHostIdentity } from './version';
import { sanitizeTerminalText } from '#/tui/utils/render-text';

interface PromptOutput {
  readonly columns?: number | undefined;
  write(chunk: string): boolean;
}

interface PromptRunIO {
  readonly stdout?: PromptOutput;
  readonly stderr?: PromptOutput;
  readonly process?: PromptProcess;
}

interface PromptProcess {
  once(signal: NodeJS.Signals, listener: () => Promise<void>): unknown;
  off(signal: NodeJS.Signals, listener: () => Promise<void>): unknown;
  exit(code?: number): never | void;
}

const PROMPT_UI_MODE = 'print';
const PROMPT_MAIN_AGENT_ID = 'main';
const PROMPT_BLOCK_BULLET = '• ';
const PROMPT_BLOCK_INDENT = '  ';

export async function runPrompt(
  opts: CLIOptions,
  version: string,
  io: PromptRunIO = {},
): Promise<void> {
  const stdout = io.stdout ?? process.stdout;
  const stderr = io.stderr ?? process.stderr;
  const promptProcess = io.process ?? process;
  const workDir = process.cwd();
  const homeDir = resolveLmcodeHome();
  const harness = new LmcodeHarness({
    homeDir,
    identity: createLmcodeHostIdentity(version),
    uiMode: PROMPT_UI_MODE,
    skillDirs: opts.skillsDirs,
  });
  log.info('lmcode starting', {
    version,
    uiMode: PROMPT_UI_MODE,
    nodeVersion: process.version,
    platform: `${process.platform}/${process.arch}`,
    workDir,
  });
  let activeSession: Session | undefined;
  let restorePromptSessionPermission = async (): Promise<void> => {};
  let removeTerminationCleanup: (() => void) | undefined;
  let cleanupPromise: Promise<void> | undefined;
  const cleanupPromptRun = async (fromSignal = false): Promise<void> => {
    cleanupPromise ??= (async () => {
      removeTerminationCleanup?.();
      try {
        if (fromSignal && typeof activeSession?.cancel === 'function') {
          await activeSession.cancel().catch(() => {});
        }
        await restorePromptSessionPermission();
      } finally {
        await (fromSignal ? harness.close({ extractMemories: false }) : harness.close());
      }
    })();
    await cleanupPromise;
  };
  removeTerminationCleanup = installPromptTerminationCleanup(promptProcess, () =>
    cleanupPromptRun(true),
  );

  try {
    await harness.ensureConfigFile();
    const config = await harness.getConfig();
    const { session, restorePermission } = await resolvePromptSession(
      harness,
      opts,
      workDir,
      config.defaultModel,
      stderr,
      (restorePermission) => {
        restorePromptSessionPermission = restorePermission;
      },
    );
    activeSession = session;
    restorePromptSessionPermission = restorePermission;

    const outputFormat = opts.outputFormat ?? 'text';
    await runPromptTurn(session, opts.prompt!, outputFormat, stdout, stderr);
    writeResumeHint(session.id, outputFormat, stdout, stderr);
  } finally {
    await cleanupPromptRun();
  }
}

interface ResolvedPromptSession {
  readonly session: Session;
  readonly resumed: boolean;
  readonly restorePermission: () => Promise<void>;
}

async function resolvePromptSession(
  harness: LmcodeHarness,
  opts: CLIOptions,
  workDir: string,
  defaultModel: string | undefined,
  stderr: PromptOutput,
  setRestorePermission: (restorePermission: () => Promise<void>) => void,
): Promise<ResolvedPromptSession> {
  if (opts.session !== undefined) {
    const sessions = await harness.listSessions({ sessionId: opts.session, workDir });
    const target = sessions[0];
    if (target === undefined) {
      throw new Error(`未找到会话 "${opts.session}"。`);
    }
    // Stored workDirs are normalized (pathe forward slashes, walked up to
    // the repo root); process.cwd() on Windows is backslash-separated. A
    // raw string compare rejects resuming from the very directory the
    // session was created in — normalize both sides before comparing.
    if (normalizeWorkDir(target.workDir) !== normalizeWorkDir(workDir)) {
      stderr.write(
        `${chalk.yellow(
          `会话 "${opts.session}" 是在其他目录下创建的。\n` +
            `  cd "${target.workDir}" && lm -r ${opts.session}`,
        )}\n\n`,
      );
      throw new Error(
        `会话 "${opts.session}" 是在其他目录下创建的。`,
      );
    }
    const session = await harness.resumeSession({ id: opts.session });
    const status = await session.getStatus();
    const restorePermission = await forcePromptPermission(
      session,
      status.permission,
      setRestorePermission,
    );
    if (opts.model !== undefined) {
      await session.setModel(opts.model);
    }
    installHeadlessHandlers(session);
    return {
      session,
      resumed: true,
      restorePermission,
    };
  }

  if (opts.continue) {
    const sessions = await harness.listSessions({ workDir });
    const previous = sessions[0];
    if (previous !== undefined) {
      const session = await harness.resumeSession({ id: previous.id });
      const status = await session.getStatus();
      const restorePermission = await forcePromptPermission(
        session,
        status.permission,
        setRestorePermission,
      );
      if (opts.model !== undefined) {
        await session.setModel(opts.model);
      }
      installHeadlessHandlers(session);
      return {
        session,
        resumed: true,
        restorePermission,
      };
    }
    stderr.write(`"${workDir}" 下没有可继续的会话；正在启动新会话。\n`);
  }

  const model = requireConfiguredModel(opts.model, defaultModel);
  const session = await harness.createSession({ workDir, model, permission: 'auto' });
  installHeadlessHandlers(session);
  return { session, resumed: false, restorePermission: async () => {} };
}

async function forcePromptPermission(
  session: Session,
  previousPermission: SessionStatus['permission'],
  setRestorePermission: (restorePermission: () => Promise<void>) => void,
): Promise<() => Promise<void>> {
  let overridePermission: Promise<void> | undefined;
  const restorePermission = async () => {
    await overridePermission?.catch(() => {});
    if (previousPermission !== 'auto') {
      await session.setPermission(previousPermission);
    }
  };
  setRestorePermission(restorePermission);
  if (previousPermission !== 'auto') {
    overridePermission = session.setPermission('auto');
    await overridePermission;
  }
  return restorePermission;
}

function requireConfiguredModel(...models: readonly (string | undefined)[]): string {
  const model = configuredModel(...models);
  if (model === undefined) {
    throw new Error(
      '未配置模型。运行 `lm` 并使用 /config 配置后重试；或在 config.toml 中设置 default_model。',
    );
  }
  return model;
}

function configuredModel(...models: readonly (string | undefined)[]): string | undefined {
  return models.find((model) => model !== undefined && model.trim().length > 0);
}

function installHeadlessHandlers(session: Session): void {
  session.setApprovalHandler(() => ({ decision: 'approved' }));
  session.setQuestionHandler(() => null);
}

function installPromptTerminationCleanup(
  promptProcess: PromptProcess,
  cleanup: () => Promise<void>,
): () => void {
  let terminating = false;
  const exitAfterCleanup = async (signal: NodeJS.Signals): Promise<void> => {
    if (terminating) return;
    terminating = true;
    try {
      await cleanup();
    } finally {
      promptProcess.exit(signalExitCode(signal));
    }
  };
  const onSigint = () => exitAfterCleanup('SIGINT');
  const onSigterm = () => exitAfterCleanup('SIGTERM');
  promptProcess.once('SIGINT', onSigint);
  promptProcess.once('SIGTERM', onSigterm);
  return () => {
    promptProcess.off('SIGINT', onSigint);
    promptProcess.off('SIGTERM', onSigterm);
  };
}

function signalExitCode(signal: NodeJS.Signals): number {
  return signal === 'SIGINT' ? 130 : 143;
}

function runPromptTurn(
  session: Session,
  prompt: string,
  outputFormat: PromptOutputFormat,
  stdout: PromptOutput,
  stderr: PromptOutput,
): Promise<void> {
  let activeTurnId: number | undefined;
  let activeAgentId: string | undefined;
  const outputWriter =
    outputFormat === 'stream-json'
      ? new PromptJsonWriter(stdout)
      : new PromptTranscriptWriter(stdout, stderr);
  let settled = false;
  let unsubscribe: (() => void) | undefined;

  let resolve: () => void;
  let reject: (error: Error) => void;
  const promise = new Promise<void>((res, rej) => {
    resolve = res;
    reject = rej;
  });

  const finish = (error?: Error): void => {
    if (settled) return;
    settled = true;
    unsubscribe?.();
    outputWriter.finish();
    if (error !== undefined) {
      reject(error);
      return;
    }
    resolve();
  };

  const NON_FATAL_BACKGROUND_ERROR_CODES = new Set<string>([
    'mcp.startup_failed',
    'compaction.failed',
  ]);

  unsubscribe = session.onEvent((event) => {
    if (event.type === 'error') {
      if (event.agentId !== PROMPT_MAIN_AGENT_ID) {
        return;
      }
      if (NON_FATAL_BACKGROUND_ERROR_CODES.has(event.code)) {
        return;
      }
      finish(new Error(`${event.code}: ${event.message}`));
      return;
    }
    if (event.type === 'turn.started' && activeTurnId === undefined) {
      if (event.agentId !== PROMPT_MAIN_AGENT_ID) {
        return;
      }
      activeTurnId = event.turnId;
      activeAgentId = event.agentId;
      return;
    }
    if (
      activeTurnId === undefined ||
      activeAgentId === undefined ||
      !hasTurnId(event) ||
      event.turnId !== activeTurnId ||
      event.agentId !== activeAgentId
    ) {
      return;
    }
    switch (event.type) {
      case 'turn.step.started':
      case 'turn.step.interrupted':
        outputWriter.flushAssistant();
        return;
      case 'turn.step.retrying':
        outputWriter.discardAssistant();
        return;
      case 'assistant.delta':
        outputWriter.writeAssistantDelta(event.delta);
        return;
      case 'hook.result':
        outputWriter.writeHookResult(event);
        return;
      case 'thinking.delta':
        outputWriter.writeThinkingDelta(event.delta);
        return;
      case 'tool.call.started':
        outputWriter.writeToolCall(event.toolCallId, event.name, event.args);
        return;
      case 'tool.call.delta':
        outputWriter.writeToolCallDelta(event.toolCallId, event.name, event.argumentsPart);
        return;
      case 'tool.result':
        outputWriter.writeToolResult(event.toolCallId, event.output);
        return;
      case 'tool.progress':
        if (
          outputFormat !== 'stream-json' &&
          event.update.text !== undefined &&
          event.update.text.length > 0
        ) {
          const safeProgress = sanitizeTerminalText(event.update.text);
          stderr.write(safeProgress.endsWith('\n') ? safeProgress : `${safeProgress}\n`);
        }
        return;
      case 'turn.ended':
        if (event.reason === 'completed') {
          finish();
          return;
        }
        finish(new Error(formatTurnEndedFailure(event)));
        return;
      case 'agent.status.updated':
      case 'background.task.started':
      case 'background.task.terminated':
      case 'background.task.updated':
      case 'compaction.blocked':
      case 'compaction.cancelled':
      case 'compaction.completed':
      case 'compaction.started':
      case 'mcp.server.status':
      case 'session.meta.updated':
      case 'skill.activated':
      case 'subagent.completed':
      case 'subagent.failed':
      case 'subagent.spawned':
      case 'tool.list.updated':
      case 'turn.started':
      case 'turn.step.completed':
        return;
    }
  });

  session.prompt(prompt).catch((error: unknown) => {
    finish(error instanceof Error ? error : new Error(String(error)));
  });

  return promise;
}

interface PromptTurnWriter {
  writeAssistantDelta(delta: string): void;
  writeHookResult(event: HookResultEvent): void;
  writeThinkingDelta(delta: string): void;
  writeToolCall(toolCallId: string, name: string, args: unknown): void;
  writeToolCallDelta(
    toolCallId: string,
    name: string | undefined,
    argumentsPart: string | undefined,
  ): void;
  writeToolResult(toolCallId: string, output: unknown): void;
  flushAssistant(): void;
  discardAssistant(): void;
  finish(): void;
}

class PromptTranscriptWriter implements PromptTurnWriter {
  private readonly assistantWriter: PromptBlockWriter;
  private readonly thinkingWriter: PromptBlockWriter;

  constructor(
    stdout: PromptOutput,
    private readonly stderr: PromptOutput,
  ) {
    this.assistantWriter = new PromptBlockWriter(stdout);
    // Thinking shares the terminal with the answer (stderr vs stdout), so
    // dim it — otherwise both render as identical "• " blocks and long
    // reasoning drowns the actual response.
    this.thinkingWriter = new PromptBlockWriter(stderr, (text) => chalkStderr.dim(text));
  }

  writeAssistantDelta(delta: string): void {
    this.thinkingWriter.finish();
    this.assistantWriter.write(delta);
  }

  writeHookResult(event: HookResultEvent): void {
    this.thinkingWriter.finish();
    this.assistantWriter.finish();
    this.assistantWriter.write(formatHookResultPlain(event));
    this.assistantWriter.finish();
  }

  writeThinkingDelta(delta: string): void {
    this.thinkingWriter.write(delta);
  }

  writeToolCall(): void {}

  writeToolCallDelta(): void {}

  writeToolResult(): void {}

  flushAssistant(): void {}

  discardAssistant(): void {
    this.thinkingWriter.finish();
    this.assistantWriter.finish();
    this.stderr.write(chalkStderr.dim('（网络/模型异常，正在重试…）\n'));
  }

  finish(): void {
    this.thinkingWriter.finish();
    this.assistantWriter.finish();
  }
}

interface PromptJsonToolCall {
  type: 'function';
  id: string;
  function: {
    name: string;
    arguments: string;
  };
}

interface PromptJsonAssistantMessage {
  role: 'assistant';
  content?: string;
  tool_calls?: PromptJsonToolCall[];
}

interface PromptJsonToolMessage {
  role: 'tool';
  tool_call_id: string;
  content: string;
}

interface PromptJsonResumeMetaMessage {
  role: 'meta';
  type: 'session.resume_hint';
  session_id: string;
  command: string;
  content: string;
}

function writeResumeHint(
  sessionId: string,
  outputFormat: PromptOutputFormat,
  stdout: PromptOutput,
  stderr: PromptOutput,
): void {
  const command = `lm -r ${sessionId}`;
  const content = `恢复此会话：${command}`;
  if (outputFormat === 'stream-json') {
    const message: PromptJsonResumeMetaMessage = {
      role: 'meta',
      type: 'session.resume_hint',
      session_id: sessionId,
      command,
      content,
    };
    stdout.write(`${JSON.stringify(message)}\n`);
    return;
  }
  stderr.write(`${content}\n`);
}

class PromptJsonWriter implements PromptTurnWriter {
  private assistantText = '';
  private readonly toolCalls: PromptJsonToolCall[] = [];

  constructor(private readonly stdout: PromptOutput) {}

  writeAssistantDelta(delta: string): void {
    this.assistantText += delta;
  }

  writeHookResult(event: HookResultEvent): void {
    this.flushAssistant();
    this.writeJsonLine({
      role: 'assistant',
      content: formatHookResultPlain(event),
    });
  }

  writeThinkingDelta(): void {}

  writeToolCall(toolCallId: string, name: string, args: unknown): void {
    const existing = this.toolCalls.find((toolCall) => toolCall.id === toolCallId);
    if (existing !== undefined) {
      existing.function.name = name;
      existing.function.arguments = stringifyJsonValue(args);
      return;
    }
    this.toolCalls.push({
      type: 'function',
      id: toolCallId,
      function: {
        name,
        arguments: stringifyJsonValue(args),
      },
    });
  }

  writeToolCallDelta(
    toolCallId: string,
    name: string | undefined,
    argumentsPart: string | undefined,
  ): void {
    const toolCall = this.findOrCreateToolCall(toolCallId, name ?? '');
    if (name !== undefined) {
      toolCall.function.name = name;
    }
    if (argumentsPart !== undefined) {
      toolCall.function.arguments += argumentsPart;
    }
  }

  writeToolResult(toolCallId: string, output: unknown): void {
    this.flushAssistant();
    this.writeJsonLine({
      role: 'tool',
      tool_call_id: toolCallId,
      content: stringifyToolOutput(output),
    });
  }

  flushAssistant(): void {
    if (this.assistantText.length === 0 && this.toolCalls.length === 0) return;
    const message: PromptJsonAssistantMessage = {
      role: 'assistant',
      content: this.assistantText.length > 0 ? this.assistantText : undefined,
      tool_calls: this.toolCalls.length > 0 ? [...this.toolCalls] : undefined,
    };
    this.writeJsonLine(message);
    this.discardAssistant();
  }

  discardAssistant(): void {
    this.assistantText = '';
    this.toolCalls.length = 0;
  }

  finish(): void {
    this.flushAssistant();
  }

  private findOrCreateToolCall(toolCallId: string, name: string): PromptJsonToolCall {
    const existing = this.toolCalls.find((toolCall) => toolCall.id === toolCallId);
    if (existing !== undefined) return existing;
    const toolCall: PromptJsonToolCall = {
      type: 'function',
      id: toolCallId,
      function: {
        name,
        arguments: '',
      },
    };
    this.toolCalls.push(toolCall);
    return toolCall;
  }

  private writeJsonLine(message: PromptJsonAssistantMessage | PromptJsonToolMessage): void {
    this.stdout.write(`${JSON.stringify(message)}\n`);
  }
}

class PromptBlockWriter {
  private started = false;
  private atLineStart = false;
  private lineWidth = 0;
  private readonly wrapWidth: number | undefined;

  constructor(
    private readonly output: PromptOutput,
    private readonly style: (text: string) => string = (text) => text,
  ) {
    this.wrapWidth =
      typeof output.columns === 'number' && output.columns > PROMPT_BLOCK_INDENT.length + 1
        ? output.columns
        : undefined;
  }

  write(chunk: string): void {
    if (chunk.length === 0) return;
    let rendered = this.start();
    for (const char of chunk) {
      if (this.atLineStart && char !== '\n') {
        rendered += PROMPT_BLOCK_INDENT;
        this.atLineStart = false;
        this.lineWidth = PROMPT_BLOCK_INDENT.length;
      }
      const charWidth = visibleCharWidth(char);
      if (
        this.wrapWidth !== undefined &&
        !this.atLineStart &&
        char !== '\n' &&
        this.lineWidth + charWidth > this.wrapWidth
      ) {
        rendered += `\n${PROMPT_BLOCK_INDENT}`;
        this.lineWidth = PROMPT_BLOCK_INDENT.length;
      }
      rendered += char;
      if (char === '\n') {
        this.atLineStart = true;
        this.lineWidth = 0;
      } else {
        this.lineWidth += charWidth;
      }
    }
    this.output.write(this.style(rendered));
  }

  finish(): void {
    if (!this.started) return;
    this.output.write(this.atLineStart ? '\n' : '\n\n');
    this.started = false;
    this.atLineStart = false;
    this.lineWidth = 0;
  }

  private start(): string {
    if (this.started) return '';
    this.started = true;
    this.atLineStart = false;
    this.lineWidth = PROMPT_BLOCK_BULLET.length;
    return PROMPT_BLOCK_BULLET;
  }
}

function visibleCharWidth(char: string): number {
  return char === '\t' ? 4 : Math.max(1, visibleWidth(char));
}

function formatHookResultPlain(event: HookResultEvent): string {
  return `${formatHookResultTitle(event)}\n\n${formatHookResultBody(event)}`;
}

function formatHookResultTitle(event: HookResultEvent): string {
  return `${event.hookEvent} hook${event.blocked === true ? ' 已阻止' : ''}`;
}

function formatHookResultBody(event: HookResultEvent): string {
  const content = event.content.trim();
  return content.length === 0 ? '(空)' : content;
}

function stringifyJsonValue(value: unknown): string {
  if (typeof value === 'string') return value;
  const json = JSON.stringify(value);
  return json ?? '';
}

function stringifyToolOutput(output: unknown): string {
  if (typeof output === 'string') return output;
  const json = JSON.stringify(output);
  return json ?? String(output);
}

function hasTurnId(event: Event): event is Event & { readonly turnId: number } {
  return 'turnId' in event;
}

function formatTurnEndedFailure(event: Extract<Event, { type: 'turn.ended' }>): string {
  if (event.error !== undefined) return `${event.error.code}: ${event.error.message}`;
  return `提示回合结束，原因：${event.reason}`;
}
