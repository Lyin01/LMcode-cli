import type { Message, ToolCall } from '@lmcode-cli/liumir';
import { describe, expect, it } from 'vitest';

import { PolishConvergenceGuard } from '../../../src/agent/turn/polish-guard';
import type { ExecutableToolResult } from '../../../src/loop/types';
import { createCommandJian, testAgent } from '../harness/agent';

function okResult(output = 'ok'): ExecutableToolResult {
  return { output };
}

function errResult(output = 'error'): ExecutableToolResult {
  return { output, isError: true };
}

function mediaResult(path: string): ExecutableToolResult {
  return {
    output: [
      { type: 'text', text: '<system>Read image file.</system>' },
      { type: 'text', text: `<image path="${path}">` },
      { type: 'image_url', imageUrl: { url: 'data:image/png;base64,AAAA' } },
      { type: 'text', text: '</image>' },
    ],
    isError: false,
  };
}

function resultText(result: ExecutableToolResult): string {
  if (typeof result.output === 'string') return result.output;
  return result.output.map((part) => (part.type === 'text' ? part.text : '')).join('');
}

function messageText(message: Message | undefined): string {
  if (message === undefined) return '';
  if (typeof message.content === 'string') return message.content;
  return message.content.map((part) => (part.type === 'text' ? part.text : '')).join('');
}

