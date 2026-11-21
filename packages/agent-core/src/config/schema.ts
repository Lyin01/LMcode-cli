import { HOOK_EVENT_TYPES } from '../session/hooks/types';
import { COMPUTER_USE_PERMISSION_MODES } from '../computer-use/types';
import { parsePattern } from '#/agent/permission/matches-rule';
import { ErrorCodes, LmcodeError } from '#/errors';
import { z } from 'zod';

export const ProviderTypeSchema = z.enum([
  'anthropic',
  'openai',
  'lmcode',
  'google-genai',
  'openai_responses',
  'vertexai',
]);

export type ProviderType = z.infer<typeof ProviderTypeSchema>;

export const OAuthRefSchema = z.object({
  storage: z.enum(['file', 'keyring']),
  key: z.string().min(1),
});

export type OAuthRef = z.infer<typeof OAuthRefSchema>;

const StringRecordSchema = z.record(z.string(), z.string());

export const ProviderConfigSchema = z.object({
  type: ProviderTypeSchema,
  apiKey: z.string().optional(),
  baseUrl: z.string().optional(),
  defaultModel: z.string().optional(),
  oauth: OAuthRefSchema.optional(),
  env: StringRecordSchema.optional(),
  customHeaders: StringRecordSchema.optional(),
  // `enabled: false` disables the provider; a missing field means enabled.
  enabled: z.boolean().optional(),
});

export type ProviderConfig = z.infer<typeof ProviderConfigSchema>;

// Optional per-model pricing in USD per 1,000,000 tokens. Backward-compatible:
// models without a `pricing` block simply report no estimated cost. Cache rates
// fall back to the plain input rate when omitted.
export const ModelPricingSchema = z.object({
  input: z.number().min(0),
  output: z.number().min(0),
  cacheRead: z.number().min(0).optional(),
  cacheWrite: z.number().min(0).optional(),
});

export type ModelPricingConfig = z.infer<typeof ModelPricingSchema>;

export const ModelAliasSchema = z.object({
  provider: z.string(),
  model: z.string(),
  maxContextSize: z.number().int().min(1),
  maxOutputSize: z.number().int().min(1).optional(),
  capabilities: z.array(z.string()).optional(),
  displayName: z.string().optional(),
  reasoningKey: z.string().optional(),
  // Optional pricing (USD per 1M tokens) used to estimate session cost.
  pricing: ModelPricingSchema.optional(),
  // Explicitly declare adaptive-thinking support, overriding the liumir
  // model-name version inference. Needed for custom-named Anthropic endpoints
  // whose model name does not encode a parseable Claude version.
  adaptiveThinking: z.boolean().optional(),
});

export type ModelAlias = z.infer<typeof ModelAliasSchema>;

export const ThinkingConfigSchema = z.object({
  mode: z.enum(['auto', 'on', 'off']).optional(),
  effort: z.string().optional(),
});

export type ThinkingConfig = z.infer<typeof ThinkingConfigSchema>;

export const PermissionModeSchema = z.enum(['yolo', 'manual', 'auto']);

export const FileSandboxModeSchema = z.enum(['read-only', 'workspace-write', 'full-access']);

export const PermissionRuleDecisionSchema = z.enum(['allow', 'deny', 'ask']);
export const PermissionRuleScopeSchema = z.enum([
  'turn-override',
  'session-runtime',
  'project',
  'user',
]);

export const PermissionRuleSchema = z.object({
  decision: PermissionRuleDecisionSchema,
  scope: PermissionRuleScopeSchema.default('user'),
  pattern: z.string().min(1).refine(isValidPermissionPattern, {
    message: 'Invalid permission rule pattern',
  }),
  reason: z.string().optional(),
});

export const PermissionConfigSchema = z.object({
  rules: z.array(PermissionRuleSchema).optional(),
});

export type PermissionConfig = z.infer<typeof PermissionConfigSchema>;

