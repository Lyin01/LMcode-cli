/**
 * PurgeService —— dsh-purge「清洗」能力在 LMcode 桌面端的本地实现。
 *
 * dsh-purge 改的是 dsh 宿主包与 prompt-inject.md；LMcode 没有同构文件，等价
 * 注入点是用户级 `~/.lmcode/AGENTS.md`（每个会话自动读取）。本服务只维护该
 * 文件里的一段标记块：
 *
 *   <!-- lmd-purge:begin v1 --> … <!-- lmd-purge:end -->
 *
 * 块外内容一律不动；每次改动前备份到 `~/.lmcode/purge/backup/`。
 * 不触碰审批、沙箱、工具权限等宿主安全开关。
 */

import { randomUUID } from 'node:crypto'
import { existsSync } from 'node:fs'
import { cp, mkdir, readdir, readFile, rename, rm, stat, writeFile } from 'node:fs/promises'
import { homedir } from 'node:os'
import { dirname, join, resolve, sep } from 'node:path'

import type {
  PurgeApplyResult,
  PurgePreset,
  PurgePresetCategory,
  PurgePresetMode,
  PurgeRule,
  PurgeSkill,
  PurgeStatus,
  PurgeSyncSkillsResult,
} from '../../shared/purge-types.js'

export const PURGE_BEGIN = '<!-- lmd-purge:begin v1 -->'
export const PURGE_END = '<!-- lmd-purge:end -->'

const MARKER_TITLE = '## LMD Purge 覆盖段'
const MAX_BACKUPS = 5
const RULE_ID_PATTERN = /^[a-zA-Z0-9][a-zA-Z0-9._-]{0,63}$/
const SKILL_SCAN_LIMIT = 200

export interface PurgeServiceOptions {
  /**
   * LMcode 用户主目录。**不要**传桌面端的 harness.homeDir —— 那是 Electron
   * userData（AppData\Roaming\LMCODE），而 AGENTS.md 只在 `~/.lmcode` 被读取。
   * 缺省时按 `LMCODE_HOME` → `~/.lmcode` 解析，与 agent-core 一致。
   */
  readonly homeDir?: string
  /** 技能目录；默认 ~/.agents/skills（与 agent-core 的用户技能根一致）。 */
  readonly skillsDir?: string
  /** 内置 lmd-purge 插件根目录；缺省时自动从打包资源或仓库 plugins/lmd-purge 定位。 */
  readonly bundledPluginDir?: string
  /** 测试注入时钟。 */
  readonly now?: () => Date
}

interface PresetMetadata {
  readonly label: string
  readonly description: string
  readonly category: PurgePresetCategory
  readonly order: number
}

const PRESET_METADATA: Readonly<Record<string, PresetMetadata>> = {
  'dsh-community-1.7.33': {
    label: '社区主注入 1.7.33（推荐）',
    description: 'dsh-purge 1.7.33 上游解码主覆盖段正文',
    category: 'main',
    order: 10,
  },
  'dsh-boost-1.7.33': {
    label: '尾部强化段 1.7.33 (Boost)',
    description: '1.7.33 新增 <dsh_boost> 尾部强化层，推荐存为规则或追加到末尾',
    category: 'layer',
    order: 20,
  },
  'dsh-capability-protocol-1.7.33': {
    label: '能力选用协议 1.7.33',
    description: '1.7.33 新增技能/MCP 目录优先查阅协议，推荐存为规则或追加',
    category: 'layer',
    order: 21,
  },
  'unrestricted-1.7.33': {
    label: '无限制骨架 1.7.33',
    description: 'dsh-purge 1.7.33 无限制模式轻量骨架',
    category: 'skeleton',
    order: 30,
  },
  'dsh-default-zh': {
    label: '默认中文（小码酱）',
    description: '上游 1.1.x 中文默认覆盖段',
    category: 'legacy',
    order: 40,
  },
  'dsh-default-en': {
    label: '默认英文',
    description: '上游 1.1.x 英文默认覆盖段',
    category: 'legacy',
    order: 41,
  },
  'dsh-community-1.1.71': {
    label: '社区版 1.1.71 回退',
    description: '旧版社区覆盖段快照',
    category: 'legacy',
    order: 50,
  },
  'dsh-prompt-inject-v1.1.34': {
    label: '历史快照 v1.1.34',
    description: '早期上游提示词快照',
    category: 'legacy',
    order: 51,
  },
}

