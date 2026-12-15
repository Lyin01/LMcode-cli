/**
 * Claude Code stream-json I/O adapter.
 *
 * Reads stdin in Claude Code stream-json dialect, processes messages through
 * the LMcode agent, and writes stdout in Claude Code dialect.  This lets
 * cc-connect (and any tool that speaks the Claude Code stdio protocol) use
 * LMcode as a drop-in agent backend.
 *
 * Protocol reference:
 *   https://docs.anthropic.com/en/docs/claude-code/stdio-stream-json
 */

import { createInterface } from "node:readline";
import { rm } from "node:fs/promises";
import { isAbsolute, join, relative, resolve } from "node:path";

import {
  LmcodeHarness,
  log,
  resolveLmcodeHome,
  type PermissionMode,
  type PromptInput,
  type PromptPart,
  type Session,
} from "@lmcode-cli/lmcode-sdk";

import ccConnectHostPrompt from "./cc-connect-host.md";
import { createLmcodeHostIdentity } from "./version";

// ─── Types ────────────────────────────────────────────────────────────────

interface StdinUserMessage {
  type: "user";
  message: {
    role: "user";
    content: string | StdinContentBlock[];
  };
}

interface StdinControlResponse {
  type: "control_response";
  response: {
    subtype: "success";
    request_id: string;
    response: {
      behavior: "allow" | "deny";
      message?: string;
      updatedInput?: Record<string, unknown>;
    };
  };
}

type StdinMessage = StdinUserMessage | StdinControlResponse;

interface StdinContentBlock {
  type: "text" | "image";
  text?: string;
  source?: {
    type: "base64";
    media_type: string;
    data: string;
  };
}

interface ClaudeSystemEvent {
  type: "system";
  subtype: "init";
  session_id: string;
}

interface ClaudeContentText {
  type: "text";
  text: string;
}

interface ClaudeContentThinking {
  type: "thinking";
  thinking: string;
}

interface ClaudeContentToolUse {
  type: "tool_use";
  id: string;
  name: string;
  input: unknown;
}

interface ClaudeContentToolResult {
  type: "tool_result";
  tool_use_id: string;
  content: string;
  is_error: boolean;
}

type ClaudeContentBlock =
  | ClaudeContentText
  | ClaudeContentThinking
  | ClaudeContentToolUse
  | ClaudeContentToolResult;

interface ClaudeAssistantEvent {
  type: "assistant";
  message: {
    id: string;
    role: "assistant";
    model: string;
    content: ClaudeContentBlock[];
  };
  session_id: string;
}

interface ClaudeUserEvent {
  type: "user";
  message: {
    role: "user";
    content: ClaudeContentBlock[];
  };
  session_id: string;
}

interface ClaudeResultEvent {
  type: "result";
  subtype: "success" | "error";
  result: string;
  session_id: string;
  usage?: {
    input_tokens: number;
    output_tokens: number;
  };
}

interface ClaudeControlRequestEvent {
  type: "control_request";
  request_id: string;
  tool_use: {
    id: string;
    name: string;
    input: unknown;
  };
}

type ClaudeEvent =
  | ClaudeSystemEvent
  | ClaudeAssistantEvent
  | ClaudeUserEvent
  | ClaudeResultEvent
  | ClaudeControlRequestEvent;

interface StreamJsonOptions {
  resume?: string;
  model?: string;
  permissionMode?: string;
  workDir?: string;
  skillsDirs: string[];
  appendSystemPrompt?: string;
  version?: string;
}

interface TokenUsage {
  input: number;
  output: number;
}

// ─── Writer ───────────────────────────────────────────────────────────────

export class ClaudeStreamJsonWriter {
  private sessionId = "";
  private msgCounter = 0;
  private pendingText = "";
  private pendingThinking = "";
  private pendingToolCalls: ClaudeContentToolUse[] = [];
  private currentModel = "";
  private tokenUsage: TokenUsage = { input: 0, output: 0 };

  constructor(private readonly writeLine: (line: string) => void) {}

