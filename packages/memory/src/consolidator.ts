import type { MemoryMemo, MemoryMemoSummary } from './models.js';
import { createMemoryMemo, normalizeMemoKind, toSummary } from './models.js';
import type { MemoryMemoStore } from './store.js';
import { STOP_WORDS, extractKeywords } from './scoring.js';
import { normalizeTags } from './tags.js';

export interface DuplicateGroup {
  /** Memos identified as duplicates/similar. */
  memos: MemoryMemoSummary[];
  /** Suggested merged memo content. */
  merged: {
    userNeed: string;
    approach: string;
    outcome: string;
    whatFailed: string;
    whatWorked: string;
    tags?: string[];
  };
  /** Reason this group was flagged. */
  reason: string;
}

export interface RelatedGroup {
  /** Memos that share a topic anchor but are not duplicates. */
  memos: MemoryMemoSummary[];
  /** Shared anchor such as a compound identifier or CJK 2-gram. */
  topic: string;
  /** Human-readable explanation for the grouping. */
  reason: string;
}

export interface ConsolidationPlan {
  duplicateGroups: DuplicateGroup[];
  /** Memos that share a topic but are distinct enough to keep separate. */
  relatedGroups: RelatedGroup[];
  /** Memos that appear to be resolved (outcome indicates completion). */
  resolved: MemoryMemoSummary[];
  /** Memos that appear stale (no updates > 30 days). */
  stale: MemoryMemoSummary[];
  summary: {
    totalMemos: number;
    duplicatesFound: number;
    relatedGroupsFound: number;
    resolvedFound: number;
    staleFound: number;
    memosAfterConsolidation: number;
  };
}

const SIMILARITY_THRESHOLD = 0.45;
const STALE_DAYS = 30;

/**
 * Analyze all memos and produce a consolidation plan.
 *
 * Pure logic — no LLM call. Uses keyword similarity to find near-duplicate
 * memos, flags resolved/stale entries.
 */
export async function buildConsolidationPlan(
  store: MemoryMemoStore,
  options?: { projectDir?: string },
): Promise<ConsolidationPlan> {
  const allMemos: MemoryMemo[] = [];
  for await (const memo of store.read(options)) {
    allMemos.push(memo);
  }

  const summaries = allMemos.map(toSummary);
  const duplicateGroups = findDuplicateGroups(summaries);
  const relatedGroups = findRelatedGroups(summaries, duplicateGroups);
  // A memo in a duplicate group is already handled by that group's merge —
  // counting it again as resolved/stale would double-delete and could push
  // memosAfterConsolidation negative.
  const groupedIds = new Set(
    duplicateGroups.flatMap((group) => group.memos.map((memo) => memo.id)),
  );
  const ungrouped = summaries.filter((memo) => !groupedIds.has(memo.id));
  const resolved = findResolved(ungrouped);
  const stale = findStale(ungrouped, STALE_DAYS);

  const dedupedCount = duplicateGroups.reduce((acc, g) => acc + g.memos.length - 1, 0);

  return {
    duplicateGroups,
    relatedGroups,
    resolved,
    stale,
    summary: {
      totalMemos: allMemos.length,
      duplicatesFound: dedupedCount,
      relatedGroupsFound: relatedGroups.length,
      resolvedFound: resolved.length,
      staleFound: stale.length,
      memosAfterConsolidation:
        allMemos.length - dedupedCount - resolved.length - stale.length,
    },
  };
}

/**
 * Apply a consolidation plan: delete duplicates, resolved, and stale memos,
 * appending merged replacements for duplicates.
 */