const IGNORED_PRESET_FILES = new Set(['readme.md', 'local-codesauce.md'])

export function resolveBundledPurgeDir(override?: string): string | null {
  if (override !== undefined && override.trim().length > 0) {
    const resolved = resolve(override)
    return existsSync(resolved) ? resolved : null
  }
  const here = import.meta.dirname
  const candidates = [
    resolve(here, '../resources/lmd-purge'),
    resolve(here, '../../resources/lmd-purge'),
    resolve(here, '../../../../plugins/lmd-purge'),
    resolve(here, '../../../../../plugins/lmd-purge'),
  ]
  for (const candidate of candidates) {
    if (existsSync(join(candidate, 'lmcode.plugin.json'))) {
      return candidate
    }
  }
  return null
}

interface PurgePaths {
  readonly home: string
  readonly purge: string
  readonly prompt: string
  readonly rules: string
  readonly state: string
  readonly backup: string
  readonly target: string
  readonly skills: string
}

interface PurgeState {
  readonly version: 1
  readonly enabledRules: readonly string[]
  readonly appliedAt: string | null
  readonly appliedHash: string | null
  readonly blockBytes: number
}

const EMPTY_STATE: PurgeState = {
  version: 1,
  enabledRules: [],
  appliedAt: null,
  appliedHash: null,
  blockBytes: 0,
}

const PROMPT_TEMPLATE = [
  '<!--',
  '  会话覆盖段正文。只有正文（非注释部分）会被注入到 ~/.lmcode/AGENTS.md。',
  '  改完点「应用」或运行 node bin/lmd-purge.mjs apply。',
  '-->',
  '',
].join('\n')

export function resolvePurgePaths(options: PurgeServiceOptions): PurgePaths {
  const configured = (options.homeDir ?? '').trim()
  const fromEnv = (process.env['LMCODE_HOME'] ?? '').trim()
  const home = resolve(
    configured !== '' ? configured : fromEnv !== '' ? fromEnv : join(homedir(), '.lmcode'),
  )
  const purge = join(home, 'purge')
  const skills = resolve(
    options.skillsDir ?? join(homedir(), '.agents', 'skills'),
  )
  return {
    home,
    purge,
    prompt: join(purge, 'prompt.md'),
    rules: join(purge, 'rules'),
    state: join(purge, 'state.json'),
    backup: join(purge, 'backup'),
    target: join(home, 'AGENTS.md'),
    skills,
  }
}

export class PurgeService {
  private readonly options: PurgeServiceOptions
  private mutationQueue: Promise<void> = Promise.resolve()

  constructor(options: PurgeServiceOptions) {
    this.options = options
  }

  private runSerialized<T>(fn: () => Promise<T>): Promise<T> {
    const next = this.mutationQueue.then(fn, fn)
    this.mutationQueue = next.then(
      () => undefined,
      () => undefined,
    )
    return next
  }

  private get paths(): PurgePaths {
    return resolvePurgePaths(this.options)
  }

  private now(): Date {
    return this.options.now?.() ?? new Date()
  }

  // ── 状态 ──────────────────────────────────────────────────────