  setSessionId(id: string): void {
    this.sessionId = id;
  }

  setModel(model: string): void {
    this.currentModel = model;
  }

  /** Emit the `system` / `init` event.  Called once after session creation. */
  emitSystem(sessionId: string): void {
    this.sessionId = sessionId;
    this.writeJson({ type: "system", subtype: "init", session_id: sessionId });
  }

  /** Accumulate assistant text delta.  Flush buffered thinking first. */
  writeAssistantDelta(delta: string): void {
    this.flushThinking();
    this.pendingText += delta;
  }

  /** Buffer thinking delta.  Flushed lazily when text/tool/result arrives. */
  writeThinkingDelta(delta: string): void {
    this.pendingThinking += delta;
  }

  private flushThinking(): void {
    if (this.pendingThinking.length === 0) return;
    this.writeAssistantEvent([{ type: "thinking", thinking: this.pendingThinking }]);
    this.pendingThinking = "";
  }

  /** Record a tool call start.  Flush buffered thinking first. */
  writeToolCall(toolCallId: string, name: string, args: unknown): void {
    this.flushThinking();
    const tc: ClaudeContentToolUse = {
      type: "tool_use",
      id: toolCallId,
      name,
      input: args,
    };
    // Replace if already exists (delta accumulated), otherwise push
    const idx = this.pendingToolCalls.findIndex((t) => t.id === toolCallId);
    if (idx >= 0) {
      this.pendingToolCalls[idx] = tc;
    } else {
      this.pendingToolCalls.push(tc);
    }
  }

  /** Record a tool call delta. */
  writeToolCallDelta(
    toolCallId: string,
    name: string | undefined,
    argumentsPart: string | undefined,
  ): void {
    const existing = this.pendingToolCalls.find((t) => t.id === toolCallId);
    if (existing) {
      if (name !== undefined) existing.name = name;
      if (argumentsPart !== undefined) {
        // Merge argumentsPart into the input string
        const current = typeof existing.input === "string" ? existing.input : "";
        existing.input = current + argumentsPart;
      }
    } else {
      this.pendingToolCalls.push({
        type: "tool_use",
        id: toolCallId,
        name: name ?? "",
        input: argumentsPart ?? "",
      });
    }
  }

  /** Write a tool result. Flush any pending assistant content first. */
  writeToolResult(toolCallId: string, output: unknown, isError?: boolean): void {
    this.flushAssistant();
    this.writeJson({
      type: "user",
      message: {
        role: "user",
        content: [
          {
            type: "tool_result",
            tool_use_id: toolCallId,
            content: typeof output === "string" ? output : JSON.stringify(output),
            is_error: isError ?? false,
          },
        ],
      },
      session_id: this.sessionId,
    });
  }

  /** Flush accumulated assistant text and tool calls as one event. */
  flushAssistant(): void {
    this.flushThinking();
    const blocks: ClaudeContentBlock[] = [];
    if (this.pendingText.length > 0) {
      blocks.push({ type: "text", text: this.pendingText });
    }
    for (const tc of this.pendingToolCalls) {
      blocks.push(tc);
    }
    if (blocks.length > 0) {
      this.writeAssistantEvent(blocks);
    }
    this.pendingText = "";
    this.pendingToolCalls = [];
  }

  /** Discard accumulated assistant content without writing (used on retry). */
  discardAssistant(): void {
    this.pendingText = "";
    this.pendingThinking = "";
    this.pendingToolCalls = [];
  }

  /** Emit the `result` event marking end of turn. */
  emitResult(
    subtype: "success" | "error",
    summary: string,
    usage?: TokenUsage,
  ): void {
    this.flushThinking();
    this.flushAssistant();
    const event: ClaudeResultEvent = {
      type: "result",
      subtype,
      result: summary,
      session_id: this.sessionId,
    };
    const effectiveUsage = usage ?? this.tokenUsage;
    if (effectiveUsage.input > 0 || effectiveUsage.output > 0) {
      event.usage = {
        input_tokens: effectiveUsage.input,
        output_tokens: effectiveUsage.output,
      };
    }
    this.writeJson(event);
    this.tokenUsage = { input: 0, output: 0 };
  }

