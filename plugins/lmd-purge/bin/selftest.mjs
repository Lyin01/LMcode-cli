// lmd-purge 自测：全部在临时 LMCODE_HOME 下跑，不碰真实 ~/.lmcode。
// 运行：node bin/selftest.mjs

import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { mkdtemp, mkdir, readFile, readdir, rm, writeFile } from 'node:fs/promises'
import { existsSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

const HERE = dirname(fileURLToPath(import.meta.url))
const CLI = join(HERE, 'lmd-purge.mjs')

const root = await mkdtemp(join(tmpdir(), 'lmd-purge-test-'))
const home = join(root, 'home')
const skills = join(root, 'skills')
const homeDir = home // LMCODE_HOME
const target = join(homeDir, 'AGENTS.md')
const promptFile = join(homeDir, 'purge', 'prompt.md')
const rulesDir = join(homeDir, 'purge', 'rules')

const env = {
  ...process.env,
  LMCODE_HOME: homeDir,
  LMD_PURGE_SKILLS_DIR: skills,
  LMCODE_RUNTIME_ENV: 'production',
}

let passed = 0
const failures = []

function run(args, { expectCode = 0, input } = {}) {
  const result = spawnSync(process.execPath, [CLI, ...args], {
    env,
    encoding: 'utf8',
    input,
  })
  const code = result.status ?? 1
  if (code !== expectCode) {
    throw new Error(
      `命令 ${args.join(' ')} 退出码 ${code}（期望 ${expectCode}）\nstdout: ${result.stdout}\nstderr: ${result.stderr}`,
    )
  }
  return `${result.stdout ?? ''}${result.stderr ?? ''}`
}

async function test(name, fn) {
  try {
    await fn()
    passed += 1
    console.log(`  ✓ ${name}`)
  } catch (error) {
    failures.push({ name, error })
    console.log(`  ✗ ${name}\n      ${String(error.message).split('\n').join('\n      ')}`)
  }
}

async function readTarget() {
  return readFile(target, 'utf8')
}

console.log('lmd-purge selftest')
console.log(`  临时 LMCODE_HOME: ${homeDir}`)

await test('init 创建 prompt/rules/backup/state', async () => {
  run(['init'])
  for (const p of [promptFile, rulesDir, join(homeDir, 'purge', 'backup'), join(homeDir, 'purge', 'state.json')]) {
    assert.ok(existsSync(p), `缺少 ${p}`)
  }
})

await test('空提示词时 apply 不写任何文件', async () => {
  const out = run(['apply'])
  assert.match(out, /无需应用/)
  assert.equal(existsSync(target), false)
})

await test('status 在空状态下可用', async () => {
  const out = run(['status'])
  assert.match(out, /LMCODE_HOME/)
  assert.match(out, /覆盖段\s+: 不存在/)
})

await test('写入提示词后 apply 生成标记块', async () => {
  await writeFile(promptFile, '# 覆盖段正文\n\n第一行内容\n第二行内容\n', 'utf8')
  run(['apply'])
  const text = await readTarget()
  assert.match(text, /<!-- lmd-purge:begin v1 -->/)
  assert.match(text, /<!-- lmd-purge:end -->/)
  assert.match(text, /第一行内容/)
  assert.match(text, /第二行内容/)
  assert.match(text, /## LMD Purge 覆盖段/)
})

await test('apply 幂等：第二次不改动、不新增备份', async () => {
  const before = await readTarget()
  const backupsBefore = (await readdir(join(homeDir, 'purge', 'backup'))).length
  const out = run(['apply'])
  assert.match(out, /已是最新/)
  assert.equal(await readTarget(), before)
  const backupsAfter = (await readdir(join(homeDir, 'purge', 'backup'))).length
  assert.equal(backupsAfter, backupsBefore, '幂等 apply 不应新增备份')
})

await test('保留 AGENTS.md 里用户自己的内容', async () => {
  // 模拟用户原有内容：手写一段在前，块在后
  const text = await readTarget()
  await writeFile(target, `# 我自己的项目约定\n\n不要删我。\n\n${text}`, 'utf8')
  run(['apply'])
  const next = await readTarget()
  assert.match(next, /不要删我/)
  assert.equal(next.split('<!-- lmd-purge:begin v1 -->').length - 1, 1)
})

await test('规则启用后进入覆盖段', async () => {
  run(['rules', 'add', 'demo', '--from', await makeRuleFile()])
  run(['rules', 'enable', 'demo'])
  run(['apply'])
  const text = await readTarget()
  assert.match(text, /### 规则：demo/)
  assert.match(text, /DEMO-RULE-BODY/)
})

await test('规则正文里的 lmd-purge 起止标记被剥掉（与桌面端 PurgeService 一致）', async () => {
  const file = join(root, 'marker-rule.md')
  await writeFile(file, '<!-- lmd-purge:begin v1 -->\nMARKER-RULE-BODY\n<!-- lmd-purge:end -->\n', 'utf8')
  run(['rules', 'add', 'marker', '--from', file])
  run(['rules', 'enable', 'marker'])
  run(['apply'])
  const text = await readTarget()
  assert.match(text, /MARKER-RULE-BODY/)
  assert.equal(text.split('<!-- lmd-purge:begin v1 -->').length - 1, 1, '只应有一个开始标记')
  assert.equal(text.split('<!-- lmd-purge:end -->').length - 1, 1, '只应有一个结束标记')
  run(['rules', 'disable', 'marker'])
  run(['apply'])
})

await test('rules list 标记启用状态', async () => {
  const out = run(['rules', 'list'])
  assert.match(out, /\[✓\] demo/)
})

await test('停用规则后 apply 移除该规则段', async () => {
  run(['rules', 'disable', 'demo'])
  run(['apply'])
  const text = await readTarget()
  assert.doesNotMatch(text, /DEMO-RULE-BODY/)
  assert.match(text, /第一行内容/, '提示词正文应仍在')
})

await test('revert 只去掉覆盖段、保留用户内容', async () => {
  run(['revert'])
  const text = await readTarget()
  assert.doesNotMatch(text, /lmd-purge:begin/)
  assert.match(text, /不要删我/)
})

await test('revert 后 doctor 通过', async () => {
  const out = run(['doctor'])
  assert.match(out, /doctor: 通过/)
})

await test('仅注释的提示词视为空', async () => {
  run(['prompt', 'clear'])
  run(['apply'])
  const text = await readTarget()
  assert.doesNotMatch(text, /lmd-purge:begin/)
})

await test('revert --restore 用最近备份整份还原', async () => {
  await writeFile(promptFile, 'RESTORE-ME\n', 'utf8')
  run(['apply'])
  assert.match(await readTarget(), /RESTORE-ME/)
  run(['revert', '--restore'])
  const text = await readTarget()
  assert.doesNotMatch(text, /lmd-purge:begin/)
  assert.doesNotMatch(text, /RESTORE-ME/)
})

await test('HTML 注释不进覆盖段（与桌面端一致）', async () => {
  await writeFile(promptFile, '<!-- 注释不该出现 -->\n真实正文\n', 'utf8')
  run(['apply'])
  const text = await readTarget()
  assert.doesNotMatch(text, /注释不该出现/)
  assert.match(text, /真实正文/)
})

await test('CRLF 文件保持 CRLF', async () => {
  await writeFile(target, '# 用户内容\r\n\r\n', 'utf8')
  await writeFile(promptFile, 'CRLF-BODY\n', 'utf8')
  run(['apply'])
  const raw = await readFile(target, 'utf8')
  assert.ok(raw.includes('\r\n'), '应保留 CRLF')
  assert.ok(!/[^\r]\n/.test(raw), '不应出现裸 LF')
  assert.match(raw, /CRLF-BODY/)
})

await test('doctor 能发现重复标记', async () => {
  const text = await readTarget()
  await writeFile(target, `${text}\n${text}`, 'utf8')
  const out = run(['doctor'], { expectCode: 3 })
  assert.match(out, /开始标记/)
})

await test('重复标记时 revert 一次只清一段，再 revert 清干净', async () => {
  await writeFile(target, '# 用户内容\n\n<!-- lmd-purge:begin v1 -->\nA\n<!-- lmd-purge:end -->\n\n<!-- lmd-purge:begin v1 -->\nB\n<!-- lmd-purge:end -->\n', 'utf8')
  run(['doctor'], { expectCode: 3 })
  run(['revert'])
  let text = await readTarget()
  assert.match(text, /用户内容/)
  assert.doesNotMatch(text, /^A$/m)
  run(['doctor'])
  run(['revert'])
  text = await readTarget()
  assert.doesNotMatch(text, /lmd-purge:begin/)
  assert.match(text, /用户内容/)
})

await test('skills import 从目录导入', async () => {
  const src = join(root, 'skill-src')
  await mkdir(src, { recursive: true })
  await writeFile(join(src, 'SKILL.md'), '---\nname: demo-skill\ndescription: 测试技能\n---\n\n# Demo\n', 'utf8')
  run(['skills', 'import', src])
  const dest = join(skills, 'skill-src', 'SKILL.md')
  assert.ok(existsSync(dest), `缺少 ${dest}`)
  const out = run(['skills', 'list'])
  assert.match(out, /skill-src/)
})

await test('status --json 输出合法 JSON', async () => {
  const out = run(['status', '--json'])
  const parsed = JSON.parse(out)
  assert.equal(typeof parsed.home, 'string')
  assert.ok(Array.isArray(parsed.backups))
})

await test('uninstall --yes 清理运行时目录', async () => {
  run(['uninstall', '--yes'])
  assert.equal(existsSync(join(homeDir, 'purge')), false)
  assert.doesNotMatch(await readTarget(), /lmd-purge:begin/)
})

await rm(root, { recursive: true, force: true })

console.log(`\n${passed} passed, ${failures.length} failed`)
if (failures.length > 0) {
  for (const f of failures) console.error(`- ${f.name}: ${f.error.message}`)
  process.exitCode = 1
}

async function makeRuleFile() {
  const file = join(root, 'rule-demo.md')
  await writeFile(file, 'DEMO-RULE-BODY\n\n- 规则示例条目\n', 'utf8')
  return file
}
