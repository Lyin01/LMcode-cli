/**
 * GlobTool — file pattern matching.
 *
 * Finds files matching a glob pattern, returned sorted by modification
 * time (most recent first). Uses `jian.glob`.
 *
 * Output convention: `content` shown to the LLM is relativized to the
 * search base to save tokens; `output.paths` keeps absolute paths so
 * downstream Read/Edit can consume them directly.
 *
 * Safety rails:
 *   - Pure-wildcard patterns (nothing but `*` / `?` / `/`) are rejected
 *     because they have no literal anchor — they would enumerate every
 *     file under the search root and exhaust the caller's context on
 *     large trees. Examples: `**`, `** / *`, `** / **`, `* / *`.
 *     Constrained patterns (with any literal anchor such as an extension
 *     or subdirectory) are allowed — the literal bounds the result set.
 *   - Patterns using brace expansion (`{a,b,c}`) are expanded up-front into
 *     one concrete pattern per alternative, because the underlying
 *     `_globWalk` treats `{` / `}` as literals. Each alternative is then
 *     globbed and the results merged (deduplicated, sorted by mtime).
 *   - `path` is validated by `resolvePathAccess` in strict mode. Explicit
 *     paths must be absolute and within the workspace roots.
 *   - match count is capped at `MAX_MATCHES`; a separate `YIELD_SAFETY_CAP`
 *     (MAX_MATCHES × 2) on the raw yield stream is a secondary belt that
 *     still terminates the stream if the jian layer's own symlink-cycle
 *     detection were ever absent or bypassed. Primary cycle defense lives
 *     in `packages/jian/src/local.ts:_globWalk` via a path-local visited
 *     inode set.
 */

import type { Jian } from '@lmcode-cli/jian';
import { normalize } from 'pathe';
import { z } from 'zod';

import type { BuiltinTool } from '../../../agent/tool';
import { ToolAccesses } from '../../../loop/tool-access';
import type { ExecutableToolResult, ToolExecution } from '../../../loop/types';
import { resolveRealPathAccessPath } from '../../policies/path-access';
import type { PathClass } from '../../policies/path-access';
import { toInputJsonSchema } from '../../support/input-schema';
import { listDirectory } from '../../support/list-directory';
import { literalRulePattern, matchesGlobRuleSubject } from '../../support/rule-match';
import type { WorkspaceConfig } from '../../support/workspace';
import GLOB_DESCRIPTION from './glob.md';

export const GlobInputSchema = z.object({
  pattern: z.string().describe('Glob pattern to match files/directories.'),
  path: z
    .string()
    .optional()
    .describe(
      'Absolute path to the directory to search in. Defaults to the current working directory.',
    ),
  include_dirs: z
    .boolean()
    .default(true)
    .optional()
    .describe(
      'Whether to include directories in results. Defaults to true. Set false to return only files.',
    ),
});

export type GlobInput = z.Infer<typeof GlobInputSchema>;

export const MAX_MATCHES = 1000;

/**
 * Upper bound on the number of concrete patterns a single braced pattern may
 * expand to. Guards against a pathological pattern (e.g. many `{a,b}` groups)
 * producing an exponential pattern list; realistic patterns expand to a
 * handful.
 */
export const MAX_BRACE_PATTERNS = 100;

/**
 * Path-shape hint appended to the tool description only on a Windows
 * (`win32` path class) backend. The `path` argument accepts both native
 * Windows paths and POSIX-style paths, but matched paths come back in
 * Windows backslash form — a command run through Bash must convert them
 * to forward slashes first. Injected conditionally so non-Windows
 * sessions are not shown a hint that does not apply to them.
 */
export const WINDOWS_PATH_HINT =
  '\n\nWindows note: the `path` argument accepts both Windows paths ' +
  '(e.g. `C:\\Users\\foo`) and POSIX-style paths (e.g. `/c/Users/foo`). Matched paths are ' +
  'returned in Windows backslash form; convert them to forward slashes before ' +
  'using them in a Bash command.';

