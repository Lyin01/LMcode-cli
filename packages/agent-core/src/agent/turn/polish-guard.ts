import type { ContentPart } from '@lmcode-cli/liumir';

import type { ExecutableToolResult } from '../../loop/types';
import { canonicalizePath, type PathClass } from '../../tools/policies/path-access';
import { isPlainRecord } from './canonical-args';

const FILE_MUTATING_TOOLS = new Set(['Write', 'Edit', 'MultiEdit']);

/** Post-verification revision cycle thresholds for the same file. */
const GENTLE_REVISION_CYCLE_THRESHOLD = 2;
const STRONG_REVISION_CYCLE_THRESHOLD = 3;

/** Post-mutation visual inspection cycle thresholds within a single turn. */
const GENTLE_VISUAL_CYCLE_THRESHOLD = 2;
const STRONG_VISUAL_CYCLE_THRESHOLD = 3;

/** Consecutive single-Edit steps on the same file that trigger a MultiEdit batch hint. */
const CONSECUTIVE_EDIT_HINT_STREAKS = new Set([2, 4]);

/**
 * Pure read-only or housekeeping shell commands that should not count as
 * verification passes or workspace-modifying polish work.
 */
const READONLY_SHELL_LEADING_RE =
  /^(?:ls|dir|cat|head|tail|grep|rg|find|wc|pwd|stat|file|mkdir|which|where|type|echo|printf|sleep|true|false|sort|uniq|cut|tr|basename|dirname|realpath|readlink)\b/i;
const READONLY_GIT_RE =
  /^git\s+(?:status|diff|log|show|branch|rev-parse|ls-files|describe|blame)\b/i;
const SED_PRINT_ONLY_RE = /^sed\s+(?:-[a-zA-Z]*n[a-zA-Z]*\b|--quiet\b|--silent\b)/;

/**
 * Shell commands that plausibly execute a build, test, lint, or browser
 * verification against the deliverable.
 */
const VERIFICATION_SHELL_RE =
  /\b(?:vitest|jest|pytest|mocha|ava|playwright|chrome|chromium|tsc|oxlint|eslint|cargo\s+(?:test|check|build|clippy)|go\s+test|(?:npm|pnpm|bun|yarn)\s+(?:test|build|typecheck|lint|check|verify|run\s+(?:test|build|typecheck|lint|check|verify))|(?:node|tsx|python|python3|bun)\s+[^\n]*?(?:verify|check|test|spec|smoke|probe|render|shot|capture))\b/i;

interface FileIterationState {
  readonly displayPath: string;
  lastMutatedStep: number;
  verifiedPassSinceLastMutation: boolean;
  postPassRevisionCycles: number;
  consecutiveSingleEditSteps: number;
}

function toolPath(args: unknown): string | undefined {
  if (!isPlainRecord(args)) return undefined;
  const path = args['path'] ?? args['file_path'];
  return typeof path === 'string' && path.length > 0 ? path : undefined;
}

function bashCommand(args: unknown): string | undefined {
  if (!isPlainRecord(args)) return undefined;
  const cmd = args['command'];
  return typeof cmd === 'string' && cmd.trim().length > 0 ? cmd.trim() : undefined;
}

