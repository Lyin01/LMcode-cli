import { z } from 'zod'

/**
 * Wire-boundary schemas for the desktop IPC surface.
 *
 * The main process validates every structured or enum-constrained argument at
 * the `secureInvoke` boundary (see `main/ipc/handler.ts`) before it reaches
 * business logic. The renderer is sandboxed and CSP-restricted, but the IPC
 * bridge is still a wire boundary: a compromised or buggy renderer must not be
 * able to smuggle malformed payloads (empty ids, invalid enum values, wrong
 * object shapes) past the trust boundary. This mirrors the "validate at the
 * wire boundary" invariant of the deepseek-harness reference.
 */

// ── Scalars and enums ─────────────────────────────────────────────

export const sessionIdSchema = z.string().trim().min(1)

export const permissionModeSchema = z.enum(['yolo', 'manual', 'auto'])

export const goalStatusSchema = z.enum(['active', 'complete', 'paused', 'blocked'])

export const gitDiscardScopeSchema = z.enum(['unstaged', 'all'])

const gitHunkSectionKindSchema = z.enum(['staged', 'unstaged'])

const gitHunkActionSchema = z.enum(['stage', 'unstage', 'revert'])

const approvalDecisionSchema = z.enum(['approved', 'rejected', 'cancelled'])

// ── Structured payloads ───────────────────────────────────────────

const promptAttachmentInputSchema = z.discriminatedUnion('source', [
  z.object({
    source: z.literal('path'),
    kind: z.enum(['text', 'image']),
    filePath: z.string().trim().min(1),
  }),
  z.object({
    source: z.literal('inline'),
    kind: z.literal('image'),
    name: z.string().trim().min(1),
    dataUrl: z.string().min(1),
  }),
])

export const desktopPromptRequestSchema = z.object({
  text: z.string(),
  attachments: z.array(promptAttachmentInputSchema),
})

export const createSessionOptionsSchema = z
  .object({
    workDir: z.string().trim().optional(),
    noProject: z.boolean().optional(),
    model: z.string().optional(),
    thinking: z.string().optional(),
    permission: permissionModeSchema.optional(),
  })
  .superRefine((value, ctx) => {
    const workDir = value.workDir ?? ''
    if (value.noProject === true) {
      if (workDir.length > 0) {
        ctx.addIssue({
          code: z.ZodIssueCode.custom,
          message: 'A no-project session cannot also specify a project directory',
          path: ['workDir'],
        })
      }
      return
    }
    if (workDir.length === 0) {
      ctx.addIssue({
        code: z.ZodIssueCode.custom,
        message: 'A project directory is required to create a desktop session',
        path: ['workDir'],
      })
    }
  })

export const createCronJobInputSchema = z.object({
  cron: z.string().trim().min(1),
  prompt: z.string(),
  recurring: z.boolean().optional(),
})

export const gitHunkActionInputSchema = z.object({
  filePath: z.string().trim().min(1),
  sectionKind: gitHunkSectionKindSchema,
  hunkIndex: z.number().int().nonnegative(),
  action: gitHunkActionSchema,
})

export const approvalResponsePayloadSchema = z.object({
  requestId: z.string().trim().min(1),
  response: z.object({
    decision: approvalDecisionSchema,
    scope: z.enum(['session']).optional(),
    feedback: z.string().optional(),
    selectedLabel: z.string().optional(),
  }),
})

export const questionResponsePayloadSchema = z.object({
  requestId: z.string().trim().min(1),
  // The question result is a reverse-RPC response whose shape is owned by the
  // agent-core consumer; the desktop only forwards it. `null` is a real value
  // (the question was dismissed), and a payload that omits the key must land
  // on it here: forwarding `undefined` would reach the consumer's answer
  // normalization as a non-null result, where `Object.keys(undefined)` throws
  // and surfaces as a misleading "failed to ask the user" turn error.
  result: z.unknown().nullable().default(null),
})

const mcpToolPolicyModeSchema = z.enum(['allow', 'ask', 'blocked'])

const mcpToolPolicyObjectSchema = z
  .object({
    default: mcpToolPolicyModeSchema.optional(),
    tools: z.record(z.string(), mcpToolPolicyModeSchema).optional(),
  })
  .strict()

