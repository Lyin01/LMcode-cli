import {
  globMatch,
  pathGlobMatch,
  type PermissionPathMatchOptions,
} from './path-glob-match';

const GLOB_LITERAL_SPECIAL = /[\\*?[\]{}()!+@|]/g;

export function literalRulePattern(toolName: string, subject: string): string {
  return `${toolName}(${escapeRuleSubjectLiteral(subject)})`;
}

export function escapeRuleSubjectLiteral(subject: string): string {
  return subject.replace(GLOB_LITERAL_SPECIAL, '\\$&');
}

export function matchesGlobRuleSubject(ruleArgs: string, subject: string): boolean {
  return matchRuleSubjects(ruleArgs, [subject], (pattern, value) => globMatch(value, pattern));
}

interface ParsedBashRuleCommand {
  readonly subcommands: readonly string[];
  readonly hasCompoundOperator: boolean;
  readonly hasUnsafeShellSyntax: boolean;
  readonly hasEmptySegment: boolean;
}

/**
 * Splits a shell command into top-level subcommands across unquoted compound
 * operators (`;`, `&&`, `||`, `|`, `&`, `\n`) while detecting unquoted command
 * substitutions (`$(`, `` ` ``), process substitutions (`<(`, `>(`), and file
 * redirections (`>`, `<` other than pure fd duplication like `2>&1`).
 */
function parseBashCommandForRuleMatch(command: string): ParsedBashRuleCommand {
  const subcommands: string[] = [];
  let current = '';
  let inSingle = false;
  let inDouble = false;
  let escaped = false;
  let hasCompoundOperator = false;
  let hasUnsafeShellSyntax = false;
  let hasEmptySegment = false;

  const pushSegment = (): void => {
    const trimmed = current.trim();
    if (trimmed.length === 0) {
      hasEmptySegment = true;
    } else {
      subcommands.push(trimmed);
    }
    current = '';
  };

  for (let i = 0; i < command.length; i += 1) {
    const ch = command[i]!;
    const next = command[i + 1];

    if (escaped) {
      current += ch;
      escaped = false;
      continue;
    }

    if (inSingle) {
      current += ch;
      if (ch === "'") inSingle = false;
      continue;
    }

    if (ch === '\\') {
      current += ch;
      escaped = true;
      continue;
    }

    if (inDouble) {
      // Double-quoted strings still expand `$(...)` and `` `...` ``.
      if (ch === '`' || (ch === '$' && next === '(')) {
        hasUnsafeShellSyntax = true;
      }
      current += ch;
      if (ch === '"') inDouble = false;
      continue;
    }

    if (ch === "'") {
      inSingle = true;
      current += ch;
      continue;
    }
    if (ch === '"') {
      inDouble = true;
      current += ch;
      continue;
    }

    // Command substitution / process substitution outside single quotes.
    if (ch === '`' || (ch === '$' && next === '(') || ((ch === '<' || ch === '>') && next === '(')) {
      hasUnsafeShellSyntax = true;
      current += ch;
      continue;
    }

    // Unquoted redirections (`>`, `<`). Permit pure fd-to-fd duplication like
    // `2>&1` or `>&2`, which cannot read or write arbitrary filesystem paths.
    if (ch === '>' || ch === '<') {
      const fdDup =
        ch === '>' &&
        next === '&' &&
        /^\d+(?=\s|$|[;&|\r\n])/.test(command.slice(i + 2));
      if (!fdDup) {
        hasUnsafeShellSyntax = true;
      } else {
        // Consume `>&` so the `&` is not mistaken for a background operator.
        current += '>&';
        i += 1;
        continue;
      }
      current += ch;
      continue;
    }

    // Unquoted compound command separators.
    if (ch === ';' || ch === '\n' || ch === '\r') {
      hasCompoundOperator = true;
      pushSegment();
      continue;
    }
    if ((ch === '&' && next === '&') || (ch === '|' && next === '|')) {
      hasCompoundOperator = true;
      pushSegment();
      i += 1;
      continue;
    }
    if (ch === '|' || ch === '&') {
      hasCompoundOperator = true;
      pushSegment();
      continue;
    }

    current += ch;
  }

  if (current.trim().length > 0) {
    subcommands.push(current.trim());
  } else if (hasCompoundOperator) {
    hasEmptySegment = true;
  }

  return {
    subcommands,
    hasCompoundOperator,
    hasUnsafeShellSyntax,
    hasEmptySegment,
  };
}

function hasUnescapedGlobWildcard(pattern: string): boolean {
  let escaped = false;
  for (let i = 0; i < pattern.length; i += 1) {
    const ch = pattern[i]!;
    if (escaped) {
      escaped = false;
      continue;
    }
    if (ch === '\\') {
      escaped = true;
      continue;
    }
    if (ch === '*' || ch === '?' || ch === '[' || ch === '{') {
      return true;
    }
  }
  return false;
}

/**
 * Safe permission-rule matcher for shell commands (`Bash(...)`).
 *
 * Prevents wildcard allow rules like `Bash(git *)` from auto-approving chained
 * commands (`git status && rm -rf /`), subshells (`git status $(id)`), or
 * file redirections (`git log > ~/.bashrc`), while keeping exact literal
 * session approvals working and ensuring `deny`/`ask` rules match if any
 * subcommand triggers them.
 */
export function matchesBashRuleSubject(
  ruleArgs: string,
  command: string,
  decision?: 'allow' | 'ask' | 'deny',
): boolean {
  if (ruleArgs.length === 0) return true;
  const parsed = parseBashCommandForRuleMatch(command);

  if (decision === 'allow') {
    const negated = ruleArgs.startsWith('!');
    const positivePattern = negated ? ruleArgs.slice(1) : ruleArgs;
    // Exact literal rule (e.g. session approval via `literalRulePattern`)
    // explicitly authorizes that exact command string.
    if (!negated && !hasUnescapedGlobWildcard(positivePattern)) {
      return matchesGlobRuleSubject(ruleArgs, command);
    }
    // Wildcard allow rule: fail closed on substitutions, file redirections, or
    // malformed/trailing operators (e.g. background `&`).
    if (parsed.hasUnsafeShellSyntax || parsed.hasEmptySegment || parsed.subcommands.length === 0) {
      return false;
    }
    return parsed.subcommands.every((sub) => matchesGlobRuleSubject(ruleArgs, sub));
  }

  // `deny` / `ask` / unspecified: fail closed by matching either the full
  // command or any individual subcommand.
  const subjects =
    parsed.hasCompoundOperator && parsed.subcommands.length > 0
      ? [command, ...parsed.subcommands]
      : [command];
  return matchRuleSubjects(ruleArgs, subjects, (pattern, value) => globMatch(value, pattern));
}

export function matchesPathRuleSubject(
  ruleArgs: string,
  subject: string,
  options?: PermissionPathMatchOptions,
): boolean {
  return matchRuleSubjects(ruleArgs, [subject], (pattern, value) =>
    pathGlobMatch(value, pattern, options),
  );
}

function matchRuleSubjects(
  ruleArgs: string,
  subjects: readonly string[],
  matchesPositivePattern: (pattern: string, subject: string) => boolean,
): boolean {
  if (ruleArgs.length === 0) return true;
  const negated = ruleArgs.startsWith('!');
  const positivePattern = negated ? ruleArgs.slice(1) : ruleArgs;
  const hit = subjects.some((subject) => matchesPositivePattern(positivePattern, subject));
  return negated ? !hit : hit;
}
