// oxlint-disable-next-line no-control-regex -- deliberately strips C0/C1 control characters from OSC 8 hyperlinks
const CONTROL_CHARS_RE = /[\u0000-\u001F\u007F-\u009F]/g;
const ALLOWED_HYPERLINK_PROTOCOLS = new Set(['http:', 'https:', 'file:']);

export function toTerminalHyperlink(text: string, url: string): string {
  const safeText = text.replace(CONTROL_CHARS_RE, '');
  const safeUrl = url.replace(CONTROL_CHARS_RE, '').trim();
  try {
    const parsed = new URL(safeUrl);
    if (!ALLOWED_HYPERLINK_PROTOCOLS.has(parsed.protocol)) {
      return safeText;
    }
  } catch {
    return safeText;
  }
  return `\u001B]8;;${safeUrl}\u0007${safeText}\u001B]8;;\u0007`;
}
