import { existsSync, readdirSync } from 'node:fs';
import { homedir } from 'node:os';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';
import * as vm from 'node:vm';
import { inflateSync } from 'node:zlib';
import { parseHTML } from 'linkedom';
import type { Browser, BrowserType } from 'playwright-core';

import { abortable } from './abort';
import { terminateProcessTreeByPid } from './spawn-command';

const MAX_CONCURRENT_HEADLESS_VALIDATIONS = 2;
const BROWSER_CLOSE_TIMEOUT_MS = 3_000;
const BROWSER_EXIT_GRACE_MS = 150;

let activeValidationSlots = 0;
const validationSlotWaiters: Array<() => void> = [];
const activeValidationBrowsers = new Set<Browser>();

async function acquireValidationSlot(signal?: AbortSignal): Promise<() => void> {
  signal?.throwIfAborted();
  if (activeValidationSlots < MAX_CONCURRENT_HEADLESS_VALIDATIONS) {
    activeValidationSlots += 1;
  } else {
    await new Promise<void>((resolve, reject) => {
      const onAcquire = (): void => {
        signal?.removeEventListener('abort', onAbort);
        resolve();
      };
      const onAbort = (): void => {
        const index = validationSlotWaiters.indexOf(onAcquire);
        if (index !== -1) validationSlotWaiters.splice(index, 1);
        reject(signal?.reason ?? new DOMException('Aborted', 'AbortError'));
      };
      validationSlotWaiters.push(onAcquire);
      signal?.addEventListener('abort', onAbort, { once: true });
    });
  }
  let released = false;
  return (): void => {
    if (released) return;
    released = true;
    const next = validationSlotWaiters.shift();
    if (next) {
      next();
    } else {
      activeValidationSlots = Math.max(0, activeValidationSlots - 1);
    }
  };
}

interface ClosableBrowserProcess {
  readonly pid?: number | undefined;
  readonly exitCode?: number | null | undefined;
  readonly signalCode?: NodeJS.Signals | null | undefined;
  kill?(signal?: NodeJS.Signals | number): boolean;
  once?(event: 'exit' | 'close', listener: () => void): unknown;
  off?(event: 'exit' | 'close', listener: () => void): unknown;
}

function isBrowserProcessAlive(proc: ClosableBrowserProcess | null | undefined): boolean {
  if (!proc) return false;
  return proc.exitCode === null && proc.signalCode === null;
}

async function waitForBrowserProcessExit(
  proc: ClosableBrowserProcess,
  timeoutMs: number,
): Promise<boolean> {
  if (!isBrowserProcessAlive(proc)) return true;
  if (typeof proc.once !== 'function') return false;
  return new Promise<boolean>((resolve) => {
    let settled = false;
    let timer: NodeJS.Timeout | undefined;
    const finish = (exited: boolean): void => {
      if (settled) return;
      settled = true;
      if (timer !== undefined) clearTimeout(timer);
      proc.off?.('exit', onExit);
      proc.off?.('close', onExit);
      resolve(exited);
    };
    const onExit = (): void => finish(true);
    proc.once?.('exit', onExit);
    proc.once?.('close', onExit);
    timer = setTimeout(() => finish(!isBrowserProcessAlive(proc)), timeoutMs);
    timer.unref();
  });
}

interface BrowserWithOptionalProcess {
  readonly process?: () => ClosableBrowserProcess | null;
}

/**
 * Forcefully close a Playwright Browser instance without tying teardown to an
 * already-aborted caller AbortSignal. If graceful `browser.close()` fails,
 * times out, or leaves the Chromium OS process alive, falls back to killing
 * the entire process tree by PID.
 */
export async function forceCloseBrowser(
  browser: Browser,
  closeTimeoutMs: number = BROWSER_CLOSE_TIMEOUT_MS,
): Promise<void> {
  activeValidationBrowsers.delete(browser);
  const browserWithProc = browser as unknown as BrowserWithOptionalProcess;
  const proc =
    typeof browserWithProc.process === 'function' ? browserWithProc.process() : null;
  const pid = proc?.pid;

  let closedCleanly = false;
  let timer: NodeJS.Timeout | undefined;
  const timeoutPromise = new Promise<void>((resolve) => {
    timer = setTimeout(resolve, closeTimeoutMs);
    timer.unref();
  });

  try {
    await Promise.race([
      Promise.resolve()
        .then(() => browser.close())
        .then(
          () => {
            closedCleanly = true;
          },
          () => {
            // Fall through to OS-level process-tree cleanup below.
          },
        ),
      timeoutPromise,
    ]);
  } finally {
    if (timer !== undefined) clearTimeout(timer);
  }

  // If graceful close succeeded, give the browser child process a brief grace
  // window to update its exitCode before invoking OS-level tree kill.
  if (closedCleanly && proc && isBrowserProcessAlive(proc)) {
    await waitForBrowserProcessExit(proc, BROWSER_EXIT_GRACE_MS);
  }

  const needsForceKill = !closedCleanly || isBrowserProcessAlive(proc);
  if (needsForceKill) {
    if (pid !== undefined && pid > 0) {
      await terminateProcessTreeByPid(pid).catch(() => false);
    }
    if (proc && isBrowserProcessAlive(proc)) {
      try {
        proc.kill?.('SIGKILL');
      } catch {
        // Best effort: process may already have exited.
      }
    }
  }
}

