import { describe, expect, it } from 'vitest';

import { resolveRealModel } from './providers';

describe('resolveRealModel', () => {

  it('skips when model or key is missing', () => {
    expect(resolveRealModel({}).skipReason).toMatch(/LMCODE_EVAL_MODEL/);
    expect(
      resolveRealModel({
        LMCODE_EVAL_MODEL: 'gpt-4o-mini',
      }).skipReason,
    ).toMatch(/LMCODE_EVAL_API_KEY/);
  });

  it('skips when the context window is unset', () => {
    const resolved = resolveRealModel({
      LMCODE_EVAL_MODEL: 'gpt-4o-mini',
      LMCODE_EVAL_API_KEY: 'sk-test',
      LMCODE_EVAL_PROVIDER: 'openai',
    });
    expect(resolved.setup).toBeUndefined();
    expect(resolved.skipReason).toMatch(/LMCODE_EVAL_MAX_CONTEXT/);
  });

  it('uses an explicit context window', () => {
    const resolved = resolveRealModel({
      LMCODE_EVAL_MODEL: 'gpt-4o-mini',
      LMCODE_EVAL_API_KEY: 'sk-test',
      LMCODE_EVAL_PROVIDER: 'openai',
      LMCODE_EVAL_MAX_CONTEXT: '128000',
    });
    expect(resolved.setup?.config.models?.['eval-model']?.maxContextSize).toBe(128000);
    expect(resolved.setup?.config.models?.['eval-model']?.maxOutputSize).toBeUndefined();
  });

  it('forwards optional LMCODE_EVAL_MAX_OUTPUT and rejects invalid values', () => {
    const ok = resolveRealModel({
      LMCODE_EVAL_MODEL: 'deepseek/deepseek-v4.1-flash',
      LMCODE_EVAL_API_KEY: 'sk-test',
      LMCODE_EVAL_PROVIDER: 'openai',
      LMCODE_EVAL_MAX_CONTEXT: '1000000',
      LMCODE_EVAL_MAX_OUTPUT: '32768',
    });
    expect(ok.setup?.config.models?.['eval-model']?.maxOutputSize).toBe(32768);

    const bad = resolveRealModel({
      LMCODE_EVAL_MODEL: 'deepseek/deepseek-v4.1-flash',
      LMCODE_EVAL_API_KEY: 'sk-test',
      LMCODE_EVAL_PROVIDER: 'openai',
      LMCODE_EVAL_MAX_CONTEXT: '1000000',
      LMCODE_EVAL_MAX_OUTPUT: '0',
    });
    expect(bad.setup).toBeUndefined();
    expect(bad.skipReason).toMatch(/LMCODE_EVAL_MAX_OUTPUT/);
  });

  it('forwards optional LMCODE_EVAL_HEADERS_JSON and rejects invalid JSON', () => {
    const ok = resolveRealModel({
      LMCODE_EVAL_MODEL: 'deepseek-v4.1-flash',
      LMCODE_EVAL_API_KEY: 'sk-test',
      LMCODE_EVAL_PROVIDER: 'openai',
      LMCODE_EVAL_MAX_CONTEXT: '1000000',
      LMCODE_EVAL_HEADERS_JSON: '{"x-custom":"val"}',
    });
    expect(ok.setup?.config.providers?.['eval']?.customHeaders).toEqual({ 'x-custom': 'val' });

    const bad = resolveRealModel({
      LMCODE_EVAL_MODEL: 'deepseek-v4.1-flash',
      LMCODE_EVAL_API_KEY: 'sk-test',
      LMCODE_EVAL_PROVIDER: 'openai',
      LMCODE_EVAL_MAX_CONTEXT: '1000000',
      LMCODE_EVAL_HEADERS_JSON: 'not-json',
    });
    expect(bad.setup).toBeUndefined();
    expect(bad.skipReason).toMatch(/LMCODE_EVAL_HEADERS_JSON/);
  });
});