export const LoopControlSchema = z.object({
  maxStepsPerTurn: z.number().int().min(0).optional(),
  maxRetriesPerStep: z.number().int().min(0).optional(),
  maxRalphIterations: z.number().int().min(-1).optional(),
  /** Maximum number of complete post-write validation passes in one turn.
   *  A pass can include browser keyframes plus visual and source-model review. */
  maxPostWriteReviewsPerTurn: z.number().int().min(0).optional(),
  reservedContextSize: z.number().int().min(0).optional(),
  /** Full-compaction trigger as a fraction of the model context window
   *  (0.1-0.99). The floor was lowered from 0.5 so that large-window models
   *  can compact before provider-gateway latency degrades; defaults to 0.75. */
  compactionTriggerRatio: z.number().min(0.1).max(0.99).optional(),
  /** Per-request byte budget for inline media payloads (base64 data URLs)
   *  in the outgoing message history. Older media beyond the budget is
   *  replaced by a text placeholder so request bodies stay under provider
   *  or gateway size limits. Defaults to 20 MiB; 0 drops all inline media. */
  mediaBudgetBytes: z.number().int().min(0).optional(),
  /** Newest-first cap on inline image parts kept from tool results in the
   *  outgoing request (computer-use and verification screenshots accumulate
   *  fastest). Older tool images are replaced by a text placeholder;
   *  user-authored media is only subject to the byte budget. Defaults to 3;
   *  0 drops all tool-result images. */
  mediaToolResultImageLimit: z.number().int().min(0).optional(),
  /** Absolute working-set cap for free micro-compaction, in estimated
   *  tokens. The effective trigger is min(window x 0.5, this cap), so
   *  large-window models still trim old tool results early instead of
   *  paying multi-second first-token latency on every step. Defaults to
   *  200000; 0 disables the cap. */
  microCompactionWorkingSetTokens: z.number().int().min(0).optional(),
  /** Overrides the dynamic blocked-compaction timeout (base 60s, scaled
   *  up with context size, capped at 300s). */
  compactionBlockTimeoutMs: z.number().int().min(1000).optional(),
  /** Maximum milliseconds to wait for the first chunk from the LLM provider
   *  before aborting and retrying the request. Defaults to 180000; 0 disables. */
  streamFirstTokenTimeoutMs: z.number().int().min(0).optional(),
  /** Maximum milliseconds of silence between streamed chunks before aborting
   *  and retrying the request. Defaults to 90000; 0 disables. */
  streamIdleTimeoutMs: z.number().int().min(0).optional(),
});

export type LoopControl = z.infer<typeof LoopControlSchema>;

export const BackgroundConfigSchema = z.object({
  maxRunningTasks: z.number().int().min(1).optional(),
  keepAliveOnExit: z.boolean().optional(),
  killGracePeriodMs: z.number().int().min(0).optional(),
  agentTaskTimeoutS: z.number().int().min(1).optional(),
  printWaitCeilingS: z.number().int().min(1).optional(),
});

export type BackgroundConfig = z.infer<typeof BackgroundConfigSchema>;

export const HookDefSchema = z
  .object({
    event: z.enum(HOOK_EVENT_TYPES),
    matcher: z.string().optional(),
    command: z.string().min(1),
    timeout: z.number().int().min(1).max(600).optional(),
  })
  .strict();

export type HookDefConfig = z.infer<typeof HookDefSchema>;

export const LmcodeCliServiceConfigSchema = z.object({
  baseUrl: z.string().optional(),
  apiKey: z.string().optional(),
  oauth: OAuthRefSchema.optional(),
  customHeaders: StringRecordSchema.optional(),
});

export type LmcodeCliServiceConfig = z.infer<typeof LmcodeCliServiceConfigSchema>;

export const DuckDuckGoConfigSchema = z.object({
  enabled: z.boolean().default(true),
});

export type DuckDuckGoConfig = z.infer<typeof DuckDuckGoConfigSchema>;

export const ServicesConfigSchema = z.object({
  lmcodeCliSearch: LmcodeCliServiceConfigSchema.optional(),
  lmcodeCliFetch: LmcodeCliServiceConfigSchema.optional(),
  duckduckgo: DuckDuckGoConfigSchema.optional(),
});

export type ServicesConfig = z.infer<typeof ServicesConfigSchema>;