/**
 * Close and force-terminate every Playwright validation browser currently
 * tracked by self-healing runtime checks. Safe to call during session close
 * and desktop app shutdown.
 */
export async function closeAllValidationBrowsers(): Promise<void> {
  const browsers = Array.from(activeValidationBrowsers);
  activeValidationBrowsers.clear();
  await Promise.allSettled(browsers.map((browser) => forceCloseBrowser(browser)));
}

export interface TypeScriptRuntime {
  readonly ScriptTarget: { readonly Latest: number };
  readonly ScriptKind: { readonly JS: number };
  createSourceFile(
    filepath: string,
    code: string,
    target: number,
    setParentNodes: boolean,
    scriptKind?: number,
  ): {
    readonly parseDiagnostics?: readonly {
      readonly messageText: unknown;
      readonly start?: number | undefined;
    }[];
    getLineAndCharacterOfPosition(position: number): { readonly line: number; readonly character: number };
  };
  flattenDiagnosticMessageText(messageText: unknown, newLine: string): string;
}

let tsModule: TypeScriptRuntime | null | undefined;
let playwrightModule: PlaywrightRuntime | null | undefined;

// Keyframe capture schedule (ms from page load) for canvas animations.
// NOTE: the last entry intentionally sits *past* the point where most
// animations finish, so the auditor sees the terminal/end state — that is
// where uncleared-buffer ghosts, never-ending particle fields and leftover
// shapes show up. Capturing only up to ~15s misses that entire class of bugs.
export const RUNTIME_KEYFRAME_TIMES_MS = [0, 4000, 9000, 15000, 20000];
export const MAX_SELF_HEALING_SOURCE_BYTES = 256 * 1024;

export type HtmlRuntimeValidation =
  | { readonly status: 'passed' }
  | { readonly status: 'failed' }
  | {
      readonly status: 'skipped';
      readonly reason:
        | 'playwright-unavailable'
        | 'runtime-validation-error'
        | 'source-too-large';
      readonly detail: string | undefined;
    };

export type SyntaxValidation =
  | { readonly status: 'passed' }
  | { readonly status: 'failed' }
  | {
      readonly status: 'skipped';
      readonly reason:
        | 'typescript-unavailable'
        | 'syntax-validation-error'
        | 'source-too-large';
      readonly detail: string | undefined;
    };

export interface FileValidationResult {
  readonly error: string | null;
  readonly syntax: SyntaxValidation | undefined;
  readonly runtime: HtmlRuntimeValidation | undefined;
  readonly screenshots: string[] | undefined;
  readonly keyframeTimesMs: number[] | undefined;
  /**
   * True only when every captured keyframe is a nearly uniform image (blank
   * page or full-screen loading veil). Callers should treat the visual review
   * as inconclusive in that case instead of rejecting the file.
   */
  readonly framesNearlyBlank?: boolean | undefined;
}

const PNG_SIGNATURE = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
/** A frame counts as blank when >=99.5% of sampled pixels share one color. */
export const BLANK_FRAME_UNIFORM_SHARE = 0.995;

/**
 * Decode a non-interlaced 8-bit PNG and report whether it is a single flat
 * color. Sampling is quantized to a 5-bit-per-channel 64x64 grid, so the cost
 * is bounded regardless of screenshot size. Returns null when the PNG uses an
 * unsupported layout, letting callers distinguish "not blank" from "unknown".
 */
