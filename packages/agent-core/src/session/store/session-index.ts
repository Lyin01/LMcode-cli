import { appendFile, mkdir, readFile } from 'node:fs/promises';
import { basename, dirname, isAbsolute, join, relative, resolve } from 'pathe';

import { atomicWrite } from '#/utils/fs';

export interface SessionIndexEntry {
  readonly sessionId: string;
  readonly sessionDir: string;
  readonly workDir: string;
}

/**
 * Per-index-path write queue so concurrent `appendSessionIndexEntry` and
 * `removeSessionIndexEntry` calls never clobber each other's updates.
 */
const indexWriteQueues = new Map<string, Promise<void>>();

async function withIndexWriteLock<T>(indexPath: string, fn: () => Promise<T>): Promise<T> {
  const key = resolve(indexPath);
  const previous = indexWriteQueues.get(key) ?? Promise.resolve();
  let release!: () => void;
  const gate = new Promise<void>((r) => {
    release = r;
  });
  const tail = previous.then(() => gate, () => gate);
  indexWriteQueues.set(key, tail);
  await previous.catch(() => {});
  try {
    return await fn();
  } finally {
    release();
    if (indexWriteQueues.get(key) === tail) {
      indexWriteQueues.delete(key);
    }
  }
}

export function sessionIndexPath(homeDir: string): string {
  return join(homeDir, 'session_index.jsonl');
}

export async function appendSessionIndexEntry(
  homeDir: string,
  entry: SessionIndexEntry,
): Promise<void> {
  const indexPath = sessionIndexPath(homeDir);
  await withIndexWriteLock(indexPath, async () => {
    await mkdir(dirname(indexPath), { recursive: true, mode: 0o700 });
    await appendFile(indexPath, `${JSON.stringify(entry)}\n`, 'utf-8');
  });
}

export async function readSessionIndex(
  homeDir: string,
  sessionsDir: string,
): Promise<Map<string, SessionIndexEntry>> {
  let raw: string;
  try {
    raw = await readFile(sessionIndexPath(homeDir), 'utf-8');
  } catch {
    return new Map();
  }

  const result = new Map<string, SessionIndexEntry>();
  for (const line of raw.split(/\r?\n/)) {
    const trimmed = line.trim();
    if (trimmed === '') continue;
    const entry = parseIndexLine(trimmed);
    if (entry === undefined) continue;
    const sessionDir = resolve(entry.sessionDir);
    if (!isAbsolute(entry.sessionDir)) continue;
    if (!isAbsolute(entry.workDir)) continue;
    if (!isPathInside(sessionsDir, sessionDir)) continue;
    if (basename(sessionDir) !== entry.sessionId) continue;
    result.set(entry.sessionId, {
      sessionId: entry.sessionId,
      sessionDir,
      workDir: resolve(entry.workDir),
    });
  }
  return result;
}

export async function removeSessionIndexEntry(homeDir: string, sessionId: string): Promise<void> {
  const indexPath = sessionIndexPath(homeDir);
  await withIndexWriteLock(indexPath, async () => {
    let raw: string;
    try {
      raw = await readFile(indexPath, 'utf-8');
    } catch {
      return;
    }

    const lines = raw.split(/\r?\n/);
    const kept: string[] = [];
    for (const line of lines) {
      const trimmed = line.trim();
      if (trimmed === '') continue;
      const entry = parseIndexLine(trimmed);
      if (entry === undefined || entry.sessionId === sessionId) continue;
      kept.push(line);
    }

    const nextContent = kept.length === 0 ? '' : `${kept.join('\n')}\n`;
    await atomicWrite(indexPath, nextContent);
  });
}

function parseIndexLine(line: string): SessionIndexEntry | undefined {
  try {
    const parsed = JSON.parse(line) as unknown;
    if (typeof parsed !== 'object' || parsed === null) return undefined;
    const entry = parsed as Partial<SessionIndexEntry>;
    if (
      typeof entry.sessionId !== 'string' ||
      typeof entry.sessionDir !== 'string' ||
      typeof entry.workDir !== 'string'
    ) {
      return undefined;
    }
    return {
      sessionId: entry.sessionId,
      sessionDir: entry.sessionDir,
      workDir: entry.workDir,
    };
  } catch {
    return undefined;
  }
}

function isPathInside(parent: string, child: string): boolean {
  const rel = relative(resolve(parent), resolve(child));
  return rel !== '' && !rel.startsWith('..') && !isAbsolute(rel);
}
