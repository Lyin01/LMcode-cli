import { mkdtempSync } from 'node:fs';
import { readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'pathe';

import { afterEach, describe, expect, it } from 'vitest';

import { ErrorCodes, LmcodeError } from '../../src/errors';
import {
  LmcodeConfigSchema,
  ensureConfigFile,
  mergeConfigPatch,
  parseConfigString,
  parseBooleanEnv,
  readConfigFile,
  resolveConfigPath,
  resolveConfigValue,
  resolveLmcodeHome,
  validateConfig,
  writeConfigFile,
} from '../../src/config';

const tempDirs: string[] = [];

afterEach(async () => {
  for (const dir of tempDirs.splice(0)) {
    await rm(dir, { recursive: true, force: true });
  }
});

function makeTempDir(): string {
  const dir = mkdtempSync(join(tmpdir(), 'lmcode-core-config-'));
  tempDirs.push(dir);
  return dir;
}

function expectLmcodeErrorCode(fn: () => unknown, code: string): void {
  try {
    fn();
  } catch (error) {
    expect(error).toBeInstanceOf(LmcodeError);
    expect((error as LmcodeError).code).toBe(code);
    return;
  }
  throw new Error('expected function to throw');
}

const COMPLETE_TOML = `
default_model = "lmcode/lmcode-for-coding"
utility_model = "lmcode/lmcode-for-coding"
default_thinking = true
default_permission_mode = "auto"
default_plan_mode = false
merge_all_available_skills = true
extra_skill_dirs = ["~/team-skills", ".agents/team-skills"]
theme = "dark"

[providers."managed:lmcode"]
type = "lmcode"
base_url = "https://api.lmcode.com/coding/v1"
api_key = "sk-file"
custom_headers = { "X-Test" = "1" }

[providers."managed:lmcode".env]
GOOGLE_CLOUD_PROJECT = "project-1"

[models."lmcode/lmcode-for-coding"]
provider = "managed:lmcode"
model = "lmcode-for-coding"
max_context_size = 262144
capabilities = ["image_in", "thinking", "video_in"]
display_name = "LMcode for Coding"

[thinking]
mode = "auto"
effort = "medium"

[permission]
mode = "manual"

[[permission.rules]]
decision = "deny"
scope = "user"
pattern = "Bash(rm *)"
reason = "no rm"

[[permission.allow]]
tool = "Read"
match = "src/**"
reason = "read src"

[loop_control]
max_steps_per_run = 42
max_retries_per_step = 3
max_post_write_reviews_per_turn = 2
reserved_context_size = 50000
compaction_trigger_ratio = 0.85
media_tool_result_image_limit = 4
micro_compaction_working_set_tokens = 150000

[background]
max_running_tasks = 4
keep_alive_on_exit = false
kill_grace_period_ms = 2000
agent_task_timeout_s = 900
print_wait_ceiling_s = 3600

[[hooks]]
event = "PreToolUse"
matcher = "Shell"
command = "echo pre"
timeout = 5

[[hooks]]
event = "Stop"
command = "echo stop"

[services.lmcode_cli_search]
base_url = "https://api.lmcode.com/coding/v1/search"
api_key = "sk-search"
custom_headers = { "X-Search" = "1" }

[services.lmcode_cli_fetch]
base_url = "https://api.lmcode.com/coding/v1/fetch"
api_key = "sk-fetch"

[notifications]
claim_stale_after_ms = 15000
`;

describe('harness config TOML loader', () => {
  it('parses the current config.toml shape through explicit field mappings', () => {
    const config = parseConfigString(COMPLETE_TOML, 'config.toml');

    expect(config.defaultModel).toBe('lmcode/lmcode-for-coding');
    expect(config.utilityModel).toBe('lmcode/lmcode-for-coding');
    expect(config.defaultThinking).toBe(true);
    expect(config.defaultPermissionMode).toBe('auto');
    expect(config.defaultPlanMode).toBe(false);
    expect(config.mergeAllAvailableSkills).toBe(true);
    expect(config.extraSkillDirs).toEqual(['~/team-skills', '.agents/team-skills']);
    expect(config.providers['managed:lmcode']).toMatchObject({
      type: 'lmcode',
      baseUrl: 'https://api.lmcode.com/coding/v1',
      apiKey: 'sk-file',
      env: { GOOGLE_CLOUD_PROJECT: 'project-1' },
      customHeaders: { 'X-Test': '1' },
    });
    expect(config.models?.['lmcode/lmcode-for-coding']).toMatchObject({
      provider: 'managed:lmcode',
      model: 'lmcode-for-coding',
      maxContextSize: 262144,
      capabilities: ['image_in', 'thinking', 'video_in'],
      displayName: 'LMcode for Coding',
    });
    expect(config.thinking).toEqual({ mode: 'auto', effort: 'medium' });
    expect(config.permission).toEqual({
      rules: [
        {
          decision: 'deny',
          scope: 'user',
          pattern: 'Bash(rm *)',
          reason: 'no rm',
        },
        {
          decision: 'allow',
          scope: 'user',
          pattern: 'Read(src/**)',
          reason: 'read src',
        },
      ],
    });
    expect(config.loopControl).toMatchObject({
      maxStepsPerTurn: 42,
      maxRetriesPerStep: 3,
      maxPostWriteReviewsPerTurn: 2,
      reservedContextSize: 50000,
      compactionTriggerRatio: 0.85,
      mediaToolResultImageLimit: 4,
      microCompactionWorkingSetTokens: 150000,
    });
    expect(config.background?.agentTaskTimeoutS).toBe(900);
    expect(config.hooks).toEqual([
      {
        event: 'PreToolUse',
        matcher: 'Shell',
        command: 'echo pre',
        timeout: 5,
      },
      {
        event: 'Stop',
        command: 'echo stop',
      },
    ]);
    expect(config.services?.lmcodeCliSearch?.customHeaders).toEqual({ 'X-Search': '1' });
    expect(config.services?.lmcodeCliFetch?.apiKey).toBe('sk-fetch');

    expect('theme' in config).toBe(false);
    expect(config.raw?.['theme']).toBe('dark');
    expect(config.raw?.['notifications']).toEqual({ claim_stale_after_ms: 15000 });
  });

  it('loads defaults for absent files and writes typed fields without dropping raw sections', async () => {
    const dir = makeTempDir();
    const configPath = join(dir, 'config.toml');

    expect(readConfigFile(configPath)).toEqual({ providers: {} });

    const config = parseConfigString(COMPLETE_TOML, configPath);
    const loopControl = config.loopControl;
    expect(loopControl).toBeDefined();
    await writeConfigFile(configPath, {
      ...config,
      defaultModel: 'lmcode/lmcode-for-coding',
      loopControl: {
        ...loopControl!,
        maxStepsPerTurn: 7,
        maxPostWriteReviewsPerTurn: 1,
      },
    });

    const text = await readFile(configPath, 'utf-8');
    expect(text).toContain('default_model = "lmcode/lmcode-for-coding"');
    expect(text).toContain('default_permission_mode = "auto"');
    expect(text).toContain('extra_skill_dirs = [ "~/team-skills", ".agents/team-skills" ]');
    expect(text).not.toContain('default_yolo');
    expect(text).toContain('[[permission.rules]]');
    expect(text).toContain('pattern = "Bash(rm *)"');
    expect(text).toContain('pattern = "Read(src/**)"');
    expect(text).not.toContain('[[permission.allow]]');
    expect(text).toContain('max_steps_per_turn = 7');
    expect(text).toContain('max_post_write_reviews_per_turn = 1');
    expect(text).toContain('media_tool_result_image_limit = 4');
    expect(text).toContain('micro_compaction_working_set_tokens = 150000');
    expect(text).toContain('GOOGLE_CLOUD_PROJECT = "project-1"');
    expect(text).toContain('theme = "dark"');
    expect(text).toContain('claim_stale_after_ms = 15000');
    expect(text).toContain('[[hooks]]');
    expect(text).toContain('event = "PreToolUse"');
    expect(text).toContain('command = "echo pre"');

    const reloaded = readConfigFile(configPath);
    expect(reloaded.loopControl?.maxStepsPerTurn).toBe(7);
    expect(reloaded.loopControl?.maxPostWriteReviewsPerTurn).toBe(1);
    expect(reloaded.loopControl?.mediaToolResultImageLimit).toBe(4);
    expect(reloaded.loopControl?.microCompactionWorkingSetTokens).toBe(150000);
    expect(reloaded.hooks?.[0]?.event).toBe('PreToolUse');
    expect(reloaded.raw?.['theme']).toBe('dark');
  });

  it('creates a parseable default config scaffold without changing runtime defaults', async () => {
    const dir = makeTempDir();
    const configPath = join(dir, 'config.toml');

    await ensureConfigFile(configPath);

    const text = await readFile(configPath, 'utf-8');
    expect(text).toContain('Runtime settings for LMcode.');
    expect(text).not.toMatch(/^default_thinking =/m);
    expect(text).not.toMatch(/^default_model =/m);

    const config = readConfigFile(configPath);
    expect(config.providers).toEqual({});
    expect(config.defaultModel).toBeUndefined();
    expect(config.defaultThinking).toBeUndefined();
  });

  it('does not overwrite an existing config file', async () => {
    const dir = makeTempDir();
    const configPath = join(dir, 'config.toml');
    const existing = 'default_model = "custom"\n';
    await writeFile(configPath, existing, 'utf-8');

    await ensureConfigFile(configPath);

    await expect(readFile(configPath, 'utf-8')).resolves.toBe(existing);
  });

  it('drops deprecated default_yolo when rewriting config files', async () => {
    const dir = makeTempDir();
    const configPath = join(dir, 'config.toml');
    const config = parseConfigString('default_yolo = true\n', configPath);

    expect(config.defaultPermissionMode).toBeUndefined();

    await writeConfigFile(configPath, config);

    const text = await readFile(configPath, 'utf-8');
    expect(text).not.toContain('default_yolo');
    expect(text).not.toContain('default_permission_mode');
  });

  it('rejects invalid TOML and invalid schema with LmcodeError(config.invalid)', () => {
    expectLmcodeErrorCode(
      () => parseConfigString('[[[', 'broken.toml'),
      ErrorCodes.CONFIG_INVALID,
    );
    expectLmcodeErrorCode(
      () =>
        parseConfigString(
          `
[providers.bad]
type = "not-a-provider"
`,
          'broken.toml',
        ),
      ErrorCodes.CONFIG_INVALID,
    );
    expectLmcodeErrorCode(
      () =>
        parseConfigString(
          `
[[permission.rules]]
decision = "deny"
pattern = "Bash(rm *"
`,
          'broken.toml',
        ),
      ErrorCodes.CONFIG_INVALID,
    );
  });

  it('parses hooks config from TOML arrays of tables', () => {
    const config = parseConfigString(
      `
[[hooks]]
event = "PreToolUse"
matcher = "Shell"
command = "echo hi"
timeout = 5
`,
      'hooks.toml',
    );

    expect(config.hooks).toEqual([
      {
        event: 'PreToolUse',
        matcher: 'Shell',
        command: 'echo hi',
        timeout: 5,
      },
    ]);
  });

  it('rejects invalid hooks config', () => {
    expectLmcodeErrorCode(
      () =>
        parseConfigString(
          `
hooks = [{ type = "pre-tool-call", command = "echo hi" }]
`,
          'hooks.toml',
        ),
      ErrorCodes.CONFIG_INVALID,
    );
  });
});

describe('harness config schema and patch merge', () => {
  it('accepts the empty public config and requires model context size in full configs', () => {
    expect(LmcodeConfigSchema.parse({})).toEqual({ providers: {} });
    expect(() =>
      validateConfig({
        providers: {
          local: { type: 'openai', apiKey: 'sk-test' },
        },
        models: {
          broken: { provider: 'local', model: 'gpt-test' },
        },
      }),
    ).toThrow(/max_context_size/);
  });

  it('deep-merges validated patches while preserving existing typed and raw data', () => {
    const base = parseConfigString(COMPLETE_TOML);
    const merged = mergeConfigPatch(base, {
      providers: {
        'managed:lmcode': {
          apiKey: 'sk-patched',
          baseUrl: undefined,
        },
      },
      models: {
        'lmcode/lmcode-for-coding': {
          capabilities: ['tool_use'],
        },
      },
      thinking: {
        effort: 'high',
      },
    });

    expect(merged.providers['managed:lmcode']).toMatchObject({
      type: 'lmcode',
      baseUrl: 'https://api.lmcode.com/coding/v1',
      apiKey: 'sk-patched',
      env: { GOOGLE_CLOUD_PROJECT: 'project-1' },
    });
    expect(merged.models?.['lmcode/lmcode-for-coding']).toMatchObject({
      provider: 'managed:lmcode',
      model: 'lmcode-for-coding',
      maxContextSize: 262144,
      capabilities: ['tool_use'],
    });
    expect(merged.thinking).toEqual({ mode: 'auto', effort: 'high' });
    expect(merged.hooks).toEqual(base.hooks);
    expect(merged.raw?.['theme']).toBe('dark');
  });

  it('rejects unknown fields in config patches', () => {
    expectLmcodeErrorCode(
      () => mergeConfigPatch({ providers: {} }, { theme: 'dark' } as never),
      ErrorCodes.CONFIG_INVALID,
    );
  });

  it('replaces hooks arrays in config patches', () => {
    const base = parseConfigString(COMPLETE_TOML);
    const merged = mergeConfigPatch(base, {
      hooks: [{ event: 'Notification', matcher: 'task_completed', command: 'echo notified' }],
    });

    expect(merged.hooks).toEqual([
      { event: 'Notification', matcher: 'task_completed', command: 'echo notified' },
    ]);
  });

  it('accepts maxOutputSize on a model alias and round-trips it', () => {
    const parsed = LmcodeConfigSchema.parse({
      providers: { local: { type: 'anthropic', apiKey: 'sk-test' } },
      models: {
        opus: {
          provider: 'local',
          model: 'claude-opus-4-7',
          maxContextSize: 200000,
          maxOutputSize: 32000,
        },
      },
    });
    expect(parsed.models?.['opus']).toMatchObject({
      maxContextSize: 200000,
      maxOutputSize: 32000,
    });
  });

  it('leaves maxOutputSize undefined when omitted', () => {
    const parsed = LmcodeConfigSchema.parse({
      providers: { local: { type: 'anthropic', apiKey: 'sk-test' } },
      models: {
        opus: {
          provider: 'local',
          model: 'claude-opus-4-7',
          maxContextSize: 200000,
        },
      },
    });
    expect(parsed.models?.['opus']?.maxOutputSize).toBeUndefined();
  });

  it('rejects maxOutputSize <= 0', () => {
    expect(() =>
      LmcodeConfigSchema.parse({
        providers: { local: { type: 'anthropic', apiKey: 'sk-test' } },
        models: {
          opus: {
            provider: 'local',
            model: 'claude-opus-4-7',
            maxContextSize: 200000,
            maxOutputSize: 0,
          },
        },
      }),
    ).toThrow();
  });
});

describe('config path env override', () => {
  it('uses LMCODE_HOME when no explicit homeDir is supplied', () => {
    const environment = { LMCODE_HOME: '/tmp/lmcode-from-env' };

    expect(resolveLmcodeHome(undefined, environment)).toBe('/tmp/lmcode-from-env');
    expect(resolveLmcodeHome('/tmp/lmcode-explicit', environment)).toBe(
      '/tmp/lmcode-explicit',
    );
    expect(resolveConfigPath({}, environment)).toBe('/tmp/lmcode-from-env/config.toml');
    expect(resolveConfigPath({ configPath: '/tmp/custom.toml' }, environment)).toBe(
      '/tmp/custom.toml',
    );
  });

  it('isolates development state from an inherited production home', () => {
    const environment = {
      LMCODE_RUNTIME_ENV: 'development',
      LMCODE_HOME: '/tmp/lmcode-production',
      LMCODE_DEVELOPMENT_HOME: '/tmp/lmcode-development',
    };

    expect(resolveLmcodeHome(undefined, environment)).toBe('/tmp/lmcode-development');
    expect(resolveConfigPath({}, environment)).toBe('/tmp/lmcode-development/config.toml');
    expect(resolveLmcodeHome('/tmp/lmcode-explicit', environment)).toBe(
      '/tmp/lmcode-explicit',
    );
  });

  it('rejects a development home that resolves to the production home', () => {
    const environment = {
      LMCODE_RUNTIME_ENV: 'development',
      LMCODE_HOME: '/tmp/lmcode-shared',
      LMCODE_DEVELOPMENT_HOME: '/tmp/lmcode-shared',
    };

    expect(() => resolveLmcodeHome(undefined, environment)).toThrow(
      'must not point at the production',
    );
  });
});

describe('config value env override helpers', () => {
  it('parses boolean env values', () => {
    expect(parseBooleanEnv('1')).toBe(true);
    expect(parseBooleanEnv(' true ')).toBe(true);
    expect(parseBooleanEnv('yes')).toBe(true);
    expect(parseBooleanEnv('on')).toBe(true);
    expect(parseBooleanEnv('0')).toBe(false);
    expect(parseBooleanEnv(' false ')).toBe(false);
    expect(parseBooleanEnv('no')).toBe(false);
    expect(parseBooleanEnv('off')).toBe(false);
    expect(parseBooleanEnv('')).toBeUndefined();
    expect(parseBooleanEnv('maybe')).toBeUndefined();
  });

  it('resolves env before config before default', () => {
    expect(
      resolveConfigValue({
        env: { LMCODE_TEST_FLAG: '0' },
        envKey: 'LMCODE_TEST_FLAG',
        configValue: true,
        defaultValue: true,
        parseEnv: parseBooleanEnv,
      }),
    ).toBe(false);

    expect(
      resolveConfigValue({
        env: {},
        envKey: 'LMCODE_TEST_FLAG',
        configValue: false,
        defaultValue: true,
        parseEnv: parseBooleanEnv,
      }),
    ).toBe(false);

    expect(
      resolveConfigValue({
        env: {},
        envKey: 'LMCODE_TEST_FLAG',
        defaultValue: true,
        parseEnv: parseBooleanEnv,
      }),
    ).toBe(true);
  });

  it('ignores invalid env values', () => {
    expect(
      resolveConfigValue({
        env: { LMCODE_TEST_FLAG: 'invalid' },
        envKey: 'LMCODE_TEST_FLAG',
        configValue: false,
        defaultValue: true,
        parseEnv: parseBooleanEnv,
      }),
    ).toBe(false);
  });
});

describe('config TOML round-trip fidelity', () => {
  it('persists anchored_bootstrap, runtime feature toggles, duckduckgo, model pricing, and stream timeouts', async () => {
    const dir = makeTempDir();
    const configPath = join(dir, 'config.toml');

    const inputToml = `
unrestricted = false
enable_self_healing = true
enable_visual_audit = true
enable_source_critic = true
enable_spec_critic = false

[providers.deepseek]
type = "openai"
base_url = "https://api.deepseek.com/v1"
api_key = "sk-ds"

[models."deepseek/deepseek-reasoner"]
provider = "deepseek"
model = "deepseek-reasoner"
max_context_size = 131072

[models."deepseek/deepseek-reasoner".pricing]
input = 0.55
output = 2.19
cache_read = 0.14
cache_write = 0.55

[loop_control]
stream_first_token_timeout_ms = 240000
stream_idle_timeout_ms = 120000

[anchored_bootstrap]
enabled = true
providers = ["deepseek"]
bootstrap_tools = ["Bash", "Read", "Write", "Edit"]
promote_on = "either"
suppress_context = true
suppressed_variants = ["session_context"]

[services.duckduckgo]
enabled = false
`;

    const parsed = parseConfigString(inputToml, configPath);
    expect(parsed.unrestricted).toBe(false);
    expect(parsed.enableSelfHealing).toBe(true);
    expect(parsed.enableVisualAudit).toBe(true);
    expect(parsed.enableSourceCritic).toBe(true);
    expect(parsed.enableSpecCritic).toBe(false);
    expect(parsed.models?.['deepseek/deepseek-reasoner']?.pricing).toEqual({
      input: 0.55,
      output: 2.19,
      cacheRead: 0.14,
      cacheWrite: 0.55,
    });
    expect(parsed.loopControl).toMatchObject({
      streamFirstTokenTimeoutMs: 240000,
      streamIdleTimeoutMs: 120000,
    });
    expect(parsed.anchoredBootstrap).toEqual({
      enabled: true,
      providers: ['deepseek'],
      bootstrapTools: ['Bash', 'Read', 'Write', 'Edit'],
      promoteOn: 'either',
      suppressContext: true,
      suppressedVariants: ['session_context'],
    });
    expect(parsed.services?.duckduckgo).toEqual({ enabled: false });

    const patched = mergeConfigPatch(parsed, {
      unrestricted: true,
      enableVisualAudit: false,
      anchoredBootstrap: {
        enabled: false,
        providers: ['deepseek', 'custom'],
        promoteOn: 'tool-call',
        suppressContext: false,
      },
      services: {
        duckduckgo: { enabled: true },
      },
      loopControl: {
        streamFirstTokenTimeoutMs: 0,
        streamIdleTimeoutMs: 60000,
      },
    });
    await writeConfigFile(configPath, patched);

    const writtenText = await readFile(configPath, 'utf-8');
    expect(writtenText).toContain('unrestricted = true');
    expect(writtenText).toContain('enable_self_healing = true');
    expect(writtenText).toContain('enable_visual_audit = false');
    expect(writtenText).toContain('enable_source_critic = true');
    expect(writtenText).toContain('enable_spec_critic = false');
    expect(writtenText).toContain('cache_read = 0.14');
    expect(writtenText).toContain('cache_write = 0.55');
    expect(writtenText).toContain('stream_first_token_timeout_ms = 0');
    expect(writtenText).toContain('stream_idle_timeout_ms = 60000');
    expect(writtenText).toContain('[anchored_bootstrap]');
    expect(writtenText).toContain('promote_on = "tool-call"');
    expect(writtenText).toContain('[services.duckduckgo]');

    const reloaded = readConfigFile(configPath);
    expect(reloaded.unrestricted).toBe(true);
    expect(reloaded.enableSelfHealing).toBe(true);
    expect(reloaded.enableVisualAudit).toBe(false);
    expect(reloaded.enableSourceCritic).toBe(true);
    expect(reloaded.enableSpecCritic).toBe(false);
    expect(reloaded.models?.['deepseek/deepseek-reasoner']?.pricing).toEqual({
      input: 0.55,
      output: 2.19,
      cacheRead: 0.14,
      cacheWrite: 0.55,
    });
    expect(reloaded.anchoredBootstrap).toMatchObject({
      enabled: false,
      providers: ['deepseek', 'custom'],
      promoteOn: 'tool-call',
      suppressContext: false,
    });
    expect(reloaded.services?.duckduckgo).toEqual({ enabled: true });
    expect(reloaded.loopControl).toMatchObject({
      streamFirstTokenTimeoutMs: 0,
      streamIdleTimeoutMs: 60000,
    });
  });
});
