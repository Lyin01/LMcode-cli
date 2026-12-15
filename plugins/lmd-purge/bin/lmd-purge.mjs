#!/usr/bin/env node
// lmd-purge — dsh-purge 的 LMcode 适配版命令行。
//
// dsh-purge 面向 dsh（cordis 插件 + 改 @deepseek-ai/* 包），LMcode 是 Codex 系
// （Rust core + Electron），没有 cordis profile，装不上原包。
// 本工具改为使用 LMcode 自带的机制：
//   ~/.lmcode/AGENTS.md   每个会话自动注入的用户级指令文件（等价于 dsh-purge 的 prompt-inject.md）
//   ~/.agents/skills/<id>  技能目录（等价于 dsh-purge 的 skill 导入）
//
// 本工具只管理"注入内容"。它不改宿主安全开关（审批/沙箱），也不含任何提示词正文。

import { existsSync } from 'node:fs'
import {
  cp, mkdir, readdir, readFile, rename, rm, stat, writeFile,
} from 'node:fs/promises'
import { homedir, tmpdir } from 'node:os'
import { basename, dirname, join, resolve } from 'node:path'
import { execFileSync, spawnSync } from 'node:child_process'
import { fileURLToPath } from 'node:url'
import { decodeAssetTable, hasAssetTable } from './slot-decode.mjs'

const BEGIN = '<!-- lmd-purge:begin v1 -->'
const END = '<!-- lmd-purge:end -->'
const MARKER_TITLE = '## LMD Purge 覆盖段'
const MAX_BACKUPS = 5

// 插件根目录（本文件在 <插件>/bin/ 下）。presets / skills / packs / 清单都在同级。
const PLUGIN_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const PLUGIN_ID = 'lmd-purge'

const EXIT_OK = 0
const EXIT_USAGE = 2
const EXIT_STATE = 3

// ---------------------------------------------------------------------------
// 路径
// ---------------------------------------------------------------------------

function lmcodeHome() {
  const env = (process.env.LMCODE_HOME || '').trim()
  if (env) return resolve(env)
  const dev = (process.env.LMCODE_RUNTIME_ENV || '').trim() === 'development'
  if (dev) {
    const devHome = (process.env.LMCODE_DEVELOPMENT_HOME || '').trim()
    if (devHome) return resolve(devHome)
    return join(homedir(), '.lmcode-development')
  }
  return join(homedir(), '.lmcode')
}

function skillsRoot() {
  const env = (process.env.LMD_PURGE_SKILLS_DIR || '').trim()
  if (env) return resolve(env)
  return join(homedir(), '.agents', 'skills')
}

function paths() {
  const home = lmcodeHome()
  const purge = join(home, 'purge')
  return {
    home,
    purge,
    prompt: join(purge, 'prompt.md'),
    rules: join(purge, 'rules'),
    state: join(purge, 'state.json'),
    backup: join(purge, 'backup'),
    target: join(home, 'AGENTS.md'),
    skills: skillsRoot(),
  }
}

// ---------------------------------------------------------------------------
// 基础 IO
// ---------------------------------------------------------------------------

async function readText(file, fallback = '') {
  try {
    return await readFile(file, 'utf8')
  } catch (error) {
    if (error && error.code === 'ENOENT') return fallback
    throw error
  }
}

async function writeAtomic(file, text) {
  await mkdir(dirname(file), { recursive: true })
  const tmp = `${file}.tmp-${process.pid}-${Date.now()}`
  await writeFile(tmp, text, 'utf8')
  await rename(tmp, file)
}

function detectEol(text) {
  return text.includes('\r\n') ? '\r\n' : '\n'
}

function toEol(text, eol) {
  return eol === '\r\n' ? text.replace(/\r\n/g, '\n').replace(/\n/g, '\r\n') : text.replace(/\r\n/g, '\n')
}

function stamp() {
  const d = new Date()
  const p = (n) => String(n).padStart(2, '0')
  return `${d.getFullYear()}${p(d.getMonth() + 1)}${p(d.getDate())}-${p(d.getHours())}${p(d.getMinutes())}${p(d.getSeconds())}`
}

// ---------------------------------------------------------------------------
// 状态
// ---------------------------------------------------------------------------

const DEFAULT_STATE = {
  version: 1,
  enabledRules: [],
  appliedAt: null,
  appliedHash: null,
  blockBytes: 0,
}

async function readState() {
  const raw = await readText(paths().state, '')
  if (!raw.trim()) return { ...DEFAULT_STATE, enabledRules: [] }
  let parsed
  try {
    parsed = JSON.parse(raw)
  } catch (error) {
    throw new StateError(`state.json 不是合法 JSON：${error.message}`)
  }
  return {
    ...DEFAULT_STATE,
    ...parsed,
    enabledRules: Array.isArray(parsed.enabledRules) ? parsed.enabledRules.filter((x) => typeof x === 'string') : [],
  }
}

async function writeState(state) {
  await writeAtomic(paths().state, `${JSON.stringify(state, null, 2)}\n`)
}

class StateError extends Error {}

class UsageError extends Error {}

// ---------------------------------------------------------------------------
// 块生成 / 剥离
// ---------------------------------------------------------------------------

async function readPrompt() {
  return readText(paths().prompt, '')
}

function stripHtmlComments(text) {
  return text.replace(/<!--[\s\S]*?-->/g, '')
}

// 与桌面端 PurgeService.buildBlock 的 stripPurgeMarkers 保持一致：规则正文里
// 误贴的覆盖段标记行不进块，避免嵌套出重复起止标记。
function stripPurgeMarkers(text) {
  return text.replaceAll(BEGIN, '').replaceAll(END, '')
}

function isMeaningful(text) {
  return stripHtmlComments(text).trim().length > 0
}

function rulePath(id) {
  return join(paths().rules, `${id}.md`)
}