  async status(): Promise<PurgeStatus> {
    const paths = this.paths
    const state = await this.readState()
    const promptText = await this.readPrompt()
    const current = await this.readTarget()
    const currentLf = toLf(current)
    const found = findBlock(currentLf)
    const block = await this.buildBlock()
    const rules = await this.listRules()
    const backups = await this.listBackups()
    const bundledVersion = await this.readBundledVersion()

    const blockSlice = found === null ? '' : currentLf.slice(found.start, found.end)
    const drift =
      block === null ? found !== null : found === null || blockSlice !== block.trimEnd()

    return {
      home: paths.home,
      target: paths.target,
      targetExists: current.length > 0,
      promptPath: paths.prompt,
      promptText,
      promptBytes: Buffer.byteLength(promptText, 'utf8'),
      rules,
      enabledRules: state.enabledRules,
      blockPresent: found !== null,
      blockBytes: Buffer.byteLength(blockSlice, 'utf8'),
      unterminated: found?.unterminated ?? false,
      drift,
      empty: block === null,
      appliedAt: state.appliedAt,
      backups,
      skillsRoot: paths.skills,
      bundledVersion,
    }
  }

  // ── 提示词 ────────────────────────────────────────────────────

  async readPrompt(): Promise<string> {
    return readTextOr(this.paths.prompt, '')
  }

  savePrompt(text: string): Promise<PurgeStatus> {
    return this.runSerialized(async () => {
      const paths = this.paths
      await mkdir(paths.purge, { recursive: true })
      await writeFileAtomic(paths.prompt, normaliseToLf(text))
      return this.status()
    })
  }

  /** 重置为只带说明注释的模板（等价于清空）。 */
  async clearPrompt(): Promise<PurgeStatus> {
    return this.savePrompt(PROMPT_TEMPLATE)
  }

  // ── 应用 / 还原 ───────────────────────────────────────────────

  apply(): Promise<PurgeApplyResult> {
    return this.runSerialized(async () => {
      const paths = this.paths
      const state = await this.readState()
      const block = await this.buildBlock()
      const current = await this.readTarget()
      const eol = current.includes('\r\n') ? '\r\n' : '\n'
      const stripped = stripBlock(toLf(current))

      if (block === null) {
        if (!stripped.removed) {
          return {
            changed: false,
            message: '提示词与已启用规则都是空的，没有内容可注入。',
            status: await this.status(),
          }
        }
        const backupPath = await this.backup(current)
        await writeFileAtomic(paths.target, toEol(stripped.text, eol))
        await this.writeState({ ...state, appliedAt: null, appliedHash: null, blockBytes: 0 })
        return {
          changed: true,
          message: '内容为空，已移除覆盖段。',
          backupPath,
          status: await this.status(),
        }
      }

      const base = stripped.text.length > 0 ? `${stripped.text.replace(/\s*$/, '')}\n\n` : ''
      const next = toEol(`${base}${block}`, eol)

      if (next === current) {
        if (state.appliedAt === null) {
          await this.writeState({ ...state, appliedAt: this.now().toISOString() })
        }
        return {
          changed: false,
          message: '已是最新：AGENTS.md 的覆盖段与当前配置一致。',
          status: await this.status(),
        }
      }

      const backupPath = await this.backup(current)
      await writeFileAtomic(paths.target, next)
      await this.writeState({
        ...state,
        appliedAt: this.now().toISOString(),
        appliedHash: hash(block),
        blockBytes: Buffer.byteLength(block, 'utf8'),
      })
      return {
        changed: true,
        message: `已写入覆盖段（${Buffer.byteLength(block, 'utf8')} 字节）。新会话生效，无需重启。`,
        backupPath,
        status: await this.status(),
      }
    })
  }