// POSIX mode bits — same constants used by JianPath.isDir (packages/jian/src/path.ts:199).
const S_IFMT = 0o170000;
const S_IFDIR = 0o040000;

/**
 * Tool-level description shown to the LLM at tool declaration time.
 * Tells the model — before any round-trip — which patterns are
 * accepted, which are rejected, and which directories are too large to
 * recurse into. Patterns with a literal anchor before a double-star are
 * allowed; pure-wildcard patterns (a bare double-star or a double-star
 * followed by `/<wildcard>`) are rejected outright. On a Windows backend
 * the description also carries `WINDOWS_PATH_HINT` (path-shape guidance).
 */
export class GlobTool implements BuiltinTool<GlobInput> {
  readonly name = 'Glob' as const;
  readonly description: string;
  readonly parameters: Record<string, unknown> = toInputJsonSchema(GlobInputSchema);
  constructor(
    private readonly jian: Jian,
    private readonly workspace: WorkspaceConfig,
  ) {
    this.description =
      this.jian.pathClass() === 'win32'
        ? GLOB_DESCRIPTION + WINDOWS_PATH_HINT
        : GLOB_DESCRIPTION;
  }

  async resolveExecution(args: GlobInput): Promise<ToolExecution> {
    const rawPath = args.path ?? this.workspace.workspaceDir;
    const path = await resolveRealPathAccessPath(rawPath, {
      jian: this.jian,
      workspace: this.workspace,
      operation: 'search',
      policy: { guardMode: 'strict', checkSensitive: false },
    });
    const searchRoots = [path];
    return {
      accesses: ToolAccesses.searchTree(searchRoots[0]!),
      description: `Searching ${args.pattern}`,
      display: { kind: 'file_io', operation: 'glob', path: searchRoots[0]! },
      approvalRule: literalRulePattern(this.name, args.pattern),
      matchesRule: (ruleArgs) => matchesGlobRuleSubject(ruleArgs, args.pattern),
      execute: ({ signal }) => this.execution(args, searchRoots, signal),
    };
  }