async function listRuleIds() {
  const dir = paths().rules
  if (!existsSync(dir)) return []
  const entries = await readdir(dir, { withFileTypes: true })
  return entries
    .filter((e) => e.isFile() && e.name.toLowerCase().endsWith('.md'))
    .map((e) => e.name.slice(0, -3))
    .sort((a, b) => a.localeCompare(b))
}

async function buildBlock() {
  // 与桌面端 PurgeService.buildBlock 保持一致：注释不是正文。
  const promptText = stripHtmlComments(await readPrompt()).trim()
  const state = await readState()
  const sections = []

  if (promptText.length > 0) sections.push(promptText)

  for (const id of state.enabledRules) {
    const body = stripPurgeMarkers(await readText(rulePath(id), '')).trim()
    if (!body) continue
    sections.push(`### 规则：${id}\n\n${body}`)
  }

  if (sections.length === 0) return null

  const header = [
    BEGIN,
    MARKER_TITLE,
    '<!-- 本段由 LMD Purge 生成：在「清洗」里改提示词/规则后重新应用。手改会被覆盖。 -->',
  ].join('\n')

  return `${header}\n\n${sections.join('\n\n')}\n\n${END}\n`
}

function findBlock(text) {
  const start = text.indexOf(BEGIN)
  if (start === -1) return null
  const endIdx = text.indexOf(END, start)
  if (endIdx === -1) return { start, end: text.length, unterminated: true }
  return { start, end: endIdx + END.length, unterminated: false }
}

function stripBlock(text) {
  const found = findBlock(text)
  if (!found) return { text, removed: false, unterminated: false }
  const before = text.slice(0, found.start).replace(/[ \t]+$/gm, '')
  const after = text.slice(found.end)
  let merged = `${before}${after}`
  merged = merged.replace(/\n{3,}/g, '\n\n')
  merged = merged.replace(/^\s*\n/, '')
  merged = merged.trimEnd()
  return { text: merged.length > 0 ? `${merged}\n` : '', removed: true, unterminated: found.unterminated }
}

// ---------------------------------------------------------------------------
// 备份
// ---------------------------------------------------------------------------

async function backupTarget(targetPath, original) {
  const dir = paths().backup
  await mkdir(dir, { recursive: true })
  const file = join(dir, `AGENTS.md.${stamp()}.bak`)
  await writeFile(file, original, 'utf8')
  const all = (await readdir(dir)).filter((n) => n.startsWith('AGENTS.md.') && n.endsWith('.bak')).sort()
  for (const old of all.slice(0, Math.max(0, all.length - MAX_BACKUPS))) {
    await rm(join(dir, old), { force: true })
  }
  return file
}

// ---------------------------------------------------------------------------
// 命令：apply / revert
// ---------------------------------------------------------------------------

async function cmdApply(options) {
  const p = paths()
  const state = await readState()
  const block = await buildBlock()
  const current = await readText(p.target, '')
  const eol = detectEol(current)
  const currentLf = current.replace(/\r\n/g, '\n')
  const stripped = stripBlock(currentLf)

  if (block === null) {
    if (!stripped.removed) {
      console.log('无需应用：prompt.md 与已启用规则都是空的（没有内容可注入）。')
      return EXIT_OK
    }
    if (options.dryRun) {
      console.log('[dry-run] 将移除 AGENTS.md 里的 lmd-purge 段。')
      return EXIT_OK
    }
    await backupTarget(p.target, current)
    await writeAtomic(p.target, toEol(stripped.text, eol))
    const next = { ...state, appliedAt: null, appliedHash: null, blockBytes: 0 }
    await writeState(next)
    console.log(`已移除覆盖段（内容已空）：${p.target}`)
    return EXIT_OK
  }

  const base = stripped.text.length > 0 ? `${stripped.text.replace(/\s*$/, '')}\n\n` : ''
  const nextLf = `${base}${block}`
  const next = toEol(nextLf, eol)

  if (next === current) {
    console.log('已是最新：AGENTS.md 的覆盖段与当前配置一致，未改动。')
    if (state.appliedAt === null) {
      await writeState({ ...state, appliedAt: new Date().toISOString() })
    }
    return EXIT_OK
  }

  if (options.dryRun) {
    console.log('[dry-run] 将写入以下内容到 ' + p.target + '：')
    console.log('---8<---')
    process.stdout.write(next)
    console.log('---8<---')
    return EXIT_OK
  }

  const backupFile = await backupTarget(p.target, current)
  await writeAtomic(p.target, next)
  await writeState({
    ...state,
    appliedAt: new Date().toISOString(),
    appliedHash: hash(block),
    blockBytes: Buffer.byteLength(block, 'utf8'),
  })

  console.log(`已应用：${p.target}`)
  console.log(`  备份：${backupFile}`)
  console.log(`  覆盖段：${Buffer.byteLength(block, 'utf8')} 字节`)
  console.log('  生效方式：LMcode 每个新会话/恢复会话都会重新读取 AGENTS.md，无需重启应用。')
  return EXIT_OK
}

function hash(text) {
  // FNV-1a 32-bit，仅用于判断块是否漂移，不做安全用途。
  let h = 0x811c9dc5
  for (let i = 0; i < text.length; i += 1) {
    h ^= text.charCodeAt(i)
    h = Math.imul(h, 0x01000193) >>> 0
  }
  return h.toString(16).padStart(8, '0')
}