describe('PolishConvergenceGuard', () => {
  describe('post-verification revision cycles', () => {
    it('stays silent on the first post-pass fix, then escalates on rounds 2 and 3', () => {
      const guard = new PolishConvergenceGuard('/workspace', 'posix');

      // Initial deliverable + passing verify.
      guard.beginStep(1);
      expect(resultText(guard.observe('Write', { path: 'index.html' }, okResult('wrote')))).toBe(
        'wrote',
      );
      guard.beginStep(2);
      guard.observe('Bash', { command: 'node verify.mjs' }, okResult('PASS'));

      // Round 1 post-pass fix: allowed silently.
      guard.beginStep(3);
      const r1 = guard.observe('MultiEdit', { path: './index.html' }, okResult('edited 1'));
      expect(resultText(r1)).toBe('edited 1');
      guard.beginStep(4);
      guard.observe('Bash', { command: 'node verify.mjs' }, okResult('PASS'));

      // Round 2 post-pass fix: gentle convergence check.
      guard.beginStep(5);
      const r2 = guard.observe('MultiEdit', { path: '/workspace/index.html' }, okResult('edited 2'));
      expect(resultText(r2)).toContain('Convergence check:');
      expect(resultText(r2)).toContain('round 2');
      guard.beginStep(6);
      guard.observe('Bash', { command: 'node verify.mjs' }, okResult('PASS'));

      // Round 3 post-pass fix: strong convergence warning.
      guard.beginStep(7);
      const r3 = guard.observe('Edit', { path: 'index.html' }, okResult('edited 3'));
      expect(resultText(r3)).toContain('Convergence warning:');
      expect(resultText(r3)).toContain('3 post-verification rounds');
      expect(r3.isError).not.toBe(true);
    });

    it('does not trigger during real bug-fixing loops where verification commands fail', () => {
      const guard = new PolishConvergenceGuard('/workspace', 'posix');

      guard.beginStep(1);
      guard.observe('Write', { path: 'app.ts' }, okResult('wrote'));

      for (let round = 0; round < 5; round += 1) {
        guard.beginStep(round * 2 + 2);
        guard.observe('Bash', { command: 'pnpm vitest run' }, errResult('1 failed'));

        guard.beginStep(round * 2 + 3);
        const edit = guard.observe('MultiEdit', { path: 'app.ts' }, okResult('patched'));
        expect(resultText(edit)).toBe('patched');
      }
    });

    it('ignores pure read-only shell commands between edits', () => {
      const guard = new PolishConvergenceGuard('/workspace', 'posix');

      guard.beginStep(1);
      guard.observe('Write', { path: 'index.html' }, okResult('wrote'));

      for (let round = 0; round < 4; round += 1) {
        guard.beginStep(round * 2 + 2);
        guard.observe('Bash', { command: 'grep -n "color" index.html' }, okResult('12: color'));

        guard.beginStep(round * 2 + 3);
        const edit = guard.observe('MultiEdit', { path: 'index.html' }, okResult('patched'));
        expect(resultText(edit)).toBe('patched');
      }
    });
  });

  describe('visual inspection polish cycles', () => {
    it('stays silent on pure image analysis without file mutations', () => {
      const guard = new PolishConvergenceGuard('/workspace', 'posix');

      for (let step = 1; step <= 5; step += 1) {
        guard.beginStep(step);
        const res = guard.observe('ReadMediaFile', { path: `img-${String(step)}.png` }, mediaResult(`img-${String(step)}.png`));
        expect(resultText(res)).not.toContain('system-reminder');
      }
    });

    it('nudges on visual round 2 and warns on round 3+ even when patches happen via Bash', () => {
      const guard = new PolishConvergenceGuard('/workspace', 'posix');

      // Initial write + round 1 screenshot check: silent.
      guard.beginStep(1);
      guard.observe('Write', { path: 'index.html' }, okResult('wrote'));
      guard.beginStep(2);
      guard.observe('Bash', { command: 'node check.cjs' }, okResult('ok'));
      guard.beginStep(3);
      const shot1a = guard.observe('ReadMediaFile', { path: 'shot-a.png' }, mediaResult('shot-a.png'));
      const shot1b = guard.observe('ReadMediaFile', { path: 'shot-b.png' }, mediaResult('shot-b.png'));
      expect(resultText(shot1a)).not.toContain('system-reminder');
      expect(resultText(shot1b)).not.toContain('system-reminder');

      // Patch via Bash python + re-screenshot -> round 2: gentle reminder emitted once.
      guard.beginStep(4);
      guard.observe('Bash', { command: "python - <<'PY'\n# patch\nPY" }, okResult('PATCH 1 OK'));
      guard.beginStep(5);
      guard.observe('Bash', { command: 'node check.cjs' }, okResult('ok'));
      guard.beginStep(6);
      const shot2a = guard.observe('ReadMediaFile', { path: 'shot-a.png' }, mediaResult('shot-a.png'));
      const shot2b = guard.observe('ReadMediaFile', { path: 'shot-b.png' }, mediaResult('shot-b.png'));
      expect(resultText(shot2a)).toContain('Visual verification round 2 complete');
      expect(resultText(shot2b)).not.toContain('system-reminder');

      // Read-only grep + another screenshot without edits does NOT advance to round 3.
      guard.beginStep(7);
      guard.observe('Bash', { command: 'grep -n "sun" index.html' }, okResult('99: sun'));
      guard.beginStep(8);
      const extraRead = guard.observe('ReadMediaFile', { path: 'shot-c.png' }, mediaResult('shot-c.png'));
      expect(resultText(extraRead)).not.toContain('system-reminder');

      // Another Bash patch + re-screenshot -> round 3: strong convergence warning.
      guard.beginStep(9);
      guard.observe('Bash', { command: "python - <<'PY'\n# patch 2\nPY" }, okResult('PATCH 2 OK'));
      guard.beginStep(10);
      const shot3 = guard.observe('ReadMediaFile', { path: 'shot-a.png' }, mediaResult('shot-a.png'));
      expect(resultText(shot3)).toContain('Convergence warning (visual verification round 3)');
    });

    it('does not treat read-only git commands or second screenshot captures as edit rounds, and handles step resets', () => {
      const guard = new PolishConvergenceGuard('/workspace', 'posix');

      guard.beginStep(1);
      guard.observe('Write', { path: 'index.html' }, okResult('wrote'));
      guard.beginStep(2);
      guard.observe('Bash', { command: 'node capture.mjs --desktop' }, okResult('ok'));
      guard.beginStep(3);
      guard.observe('ReadMediaFile', { path: 'desktop.png' }, mediaResult('desktop.png'));

      // Read-only git diff and a second capture script without any edits must not trigger round 2.
      guard.beginStep(4);
      guard.observe('Bash', { command: 'git diff --stat' }, okResult('1 file'));
      guard.beginStep(5);
      guard.observe('Bash', { command: 'node capture.mjs --mobile' }, okResult('ok'));
      // Simulate overflow-compaction retry resetting stepNumber back to 1.
      guard.beginStep(1);
      const mobileShot = guard.observe('ReadMediaFile', { path: 'mobile.png' }, mediaResult('mobile.png'));
      expect(resultText(mobileShot)).not.toContain('Visual verification round 2');

      // Piped mutation (`cat patch.py | python3`) IS detected as work done.
      guard.beginStep(2);
      guard.observe('Bash', { command: 'cat patch.py | python3' }, okResult('patched'));
      guard.beginStep(3);
      const afterPipe = guard.observe('ReadMediaFile', { path: 'desktop.png' }, mediaResult('desktop.png'));
      expect(resultText(afterPipe)).toContain('Visual verification round 2 complete');

      // Explicit continuation reset clears prior polish state.
      guard.resetRevisionCycles();
      guard.beginStep(4);
      guard.observe('Edit', { path: 'index.html' }, okResult('fixed'));
      guard.beginStep(5);
      const freshShot = guard.observe('ReadMediaFile', { path: 'desktop.png' }, mediaResult('desktop.png'));
      expect(resultText(freshShot)).not.toContain('Convergence warning');
    });

    it('emits a one-time parallel batching hint for consecutive ReadMediaFile steps without edits', () => {
      const guard = new PolishConvergenceGuard('/workspace', 'posix');

      guard.beginStep(1);
      guard.observe('Write', { path: 'index.html' }, okResult('wrote'));
      guard.beginStep(2);
      const first = guard.observe('ReadMediaFile', { path: 'desktop.png' }, mediaResult('desktop.png'));
      expect(resultText(first)).not.toContain('system-reminder');

      guard.beginStep(3);
      const second = guard.observe('ReadMediaFile', { path: 'mobile.png' }, mediaResult('mobile.png'));
      expect(resultText(second)).toContain('read all needed screenshots in parallel');

      // Only emitted once.
      guard.beginStep(4);
      const third = guard.observe('ReadMediaFile', { path: 'dusk.png' }, mediaResult('dusk.png'));
      expect(resultText(third)).not.toContain('system-reminder');
    });
  });

  describe('sequential single-Edit batching hint', () => {
    it('suggests MultiEdit when the same file is edited via Edit across consecutive steps', () => {
      const guard = new PolishConvergenceGuard('/workspace', 'posix');

      guard.beginStep(1);
      const e1 = guard.observe('Edit', { path: 'index.html' }, okResult('ok'));
      expect(resultText(e1)).toBe('ok');

      guard.beginStep(2);
      const e2 = guard.observe('Edit', { path: 'index.html' }, okResult('ok'));
      expect(resultText(e2)).toContain('combine them into a single MultiEdit call');

      // Switching to MultiEdit resets the single-Edit streak.
      guard.beginStep(3);
      const m1 = guard.observe('MultiEdit', { path: 'index.html' }, okResult('ok'));
      expect(resultText(m1)).toBe('ok');

      guard.beginStep(4);
      const e3 = guard.observe('Edit', { path: 'index.html' }, okResult('ok'));
      expect(resultText(e3)).toBe('ok');
    });
  });

  describe('TurnFlow integration', () => {
    it('appends convergence reminders to tool results in a real turn loop', async () => {
      const files = new Map<string, string>();
      const jian = createCommandJian('PASS\n');
      jian.readText = async (path) => {
        const value = files.get(path);
        if (value === undefined) throw new Error(`ENOENT: ${path}`);
        return value;
      };
      jian.writeText = async (path, text) => {
        files.set(path, text);
        return Buffer.byteLength(text, 'utf8');
      };
      const ctx = testAgent({
        jian,
        initialConfig: {
          providers: {},
          enableSelfHealing: false,
          enableSpecCritic: false,
        },
      });
      ctx.configure({ tools: ['Write', 'MultiEdit', 'Bash'] });
      await ctx.rpc.setPermission({ mode: 'yolo' });

      const writeCall: ToolCall = {
        type: 'function',
        id: 'call_w1',
        name: 'Write',
        arguments: JSON.stringify({ path: 'demo.html', content: '<div>v1</div>' }),
      };
      const verifyCall = (id: string): ToolCall => ({
        type: 'function',
        id,
        name: 'Bash',
        arguments: JSON.stringify({ command: 'node verify.mjs' }),
      });
      const editCall = (id: string, from: string, to: string): ToolCall => ({
        type: 'function',
        id,
        name: 'MultiEdit',
        arguments: JSON.stringify({
          path: 'demo.html',
          edits: [{ old_string: from, new_string: to }],
        }),
      });

      ctx.mockNextResponse(writeCall);
      ctx.mockNextResponse(verifyCall('call_v1'));
      ctx.mockNextResponse(editCall('call_e1', 'v1', 'v2'));
      ctx.mockNextResponse(verifyCall('call_v2'));
      ctx.mockNextResponse(editCall('call_e2', 'v2', 'v3'));
      ctx.mockNextResponse({ type: 'text', text: 'Delivered demo.html.' });

      await ctx.rpc.prompt({ input: [{ type: 'text', text: 'Create demo.html' }] });
      await ctx.untilTurnEnd();

      const lastCallHistory = ctx.llmCalls.at(-1)?.history ?? [];
      const toolTexts = lastCallHistory
        .filter((message) => message.role === 'tool')
        .map(messageText);

      // Round 1 edit (index 2) stays clean; round 2 edit (index 4) carries the convergence nudge.
      expect(toolTexts[2]).not.toContain('Convergence check:');
      expect(toolTexts[4]).toContain('Convergence check:');
      expect(toolTexts[4]).toContain('round 2');
    });
  });
});
