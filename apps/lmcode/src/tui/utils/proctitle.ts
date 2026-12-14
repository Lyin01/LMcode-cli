/**
 * Terminal window title synchronization.
 *
 * Uses the session title when present, capped at `MAX_PROCESS_TITLE_LENGTH`
 * characters to keep tabs readable. New or unnamed sessions fall back to
 * `LMcode`.
 *
 * Writes both `process.title`, for process listings, and OSC 0/2 escape
 * sequences, which most terminals use for window/tab titles. Non-TTY stdout
 * skips the OSC write.
 */
import { PRODUCT_NAME } from '#/constant/app';
import { MAX_PROCESS_TITLE_LENGTH } from '#/tui/constant/terminal';

// oxlint-disable-next-line no-control-regex -- deliberately strips C0/C1 control characters from OSC 0 titles
const CONTROL_CHARS_RE = /[\u0000-\u001F\u007F-\u009F]/g;

export function setProcessTitle(title: string | null): void {
  const cleaned = (title ?? '').replace(CONTROL_CHARS_RE, '').trim();
  const label = cleaned.length > 0 ? cleaned.slice(0, MAX_PROCESS_TITLE_LENGTH) : PRODUCT_NAME;
  try {
    process.title = label;
  } catch {
    /* noop */
  }
  try {
    if (process.stdout.isTTY) {
      process.stdout.write(`\u001B]0;${label}\u0007`);
    }
  } catch {
    /* noop */
  }
}