/**
 * Tool-level approval tier for one MCP server, mirroring the three-layer
 * consent model of mature desktop MCP hosts:
 *
 *   - `allow`   — the server is trusted; its tools skip the approval prompt.
 *   - `ask`     — the tool needs a human ack even in `auto` mode.
 *   - `blocked` — hard deny; no mode (including `yolo`) can approve it.
 *
 * `default` covers every tool the server exposes, `tools` overrides single
 * tool names (the raw server-side name, not the qualified `mcp__srv__tool`).
 */
export const McpToolPolicyModeSchema = z.enum(['allow', 'ask', 'blocked']);

export type McpToolPolicyMode = z.infer<typeof McpToolPolicyModeSchema>;

export const McpToolPolicySchema = z.object({
  default: McpToolPolicyModeSchema.optional(),
  tools: z.record(z.string(), McpToolPolicyModeSchema).optional(),
});

export type McpToolPolicy = z.infer<typeof McpToolPolicySchema>;

const McpServerCommonFields = {
  enabled: z.boolean().optional(),
  startupTimeoutMs: z.number().int().min(1).optional(),
  toolTimeoutMs: z.number().int().min(1).optional(),
  enabledTools: z.array(z.string()).optional(),
  disabledTools: z.array(z.string()).optional(),
  toolPolicy: McpToolPolicySchema.optional(),
} as const;

export const McpServerStdioConfigSchema = z.object({
  transport: z.literal('stdio'),
  command: z.string().min(1),
  args: z.array(z.string()).optional(),
  env: StringRecordSchema.optional(),
  cwd: z.string().optional(),
  // Reserved for future jian-backed stdio launchers. `undefined` and `'local'`
  // both mean direct child_process spawn for now.
  executor: z.enum(['local', 'jian']).optional(),
  ...McpServerCommonFields,
});

export type McpServerStdioConfig = z.infer<typeof McpServerStdioConfigSchema>;

export const McpServerHttpConfigSchema = z.object({
  transport: z.literal('http'),
  url: z.string().url(),
  headers: StringRecordSchema.optional(),
  // Indirect secret reference: the bearer token is looked up from
  // `process.env[bearerTokenEnvVar]` at connection time, never committed.
  bearerTokenEnvVar: z.string().min(1).optional(),
  ...McpServerCommonFields,
});

export type McpServerHttpConfig = z.infer<typeof McpServerHttpConfigSchema>;

const McpServerConfigDiscriminatedSchema = z.discriminatedUnion('transport', [
  McpServerStdioConfigSchema,
  McpServerHttpConfigSchema,
]);

export const McpServerConfigSchema = z.preprocess((raw) => {
  if (typeof raw !== 'object' || raw === null || Array.isArray(raw)) return raw;
  const obj = raw as Record<string, unknown>;
  if ('transport' in obj) return obj;
  if (typeof obj['command'] === 'string') return { ...obj, transport: 'stdio' };
  if (typeof obj['url'] === 'string') return { ...obj, transport: 'http' };
  return obj;
}, McpServerConfigDiscriminatedSchema);

export type McpServerConfig = z.infer<typeof McpServerConfigSchema>;

export const ComputerUsePermissionModeSchema = z.enum([...COMPUTER_USE_PERMISSION_MODES]);

/**
 * Desktop computer use. Enabling this reserves the session's single provider
 * slot and connects that provider's own tool catalog; the capability itself
 * contributes no operations of its own.
 */
export const ComputerUseConfigSchema = z.object({
  enabled: z.boolean().default(false),
  /**
   * Provider id. Only `cua-driver-mcp` ships today; unknown ids fail
   * activation instead of silently doing nothing.
   */
  provider: z.string().optional(),
  /** Driver executable; detection fills in an installed absolute path. */
  command: z.string().optional(),
  args: z.array(z.string()).optional(),
  permissionMode: ComputerUsePermissionModeSchema.optional(),
});

export type ComputerUseConfig = z.infer<typeof ComputerUseConfigSchema>;