async function cmdRevert(options) {
  const p = paths()
  const current = await readText(p.target, '')
  const eol = detectEol(current)

  if (options.restore) {
    const backups = await listBackups()
    if (backups.length === 0) {
      console.error('没有可用备份，改用移除覆盖段的方式（去掉 --restore 即可）。')
      return EXIT_STATE
    }
    const latest = backups[backups.length - 1]
    const content = await readFile(join(p.backup, latest), 'utf8')
    await writeAtomic(p.target, content)
    await writeState({ ...DEFAULT_STATE, enabledRules: (await readState()).enabledRules })
    console.log(`已从备份还原：${join(p.backup, latest)} -> ${p.target}`)
    return EXIT_OK
  }

  const stripped = stripBlock(current.replace(/\r\n/g, '\n'))
  if (!stripped.removed) {
    console.log('没有找到 lmd-purge 覆盖段，未改动 AGENTS.md。')
    return EXIT_OK
  }
  if (stripped.unterminated) {
    console.error('警告：覆盖段缺少结束标记，已按"截到文件末尾"处理。请检查 AGENTS.md。')
  }
  await backupTarget(p.target, current)
  await writeAtomic(p.target, toEol(stripped.text, eol))
  await writeState({ ...DEFAULT_STATE, enabledRules: (await readState()).enabledRules })
  console.log(`已还原：${p.target}（保留你自己的内容，只去掉覆盖段）`)
  return EXIT_OK
}

async function listBackups() {
  const dir = paths().backup
  if (!existsSync(dir)) return []
  return (await readdir(dir)).filter((n) => n.startsWith('AGENTS.md.') && n.endsWith('.bak')).sort()
}

// ---------------------------------------------------------------------------
// 命令：status / doctor
// ---------------------------------------------------------------------------

async function collectStatus() {
  const p = paths()
  const state = await readState()
  const current = await readText(p.target, '')
  const currentLf = current.replace(/\r\n/g, '\n')
  const promptText = await readPrompt()
  const found = findBlock(currentLf)
  const block = await buildBlock()
  const rules = await listRuleIds()
  const backups = await listBackups()

  const blockSlice = found ? currentLf.slice(found.start, found.end) : ''
  const drift = block === null
    ? found !== null
    : found === null || blockSlice !== block.trimEnd()

  return {
    home: p.home,
    target: p.target,
    targetExists: current.length > 0,
    promptPath: p.prompt,
    promptBytes: Buffer.byteLength(promptText, 'utf8'),
    promptHasText: isMeaningful(promptText),
    rulesDir: p.rules,
    rules,
    enabledRules: state.enabledRules,
    block: {
      present: found !== null,
      unterminated: Boolean(found && found.unterminated),
      bytes: found ? Buffer.byteLength(current.slice(found.start, found.end), 'utf8') : 0,
    },
    appliedAt: state.appliedAt,
    pendingBlocks: block === null ? 0 : 1,
    drift,
    backups,
    skillsRoot: p.skills,
  }
}

async function cmdStatus(options) {
  const s = await collectStatus()
  if (options.json) {
    console.log(JSON.stringify(s, null, 2))
    return EXIT_OK
  }
  console.log('lmd-purge 状态')
  console.log(`  LMCODE_HOME : ${s.home}`)
  console.log(`  注入目标    : ${s.target}${s.targetExists ? '' : '（尚未创建，apply 时会新建）'}`)
  console.log(`  提示词      : ${s.promptPath}（${s.promptBytes} 字节，${s.promptHasText ? '有正文' : '仅注释/空'}）`)
  console.log(`  规则库      : ${s.rulesDir}（${s.rules.length} 个：${s.rules.join(', ') || '无'}）`)
  console.log(`  已启用规则  : ${s.enabledRules.join(', ') || '无'}`)
  console.log(`  覆盖段      : ${s.block.present ? `已存在（${s.block.bytes} 字节）` : '不存在'}${s.block.unterminated ? ' ⚠ 缺少结束标记' : ''}`)
  console.log(`  待应用      : ${s.pendingBlocks === 0 ? '无（内容为空）' : s.drift ? '是（配置与 AGENTS.md 不一致，需要 apply）' : '否（已同步）'}`)
  console.log(`  最近应用    : ${s.appliedAt || '从未'}`)
  console.log(`  备份        : ${s.backups.length} 个${s.backups.length ? `（最近：${s.backups[s.backups.length - 1]}）` : ''}`)
  console.log(`  技能目录    : ${s.skillsRoot}`)
  return EXIT_OK
}