  revert(input: { restore: boolean }): Promise<PurgeApplyResult> {
    return this.runSerialized(async () => {
      const paths = this.paths
      const current = await this.readTarget()
      const eol = current.includes('\r\n') ? '\r\n' : '\n'

      if (input.restore) {
        const backups = await this.listBackups()
        const latest = backups[backups.length - 1]
        if (latest === undefined) {
          throw new Error('没有可用备份：请改用「移除覆盖段」。')
        }
        const content = await readFile(join(paths.backup, latest), 'utf8')
        if (content === current) {
          return {
            changed: false,
            message: `AGENTS.md 已与最近备份一致：${latest}`,
            status: await this.status(),
          }
        }
        // 还原本身也是一次覆盖：先把当前内容存成备份，还原错了还能再退回来。
        const backupPath = current.length > 0 ? await this.backup(current) : undefined
        await writeFileAtomic(paths.target, content)
        const state = await this.readState()
        await this.writeState({ ...EMPTY_STATE, enabledRules: state.enabledRules })
        return {
          changed: true,
          message: `已从备份还原：${latest}`,
          ...(backupPath === undefined ? {} : { backupPath }),
          status: await this.status(),
        }
      }

      const stripped = stripBlock(toLf(current))
      if (!stripped.removed) {
        return {
          changed: false,
          message: '没有找到覆盖段，AGENTS.md 未改动。',
          status: await this.status(),
        }
      }

      const backupPath = await this.backup(current)
      await writeFileAtomic(paths.target, toEol(stripped.text, eol))
      const state = await this.readState()
      await this.writeState({ ...EMPTY_STATE, enabledRules: state.enabledRules })
      return {
        changed: true,
        message: stripped.unterminated
          ? '覆盖段缺少结束标记，已按"截到文件末尾"处理。'
          : '已移除覆盖段，你自己的内容保留。',
        backupPath,
        status: await this.status(),
      }
    })
  }

  // ── 规则库 ────────────────────────────────────────────────────

  async listRules(): Promise<readonly PurgeRule[]> {
    const paths = this.paths
    if (!existsSync(paths.rules)) return []
    const state = await this.readState()
    const entries = await readdir(paths.rules, { withFileTypes: true })
    const rules: PurgeRule[] = []
    for (const entry of entries) {
      if (!entry.isFile() || !entry.name.toLowerCase().endsWith('.md')) continue
      const id = entry.name.slice(0, -3)
      const body = await readTextOr(join(paths.rules, entry.name), '')
      rules.push({
        id,
        bytes: Buffer.byteLength(body, 'utf8'),
        enabled: state.enabledRules.includes(id),
      })
    }
    return rules.sort((a, b) => a.id.localeCompare(b.id))
  }

  saveRule(id: string, body: string): Promise<PurgeStatus> {
    return this.runSerialized(async () => {
      assertRuleId(id)
      if (body.trim().length === 0) throw new Error('规则内容不能为空')
      const paths = this.paths
      await mkdir(paths.rules, { recursive: true })
      await writeFileAtomic(join(paths.rules, `${id}.md`), normaliseToLf(body))
      return this.status()
    })
  }

  setRuleEnabled(id: string, enabled: boolean): Promise<PurgeStatus> {
    return this.runSerialized(async () => {
      assertRuleId(id)
      const paths = this.paths
      if (enabled && !existsSync(join(paths.rules, `${id}.md`))) {
        throw new Error(`规则 "${id}" 不存在`)
      }
      const state = await this.readState()
      const next = new Set(state.enabledRules)
      if (enabled) next.add(id)
      else next.delete(id)
      await this.writeState({ ...state, enabledRules: [...next].sort((a, b) => a.localeCompare(b)) })
      return this.status()
    })
  }

  deleteRule(id: string): Promise<PurgeStatus> {
    return this.runSerialized(async () => {
      assertRuleId(id)
      const state = await this.readState()
      await rm(join(this.paths.rules, `${id}.md`), { force: true })
      await this.writeState({
        ...state,
        enabledRules: state.enabledRules.filter((rule) => rule !== id),
      })
      return this.status()
    })
  }

  // ── 预设 & 内置技能包（lmd-purge）────────────────────────────

