/**
 * resilience-retry-recovery — Offline deterministic eval verifying automatic
 * recovery across HTTP 429 (with retry-after-ms) and HTTP 503 transient errors.
 */

import { readFile } from 'node:fs/promises';
import { join } from 'node:path';

import type { ScoreContext, Task } from '../framework';

export const resilienceRetryRecoveryTask: Task = {
  id: 'resilience-retry-recovery',
  description: 'Offline retry resilience across HTTP 429 Retry-After and HTTP 503',
  kind: 'fake',
  enableSpecCritic: false,
  fakeScript: [
    // 3 consecutive 429s exhaust the HTTP client's built-in 2 retries and
    // trigger agent-core's own `turn.step.retrying` loop with Retry-After honor.
    {
      kind: 'error',
      status: 429,
      message: 'Rate limit exceeded (1/3)',
      retryAfterMs: 10,
    },
    {
      kind: 'error',
      status: 429,
      message: 'Rate limit exceeded (2/3)',
      retryAfterMs: 10,
    },
    {
      kind: 'error',
      status: 429,
      message: 'Rate limit exceeded (3/3)',
      retryAfterMs: 10,
    },
    {
      kind: 'response',
      toolCalls: [
        {
          id: 'call_retry_write',
          name: 'Write',
          arguments: { path: 'recovered.txt', content: 'retry-ok' },
        },
      ],
      finishReason: 'tool_calls',
    },
    {
      kind: 'error',
      status: 503,
      message: 'Upstream temporarily overloaded',
      retryAfterMs: 10,
    },
    {
      kind: 'response',
      text: 'Recovered after 429 and 503 and wrote recovered.txt.',
      finishReason: 'stop',
    },
  ],

  async setup(): Promise<void> {
    // No initial fixture required.
  },

  prompt: 'Write retry-ok to recovered.txt even if the provider transiently fails.',

  async score(workdir: string, context?: ScoreContext) {
    let content: string;
    try {
      content = await readFile(join(workdir, 'recovered.txt'), 'utf-8');
    } catch (error) {
      return {
        passed: false,
        score: 0,
        details: `recovered.txt missing after retries: ${error instanceof Error ? error.message : String(error)}`,
      };
    }
    if (content !== 'retry-ok') {
      return {
        passed: false,
        score: 0,
        details: `unexpected recovered.txt content: ${JSON.stringify(content)}`,
      };
    }

    const requestCount = context?.requests?.length ?? 0;
    const retries = context?.telemetry?.retries ?? 0;
    if (requestCount !== 6 || retries < 1) {
      return {
        passed: false,
        score: 0,
        details: `expected 6 requests and >=1 loop retry, got ${String(requestCount)} requests and ${String(retries)} retries`,
      };
    }

    return {
      passed: true,
      score: 1,
      details: `recovered cleanly across 3x429 + 503 (${String(requestCount)} requests, ${String(retries)} loop retries)`,
    };
  },
};