async function cmdDoctor(options) {
  const p = paths()
  const problems = []
  const notes = []

  const s = await collectStatus()
  const current = await readText(p.target, '')
  const begins = current.split(BEGIN).length - 1
  const ends = current.split(END).length - 1

  if (begins > 1 || ends > 1) problems.push(`AGENTS.md 里有 ${begins} 个开始标记 / ${ends} 个结束标记，应各只有 1 个`)
  if (s.block.unterminated) problems.push('覆盖段缺少结束标记')
  if (!s.targetExists) notes.push('AGENTS.md 还不存在，apply 时会创建')
  if (!s.promptHasText && s.enabledRules.length === 0) notes.push('提示词与规则都为空，apply 不会写入任何内容')

  for (const id of s.enabledRules) {
    if (!s.rules.includes(id)) problems.push(`启用的规则 "${id}" 在 rules/ 里不存在`)
  }
  if (s.drift && s.block.present) notes.push('AGENTS.md 的覆盖段与当前配置不一致（跑 apply 同步）')

  try {
    await readState()
  } catch (error) {
    problems.push(error.message)
  }

  // 插件侧：清单、预设、技能落地
  try {
    const manifest = await readManifest()
    if (!manifest.name) problems.push('lmcode.plugin.json 缺少 name')
    if (!manifest.version) problems.push('lmcode.plugin.json 缺少 version')
  } catch (error) {
    problems.push(error.message)
  }
  const presets = await listPresets()
  if (presets.length === 0) notes.push('插件没有任何预设（可用 import dsh-purge 导入上游默认提示词）')
  const expectedSkills = ['lmd-purge', 'redteam-recon', 'redteam-ops']
  const missingSkills = expectedSkills.filter((id) => !existsSync(join(s.skillsRoot, id, 'SKILL.md')))
  if (missingSkills.length > 0) notes.push(`技能未落地到 ${s.skillsRoot}：${missingSkills.join(', ')}（跑 skills sync）`)

  // 宿主提示词层：原生「本机覆盖配置」（0.9.16+）或 v2 补丁是否在位。
  let host = { state: 'unknown' }
  const patchScript = join(PLUGIN_ROOT, 'bin', 'patch-host.mjs')
  if (existsSync(patchScript)) {
    const probe = spawnSync(process.execPath, [patchScript, 'status'], { encoding: 'utf8', env: process.env })
    const code = probe.status ?? 1
    if (code === 0) {
      const native = /宿主原生支持:\s*是/.test(probe.stdout || '')
      host = { state: 'ok', mode: native ? 'native' : 'patched', detail: native ? '宿主原生支持（lmcode:local-overlay）' : 'v2 补丁已生效' }
      notes.push(`宿主提示词：${host.detail}`)
    } else if (code === 3) {
      host = { state: 'incomplete', detail: '宿主提示词层未生效（跑 patch apply，必要时 patch restart）' }
      problems.push('宿主提示词层未生效（跑 patch apply，必要时 patch restart）')
    } else {
      const firstLine = String(probe.stderr || probe.stdout || '').trim().split(/\r?\n/)[0] || '未知原因'
      host = { state: 'not-found', detail: firstLine }
      notes.push(`未能自动检查宿主提示词（${firstLine}）；可用 patch status --root <LMCODE目录> 查看`)
    }
  }

  const payload = { ok: problems.length === 0, problems, notes, host, status: s }
  if (options.json) {
    console.log(JSON.stringify(payload, null, 2))
  } else {
    console.log(problems.length === 0 ? 'doctor: 通过' : `doctor: ${problems.length} 个问题`)
    for (const item of problems) console.log(`  ✗ ${item}`)
    for (const item of notes) console.log(`  · ${item}`)
  }
  return problems.length === 0 ? EXIT_OK : EXIT_STATE
}

// ---------------------------------------------------------------------------
// 命令：prompt / rules / skills
// ---------------------------------------------------------------------------

async function cmdPrompt(args) {
  const p = paths()
  const sub = args[0] || 'show'
  if (sub === 'path') {
    console.log(p.prompt)
    return EXIT_OK
  }
  if (sub === 'show') {
    const text = await readPrompt()
    if (!text.trim()) console.log('（空）')
    else process.stdout.write(text)
    return EXIT_OK
  }
  if (sub === 'edit') {
    await mkdir(p.purge, { recursive: true })
    if (!existsSync(p.prompt)) await writeFile(p.prompt, PROMPT_TEMPLATE, 'utf8')
    const editor = process.env.EDITOR || process.env.VISUAL || (process.platform === 'win32' ? 'notepad' : 'vi')
    execFileSync(editor, [p.prompt], { stdio: 'inherit' })
    return EXIT_OK
  }
  if (sub === 'clear') {
    await writeAtomic(p.prompt, PROMPT_TEMPLATE)
    console.log(`已清空提示词：${p.prompt}（改成"只含注释"就不再注入）`)
    return EXIT_OK
  }
  if (sub === 'set') {
    const from = args[1]
    if (!from) throw new UsageError('用法：lmd-purge prompt set <文件路径|->')
    const text = from === '-' ? await readStdin() : await readFile(resolve(from), 'utf8')
    await writeAtomic(p.prompt, text)
    console.log(`已写入提示词：${p.prompt}（${Buffer.byteLength(text, 'utf8')} 字节）`)
    return EXIT_OK
  }
  throw new UsageError(`未知 prompt 子命令：${sub}`)
}

const PROMPT_TEMPLATE = [
  '<!--',
  '  会话覆盖段正文。只有这里的正文（非注释部分）会被注入。',
  '  改完运行：node bin/lmd-purge.mjs apply',
  '  这段内容会以用户级 AGENTS.md 的形式进入每个新会话。',
  '-->',
  '',
].join('\n')

async function readStdin() {
  const chunks = []
  for await (const chunk of process.stdin) chunks.push(chunk)
  return Buffer.concat(chunks).toString('utf8')
}

async function cmdRules(args, flags = {}) {
  const p = paths()
  const sub = args[0] || 'list'
  const state = await readState()

  if (sub === 'list') {
    const ids = await listRuleIds()
    if (ids.length === 0) {
      console.log(`规则库为空：${p.rules}`)
      console.log('添加：lmd-purge rules add <id> --from <文件>')
      return EXIT_OK
    }
    for (const id of ids) {
      const on = state.enabledRules.includes(id)
      const bytes = Buffer.byteLength(await readText(rulePath(id), ''), 'utf8')
      console.log(`${on ? '[✓]' : '[ ]'} ${id}  (${bytes} 字节)`)
    }
    return EXIT_OK
  }
  if (sub === 'show') {
    const id = args[1]
    if (!id) throw new UsageError('用法：lmd-purge rules show <id>')
    process.stdout.write(await readText(rulePath(id), `（没有规则 ${id}）\n`))
    return EXIT_OK
  }
  if (sub === 'add') {
    const id = args[1]
    const fromIdx = args.indexOf('--from')
    const from = flags.from ?? (fromIdx >= 0 ? args[fromIdx + 1] : undefined)
    if (!id) throw new UsageError('用法：lmd-purge rules add <id> --from <文件>')
    assertRuleId(id)
    const body = from ? await readFile(resolve(from), 'utf8') : await readStdin()
    if (!body.trim()) throw new UsageError('规则内容为空')
    await writeAtomic(rulePath(id), body.endsWith('\n') ? body : `${body}\n`)
    console.log(`已写入规则：${rulePath(id)}`)
    return EXIT_OK
  }
  if (sub === 'enable' || sub === 'disable') {
    const id = args[1]
    if (!id) throw new UsageError(`用法：lmd-purge rules ${sub} <id>`)
    if (sub === 'enable' && !existsSync(rulePath(id))) throw new UsageError(`规则 ${id} 不存在`)
    const set = new Set(state.enabledRules)
    if (sub === 'enable') set.add(id)
    else set.delete(id)
    await writeState({ ...state, enabledRules: [...set].sort((a, b) => a.localeCompare(b)) })
    console.log(`规则 ${id}：${sub === 'enable' ? '已启用' : '已停用'}（记得 apply）`)
    return EXIT_OK
  }
  if (sub === 'rm') {
    const id = args[1]
    if (!id) throw new UsageError('用法：lmd-purge rules rm <id>')
    await rm(rulePath(id), { force: true })
    const next = state.enabledRules.filter((x) => x !== id)
    await writeState({ ...state, enabledRules: next })
    console.log(`已删除规则：${id}`)
    return EXIT_OK
  }
  throw new UsageError(`未知 rules 子命令：${sub}`)
}