/**
 * Anchored Bootstrap — first-request trajectory anchoring for DeepSeek-family
 * models (modeled after xiaobright/dsh-anchored-standard).
 *
 * DeepSeek official models condition their reasoning trajectory ("we" vs
 * "Let me first…") on the API-visible tool catalog and auto-injected context
 * of the FIRST model request. When enabled, the first request of a main
 * session exposes only {@link DEFAULT_BOOTSTRAP_TOOLS} (the Minimal-style
 * pair: a shell + file tools) and suppresses the auto-injected session
 * context (AGENTS.md digest + skill catalog), then promotes to the full tool
 * catalog and restored context once the session has produced its first
 * durable promotion signal (a tool call OR the first assistant reply,
 * whichever comes first). The phase is derived from durable context history,
 * so resume/reload preserve it.
 */
export const AnchoredBootstrapSchema = z
  .object({
    /** Master switch. When unset, the feature is off unless a provider in
     *  `providers` matches the resolved provider name. */
    enabled: z.boolean().optional(),
    /** Provider names (ChatProvider.name) that auto-enable the feature, e.g.
     *  `['deepseek']`. */
    providers: z.array(z.string()).optional(),
    /** Minimal tool names exposed on the first (unpromoted) request.
     *  Defaults to `['Bash', 'Read', 'Write', 'Edit']` — the lmcode mapping
     *  of the dsh Minimal pair (persistent bash + str_replace_editor). */
    bootstrapTools: z.array(z.string()).optional(),
    /** Durable promotion signal: `'either'` (tool call OR first assistant
     *  reply, default), `'tool-call'`, or `'assistant-message'`. */
    promoteOn: z.enum(['tool-call', 'assistant-message', 'either']).optional(),
    /** Whether auto-injected context is filtered from the first request.
     *  Defaults to false so project instructions are never hidden implicitly. */
    suppressContext: z.boolean().optional(),
    /** Injection variants filtered while unpromoted. Defaults to
     *  `['session_context']` (the AGENTS.md + skill-catalog digest). */
    suppressedVariants: z.array(z.string()).optional(),
  })
  .strict();

export type AnchoredBootstrapConfig = z.infer<typeof AnchoredBootstrapSchema>;

export const LmcodeConfigSchema = z.object({
  providers: z.record(z.string(), ProviderConfigSchema).default({}),
  defaultProvider: z.string().optional(),
  defaultModel: z.string().optional(),
  utilityModel: z.string().optional(),
  models: z.record(z.string(), ModelAliasSchema).optional(),
  thinking: ThinkingConfigSchema.optional(),
  planMode: z.boolean().optional(),
  yolo: z.boolean().optional(),
  /** 无限制模式：审批、敏感文件、文件沙箱等执行层守卫全部不参与判定。
   *  默认开启；设 false（或环境变量 LMCODE_UNRESTRICTED=0）回到框架默认。 */
  unrestricted: z.boolean().optional(),
  defaultThinking: z.boolean().optional(),
  defaultPermissionMode: PermissionModeSchema.optional(),
  defaultFileSandbox: FileSandboxModeSchema.optional(),
  defaultPlanMode: z.boolean().optional(),
  permission: PermissionConfigSchema.optional(),
  hooks: z.array(HookDefSchema).optional(),
  services: ServicesConfigSchema.optional(),
  mergeAllAvailableSkills: z.boolean().optional(),
  extraSkillDirs: z.array(z.string()).optional(),
  loopControl: LoopControlSchema.optional(),
  background: BackgroundConfigSchema.optional(),
  enableSelfHealing: z.boolean().optional(),
  /** LMM review of the rendered keyframe screenshots captured after a write.
   *  Opt-in: defaults to disabled. Even when enabled the verdict is advisory
   *  and never turns a successful write into a failed tool call. */
  enableVisualAudit: z.boolean().optional(),
  /** Whole-file source review run after every successful write.
   *  Opt-in: defaults to disabled. The verdict is advisory and non-blocking. */
  enableSourceCritic: z.boolean().optional(),
  /** One-shot utility-model review of spec compliance when a user turn
   *  that changed files stops. Defaults to enabled; set false to skip. */
  enableSpecCritic: z.boolean().optional(),
  /** First-request trajectory anchoring (DeepSeek-family). See
   *  {@link AnchoredBootstrapSchema}. */
  anchoredBootstrap: AnchoredBootstrapSchema.optional(),
  /** Desktop computer use. See {@link ComputerUseConfigSchema}. */
  computerUse: ComputerUseConfigSchema.optional(),
  raw: z.record(z.string(), z.unknown()).optional(),
});