  private async execution(
    args: GlobInput,
    searchRoots: string[],
    signal?: AbortSignal,
  ): Promise<ExecutableToolResult> {
    if (signal?.aborted) {
      return { isError: true, output: 'Glob aborted' };
    }
    // Expand `{a,b,c}` brace alternatives so a single call can match multiple
    // extensions/subtrees (e.g. `*.{ts,tsx}`) instead of forcing the model
    // into a separate call per alternative. The safety rails below are then
    // applied to each concrete alternative.
    const normalizedInputPattern =
      this.jian.pathClass() === 'win32' ? args.pattern.replaceAll('\\', '/') : args.pattern;
    const expandedPatterns = expandBraces(normalizedInputPattern, MAX_BRACE_PATTERNS + 1);
    const braceExpansionTruncated = expandedPatterns.length > MAX_BRACE_PATTERNS;
    const patterns = expandedPatterns.slice(0, MAX_BRACE_PATTERNS);

    for (const pattern of patterns) {
      if (isPureWildcard(pattern)) {
        const allowedRoots = [this.workspace.workspaceDir, ...this.workspace.additionalDirs];
        const rootList = allowedRoots.map((d) => `  - ${d}`).join('\n');
        let tree: string;
        try {
          tree = await listDirectory(this.jian, this.workspace.workspaceDir);
        } catch {
          tree = '(listing unavailable)';
        }
        return {
          isError: true,
          output:
            `Pattern "${pattern}" is a pure wildcard (only \`*\`, \`?\`, \`**\`, \`/\`) ` +
            `and would enumerate every file under the search root — with no literal ` +
            `anchor to bound the result set, this typically exhausts your context on ` +
            `large trees. Add an extension ` +
            `("${pattern === '**' || pattern === '**/*' ? '**/*.ts' : '**/*.md'}") ` +
            `or a subdirectory ("src/**/*.ts") to constrain the walk.\n\n` +
            `Allowed roots for explicit path searches:\n${rootList}\n\n` +
            `Top of ${this.workspace.workspaceDir}:\n${tree}`,
        };
      }
    }

    // Default true. When false, directories yielded by jian are
    // filtered out using the same stat that fuels the mtime sort
    // (no second stat per path).
    const includeDirs = args.include_dirs ?? true;

    // jian.glob silently returns empty for missing or non-directory roots
    // (its _globWalk catches the readdir failure and exits without yielding).
    // Without this pre-check, a Glob against a missing path would report
    // "No matches found" instead of "does not exist", and the model would
    // not realize the search root itself was wrong. iterdir is the right
    // signal: pulling one entry triggers the same readdir that jian.glob
    // would do, so ENOENT/ENOTDIR surface here for the realistic backends
    // before the walker is invoked. Any other failure (e.g. an unmocked
    // test backend that throws "not implemented") falls through silently
    // so the existing jian.glob path still runs.
    for (const root of searchRoots) {
      try {
        const iter = this.jian.iterdir(root);
        await iter.next();
        if (typeof iter.return === 'function') {
          await iter.return(undefined);
        }
      } catch (error) {
        if (error !== null && typeof error === 'object' && 'code' in error) {
          const code = (error as { code?: string }).code;
          if (code === 'ENOENT') {
            return { isError: true, output: `${root} does not exist` };
          }
          if (code === 'ENOTDIR') {
            return { isError: true, output: `${root} is not a directory` };
          }
        }
        // Unknown failure (including unmocked test backends): fall
        // through and let jian.glob run; it will either yield results
        // or its own catch path will surface the error.
      }
    }

    try {
      // Two counters, two jobs:
      //   - `entries.length` caps the *unique* paths we return, so a
      //     truncation warning only fires after MAX_MATCHES real hits.
      //   - `yielded` counts every path the jian stream emits, including
      //     duplicates. Secondary safety belt: the local Jian walker does
      //     not recurse through directory symlinks, so it cannot enter a
      //     symlink cycle. `yielded` still terminates the stream if that
      //     primary defense were absent in a future backend, so the tool
      //     layer does not depend on one Jian implementation for safety.
      const seen = new Set<string>();
      const entries: Array<{ path: string; mtime: number }> = [];
      const YIELD_SAFETY_CAP = MAX_MATCHES * 2;
      let yielded = 0;
      // Distinguish *why* the walk stopped: the match cap means there
      // really are MAX_MATCHES unique results; the yield safety cap can
      // fire with far fewer unique entries collected, so the truncation
      // banner must report the actual count and the real cause.
      let truncated: 'matches' | 'yield' | false = false;

      const rawCandidates: string[] = [];
      // Keep headroom above MAX_MATCHES so filtering directories when
      // includeDirs=false doesn't cut short below MAX_MATCHES.
      const candidateCap = includeDirs ? MAX_MATCHES : MAX_MATCHES * 2;
      outer: for (const root of searchRoots) {
        if (signal?.aborted) {
          return { isError: true, output: 'Glob aborted' };
        }
        for (const pattern of patterns) {
          if (signal?.aborted) {
            return { isError: true, output: 'Glob aborted' };
          }
          for await (const filePath of this.jian.glob(root, pattern, {
            caseSensitive: this.jian.pathClass() !== 'win32',
          })) {
            if (signal?.aborted) {
              return { isError: true, output: 'Glob aborted' };
            }
            yielded++;
            if (yielded >= YIELD_SAFETY_CAP) {
              truncated = 'yield';
              break outer;
            }
            if (seen.has(filePath)) continue;
            if (rawCandidates.length >= candidateCap) {
              truncated = 'matches';
              break outer;
            }
            seen.add(filePath);
            rawCandidates.push(filePath);
          }
        }
      }

      // Parallelize stat() with bounded concurrency instead of serializing up
      // to 1,000+ syscalls on Windows NTFS/Defender.
      const STAT_CONCURRENCY = 32;
      const statResults = Array.from<{ path: string; mtime: number; isDir: boolean }>({
        length: rawCandidates.length,
      });
      let cursor = 0;
      const runStatWorker = async (): Promise<void> => {
        while (cursor < rawCandidates.length) {
          if (signal?.aborted) return;
          const idx = cursor;
          cursor += 1;
          const filePath = rawCandidates[idx]!;
          let mtime = 0;
          let isDir = false;
          try {
            const st = await this.jian.stat(filePath);
            mtime = st.stMtime ?? 0;
            isDir = (st.stMode & S_IFMT) === S_IFDIR;
          } catch {
            // stat failure — use 0 mtime / assume file so it still surfaces
          }
          statResults[idx] = { path: filePath, mtime, isDir };
        }
      };
      await Promise.all(
        Array.from({ length: Math.min(STAT_CONCURRENCY, rawCandidates.length) }, runStatWorker),
      );
      if (signal?.aborted) {
        return { isError: true, output: 'Glob aborted' };
      }

      for (const item of statResults) {
        if (item === undefined) continue;
        if (!includeDirs && item.isDir) continue;
        if (entries.length >= MAX_MATCHES) {
          truncated = 'matches';
          break;
        }
        entries.push({ path: item.path, mtime: item.mtime });
      }

      entries.sort((a, b) => b.mtime - a.mtime);

      const paths = entries.map((e) => e.path);
      // Content shown to the LLM uses paths relative to the search base
      // to save tokens; `output.paths` keeps the absolute form so callers
      // can feed them into Read/Edit without further resolution.
      const pathClass = this.jian.pathClass();
      const relBase = searchRoots[0] ?? this.workspace.workspaceDir;
      const displayLines = paths.map((p) => relativizeIfUnder(p, relBase, pathClass));

      // A truncated brace expansion means some concrete patterns were
      // never searched — warn instead of letting partial results
      // look like a complete answer.
      const braceWarning = braceExpansionTruncated
        ? `[Brace expansion exceeded ${String(MAX_BRACE_PATTERNS)} patterns; only the first ${String(MAX_BRACE_PATTERNS)} were searched — use a more specific pattern]`
        : undefined;
      if (entries.length === 0 && truncated === false) {
        return {
          output:
            braceWarning === undefined ? 'No matches found' : `${braceWarning}\nNo matches found`,
        };
      }
      const lines: string[] = [];
      if (truncated === 'matches') {
        lines.push(`[Truncated at ${String(MAX_MATCHES)} matches — use a more specific pattern]`);
        lines.push(`Only the first ${String(MAX_MATCHES)} matches are returned.`);
      } else if (truncated === 'yield') {
        lines.push(
          `[Result stream terminated early by the yield safety cap after ${String(yielded)} yields — ` +
            `only ${String(entries.length)} unique matches collected; use a more specific pattern]`,
        );
      }
      if (braceWarning !== undefined) {
        lines.push(braceWarning);
      }
      lines.push(...displayLines);
      if (truncated === false && entries.length === MAX_MATCHES) {
        lines.push(`Found ${String(entries.length)} matches`);
      }
      return { output: lines.join('\n') };
    } catch (error) {
      if (error !== null && typeof error === 'object' && 'code' in error) {
        const code = (error as { code?: string }).code;
        const path = searchRoots[0] ?? this.workspace.workspaceDir;
        if (code === 'ENOENT') {
          return { isError: true, output: `${path} does not exist` };
        }
        if (code === 'ENOTDIR') {
          return { isError: true, output: `${path} is not a directory` };
        }
      }
      return { isError: true, output: error instanceof Error ? error.message : String(error) };
    }
  }

}

