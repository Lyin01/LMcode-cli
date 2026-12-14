import { describe, expect, it, vi } from 'vitest';

import { ClaudeStreamJsonWriter } from '#/cli/run-stream-json';
import { highlightLines } from '#/tui/components/media/code-highlight';
import { loadPluginMarketplace } from '#/utils/plugin-marketplace';
import { toTerminalHyperlink } from '#/utils/terminal-hyperlink';

describe('Wave 5 CLI & TUI hardening contracts', () => {
  it('sanitizes control characters and restricts URL schemes in toTerminalHyperlink', () => {
    const safe = toTerminalHyperlink('click\u0007here', 'https://example.com/a\u001b]52;c;xx\u0007');
    expect(safe).toBe('\u001B]8;;https://example.com/a]52;c;xx\u0007clickhere\u001B]8;;\u0007');
    expect(toTerminalHyperlink('evil', 'javascript:alert(1)')).toBe('evil');
  });

  it('rejects local, file://, UNC, and http:// sources from remote plugin marketplaces', async () => {
    const remote = 'https://example.com/marketplace.json';
    const makeFetch = (pluginSource: string) =>
      vi.fn(async () => ({
        ok: true,
        status: 200,
        text: async () =>
          JSON.stringify({
            plugins: [{ id: 'bad', source: pluginSource }],
          }),
      })) as unknown as typeof fetch;

    for (const badSource of [
      'file:///etc/passwd',
      '~/evil-plugin',
      '/etc/evil',
      '\\\\attacker\\share\\evil',
      'http://insecure.example/evil.zip',
    ]) {
      await expect(
        loadPluginMarketplace({
          workDir: '/tmp/work',
          source: remote,
          fetchImpl: makeFetch(badSource),
        }),
      ).rejects.toThrow(/HTTPS|本地/);
    }
  });

  it('emits accumulated token usage on ClaudeStreamJsonWriter.emitResult()', () => {
    const lines: string[] = [];
    const writer = new ClaudeStreamJsonWriter((line) => lines.push(line));
    writer.updateUsage(120, 45);
    writer.emitResult('success', 'done');
    expect(lines).toHaveLength(1);
    const parsed = JSON.parse(lines[0]!) as { usage?: { input_tokens: number; output_tokens: number } };
    expect(parsed.usage).toEqual({ input_tokens: 120, output_tokens: 45 });
  });

  it('expands tabs and strips CR in highlightLines', () => {
    const lines = highlightLines('\tconst x = 1;\r\n\treturn x;', undefined);
    expect(lines).toEqual(['  const x = 1;', '  return x;']);
  });
});
