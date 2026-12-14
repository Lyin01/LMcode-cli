import { describe, expect, it } from 'vitest';

import {
  sanitizeTerminalLine,
  sanitizeTerminalText,
  stripTerminalEscapes,
} from '#/tui/utils/render-text';

describe('terminal text sanitization', () => {
  it('strips ANSI CSI, OSC, DCS, and C0/C1 control sequences while preserving readable text', () => {
    const hostile =
      '\u001B]52;c;cHduZWQ=\u0007hello\u001B[31m world\u001B[0m\u009B2J\r\n\tindented\u0000\u0008!';
    expect(sanitizeTerminalText(hostile)).toBe('hello world\n    indented!');
    expect(stripTerminalEscapes(hostile)).toBe('hello world\n\tindented!');
  });

  it('collapses newlines and trims single-line labels', () => {
    expect(sanitizeTerminalLine('  \u001B]0;spoof\u0007server\r\nname  ')).toBe('server name');
  });
});
