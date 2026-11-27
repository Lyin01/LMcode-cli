import { describe, expect, it } from 'vitest';

import {
  APIProviderRateLimitError,
  generate,
  type ChatProvider,
  type Message,
  type StreamedMessage,
  type StreamedMessagePart,
} from '#/index';
import { AnthropicChatProvider } from '#/providers/anthropic';
import { GoogleGenAIChatProvider, convertGoogleGenAIError } from '#/providers/google-genai';
import { LmcodeChatProvider } from '#/providers/lmcode';
import { OpenAILegacyChatProvider } from '#/providers/openai-legacy';
import { OpenAIResponsesChatProvider } from '#/providers/openai-responses';

describe('Wave 4 provider contracts', () => {
  it('Anthropic skips foreign-provider ThinkPart instead of emitting unsigned thinking, and places cache_control on last cacheable block', async () => {
    let capturedBody: Record<string, unknown> | undefined;
    const fakeClient = {
      messages: {
        create: async (params: Record<string, unknown>) => {
          capturedBody = params;
          return {
            id: 'msg_1',
            content: [{ type: 'text', text: 'ok' }],
            stop_reason: 'end_turn',
            usage: { input_tokens: 10, output_tokens: 5 },
          };
        },
      },
    };
    const provider = new AnthropicChatProvider({
      apiKey: 'sk-ant-test',
      model: 'claude-sonnet-4-6',
      stream: false,
      clientFactory: () => fakeClient as unknown as never,
    });

    const history: Message[] = [
      { role: 'user', content: [{ type: 'text', text: 'hello' }], toolCalls: [] },
      {
        role: 'assistant',
        content: [
          {
            type: 'think',
            think: 'foreign reasoning summary',
            encrypted: 'enc_openai_blob',
            provider: 'openai-responses',
          },
          { type: 'text', text: 'working' },
          // trailing Anthropic thinking block is NOT cacheable; cache_control must land on preceding text block
          {
            type: 'think',
            think: 'native thought',
            encrypted: 'sig_native',
            provider: 'anthropic',
          },
        ],
        toolCalls: [],
      },
      { role: 'user', content: [{ type: 'text', text: 'next' }], toolCalls: [] },
    ];

    const stream = await provider.generate('sys', [], history);
    for await (const _ of stream) {
      // drain
    }

    const messages = capturedBody?.['messages'] as Array<{
      role: string;
      content: Array<Record<string, unknown>>;
    }>;
    expect(messages[1]?.content).toEqual([
      { type: 'text', text: 'working', cache_control: { type: 'ephemeral' } },
      { type: 'thinking', thinking: 'native thought', signature: 'sig_native' },
    ]);
  });

  it('generate() stamps origin provider on encrypted ThinkPart for cross-provider replay safety', async () => {
    const fakeProvider: ChatProvider = {
      name: 'openai-responses',
      modelName: 'gpt-5',
      thinkingEffort: 'high',
      async generate(): Promise<StreamedMessage> {
        const parts: StreamedMessagePart[] = [
          { type: 'think', think: 'plan', encrypted: 'enc_resp_123' },
          { type: 'text', text: 'done' },
        ];
        return {
          id: 'resp_1',
          usage: null,
          finishReason: 'completed',
          rawFinishReason: 'completed',
          async *[Symbol.asyncIterator]() {
            for (const p of parts) yield p;
          },
        };
      },
      withThinking() {
        return this;
      },
    };

    const result = await generate(fakeProvider, 'sys', [], []);
    expect(result.message.content[0]).toEqual({
      type: 'think',
      think: 'plan',
      encrypted: 'enc_resp_123',
      provider: 'openai-responses',
    });
  });

  it('OpenAIResponsesChatProvider forwards promptCacheKey as prompt_cache_key', async () => {
    let capturedParams: Record<string, unknown> | undefined;
    const provider = new OpenAIResponsesChatProvider({
      apiKey: 'sk-test',
      model: 'gpt-5',
      promptCacheKey: 'sess-key-123',
      clientFactory: () =>
        ({
          responses: {
            create: async (params: Record<string, unknown>) => {
              capturedParams = params;
              return (async function* () {
                yield { type: 'response.output_text.delta', delta: 'hi' };
                yield {
                  type: 'response.completed',
                  response: { id: 'resp_1', status: 'completed' },
                };
              })();
            },
          },
        }) as unknown as never,
    });

    const stream = await provider.generate('sys', [], [
      { role: 'user', content: [{ type: 'text', text: 'hi' }], toolCalls: [] },
    ]);
    for await (const _ of stream) {
      // drain
    }
    expect(capturedParams?.['prompt_cache_key']).toBe('sess-key-123');
  });

  it('OpenAILegacyChatProvider sends prompt_cache_key only to official api.openai.com', async () => {
    const captureFor = async (baseUrl?: string): Promise<Record<string, unknown> | undefined> => {
      let captured: Record<string, unknown> | undefined;
      const provider = new OpenAILegacyChatProvider({
        apiKey: 'sk-test',
        baseUrl,
        model: 'gpt-4.1',
        stream: false,
        promptCacheKey: 'sess-key-456',
        clientFactory: () =>
          ({
            chat: {
              completions: {
                create: async (params: Record<string, unknown>) => {
                  captured = params;
                  return {
                    id: 'cmpl_1',
                    choices: [{ message: { content: 'ok' }, finish_reason: 'stop' }],
                  };
                },
              },
            },
          }) as unknown as never,
      });
      const stream = await provider.generate('sys', [], [
        { role: 'user', content: [{ type: 'text', text: 'hi' }], toolCalls: [] },
      ]);
      for await (const _ of stream) {
        // drain
      }
      return captured;
    };

    const official = await captureFor('https://api.openai.com/v1');
    expect(official?.['prompt_cache_key']).toBe('sess-key-456');

    const thirdParty = await captureFor('https://api.deepseek.com/v1');
    expect(thirdParty?.['prompt_cache_key']).toBeUndefined();
  });

  it('LmcodeChatProvider.withMaxCompletionTokens clamps against existing max_completion_tokens', () => {
    const provider = new LmcodeChatProvider({
      apiKey: 'test',
      model: 'lm-model',
      generationKwargs: { max_completion_tokens: 4096 },
    });
    const clamped = provider.withMaxCompletionTokens(8192);
    expect(clamped.modelParameters['max_completion_tokens']).toBe(4096);
    const tightened = provider.withMaxCompletionTokens(1024);
    expect(tightened.modelParameters['max_completion_tokens']).toBe(1024);
  });

  it('GoogleGenAI parses retryAfterMs from headers and inline retryDelay message, and applies maxOutputTokens', () => {
    const fromHeader = convertGoogleGenAIError(
      Object.assign(new Error('Rate limited'), {
        code: 429,
        headers: { 'retry-after': '7' },
      }),
    );
    expect(fromHeader).toBeInstanceOf(APIProviderRateLimitError);
    expect((fromHeader as APIProviderRateLimitError).retryAfterMs).toBe(7000);

    const fromText = convertGoogleGenAIError(
      Object.assign(new Error('Quota exceeded. Please retry in 12.4s.'), {
        code: 429,
      }),
    );
    expect(fromText).toBeInstanceOf(APIProviderRateLimitError);
    expect((fromText as APIProviderRateLimitError).retryAfterMs).toBe(12400);

    const provider = new GoogleGenAIChatProvider({
      apiKey: 'AIza-test',
      model: 'gemini-2.5-pro',
      maxOutputTokens: 16384,
    });
    expect(provider.modelParameters['maxOutputTokens']).toBe(16384);
  });
});
