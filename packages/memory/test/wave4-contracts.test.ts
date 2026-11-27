import { mkdtemp, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { afterEach, describe, expect, it } from 'vitest';

import {
  MemoryMemoStore,
  createMemoryMemo,
  rankMemos,
  type EmbeddingEngine,
  type MemoryMemoSummary,
} from '../src/index';

const tempDirs: string[] = [];

afterEach(async () => {
  while (tempDirs.length > 0) {
    const dir = tempDirs.pop()!;
    await rm(dir, { recursive: true, force: true }).catch(() => {});
  }
});

describe('Wave 4 memory contracts', () => {
  it('rankMemos includes memo.tags in keyword similarity', () => {
    const now = Date.now();
    const withTag: MemoryMemoSummary = {
      id: 'm1',
      sourceSessionId: 's1',
      extractionSource: 'manual',
      kind: 'task',
      userNeed: 'build desktop installer',
      approach: 'run release script',
      outcome: 'success',
      whatFailed: '',
      whatWorked: 'success',
      tags: ['authenticode', 'codesigning'],
      projectDir: '/repo',
      recordedAt: now,
    };
    const withoutTag: MemoryMemoSummary = {
      ...withTag,
      id: 'm2',
      tags: [],
    };
    const scored = rankMemos([withoutTag, withTag], 'authenticode codesigning', {
      currentProjectDir: '/repo',
      maxResults: 5,
    });
    expect(scored[0]?.memo.id).toBe('m1');
    expect(scored[0]!.score).toBeGreaterThan(scored[1]!.score);
  });

  it('setEmbeddingEngine backfills memos missing vectors for the newly active model', async () => {
    const dir = await mkdtemp(join(tmpdir(), 'lmcode-mem-w4-'));
    tempDirs.push(dir);

    const store = new MemoryMemoStore(dir);
    await store.init();
    try {
      const embedCallsA: string[] = [];
      const engineA: EmbeddingEngine = {
        available: true,
        model: 'embed-model-a',
        embedBatch: async (texts) => {
          embedCallsA.push(...texts);
          return texts.map(() => new Float32Array([1, 0, 0]));
        },
        cosineSimilarity: () => 1,
      };
      store.setEmbeddingEngine(engineA);
      const memo = createMemoryMemo({
        kind: 'preference',
        sourceSessionId: 's1',
        outcome: 'completed',
        extractionSource: 'manual',
        userNeed: 'switch embedding model test',
        approach: 'store memo under model A',
        whatFailed: '',
        whatWorked: 'indexed under A',
        tags: ['embeddings'],
        projectDir: dir,
      });
      await store.append(memo);
      await store.flushEmbeddings();
      expect(embedCallsA.length).toBeGreaterThan(0);
      expect(store.getEmbeddedMemoIds([memo.id]).has(memo.id)).toBe(true);

      // Switch to model B: setEmbeddingEngine triggers model-scoped backfill.
      const embedCallsB: string[] = [];
      const engineB: EmbeddingEngine = {
        available: true,
        model: 'embed-model-b',
        embedBatch: async (texts) => {
          embedCallsB.push(...texts);
          return texts.map(() => new Float32Array([0, 1, 0]));
        },
        cosineSimilarity: () => 1,
      };
      store.setEmbeddingEngine(engineB);
      // Wait for async backfill scheduling + embedding flush.
      await new Promise((r) => setTimeout(r, 30));
      await store.flushEmbeddings();
      expect(embedCallsB.length).toBe(1);
      expect(store.getEmbeddedMemoIds([memo.id]).has(memo.id)).toBe(true);
    } finally {
      await store.close();
    }
  });
});