/**
 * If `candidate` is under `base`, return the portion after `base/`.
 * Otherwise return `candidate` unchanged (absolute). Both arguments
 * should be canonical absolute paths.
 */
function relativizeIfUnder(candidate: string, base: string, pathClass: PathClass): string {
  const normCandidate = normalize(candidate);
  const normBase = normalize(base);
  const comparableCandidate = pathClass === 'win32' ? normCandidate.toLowerCase() : normCandidate;
  const comparableBase = pathClass === 'win32' ? normBase.toLowerCase() : normBase;
  if (comparableCandidate === comparableBase) return '.';
  const prefix = comparableBase.endsWith('/') ? comparableBase : comparableBase + '/';
  if (comparableCandidate.startsWith(prefix)) {
    return normCandidate.slice(prefix.length);
  }
  return normCandidate;
}

/**
 * Return true if `pattern` is pure wildcards — only `*`, `?`, `**`, `/`.
 * Such patterns have no literal anchor and would enumerate every file
 * under the search root. Backslash-escaped characters (`\X`) count as
 * literals so `\*` or `\?` still means "pattern has an anchor".
 */
function isPureWildcard(pattern: string): boolean {
  if (pattern === '') return false;
  for (let i = 0; i < pattern.length; i++) {
    const ch = pattern[i];
    if (ch === '\\' && i + 1 < pattern.length) {
      // escaped literal — pattern has an anchor
      return false;
    }
    if (ch !== '*' && ch !== '?' && ch !== '/') {
      return false;
    }
  }
  return true;
}