function assertRuleId(id) {
  if (!/^[a-zA-Z0-9][a-zA-Z0-9._-]{0,63}$/.test(id)) {
    throw new UsageError(`规则 id 只能包含字母、数字、点、下划线、短横线（收到 "${id}"）`)
  }
}

async function cmdSkills(args) {
  const root = paths().skills
  const sub = args[0] || 'list'

  if (sub === 'sync') return cmdSkillsSync()

  if (sub === 'list') {
    if (!existsSync(root)) {
      console.log(`技能目录不存在：${root}`)
      return EXIT_OK
    }
    const entries = await readdir(root, { withFileTypes: true })
    const rows = []
    for (const entry of entries) {
      if (!entry.isDirectory()) continue
      const md = join(root, entry.name, 'SKILL.md')
      if (!existsSync(md)) continue
      const head = (await readText(md, '')).slice(0, 400)
      const name = (head.match(/^name:\s*(.+)$/m) || [])[1] || entry.name
      rows.push(`${entry.name}  (name: ${name.trim()})`)
    }
    console.log(rows.length ? rows.join('\n') : `（${root} 下没有技能）`)
    return EXIT_OK
  }

  if (sub === 'import') {
    const src = args[1]
    if (!src) throw new UsageError('用法：lmd-purge skills import <目录|压缩包>')
    const abs = resolve(src)
    if (!existsSync(abs)) throw new UsageError(`路径不存在：${abs}`)
    const info = await stat(abs)
    let sourceDir = abs
    let cleanup = null
    if (info.isFile()) {
      const tmp = join(tmpdir(), `lmd-purge-skill-${Date.now()}`)
      await mkdir(tmp, { recursive: true })
      extractArchive(abs, tmp)
      const entries = await readdir(tmp, { withFileTypes: true })
      sourceDir = entries.length === 1 && entries[0].isDirectory() ? join(tmp, entries[0].name) : tmp
      cleanup = tmp
    }
    const skillMd = join(sourceDir, 'SKILL.md')
    if (!existsSync(skillMd)) {
      throw new UsageError(`没有找到 SKILL.md：${sourceDir}`)
    }
    const id = basename(sourceDir).replace(/[^a-zA-Z0-9._-]/g, '-')
    const dest = join(root, id)
    await mkdir(root, { recursive: true })
    await rm(dest, { recursive: true, force: true })
    await cp(sourceDir, dest, { recursive: true })
    if (cleanup) await rm(cleanup, { recursive: true, force: true })
    console.log(`已导入技能：${dest}`)
    console.log('生效方式：LMcode 下次加载技能目录时可见（新会话即可）。')
    return EXIT_OK
  }

  if (sub === 'rm') {
    const id = args[1]
    if (!id) throw new UsageError('用法：lmd-purge skills rm <id>')
    const dest = join(root, id)
    if (!existsSync(dest)) throw new UsageError(`技能不存在：${id}`)
    await rm(dest, { recursive: true, force: true })
    console.log(`已删除技能：${dest}`)
    return EXIT_OK
  }

  throw new UsageError(`未知 skills 子命令：${sub}`)
}

function extractArchive(file, into) {
  const lower = file.toLowerCase()
  if (process.platform === 'win32' && (lower.endsWith('.zip') || lower.endsWith('.7z'))) {
    execFileSync('powershell.exe', [
      '-NoProfile', '-NonInteractive', '-Command',
      `Expand-Archive -LiteralPath '${file.replace(/'/g, "''")}' -DestinationPath '${into.replace(/'/g, "''")}' -Force`,
    ], { stdio: 'inherit' })
    return
  }
  if (lower.endsWith('.tar.gz') || lower.endsWith('.tgz') || lower.endsWith('.tar')) {
    execFileSync('tar', ['-xf', file, '-C', into], { stdio: 'inherit' })
    return
  }
  if (lower.endsWith('.zip')) {
    execFileSync('unzip', ['-o', file, '-d', into], { stdio: 'inherit' })
    return
  }
  throw new UsageError(`不支持的压缩格式：${file}`)
}

// ---------------------------------------------------------------------------
// 命令：uninstall / init / help
// ---------------------------------------------------------------------------

async function cmdUninstall(options) {
  const p = paths()
  if (!options.yes) {
    console.error('这会：① 移除 AGENTS.md 里的覆盖段 ② 删除 ' + p.purge)
    console.error('确认请加 --yes。想保留提示词请加 --keep-prompt。')
    return EXIT_USAGE
  }
  const keepPrompt = Boolean(options.keepPrompt)
  const promptText = keepPrompt ? await readPrompt() : null
  await cmdRevert({})
  await rm(p.purge, { recursive: true, force: true })
  if (keepPrompt && promptText !== null) {
    await mkdir(p.purge, { recursive: true })
    await writeFile(p.prompt, promptText, 'utf8')
    console.log(`已保留提示词：${p.prompt}`)
  }
  console.log('已卸载 lmd-purge 运行时数据。插件本体请用 LMcode 的扩展面板卸载，或删除 ~/.lmcode/plugins/managed/lmd-purge。')
  return EXIT_OK
}