const mcpNonEmptyValueSchema = z
  .string()
  .trim()
  .min(1)
  .refine((value) => !value.includes('\0'), {
    message: 'Value must not contain NUL bytes',
  })

const mcpHttpUrlSchema = z
  .string()
  .trim()
  .refine(
    (value) => {
      try {
        const parsed = new URL(value)
        return parsed.protocol === 'http:' || parsed.protocol === 'https:'
      } catch {
        return false
      }
    },
    { message: 'MCP server URL must use http:// or https://' },
  )

const mcpServerCommonFields = {
  enabled: z.boolean().optional(),
  startupTimeoutMs: z.number().int().min(1).max(600_000).optional(),
  toolTimeoutMs: z.number().int().min(1).max(600_000).optional(),
  enabledTools: z.array(z.string().min(1)).optional(),
  disabledTools: z.array(z.string().min(1)).optional(),
  toolPolicy: mcpToolPolicyObjectSchema.optional(),
} as const

const mcpStdioServerConfigSchema = z
  .object({
    transport: z.literal('stdio').optional(),
    command: mcpNonEmptyValueSchema,
    args: z
      .array(
        z.string().refine((value) => !value.includes('\0'), {
          message: 'Argument must not contain NUL bytes',
        }),
      )
      .optional(),
    env: z.record(z.string(), z.string()).optional(),
    cwd: mcpNonEmptyValueSchema.optional(),
    executor: z.enum(['local', 'jian']).optional(),
    ...mcpServerCommonFields,
  })
  .strict()

const mcpHttpServerConfigSchema = z
  .object({
    transport: z.literal('http').optional(),
    url: mcpHttpUrlSchema,
    headers: z.record(z.string(), z.string()).optional(),
    bearerTokenEnvVar: mcpNonEmptyValueSchema.optional(),
    ...mcpServerCommonFields,
  })
  .strict()

export const mcpServerConfigSchema = z.union([
  mcpStdioServerConfigSchema,
  mcpHttpServerConfigSchema,
])

/**
 * MCP server tool approval policy. `null` is accepted so the renderer can
 * clear a policy without inventing a sentinel value; it maps to `undefined`
 * ("no policy configured") in the main process.
 */
export const mcpToolPolicySchema = z.union([mcpToolPolicyObjectSchema, z.null()])

// ── Argument tuples (one per validated channel) ───────────────────

export const createSessionArgsSchema = z.tuple([createSessionOptionsSchema])

export const promptArgsSchema = z.tuple([sessionIdSchema, desktopPromptRequestSchema])

export const setPermissionArgsSchema = z.tuple([sessionIdSchema, permissionModeSchema])

export const setPlanModeArgsSchema = z.tuple([sessionIdSchema, z.boolean()])

export const createGoalArgsSchema = z.tuple([sessionIdSchema, z.string().trim().min(1), z.boolean()])

export const updateGoalStatusArgsSchema = z.tuple([sessionIdSchema, goalStatusSchema])

export const createCronJobArgsSchema = z.tuple([sessionIdSchema, createCronJobInputSchema])

export const addMcpServerArgsSchema = z.tuple([
  sessionIdSchema,
  z.string().trim().min(1),
  mcpServerConfigSchema,
])

export const setMcpToolPolicyArgsSchema = z.tuple([
  sessionIdSchema,
  z.string().trim().min(1),
  mcpToolPolicySchema,
])

export const applyGitHunkActionArgsSchema = z.tuple([sessionIdSchema, gitHunkActionInputSchema])

export const setComputerUseEnabledArgsSchema = z.tuple([sessionIdSchema, z.boolean()])

export const setGitFileStagedArgsSchema = z.tuple([
  sessionIdSchema,
  z.string().trim().min(1),
  z.boolean(),
])

export const discardGitFileChangesArgsSchema = z.tuple([
  sessionIdSchema,
  z.string().trim().min(1),
  gitDiscardScopeSchema,
])

export const respondApprovalArgsSchema = z.tuple([approvalResponsePayloadSchema])

export const respondQuestionArgsSchema = z.tuple([questionResponsePayloadSchema])

export const worktreeHandoffArgsSchema = z.tuple([sessionIdSchema, z.string().trim().min(1)])

export const openPathArgsSchema = z.tuple([z.string()])

export const openExternalArgsSchema = z.tuple([z.string()])

