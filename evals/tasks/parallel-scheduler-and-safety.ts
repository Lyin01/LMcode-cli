/**
 * parallel-scheduler-and-safety — Offline deterministic eval verifying
 * concurrent read tool execution and serialized write->read dependency order.
 */

import { readFile, writeFile } from 'node:fs/promises';
import { join } from 'node:path';

import type { ScoreContext, Task } from '../framework';

export const parallelSchedulerAndSafetyTask: Task = {
  id: 'parallel-scheduler-and-safety',
  description: 'Offline parallel read scheduling + serialized write->read dependency safety',
  kind: 'fake',
  enableSpecCritic: false,
  fakeScript: [
    {
      kind: 'response',
      toolCalls: [
        { id: 'call_r1', name: 'Read', arguments: { path: 'a.txt' } },
        { id: 'call_r2', name: 'Read', arguments: { path: 'b.txt' } },
        { id: 'call_g1', name: 'Glob', arguments: { pattern: '*.txt' } },
      ],
      finishReason: 'tool_calls',
    },
    {
      kind: 'response',
      toolCalls: [
        {
          id: 'call_w1',
          name: 'Write',
          arguments: { path: 'out.txt', content: 'serialized-write-payload-v10\n' },
        },
        { id: 'call_r3', name: 'Read', arguments: { path: 'out.txt' } },
      ],
      finishReason: 'tool_calls',
    },
    {
      kind: 'response',
      text: 'All read and write-then-read operations completed cleanly.',
      finishReason: 'stop',
    },
  ],

  async setup(workdir: string): Promise<void> {
    await writeFile(join(workdir, 'a.txt'), 'alpha-content\n', 'utf-8');
    await writeFile(join(workdir, 'b.txt'), 'beta-content\n', 'utf-8');
  },

  prompt: 'Inspect a.txt and b.txt in parallel, then write and verify out.txt.',

  async score(workdir: string, context?: ScoreContext) {
    let written: string;
    try {
      written = await readFile(join(workdir, 'out.txt'), 'utf-8');
    } catch (error) {
      return {
        passed: false,
        score: 0,
        details: `out.txt missing: ${error instanceof Error ? error.message : String(error)}`,
      };
    }
    if (written !== 'serialized-write-payload-v10\n') {
      return {
        passed: false,
        score: 0,
        details: `unexpected out.txt content: ${JSON.stringify(written)}`,
      };
    }

    const telemetry = context?.telemetry;
    if (telemetry !== undefined && (telemetry.toolErrors > 0 || telemetry.toolCalls !== 5)) {
      return {
        passed: false,
        score: 0,
        details: `expected 5 tool calls with 0 errors, got ${String(telemetry.toolCalls)} calls / ${String(telemetry.toolErrors)} errors`,
      };
    }

    const lastRequest = context?.requests?.at(-1);
    const readBackMessage = lastRequest?.messages.find(
      (msg) => msg['role'] === 'tool' && msg['tool_call_id'] === 'call_r3',
    );
    const readBackText = JSON.stringify(readBackMessage ?? '');
    if (!readBackText.includes('serialized-write-payload-v10')) {
      return {
        passed: false,
        score: 0,
        details: 'same-step Read(out.txt) did not observe content from preceding Write(out.txt)',
      };
    }

    return {
      passed: true,
      score: 1,
      details: '3 parallel reads + serialized Write->Read dependency succeeded with 0 errors',
    };
  },
};