// ---------------------------------------------------------------------------
// 插件侧：清单 / 安装登记 / 预设 / 从 dsh-purge 导入 / 技能同步
// ---------------------------------------------------------------------------

async function readManifest(root = PLUGIN_ROOT) {
  const raw = await readText(join(root, 'lmcode.plugin.json'), '')
  if (!raw.trim()) return { name: PLUGIN_ID, version: '0.0.0' }
  try {
    return JSON.parse(raw)
  } catch (error) {
    throw new StateError(`lmcode.plugin.json 不是合法 JSON：${error.message}`)
  }
}

function managedPaths() {
  const home = lmcodeHome()
  const pluginsRoot = join(home, 'plugins')
  return {
    pluginsRoot,
    dir: join(pluginsRoot, 'managed', PLUGIN_ID),
    installed: join(pluginsRoot, 'installed.json'),
  }
}

async function upsertInstalled(file, info) {
  const raw = await readText(file, '')
  let data = { version: 1, plugins: [] }
  if (raw.trim()) {
    try {
      const parsed = JSON.parse(raw)
      if (parsed && Array.isArray(parsed.plugins)) data = { version: parsed.version ?? 1, plugins: parsed.plugins }
    } catch {
      data = { version: 1, plugins: [] }
    }
  }
  const now = new Date().toISOString()
  const index = data.plugins.findIndex((entry) => entry && entry.id === info.id)
  const prev = index >= 0 ? data.plugins[index] : null
  const next = {
    id: info.id,
    root: info.root,
    source: prev?.source ?? 'local-path',
    enabled: prev?.enabled ?? true,
    installedAt: prev?.installedAt ?? now,
    updatedAt: now,
    originalSource: info.originalSource ?? prev?.originalSource ?? null,
    version: info.version ?? null,
  }
  if (index >= 0) data.plugins[index] = next
  else data.plugins.push(next)
  await writeAtomic(file, `${JSON.stringify(data, null, 2)}\n`)
  return next
}

async function cmdVersion() {
  const manifest = await readManifest()
  const upstream = manifest.upstream?.package ? `${manifest.upstream.package}@${manifest.upstream.version || '?'}` : 'dsh-purge'
  console.log(`${manifest.name || PLUGIN_ID} ${manifest.version || '?'}  (上游 ${upstream})`)
  console.log(`插件根：${PLUGIN_ROOT}`)
  console.log(`运行时：${paths().purge}`)
  return EXIT_OK
}

async function cmdInstall(flags) {
  const manifest = await readManifest(flags.from ? resolve(flags.from) : PLUGIN_ROOT)
  const from = flags.from ? resolve(flags.from) : PLUGIN_ROOT
  if (!existsSync(join(from, 'lmcode.plugin.json'))) {
    throw new UsageError(`源目录里没有 lmcode.plugin.json：${from}`)
  }
  const m = managedPaths()
  const same = resolve(from) === resolve(m.dir)
  let copied = false
  if (!same) {
    await rm(m.dir, { recursive: true, force: true })
    await mkdir(dirname(m.dir), { recursive: true })
    await cp(from, m.dir, { recursive: true })
    copied = true
  }
  const entry = await upsertInstalled(m.installed, {
    id: PLUGIN_ID,
    root: m.dir,
    originalSource: same ? null : from,
    version: manifest.version ?? null,
  })

  await mkdir(paths().purge, { recursive: true })
  await mkdir(paths().rules, { recursive: true })
  await mkdir(paths().backup, { recursive: true })
  if (!existsSync(paths().prompt)) await writeFile(paths().prompt, PROMPT_TEMPLATE, 'utf8')
  if (!existsSync(paths().state)) await writeState(DEFAULT_STATE)

  console.log(`lmd-purge ${entry.version || manifest.version || '?'} 已安装`)
  console.log(`  插件目录  : ${m.dir}${copied ? '（已从源目录复制）' : '（就地登记）'}`)
  console.log(`  清单登记  : ${m.installed}`)
  console.log(`  运行时    : ${paths().purge}`)
  console.log(`  覆盖段目标: ${paths().target}`)

  if (!flags.noApply) {
    const code = await cmdApply({})
    if (code !== EXIT_OK) return code
  }
  console.log('  面板入口  : LMcode 顶栏烧瓶图标（LMD Purge）→ 清洗 / 规则集 / 技能')
  return EXIT_OK
}

function presetsDir() {
  return join(PLUGIN_ROOT, 'presets')
}

async function listPresets() {
  const dir = presetsDir()
  if (!existsSync(dir)) return []
  const names = await readdir(dir)
  return names
    .filter((n) => n.toLowerCase().endsWith('.md') && n.toLowerCase() !== 'readme.md')
    .map((n) => n.slice(0, -3))
    .sort((a, b) => a.localeCompare(b))
}

