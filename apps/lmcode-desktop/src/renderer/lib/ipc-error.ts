const ELECTRON_IPC_PREFIX_RE = /^Error invoking remote method '[^']+':\s*/i
const LEADING_ERROR_PREFIX_RE = /^(?:[A-Za-z]*Error:\s*)+/

/**
 * Strip Electron's `Error invoking remote method '<channel>': Error: ` wrapper
 * so renderer banners show the underlying user-facing message cleanly.
 */
export function formatUserErrorMessage(error: unknown, fallback: string): string {
  const raw = error instanceof Error ? error.message : typeof error === 'string' ? error : ''
  const cleaned = raw
    .trim()
    .replace(ELECTRON_IPC_PREFIX_RE, '')
    .replace(LEADING_ERROR_PREFIX_RE, '')
    .trim()
  return cleaned.length > 0 ? cleaned : fallback
}