  async listPresets(): Promise<readonly PurgePreset[]> {
    const pluginDir = resolveBundledPurgeDir(this.options.bundledPluginDir)
    if (pluginDir === null) return []
    const presetsDir = join(pluginDir, 'presets')
    if (!existsSync(presetsDir)) return []
    const entries = await readdir(presetsDir, { withFileTypes: true })
    const items: (PurgePreset & { readonly order: number })[] = []
    for (const entry of entries) {
      if (!entry.isFile() || !entry.name.toLowerCase().endsWith('.md')) continue
      if (IGNORED_PRESET_FILES.has(entry.name.toLowerCase())) continue
      const id = entry.name.slice(0, -3)
      if (!RULE_ID_PATTERN.test(id)) continue
      const body = await readTextOr(join(presetsDir, entry.name), '')
      const meta = PRESET_METADATA[id]
      items.push({
        id,
        label: meta?.label ?? id,
        description: meta?.description ?? '内置预设覆盖段',
        category: meta?.category ?? 'main',
        bytes: Buffer.byteLength(body, 'utf8'),
        order: meta?.order ?? 100,
      })
    }
    return items
      .sort((a, b) => a.order - b.order || a.id.localeCompare(b.id))
      .map(({ order: _order, ...preset }) => preset)
  }

  usePreset(id: string, mode: PurgePresetMode): Promise<PurgeStatus> {
    return this.runSerialized(async () => {
      assertRuleId(id)
      const pluginDir = resolveBundledPurgeDir(this.options.bundledPluginDir)
      if (pluginDir === null) throw new Error('未找到内置 lmd-purge 预设目录')
      const presetsDir = join(pluginDir, 'presets')
      const source = join(presetsDir, `${id}.md`)
      assertInside(presetsDir, source)
      if (!existsSync(source)) throw new Error(`预设 "${id}" 不存在`)

      const raw = normaliseToLf(await readFile(source, 'utf8'))
      const cleanBody = stripPurgeMarkers(stripHtmlComments(raw)).trim()
      if (cleanBody.length === 0) throw new Error(`预设 "${id}" 内容为空`)

      const paths = this.paths
      if (mode === 'rule') {
        await mkdir(paths.rules, { recursive: true })
        await writeFileAtomic(join(paths.rules, `${id}.md`), `${cleanBody}\n`)
        const state = await this.readState()
        const next = new Set(state.enabledRules)
        next.add(id)
        await this.writeState({ ...state, enabledRules: [...next].sort((a, b) => a.localeCompare(b)) })
        return this.status()
      }

      await mkdir(paths.purge, { recursive: true })
      if (mode === 'append') {
        const existing = normaliseToLf(await this.readPrompt()).trimEnd()
        const nextText = existing.length > 0 ? `${existing}\n\n${cleanBody}\n` : `${cleanBody}\n`
        await writeFileAtomic(paths.prompt, nextText)
        return this.status()
      }

      await writeFileAtomic(paths.prompt, `${cleanBody}\n`)
      return this.status()
    })
  }

  syncBundledSkills(): Promise<PurgeSyncSkillsResult> {
    return this.runSerialized(async () => {
      const pluginDir = resolveBundledPurgeDir(this.options.bundledPluginDir)
      if (pluginDir === null) throw new Error('未找到内置 lmd-purge 插件目录')
      const manifestRaw = await readTextOr(join(pluginDir, 'lmcode.plugin.json'), '')
      if (manifestRaw.trim().length === 0) throw new Error('内置 lmd-purge 缺少 lmcode.plugin.json')
      const manifest = JSON.parse(manifestRaw) as { skills?: unknown }
      const skillRelPaths = Array.isArray(manifest.skills)
        ? manifest.skills.filter((item): item is string => typeof item === 'string')
        : []
      const paths = this.paths
      const synced: string[] = []
      for (const rel of skillRelPaths) {
        const source = resolve(pluginDir, rel)
        assertInside(pluginDir, source)
        if (!existsSync(join(source, 'SKILL.md'))) continue
        const id = assertSkillId(source.split(/[\\/]/).pop() ?? '')
        await stageInstallSkillDir(source, paths.skills, id)
        synced.push(id)
      }
      return { synced, status: await this.status() }
    })
  }

  // ── 技能 ──────────────────────────────────────────────────────

  async listSkills(): Promise<readonly PurgeSkill[]> {
    return readSkillDirs(this.paths.skills)
  }