export function isNearlyUniformPng(
  png: Buffer,
  uniformShare: number = BLANK_FRAME_UNIFORM_SHARE,
): boolean | null {
  if (png.length < 8 || !png.subarray(0, 8).equals(PNG_SIGNATURE)) return null;

  let offset = 8;
  let width = 0;
  let height = 0;
  let bitDepth = 0;
  let colorType = 0;
  let interlace = 0;
  const idat: Buffer[] = [];
  while (offset + 8 <= png.length) {
    const length = png.readUInt32BE(offset);
    const type = png.toString('latin1', offset + 4, offset + 8);
    const data = png.subarray(offset + 8, offset + 8 + length);
    if (type === 'IHDR') {
      if (data.length < 13) return null;
      width = data.readUInt32BE(0);
      height = data.readUInt32BE(4);
      bitDepth = data[8] ?? 0;
      colorType = data[9] ?? 0;
      interlace = data[12] ?? 0;
    } else if (type === 'IDAT') {
      idat.push(data);
    } else if (type === 'IEND') {
      break;
    }
    offset += 12 + length;
  }

  const channels =
    colorType === 6 ? 4 : colorType === 2 ? 3 : colorType === 4 ? 2 : colorType === 0 ? 1 : 0;
  if (width <= 0 || height <= 0 || bitDepth !== 8 || interlace !== 0 || channels === 0) {
    return null;
  }
  // Screenshots are ~1200x800; refuse absurd dimensions instead of allocating.
  if (width > 8000 || height > 8000) return null;

  const stride = width * channels;
  let raw: Buffer;
  try {
    raw = inflateSync(Buffer.concat(idat), {
      maxOutputLength: (stride + 1) * height,
    });
  } catch {
    return null;
  }
  if (raw.length < (stride + 1) * height) return null;

  // Undo PNG scanline filters in place so pixels can be sampled.
  const pixels = Buffer.alloc(stride * height);
  let cursor = 0;
  for (let y = 0; y < height; y += 1) {
    const filter = raw[cursor] ?? 0;
    cursor += 1;
    const lineStart = cursor;
    const outStart = y * stride;
    const prevStart = outStart - stride;
    for (let x = 0; x < stride; x += 1) {
      const value = raw[lineStart + x] ?? 0;
      const left = x >= channels ? (pixels[outStart + x - channels] ?? 0) : 0;
      const up = y > 0 ? (pixels[prevStart + x] ?? 0) : 0;
      const upLeft = y > 0 && x >= channels ? (pixels[prevStart + x - channels] ?? 0) : 0;
      let restored: number;
      switch (filter) {
        case 0:
          restored = value;
          break;
        case 1:
          restored = value + left;
          break;
        case 2:
          restored = value + up;
          break;
        case 3:
          restored = value + ((left + up) >> 1);
          break;
        case 4: {
          const estimate = left + up - upLeft;
          const dLeft = Math.abs(estimate - left);
          const dUp = Math.abs(estimate - up);
          const dUpLeft = Math.abs(estimate - upLeft);
          restored =
            value + (dLeft <= dUp && dLeft <= dUpLeft ? left : dUp <= dUpLeft ? up : upLeft);
          break;
        }
        default:
          return null;
      }
      pixels[outStart + x] = restored & 0xff;
    }
    cursor += stride;
  }

  const stepX = Math.max(1, Math.floor(width / 64));
  const stepY = Math.max(1, Math.floor(height / 64));
  const counts = new Map<number, number>();
  let sampled = 0;
  for (let y = 0; y < height; y += stepY) {
    for (let x = 0; x < width; x += stepX) {
      const i = y * stride + x * channels;
      const r = pixels[i] ?? 0;
      const g = channels >= 3 ? (pixels[i + 1] ?? 0) : r;
      const b = channels >= 3 ? (pixels[i + 2] ?? 0) : r;
      const key = ((r >> 3) << 10) | ((g >> 3) << 5) | (b >> 3);
      counts.set(key, (counts.get(key) ?? 0) + 1);
      sampled += 1;
    }
  }
  if (sampled === 0) return null;
  let top = 0;
  for (const count of counts.values()) {
    if (count > top) top = count;
  }
  return top / sampled >= uniformShare;
}

interface SyntaxCheckResult {
  readonly error: string | null;
  readonly syntax: SyntaxValidation;
}

export interface HtmlRuntimeValidationOptions {
  readonly loadPlaywright?: (() => Promise<PlaywrightRuntime | null>) | undefined;
  readonly captureScreenshots?: boolean | undefined;
  readonly signal?: AbortSignal | undefined;
}

export interface SyntaxValidationOptions {
  readonly loadTypeScript?: (() => Promise<TypeScriptRuntime | null>) | undefined;
  readonly signal?: AbortSignal | undefined;
}

export interface FileValidationOptions {
  readonly loadPlaywright?: (() => Promise<PlaywrightRuntime | null>) | undefined;
  readonly loadTypeScript?: (() => Promise<TypeScriptRuntime | null>) | undefined;
  readonly captureScreenshots?: boolean | undefined;
  readonly signal?: AbortSignal | undefined;
}

export interface PlaywrightRuntime {
  readonly chromium: BrowserType;
}

function awaitWithSignal<T>(promise: Promise<T>, signal: AbortSignal | undefined): Promise<T> {
  return signal === undefined ? promise : abortable(promise, signal);
}

async function sleepWithSignal(ms: number, signal: AbortSignal | undefined): Promise<void> {
  let timer!: NodeJS.Timeout;
  const sleep = new Promise<void>((resolve) => {
    timer = setTimeout(resolve, ms);
  });
  try {
    await awaitWithSignal(sleep, signal);
  } finally {
    clearTimeout(timer);
  }
}

// Lazy dynamic imports for optional dependencies
async function getTs() {
  if (tsModule === undefined) {
    try {
      tsModule = (await import('typescript')) as unknown as TypeScriptRuntime;
    } catch {
      tsModule = null;
    }
  }
  return tsModule;
}