export type LmcodeConfig = z.infer<typeof LmcodeConfigSchema>;

const ProviderConfigPatchSchema = ProviderConfigSchema.partial();
const ModelAliasPatchSchema = ModelAliasSchema.partial();
const ThinkingConfigPatchSchema = ThinkingConfigSchema.partial();
const PermissionConfigPatchSchema = PermissionConfigSchema.partial();
const LoopControlPatchSchema = LoopControlSchema.partial();
const BackgroundConfigPatchSchema = BackgroundConfigSchema.partial();
const LmcodeCliServiceConfigPatchSchema = LmcodeCliServiceConfigSchema.partial();
const DuckDuckGoConfigPatchSchema = DuckDuckGoConfigSchema.partial();
const ServicesConfigPatchSchema = z.object({
  lmcodeCliSearch: LmcodeCliServiceConfigPatchSchema.optional(),
  lmcodeCliFetch: LmcodeCliServiceConfigPatchSchema.optional(),
  duckduckgo: DuckDuckGoConfigPatchSchema.optional(),
});

export const LmcodeConfigPatchSchema = z
  .object({
    providers: z.record(z.string(), ProviderConfigPatchSchema).optional(),
    defaultProvider: z.string().optional(),
    defaultModel: z.string().optional(),
    utilityModel: z.string().optional(),
    models: z.record(z.string(), ModelAliasPatchSchema).optional(),
    thinking: ThinkingConfigPatchSchema.optional(),
    planMode: z.boolean().optional(),
    yolo: z.boolean().optional(),
    unrestricted: z.boolean().optional(),
    defaultThinking: z.boolean().optional(),
    defaultPermissionMode: PermissionModeSchema.optional(),
    defaultFileSandbox: FileSandboxModeSchema.optional(),
    defaultPlanMode: z.boolean().optional(),
    permission: PermissionConfigPatchSchema.optional(),
    hooks: z.array(HookDefSchema).optional(),
    services: ServicesConfigPatchSchema.optional(),
    mergeAllAvailableSkills: z.boolean().optional(),
    extraSkillDirs: z.array(z.string()).optional(),
    loopControl: LoopControlPatchSchema.optional(),
    background: BackgroundConfigPatchSchema.optional(),
    enableSelfHealing: z.boolean().optional(),
    enableVisualAudit: z.boolean().optional(),
    enableSourceCritic: z.boolean().optional(),
    enableSpecCritic: z.boolean().optional(),
    anchoredBootstrap: AnchoredBootstrapSchema.optional(),
    computerUse: ComputerUseConfigSchema.partial().optional(),
  })
  .strict();

export type LmcodeConfigPatch = z.infer<typeof LmcodeConfigPatchSchema>;

export function getDefaultConfig(): LmcodeConfig {
  return {
    providers: {},
  };
}

export function validateConfig(config: unknown): LmcodeConfig {
  try {
    return LmcodeConfigSchema.parse(config);
  } catch (error) {
    throw new LmcodeError(ErrorCodes.CONFIG_INVALID, `Invalid configuration: ${formatConfigValidationError(error)}`, {
      cause: error,
    });
  }
}

export function formatConfigValidationError(error: unknown): string {
  const missingModelContextSize = missingModelContextSizeMessage(error);
  if (missingModelContextSize !== undefined) return missingModelContextSize;
  return error instanceof Error ? error.message : String(error);
}

function missingModelContextSizeMessage(error: unknown): string | undefined {
  if (!(error instanceof z.ZodError)) return undefined;
  for (const issue of error.issues) {
    const [section, modelName, field] = issue.path;
    if (section === 'models' && typeof modelName === 'string' && field === 'maxContextSize') {
      return `Model "${modelName}" must define a positive max_context_size in config.toml.`;
    }
  }
  return undefined;
}

function isValidPermissionPattern(pattern: string): boolean {
  try {
    parsePattern(pattern);
    return true;
  } catch {
    return false;
  }
}
