import { createHash } from 'node:crypto'
import * as fs from 'node:fs/promises'
import * as path from 'node:path'
import type { GitWorktreeInfo } from '../shared/worktree-types.js'
import { inspectGitRepository, runGitCommand } from './git-review.js'
import {
  removeEmptyWorktreeDirectory,
  reserveWorktreePath,
} from './worktree-path-reservation.js'

function gitError(stderr: string, fallback: string): Error {
  const firstLine = stderr.trim().split(/\r?\n/, 1)[0]
  return new Error(firstLine || fallback)
}

function comparablePath(value: string): string {
  const resolved = path.resolve(value)
  return process.platform === 'win32' ? resolved.toLowerCase() : resolved
}

async function comparableExistingPath(value: string): Promise<string> {
  const resolved = await fs.realpath(value).catch(() => path.resolve(value))
  return comparablePath(resolved)
}

async function findWorktreeByPath(
  worktrees: readonly GitWorktreeInfo[],
  requestedPath: string,
): Promise<GitWorktreeInfo | undefined> {
  const requested = await comparableExistingPath(requestedPath)
  for (const worktree of worktrees) {
    if (await comparableExistingPath(worktree.path) === requested) return worktree
  }
  return undefined
}

function parseWorktreeBlockLines(
  lines: readonly string[],
  index: number,
  currentRoot: string,
): GitWorktreeInfo | null {
  const values = new Map<string, string>()
  const flags = new Set<string>()
  for (const line of lines) {
    if (line.length === 0) continue
    const separator = line.indexOf(' ')
    if (separator < 0) {
      flags.add(line)
    } else {
      values.set(line.slice(0, separator), line.slice(separator + 1))
    }
  }
  const worktreePath = values.get('worktree')
  if (!worktreePath) return null
  const branchRef = values.get('branch')
  return {
    path: path.resolve(worktreePath),
    head: values.get('HEAD') ?? '',
    branch: branchRef?.replace(/^refs\/heads\//, ''),
    detached: flags.has('detached'),
    bare: flags.has('bare'),
    locked: values.has('locked') || flags.has('locked'),
    lockReason: values.get('locked'),
    isMain: index === 0,
    isCurrent: comparablePath(worktreePath) === comparablePath(currentRoot),
  }
}

export function parseGitWorktrees(output: string, currentRoot: string): readonly GitWorktreeInfo[] {
  const blocks: string[][] = []
  if (output.includes('\0')) {
    let current: string[] = []
    for (const entry of output.split('\0')) {
      if (entry.length === 0) {
        if (current.length > 0) {
          blocks.push(current)
          current = []
        }
      } else {
        current.push(entry)
      }
    }
    if (current.length > 0) blocks.push(current)
  } else {
    for (const block of output.trim().split(/\r?\n\r?\n/).filter(Boolean)) {
      blocks.push(block.split(/\r?\n/))
    }
  }

  return blocks.flatMap((lines, index) => {
    const parsed = parseWorktreeBlockLines(lines, index, currentRoot)
    return parsed === null ? [] : [parsed]
  })
}

export async function listGitWorktrees(workDir: string): Promise<readonly GitWorktreeInfo[]> {
  const snapshot = await inspectGitRepository(workDir)
  if (!snapshot.isRepository || !snapshot.root) {
    throw new Error(snapshot.error || '当前项目不是 Git 仓库')
  }
  const result = await runGitCommand(snapshot.root, ['worktree', 'list', '--porcelain', '-z'])
  if (!result.ok) throw gitError(result.stderr, '无法读取 Git 工作树')
  return parseGitWorktrees(result.stdout, snapshot.root)
}

export async function resolveGitWorktree(
  workDir: string,
  requestedPath: string,
): Promise<GitWorktreeInfo> {
  if (!requestedPath || requestedPath.includes('\0')) throw new Error('工作树路径无效')
  const worktree = await findWorktreeByPath(await listGitWorktrees(workDir), requestedPath)
  if (!worktree) throw new Error('目标目录不在当前仓库的 Git 工作树列表中')
  return worktree
}

export async function removeGitWorktree(
  workDir: string,
  worktreePath: string,
  branchToDelete?: string,
): Promise<void> {
  const snapshot = await inspectGitRepository(workDir).catch(() => undefined)
  const root = snapshot?.isRepository && snapshot.root ? snapshot.root : workDir
  await runGitCommand(root, ['worktree', 'remove', '--force', '--', worktreePath]).catch(() => undefined)
  if (branchToDelete) {
    await runGitCommand(root, ['branch', '-D', '--', branchToDelete]).catch(() => undefined)
  }
}

export interface CreatedGitWorktree {
  readonly worktree: GitWorktreeInfo
  readonly createdBranch: boolean
}

export async function createGitWorktreeWithMeta(
  workDir: string,
  storageRoot: string,
  branchName: string,
): Promise<CreatedGitWorktree> {
  const branch = branchName.trim()
  if (!branch) throw new Error('请输入工作树分支名称')
  if (branch.startsWith('-') || branch.startsWith('refs/')) {
    throw new Error('分支名称不符合 Git 规范')
  }

  const snapshot = await inspectGitRepository(workDir)
  if (!snapshot.isRepository || !snapshot.root) {
    throw new Error(snapshot.error || '当前项目不是 Git 仓库')
  }
  const validBranch = await runGitCommand(snapshot.root, ['check-ref-format', '--branch', branch])
  if (!validBranch.ok) throw new Error('分支名称不符合 Git 规范')
  const canonicalBranch = validBranch.stdout.trim() || branch
  if (canonicalBranch.startsWith('-') || canonicalBranch.startsWith('refs/')) {
    throw new Error('分支名称不符合 Git 规范')
  }

  const commonDir = await runGitCommand(snapshot.root, [
    'rev-parse',
    '--path-format=absolute',
    '--git-common-dir',
  ])
  if (!commonDir.ok) throw gitError(commonDir.stderr, '无法定位 Git 公共目录')
  const repositoryRoot = path.dirname(commonDir.stdout.trim())
  const repositoryName = path.basename(repositoryRoot) || 'repository'
  const repositoryKey = createHash('sha256')
    .update(comparablePath(repositoryRoot))
    .digest('hex')
    .slice(0, 10)
  const baseDir = path.join(storageRoot, 'worktrees', `${repositoryName}-${repositoryKey}`)
  await fs.mkdir(baseDir, { recursive: true })
  const reservation = await reserveWorktreePath(baseDir, canonicalBranch)
  const targetPath = reservation.path
  try {
    const branchExists = await runGitCommand(snapshot.root, [
      'show-ref',
      '--verify',
      '--quiet',
      `refs/heads/${canonicalBranch}`,
    ])
    const createdBranch = !branchExists.ok
    const args = branchExists.ok
      ? ['worktree', 'add', '--', targetPath, canonicalBranch]
      : ['worktree', 'add', '-b', canonicalBranch, '--', targetPath, 'HEAD']
    const result = await runGitCommand(snapshot.root, args)
    if (!result.ok) {
      await removeEmptyWorktreeDirectory(targetPath).catch(() => undefined)
      throw gitError(result.stderr, '无法创建 Git 工作树')
    }

    try {
      const worktrees = await listGitWorktrees(targetPath)
      const created = await findWorktreeByPath(worktrees, targetPath)
      if (!created) throw new Error('Git 已创建工作树，但无法从列表中读取它')
      return { worktree: created, createdBranch }
    } catch (error) {
      await removeGitWorktree(
        snapshot.root,
        targetPath,
        createdBranch ? canonicalBranch : undefined,
      ).catch(() => undefined)
      throw error
    }
  } finally {
    await reservation.release().catch(() => undefined)
  }
}

export async function createGitWorktree(
  workDir: string,
  storageRoot: string,
  branchName: string,
): Promise<GitWorktreeInfo> {
  const { worktree } = await createGitWorktreeWithMeta(workDir, storageRoot, branchName)
  return worktree
}