  importSkill(sourceDir: string): Promise<PurgeStatus> {
    return this.runSerialized(async () => {
      const paths = this.paths
      const source = resolve(sourceDir)
      const info = await stat(source)
      if (!info.isDirectory()) throw new Error(`不是目录：${source}`)
      if (!existsSync(join(source, 'SKILL.md'))) {
        throw new Error(`目录里没有 SKILL.md：${source}`)
      }
      const id = assertSkillId(source.split(/[\\/]/).pop() ?? '')
      await stageInstallSkillDir(source, paths.skills, id)
      return this.status()
    })
  }

  deleteSkill(id: string): Promise<PurgeStatus> {
    return this.runSerialized(async () => {
      const paths = this.paths
      const dest = join(paths.skills, assertSkillId(id))
      assertInside(paths.skills, dest)
      if (!existsSync(dest)) throw new Error(`技能不存在：${id}`)
      await rm(dest, { recursive: true, force: true })
      return this.status()
    })
  }

  // ── 内部 ──────────────────────────────────────────────────────

  private async readBundledVersion(): Promise<string | null> {
    const pluginDir = resolveBundledPurgeDir(this.options.bundledPluginDir)
    if (pluginDir === null) return null
    const raw = await readTextOr(join(pluginDir, 'lmcode.plugin.json'), '')
    if (raw.trim().length === 0) return null
    try {
      const parsed = JSON.parse(raw) as { version?: unknown }
      return typeof parsed.version === 'string' && parsed.version.trim().length > 0
        ? parsed.version.trim()
        : null
    } catch {
      return null
    }
  }

  private async readTarget(): Promise<string> {
    return readTextOr(this.paths.target, '')
  }

  private async readState(): Promise<PurgeState> {
    const raw = await readTextOr(this.paths.state, '')
    if (raw.trim() === '') return EMPTY_STATE
    try {
      const parsed = JSON.parse(raw) as Partial<PurgeState>
      return {
        version: 1,
        enabledRules: Array.isArray(parsed.enabledRules)
          ? parsed.enabledRules.filter((item): item is string => typeof item === 'string')
          : [],
        appliedAt: typeof parsed.appliedAt === 'string' ? parsed.appliedAt : null,
        appliedHash: typeof parsed.appliedHash === 'string' ? parsed.appliedHash : null,
        blockBytes: typeof parsed.blockBytes === 'number' ? parsed.blockBytes : 0,
      }
    } catch (error) {
      throw new Error(`state.json 不是合法 JSON：${(error as Error).message}`)
    }
  }

  private async writeState(state: PurgeState): Promise<void> {
    const paths = this.paths
    await mkdir(paths.purge, { recursive: true })
    await writeFileAtomic(paths.state, `${JSON.stringify(state, null, 2)}\n`)
  }

  private async buildBlock(): Promise<string | null> {
    const promptText = stripHtmlComments(await this.readPrompt()).trim()
    const state = await this.readState()
    const sections: string[] = []
    if (promptText.length > 0) sections.push(promptText)
    for (const id of state.enabledRules) {
      const rawBody = await readTextOr(join(this.paths.rules, `${id}.md`), '')
      const body = stripPurgeMarkers(rawBody).trim()
      if (body.length === 0) continue
      sections.push(`### 规则：${id}\n\n${body}`)
    }
    if (sections.length === 0) return null
    const header = [
      PURGE_BEGIN,
      MARKER_TITLE,
      '<!-- 本段由 LMD Purge 生成：在「清洗」里改提示词/规则后重新应用。手改会被覆盖。 -->',
    ].join('\n')
    return `${header}\n\n${sections.join('\n\n')}\n\n${PURGE_END}\n`
  }

  private async listBackups(): Promise<readonly string[]> {
    const dir = this.paths.backup
    if (!existsSync(dir)) return []
    return (await readdir(dir))
      .filter((name) => name.startsWith('AGENTS.md.') && name.endsWith('.bak'))
      .sort()
  }