/**
 * Expand shell-style `{a,b,c}` brace alternatives into concrete patterns,
 * so `*.{ts,tsx}` becomes `['*.ts', '*.tsx']` and one call can match every
 * alternative. Handles multiple and nested groups (the cartesian product);
 * backslash-escaped braces and commas are treated as literals. A group with
 * no top-level comma (e.g. `{x}`) and an unbalanced brace are both left
 * untouched. Returns `[pattern]` when there is nothing to expand. Results are
 * de-duplicated while preserving first-seen order.
 */
const MAX_BRACE_VISITS = 1_000;

export function expandBraces(pattern: string, maxPatterns?: number): string[] {
  const out: string[] = [];
  const seen = new Set<string>();
  const visitedStates = new Set<string>();
  let visits = 0;
  const collect = (current: string): void => {
    if (maxPatterns !== undefined && out.length >= maxPatterns) return;
    if (visits >= MAX_BRACE_VISITS) return;
    if (visitedStates.has(current)) return;
    visitedStates.add(current);
    visits += 1;
    const group = findFirstBraceGroup(current);
    if (group === undefined) {
      if (!seen.has(current)) {
        seen.add(current);
        out.push(current);
      }
      return;
    }
    const prefix = current.slice(0, group.start);
    const suffix = current.slice(group.end + 1);
    const uniqueAlts = new Set(group.alternatives);
    for (const alt of uniqueAlts) {
      if (maxPatterns !== undefined && out.length >= maxPatterns) return;
      if (visits >= MAX_BRACE_VISITS) return;
      collect(prefix + alt + suffix);
    }
  };
  collect(pattern);
  return out;
}

/**
 * Locate the first balanced `{...}` group that contains a top-level comma.
 * Returns its bounds and the comma-separated alternatives, or `undefined`
 * when there is no expandable group (no brace, unbalanced, or comma-free).
 */
function findFirstBraceGroup(
  pattern: string,
): { start: number; end: number; alternatives: string[] } | undefined {
  for (let i = 0; i < pattern.length; i++) {
    const ch = pattern[i];
    if (ch === '\\') {
      i++;
      continue;
    }
    if (ch !== '{') continue;

    let depth = 1;
    const commaPositions: number[] = [];
    let j = i + 1;
    for (; j < pattern.length; j++) {
      const c = pattern[j];
      if (c === '\\') {
        j++;
        continue;
      }
      if (c === '{') depth++;
      else if (c === '}') {
        depth--;
        if (depth === 0) break;
      } else if (c === ',' && depth === 1) commaPositions.push(j);
    }
    if (depth !== 0) return undefined; // unbalanced — treat the rest as literal
    if (commaPositions.length === 0) {
      i = j; // `{...}` with no top-level comma — skip and keep scanning
      continue;
    }

    const alternatives: string[] = [];
    let prev = i + 1;
    for (const pos of commaPositions) {
      alternatives.push(pattern.slice(prev, pos));
      prev = pos + 1;
    }
    alternatives.push(pattern.slice(prev, j));
    return { start: i, end: j, alternatives };
  }
  return undefined;
}
