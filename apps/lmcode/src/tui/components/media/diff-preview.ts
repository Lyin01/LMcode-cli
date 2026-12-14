/**
 * Diff preview rendering as plain ANSI strings.
 *
 * Reuses the diff algorithm from approval/DiffPreview.tsx, but outputs
 * formatted text lines instead of React elements.
 */

import chalk from 'chalk';
import { diffArrays, type ArrayChange } from 'diff';

import { MAX_DIFF_EDIT_DISTANCE } from '#/tui/constant/rendering';
import type { ColorPalette } from '#/tui/theme/colors';
import { aliasHome } from '#/tui/utils/path-display';
import { sanitizeTerminalLine, sanitizeTerminalText } from '#/tui/utils/render-text';

export type DiffLineKind = 'context' | 'add' | 'delete';

interface DiffStyles {
  add: (s: string) => string;
  del: (s: string) => string;
  addBold: (s: string) => string;
  delBold: (s: string) => string;
  gutter: (s: string) => string;
  meta: (s: string) => string;
}

function makeDiffStyles(colors: ColorPalette): DiffStyles {
  return {
    add: (s) => chalk.hex(colors.diffAdded)(s),
    del: (s) => chalk.hex(colors.diffRemoved)(s),
    addBold: (s) => chalk.bold.hex(colors.diffAddedStrong)(s),
    delBold: (s) => chalk.bold.hex(colors.diffRemovedStrong)(s),
    gutter: (s) => chalk.hex(colors.diffGutter)(s),
    meta: (s) => chalk.hex(colors.diffMeta)(s),
  };
}

export interface DiffLine {
  kind: DiffLineKind;
  lineNum: number;
  code: string;
}

function splitDiffLines(text: string): string[] {
  if (text.length === 0) return [];
  return text.split('\n').map((line) => line.replace(/\r$/, ''));
}

function projectChanges(
  changes: readonly ArrayChange<string>[],
  oldStart: number,
  newStart: number,
): DiffLine[] {
  const result: DiffLine[] = [];
  let oldLineNum = oldStart;
  let newLineNum = newStart;

  for (const change of changes) {
    if (change.added) {
      for (const code of change.value) {
        result.push({ kind: 'add', lineNum: newLineNum, code });
        newLineNum++;
      }
      continue;
    }
    if (change.removed) {
      for (const code of change.value) {
        result.push({ kind: 'delete', lineNum: oldLineNum, code });
        oldLineNum++;
      }
      continue;
    }
    for (const code of change.value) {
      result.push({ kind: 'context', lineNum: newLineNum, code });
      oldLineNum++;
      newLineNum++;
    }
  }

  return result;
}

function projectReplacement(
  oldLines: readonly string[],
  newLines: readonly string[],
  oldStart: number,
  newStart: number,
): DiffLine[] {
  return [
    ...oldLines.map((code, index) => ({
      kind: 'delete' as const,
      lineNum: oldStart + index,
      code,
    })),
    ...newLines.map((code, index) => ({
      kind: 'add' as const,
      lineNum: newStart + index,
      code,
    })),
  ];
}

export function computeDiffLines(
  oldText: string,
  newText: string,
  oldStart: number = 1,
  newStart: number = 1,
  isIncomplete: boolean = false,
): DiffLine[] {
  const oldLines = splitDiffLines(oldText);
  const newLines = splitDiffLines(newText);
  const changes = diffArrays(oldLines, newLines, {
    maxEditLength: MAX_DIFF_EDIT_DISTANCE,
  });
  const result =
    changes === undefined
      ? projectReplacement(oldLines, newLines, oldStart, newStart)
      : projectChanges(changes, oldStart, newStart);

  // While the text is still streaming, suppress trailing delete lines.
  // They are likely artefacts of newText not having arrived yet rather
  // than genuine deletions.
  if (isIncomplete && result.length > 0) {
    let lastNonDelete = result.length - 1;
    while (lastNonDelete >= 0 && result[lastNonDelete]!.kind === 'delete') {
      lastNonDelete--;
    }
    if (lastNonDelete >= 0) {
      result.length = lastNonDelete + 1;
    } else {
      // Every line would be shown as deleted; suppress them all so the
      // UI doesn't flash a wall of red before newText starts arriving.
      result.length = 0;
    }
  }

  return result;
}

export function renderDiffLines(
  oldText: string,
  newText: string,
  path: string,
  colors: ColorPalette,
  isIncomplete: boolean = false,
  oldStart?: number,
  newStart?: number,
  maxLines?: number,
): string[] {
  const s = makeDiffStyles(colors);
  const diffLines = computeDiffLines(oldText, newText, oldStart ?? 1, newStart ?? 1, isIncomplete);
  const changedLines = diffLines.filter((l) => l.kind !== 'context');
  const added = changedLines.filter((l) => l.kind === 'add').length;
  const removed = changedLines.filter((l) => l.kind === 'delete').length;

  const output: string[] = [];

  let header = '';
  if (added > 0) header += s.addBold(`+${String(added)} `);
  if (removed > 0) header += s.delBold(`-${String(removed)} `);
  header += sanitizeTerminalLine(aliasHome(path));
  output.push(header);

  const shown =
    maxLines !== undefined && maxLines >= 0 && changedLines.length > maxLines
      ? changedLines.slice(0, maxLines)
      : changedLines;

  for (const line of shown) {
    const marker = line.kind === 'add' ? '+' : '-';
    const color = line.kind === 'add' ? s.add : s.del;
    output.push(
      s.gutter(String(line.lineNum).padStart(4) + ' ') +
        color(marker + ' ' + sanitizeTerminalText(line.code)),
    );
  }

  const hidden = changedLines.length - shown.length;
  if (hidden > 0) {
    output.push(
      s.meta(
        `     … ${String(hidden)} more change${hidden > 1 ? 's' : ''} hidden (ctrl+o to expand)`,
      ),
    );
  }

  return output;
}