// Prefer the full `playwright` package; fall back to `playwright-core` (which
// ships no browser binaries — we locate a cached chromium ourselves).
async function getPlaywright() {
  if (playwrightModule === undefined) {
    try {
      // @ts-ignore
      playwrightModule = await import('playwright');
    } catch {
      try {
        // @ts-ignore
        playwrightModule = await import('playwright-core');
      } catch {
        playwrightModule = null;
      }
    }
  }
  return playwrightModule;
}

function playwrightCacheDir(): string {
  const fromEnv = process.env['PLAYWRIGHT_BROWSERS_PATH'];
  if (fromEnv && fromEnv !== '0') return fromEnv;
  const home = homedir();
  switch (process.platform) {
    case 'win32':
      return join(process.env['LOCALAPPDATA'] || join(home, 'AppData', 'Local'), 'ms-playwright');
    case 'darwin':
      return join(home, 'Library', 'Caches', 'ms-playwright');
    default:
      return join(home, '.cache', 'ms-playwright');
  }
}

function chromiumRelPaths(): string[] {
  switch (process.platform) {
    case 'win32':
      return ['chrome-win64/chrome.exe', 'chrome-win/chrome.exe'];
    case 'darwin':
      return ['chrome-mac/Chromium.app/Contents/MacOS/Chromium'];
    default:
      return ['chrome-linux/chrome'];
  }
}

function headlessShellRelPaths(): string[] {
  switch (process.platform) {
    case 'win32':
      return ['chrome-headless-shell-win64/chrome-headless-shell.exe'];
    case 'darwin':
      return ['chrome-headless-shell-mac/chrome-headless-shell'];
    default:
      return ['chrome-headless-shell-linux/chrome-headless-shell'];
  }
}

// Locate a chromium executable in the Playwright browser cache so runtime
// validation works with `playwright-core` (no bundled browser). Returns
// undefined if none is found — callers must degrade gracefully.
export function resolveChromiumExecutable(): string | undefined {
  const cacheDir = playwrightCacheDir();
  let entries: string[];
  try {
    entries = readdirSync(cacheDir);
  } catch {
    return undefined;
  }
  const revisionOf = (name: string) => parseInt(name.split('-').pop() || '0', 10) || 0;
  const pick = (prefix: string, rels: string[]): string | undefined => {
    const dirs = entries
      .filter((e) => e.startsWith(prefix))
      .sort((a, b) => revisionOf(b) - revisionOf(a)); // newest revision first
    for (const dir of dirs) {
      for (const rel of rels) {
        const candidate = join(cacheDir, dir, ...rel.split('/'));
        if (existsSync(candidate)) return candidate;
      }
    }
    return undefined;
  };
  // Full chromium gives the most faithful render; headless shell is a fallback.
  return pick('chromium-', chromiumRelPaths()) || pick('chromium_headless_shell-', headlessShellRelPaths());
}

export function cleanStack(stack: string | undefined, filepath: string): string {
  if (!stack) return '';
  const basename = filepath.split(/[/\\]/).pop() || filepath;
  const pathVariants = stackPathVariants(filepath);
  const lines = stack.split('\n');
  const cleanedLines: string[] = [];

  for (const line of lines) {
    if (
      line.includes('node:internal') ||
      line.includes('node_modules') ||
      line.includes('chrome-extension://') ||
      line.includes('__playwright_')
    ) {
      continue;
    }
    // Remove absolute paths and file:// wrappers for cleaner, token-efficient output
    let cleaned = line;
    for (const pathVariant of pathVariants) {
      cleaned = cleaned.replaceAll(pathVariant, basename);
    }
    cleaned = cleaned.replace(/file:\/\/\/[A-Za-z]:\/[^)]+\//g, '');
    cleaned = cleaned.replace(/[A-Za-z]:\\[^)]+\\/g, '');
    cleanedLines.push(cleaned);
  }
  return cleanedLines.join('\n');
}

function stackPathVariants(filepath: string): string[] {
  const normalized = filepath.replaceAll('\\', '/');
  const encoded = normalized
    .split('/')
    .map((segment) => (/^[A-Za-z]:$/u.test(segment) ? segment : encodeURIComponent(segment)))
    .join('/');
  const variants = new Set([filepath, normalized]);

  if (/^[A-Za-z]:\//u.test(normalized)) {
    variants.add(`file:///${normalized}`);
    variants.add(`file:///${encoded}`);
  } else if (normalized.startsWith('//')) {
    variants.add(`file:${normalized}`);
    variants.add(`file:${encoded}`);
  } else if (normalized.startsWith('/')) {
    variants.add(`file://${normalized}`);
    variants.add(`file://${encoded}`);
  }

  return [...variants]
    .filter((variant) => variant.length > 0)
    .sort((a, b) => b.length - a.length);
}

export function extractLineNumber(stack: string | undefined, filepath: string): number | null {
  if (!stack) return null;
  const basename = filepath.split(/[/\\]/).pop();
  if (!basename) return null;
  const escaped = basename.replace(/[-/\\^$*+?.()|[\]{}]/g, '\\$&');
  const regex = new RegExp(`${escaped}:(\\d+)`);
  const match = stack.match(regex);
  if (match && match[1]) {
    return parseInt(match[1], 10);
  }
  return null;
}

