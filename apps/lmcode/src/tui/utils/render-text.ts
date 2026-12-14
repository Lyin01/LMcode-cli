// oxlint-disable-next-line no-control-regex -- ESC/BEL/ST control sequences must be stripped to prevent terminal injection
const ANSI_ESCAPE_RE = /\u001B\][^\u0007\u001B]*(?:\u0007|\u001B\\)|\u001B[PX^_][\s\S]*?(?:\u001B\\|$)|\u001B\[[0-?]*[ -/]*[@-~]|\u009B[0-?]*[ -/]*[@-~]|\u001B[@-Z\\-_]/g;
// oxlint-disable-next-line no-control-regex -- Strip C0/C1 control characters (keeping \t and \n) to prevent terminal spoofing
const CONTROL_CHARS_RE = /[\u0000-\u0008\u000B-\u001F\u007F-\u009F]/g;

export function replaceTabs(text: string): string {
  return text.replaceAll('\t', '    ');
}

/**
 * Strip ANSI/VT escape sequences and unsafe C0/C1 control characters from
 * untrusted text before writing it to the terminal. Preserves newlines and
 * expands tabs to spaces.
 */
export function sanitizeTerminalText(text: string): string {
  return replaceTabs(
    text
      .replaceAll('\r\n', '\n')
      .replace(ANSI_ESCAPE_RE, '')
      .replace(CONTROL_CHARS_RE, ''),
  );
}

/**
 * Strip escape/control characters while preserving `\t` so callers that use
 * custom tab widths (e.g. syntax highlighting) can expand tabs themselves.
 */
export function stripTerminalEscapes(text: string): string {
  return text
    .replaceAll('\r\n', '\n')
    .replace(ANSI_ESCAPE_RE, '')
    .replace(CONTROL_CHARS_RE, '');
}

/** Single-line variant for titles, paths, server names, and compact previews. */
export function sanitizeTerminalLine(text: string): string {
  return sanitizeTerminalText(text).replaceAll('\n', ' ').trim();
}
