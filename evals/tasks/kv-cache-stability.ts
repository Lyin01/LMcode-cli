/**
 * kv-cache-stability — Offline deterministic eval for KV-cache prefix stability
 * and mid-turn state-gated tool unlocking.
 *
 * Drives a real SDK session through a 3-step turn:
 *   1. Model invokes `EnterPlanMode` while `ExitPlanMode` is state-gated out.
 *   2. On step 2 of the SAME turn, `ExitPlanMode` must unlock and be appended
 *      at the tail of `tools`, keeping `system` and the entire base `tools`
 *      prefix byte-identical to step 1.
 *   3. Model reads a workspace file and finishes.
 */

import { writeFile } from 'node:fs/promises';
import { join } from 'node:path';

import type { ScoreContext, Task } from '../framework';

function toolNameOf(tool: Record<string, unknown>): string {
  const fn = tool['function'] as { name?: unknown } | undefined;
  if (typeof fn?.name === 'string') return fn.name;
  if (typeof tool['name'] === 'string') return tool['name'];
  return '';
}

export const kvCacheStabilityTask: Task = {
  id: 'kv-cache-stability',
  description: 'Offline KV-cache prefix stability + mid-turn ExitPlanMode tail-append unlock',
  kind: 'fake',
  activeTools: [
    'Read',
    'Write',
    'Edit',
    'Grep',
    'Glob',
    'Bash',
    'EnterPlanMode',
    'ExitPlanMode',
  ],
  enableSpecCritic: false,
  fakeScript: [
    {
      kind: 'response',
      toolCalls: [{ id: 'call_plan_1', name: 'EnterPlanMode', arguments: {} }],
      finishReason: 'tool_calls',
    },
    {
      kind: 'response',
      toolCalls: [{ id: 'call_read_2', name: 'Read', arguments: { path: 'README.md' } }],
      finishReason: 'tool_calls',
    },
    {
      kind: 'response',
      text: 'Plan mode entered and README inspected with stable KV-cache prefix.',
      finishReason: 'stop',
    },
  ],

  async setup(workdir: string): Promise<void> {
    await writeFile(join(workdir, 'README.md'), '# KV Cache Eval\n', 'utf-8');
  },

  prompt: 'Enter plan mode, inspect README.md, and report status.',

  async score(_workdir: string, context?: ScoreContext) {
    const requests = context?.requests ?? [];
    if (requests.length !== 3) {
      return {
        passed: false,
        score: 0,
        details: `expected 3 provider requests, got ${String(requests.length)}`,
      };
    }

    const [req1, req2, req3] = requests;
    const sys1 = JSON.stringify(req1!.messages[0]);
    const sys2 = JSON.stringify(req2!.messages[0]);
    const sys3 = JSON.stringify(req3!.messages[0]);
    if (sys1 !== sys2 || sys2 !== sys3) {
      return {
        passed: false,
        score: 0,
        details: 'system prompt mutated across steps within a turn (KV-cache invalidated)',
      };
    }

    if (!req1!.promptCacheKey || req1!.promptCacheKey !== req2!.promptCacheKey || req2!.promptCacheKey !== req3!.promptCacheKey) {
      return {
        passed: false,
        score: 0,
        details: `prompt_cache_key missing or unstable across steps (${String(req1!.promptCacheKey)} / ${String(req2!.promptCacheKey)} / ${String(req3!.promptCacheKey)})`,
      };
    }

    const names1 = req1!.tools.map(toolNameOf);
    const names2 = req2!.tools.map(toolNameOf);
    if (names1.includes('ExitPlanMode')) {
      return {
        passed: false,
        score: 0,
        details: 'ExitPlanMode should be state-gated out on step 1 before entering plan mode',
      };
    }
    if (!names2.includes('ExitPlanMode')) {
      return {
        passed: false,
        score: 0,
        details: 'ExitPlanMode failed to unlock mid-turn on step 2 after EnterPlanMode',
      };
    }

    const prefix1 = JSON.stringify(req1!.tools);
    const prefix2 = JSON.stringify(req2!.tools.slice(0, req1!.tools.length));
    if (prefix1 !== prefix2) {
      return {
        passed: false,
        score: 0,
        details: 'base tools prefix changed when ExitPlanMode unlocked (must append at tail)',
      };
    }

    return {
      passed: true,
      score: 1,
      details: `system + ${String(req1!.tools.length)} base tools byte-identical across 3 steps; ExitPlanMode unlocked at tail on step 2`,
    };
  },
};
