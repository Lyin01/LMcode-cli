import { dirname, join } from 'pathe';

import type { Jian } from '@lmcode-cli/jian';

import { listDirectory } from '../tools/support/list-directory';
import type { SystemPromptContext } from './types';

const AGENTS_MD_MAX_BYTES = 128 * 1024;
const LEGACY_CC_CONNECT_INJECTION =
  /【重要】你可以通过以下命令向用户发送图片或文件：[\s\S]*?Replies are delivered as plain text to Weixin\. Avoid markdown tables; use short paragraphs\.\s*/g;
const S_IFMT = 0o170000;
const S_IFREG = 0o100000;

export type PreparedSystemPromptContext = Pick<SystemPromptContext, 'cwdListing'> & {
  agentsMd: string;
  agentsMdPaths: string[];
};

export async function prepareSystemPromptContext(
  jian: Jian,
  lmcodeHomeDir?: string,
): Promise<PreparedSystemPromptContext> {
  const [cwdListing, agentsMdResult] = await Promise.all([
    listDirectory(jian),
    loadAgentsMd(jian, lmcodeHomeDir),
  ]);
  return {
    cwdListing,
    agentsMd: agentsMdResult.content,
    agentsMdPaths: agentsMdResult.paths,
  };
}

export async function loadAgentsMd(
  jian: Jian,
  lmcodeHomeDir?: string,
): Promise<{
  content: string;
  paths: string[];
  dirPaths: string[];
}> {
  const workDir = jian.getcwd();
  const projectRoot = await findProjectRoot(jian, workDir);
  const dirs = dirsRootToLeaf(jian, workDir, projectRoot);
  const discovered: AgentFile[] = [];
  const seen = new Set<string>();

  const collect = async (path: string): Promise<boolean> => {
    const file = await readAgentFile(jian, path);
    if (file === undefined) return false;
    const key = jian.normpath(file.path);
    if (seen.has(key)) return false;
    seen.add(key);
    discovered.push(file);
    return true;
  };

  // User-level files come first so any project-level AGENTS.md overrides them.
  // When a session specifies an isolated lmcodeHomeDir, read user-level
  // AGENTS.md from that home instead of leaking the host user's ~/.lmcode/.
  const home = jian.gethome();
  const defaultLmcodeHome = join(home, '.lmcode');
  const resolvedLmcodeHome = lmcodeHomeDir ?? defaultLmcodeHome;
  await collect(join(resolvedLmcodeHome, 'AGENTS.md'));

  // Generic user-level dir (.agents) matches skill discovery when using the
  // default host home. Isolated harnesses with a custom lmcodeHomeDir skip it.
  if (jian.normpath(resolvedLmcodeHome) === jian.normpath(defaultLmcodeHome)) {
    const genericDirs = [join(home, '.agents')];
    const genericFiles = genericDirs.flatMap((dir) =>
      ['AGENTS.md', 'agents.md'].map((name) => join(dir, name)),
    );
    for (const file of genericFiles) {
      if (await collect(file)) break;
    }
  }

  for (const dir of dirs) {
    await collect(join(dir, '.lmcode', 'AGENTS.md'));
    for (const fileName of ['AGENTS.md', 'agents.md']) {
      if (await collect(join(dir, fileName))) break;
    }
  }

  return {
    content: renderAgentFiles(discovered),
    paths: discovered.map((f) => f.path),
    dirPaths: discovered.map((f) => dirname(f.path)),
  };
}

async function findProjectRoot(jian: Jian, workDir: string): Promise<string> {
  const initial = jian.normpath(workDir);
  let current = initial;

  while (true) {
    if (await pathExists(jian, join(current, '.git'))) return current;
    const parent = dirname(current);
    if (parent === current) return initial;
    current = parent;
  }
}

