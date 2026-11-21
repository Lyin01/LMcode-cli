/** All matches are non-overlapping, and replacement text is always literal. */
export function replaceExact(content: string, oldText: string, newText: string, replaceAll: boolean) {
  if (oldText === '') return { text: content, count: 0 };
  if (replaceAll) {
    const parts = content.split(oldText);
    return { text: parts.join(newText), count: parts.length - 1 };
  }

  const first = content.indexOf(oldText);
  if (first === -1) return { text: content, count: 0 };
  let count = 1;
  let next = content.indexOf(oldText, first + oldText.length);
  while (next !== -1) {
    count += 1;
    next = content.indexOf(oldText, next + oldText.length);
  }
  if (count !== 1) return { text: content, count };
  return { text: content.slice(0, first) + newText + content.slice(first + oldText.length), count };
}

/** Return 1-based line numbers for up to `limit` non-overlapping occurrences of `needle`. */
export function findOccurrenceLineNumbers(content: string, needle: string, limit: number): number[] {
  if (needle === '' || limit <= 0) return [];
  const lines: number[] = [];
  let lineNo = 1;
  let cursor = 0;
  let pos = content.indexOf(needle, 0);
  while (pos !== -1 && lines.length < limit) {
    for (let i = cursor; i < pos; i += 1) {
      if (content.charCodeAt(i) === 0x0a) lineNo += 1;
    }
    lines.push(lineNo);
    cursor = pos;
    pos = content.indexOf(needle, pos + needle.length);
  }
  return lines;
}

/** Lightweight diagnostic suffix when `old_string` fails to match verbatim. */
export function diagnoseOldStringMismatch(content: string, oldText: string): string {
  if (oldText === '') return '';
  // Common LLM slip #1: copying the `<lineNo>\t` prefix from Read output.
  const strippedLineNumbers = oldText.replace(/^\s*\d+\t/gm, '');
  if (strippedLineNumbers !== oldText && content.includes(strippedLineNumbers)) {
    return ' Hint: old_string appears to include line-number prefixes (e.g. "12\\t") copied from Read; omit line numbers.';
  }
  // Common LLM slip #2: leading/trailing indentation or whitespace drift on a matching snippet.
  const firstTrimmed = oldText
    .split('\n')
    .map((line) => line.trim())
    .find((line) => line.length >= 6);
  if (firstTrimmed !== undefined) {
    const fileLines = content.split('\n');
    for (let i = 0; i < fileLines.length; i += 1) {
      if (fileLines[i]!.trim() === firstTrimmed) {
        return ` Hint: similar text appears near line ${String(i + 1)} — verify exact indentation and whitespace.`;
      }
    }
  }
  return '';
}