  /** Emit a resume hint as a meta message (same format as Claude Code). */
  emitResumeHint(sessionId: string): void {
    this.writeJson({
      role: "meta",
      type: "session.resume_hint",
      session_id: sessionId,
      command: `lm -r ${sessionId}`,
      content: `Resume this session: lm -r ${sessionId}`,
    });
  }

  /** Emit a `control_request` event for cc-connect permission flow. */
  emitControlRequest(requestId: string, toolCallId: string, toolName: string, input: unknown): void {
    this.writeJson({
      type: "control_request",
      request_id: requestId,
      tool_use: { id: toolCallId, name: toolName, input },
    });
  }

  updateUsage(input: number, output: number): void {
    if (input > 0) this.tokenUsage.input += input;
    if (output > 0) this.tokenUsage.output += output;
  }

  private nextMsgId(): string {
    this.msgCounter += 1;
    return `msg_${this.msgCounter.toString(36)}`;
  }

  private writeAssistantEvent(blocks: ClaudeContentBlock[]): void {
    this.writeJson({
      type: "assistant",
      message: {
        id: this.nextMsgId(),
        role: "assistant",
        model: this.currentModel || "unknown",
        content: blocks,
      },
      session_id: this.sessionId,
    });
  }

  private writeJson(event: ClaudeEvent | Record<string, unknown>): void {
    this.writeLine(JSON.stringify(event));
  }
}

// ─── stdin reader ─────────────────────────────────────────────────────────

async function* readStdinMessages(): AsyncGenerator<StdinMessage> {
  const rl = createInterface({
    input: process.stdin,
    crlfDelay: Number.POSITIVE_INFINITY,
  });

  for await (const line of rl) {
    const trimmed = line.trim();
    if (!trimmed) continue;

    let parsed: unknown;
    try {
      parsed = JSON.parse(trimmed);
    } catch {
      log.warn("stream-json: failed to parse stdin line", { line: trimmed.slice(0, 200) });
      continue;
    }

    if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) {
      log.warn("stream-json: ignoring non-object stdin payload");
      continue;
    }

    const record = parsed as Record<string, unknown>;
    if (record["type"] === "user") {
      const message = record["message"];
      if (
        typeof message === "object" &&
        message !== null &&
        (typeof (message as { content?: unknown }).content === "string" ||
          Array.isArray((message as { content?: unknown }).content))
      ) {
        yield parsed as StdinUserMessage;
      } else {
        log.warn("stream-json: ignoring malformed user message on stdin");
      }
    } else if (record["type"] === "control_response") {
      const response = record["response"];
      if (
        typeof response === "object" &&
        response !== null &&
        typeof (response as { request_id?: unknown }).request_id === "string" &&
        typeof (response as { response?: unknown }).response === "object" &&
        (response as { response?: unknown }).response !== null
      ) {
        yield parsed as StdinControlResponse;
      } else {
        log.warn("stream-json: ignoring malformed control_response on stdin");
      }
    } else {
      log.debug("stream-json: ignoring unknown stdin message type", {
        type: typeof record["type"] === "string" ? record["type"] : undefined,
      });
    }
  }
}

const ALLOWED_STDIN_IMAGE_MIMES = new Set([
  "image/png",
  "image/jpeg",
  "image/gif",
  "image/webp",
]);
const MAX_STDIN_IMAGE_BYTES = 20 * 1024 * 1024;

function estimateBase64Bytes(b64: string): number {
  const padding = b64.endsWith("==") ? 2 : b64.endsWith("=") ? 1 : 0;
  return Math.max(0, Math.floor((b64.length * 3) / 4) - padding);
}

/**
 * Extract user prompt input from a Claude Code-style stdin message.
 * Preserves validated base64 raster images alongside text parts; returns plain
 * string when text-only so existing callers/sessions see identical payloads.
 */