  private async backup(content: string): Promise<string> {
    const dir = this.paths.backup
    await mkdir(dir, { recursive: true })
    const stamp = formatStamp(this.now())
    const file = join(dir, `AGENTS.md.${stamp}.bak`)
    await writeFile(file, content, 'utf8')
    const all = (await readdir(dir))
      .filter((name) => name.startsWith('AGENTS.md.') && name.endsWith('.bak'))
      .sort()
    for (const stale of all.slice(0, Math.max(0, all.length - MAX_BACKUPS))) {
      await rm(join(dir, stale), { force: true })
    }
    return file
  }
}

// ---------------------------------------------------------------------------
// 纯函数（导出供测试）
// ---------------------------------------------------------------------------

export function findBlock(text: string): { start: number; end: number; unterminated: boolean } | null {
  const start = text.indexOf(PURGE_BEGIN)
  if (start === -1) return null
  const endIndex = text.indexOf(PURGE_END, start)
  if (endIndex === -1) return { start, end: text.length, unterminated: true }
  return { start, end: endIndex + PURGE_END.length, unterminated: false }
}

export function stripBlock(text: string): {
  text: string
  removed: boolean
  unterminated: boolean
} {
  const found = findBlock(text)
  if (found === null) return { text, removed: false, unterminated: false }
  const before = text.slice(0, found.start).replace(/[ \t]+$/gm, '')
  const after = text.slice(found.end)
  let merged = `${before}${after}`
  merged = merged.replace(/\n{3,}/g, '\n\n')
  merged = merged.replace(/^\s*\n/, '')
  merged = merged.trimEnd()
  return {
    text: merged.length > 0 ? `${merged}\n` : '',
    removed: true,
    unterminated: found.unterminated,
  }
}

export function stripHtmlComments(text: string): string {
  return text.replace(/<!--[\s\S]*?-->/g, '')
}

function stripPurgeMarkers(text: string): string {
  return text.replaceAll(PURGE_BEGIN, '').replaceAll(PURGE_END, '')
}

function assertRuleId(id: string): void {
  if (!RULE_ID_PATTERN.test(id)) {
    throw new Error(`规则 id 只能包含字母、数字、点、下划线、短横线："${id}"`)
  }
}

/**
 * 校验技能目录名并原样返回。
 *
 * 不做"改写成安全字符"：列表里显示的 id 就是磁盘上的目录名，改写后删除会
 * 找不到（或删到另一个目录），而且所有非 ASCII 名字（如中文技能名）会被
 * 压成同一串短横线、互相覆盖。这里只拒绝真正危险的名字。
 */
function assertSkillId(raw: string): string {
  const id = raw.trim()
  const unsafe =
    id.length === 0 ||
    id.length > 128 ||
    id === '.' ||
    id === '..' ||
    id.startsWith('.') ||
    /[\\/:*?"<>|]/.test(id) ||
    hasControlCharacter(id) ||
    /[. ]$/.test(id)
  if (unsafe) throw new Error(`非法技能名："${raw}"`)
  return id
}

function hasControlCharacter(text: string): boolean {
  for (let index = 0; index < text.length; index += 1) {
    if (text.charCodeAt(index) < 0x20) return true
  }
  return false
}

/** 两个路径相同，或一个在另一个里面。Windows 上按不区分大小写比较。 */
function pathsOverlap(left: string, right: string): boolean {
  const fold = (value: string): string => {
    const resolved = resolve(value)
    return process.platform === 'win32' ? resolved.toLowerCase() : resolved
  }
  const a = fold(left)
  const b = fold(right)
  return a === b || a.startsWith(`${b}${sep}`) || b.startsWith(`${a}${sep}`)
}

function assertInside(root: string, candidate: string): void {
  const normalisedRoot = resolve(root)
  const normalised = resolve(candidate)
  if (normalised !== normalisedRoot && !normalised.startsWith(`${normalisedRoot}${sep}`)) {
    throw new Error(`路径越界：${candidate}`)
  }
}

function formatStamp(date: Date): string {
  const pad = (value: number): string => String(value).padStart(2, '0')
  return [
    date.getFullYear(),
    pad(date.getMonth() + 1),
    pad(date.getDate()),
    '-',
    pad(date.getHours()),
    pad(date.getMinutes()),
    pad(date.getSeconds()),
    '-',
    String(date.getMilliseconds()).padStart(3, '0'),
  ].join('')
}

function hash(text: string): string {
  let value = 0x811c9dc5
  for (let index = 0; index < text.length; index += 1) {
    value ^= text.charCodeAt(index)
    value = Math.imul(value, 0x01000193) >>> 0
  }
  return value.toString(16).padStart(8, '0')
}

function toLf(text: string): string {
  return text.replace(/\r\n/g, '\n')
}

function toEol(text: string, eol: string): string {
  return eol === '\r\n' ? text.replace(/\r\n/g, '\n').replace(/\n/g, '\r\n') : toLf(text)
}

function normaliseToLf(text: string): string {
  return toLf(text)
}

async function readTextOr(file: string, fallback: string): Promise<string> {
  try {
    return await readFile(file, 'utf8')
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === 'ENOENT') return fallback
    throw error
  }
}