export function getCodeContext(code: string, lineNum: number, range = 3): string {
  const lines = code.split('\n');
  const start = Math.max(0, lineNum - 1 - range);
  const end = Math.min(lines.length, lineNum - 1 + range + 1);
  const snippetLines: string[] = [];
  for (let i = start; i < end; i++) {
    const lineNo = i + 1;
    const marker = lineNo === lineNum ? ' >>> ' : '     ';
    snippetLines.push(`${marker}${lineNo} | ${lines[i]}`);
  }
  return snippetLines.join('\n');
}

export function validateJavaScript(code: string, filepath: string): string | null {
  try {
    new vm.Script(code, { filename: filepath });
  } catch (err: any) {
    const line = extractLineNumber(err.stack, filepath);
    const context = line ? `\n\nContext around line ${line}:\n${getCodeContext(code, line)}` : '';
    const cleanedStack = cleanStack(err.stack, filepath);
    return `JavaScript syntax error: ${err.message}\n${cleanedStack}${context}`;
  }
  return null;
}

/** V8 messages that mean "this is module-goal syntax", not a real error.
 *  `vm.Script` only parses the script goal, so import/export/import.meta and
 *  top-level await always throw there even when the code is a valid module. */
const MODULE_GOAL_ERROR_RE =
  /Cannot use import statement outside a module|Cannot use 'import\.meta' outside a module|Unexpected token 'export'|await is only valid in async function/;

/**
 * Validate module-goal JavaScript. `vm.Script` cannot parse import/export
 * (and `vm.SourceTextModule` needs a runtime flag), so this uses the
 * TypeScript parser. The public compatibility wrapper fails open, while the
 * evidence-aware path preserves whether validation was skipped.
 */
export async function validateJavaScriptModule(
  code: string,
  filepath: string,
): Promise<string | null> {
  return (await validateJavaScriptModuleWithEvidence(code, filepath)).error;
}

async function validateJavaScriptModuleWithEvidence(
  code: string,
  filepath: string,
  options: SyntaxValidationOptions = {},
): Promise<SyntaxCheckResult> {
  const ts = await awaitWithSignal((options.loadTypeScript ?? getTs)(), options.signal);
  options.signal?.throwIfAborted();
  if (!ts) {
    return skippedSyntaxValidation('typescript-unavailable', undefined);
  }
  try {
    const sourceFile = ts.createSourceFile(
      filepath,
      code,
      ts.ScriptTarget.Latest,
      true,
      ts.ScriptKind.JS,
    );
    const diagnostics = sourceFile.parseDiagnostics;
    if (diagnostics && diagnostics.length > 0) {
      const first = diagnostics[0]!;
      const message = ts.flattenDiagnosticMessageText(first.messageText, '\n');
      const position = first.start !== undefined
        ? sourceFile.getLineAndCharacterOfPosition(first.start)
        : null;
      const lineNum = position ? position.line + 1 : null;
      const lineStr = position ? ` at line ${position.line + 1}, col ${position.character + 1}` : '';
      const context = lineNum ? `\n\nContext around line ${lineNum}:\n${getCodeContext(code, lineNum)}` : '';
      return completedSyntaxValidation(
        `JavaScript syntax error: ${message}${lineStr}${context}`,
      );
    }
  } catch (error: unknown) {
    return skippedSyntaxValidation('syntax-validation-error', errorDetail(error));
  }
  return completedSyntaxValidation(null);
}

/**
 * Validate a `.js` file whose parse goal is ambiguous (script vs module —
 * depends on the nearest package.json `type`, which we do not resolve).
 * Try the script goal first; when the only complaint is module-goal syntax
 * (import/export/import.meta/top-level await), re-validate as a module so
 * plain ESM `.js` files stop being flagged as broken.
 */
export async function validateJavaScriptAuto(
  code: string,
  filepath: string,
): Promise<string | null> {
  return (await validateJavaScriptAutoWithEvidence(code, filepath)).error;
}

async function validateJavaScriptAutoWithEvidence(
  code: string,
  filepath: string,
  options: SyntaxValidationOptions = {},
): Promise<SyntaxCheckResult> {
  const scriptError = validateJavaScript(code, filepath);
  if (scriptError === null) return completedSyntaxValidation(null);
  if (MODULE_GOAL_ERROR_RE.test(scriptError)) {
    return validateJavaScriptModuleWithEvidence(code, filepath, options);
  }
  return completedSyntaxValidation(scriptError);
}

export async function validateTypeScript(code: string, filepath: string): Promise<string | null> {
  return (await validateTypeScriptWithEvidence(code, filepath)).error;
}