export async function applyConsolidation(
  store: MemoryMemoStore,
  plan: ConsolidationPlan,
): Promise<{ deleted: number; created: number; skipped: number }> {
  let deleted = 0;
  let created = 0;
  let skipped = 0;

  // Delete resolved memos
  for (const memo of plan.resolved) {
    if (await deleteVerified(store, memo)) deleted++;
    else skipped++;
  }

  // Delete stale memos (just remove, they're outdated)
  for (const memo of plan.stale) {
    if (await deleteVerified(store, memo)) deleted++;
    else skipped++;
  }

  // Handle duplicates: verify live originals BEFORE appending merged memo so
  // hallucinated or stale plan groups never create phantom merged records.
  for (const group of plan.duplicateGroups) {
    const verifiedOriginals: MemoryMemo[] = [];
    for (const memo of group.memos) {
      const existing = await store.get(memo.id);
      if (existing !== undefined && existing.recordedAt === memo.recordedAt) {
        verifiedOriginals.push(existing);
      }
    }
    const minRequired = Math.min(2, group.memos.length);
    if (verifiedOriginals.length === 0 || verifiedOriginals.length < minRequired) {
      skipped += group.memos.length;
      continue;
    }

    const newest = verifiedOriginals.reduce((a, b) =>
      a.recordedAt > b.recordedAt ? a : b,
    );
    const mergedTags = normalizeTags(
      verifiedOriginals.flatMap((m) => m.tags ?? []),
    );
    // Inherit the project scope only when every live original shares it — a
    // mixed group stays global rather than being misfiled into one project.
    const firstProjectDir = verifiedOriginals[0]?.projectDir ?? '';
    const sharedProjectDir = verifiedOriginals.every(
      (memo) => memo.projectDir === firstProjectDir,
    )
      ? firstProjectDir
      : '';
    // Same inheritance rule for the memo kind: a group that mixes task
    // experience with user preferences stays a task memo.
    const firstKind = normalizeMemoKind(verifiedOriginals[0]?.kind);
    const sharedKind = verifiedOriginals.every(
      (memo) => normalizeMemoKind(memo.kind) === firstKind,
    )
      ? firstKind
      : 'task';
    const merged = createMemoryMemo({
      sourceSessionId: newest.sourceSessionId,
      sourceSessionTitle: newest.sourceSessionTitle,
      userNeed: group.merged.userNeed,
      approach: group.merged.approach,
      outcome: group.merged.outcome,
      whatFailed: group.merged.whatFailed,
      whatWorked: group.merged.whatWorked,
      projectDir: sharedProjectDir,
      tags: group.merged.tags ?? mergedTags,
      kind: sharedKind,
      extractionSource: 'compaction', // merged memos are post-hoc
    });

    // Append the merged record BEFORE deleting originals: if this append
    // fails, the group is left untouched instead of losing the originals.
    await store.append(merged);
    created++;

    // Count originals that were already missing/modified as skipped, and delete
    // each verified original.
    skipped += group.memos.length - verifiedOriginals.length;
    for (const memo of verifiedOriginals) {
      if (await deleteVerified(store, memo)) deleted++;
      else skipped++;
    }
  }

  return { deleted, created, skipped };
}

/**
 * Delete only when the plan entry still matches the stored memo. The plan
 * round-trips through the LLM, so an id may be hallucinated, stale, or point
 * at a memo that changed since the plan was shown to the user. `delete()`
 * returns true for missing ids by design, so without this check phantom ids
 * would silently inflate the deleted count.
 */
async function deleteVerified(
  store: MemoryMemoStore,
  memo: MemoryMemoSummary,
): Promise<boolean> {
  const existing = await store.get(memo.id);
  if (existing === undefined || existing.recordedAt !== memo.recordedAt) return false;
  return store.delete(memo.id);
}

function jaccardSimilarity(a: ReadonlySet<string>, b: ReadonlySet<string>): number {
  if (a.size === 0 || b.size === 0) return 0;
  let intersection = 0;
  const [smaller, larger] = a.size <= b.size ? [a, b] : [b, a];
  for (const token of smaller) {
    if (larger.has(token)) intersection++;
  }
  const union = a.size + b.size - intersection;
  return union === 0 ? 0 : intersection / union;
}

function findDuplicateGroups(memos: MemoryMemoSummary[]): DuplicateGroup[] {
  const groups: DuplicateGroup[] = [];
  const used = new Set<string>();
  const keywordSets = new Map<string, ReadonlySet<string>>();
  for (const memo of memos) {
    keywordSets.set(memo.id, new Set(extractKeywords(`${memo.userNeed} ${memo.approach}`)));
  }

  for (let i = 0; i < memos.length; i++) {
    const first = memos[i];
    if (!first || used.has(first.id)) continue;

    const cluster: MemoryMemoSummary[] = [first];

    for (let j = i + 1; j < memos.length; j++) {
      const candidate = memos[j];
      if (!candidate || used.has(candidate.id)) continue;
      const candidateKeywords = keywordSets.get(candidate.id);
      if (!candidateKeywords || candidateKeywords.size === 0) continue;

      // Pure symmetric Jaccard similarity (zero recency bias so fresh unrelated
      // memos are not falsely merged and old duplicates are not missed).
      const isSimilar = cluster.some((m) => {
        const memberKeywords = keywordSets.get(m.id);
        return (
          memberKeywords !== undefined &&
          jaccardSimilarity(candidateKeywords, memberKeywords) >= SIMILARITY_THRESHOLD
        );
      });

      if (isSimilar) {
        cluster.push(candidate);
      }
    }

    if (cluster.length > 1) {
      for (const m of cluster) used.add(m.id);
      groups.push(buildDuplicateGroup(cluster));
    }
  }

  return groups;
}

