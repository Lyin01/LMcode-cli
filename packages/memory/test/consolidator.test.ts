import { describe, it, expect, beforeEach, afterEach } from 'vitest';
import { mkdtemp, rm } from 'node:fs/promises';
import { setTimeout as delay } from 'node:timers/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

import { MemoryMemoStore } from '../src/store.js';
import type { MemoryMemo } from '../src/models.js';
import { buildConsolidationPlan, applyConsolidation } from '../src/consolidator.js';

/**
 * Remove a temp dir, retrying on Windows where lingering SQLite WAL/SHM file
 * handles can briefly hold the directory locked (EBUSY/EPERM/ENOTEMPTY) even
 * after the store connection is closed.
 */
async function removeTempDir(dir: string): Promise<void> {
  for (let attempt = 0; attempt < 10; attempt += 1) {
    try {
      await rm(dir, { recursive: true, force: true });
      return;
    } catch (error) {
      const code = (error as NodeJS.ErrnoException).code;
      if (code !== 'ENOTEMPTY' && code !== 'EBUSY' && code !== 'EPERM') {
        throw error;
      }
      await delay(10);
    }
  }
  await rm(dir, { recursive: true, force: true });
}

function makeMemo(
  id: string,
  overrides: Partial<Omit<MemoryMemo, 'id'>> = {},
): MemoryMemo {
  return {
    sourceSessionId: 's1',
    sourceSessionTitle: 'Session',
    userNeed: 'Need',
    approach: 'Approach',
    outcome: '完成',
    whatFailed: 'none',
    whatWorked: 'none',
    extractionSource: 'exit',
    recordedAt: Date.now(),
    projectDir: '',
    ...overrides,
    id,
  };
}

describe('buildConsolidationPlan', () => {
  let tmpDir: string;
  let store: MemoryMemoStore;

  beforeEach(async () => {
    tmpDir = await mkdtemp(join(tmpdir(), 'lmcode-consolidator-test-'));
    store = new MemoryMemoStore(tmpDir);
  });

  afterEach(async () => {
    // Close the SQLite connection so Windows releases the db/WAL/SHM file
    // handles before we delete the temp dir, avoiding EBUSY on unlink.
    await store.close();
    await removeTempDir(tmpDir);
  });

  it('detects duplicate groups and tracks counts', async () => {
    await store.append(
      makeMemo('m1', {
        userNeed: 'Fix login token refresh',
        approach: 'Add axios interceptor',
        outcome: '完成',
        recordedAt: Date.now() - 9 * 24 * 60 * 60 * 1000,
      }),
    );
    await store.append(
      makeMemo('m2', {
        userNeed: 'Fix login token refresh bug',
        approach: 'Use axios interceptor for refresh',
        outcome: '完成',
        recordedAt: Date.now() - 7 * 24 * 60 * 60 * 1000,
      }),
    );

    const plan = await buildConsolidationPlan(store);
    expect(plan.summary.totalMemos).toBe(2);
    expect(plan.duplicateGroups.length).toBeGreaterThan(0);
    expect(plan.summary.relatedGroupsFound).toBe(0);
    expect(plan.summary.memosAfterConsolidation).toBeLessThan(2);
  });

  it('groups memos sharing a compound identifier as related but not duplicates', async () => {
    await store.append(
      makeMemo('r1', {
        userNeed: 'Install and use sample-tool',
        approach: 'curl install then run',
        outcome: '完成',
      }),
    );
    await store.append(
      makeMemo('r2', {
        userNeed: 'Delete sample-tool without asking',
        approach: 'rm -rf the folder silently',
        outcome: '完成',
      }),
    );
    await store.append(
      makeMemo('r3', {
        userNeed: 'Delete sample-tool cleanly',
        approach: 'remove config and binaries',
        outcome: '完成',
      }),
    );

    const plan = await buildConsolidationPlan(store);
    expect(plan.summary.totalMemos).toBe(3);
    expect(plan.duplicateGroups.length).toBe(0);
    expect(plan.relatedGroups.length).toBeGreaterThan(0);
    const relatedGroup = plan.relatedGroups.find((g) => g.topic === 'sample-tool');
    expect(relatedGroup).toBeDefined();
    expect(relatedGroup!.memos.length).toBe(3);
  });

  it('does not place the same memo in both duplicate and related groups', async () => {
    await store.append(
      makeMemo('m1', {
        userNeed: 'Fix login token refresh',
        approach: 'Add axios interceptor',
        outcome: '完成',
      }),
    );
    await store.append(
      makeMemo('m2', {
        userNeed: 'Fix login token refresh bug',
        approach: 'Use axios interceptor for refresh',
        outcome: '完成',
      }),
    );

    const plan = await buildConsolidationPlan(store);
    const duplicateIds = new Set(
      plan.duplicateGroups.flatMap((g) => g.memos.map((m) => m.id)),
    );
    const relatedIds = new Set(
      plan.relatedGroups.flatMap((g) => g.memos.map((m) => m.id)),
    );

    for (const id of duplicateIds) {
      expect(relatedIds.has(id)).toBe(false);
    }
  });

  it('reports zero groups for an empty store', async () => {
    const plan = await buildConsolidationPlan(store);
    expect(plan.summary.totalMemos).toBe(0);
    expect(plan.duplicateGroups.length).toBe(0);
    expect(plan.relatedGroups.length).toBe(0);
    expect(plan.resolved.length).toBe(0);
    expect(plan.stale.length).toBe(0);
  });
});