async function validateTypeScriptWithEvidence(
  code: string,
  filepath: string,
  options: SyntaxValidationOptions = {},
): Promise<SyntaxCheckResult> {
  const ts = await awaitWithSignal((options.loadTypeScript ?? getTs)(), options.signal);
  options.signal?.throwIfAborted();
  if (!ts) {
    return skippedSyntaxValidation('typescript-unavailable', undefined);
  }
  try {
    const sourceFile = ts.createSourceFile(filepath, code, ts.ScriptTarget.Latest, true);
    const diagnostics = sourceFile.parseDiagnostics;
    if (diagnostics && diagnostics.length > 0) {
      const first = diagnostics[0]!;
      const message = ts.flattenDiagnosticMessageText(first.messageText, '\n');
      const position = first.start !== undefined
        ? sourceFile.getLineAndCharacterOfPosition(first.start)
        : null;
      const lineNum = position ? position.line + 1 : null;
      const lineStr = position ? ` at line ${position.line + 1}, col ${position.character + 1}` : '';
      const context = lineNum ? `\n\nContext around line ${lineNum}:\n${getCodeContext(code, lineNum)}` : '';
      return completedSyntaxValidation(
        `TypeScript syntax error: ${message}${lineStr}${context}`,
      );
    }
  } catch (error: unknown) {
    return skippedSyntaxValidation('syntax-validation-error', errorDetail(error));
  }
  return completedSyntaxValidation(null);
}

/** JavaScript MIME types that mark a classic script per the HTML spec. */
const JS_MIME_TYPE_RE = /^(?:text|application)\/(?:x-)?(?:java|ecma)script$/;

type ScriptBlockKind = 'classic' | 'module' | 'typescript' | 'data';

/**
 * Classify a `<script>` element by its `type`/`lang` attributes the way a
 * browser would. Anything that is not JavaScript or TypeScript — importmap,
 * speculationrules, application/json, ld+json, inline templates — is a DATA
 * BLOCK the browser never executes, and must not be parsed as JS. Doing so
 * used to reject every valid page using import maps with
 * "Unexpected token ':'".
 */
function classifyScriptBlock(script: {
  getAttribute(name: string): string | null;
}): ScriptBlockKind {
  if (script.getAttribute('lang') === 'ts') return 'typescript';
  const type = (script.getAttribute('type') ?? '').trim().toLowerCase();
  if (type === 'text/typescript') return 'typescript';
  if (type === '' || JS_MIME_TYPE_RE.test(type)) return 'classic';
  if (type === 'module') return 'module';
  return 'data';
}

export async function validateHtmlScripts(html: string, filepath: string): Promise<string | null> {
  return (await validateHtmlScriptsWithEvidence(html, filepath)).error;
}

async function validateHtmlScriptsWithEvidence(
  html: string,
  filepath: string,
  options: SyntaxValidationOptions = {},
): Promise<SyntaxCheckResult> {
  let skippedValidation: SyntaxValidation | undefined;
  try {
    const { document } = parseHTML(html);
    const scripts = document.querySelectorAll('script');
    for (const script of scripts) {
      if (script.hasAttribute('src')) continue;
      const kind = classifyScriptBlock(script);
      if (kind === 'data') continue;
      const code = script.textContent || '';
      const result =
        kind === 'typescript'
          ? await validateTypeScriptWithEvidence(code, filepath, options)
          : kind === 'module'
            ? await validateJavaScriptModuleWithEvidence(code, filepath, options)
            : completedSyntaxValidation(validateJavaScript(code, filepath));
      const error = result.error;
      if (error) {
        // Adjust local line numbers to be absolute line numbers relative to the parent HTML file
        const byteOffset = html.indexOf(code);
        const lineOffset = byteOffset !== -1 ? html.slice(0, byteOffset).split('\n').length - 1 : 0;

        const basename = filepath.split(/[/\\]/).pop() || '';
        const escaped = basename.replace(/[-/\\^$*+?.()|[\]{}]/g, '\\$&');
        const regexLine = new RegExp(`${escaped}:(\\d+)`, 'g');

        let adjustedError = error;
        const match = error.match(new RegExp(`${escaped}:(\\d+)`));
        let absoluteLineNum: number | null = null;
        if (match && match[1]) {
          const localLine = parseInt(match[1], 10);
          absoluteLineNum = localLine + lineOffset;
          adjustedError = adjustedError.replace(regexLine, `${basename}:${absoluteLineNum}`);
        }

        const tsMatch = error.match(/at line (\d+)/);
        if (tsMatch && tsMatch[1]) {
          const localLine = parseInt(tsMatch[1], 10);
          absoluteLineNum = localLine + lineOffset;
          adjustedError = adjustedError.replace(/at line \d+/, `at line ${absoluteLineNum}`);
        }

        const contextIndex = adjustedError.indexOf('\n\nContext around line');
        if (contextIndex !== -1) {
          adjustedError = adjustedError.substring(0, contextIndex);
        }

        const context = absoluteLineNum
          ? `\n\nContext around line ${absoluteLineNum} of HTML:\n${getCodeContext(html, absoluteLineNum)}`
          : '';

        return completedSyntaxValidation(
          `HTML Script block error: ${adjustedError}${context}`,
        );
      }
      if (result.syntax.status === 'skipped' && skippedValidation === undefined) {
        skippedValidation = result.syntax;
      }
    }
  } catch (error: unknown) {
    return completedSyntaxValidation(`HTML parse error: ${errorDetail(error)}`);
  }
  return {
    error: null,
    syntax: skippedValidation ?? { status: 'passed' },
  };
}