/**
 * Split a whatFailed / whatWorked field into individual claims.
 * Handles both `;` and `；` separators.
 */
function splitClaims(text: string): string[] {
  if (!text || text === 'none' || text === '无') return [];
  return text
    .split(/[;；]/)
    .map((s) => s.trim())
    .filter((s) => s.length > 0);
}

/**
 * Extract significant words for contradiction detection:
 * ASCII words >= 3 chars + CJK 2-grams.
 */
function extractSignificantWords(text: string): string[] {
  const words: string[] = [];
  const lower = text.toLowerCase();
  for (const m of lower.matchAll(/[a-z0-9]+/g)) {
    if (m[0].length >= 3) words.push(m[0]);
  }
  for (const m of lower.matchAll(/[一-鿿]+/g)) {
    const run = m[0];
    for (let i = 0; i < run.length - 1; i++) {
      words.push(run.slice(i, i + 2));
    }
  }
  return words;
}

/**
 * Check whether `claim` overlaps with any claim in `against`.
 * 2+ shared significant words = overlap; 1 word is enough for single-word claims.
 */
function claimsOverlap(claim: string, against: Set<string>): boolean {
  const words = extractSignificantWords(claim);
  if (words.length === 0) return false;
  for (const other of against) {
    const otherLower = other.toLowerCase();
    const matched = words.filter((w) => otherLower.includes(w)).length;
    if (matched >= 2 || (matched >= 1 && words.length === 1)) return true;
  }
  return false;
}

function buildDuplicateGroup(cluster: MemoryMemoSummary[]): DuplicateGroup {
  const sorted = [...cluster].toSorted((a, b) => b.recordedAt - a.recordedAt);
  const newest = sorted[0]!;

  // Split into newer/older halves by median time. Newer memos keep their own
  // claims intact (avoiding self-cancellation when the same memo mentions both
  // what failed and what worked); older claims are pruned when contradicted by
  // the newer half.
  const mid = Math.ceil(sorted.length / 2);
  const newer = sorted.slice(0, mid);
  const older = sorted.slice(mid);
  const newerFailedClaims = new Set(newer.flatMap((m) => splitClaims(m.whatFailed)));
  const newerWorkedClaims = new Set(newer.flatMap((m) => splitClaims(m.whatWorked)));

  const failures = new Set<string>();
  const successes = new Set<string>();

  for (const memo of newer) {
    for (const claim of splitClaims(memo.whatFailed)) failures.add(claim);
    for (const claim of splitClaims(memo.whatWorked)) successes.add(claim);
  }

  for (const memo of older) {
    for (const claim of splitClaims(memo.whatFailed)) {
      // Drop if a newer memo says this problem was solved
      if (!claimsOverlap(claim, newerWorkedClaims)) {
        failures.add(claim);
      }
    }
    for (const claim of splitClaims(memo.whatWorked)) {
      // Drop if a newer memo says this approach failed
      if (!claimsOverlap(claim, newerFailedClaims)) {
        successes.add(claim);
      }
    }
  }

  // Keep the newest memo's outcome verbatim. Forcing "完成" whenever any
  // sibling finished would misreport an unfinished merge (e.g. newest says
  // "部分完成：xx 未做") and, for pending memos, later make findResolved
  // delete work that is still open.
  const bestOutcome = newest.outcome;

  return {
    memos: cluster,
    merged: {
      userNeed: newest.userNeed,
      approach: `合并 ${cluster.length} 条相关记录。最新方案: ${newest.approach}`,
      outcome: bestOutcome,
      whatFailed: failures.size > 0 ? [...failures].join('; ') : 'none',
      whatWorked: successes.size > 0 ? [...successes].join('; ') : 'none',
    },
    reason: `发现 ${cluster.length} 条相似记录（关键词重叠 > ${Math.round(SIMILARITY_THRESHOLD * 100)}%）`,
  };
}

/**
 * Extract topic anchors from memo text.
 *
 * Compound identifiers like `sample-project` are strong signals and kept whole.
 * ASCII words >= 3 chars are kept when not stopwords. CJK runs are tokenized
 * into 2-grams so that pure-Chinese themes like "用户认证" can still form
 * groups without relying on noisy single-character Jaccard overlap.
 */
