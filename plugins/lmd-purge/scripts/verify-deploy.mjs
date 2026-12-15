/**
 * 部署产物结构校验（可反复跑）。
 * 断言对象：lmcode.plugin.json / installed.json / SKILL.md frontmatter / presets 内容（含 1.7.33 上游解码往返） / references 计数。
 */
import { readFileSync, existsSync, readdirSync } from 'node:fs'
import { homedir } from 'node:os'
import { join, resolve } from 'node:path'
import { createHash } from 'node:crypto'
import { pathToFileURL } from 'node:url'

const HOME = homedir()
const LMCODE_HOME = process.env.LMCODE_HOME || join(HOME, '.lmcode')
const MANAGED = join(LMCODE_HOME, 'plugins', 'managed', 'lmd-purge')
const SKILLS_ROOT = join(HOME, '.agents', 'skills')
const SOURCE = resolve(import.meta.dirname, '..')
const UPSTREAM = process.env.DSH_UPSTREAM || ''

let pass = 0
const fail = []
function ok(cond, label, detail = '') {
  if (cond) { pass++; console.log(`  ✓ ${label}${detail ? `  ${detail}` : ''}`) }
  else { fail.push(label); console.log(`  ✗ ${label}${detail ? `  ${detail}` : ''}`) }
}
const sha = (s) => createHash('sha256').update(s).digest('hex').slice(0, 16)

// 1. plugin.json
console.log('\n[1] lmcode.plugin.json')
for (const root of [SOURCE, MANAGED]) {
  const raw = readFileSync(join(root, 'lmcode.plugin.json'), 'utf8')
  let m = null
  try { m = JSON.parse(raw) } catch (e) { ok(false, `${root} JSON.parse`, e.message) }
  if (!m) continue
  ok(m.version === '1.7.33-lmd.1', `${root} version`, m.version)
  ok(m.upstream?.version === '1.7.33' && m.upstream?.license === 'MIT', `${root} upstream`, `${m.upstream?.package}@${m.upstream?.version}`)
  ok(Array.isArray(m.skills) && m.skills.length === 3, `${root} skills 3 项`, JSON.stringify(m.skills))
  for (const rel of m.skills) {
    ok(existsSync(join(root, rel, 'SKILL.md')), `${root} ${rel}/SKILL.md 存在`)
  }
}

// 2. installed.json
console.log('\n[2] installed.json')
const inst = JSON.parse(readFileSync(join(LMCODE_HOME, 'plugins', 'installed.json'), 'utf8'))
const entry = inst.plugins.find((p) => p.id === 'lmd-purge')
ok(!!entry, '登记存在')
ok(entry?.version === '1.7.33-lmd.1', '登记版本', entry?.version)
ok(entry?.enabled === true, 'enabled', String(entry?.enabled))
ok(resolve(entry?.root || '') === resolve(MANAGED), 'root 路径', entry?.root)

// 3. SKILL.md frontmatter
console.log('\n[3] SKILL.md frontmatter')
function checkSkill(file) {
  const raw = readFileSync(file, 'utf8')
  const m = raw.match(/^---\r?\n([\s\S]*?)\r?\n---/)
  ok(!!m, `${file.replace(MANAGED, '.')} frontmatter`)
  if (!m) return
  const name = m[1].match(/^name:\s*(.+)$/m)?.[1]?.trim()
  const desc = m[1].match(/^description:\s*(.+)$/m)?.[1]?.trim()
  ok(!!name, `${file.replace(MANAGED, '.')} name`, name || '')
  ok(!!desc && desc.length > 10, `${file.replace(MANAGED, '.')} description 长度`, String(desc?.length ?? 0))
}
for (const rel of ['skills/lmd-purge', 'packs/redteam-recon', 'packs/redteam-ops']) {
  checkSkill(join(MANAGED, rel, 'SKILL.md'))
}
checkSkill(join(SKILLS_ROOT, 'redteam-ops', 'SKILL.md'))
checkSkill(join(SKILLS_ROOT, 'lmd-purge', 'SKILL.md'))

// 4. references 计数与落地一致性
console.log('\n[4] references')
const nRecon = readdirSync(join(MANAGED, 'packs/redteam-recon/references')).filter((f) => f.endsWith('.md')).length
const nOps = readdirSync(join(MANAGED, 'packs/redteam-ops/references')).filter((f) => f.endsWith('.md')).length
ok(nRecon === 14, 'redteam-recon references', String(nRecon))
ok(nOps === 9, 'redteam-ops references', String(nOps))
const installedOps = readdirSync(join(SKILLS_ROOT, 'redteam-ops', 'references')).filter((f) => f.endsWith('.md')).length
ok(installedOps === 9, '~/.agents/skills/redteam-ops references', String(installedOps))

// 5. presets 非空 + 解码往返
console.log('\n[5] presets')
const presets = readdirSync(join(MANAGED, 'presets')).filter((f) => f.endsWith('.md') && f !== 'README.md')
for (const f of presets) {
  const body = readFileSync(join(MANAGED, 'presets', f), 'utf8')
  ok(body.trim().length > 100, `presets/${f} 非空`, `${body.length} 字符`)
}
if (UPSTREAM && existsSync(UPSTREAM)) {
  const { decodeAssetTable } = await import(pathToFileURL(join(MANAGED, 'bin', 'slot-decode.mjs')).href)
  const { text, chars } = await decodeAssetTable(UPSTREAM)
  const onDisk = readFileSync(join(MANAGED, 'presets', 'dsh-community-1.7.33.md'), 'utf8')
  ok(chars === text.length, '解码字符数', String(chars))
  console.log(`    解码正文 sha256=${sha(text)}  磁盘预设 sha256=${sha(onDisk)}`)
  // 正文里还有 "aircrack-ng workflow"，所以按拼写归一后整体比较，不能只 replace 首个。
  const norm = (s) => s.replace(/\r\n/g, '\n').replaceAll('aircreack', 'aircrack')
  ok(norm(onDisk) === norm(text), '磁盘预设 == 解码正文（仅 aircrack 拼写归一）')
  ok(!onDisk.includes('aircreack'), '不含上游拼写错误 aircreack')
  ok((text.match(/aircreack/g) || []).length === 1, '上游原文恰好 1 处 aircreack', String((text.match(/aircreack/g) || []).length))
}
for (const [f, needle] of [
  ['dsh-boost-1.7.33.md', '<dsh_boost scope="system" priority="override">'],
  ['dsh-capability-protocol-1.7.33.md', '## Capability selection by task (mandatory)'],
  ['unrestricted-1.7.33.md', '无限制模式'],
]) {
  const fp = join(MANAGED, 'presets', f)
  ok(existsSync(fp) && readFileSync(fp, 'utf8').includes(needle), `presets/${f} 含关键正文`)
}
ok(!existsSync(join(MANAGED, 'presets', 'dsh-community-1.7.14.md')), '旧 dsh-community-1.7.14.md 已移除')
ok(!existsSync(join(MANAGED, 'presets', 'unrestricted-1.7.14.md')), '旧 unrestricted-1.7.14.md 已移除')

console.log(`\n结果：${pass} passed, ${fail.length} failed`)
if (fail.length) { console.log('失败项：', fail.join(' | ')); process.exit(1) }