function dirsRootToLeaf(jian: Jian, workDir: string, projectRoot: string): string[] {
  const dirs: string[] = [];
  let current = jian.normpath(workDir);

  while (true) {
    dirs.push(current);
    if (current === projectRoot) break;
    const parent = dirname(current);
    if (parent === current) break;
    current = parent;
  }

  return dirs.toReversed();
}

interface AgentFile {
  readonly path: string;
  readonly content: string;
}

const MAX_AGENT_FILE_READ_BYTES = 2 * 1024 * 1024;

async function readAgentFile(jian: Jian, path: string): Promise<AgentFile | undefined> {
  if (!(await isFile(jian, path))) return undefined;
  let raw: string;
  try {
    const st = await jian.stat(path);
    if (typeof st.stSize === 'number' && st.stSize > MAX_AGENT_FILE_READ_BYTES) {
      const bytes = await jian.readBytes(path, MAX_AGENT_FILE_READ_BYTES);
      raw = bytes.toString('utf8');
    } else {
      raw = await jian.readText(path, { errors: 'ignore' });
    }
  } catch {
    raw = await jian.readText(path, { errors: 'ignore' });
  }
  // Older stream-json hosts temporarily prepended cc-connect instructions to
  // this file. A forced shutdown could strand and repeatedly duplicate them.
  const isLmcodeInstructionsFile = /[\\/]\.lmcode[\\/]AGENTS\.md$/i.test(path);
  const content = (isLmcodeInstructionsFile ? raw.replace(LEGACY_CC_CONNECT_INJECTION, '') : raw).trim();
  if (content.length === 0) return undefined;
  return { path, content };
}

async function pathExists(jian: Jian, path: string): Promise<boolean> {
  try {
    await jian.stat(path);
    return true;
  } catch {
    return false;
  }
}

async function isFile(jian: Jian, path: string): Promise<boolean> {
  try {
    const stat = await jian.stat(path);
    return (stat.stMode & S_IFMT) === S_IFREG;
  } catch {
    return false;
  }
}

function renderAgentFiles(files: readonly AgentFile[]): string {
  if (files.length === 0) return '';

  let remaining = AGENTS_MD_MAX_BYTES;
  const budgeted: Array<AgentFile | undefined> = Array.from({ length: files.length });

  for (let i = files.length - 1; i >= 0; i--) {
    const file = files[i];
    if (file === undefined) continue;

    const annotation = annotationFor(file.path);
    const separator = i < files.length - 1 ? '\n\n' : '';
    remaining -= byteLength(annotation) + byteLength(separator);
    if (remaining <= 0) {
      budgeted[i] = { path: file.path, content: '' };
      remaining = 0;
      continue;
    }

    let content = file.content;
    if (byteLength(content) > remaining) {
      content = truncateUtf8(content, remaining).trim();
    }
    remaining -= byteLength(content);
    budgeted[i] = { path: file.path, content };
  }

  return budgeted
    .filter((file): file is AgentFile => file !== undefined && file.content.length > 0)
    .map((file) => `${annotationFor(file.path)}${file.content}`)
    .join('\n\n');
}

function truncateUtf8(text: string, maxBytes: number): string {
  if (maxBytes <= 0 || text.length === 0) return '';
  if (byteLength(text) <= maxBytes) return text;
  let lo = 0;
  let hi = text.length;
  while (lo < hi) {
    const mid = (lo + hi + 1) >> 1;
    if (byteLength(text.slice(0, mid)) <= maxBytes) {
      lo = mid;
    } else {
      hi = mid - 1;
    }
  }
  // Never leave a dangling UTF-16 high surrogate at the cut boundary.
  if (lo > 0) {
    const lastCode = text.charCodeAt(lo - 1);
    if (lastCode >= 0xd800 && lastCode <= 0xdbff) {
      lo -= 1;
    }
  }
  return text.slice(0, lo);
}

function byteLength(text: string): number {
  return Buffer.byteLength(text, 'utf8');
}

function annotationFor(path: string): string {
  return `<!-- From: ${path} -->\n`;
}
