import { mkdtempSync } from 'node:fs';
import { readdir, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'pathe';
import { afterEach, describe, expect, it } from 'vitest';

import {
  appendSessionIndexEntry,
  readSessionIndex,
  removeSessionIndexEntry,
} from '../../src/session/store/session-index';
import { SessionStore } from '../../src/session/store/session-store';
import { atomicWrite } from '../../src/utils/fs';

const tempDirs: string[] = [];

afterEach(async () => {
  for (const dir of tempDirs.splice(0)) {
    await rm(dir, { recursive: true, force: true }).catch(() => {});
  }
});

function makeTempDir(): string {
  const dir = mkdtempSync(join(tmpdir(), 'lmcode-fs-store-'));
  tempDirs.push(dir);
  return dir;
}

describe('atomicWrite', () => {
  it('replaces an existing file atomically without leaving stray temp files', async () => {
    const dir = makeTempDir();
    const target = join(dir, 'state.json');

    await atomicWrite(target, '{"v":1}\n');
    await atomicWrite(target, '{"v":2}\n');

    expect(await readFile(target, 'utf-8')).toBe('{"v":2}\n');
    const entries = await readdir(dir);
    expect(entries).toEqual(['state.json']);
  });
});

describe('session-index concurrency', () => {
  it('preserves concurrent appends and removals without losing entries', async () => {
    const homeDir = makeTempDir();
    const sessionsDir = join(homeDir, 'sessions');
    const ids = Array.from({ length: 12 }, (_, idx) => `sess-${idx}`);

    await Promise.all(
      ids.map((id, idx) =>
        appendSessionIndexEntry(homeDir, {
          sessionId: id,
          sessionDir: join(sessionsDir, 'wd_test', id),
          workDir: join(homeDir, `work-${idx}`),
        }),
      ),
    );

    const beforeRemove = await readSessionIndex(homeDir, sessionsDir);
    expect(beforeRemove.size).toBe(12);

    await Promise.all([
      removeSessionIndexEntry(homeDir, 'sess-2'),
      removeSessionIndexEntry(homeDir, 'sess-7'),
      appendSessionIndexEntry(homeDir, {
        sessionId: 'sess-new',
        sessionDir: join(sessionsDir, 'wd_test', 'sess-new'),
        workDir: join(homeDir, 'work-new'),
      }),
    ]);

    const afterRemove = await readSessionIndex(homeDir, sessionsDir);
    expect(afterRemove.has('sess-2')).toBe(false);
    expect(afterRemove.has('sess-7')).toBe(false);
    expect(afterRemove.has('sess-new')).toBe(true);
    expect(afterRemove.size).toBe(11);
  });
});

describe('SessionStore concurrent listing and atomic rename', () => {
  it('lists multiple sessions across workdirs and preserves atomic renames', async () => {
    const homeDir = makeTempDir();
    const store = new SessionStore(homeDir);
    const workDirs = [join(homeDir, 'proj-a'), join(homeDir, 'proj-b'), join(homeDir, 'proj-c')];

    const created = await Promise.all(
      Array.from({ length: 10 }, (_, idx) =>
        store.create({
          workDir: workDirs[idx % workDirs.length]!,
          id: `session-${String(idx).padStart(2, '0')}`,
        }),
      ),
    );

    const first = created[0]!;
    const firstDir = store.sessionDirFor({ id: first.id, workDir: first.workDir });
    await writeFile(
      join(firstDir, 'state.json'),
      JSON.stringify({ title: 'Initial Title', isCustomTitle: false }),
      'utf-8',
    );
    await store.rename(first.id, 'Renamed Atomic Title');

    const createdIds = new Set(created.map((s) => s.id));
    const allSessions = await store.list();
    const ownSessions = allSessions.filter((s) => createdIds.has(s.id));
    expect(ownSessions).toHaveLength(10);
    const renamed = ownSessions.find((s) => s.id === first.id);
    expect(renamed?.title).toBe('Renamed Atomic Title');
    const savedState = JSON.parse(await readFile(join(firstDir, 'state.json'), 'utf-8')) as {
      title?: string;
      isCustomTitle?: boolean;
    };
    expect(savedState.title).toBe('Renamed Atomic Title');
    expect(savedState.isCustomTitle).toBe(true);

    const projASessions = await store.list({ workDir: workDirs[0]! });
    expect(projASessions.every((s) => s.workDir === workDirs[0])).toBe(true);
    expect(projASessions.length).toBeGreaterThanOrEqual(3);
  });
});