export const sessionIdArgsSchema = z.tuple([sessionIdSchema])

export const setModelArgsSchema = z.tuple([sessionIdSchema, z.string().trim().min(1)])

export const setThinkingArgsSchema = z.tuple([sessionIdSchema, z.string().trim().min(1)])

export const undoHistoryArgsSchema = z.tuple([
  sessionIdSchema,
  z.number().int().positive(),
])

export const compactSessionArgsSchema = z.preprocess(
  (value) =>
    Array.isArray(value) ? value.filter((entry) => entry !== undefined) : value,
  z.union([z.tuple([sessionIdSchema]), z.tuple([sessionIdSchema, z.string()])]),
)

export const setConfigArgsSchema = z.tuple([z.record(z.string(), z.unknown())])

export const idArgsSchema = z.tuple([z.string().trim().min(1)])

export const renameSessionArgsSchema = z.tuple([sessionIdSchema, z.string().trim().min(1)])

export const setAllGitFilesStagedArgsSchema = z.tuple([sessionIdSchema, z.boolean()])

export const commitGitChangesArgsSchema = z.tuple([sessionIdSchema, z.string().trim().min(1)])

export const writeTerminalArgsSchema = z.tuple([sessionIdSchema, z.string()])

/** sessionId + a non-empty name/id (MCP server, skill, cron job, task, git path). */
export const sessionNamedArgsSchema = z.tuple([sessionIdSchema, z.string().trim().min(1)])

export const activateSkillArgsSchema = z.preprocess(
  (value) =>
    Array.isArray(value) ? value.filter((entry) => entry !== undefined) : value,
  z.union([
    sessionNamedArgsSchema,
    z.tuple([sessionIdSchema, z.string().trim().min(1), z.string()]),
  ]),
)

export const searchMemoriesArgsSchema = z.tuple([z.string().max(4_000)])

// ── Purge（会话覆盖段 / 规则库 / 技能）──────────────────────────

export const purgeTextArgsSchema = z.tuple([z.string().max(256 * 1024)])

export const purgeRevertArgsSchema = z.tuple([z.boolean()])

export const purgeRuleIdSchema = z.string().trim().min(1).max(64)

export const purgeRuleSaveArgsSchema = z.tuple([purgeRuleIdSchema, z.string().max(256 * 1024)])

export const purgeRuleToggleArgsSchema = z.tuple([purgeRuleIdSchema, z.boolean()])

export const purgeIdArgsSchema = z.tuple([purgeRuleIdSchema])

export const purgePresetModeSchema = z.enum(['replace', 'append', 'rule'])

export const purgeUsePresetArgsSchema = z.tuple([purgeRuleIdSchema, purgePresetModeSchema])

export const setRemoteEnabledArgsSchema = z.tuple([z.boolean()])

export const setRemotePortArgsSchema = z.tuple([
  z.number().int().min(1_024).max(65_535),
])

export const saveTextFileArgsSchema = z.tuple([
  z.object({
    suggestedName: z.string(),
    content: z.string(),
  }),
])

export const filePathArgsSchema = z.tuple([z.string().trim().min(1)])

export const inlineImageArgsSchema = z.tuple([
  z.string().trim().min(1),
  z.string().min(1),
])

export const optionalStringArgsSchema = z.preprocess(
  (value) =>
    Array.isArray(value) ? value.filter((entry) => entry !== undefined) : value,
  z.union([z.tuple([]), z.tuple([z.string()])]),
)

export const optionalBooleanArgsSchema = z.preprocess(
  (value) =>
    Array.isArray(value) ? value.filter((entry) => entry !== undefined) : value,
  z.union([z.tuple([]), z.tuple([z.boolean()])]),
)

/**
 * Validate an IPC argument list against a tuple schema. Returns the parsed
 * arguments, or throws a descriptive error naming the offending channel.
 * Pure and side-effect free so it can be unit-tested directly.
 */
export function parseIpcArgs(schema: z.ZodType<unknown[]>, args: unknown[], channel: string): unknown[] {
  const result = schema.safeParse(args)
  if (result.success) return result.data

  const detail = result.error.issues
    .map((issue) => `${issue.path.join('.') || '(root)'}: ${issue.message}`)
    .join('; ')
  throw new Error(`Invalid IPC arguments on "${channel}": ${detail}`)
}
