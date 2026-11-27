import { execFile } from 'node:child_process';

function sanitizeBrowserUrl(raw: string): string | undefined {
  const trimmed = raw.trim();
  if (trimmed.length === 0 || /[\s\p{Cc}]/u.test(trimmed)) return undefined;
  let parsed: URL;
  try {
    parsed = new URL(trimmed);
  } catch {
    return undefined;
  }
  if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') return undefined;
  return parsed.href;
}

export function openUrl(url: string): void {
  const safeHref = sanitizeBrowserUrl(url);
  if (safeHref === undefined) return;
  // On Windows, NEVER pass a URL through `cmd /c start`: `&` in OAuth query
  // strings splits into shell commands (broken URLs + command injection).
  const command: [string, string[]] =
    process.platform === 'darwin'
      ? ['open', [safeHref]]
      : process.platform === 'win32'
        ? ['rundll32.exe', ['url.dll,FileProtocolHandler', safeHref]]
        : ['xdg-open', [safeHref]];
  execFile(command[0], command[1], () => {});
}