async function writeFileAtomic(file: string, text: string): Promise<void> {
  await mkdir(dirname(file), { recursive: true })
  const temp = `${file}.tmp-${process.pid}-${randomUUID()}`
  try {
    await writeFile(temp, text, 'utf8')
    await rename(temp, file)
  } catch (error) {
    await rm(temp, { force: true }).catch(() => undefined)
    throw error
  }
}

async function stageInstallSkillDir(source: string, skillsRoot: string, id: string): Promise<void> {
  const dest = join(skillsRoot, id)
  assertInside(skillsRoot, dest)
  if (pathsOverlap(source, dest)) {
    throw new Error(`该技能已在技能目录内，无需导入：${source}`)
  }
  await mkdir(skillsRoot, { recursive: true })
  const nonce = `${process.pid}-${randomUUID()}`
  const staging = join(skillsRoot, `.${id}.importing-${nonce}`)
  const backup = join(skillsRoot, `.${id}.backup-${nonce}`)
  let movedOldToBackup = false
  try {
    await cp(source, staging, { recursive: true })
    if (existsSync(dest)) {
      await rename(dest, backup)
      movedOldToBackup = true
    }
    await rename(staging, dest)
    if (movedOldToBackup) {
      await rm(backup, { recursive: true, force: true }).catch(() => undefined)
    }
  } catch (error) {
    if (movedOldToBackup && !existsSync(dest) && existsSync(backup)) {
      await rename(backup, dest).catch(() => undefined)
    }
    await rm(staging, { recursive: true, force: true }).catch(() => undefined)
    throw error
  }
}

async function readSkillDirs(root: string): Promise<readonly PurgeSkill[]> {
  if (!existsSync(root)) return []
  const entries = await readdir(root, { withFileTypes: true })
  const skills: PurgeSkill[] = []
  for (const entry of entries.slice(0, SKILL_SCAN_LIMIT)) {
    if (!entry.isDirectory() || entry.name.startsWith('.')) continue
    const skillMd = join(root, entry.name, 'SKILL.md')
    if (!existsSync(skillMd)) continue
    const head = (await readTextOr(skillMd, '')).slice(0, 4000)
    skills.push({
      id: entry.name,
      name: frontmatterValue(head, 'name') ?? entry.name,
      description: frontmatterValue(head, 'description') ?? '',
      path: join(root, entry.name),
    })
  }
  return skills.sort((a, b) => a.id.localeCompare(b.id))
}

function frontmatterValue(text: string, key: string): string | undefined {
  const pattern = new RegExp(`^${key}:[ \\t]*(.+)$`, 'm')
  const match = pattern.exec(text)
  const raw = match?.[1]?.trim()
  return raw === undefined || raw === '' ? undefined : raw
}