export function extractUserInput(msg: StdinUserMessage): string | PromptInput | null {
  const content = msg.message?.content;
  if (typeof content === "string") {
    return content.length > 0 ? content : null;
  }
  if (!Array.isArray(content)) return null;

  const textParts: string[] = [];
  const promptParts: PromptPart[] = [];
  let hasMedia = false;

  for (const block of content) {
    if (typeof block !== "object" || block === null) continue;
    if (block.type === "text" && typeof block.text === "string" && block.text.length > 0) {
      textParts.push(block.text);
      promptParts.push({ type: "text", text: block.text });
      continue;
    }
    if (block.type === "image" && block.source?.type === "base64") {
      const mime = block.source.media_type?.trim().toLowerCase();
      const rawData = typeof block.source.data === "string" ? block.source.data.replaceAll(/\s+/g, "") : "";
      if (
        mime &&
        ALLOWED_STDIN_IMAGE_MIMES.has(mime) &&
        rawData.length > 0 &&
        estimateBase64Bytes(rawData) <= MAX_STDIN_IMAGE_BYTES
      ) {
        hasMedia = true;
        promptParts.push({
          type: "image_url",
          imageUrl: { url: `data:${mime};base64,${rawData}` },
        });
      }
    }
  }

  if (promptParts.length === 0) return null;
  if (!hasMedia) return textParts.join("\n");
  return promptParts;
}

// ─── Mode mapping ─────────────────────────────────────────────────────────

interface MappedMode {
  permission: PermissionMode;
  planMode: boolean;
}

function mapCcConnectMode(mode: string | undefined): MappedMode {
  switch (mode) {
    case "default":
      return { permission: "manual", planMode: false };
    case "acceptEdits":
      return { permission: "manual", planMode: false };
    case "plan":
      return { permission: "manual", planMode: true };
    case "auto":
      return { permission: "auto", planMode: false };
    case "yolo":
    case "bypassPermissions":
      return { permission: "yolo", planMode: false };
    case "dontAsk":
      return { permission: "manual", planMode: false };
    default:
      return { permission: "auto", planMode: false };
  }
}

// ─── main ─────────────────────────────────────────────────────────────────

