import type { ChatProvider, GenerateResult, Message, ToolCall } from '@lmcode-cli/liumir';
import { createControlledPromise } from '@antfu/utils';
import { describe, expect, it, vi } from 'vitest';

import { createCommandJian, testAgent } from './harness/agent';

/**
 * Spec-consistency critic: when a user-driven turn that changed files, or a
 * high-constraint direct-answer request, stops naturally, one utility-model
 * pass reviews the original request against the final response. SPEC_MISSING
 * answers continue the turn once; everything else (SPEC_OK, disabled, low-risk
 * no-mutation answers, non-protocol / failed verdicts) completes it untouched.
 */
describe('Spec-consistency critic', () => {
  it('continues the turn once when the critic reports missing requirements', async () => {
    const ctx = testAgent({ jian: createCommandJian('') });
    ctx.configure({ tools: ['Write'] });
    await ctx.rpc.setPermission({ mode: 'yolo' });

    ctx.mockNextResponse(writeCall('call_w1', 'notes.txt'));
    ctx.mockNextResponse({ type: 'text', text: 'Done: wrote notes.txt.' });
    // Critic verdict.
    ctx.mockNextResponse({ type: 'text', text: 'SPEC_MISSING:\n- also update the README' });
    // Continuation round triggered by the critic.
    ctx.mockNextResponse({ type: 'text', text: 'Updated the README as well.' });

    await ctx.rpc.prompt({
      input: [{ type: 'text', text: 'Write notes.txt and update the README' }],
    });
    const events = await ctx.untilTurnEnd();

    expect(ctx.llmCalls).toHaveLength(4);
    const criticCall = ctx.llmCalls[2];
    expect(criticCall?.systemPrompt).toContain('specification-compliance reviewer');
    const criticInput = messageText(criticCall?.history.at(-1));
    expect(criticInput).toContain('Original user request');
    expect(criticInput).toContain('Automatic validation evidence');
    expect(criticInput).toContain('Automatic post-write validation did not complete');

    const followupTexts = ctx.llmCalls[3]?.history.map(messageText) ?? [];
    expect(
      followupTexts.some((text) => text.includes('LMcode internal specification review')),
    ).toBe(true);
    expect(followupTexts.some((text) => text.includes('also update the README'))).toBe(true);
    const criticReminder = ctx.agent.context.history.find(
      (message) =>
        message.origin?.kind === 'system_trigger' && message.origin.name === 'spec_critic',
    );
    expect(messageText(criticReminder)).toContain('<system-reminder>');
    expect(messageText(criticReminder)).toContain('not a new user message');
    expect(
      ctx.agent.context.history.filter((message) => message.origin?.kind === 'user'),
    ).toHaveLength(1);

    expect(events).toContainEqual(
      expect.objectContaining({
        event: 'turn.ended',
        args: expect.objectContaining({ reason: 'completed' }),
      }),
    );
  });

  it('prioritizes missing requirements over a contradictory SPEC_OK prefix', async () => {
    const ctx = testAgent({ jian: createCommandJian('') });
    ctx.configure({ tools: ['Write'] });
    await ctx.rpc.setPermission({ mode: 'yolo' });

    ctx.mockNextResponse(writeCall('call_w1', 'notes.txt'));
    ctx.mockNextResponse({ type: 'text', text: 'Done: wrote notes.txt.' });
    ctx.mockNextResponse({
      type: 'text',
      text: 'SPEC_OK\nSPEC_MISSING:\n- README was not updated',
    });
    ctx.mockNextResponse({ type: 'text', text: 'Updated the README.' });

    await ctx.rpc.prompt({ input: [{ type: 'text', text: 'Write notes.txt and update README' }] });
    await ctx.untilTurnEnd();

    expect(ctx.llmCalls).toHaveLength(4);
    const followupTexts = ctx.llmCalls[3]?.history.map(messageText) ?? [];
    expect(followupTexts.some((text) => text.includes('README was not updated'))).toBe(true);
  });

  it('completes without continuation when the critic returns a non-protocol verdict', async () => {
    const ctx = testAgent({ jian: createCommandJian('') });
    ctx.configure({ tools: ['Write'] });
    await ctx.rpc.setPermission({ mode: 'yolo' });

    ctx.mockNextResponse(writeCall('call_w1', 'notes.txt'));
    ctx.mockNextResponse({ type: 'text', text: 'Done: wrote notes.txt.' });
    ctx.mockNextResponse({
      type: 'text',
      text: 'Everything looks good overall. I would use SPEC_MISSING: only for a concrete gap.',
    });

    await ctx.rpc.prompt({ input: [{ type: 'text', text: 'Write notes.txt and update README' }] });
    await ctx.untilTurnEnd();

    const specCriticCalls = ctx.llmCalls.filter((call) =>
      call.systemPrompt.includes('specification-compliance reviewer'),
    );
    expect(specCriticCalls).toHaveLength(1);
    expect(ctx.llmCalls).toHaveLength(3);
    const historyTexts = ctx.agent.context.history.map(messageText);
    expect(
      historyTexts.some((text) => text.includes('returned no valid verdict')),
    ).toBe(false);
  });

  it('completes the turn when the critic request stalls', async () => {
    const ctx = testAgent({
      jian: createCommandJian(''),
      initialConfig: { providers: {}, enableSelfHealing: false },
    });
    ctx.configure({ tools: ['Write'] });
    await ctx.rpc.setPermission({ mode: 'yolo' });
    const rawGenerate = ctx.agent.rawGenerate.bind(ctx.agent);
    const criticStarted = createControlledPromise<AbortSignal | undefined>();
    vi.spyOn(ctx.agent, 'rawGenerate').mockImplementation(async (...args) => {
      if (args[1].includes('specification-compliance reviewer')) {
        criticStarted.resolve(args[5]?.signal);
        return new Promise<never>(() => {});
      }
      return rawGenerate(...args);
    });

    vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] });
    try {
      ctx.mockNextResponse(writeCall('call_w1', 'notes.txt'));
      ctx.mockNextResponse({ type: 'text', text: 'Done: wrote notes.txt.' });
      await ctx.rpc.prompt({ input: [{ type: 'text', text: 'Write notes.txt' }] });
      const signal = await criticStarted;
      await vi.advanceTimersByTimeAsync(30_000);

      expect(signal?.aborted).toBe(true);
      expect(await ctx.untilTurnEnd()).toContainEqual(expect.objectContaining({
        event: 'turn.ended',
        args: expect.objectContaining({ reason: 'completed' }),
      }));
      expect(ctx.llmCalls).toHaveLength(2);
    } finally {
      vi.useRealTimers();
    }
  });

  it('completes the turn without continuation when the critic approves', async () => {
    const ctx = testAgent({ jian: createCommandJian('') });
    ctx.configure({ tools: ['Write'] });
    await ctx.rpc.setPermission({ mode: 'yolo' });

    ctx.mockNextResponse(writeCall('call_w1', 'notes.txt'));
    ctx.mockNextResponse({ type: 'text', text: 'Done: wrote notes.txt.' });
    ctx.mockNextResponse({ type: 'text', text: 'SPEC_OK' });

    await ctx.rpc.prompt({ input: [{ type: 'text', text: 'Write notes.txt' }] });
    await ctx.untilTurnEnd();

    expect(ctx.llmCalls).toHaveLength(3);
    const historyTexts = ctx.agent.context.history.map(messageText);
    expect(
      historyTexts.some((text) => text.includes('LMcode internal specification review')),
    ).toBe(false);
  });

  it('uses the configured thinking level and a non-truncating output budget', async () => {
    const ctx = testAgent({ jian: createCommandJian('') });
    ctx.configure({ tools: ['Write'] });
    await ctx.rpc.setThinking({ level: 'high' });
    await ctx.rpc.setPermission({ mode: 'yolo' });
    const rawGenerate = ctx.agent.rawGenerate.bind(ctx.agent);
    let criticProvider: ChatProvider | undefined;
    vi.spyOn(ctx.agent, 'rawGenerate').mockImplementation(async (...args) => {
      if (args[1].includes('specification-compliance reviewer')) {
        criticProvider = args[0];
      }
      return rawGenerate(...args);
    });

    ctx.mockNextResponse(writeCall('call_w1', 'notes.txt'));
    ctx.mockNextResponse({ type: 'text', text: 'Done: wrote notes.txt.' });
    ctx.mockNextResponse({ type: 'text', text: 'SPEC_OK' });

    await ctx.rpc.prompt({ input: [{ type: 'text', text: 'Write notes.txt' }] });
    await ctx.untilTurnEnd();

    expect(criticProvider?.thinkingEffort).toBe('high');
    expect(
      (criticProvider as ChatProvider & { modelParameters: Record<string, unknown> })
        .modelParameters['max_completion_tokens'],
    ).toBe(8_192);
  });

  it('charges critic usage to the active goal before a later terminal update', async () => {
    const ctx = testAgent({
      jian: createCommandJian(''),
      initialConfig: { providers: {}, enableSelfHealing: false },
    });
    ctx.configure({ tools: ['Write', 'UpdateGoal'] });
    await ctx.rpc.setPermission({ mode: 'yolo' });
    await ctx.agent.goal.createGoal({ objective: 'Write notes and verify the result' });

    ctx.mockNextResponse(writeCall('call_w1', 'notes.txt'));
    ctx.mockNextResponse({ type: 'text', text: 'Done: wrote notes.txt.' });
    ctx.mockNextResponse({ type: 'text', text: 'SPEC_OK' });
    ctx.mockNextResponse({
      type: 'function',
      id: 'call_goal_blocked',
      name: 'UpdateGoal',
      arguments: JSON.stringify({ status: 'blocked' }),
    });

    await ctx.rpc.prompt({ input: [{ type: 'text', text: 'Write notes.txt' }] });
    await ctx.agent.turn.waitForCurrentTurn();

    const goal = ctx.agent.goal.getGoal().goal;
    expect(ctx.llmCalls).toHaveLength(4);
    expect(goal?.status).toBe('blocked');
    expect(goal?.tokensUsed).toBe(ctx.agent.usage.stats().totalTokens);
  });

  it('does not continue from a stale critic verdict after the goal is paused', async () => {
    const ctx = testAgent({
      jian: createCommandJian(''),
      initialConfig: { providers: {}, enableSelfHealing: false },
    });
    ctx.configure({ tools: ['Write'] });
    await ctx.rpc.setPermission({ mode: 'yolo' });
    await ctx.agent.goal.createGoal({ objective: 'Write notes without stale continuation' });
    const rawGenerate = ctx.agent.rawGenerate.bind(ctx.agent);
    const criticStarted = createControlledPromise<void>();
    const criticResponse = createControlledPromise<GenerateResult>();
    let mainCalls = 0;
    vi.spyOn(ctx.agent, 'rawGenerate').mockImplementation(async (...args) => {
      if (args[1].includes('specification-compliance reviewer')) {
        criticStarted.resolve();
        return criticResponse;
      }
      mainCalls += 1;
      return rawGenerate(...args);
    });

    ctx.mockNextResponse(writeCall('call_w1', 'notes.txt'));
    ctx.mockNextResponse({ type: 'text', text: 'Done: wrote notes.txt.' });
    ctx.mockNextResponse({ type: 'text', text: 'Main model must not continue.' });
    await ctx.rpc.prompt({ input: [{ type: 'text', text: 'Write notes.txt' }] });
    await criticStarted;
    await ctx.agent.goal.pauseGoal({ reason: 'Paused during specification review' });
    criticResponse.resolve({
      id: 'stale-spec-verdict',
      message: {
        role: 'assistant',
        content: [{ type: 'text', text: 'SPEC_MISSING:\n- add more detail' }],
        toolCalls: [],
      },
      usage: {
        inputOther: 7,
        output: 3,
        inputCacheRead: 0,
        inputCacheCreation: 0,
      },
      finishReason: 'completed',
      rawFinishReason: 'stop',
    });
    await ctx.agent.turn.waitForCurrentTurn();

    expect(mainCalls).toBe(2);
    expect(
      ctx.agent.context.history.some(
        (message) =>
          message.origin?.kind === 'system_trigger' && message.origin.name === 'spec_critic',
      ),
    ).toBe(false);
    expect(ctx.agent.goal.getGoal().goal?.status).toBe('paused');
  });

  it('skips the critic when enableSpecCritic is false', async () => {
    const ctx = testAgent({
      jian: createCommandJian(''),
      initialConfig: { providers: {}, enableSpecCritic: false },
    });
    ctx.configure({ tools: ['Write'] });
    await ctx.rpc.setPermission({ mode: 'yolo' });

    ctx.mockNextResponse(writeCall('call_w1', 'notes.txt'));
    ctx.mockNextResponse({ type: 'text', text: 'Done: wrote notes.txt.' });

    await ctx.rpc.prompt({ input: [{ type: 'text', text: 'Write notes.txt' }] });
    await ctx.untilTurnEnd();

    expect(ctx.llmCalls).toHaveLength(2);
  });

  it('skips the critic when the turn changed no files', async () => {
    const ctx = testAgent();
    ctx.configure();

    ctx.mockNextResponse({ type: 'text', text: 'Here is your answer.' });

    await ctx.rpc.prompt({ input: [{ type: 'text', text: 'Just answer a question' }] });
    await ctx.untilTurnEnd();

    expect(ctx.llmCalls).toHaveLength(1);
  });

  it('does not treat a coding "do not edit" prompt as a direct-answer review', async () => {
    const ctx = testAgent();
    ctx.configure();

    ctx.mockNextResponse({ type: 'text', text: 'I will only change src/sum.mjs.' });

    await ctx.rpc.prompt({
      input: [{ type: 'text', text: 'Fix the bug. Do not edit check.mjs or anything under test/.' }],
    });
    await ctx.untilTurnEnd();

    expect(ctx.llmCalls).toHaveLength(1);
  });

  it('injects and enforces an action model for observable guarantee answers', async () => {
    const ctx = testAgent({
      initialConfig: { providers: {}, enableSpecCritic: false },
    });
    ctx.configure();

    ctx.mockNextResponse({ type: 'text', text: '\u7b54\u6848\u662f 29\u3002' });
    ctx.mockNextResponse({
      type: 'text',
      text:
        '\u884c\u52a8\u6a21\u578b\uff1a\u5f62\u72b6\u53ef\u6478\u51fa\uff0c\u6240\u4ee5\u53ef\u4ee5\u5206\u522b\u51b3\u5b9a\u53d6 9 \u4e2a\u5706\u5f62\u548c 12 \u4e2a\u4e94\u89d2\u661f\u5f62\u3002\u7b54\u6848\u662f 21\u3002',
    });

    await ctx.rpc.prompt({
      input: [
        {
          type: 'text',
          text:
            '\u888b\u5b50\u91cc\u7cd6\u679c\u5f62\u72b6\u9760\u624b\u611f\u53ef\u5206\u8fa8\uff0c\u95ee\u6700\u5c11\u53d6\u591a\u5c11\u624d\u80fd\u4fdd\u8bc1\u6ee1\u8db3\u6761\u4ef6\u3002',
        },
      ],
    });
    await ctx.untilTurnEnd();

    expect(ctx.llmCalls).toHaveLength(2);
    const firstCallTexts = ctx.llmCalls[0]?.history.map(messageText) ?? [];
    expect(
      firstCallTexts.some((text) => text.includes('Requirement-fidelity reminder')),
    ).toBe(true);
    expect(firstCallTexts.some((text) => text.includes('r ') && text.includes('s '))).toBe(
      true,
    );

    const followupTexts = ctx.llmCalls[1]?.history.map(messageText) ?? [];
    expect(
      followupTexts.some((text) => text.includes('Requirement-fidelity check')),
    ).toBe(true);
    expect(followupTexts.some((text) => text.includes('blind-pool'))).toBe(true);
    const fidelityReminder = ctx.agent.context.history.find(
      (message) =>
        message.origin?.kind === 'system_trigger' &&
        message.origin.name === 'direct_answer_requirement_fidelity',
    );
    expect(messageText(fidelityReminder)).toContain('<system-reminder>');
  });

  it('reviews high-constraint direct answers even when no files changed', async () => {
    const ctx = testAgent();
    ctx.configure();

    ctx.mockNextResponse({
      type: 'text',
      text:
        '\u884c\u52a8\u6a21\u578b\uff1a\u53d6 r \u4e2a\u5706\u5f62\u3001s \u4e2a\u4e94\u89d2\u661f\u5f62\u3002\u7b54\u6848\u662f 29\u3002',
    });
    ctx.mockNextResponse({
      type: 'text',
      text: 'SPEC_MISSING:\n- ignored that shapes can be distinguished by touch',
    });
    ctx.mockNextResponse({
      type: 'text',
      text: '行动模型：形状可摸出，所以应决定取多少圆形和多少五角星形。答案是 21。',
    });

    await ctx.rpc.prompt({
      input: [
        {
          type: 'text',
          text:
            '袋子里糖果形状可分辨，问最少取多少才能保证满足条件。',
        },
      ],
    });
    await ctx.untilTurnEnd();

    expect(ctx.llmCalls).toHaveLength(3);
    const criticCall = ctx.llmCalls[1];
    expect(criticCall?.systemPrompt).toContain('direct-answer responses');
    expect(criticCall?.systemPrompt).toContain('distinguished by touch');
    expect(messageText(criticCall?.history.at(-1))).toContain('Files the agent changed');
    expect(messageText(criticCall?.history.at(-1))).toContain('(none)');

    const followupTexts = ctx.llmCalls[2]?.history.map(messageText) ?? [];
    expect(
      followupTexts.some((text) => text.includes('LMcode internal specification review')),
    ).toBe(true);
    expect(
      followupTexts.some((text) => text.includes('ignored that shapes can be distinguished')),
    ).toBe(true);
  });

  it('completes the turn when the critic call itself fails', async () => {
    const ctx = testAgent({ jian: createCommandJian('') });
    ctx.configure({ tools: ['Write'] });
    await ctx.rpc.setPermission({ mode: 'yolo' });
    const rawGenerate = ctx.agent.rawGenerate.bind(ctx.agent);
    vi.spyOn(ctx.agent, 'rawGenerate').mockImplementation((...args) => {
      if (args[1].includes('specification-compliance reviewer')) {
        throw new Error('critic unavailable');
      }
      return rawGenerate(...args);
    });

    ctx.mockNextResponse(writeCall('call_w1', 'notes.txt'));
    ctx.mockNextResponse({ type: 'text', text: 'Done: wrote notes.txt.' });

    await ctx.rpc.prompt({ input: [{ type: 'text', text: 'Write notes.txt' }] });
    const events = await ctx.untilTurnEnd();

    expect(ctx.llmCalls).toHaveLength(2);
    expect(events).toContainEqual(
      expect.objectContaining({
        event: 'turn.ended',
        args: expect.objectContaining({ reason: 'completed' }),
      }),
    );
  });

  it('does not inject or trigger direct-answer candy-riddle fidelity loops on Chinese coding prompts', async () => {
    const ctx = testAgent({
      jian: createCommandJian(''),
      initialConfig: { providers: {}, enableSpecCritic: false, enableSelfHealing: false },
    });
    ctx.configure({ tools: ['Write'] });
    await ctx.rpc.setPermission({ mode: 'yolo' });

    ctx.mockNextResponse(writeCall('call_canvas', 'canvas.html'));
    ctx.mockNextResponse({ type: 'text', text: '已完成 Canvas 动画，支持配色选择并保持 60fps。' });

    await ctx.rpc.prompt({
      input: [
        {
          type: 'text',
          text: '写一个 Canvas 动画，用户可选择配色并用 draw 函数渲染，保证至少 60fps。',
        },
      ],
    });
    await ctx.untilTurnEnd();

    expect(ctx.llmCalls).toHaveLength(2);
    const allTexts = ctx.agent.context.history.map(messageText);
    expect(allTexts.some((t) => t.includes('Requirement-fidelity'))).toBe(false);
    expect(allTexts.some((t) => t.includes('blind-pool'))).toBe(false);
  });
});

function writeCall(id: string, path: string): ToolCall {
  return {
    type: 'function',
    id,
    name: 'Write',
    arguments: JSON.stringify({ path, content: 'hello world\n' }),
  };
}

function messageText(message: Message | undefined): string {
  if (message === undefined) return '';
  if (typeof message.content === 'string') return message.content;
  return message.content
    .map((part) => (part.type === 'text' ? part.text : ''))
    .join('');
}