export async function validateHtmlRuntime(
  filepath: string,
  content: string,
  options: HtmlRuntimeValidationOptions = {},
): Promise<FileValidationResult> {
  const playwright = await awaitWithSignal(
    (options.loadPlaywright ?? getPlaywright)(),
    options.signal,
  );
  options.signal?.throwIfAborted();
  if (!playwright) {
    return {
      error: null,
      syntax: undefined,
      runtime: {
        status: 'skipped',
        reason: 'playwright-unavailable',
        detail: undefined,
      },
      screenshots: undefined,
      keyframeTimesMs: undefined,
    };
  }
  const releaseSlot = await acquireValidationSlot(options.signal);
  let browser: Browser | undefined;
  try {
    options.signal?.throwIfAborted();
    const executablePath = resolveChromiumExecutable();
    const launchPromise = playwright.chromium.launch({
      headless: true,
      executablePath,
    });
    void launchPromise.then(
      (lateBrowser) => {
        if (options.signal?.aborted === true && browser !== lateBrowser) {
          void forceCloseBrowser(lateBrowser);
        }
      },
      () => {},
    );
    const launchedBrowser = await awaitWithSignal(launchPromise, options.signal);
    browser = launchedBrowser;
    activeValidationBrowsers.add(launchedBrowser);
    options.signal?.throwIfAborted();
    const context = await awaitWithSignal(
      launchedBrowser.newContext({ viewport: { width: 1200, height: 800 } }),
      options.signal,
    );
    const page = await awaitWithSignal(context.newPage(), options.signal);

    const errorsMap = new Map<string, number>();
    const registerError = (msg: string) => {
      const cleaned = cleanStack(msg, filepath);
      errorsMap.set(cleaned, (errorsMap.get(cleaned) || 0) + 1);
    };

    page.on('pageerror', (exception) => {
      registerError(`Uncaught Page Exception: ${exception.message}\n${exception.stack || ''}`);
    });
    page.on('console', (msg) => {
      if (msg.type() === 'error') {
        registerError(`Browser console.error: ${msg.text()}`);
      }
    });

    const fileUrl = pathToFileURL(filepath).href;
    await awaitWithSignal(
      page.goto(fileUrl, { waitUntil: 'load', timeout: 5000 }),
      options.signal,
    );
    // `load` fires before CDN bundles, fonts and module graphs settle. Give the
    // page a short quiet-network window so checks do not run mid-boot.
    await awaitWithSignal(
      page.waitForLoadState('networkidle', { timeout: 2000 }).catch(() => {}),
      options.signal,
    );

    const captureScreenshots = options.captureScreenshots !== false;
    const isCanvasAnimation =
      content.includes('<canvas') &&
      (content.includes('requestAnimationFrame') || content.includes('getContext'));

    let screenshots: string[] | undefined;
    let keyframeTimesMs: number[] | undefined;
    let framesNearlyBlank: boolean | undefined;

    if (captureScreenshots) {
      screenshots = [];
      if (isCanvasAnimation) {
        let lastAt = 0;
        for (const at of RUNTIME_KEYFRAME_TIMES_MS) {
          const wait = at - lastAt;
          lastAt = at;
          if (wait > 0) await sleepWithSignal(wait, options.signal);
          const buf = await awaitWithSignal(page.screenshot({ type: 'png' }), options.signal);
          screenshots.push(buf.toString('base64'));
        }
      } else {
        await sleepWithSignal(2000, options.signal);
        const buf = await awaitWithSignal(page.screenshot({ type: 'png' }), options.signal);
        screenshots.push(buf.toString('base64'));
      }

      keyframeTimesMs = isCanvasAnimation ? [...RUNTIME_KEYFRAME_TIMES_MS] : [2000];

      // A canvas that renders the same flat color at every keyframe is almost
      // always blank or still covered by a loading veil. That is not evidence of
      // a defect the model should "fix", so mark it inconclusive for callers.
      const blankVerdicts = isCanvasAnimation
        ? screenshots.map((shot) => isNearlyUniformPng(Buffer.from(shot, 'base64')))
        : [];
      framesNearlyBlank =
        blankVerdicts.length > 0 && blankVerdicts.every((verdict) => verdict === true);
    } else {
      await sleepWithSignal(800, options.signal);
    }

    if (errorsMap.size > 0) {
      const formattedErrors: string[] = [];
      let snippetInjected = false;
      let snippetText = '';

      const uniqueErrors = Array.from(errorsMap.entries()).slice(0, 5);
      for (const [errText, count] of uniqueErrors) {
        const countStr = count > 1 ? ` (occurred ${count} times)` : '';
        const truncatedText = errText.length > 1000 ? errText.substring(0, 997) + '...' : errText;
        formattedErrors.push(`${truncatedText}${countStr}`);

        if (!snippetInjected) {
          const line = extractLineNumber(errText, filepath);
          if (line) {
            snippetText = `\n\nContext around line ${line}:\n${getCodeContext(content, line)}`;
            snippetInjected = true;
          }
        }
      }

      return {
        error: `Headless Playwright captured runtime errors:\n${formattedErrors.join('\n')}${snippetText}`,
        syntax: undefined,
        runtime: { status: 'failed' },
        screenshots,
        keyframeTimesMs,
        framesNearlyBlank,
      };
    }
    return {
      error: null,
      syntax: undefined,
      runtime: { status: 'passed' },
      screenshots,
      keyframeTimesMs,
      framesNearlyBlank,
    };
  } catch (error: unknown) {
    if (options.signal?.aborted === true) options.signal.throwIfAborted();
    return {
      error: null,
      syntax: undefined,
      runtime: {
        status: 'skipped',
        reason: 'runtime-validation-error',
        detail: error instanceof Error ? error.message : String(error),
      },
      screenshots: undefined,
      keyframeTimesMs: undefined,
    };
  } finally {
    if (browser) {
      await forceCloseBrowser(browser);
    }
    releaseSlot();
    if (options.signal?.aborted === true) options.signal.throwIfAborted();
  }
}