export interface ClusteredDiffOptions {
  readonly contextLines?: number;
  readonly maxLines?: number;
  readonly isIncomplete?: boolean;
  readonly expandKeyHint?: string;
}

interface Cluster {
  readonly start: number;
  readonly end: number;
}

function buildClusters(
  diffLines: DiffLine[],
  contextLines: number,
): { clusters: Cluster[]; changedCount: number; addedCount: number; removedCount: number } {
  const changeIndices: number[] = [];
  let added = 0;
  let removed = 0;
  for (const [i, line] of diffLines.entries()) {
    if (line.kind === 'add') {
      added++;
      changeIndices.push(i);
    } else if (line.kind === 'delete') {
      removed++;
      changeIndices.push(i);
    }
  }

  const clusters: Cluster[] = [];
  if (changeIndices.length === 0) {
    return { clusters, changedCount: 0, addedCount: added, removedCount: removed };
  }

  const mergeGap = 2 * contextLines;
  let groupStart = changeIndices[0]!;
  let groupEnd = changeIndices[0]!;
  for (let i = 1; i < changeIndices.length; i++) {
    const idx = changeIndices[i]!;
    if (idx - groupEnd <= mergeGap) {
      groupEnd = idx;
    } else {
      clusters.push({
        start: Math.max(0, groupStart - contextLines),
        end: Math.min(diffLines.length - 1, groupEnd + contextLines),
      });
      groupStart = idx;
      groupEnd = idx;
    }
  }
  clusters.push({
    start: Math.max(0, groupStart - contextLines),
    end: Math.min(diffLines.length - 1, groupEnd + contextLines),
  });

  return {
    clusters,
    changedCount: changeIndices.length,
    addedCount: added,
    removedCount: removed,
  };
}

function formatDiffRow(line: DiffLine, s: DiffStyles): string {
  const gutter = s.gutter(String(line.lineNum).padStart(4) + ' ');
  const code = sanitizeTerminalText(line.code);
  if (line.kind === 'add') return gutter + s.add('+ ' + code);
  if (line.kind === 'delete') return gutter + s.del('- ' + code);
  return gutter + '  ' + code;
}

/**
 * Render a diff with surrounding context, eliding unchanged middle
 * regions between change clusters with a `… N unchanged lines …`
 * separator. When `maxLines` is set, the body is capped at a cluster
 * boundary and a `ctrl+o to expand` footer is appended.
 *
 * Used by Edit's call preview where we want to show *what changed*
 * with enough context to read the change, but not the whole file.
 */
export function renderDiffLinesClustered(
  oldText: string,
  newText: string,
  path: string,
  colors: ColorPalette,
  opts: ClusteredDiffOptions = {},
): string[] {
  const s = makeDiffStyles(colors);
  const contextLines = opts.contextLines ?? 3;
  const maxLines = opts.maxLines;
  const diffLines = computeDiffLines(oldText, newText, 1, 1, opts.isIncomplete ?? false);
  const { clusters, changedCount, addedCount, removedCount } = buildClusters(
    diffLines,
    contextLines,
  );

  const output: string[] = [];
  let header = '';
  if (addedCount > 0) header += s.addBold(`+${String(addedCount)} `);
  if (removedCount > 0) header += s.delBold(`-${String(removedCount)} `);
  header += sanitizeTerminalLine(aliasHome(path));
  output.push(header);

  if (clusters.length === 0) return output;

  const cap = maxLines !== undefined && maxLines >= 0 ? maxLines : Number.POSITIVE_INFINITY;
  let body = 0;
  let prevEnd = -1;
  let truncated = false;
  let shownChanges = 0;

  outer: for (const cluster of clusters) {
    if (body >= cap) {
      truncated = true;
      break;
    }
    if (prevEnd >= 0) {
      const gap = cluster.start - prevEnd - 1;
      if (gap > 0) {
        if (body + 1 > cap) {
          truncated = true;
          break;
        }
        output.push(s.meta(`     … ${String(gap)} unchanged line${gap > 1 ? 's' : ''} …`));
        body++;
      }
    }
    // Emit cluster rows one at a time; allow mid-cluster truncation so
    // a single huge cluster (e.g. the whole file replaced inline) still
    // shows the leading lines instead of degenerating to "N changes
    // hidden" with no body at all.
    for (let i = cluster.start; i <= cluster.end; i++) {
      if (body >= cap) {
        truncated = true;
        break outer;
      }
      const line = diffLines[i]!;
      output.push(formatDiffRow(line, s));
      body++;
      if (line.kind !== 'context') shownChanges++;
      prevEnd = i;
    }
  }

  if (truncated) {
    const hidden = changedCount - shownChanges;
    if (hidden > 0) {
      const hint = opts.expandKeyHint ?? 'ctrl+o';
      output.push(
        s.meta(
          `     … ${String(hidden)} more change${hidden > 1 ? 's' : ''} hidden (${hint} to expand)`,
        ),
      );
    }
  }

  return output;
}
