import { DatabaseSync } from 'node:sqlite';
import { mkdtemp, mkdir, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { afterEach, describe, expect, it } from 'vitest';

import { MemoryMemoStore, createMemoryMemo } from '../src/index';

const tempDirs: string[] = [];

afterEach(async () => {
  while (tempDirs.length > 0) {
    const dir = tempDirs.pop()!;
    await rm(dir, { recursive: true, force: true }).catch(() => {});
  }
});

describe('Wave 5 memory FTS5 integrity & backfill contracts', () => {
  it('backfills unindexed memos written without FTS rows and deletes without SQLITE_CORRUPT_VTAB', async () => {
    const dir = await mkdtemp(join(tmpdir(), 'lmcode-mem-w5-'));
    tempDirs.push(dir);
    await mkdir(join(dir, 'memory'), { recursive: true });
    const dbPath = join(dir, 'memory', 'memos.sqlite');

    // Simulate pre-Wave-4 Rust writing a row directly into `memos` without `memos_fts`.
    const raw = new DatabaseSync(dbPath);
    raw.exec(`
      CREATE TABLE memos (
        id TEXT PRIMARY KEY,
        source_session_id TEXT NOT NULL,
        source_session_title TEXT,
        user_need TEXT NOT NULL,
        approach TEXT NOT NULL,
        outcome TEXT NOT NULL,
        what_failed TEXT NOT NULL DEFAULT 'none',
        what_worked TEXT NOT NULL DEFAULT 'none',
        extraction_source TEXT NOT NULL CHECK(extraction_source IN ('compaction', 'exit', 'manual')),
        recorded_at INTEGER NOT NULL,
        project_dir TEXT NOT NULL DEFAULT '',
        tags TEXT NOT NULL DEFAULT '[]',
        kind TEXT NOT NULL DEFAULT 'task'
      );
      INSERT INTO memos (
        id, source_session_id, source_session_title, user_need, approach,
        outcome, what_failed, what_worked, extraction_source, recorded_at, project_dir, tags, kind
      ) VALUES (
        'legacy-rust-1', 's0', 'legacy', 'alpha token repair', 'direct sqlite write',
        'done', 'none', 'ok', 'manual', 1000, '/repo', '[]', 'task'
      );
    `);
    raw.close();

    const store = new MemoryMemoStore(dir);
    await store.append(
      createMemoryMemo({
        sourceSessionId: 's1',
        userNeed: 'alpha token indexed',
        approach: 'ts write',
        outcome: 'done',
        whatFailed: 'none',
        whatWorked: 'ok',
        extractionSource: 'manual',
        projectDir: '/repo',
      }),
    );

    // Legacy row was backfilled and searchable
    const beforeDelete = await store.search('alpha');
    expect(beforeDelete.map((m) => m.id)).toContain('legacy-rust-1');

    // Deleting the legacy row must not corrupt FTS5
    await store.delete('legacy-rust-1');
    const afterDelete = await store.search('alpha');
    expect(afterDelete.map((m) => m.id)).not.toContain('legacy-rust-1');
    expect(afterDelete.length).toBe(1);
    await store.close();
  });
});