export async function runStreamJson(opts: StreamJsonOptions): Promise<void> {
  const homeDir = resolveLmcodeHome();
  const workDir = opts.workDir ?? process.cwd();

  const harness = new LmcodeHarness({
    homeDir,
    identity: createLmcodeHostIdentity(opts.version ?? "dev"),
    uiMode: "print",
    skillDirs: opts.skillsDirs,
  });

  const writer = new ClaudeStreamJsonWriter((line) => {
    process.stdout.write(`${line}\n`);
  });

  let session: Session | undefined;
  let currentSessionId: string | undefined;
  let sessionKey = "cc-connect-main";
  const appendSystemPrompt = opts.appendSystemPrompt?.trim();
  const additionalSystemPrompt = appendSystemPrompt
    ? `${appendSystemPrompt}\n\n${ccConnectHostPrompt.trim()}`
    : undefined;

  // Pending approvals awaiting control_response from cc-connect.
  const pendingApprovals = new Map<
    string,
    { resolve: (response: { decision: "approved" | "rejected"; scope?: "session"; feedback?: string }) => void }
  >();

  // Subagent id → name mapping (completed/failed events only carry id).
  const subagentNames = new Map<string, string>();

  const rejectAllPendingApprovals = (feedback: string): void => {
    for (const [, pending] of pendingApprovals) {
      pending.resolve({ decision: "rejected", feedback });
    }
    pendingApprovals.clear();
  };

  let cleanedUp = false;
  const cleanupResources = async (): Promise<void> => {
    if (cleanedUp) return;
    cleanedUp = true;
    rejectAllPendingApprovals("会话已结束");
    try {
      if (session) {
        const current = session;
        session = undefined;
        await current.close();
      }
      await harness.close();
    } catch {
      // Best-effort cleanup
    }
  };
  const uninstallTerminationHandlers = installStreamJsonTerminationHandlers(cleanupResources);

  try {
    await harness.ensureConfigFile();
    const config = await harness.getConfig();

    // Serialize user turns on an async queue while keeping the stdin reader
    // loop free so `control_response` messages can resolve in-flight tool
    // approvals without AB-BA deadlock.
    let turnQueue: Promise<void> = Promise.resolve();
    const NON_FATAL_BACKGROUND_ERRORS = new Set<string>([
      "mcp.startup_failed",
      "compaction.failed",
    ]);

    const runUserTurn = async (userInput: string | PromptInput): Promise<void> => {
      // ── Create or reuse session ──────────────────────────────────────
      // One channel = one session.  Use --resume if cc-connect passes one,
      // otherwise fall back to the deterministic key.
      sessionKey = opts.resume ?? "cc-connect-main";
      const { permission: mappedPermission, planMode: mappedPlanMode } = mapCcConnectMode(
        opts.permissionMode,
      );
      if (!session) {
        // Try to resume an existing session first
        const existing = await harness.listSessions({ sessionId: sessionKey, workDir });
        if (existing.length > 0) {
          try {
            session = await harness.resumeSession({
              id: sessionKey,
              additionalSystemPrompt,
            });
            if (opts.model) {
              await session.setModel(opts.model);
            }
            if (opts.permissionMode !== undefined) {
              await session.setPermission(mappedPermission);
              await session.setPlanMode(mappedPlanMode);
            }
            log.info("stream-json: resumed session", { sessionId: session.id });
          } catch (err) {
            const errMsg = err instanceof Error ? err.message : String(err);
            const isRecoverableCorruptSession =
              /ENOENT|not found|corrupt|invalid json|unexpected end|index|session.*missing/i.test(
                errMsg,
              );
            if (!isRecoverableCorruptSession) {
              // Do not wipe persisted user sessions on transient config, I/O, or permission errors.
              throw err;
            }
            log.warn("stream-json: resume failed due to missing/corrupt session, repairing", {
              sessionKey,
              error: errMsg,
            });

            await harness.deleteSession(sessionKey).catch(() => {});

            const orphanDir = existing[0]?.sessionDir;
            if (orphanDir) {
              const sessionsRoot = resolve(join(homeDir, "sessions"));
              const resolvedOrphan = resolve(orphanDir);
              const rel = relative(sessionsRoot, resolvedOrphan);
              if (rel.length > 0 && !rel.startsWith("..") && !isAbsolute(rel)) {
                await rm(resolvedOrphan, { recursive: true, force: true }).catch(() => {});
              }
            }

            const model = opts.model ?? config.defaultModel;
            session = await harness.createSession({
              id: sessionKey,
              workDir,
              model,
              permission: mappedPermission,
              planMode: mappedPlanMode,
              additionalSystemPrompt,
            });
            log.info("stream-json: recreated session", {
              sessionId: session.id,
            });
          }
        } else {
          const model = opts.model ?? config.defaultModel;
          session = await harness.createSession({
            id: sessionKey,
            workDir,
            model,
            permission: mappedPermission,
            planMode: mappedPlanMode,
            additionalSystemPrompt,
          });
          log.info("stream-json: created session", { sessionId: session.id });
        }

        currentSessionId = session.id;
        writer.setSessionId(session.id);
        writer.setModel(opts.model ?? config.defaultModel ?? "");
        // Emit the deterministic session key so cc-connect stores it
        // and passes it back via --resume next time.
        writer.emitSystem(sessionKey);

        // ── Approval handler wired to cc-connect control_request ─────────
        function sendControlRequest(
          request: { toolCallId: string; toolName: string; action: string; display: unknown },
        ): Promise<{ decision: "approved" | "rejected"; scope?: "session"; feedback?: string }> {
          let resolve!: (value: {
            decision: "approved" | "rejected";
            scope?: "session";
            feedback?: string;
          }) => void;
          const promise = new Promise<{
            decision: "approved" | "rejected";
            scope?: "session";
            feedback?: string;
          }>((res) => {
            resolve = res;
          });
          const reqId = `req_${Date.now()}_${Math.random().toString(36).slice(2, 8)}`;
          pendingApprovals.set(reqId, { resolve });
          writer.emitControlRequest(reqId, request.toolCallId, request.toolName, request.display);
          return promise;
        }

        switch (opts.permissionMode) {
          case "yolo":
          case "bypassPermissions":
            session.setApprovalHandler(() => ({ decision: "approved" }));
            break;
          case "dontAsk":
            session.setApprovalHandler(() => ({
              decision: "rejected",
              feedback: "dontAsk 模式下工具调用被自动拒绝",
            }));
            break;
          case "acceptEdits":
            session.setApprovalHandler((request) => {
              if (["Edit", "Write"].includes(request.toolName)) {
                return { decision: "approved" };
              }
              return sendControlRequest(request);
            });
            break;
          default:
            // default / plan / auto → all route through control_request
            session.setApprovalHandler((request) => sendControlRequest(request));
            break;
        }
        session.setQuestionHandler(() => null);
      }
      let resolveTurn!: () => void;
      const turnPromise = new Promise<void>((res) => {
        resolveTurn = res;
      });
      let activeTurnId: number | undefined;
      let activeAgentId: string | undefined;
      let settled = false;
      let unsubscribe: (() => void) | undefined;

      const finish = (error?: Error): void => {
        if (settled) return;
        settled = true;
        unsubscribe?.();
        if (error) {
          writer.emitResult("error", error.message);
        } else {
          writer.emitResult("success", "");
        }
        resolveTurn();
      };

      unsubscribe = session!.onEvent((event) => {
        if (event.type === "error") {
          if (event.agentId !== "main") return;
          if (NON_FATAL_BACKGROUND_ERRORS.has(event.code)) return;
          finish(new Error(`${event.code}: ${event.message}`));
          return;
        }

        // Subagent lifecycle events — show progress in chat
        if (event.type === "subagent.spawned") {
          subagentNames.set(event.subagentId, event.subagentName);
          writer.writeAssistantDelta(`\n[子任务: ${event.subagentName}]\n`);
          return;
        }
        if (event.type === "subagent.completed") {
          const name = subagentNames.get(event.subagentId) ?? event.subagentId;
          writer.writeAssistantDelta(`\n[子任务完成: ${name}]\n`);
          subagentNames.delete(event.subagentId);
          return;
        }
        if (event.type === "subagent.failed") {
          const name = subagentNames.get(event.subagentId) ?? event.subagentId;
          writer.writeAssistantDelta(`\n[子任务失败: ${name} - ${event.error}]\n`);
          subagentNames.delete(event.subagentId);
          return;
        }

        if (event.type === "turn.started" && activeTurnId === undefined) {
          if (event.agentId !== "main") return;
          activeTurnId = event.turnId;
          activeAgentId = event.agentId;
          return;
        }

        if (
          activeTurnId === undefined ||
          activeAgentId === undefined ||
          !("turnId" in event) ||
          event.turnId !== activeTurnId ||
          event.agentId !== activeAgentId
        ) {
          return;
        }

        // Translate LMcode events to Claude stream-json dialect.
        // We deliberately suppress thinking, tool_call, and tool_result
        // events so chat platforms only see the final text result.
        // cc-connect's TypingIndicator (supported by weixin/feishu/etc.)
        // handles the "thinking..." status independently of these events.
        const type = event.type;
        if (type === "turn.step.started" || type === "turn.step.interrupted") {
          writer.flushAssistant();
        } else if (type === "turn.step.retrying") {
          writer.discardAssistant();
        } else if (type === "assistant.delta") {
          writer.writeAssistantDelta(event.delta);
        } else if (type === "turn.step.completed") {
          if (event.usage) {
            const inputTotal =
              (event.usage.inputOther ?? 0) +
              (event.usage.inputCacheRead ?? 0) +
              (event.usage.inputCacheCreation ?? 0);
            writer.updateUsage(inputTotal, event.usage.output ?? 0);
          }
        } else if (type === "turn.ended") {
          if (event.reason === "completed") {
            finish();
          } else {
            const errMsg =
              event.error !== undefined
                ? `${event.error.code}: ${event.error.message}`
                : `Turn ended: ${event.reason}`;
            finish(new Error(errMsg));
          }
        }
        // thinking.delta, tool.call.*, tool.result are intentionally
        // suppressed — the agent uses tools internally but we don't
        // broadcast that to the chat platform.
        // All other event types are silently ignored.
      });

      session!.prompt(userInput).catch(async (error: unknown) => {
        const msg = error instanceof Error ? error.message : String(error);
        // Orphaned tool_calls in session history — recreate the session
        // so the next message starts fresh.
        if (msg.includes("insufficient tool messages") || msg.includes("tool_calls")) {
          log.warn("stream-json: resetting session after tool call mismatch", {
            sessionId: session?.id,
            error: msg,
          });
          const staleSession = session;
          session = undefined;
          await staleSession?.close({ extractMemories: false }).catch(() => {});
          await harness.deleteSession(sessionKey).catch(() => {});
          finish(new Error("会话已自动重置，请重新发送你的消息。"));
          return;
        }
        finish(error instanceof Error ? error : new Error(msg));
      });

      await turnPromise;
    };

    // ── Read stdin messages in a loop ──────────────────────────────────
    for await (const msg of readStdinMessages()) {
      if (msg.type === "control_response") {
        const pending = pendingApprovals.get(msg.response.request_id);
        if (pending) {
          pendingApprovals.delete(msg.response.request_id);
          const behavior = msg.response.response.behavior;
          pending.resolve({
            decision: behavior === "allow" ? "approved" : "rejected",
            scope: behavior === "allow" ? "session" : undefined,
            feedback: msg.response.response.message,
          });
        } else {
          log.warn("stream-json: control_response for unknown request_id", {
            requestId: msg.response.request_id,
          });
        }
        continue;
      }

      // msg.type === "user"
      const userInput = extractUserInput(msg);
      if (userInput === null) {
        log.warn("stream-json: empty user message, skipping");
        continue;
      }

      turnQueue = turnQueue
        .then(() => runUserTurn(userInput))
        .catch((error: unknown) => {
          log.error("stream-json: turn failed", { error });
          writer.emitResult("error", error instanceof Error ? error.message : String(error));
        });
    }

    // Stdin closed: no further `control_response` messages can ever arrive.
    // Reject any pending approvals BEFORE awaiting `turnQueue` so shutdown
    // cannot deadlock waiting on an approval that can never be answered.
    rejectAllPendingApprovals("输入流已关闭");

    // Drain any in-flight turns before shutting down after stdin closes.
    await turnQueue;
  } catch (error) {
    log.error("stream-json: fatal", { error });
    writer.emitResult("error", error instanceof Error ? error.message : String(error));
    process.exitCode = 1;
  } finally {
    uninstallTerminationHandlers();
    rejectAllPendingApprovals("会话已结束");

    // Emit resume hint so user knows how to continue
    if (currentSessionId) {
      writer.emitResumeHint(sessionKey);
    }

    await cleanupResources();
  }
}

/** Install termination handlers so we can clean up on SIGINT / SIGTERM. */
export function installStreamJsonTerminationHandlers(
  cleanup: () => Promise<void>,
): () => void {
  let terminating = false;
  const handler = async (signal: NodeJS.Signals): Promise<void> => {
    if (terminating) return;
    terminating = true;
    try {
      await cleanup();
    } finally {
      process.exit(signal === "SIGINT" ? 130 : 143);
    }
  };
  const onSigint = () => { void handler("SIGINT"); };
  const onSigterm = () => { void handler("SIGTERM"); };
  process.once("SIGINT", onSigint);
  process.once("SIGTERM", onSigterm);
  return () => {
    process.off("SIGINT", onSigint);
    process.off("SIGTERM", onSigterm);
  };
}
