/**
 * Keyless scripted offline provider for deterministic evals and smoke checks.
 *
 * The `lmcode` provider type in `@lmcode-cli/liumir` talks to an OpenAI-compatible
 * Chat Completions endpoint via the `openai` SDK, pointed at `baseUrl`. Standing
 * up a local HTTP server exercises the genuine SDK path — session ->
 * provider-manager -> liumir -> openai client -> HTTP — end to end with zero
 * network traffic and zero external API keys.
 *
 * Supports both simple single-response mode (`responseText`) and scripted
 * multi-step mode (`steps`) with tool calls, thinking deltas, injectable HTTP
 * errors (429/503 with Retry-After), wire-level request capture, and simulated
 * prefix-cache hit accounting.
 */

import { createServer, type Server } from 'node:http';
import type { AddressInfo } from 'node:net';

import type { CapturedChatRequest, FakeProviderStep } from './types';

export interface FakeProviderServer {
  /** Base URL to hand to the `lmcode` provider, e.g. `http://127.0.0.1:PORT/v1`. */
  readonly baseUrl: string;
  /** Number of chat-completions requests the server has handled. */
  readonly requestCount: () => number;
  /** Captured wire-level chat-completions requests in arrival order. */
  readonly requests: () => readonly CapturedChatRequest[];
  /** Shut the server down. */
  readonly close: () => Promise<void>;
}

export interface FakeProviderOptions {
  /** Deterministic assistant text for single-response mode (fallback when `steps` is absent). */
  readonly responseText?: string;
  /** Deterministic sequence of SSE responses and/or injectable HTTP errors. */
  readonly steps?: readonly FakeProviderStep[];
}

function sseChunk(payload: unknown): string {
  return `data: ${JSON.stringify(payload)}\n\n`;
}

function estimateCachedPrefixTokens(previousSerialized: string | undefined, currentSerialized: string): {
  promptTokens: number;
  cachedTokens: number;
} {
  const promptTokens = Math.max(1, Math.ceil(currentSerialized.length / 4));
  if (previousSerialized === undefined) {
    return { promptTokens, cachedTokens: 0 };
  }
  const limit = Math.min(previousSerialized.length, currentSerialized.length);
  let sharedChars = 0;
  while (sharedChars < limit && previousSerialized.charCodeAt(sharedChars) === currentSerialized.charCodeAt(sharedChars)) {
    sharedChars += 1;
  }
  const cachedTokens = Math.min(promptTokens, Math.floor(sharedChars / 4));
  return { promptTokens, cachedTokens };
}

/**
 * Start a local OpenAI-compatible chat-completions server that speaks SSE and
 * captures every inbound request for deterministic architectural verification.
 */
