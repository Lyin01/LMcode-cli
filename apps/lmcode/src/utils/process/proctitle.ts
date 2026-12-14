/**
 * Early-startup process name initialization.
 *
 * Sets the process title so `ps`/`top` and the terminal tab show
 * `LMcode` from the moment the binary launches — before Commander
 * parses argv, before any preflight, even on `--help`/`--version`.
 *
 * OSC is written to stderr (not stdout) so it still reaches the terminal
 * when stdout is piped, e.g. `lm --print | grep ...`.
 */
import { PRODUCT_NAME } from '#/constant/app';
import { BEL, ESC } from '#/constant/terminal';

// oxlint-disable-next-line no-control-regex -- deliberately strips C0/C1 control characters from OSC 0 titles
const CONTROL_CHARS_RE = /[\u0000-\u001F\u007F-\u009F]/g;

export function setProcessTitle(label: string): void {
  const safeLabel = label.replace(CONTROL_CHARS_RE, '').trim() || PRODUCT_NAME;
  try {
    process.title = safeLabel;
  } catch {
    /* noop */
  }
  try {
    if (process.stderr.isTTY) {
      process.stderr.write(`${ESC}]0;${safeLabel}${BEL}`);
    }
  } catch {
    /* noop */
  }
}

export function initProcessName(name: string = PRODUCT_NAME): void {
  setProcessTitle(name);
}