function stripLeadingCd(command: string): string {
  return command.replace(/^\s*cd\s+(?:"[^"]+"|'[^']+'|[^\s;&|]+)\s*(?:&&|;)\s*/i, '').trim();
}

function stripQuotedStrings(command: string): string {
  let out = '';
  let quote: "'" | '"' | null = null;
  for (let i = 0; i < command.length; i += 1) {
    const ch = command[i]!;
    if (quote === null) {
      if (ch === "'" || ch === '"') {
        quote = ch;
        out += ' ';
      } else {
        out += ch;
      }
    } else if (quote === '"' && ch === '\\' && i + 1 < command.length) {
      i += 1;
    } else if (ch === quote) {
      quote = null;
    }
  }
  return out;
}

function isPureReadOnlyShell(command: string): boolean {
  const stripped = stripLeadingCd(command);
  const unquoted = stripQuotedStrings(stripped);
  // Any unquoted output redirection, heredoc, tee, or in-place sed is not read-only.
  if (/(?:^|[^0-9])>|<<|\btee\b|\bsed\s+-i\b/i.test(unquoted)) return false;
  // Split simple `&&` / `;` chains and check EVERY stage of every pipeline.
  const segments = stripped
    .split(/&&|;/)
    .map((segment) => segment.trim())
    .filter((segment) => segment.length > 0);
  if (segments.length === 0) return false;
  return segments.every((segment) => {
    const pipeStages = segment
      .split('|')
      .map((stage) => stage.trim())
      .filter((stage) => stage.length > 0);
    if (pipeStages.length === 0) return false;
    return pipeStages.every(
      (stage) =>
        READONLY_SHELL_LEADING_RE.test(stage) ||
        READONLY_GIT_RE.test(stage) ||
        SED_PRINT_ONLY_RE.test(stage),
    );
  });
}

function isVerificationBashCommand(command: string): boolean {
  if (isPureReadOnlyShell(command)) return false;
  return VERIFICATION_SHELL_RE.test(command);
}

function expandHomePath(path: string, homeDir: string | undefined, pathClass: PathClass): string {
  if (homeDir === undefined) return path;
  if (path === '~') return homeDir;
  if (path.startsWith('~/') || (pathClass === 'win32' && path.startsWith('~\\'))) {
    return `${homeDir}/${path.slice(2)}`;
  }
  return path;
}

function normalizedPathKey(
  path: string,
  cwd: string,
  pathClass: PathClass,
  homeDir: string | undefined,
): string | undefined {
  try {
    const canonical = canonicalizePath(expandHomePath(path, homeDir, pathClass), cwd, pathClass);
    return pathClass === 'win32' ? canonical.toLowerCase() : canonical;
  } catch {
    return undefined;
  }
}

function appendReminder(result: ExecutableToolResult, reminderBody: string): ExecutableToolResult {
  const reminderText = `\n\n<system-reminder>\n${reminderBody}\n</system-reminder>`;
  const output = result.output;
  let newOutput: string | ContentPart[];
  if (typeof output === 'string') {
    newOutput = output + reminderText;
  } else {
    const arr: ContentPart[] = [...output];
    const last = arr.at(-1);
    if (last !== undefined && last.type === 'text') {
      arr[arr.length - 1] = { type: 'text', text: last.text + reminderText };
    } else {
      arr.push({ type: 'text', text: reminderText });
    }
    newOutput = arr;
  }
  return result.isError === true
    ? { ...result, output: newOutput, isError: true }
    : { ...result, output: newOutput };
}

function gentleRevisionReminder(displayPath: string, cycles: number): string {
  return (
    `Convergence check: ${displayPath} has now entered post-verification revision round ${String(cycles)} in this turn.\n` +
    'Batch any remaining blocking fixes into a single MultiEdit/Write, verify once, and deliver. ' +
    'Do not spend additional rounds on minor aesthetic, spacing, color, or subjective micro-tweaks.'
  );
}

function strongRevisionReminder(displayPath: string, cycles: number): string {
  return (
    `Convergence warning: ${displayPath} has been revised across ${String(cycles)} post-verification rounds in this turn.\n` +
    'Repeated micro-edits after passing checks yield diminishing returns while consuming substantial time and context. ' +
    'Finish your current verification if needed and deliver the completed work immediately unless a critical functional or runtime failure remains; ' +
    'list any optional polish ideas briefly in your final reply instead of editing again.'
  );
}

function gentleVisualCycleReminder(round: number): string {
  return (
    `Visual verification round ${String(round)} complete.\n` +
    'If the concrete defect you fixed is resolved and no blocking issue remains ' +
    '(runtime error, blank render, severe clipping/overlap obscuring the subject, or broken controls), ' +
    'stop polishing and deliver now. Mention optional aesthetic tweaks briefly in your final reply instead of starting another edit-screenshot cycle. ' +
    'If a concrete blocking defect still remains, batch all remaining fixes into one MultiEdit/Write.'
  );
}

function strongVisualCycleReminder(round: number): string {
  return (
    `Convergence warning (visual verification round ${String(round)}): repeated screenshot-edit cycles yield diminishing returns and dramatically slow down delivery.\n` +
    'Stop further visual or cosmetic tweaking now unless a critical runtime failure or completely broken render exists, ' +
    'and present the finished deliverable to the user immediately.'
  );
}

function sequentialEditBatchHint(displayPath: string): string {
  return (
    `Efficiency note: ${displayPath} was edited via separate Edit calls across consecutive steps. ` +
    'When making multiple changes to the same file, combine them into a single MultiEdit call to save round-trips.'
  );
}

const PARALLEL_MEDIA_READ_HINT =
  'Efficiency note: read all needed screenshots in parallel within a single step instead of spreading ReadMediaFile calls across consecutive steps.';

/**
 * Detects diminishing-returns post-delivery polishing loops within a single
 * turn and appends concise, non-blocking `<system-reminder>` convergence nudges.
 *
 * Unlike Storm Breaker (which hard-blocks broken/identical mutations), this
 * guard never blocks legitimate edits or bug-fixing loops:
 * - Failed shell commands reset post-pass revision tracking so real debugging
 *   and TDD runs are unaffected.
 * - Pure read-only image analysis (without prior file mutations) never triggers
 *   visual polish reminders.
 * - At most one reminder is emitted per step to avoid noisy tool outputs.
 */
export class PolishConvergenceGuard {
  private currentStep = 0;
  private reminderEmittedInStep = false;
  private hasAnyFileMutation = false;
  private readonly files = new Map<string, FileIterationState>();

  // Visual inspection loop tracking (only active once a deliverable has been mutated).
  private visualInspectCycles = 0;
  private workDoneSinceLastVisualInspect = false;
  private lastVisualInspectStep = -1;
  private emittedParallelMediaHint = false;

  constructor(
    private readonly cwd = process.cwd(),
    private readonly pathClass: PathClass = process.platform === 'win32' ? 'win32' : 'posix',
    private readonly homeDir?: string,
  ) {}

  beginStep(_stepNumber?: number): void {
    // Use an internal monotonic counter instead of raw loop stepNumber so
    // overflow-compaction retries (which reset stepNumber to 1) never invert
    // lastMutatedStep / lastVisualInspectStep comparisons.
    this.currentStep += 1;
    this.reminderEmittedInStep = false;
  }

  /**
   * Reset post-pass revision and visual polish counters when an external
   * continuation (user steer, Stop hook, or SpecCritic omission) explicitly
   * asks for new work inside the same turn.
   */
  resetRevisionCycles(): void {
    for (const state of this.files.values()) {
      state.verifiedPassSinceLastMutation = false;
      state.postPassRevisionCycles = 0;
      state.consecutiveSingleEditSteps = 0;
    }
    this.visualInspectCycles = 0;
    this.workDoneSinceLastVisualInspect = false;
  }

  observe(
    toolName: string,
    args: unknown,
    result: ExecutableToolResult,
  ): ExecutableToolResult {
    if (FILE_MUTATING_TOOLS.has(toolName)) {
      return this.observeFileMutation(toolName, args, result);
    }
    if (toolName === 'ReadMediaFile') {
      return this.observeMediaRead(result);
    }
    if (toolName === 'Bash') {
      this.observeBash(args, result);
      return result;
    }
    if (toolName === 'Read' || toolName === 'ReadGroup') {
      this.resetConsecutiveSingleEdits();
    }
    return result;
  }

  private observeFileMutation(
    toolName: string,
    args: unknown,
    result: ExecutableToolResult,
  ): ExecutableToolResult {
    const rawPath = toolPath(args);
    const pathKey =
      rawPath === undefined
        ? undefined
        : normalizedPathKey(rawPath, this.cwd, this.pathClass, this.homeDir);
    if (result.isError === true) {
      // A failed write/edit (e.g. PostWriteReview syntax rejection) means the
      // next edit is a real fix, not a post-pass polish round.
      if (pathKey !== undefined) {
        const existing = this.files.get(pathKey);
        if (existing !== undefined) {
          existing.verifiedPassSinceLastMutation = false;
          existing.consecutiveSingleEditSteps = 0;
        }
      }
      return result;
    }
    if (rawPath === undefined || pathKey === undefined) return result;

    this.hasAnyFileMutation = true;
    this.workDoneSinceLastVisualInspect = true;

    let state = this.files.get(pathKey);
    if (state === undefined) {
      state = {
        displayPath: rawPath,
        lastMutatedStep: this.currentStep,
        verifiedPassSinceLastMutation: false,
        postPassRevisionCycles: 0,
        consecutiveSingleEditSteps: toolName === 'Edit' ? 1 : 0,
      };
      this.files.set(pathKey, state);
      return result;
    }

    if (state.lastMutatedStep === this.currentStep) {
      // Multiple edits to the same file in one parallel step count as one round.
      if (toolName !== 'Edit') state.consecutiveSingleEditSteps = 0;
      return result;
    }

    const wasPreviousStep = state.lastMutatedStep === this.currentStep - 1;
    const wasVerifiedPass = state.verifiedPassSinceLastMutation;
    if (wasVerifiedPass) {
      state.postPassRevisionCycles += 1;
      state.verifiedPassSinceLastMutation = false;
    }

    if (toolName === 'Edit' && wasPreviousStep && !wasVerifiedPass) {
      state.consecutiveSingleEditSteps += 1;
    } else if (toolName === 'Edit') {
      state.consecutiveSingleEditSteps = 1;
    } else {
      state.consecutiveSingleEditSteps = 0;
    }

    state.lastMutatedStep = this.currentStep;

    if (this.reminderEmittedInStep) return result;

    if (wasVerifiedPass && state.postPassRevisionCycles >= STRONG_REVISION_CYCLE_THRESHOLD) {
      this.reminderEmittedInStep = true;
      return appendReminder(
        result,
        strongRevisionReminder(state.displayPath, state.postPassRevisionCycles),
      );
    }
    if (wasVerifiedPass && state.postPassRevisionCycles === GENTLE_REVISION_CYCLE_THRESHOLD) {
      this.reminderEmittedInStep = true;
      return appendReminder(
        result,
        gentleRevisionReminder(state.displayPath, state.postPassRevisionCycles),
      );
    }
    if (
      toolName === 'Edit' &&
      CONSECUTIVE_EDIT_HINT_STREAKS.has(state.consecutiveSingleEditSteps)
    ) {
      this.reminderEmittedInStep = true;
      return appendReminder(result, sequentialEditBatchHint(state.displayPath));
    }

    return result;
  }

  private observeMediaRead(result: ExecutableToolResult): ExecutableToolResult {
    if (result.isError === true) return result;
    this.resetConsecutiveSingleEdits();
    if (!this.hasAnyFileMutation) return result;

    // Visual verification marks previously mutated files as inspected.
    for (const state of this.files.values()) {
      if (state.lastMutatedStep < this.currentStep) {
        state.verifiedPassSinceLastMutation = true;
      }
    }

    if (this.lastVisualInspectStep === this.currentStep) {
      // Additional parallel ReadMediaFile calls in the same step stay in the same round.
      return result;
    }

    const advancedCycle = this.workDoneSinceLastVisualInspect;
    const consecutiveMediaRead =
      !advancedCycle && this.lastVisualInspectStep === this.currentStep - 1;

    if (advancedCycle) {
      this.visualInspectCycles += 1;
      this.workDoneSinceLastVisualInspect = false;
    }
    this.lastVisualInspectStep = this.currentStep;

    if (this.reminderEmittedInStep) return result;

    if (advancedCycle && this.visualInspectCycles >= STRONG_VISUAL_CYCLE_THRESHOLD) {
      this.reminderEmittedInStep = true;
      return appendReminder(result, strongVisualCycleReminder(this.visualInspectCycles));
    }
    if (advancedCycle && this.visualInspectCycles === GENTLE_VISUAL_CYCLE_THRESHOLD) {
      this.reminderEmittedInStep = true;
      return appendReminder(result, gentleVisualCycleReminder(this.visualInspectCycles));
    }
    if (consecutiveMediaRead && !this.emittedParallelMediaHint) {
      this.emittedParallelMediaHint = true;
      this.reminderEmittedInStep = true;
      return appendReminder(result, PARALLEL_MEDIA_READ_HINT);
    }

    return result;
  }

  private observeBash(args: unknown, result: ExecutableToolResult): void {
    this.resetConsecutiveSingleEdits();
    const command = bashCommand(args);
    if (command === undefined) return;

    if (result.isError === true) {
      // A failing command means subsequent edits are bug fixes, not post-pass polish.
      for (const state of this.files.values()) {
        state.verifiedPassSinceLastMutation = false;
      }
      return;
    }

    const isVerify = isVerificationBashCommand(command);
    if (isVerify) {
      for (const state of this.files.values()) {
        if (state.lastMutatedStep < this.currentStep) {
          state.verifiedPassSinceLastMutation = true;
        }
      }
    }

    // Track non-readonly, non-verification Bash runs after the first visual
    // inspection so patch-via-python loops still count as new visual rounds
    // without falsely counting a second screenshot capture script as an edit.
    if (
      this.hasAnyFileMutation &&
      this.visualInspectCycles > 0 &&
      !isVerify &&
      !isPureReadOnlyShell(command)
    ) {
      this.workDoneSinceLastVisualInspect = true;
    }
  }

  private resetConsecutiveSingleEdits(): void {
    for (const state of this.files.values()) {
      state.consecutiveSingleEditSteps = 0;
    }
  }
}
