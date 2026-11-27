/**
 * Core types for the LMcode agent eval harness.
 *
 * A `Task` is a self-contained, scorable unit of work: it creates a fixture in
 * a fresh temp workdir, hands the agent a prompt, then inspects the resulting
 * workdir to decide pass/fail. The harness deliberately treats the agent as a
 * black box — it drives a real `@lmcode-cli/lmcode-sdk` session and scores the
 * *side effects on disk*, not the transcript. That keeps scorers honest and
 * model-agnostic.
 */

/** Outcome of scoring a single task run. */
export interface ScoreResult {
  /** Hard pass/fail. The aggregate pass-rate is computed from this. */
  readonly passed: boolean;
  /**
   * Soft score in [0, 1]. For a binary scorer this is just `passed ? 1 : 0`,
   * but partial-credit scorers can return anything in between.
   */
  readonly score: number;
  /** Human-readable explanation shown in the report and on failure. */
  readonly details: string;
}

/**
 * How a task wants to be driven. `fake` runs against a keyless local stub
 * provider (plumbing only); `real` requires a configured model + provider key.
 */
export type TaskKind = 'fake' | 'real';

/** A single scripted response or injectable HTTP error for offline fake-provider evals. */
export type FakeProviderStep =
  | {
      readonly kind: 'response';
      readonly text?: string;
      readonly thinking?: string;
      readonly toolCalls?: readonly {
        readonly id: string;
        readonly name: string;
        readonly arguments: Record<string, unknown> | string;
      }[];
      readonly finishReason?: 'stop' | 'tool_calls';
    }
  | {
      readonly kind: 'error';
      readonly status: number;
      readonly message: string;
      readonly retryAfterSeconds?: number;
      readonly retryAfterMs?: number;
    };

/** Wire-level chat completions request captured by the offline fake provider. */
export interface CapturedChatRequest {
  readonly index: number;
  readonly headers: Readonly<Record<string, string | string[] | undefined>>;
  readonly model?: string;
  readonly promptCacheKey?: string;
  readonly messages: readonly Record<string, unknown>[];
  readonly tools: readonly Record<string, unknown>[];
  readonly rawBody: Record<string, unknown>;
}

/** Optional runtime evidence passed to task scorers (offline scripted evals). */
export interface ScoreContext {
  readonly requests?: readonly CapturedChatRequest[];
  readonly telemetry?: RunTelemetry;
}

export interface Task {
  /** Stable identifier, used for filtering on the CLI (e.g. `pnpm eval <id>`). */
  readonly id: string;
  /** One-line description shown in the report header. */
  readonly description: string;
  /**
   * Which driver this task needs. `real` tasks are skipped automatically unless
   * a model is configured via env (see `resolveRealModel`).
   */
  readonly kind: TaskKind;
  /**
   * Populate the fresh, empty `workdir` with fixture files before the agent
   * runs. Runs once per task execution.
   */
  setup(workdir: string): Promise<void>;
  /** The instruction handed to the agent verbatim. */
  readonly prompt: string;
  /** Optional active-tool allowlist override (defaults to the standard eval toolset). */
  readonly activeTools?: readonly string[];
  /** Override whether SpecCritic runs after the turn (defaults to true for real tasks, false for fake). */
  readonly enableSpecCritic?: boolean;
  /** Optional deterministic step script for offline `fake` tasks. */
  readonly fakeScript?: readonly FakeProviderStep[];
  /**
   * Optional hard ceiling on the whole prompt-to-idle window (ms), including
   * spec-critic / self-healing continuations and any goal-drive follow-up
   * turns. Falls back to the runner default when omitted.
   */
  readonly turnTimeoutMs?: number;
  /**
   * Inspect the post-run `workdir` (and optional offline capture context) and
   * decide pass/fail.
   */
  score(workdir: string, context?: ScoreContext): Promise<ScoreResult>;
}

/** Token usage rolled up for a single run (subset of the SDK's TokenUsage). */
export interface RunTokens {
  readonly input: number;
  readonly output: number;
  readonly total: number;
  readonly inputOther?: number | undefined;
  readonly inputCacheRead?: number | undefined;
  readonly inputCacheCreation?: number | undefined;
}

/** Execution telemetry captured from SDK session events during a run. */
export interface RunTelemetry {
  readonly steps: number;
  readonly toolCalls: number;
  readonly toolErrors: number;
  readonly retries: number;
  readonly stormBreakerBlocks: number;
  readonly toolCounts: Readonly<Record<string, number>>;
  /** Up to 5 compact `"ToolName: first line of error"` diagnostics for failed tool calls. */
  readonly toolErrorSamples?: readonly string[] | undefined;
}

/** One row in the results table. */
export interface RunResult {
  readonly taskId: string;
  readonly description: string;
  readonly kind: TaskKind;
  /** `true` when the task was skipped (e.g. real task with no model configured). */
  readonly skipped: boolean;
  /** Why it was skipped, when `skipped` is true. */
  readonly skipReason?: string;
  readonly passed: boolean;
  readonly score: number;
  readonly details: string;
  /** Wall-clock duration of the run in milliseconds. */
  readonly durationMs: number;
  /** Token usage if the session reported any; `undefined` otherwise. */
  readonly tokens?: RunTokens | undefined;
  /** Step/tool/retry telemetry if captured from session events. */
  readonly telemetry?: RunTelemetry | undefined;
  /** Set when the run threw before scoring (harness/agent error). */
  readonly error?: string | undefined;
}