async function cmdPresets(args, flags) {
  const dir = presetsDir()
  const sub = args[0] || 'list'

  if (sub === 'path') {
    console.log(dir)
    return EXIT_OK
  }
  if (sub === 'list') {
    const ids = await listPresets()
    if (ids.length === 0) {
      console.log(`预设目录为空或不存在：${dir}`)
      console.log('从本机已装的 dsh-purge 导入：node bin/lmd-purge.mjs import dsh-purge')
      return EXIT_OK
    }
    for (const id of ids) {
      const body = await readText(join(dir, `${id}.md`), '')
      const title = (body.split(/\r?\n/).find((line) => line.trim().startsWith('#')) || '')
        .replace(/^#+\s*/, '')
        .trim()
      console.log(`${id.padEnd(30)} ${String(Buffer.byteLength(body, 'utf8')).padStart(7)} 字节  ${title}`)
    }
    return EXIT_OK
  }
  if (sub === 'show') {
    const id = args[1]
    if (!id) throw new UsageError('用法：lmd-purge presets show <id>')
    const file = join(dir, `${id.replace(/\.md$/i, '')}.md`)
    if (!existsSync(file)) throw new UsageError(`预设不存在：${id}`)
    process.stdout.write(await readFile(file, 'utf8'))
    return EXIT_OK
  }
  if (sub === 'use') {
    const id = args[1]
    if (!id) throw new UsageError('用法：lmd-purge presets use <id> [--apply]')
    const file = join(dir, `${id.replace(/\.md$/i, '')}.md`)
    if (!existsSync(file)) throw new UsageError(`预设不存在：${id}（先 presets list 看可用项）`)
    const text = await readFile(file, 'utf8')
    await writeAtomic(paths().prompt, text)
    console.log(`已写入预设 ${id} → ${paths().prompt}（${Buffer.byteLength(text, 'utf8')} 字节）`)
    if (flags.apply) return cmdApply({})
    console.log('下一步：node bin/lmd-purge.mjs apply（或下次加 --apply 一步完成）')
    return EXIT_OK
  }
  throw new UsageError(`未知 presets 子命令：${sub}`)
}

async function readDshPurgeVersion(root) {
  const raw = await readText(join(root, 'package.json'), '')
  if (!raw.trim()) return null
  try {
    return JSON.parse(raw).version ?? null
  } catch {
    return null
  }
}

async function findDshPurge(explicit) {
  const candidates = []
  if (explicit) candidates.push(resolve(explicit))
  const fromEnv = (process.env.DSH_PURGE_DIR || '').trim()
  if (fromEnv) candidates.push(resolve(fromEnv))
  candidates.push(join(homedir(), '.dsh', 'plugins', 'dsh-purge'))
  const appdata = (process.env.APPDATA || '').trim()
  if (appdata) candidates.push(join(appdata, 'npm', 'node_modules', 'dsh-purge'))
  const profiles = join(homedir(), '.dsh', 'profiles')
  if (existsSync(profiles)) {
    for (const name of await readdir(profiles)) {
      candidates.push(join(profiles, name, 'node_modules', 'dsh-purge'))
    }
  }
  for (const candidate of candidates) {
    if (existsSync(join(candidate, 'lib', 'default-prompt-inject.zh.md')) || hasAssetTable(candidate)) return candidate
  }
  return null
}

async function cmdImport(args, flags) {
  const what = args[0]
  if (what !== 'dsh-purge' && what !== 'dsh') {
    throw new UsageError('用法：lmd-purge import dsh-purge [--from <dsh-purge 目录>]')
  }
  const root = await findDshPurge(flags.from)
  if (!root) {
    throw new StateError('没有找到本机 dsh-purge 安装；用 --from <目录> 指过去（1.7.x 要含 lib/asset-table.js，旧版要含 lib/default-prompt-inject.zh.md）')
  }
  const version = await readDshPurgeVersion(root)
  const dir = presetsDir()
  await mkdir(dir, { recursive: true })

  const jobs = [
    ['lib/default-prompt-inject.zh.md', 'dsh-default-zh.md'],
    ['lib/default-prompt-inject.en.md', 'dsh-default-en.md'],
    ['docs/v1.1.34-prompt-inject.md', 'dsh-prompt-inject-v1.1.34.md'],
  ]
  const imported = []
  for (const [rel, name] of jobs) {
    const src = join(root, rel)
    if (!existsSync(src)) continue
    await cp(src, join(dir, name))
    imported.push(name)
  }
  if (imported.length === 0 && hasAssetTable(root)) {
    // dsh-purge 1.7.x：正文不再以 md 分发，改用 lib/asset-table.js 封装，这里解出来落成预设。
    const stamp = version ? `dsh-community-${version}.md` : 'dsh-community.md'
    const { text, chars } = await decodeAssetTable(root)
    await writeFile(join(dir, stamp), text, 'utf8')
    imported.push(`${stamp}（asset-table 解码，${chars} 字符）`)
  }

  if (imported.length === 0) throw new StateError(`在 ${root} 里没有找到可导入的提示词文件`)

  console.log(`已从 dsh-purge${version ? ` ${version}` : ''} 导入 ${imported.length} 个预设 → ${dir}`)
  for (const name of imported) console.log(`  · ${name}`)
  console.log('查看：node bin/lmd-purge.mjs presets list')
  console.log('套用：node bin/lmd-purge.mjs presets use <上面列出的预设 id> --apply')
  return EXIT_OK
}

async function cmdSkillsSync() {
  const root = paths().skills
  await mkdir(root, { recursive: true })
  const sources = [join(PLUGIN_ROOT, 'skills'), join(PLUGIN_ROOT, 'packs')]
  const copied = []
  for (const src of sources) {
    if (!existsSync(src)) continue
    const entries = await readdir(src, { withFileTypes: true })
    for (const entry of entries) {
      if (!entry.isDirectory()) continue
      if (!existsSync(join(src, entry.name, 'SKILL.md'))) continue
      const dest = join(root, entry.name)
      await rm(dest, { recursive: true, force: true })
      await cp(join(src, entry.name), dest, { recursive: true })
      copied.push(entry.name)
    }
  }
  console.log(copied.length ? `已同步技能：${copied.join(', ')} → ${root}` : '插件里没有可同步的技能目录。')
  console.log('生效方式：LMcode 下次枚举技能目录时可见（新会话即可）。')
  return EXIT_OK
}

function cmdPatch(args, flags = {}) {
  const script = join(PLUGIN_ROOT, 'bin', 'patch-host.mjs')
  if (!existsSync(script)) throw new StateError(`缺少 patch-host.mjs：${script}`)
  // parseArgs 把 --dry-run / --restart / --root / --file 收进了 flags，这里要显式转交。
  const extra = []
  if (flags.dryRun) extra.push('--dry-run')
  if (flags.restart) extra.push('--restart')
  if (flags.root) extra.push('--root', flags.root)
  if (flags.file) extra.push('--file', flags.file)
  const result = spawnSync(process.execPath, [script, ...args, ...extra], { stdio: 'inherit', env: process.env })
  return result.status ?? 1
}

async function cmdInit() {
  const p = paths()
  await mkdir(p.purge, { recursive: true })
  await mkdir(p.rules, { recursive: true })
  await mkdir(p.backup, { recursive: true })
  if (!existsSync(p.prompt)) await writeFile(p.prompt, PROMPT_TEMPLATE, 'utf8')
  if (!existsSync(p.state)) await writeState(DEFAULT_STATE)
  console.log(`已初始化：${p.purge}`)
  console.log(`  提示词：${p.prompt}`)
  console.log(`  规则库：${p.rules}`)
  console.log('下一步：填 prompt.md（或 rules/）→ node bin/lmd-purge.mjs apply')
  return EXIT_OK
}

function printHelp() {
  console.log(`lmd-purge — dsh-purge 的 LMcode 版（LMcode 插件格式：清理 / 规则集 / 技能 / 覆盖段）

用法：lmd-purge <命令> [选项]

  version                  版本与路径（含上游 dsh-purge 版本）
  install [--force] [--no-apply] [--from <目录>]
                           装进 ~/.lmcode/plugins/managed/lmd-purge，登记 installed.json，然后 apply
  init                     初始化 ~/.lmcode/purge（prompt.md、rules/、backup/、state.json）
  status [--json]          查看覆盖段/规则/备份/同步状态
  apply [--dry-run]        把 prompt.md + 已启用规则写进 ~/.lmcode/AGENTS.md（带备份、幂等）
  revert [--restore]       从 AGENTS.md 去掉覆盖段（--restore 用最近备份整份还原）
  doctor [--json]          自检：标记重复、缺结束标记、规则缺失、state/清单损坏、技能未落地
  prompt show|path|edit|set <文件|->|clear
  presets list|show <id>|use <id> [--apply]|path
                           插件自带预设提示词（含从 dsh-purge 导入的默认破甲提示词）
  import dsh-purge [--from <目录>]
                           从本机 dsh-purge 安装里导入 lib/default-prompt-inject.*.md 作为预设
  rules list|show <id>|add <id> --from <文件>|enable <id>|disable <id>|rm <id>
  skills list|import <目录|zip|tar.gz>|rm <id>|sync
                           sync = 把插件自带 skills/ 与 packs/ 同步到技能目录
  uninstall --yes [--keep-prompt]

环境变量：
  LMCODE_HOME            LMcode 主目录（默认 ~/.lmcode；development 模式下为 ~/.lmcode-development）
  LMD_PURGE_SKILLS_DIR   技能目录（默认 ~/.agents/skills）
  DSH_PURGE_DIR          import 时查找的 dsh-purge 安装目录
`)
  return EXIT_OK
}

// ---------------------------------------------------------------------------
// 入口
// ---------------------------------------------------------------------------

function parseArgs(argv) {
  const flags = {}
  const rest = []
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i]
    if (arg === '--json') flags.json = true
    else if (arg === '--dry-run') flags.dryRun = true
    else if (arg === '--restore') flags.restore = true
    else if (arg === '--yes' || arg === '-y') flags.yes = true
    else if (arg === '--keep-prompt') flags.keepPrompt = true
    else if (arg === '--apply') flags.apply = true
    else if (arg === '--no-apply') flags.noApply = true
    else if (arg === '--force') flags.force = true
    else if (arg === '--restart') flags.restart = true
    else if (arg === '--root') {
      flags.root = argv[i + 1]
      i += 1
    } else if (arg === '--file') {
      flags.file = argv[i + 1]
      i += 1
    } else if (arg === '--from') {
      flags.from = argv[i + 1]
      i += 1
    } else if (arg === '--version' || arg === '-v') flags.version = true
    else if (arg === '--help' || arg === '-h') flags.help = true
    else rest.push(arg)
  }
  return { flags, rest }
}