describe('applyConsolidation', () => {
  let tmpDir: string;
  let store: MemoryMemoStore;

  beforeEach(async () => {
    tmpDir = await mkdtemp(join(tmpdir(), 'lmcode-consolidator-apply-test-'));
    store = new MemoryMemoStore(tmpDir);
  });

  afterEach(async () => {
    // Close the SQLite connection so Windows releases the db/WAL/SHM file
    // handles before we delete the temp dir, avoiding EBUSY on unlink.
    await store.close();
    await removeTempDir(tmpDir);
  });

  it('does not delete memos in related groups', async () => {
    await store.append(
      makeMemo('r1', {
        userNeed: 'Install and use sample-tool',
        approach: 'curl install then run',
        outcome: '完成',
      }),
    );
    await store.append(
      makeMemo('r2', {
        userNeed: 'Delete sample-tool without asking',
        approach: 'rm -rf the folder silently',
        outcome: '完成',
      }),
    );

    const plan = await buildConsolidationPlan(store);
    expect(plan.relatedGroups.length).toBeGreaterThan(0);

    const result = await applyConsolidation(store, plan);
    expect(result.deleted).toBe(0);
    expect(result.created).toBe(0);

    const remaining: MemoryMemo[] = [];
    for await (const memo of store.read()) {
      remaining.push(memo);
    }
    expect(remaining.length).toBe(2);
  });

  it('keeps the merged memo in the project all originals shared', async () => {
    await store.append(
      makeMemo('p1', {
        userNeed: 'Fix login token refresh',
        approach: 'Add axios interceptor',
        projectDir: '/proj/alpha',
      }),
    );
    await store.append(
      makeMemo('p2', {
        userNeed: 'Fix login token refresh bug',
        approach: 'Use axios interceptor for refresh',
        projectDir: '/proj/alpha',
      }),
    );

    const plan = await buildConsolidationPlan(store);
    expect(plan.duplicateGroups.length).toBeGreaterThan(0);
    await applyConsolidation(store, plan);

    const remaining: MemoryMemo[] = [];
    for await (const memo of store.read()) {
      remaining.push(memo);
    }
    expect(remaining.length).toBe(1);
    expect(remaining[0]?.projectDir).toBe('/proj/alpha');
  });

  it('keeps the merged memo global when originals span multiple projects', async () => {
    await store.append(
      makeMemo('x1', {
        userNeed: 'Fix login token refresh',
        approach: 'Add axios interceptor',
        projectDir: '/proj/alpha',
      }),
    );
    await store.append(
      makeMemo('x2', {
        userNeed: 'Fix login token refresh bug',
        approach: 'Use axios interceptor for refresh',
        projectDir: '/proj/beta',
      }),
    );

    const plan = await buildConsolidationPlan(store);
    expect(plan.duplicateGroups.length).toBeGreaterThan(0);
    await applyConsolidation(store, plan);

    const remaining: MemoryMemo[] = [];
    for await (const memo of store.read()) {
      remaining.push(memo);
    }
    expect(remaining.length).toBe(1);
    expect(remaining[0]?.projectDir).toBe('');
  });

  it('keeps a preference group as a preference memo after merging', async () => {
    await store.append(
      makeMemo('g1', {
        userNeed: '所有会话',
        approach: '回复使用中文，结论先行，简洁直接',
        kind: 'preference',
      }),
    );
    await store.append(
      makeMemo('g2', {
        userNeed: '所有会话',
        approach: '回复用中文，结论先行，保持简洁直接',
        kind: 'preference',
      }),
    );

    const plan = await buildConsolidationPlan(store);
    expect(plan.duplicateGroups.length).toBeGreaterThan(0);
    await applyConsolidation(store, plan);

    const remaining: MemoryMemo[] = [];
    for await (const memo of store.read()) {
      remaining.push(memo);
    }
    expect(remaining.length).toBe(1);
    expect(remaining[0]?.kind).toBe('preference');
  });

  it('degrades a mixed task/preference group to a task memo', async () => {
    await store.append(
      makeMemo('x1', {
        userNeed: 'Fix login token refresh',
        approach: 'Add axios interceptor',
        kind: 'preference',
      }),
    );
    await store.append(
      makeMemo('x2', {
        userNeed: 'Fix login token refresh bug',
        approach: 'Use axios interceptor for refresh',
        kind: 'task',
      }),
    );

    const plan = await buildConsolidationPlan(store);
    expect(plan.duplicateGroups.length).toBeGreaterThan(0);
    await applyConsolidation(store, plan);

    const remaining: MemoryMemo[] = [];
    for await (const memo of store.read()) {
      remaining.push(memo);
    }
    expect(remaining.length).toBe(1);
    expect(remaining[0]?.kind).toBe('task');
  });
});