export async function validateFileSyntaxWithScreenshots(
  filepath: string,
  content: string,
  options: FileValidationOptions = {},
): Promise<FileValidationResult> {
  options.signal?.throwIfAborted();
  const ext = filepath.split('.').pop()?.toLowerCase();
  const sourceBytes = Buffer.byteLength(content, 'utf8');
  if (sourceBytes > MAX_SELF_HEALING_SOURCE_BYTES) {
    const detail =
      `Source is ${String(sourceBytes)} bytes; automatic validation is limited to ` +
      `${String(MAX_SELF_HEALING_SOURCE_BYTES)} bytes.`;
    const validatesSyntax =
      ext === 'js' ||
      ext === 'mjs' ||
      ext === 'cjs' ||
      ext === 'ts' ||
      ext === 'mts' ||
      ext === 'cts' ||
      ext === 'html' ||
      ext === 'htm';
    const validatesRuntime = ext === 'html' || ext === 'htm';
    return {
      error: null,
      syntax: validatesSyntax
        ? { status: 'skipped', reason: 'source-too-large', detail }
        : undefined,
      runtime: validatesRuntime
        ? { status: 'skipped', reason: 'source-too-large', detail }
        : undefined,
      screenshots: undefined,
      keyframeTimesMs: undefined,
    };
  }
  if (ext === 'js') {
    // Ambiguous goal: plain ESM `.js` is everywhere, so auto-detect.
    return staticValidationResult(
      await validateJavaScriptAutoWithEvidence(content, filepath, options),
    );
  }
  if (ext === 'mjs') {
    return staticValidationResult(
      await validateJavaScriptModuleWithEvidence(content, filepath, options),
    );
  }
  if (ext === 'cjs') {
    return staticValidationResult(completedSyntaxValidation(validateJavaScript(content, filepath)));
  }
  if (ext === 'ts' || ext === 'mts' || ext === 'cts') {
    return staticValidationResult(await validateTypeScriptWithEvidence(content, filepath, options));
  }
  if (ext === 'html' || ext === 'htm') {
    const htmlValidation = await validateHtmlScriptsWithEvidence(content, filepath, options);
    options.signal?.throwIfAborted();
    if (htmlValidation.error) return staticValidationResult(htmlValidation);
    return {
      ...(await validateHtmlRuntime(filepath, content, options)),
      syntax: htmlValidation.syntax,
    };
  }
  return {
    error: null,
    syntax: undefined,
    runtime: undefined,
    screenshots: undefined,
    keyframeTimesMs: undefined,
  };
}

export async function validateFileSyntax(filepath: string, content: string): Promise<string | null> {
  const res = await validateFileSyntaxWithScreenshots(filepath, content);
  return res.error;
}

function completedSyntaxValidation(error: string | null): SyntaxCheckResult {
  return {
    error,
    syntax: { status: error === null ? 'passed' : 'failed' },
  };
}

function skippedSyntaxValidation(
  reason: Extract<SyntaxValidation, { status: 'skipped' }>['reason'],
  detail: string | undefined,
): SyntaxCheckResult {
  return {
    error: null,
    syntax: { status: 'skipped', reason, detail },
  };
}

function staticValidationResult(result: SyntaxCheckResult): FileValidationResult {
  return {
    error: result.error,
    syntax: result.syntax,
    runtime: undefined,
    screenshots: undefined,
    keyframeTimesMs: undefined,
  };
}

function errorDetail(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}