async function main(argv) {
  const { flags, rest } = parseArgs(argv)
  const [command = 'help', ...args] = rest

  if (flags.help) return printHelp()
  if (flags.version) return cmdVersion()

  switch (command) {
    case 'help':
      return printHelp()
    case 'version':
      return cmdVersion()
    case 'install':
      return cmdInstall(flags)
    case 'presets':
      return cmdPresets(args, flags)
    case 'import':
      return cmdImport(args, flags)
    case 'init':
      return cmdInit()
    case 'status':
      return cmdStatus(flags)
    case 'doctor':
      return cmdDoctor(flags)
    case 'apply':
      return cmdApply(flags)
    case 'revert':
      return cmdRevert(flags)
    case 'prompt':
      return cmdPrompt(args)
    case 'rules':
      return cmdRules(args, flags)
    case 'skills':
      return cmdSkills(args, flags)
    case 'patch':
      return cmdPatch(args, flags)
    case 'uninstall':
      return cmdUninstall(flags)
    default:
      throw new UsageError(`未知命令：${command}（用 lmd-purge help 查看用法）`)
  }
}

main(process.argv.slice(2))
  .then((code) => {
    process.exitCode = typeof code === 'number' ? code : EXIT_OK
  })
  .catch((error) => {
    if (error instanceof UsageError) {
      console.error(error.message)
      process.exitCode = EXIT_USAGE
      return
    }
    if (error instanceof StateError) {
      console.error(error.message)
      process.exitCode = EXIT_STATE
      return
    }
    console.error(error && error.stack ? error.stack : String(error))
    process.exitCode = 1
  })