function extractTopicAnchors(text: string): string[] {
  const lower = text.toLowerCase();
  const anchors = new Set<string>();

  // Compound identifiers containing - or _
  for (const match of lower.matchAll(/[a-z0-9]+[-_][a-z0-9]+(?:[-_][a-z0-9]+)*/g)) {
    const token = match[0];
    if (token.length >= 5) {
      anchors.add(token);
    }
  }

  // Plain ASCII/alphanumeric runs
  for (const match of lower.matchAll(/[a-z0-9]+/g)) {
    const token = match[0];
    if (token.length >= 3 && !STOP_WORDS.has(token)) {
      anchors.add(token);
    }
  }

  // CJK 2-grams
  for (const match of lower.matchAll(/[一-鿿㐀-䶿]+/g)) {
    const run = match[0];
    for (let i = 0; i < run.length - 1; i++) {
      anchors.add(run.slice(i, i + 2));
    }
  }

  return [...anchors];
}

function findRelatedGroups(
  memos: MemoryMemoSummary[],
  duplicateGroups: DuplicateGroup[],
): RelatedGroup[] {
  const used = new Set<string>();
  for (const group of duplicateGroups) {
    for (const memo of group.memos) {
      used.add(memo.id);
    }
  }

  const available = memos.filter((m) => !used.has(m.id));
  const anchorIndex = new Map<string, MemoryMemoSummary[]>();

  for (const memo of available) {
    const text = `${memo.userNeed} ${memo.approach} ${memo.whatFailed} ${memo.whatWorked}`;
    const anchors = extractTopicAnchors(text);
    for (const anchor of anchors) {
      const list = anchorIndex.get(anchor) ?? [];
      if (!list.some((m) => m.id === memo.id)) {
        list.push(memo);
      }
      anchorIndex.set(anchor, list);
    }
  }

  const groups: RelatedGroup[] = [];
  const assigned = new Set<string>();

  // Strongest groups (anchors appearing in the most memos) come first.
  const sortedAnchors = [...anchorIndex.entries()]
    .filter(([, list]) => list.length >= 2)
    .toSorted((a, b) => b[1].length - a[1].length);

  for (const [anchor, candidates] of sortedAnchors) {
    const groupMemos = candidates.filter((m) => !assigned.has(m.id));
    if (groupMemos.length >= 2) {
      groups.push({
        memos: groupMemos,
        topic: anchor,
        reason: `发现 ${groupMemos.length} 条围绕 ${anchor} 的记录`,
      });
      for (const m of groupMemos) {
        assigned.add(m.id);
      }
    }
  }

  return groups;
}

/**
 * Markers that mean the outcome is *not* a clean completion.
 *
 * Checked before the positive markers because a plain substring match would
 * treat "未完成" / "部分完成" as completed ("完成" is contained in both) and
 * silently delete live pending items. Deletion is irreversible, so negation
 * wins over any positive marker.
 */
const INCOMPLETE_OUTCOME_MARKERS = [
  '未完成',
  '尚未完成',
  '没有完成',
  '未做完',
  '部分完成',
  '未成功',
  '没成功',
  '失败',
  '取消',
  'blocked',
  'incomplete',
  'unfinished',
  'undone',
  'not completed',
  'not done',
  'partial',
  'failed',
  'abandoned',
  'unsuccessful',
  'cancelled',
  'canceled',
];

function isOutcomeCompleted(outcome: string): boolean {
  const lower = outcome.toLowerCase();
  if (INCOMPLETE_OUTCOME_MARKERS.some((marker) => lower.includes(marker))) {
    return false;
  }
  return (
    lower.includes('完成') ||
    lower.includes('成功') ||
    /\bdone\b/.test(lower) ||
    /\bcompleted\b/.test(lower) ||
    /\bsuccess(?:ful)?\b/.test(lower)
  );
}

/**
 * Pending items whose work is done and can be written off.
 *
 * Deliberately scoped to `pending`: task memos are long-term experience and
 * must survive consolidation no matter how old they are. A completed task is
 * knowledge, not a closed TODO.
 */
function findResolved(memos: MemoryMemoSummary[]): MemoryMemoSummary[] {
  return memos.filter(
    (m) =>
      normalizeMemoKind(m.kind) === 'pending' &&
      isOutcomeCompleted(m.outcome) &&
      // Only flag memos older than 7 days as "resolved"
      (Date.now() - m.recordedAt) > 7 * 24 * 60 * 60 * 1000,
  );
}

/**
 * Pending items that have gone cold without ever being finished.
 *
 * Scoped to `pending` for the same reason as {@link findResolved}: an old task
 * or preference memo is still reference material, not stale state.
 */
function findStale(
  memos: MemoryMemoSummary[],
  staleDays: number,
): MemoryMemoSummary[] {
  const threshold = Date.now() - staleDays * 24 * 60 * 60 * 1000;
  return memos.filter(
    (m) =>
      normalizeMemoKind(m.kind) === 'pending' &&
      m.recordedAt < threshold &&
      !isOutcomeCompleted(m.outcome) &&
      !m.outcome.toLowerCase().includes('blocked'),
  );
}