export async function startFakeProvider(
  options: FakeProviderOptions,
): Promise<FakeProviderServer> {
  let requestsHandled = 0;
  const captured: CapturedChatRequest[] = [];
  let previousPrefixSerialized: string | undefined;

  const fallbackStep: FakeProviderStep = {
    kind: 'response',
    text: options.responseText ?? 'Acknowledged — plumbing smoke OK.',
    finishReason: 'stop',
  };

  const server: Server = createServer((req, res) => {
    if (req.method !== 'POST' || !req.url || !req.url.endsWith('/chat/completions')) {
      res.statusCode = 404;
      res.end(JSON.stringify({ error: { message: 'not found' } }));
      return;
    }

    const bodyChunks: Buffer[] = [];
    req.on('data', (chunk: Buffer) => {
      bodyChunks.push(chunk);
    });
    req.on('end', () => {
      const requestIndex = requestsHandled;
      requestsHandled += 1;

      const rawText = Buffer.concat(bodyChunks).toString('utf8');
      let parsedBody: Record<string, unknown> = {};
      try {
        const parsed: unknown = JSON.parse(rawText);
        if (typeof parsed === 'object' && parsed !== null && !Array.isArray(parsed)) {
          parsedBody = parsed as Record<string, unknown>;
        }
      } catch {
        // Keep empty object on malformed body.
      }

      const messages = Array.isArray(parsedBody['messages'])
        ? (parsedBody['messages'] as Record<string, unknown>[])
        : [];
      const tools = Array.isArray(parsedBody['tools'])
        ? (parsedBody['tools'] as Record<string, unknown>[])
        : [];
      const promptCacheKey =
        typeof parsedBody['prompt_cache_key'] === 'string'
          ? parsedBody['prompt_cache_key']
          : undefined;
      const model = typeof parsedBody['model'] === 'string' ? parsedBody['model'] : undefined;

      captured.push({
        index: requestIndex,
        headers: { ...req.headers },
        model,
        promptCacheKey,
        messages,
        tools,
        rawBody: parsedBody,
      });

      const step =
        options.steps !== undefined
          ? options.steps[Math.min(requestIndex, options.steps.length - 1)] ?? fallbackStep
          : fallbackStep;

      if (step.kind === 'error') {
        res.statusCode = step.status;
        res.setHeader('Content-Type', 'application/json');
        if (step.retryAfterMs !== undefined) {
          res.setHeader('retry-after-ms', String(step.retryAfterMs));
        } else if (step.retryAfterSeconds !== undefined) {
          res.setHeader('Retry-After', String(step.retryAfterSeconds));
        }
        res.end(
          JSON.stringify({
            error: {
              message: step.message,
              type: 'server_error',
              code: String(step.status),
            },
          }),
        );
        return;
      }

      const serializedPrefix = JSON.stringify({ tools, messages });
      const { promptTokens, cachedTokens } = estimateCachedPrefixTokens(
        previousPrefixSerialized,
        serializedPrefix,
      );
      previousPrefixSerialized = serializedPrefix;

      const id = `fake-${Date.now()}-${String(requestIndex)}`;
      const created = Math.floor(Date.now() / 1000);

      res.statusCode = 200;
      res.setHeader('Content-Type', 'text/event-stream');
      res.setHeader('Cache-Control', 'no-cache');
      res.setHeader('Connection', 'keep-alive');

      if (step.thinking !== undefined && step.thinking.length > 0) {
        res.write(
          sseChunk({
            id,
            object: 'chat.completion.chunk',
            created,
            model: model ?? 'fake-model',
            choices: [
              {
                index: 0,
                delta: { role: 'assistant', reasoning_content: step.thinking },
                finish_reason: null,
              },
            ],
          }),
        );
      }

      if (step.text !== undefined && step.text.length > 0) {
        res.write(
          sseChunk({
            id,
            object: 'chat.completion.chunk',
            created,
            model: model ?? 'fake-model',
            choices: [
              {
                index: 0,
                delta: { role: 'assistant', content: step.text },
                finish_reason: null,
              },
            ],
          }),
        );
      }

      const toolCalls = step.toolCalls ?? [];
      if (toolCalls.length > 0) {
        for (const [idx, call] of toolCalls.entries()) {
          const serializedArgs =
            typeof call.arguments === 'string' ? call.arguments : JSON.stringify(call.arguments);
          res.write(
            sseChunk({
              id,
              object: 'chat.completion.chunk',
              created,
              model: model ?? 'fake-model',
              choices: [
                {
                  index: 0,
                  delta: {
                    role: 'assistant',
                    tool_calls: [
                      {
                        index: idx,
                        id: call.id,
                        type: 'function',
                        function: {
                          name: call.name,
                          arguments: serializedArgs,
                        },
                      },
                    ],
                  },
                  finish_reason: null,
                },
              ],
            }),
          );
        }
      }

      const finishReason = step.finishReason ?? (toolCalls.length > 0 ? 'tool_calls' : 'stop');
      const completionTokens = Math.max(
        1,
        Math.ceil(((step.text?.length ?? 0) + (step.thinking?.length ?? 0) + toolCalls.length * 40) / 4),
      );
      res.write(
        sseChunk({
          id,
          object: 'chat.completion.chunk',
          created,
          model: model ?? 'fake-model',
          choices: [{ index: 0, delta: {}, finish_reason: finishReason }],
          usage: {
            prompt_tokens: promptTokens,
            completion_tokens: completionTokens,
            total_tokens: promptTokens + completionTokens,
            prompt_tokens_details: {
              cached_tokens: cachedTokens,
            },
          },
        }),
      );

      res.write('data: [DONE]\n\n');
      res.end();
    });
  });

  await new Promise<void>((resolve) => {
    server.listen(0, '127.0.0.1', resolve);
  });

  const address = server.address() as AddressInfo;
  const baseUrl = `http://127.0.0.1:${address.port}/v1`;

  return {
    baseUrl,
    requestCount: () => requestsHandled,
    requests: () => captured,
    close: () =>
      new Promise<void>((resolve, reject) => {
        server.close((err) => (err ? reject(err) : resolve()));
      }),
  };
}