describe('resolved/stale scoping', () => {
  let tmpDir: string;
  let store: MemoryMemoStore;

  beforeEach(async () => {
    tmpDir = await mkdtemp(join(tmpdir(), 'lmcode-consolidator-scope-test-'));
    store = new MemoryMemoStore(tmpDir);
  });

  afterEach(async () => {
    await store.close();
    await removeTempDir(tmpDir);
  });

  const ageDays = (days: number): number => Date.now() - days * 24 * 60 * 60 * 1000;

  it('never treats unfinished outcomes as completed', async () => {
    await store.append(
      makeMemo('u1', {
        kind: 'pending',
        userNeed: 'alpha 待办：迁移旧照片',
        approach: '先盘点再搬',
        outcome: '未完成',
        recordedAt: ageDays(8),
      }),
    );
    await store.append(
      makeMemo('u2', {
        kind: 'pending',
        userNeed: 'beta 待办：回滚演练',
        approach: '灰度分批',
        outcome: '部分完成：回滚未验证',
        recordedAt: ageDays(8),
      }),
    );
    await store.append(
      makeMemo('u3', {
        kind: 'task',
        userNeed: 'gamma 任务：修复构建',
        approach: '升级依赖',
        outcome: '完成',
        recordedAt: ageDays(8),
      }),
    );

    const plan = await buildConsolidationPlan(store);
    expect(plan.resolved).toEqual([]);
    expect(plan.stale).toEqual([]);
  });

  it('resolves only finished pending items older than 7 days', async () => {
    await store.append(
      makeMemo('r1', {
        kind: 'pending',
        userNeed: 'delta 待办：切换默认模型',
        approach: '改 config',
        outcome: '完成：已灰度',
        recordedAt: ageDays(8),
      }),
    );
    await store.append(
      makeMemo('r2', {
        kind: 'pending',
        userNeed: 'epsilon 待办：补文档',
        approach: '写 README',
        outcome: '完成',
        recordedAt: ageDays(3),
      }),
    );

    const plan = await buildConsolidationPlan(store);
    expect(plan.resolved.map((memo) => memo.id)).toEqual(['r1']);
  });

  it('goes stale only for cold pending items', async () => {
    await store.append(
      makeMemo('s1', {
        kind: 'pending',
        userNeed: 'zeta 待办：接入支付',
        approach: '等资质',
        outcome: '未完成',
        recordedAt: ageDays(40),
      }),
    );
    await store.append(
      makeMemo('s2', {
        kind: 'task',
        userNeed: 'eta 任务：整理配色',
        approach: '记录色板',
        outcome: '进行中',
        recordedAt: ageDays(40),
      }),
    );
    await store.append(
      makeMemo('s3', {
        kind: 'preference',
        userNeed: 'theta 偏好',
        approach: '回复用中文',
        outcome: '已记录为长期偏好',
        recordedAt: ageDays(40),
      }),
    );

    const plan = await buildConsolidationPlan(store);
    expect(plan.stale.map((memo) => memo.id)).toEqual(['s1']);
    expect(plan.resolved).toEqual([]);
  });

  it('keeps the newest outcome when merging a still-open duplicate', async () => {
    await store.append(
      makeMemo('o1', {
        kind: 'pending',
        userNeed: '部署脚本修复',
        approach: 'rsync 同步',
        outcome: '完成',
        recordedAt: Date.now() - 5000,
      }),
    );
    await store.append(
      makeMemo('o2', {
        kind: 'pending',
        userNeed: '部署脚本修复',
        approach: 'rsync 同步',
        outcome: '部分完成：回滚未验证',
        recordedAt: Date.now() - 1000,
      }),
    );

    const plan = await buildConsolidationPlan(store);
    expect(plan.duplicateGroups.length).toBe(1);
    expect(plan.duplicateGroups[0]?.merged.outcome).toBe('部分完成：回滚未验证');
  });

  it('skips hallucinated or stale duplicate groups without creating phantom merged memos', async () => {
    const live = makeMemo('live-1', {
      userNeed: 'Fix login token refresh',
      approach: 'Add axios interceptor',
    });
    await store.append(live);

    const stalePlan = {
      duplicateGroups: [
        {
          memos: [
            { ...live, id: 'ghost-1' },
            { ...live, id: 'ghost-2' },
          ],
          merged: {
            userNeed: 'Phantom merge',
            approach: 'Should never be stored',
            outcome: '完成',
            whatFailed: 'none',
            whatWorked: 'none',
          },
          reason: 'hallucinated ids',
        },
      ],
      relatedGroups: [],
      resolved: [],
      stale: [],
      summary: {
        totalMemos: 2,
        duplicatesFound: 1,
        relatedGroupsFound: 0,
        resolvedFound: 0,
        staleFound: 0,
        memosAfterConsolidation: 1,
      },
    };

    const result = await applyConsolidation(store, stalePlan);
    expect(result).toEqual({ deleted: 0, created: 0, skipped: 2 });

    const remaining: MemoryMemo[] = [];
    for await (const memo of store.read()) remaining.push(memo);
    expect(remaining.map((m) => m.id)).toEqual(['live-1']);
  });

  it('clusters old duplicates without recency bias and preserves newest memo claims against self-cancellation', async () => {
    await store.append(
      makeMemo('old-1', {
        userNeed: 'Fix OAuth token refresh retry loop',
        approach: 'Add interceptor retry guard',
        whatFailed: 'infinite retry without cap',
        whatWorked: 'exponential backoff',
        recordedAt: ageDays(120),
      }),
    );
    await store.append(
      makeMemo('old-2', {
        userNeed: 'Fix OAuth token refresh retry loop bug',
        approach: 'Add interceptor retry guard with limit',
        whatFailed: 'OAuth refresh loop failed without mutex lock',
        whatWorked: 'OAuth refresh loop succeeded with mutex lock',
        recordedAt: ageDays(100),
      }),
    );

    const plan = await buildConsolidationPlan(store);
    expect(plan.duplicateGroups).toHaveLength(1);
    const merged = plan.duplicateGroups[0]!.merged;
    // Newest memo's own whatFailed/whatWorked both mention "OAuth refresh loop"
    // and "mutex lock" — neither should self-cancel the other into "none".
    expect(merged.whatFailed).toContain('OAuth refresh loop failed without mutex lock');
    expect(merged.whatWorked).toContain('OAuth refresh loop succeeded with mutex lock');
  });

  it('does not treat abandoned, unsuccessful, or 没成功 pending outcomes as resolved', async () => {
    await store.append(
      makeMemo('neg-1', {
        kind: 'pending',
        userNeed: 'alpha task migration',
        approach: 'scripted rollout',
        outcome: 'abandoned after review',
        recordedAt: ageDays(10),
      }),
    );
    await store.append(
      makeMemo('neg-2', {
        kind: 'pending',
        userNeed: 'beta cache tuning',
        approach: 'redis cluster',
        outcome: 'unsuccessful rollout',
        recordedAt: ageDays(10),
      }),
    );
    await store.append(
      makeMemo('neg-3', {
        kind: 'pending',
        userNeed: 'gamma 构建脚本',
        approach: '升级打包器',
        outcome: '没成功，等待修复',
        recordedAt: ageDays(10),
      }),
    );

    const plan = await buildConsolidationPlan(store);
    expect(plan.resolved).toEqual([]);
  });
});
