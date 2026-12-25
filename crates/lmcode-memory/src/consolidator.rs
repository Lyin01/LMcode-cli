//! Dream consolidation — near-duplicate detection and plan application.
//!
//! Mirrors `packages/memory/src/consolidator.ts`: keyword-similarity clustering
//! (threshold 0.45), merged-record synthesis with cross-time contradiction
//! resolution, resolved/stale detection, and safe application (append the
//! merged record before deleting originals).

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::error::MemoryError;
use crate::memo::{MemoKind, MemoryMemo, now_millis};
use crate::scoring::{extract_keywords, jaccard};
use crate::store::MemoStore;
use crate::tags::normalize_tags;

pub const SIMILARITY_THRESHOLD: f64 = 0.45;
pub const STALE_DAYS: i64 = 30;

/// A group of near-duplicate memos plus the merged replacement.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DuplicateGroup {
    pub memos: Vec<MemoryMemo>,
    pub merged: MergedMemo,
    #[serde(default)]
    pub reason: String,
}

/// Fields of the merged replacement record.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MergedMemo {
    pub user_need: String,
    pub approach: String,
    pub outcome: String,
    #[serde(default = "default_none")]
    pub what_failed: String,
    #[serde(default = "default_none")]
    pub what_worked: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
}

fn default_none() -> String {
    "none".to_string()
}

/// Memos sharing a topic anchor but not duplicates (informational only).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelatedGroup {
    pub topic: String,
    pub memos: Vec<MemoryMemo>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanSummary {
    pub total_memos: usize,
    pub duplicates_found: usize,
    pub related_groups_found: usize,
    pub resolved_found: usize,
    pub stale_found: usize,
    pub memos_after_consolidation: usize,
}

/// The full consolidation plan.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConsolidationPlan {
    pub duplicate_groups: Vec<DuplicateGroup>,
    /// Topic-sharing memos that are NOT duplicates; never deleted or merged.
    #[serde(default)]
    pub related_groups: Vec<RelatedGroup>,
    pub resolved: Vec<MemoryMemo>,
    pub stale: Vec<MemoryMemo>,
    #[serde(default)]
    pub summary: PlanSummary,
}

/// Outcome of applying a plan.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplyResult {
    pub deleted: usize,
    pub created: usize,
    pub skipped: usize,
}

/// Build a consolidation plan from all memos (pure logic, no LLM call).
pub fn build_consolidation_plan(memos: &[MemoryMemo]) -> ConsolidationPlan {
    let duplicate_groups = find_duplicate_groups(memos);
    let grouped: HashSet<String> = duplicate_groups
        .iter()
        .flat_map(|group| group.memos.iter().map(|memo| memo.id.clone()))
        .collect();
    let ungrouped: Vec<MemoryMemo> = memos
        .iter()
        .filter(|memo| !grouped.contains(&memo.id))
        .cloned()
        .collect();

    let resolved = find_resolved(&ungrouped);
    let stale = find_stale(&ungrouped, STALE_DAYS);
    let deduped_count: usize = duplicate_groups
        .iter()
        .map(|group| group.memos.len().saturating_sub(1))
        .sum();

    let summary = PlanSummary {
        total_memos: memos.len(),
        duplicates_found: deduped_count,
        related_groups_found: 0,
        resolved_found: resolved.len(),
        stale_found: stale.len(),
        memos_after_consolidation: memos
            .len()
            .saturating_sub(deduped_count + resolved.len() + stale.len()),
    };

    ConsolidationPlan {
        duplicate_groups,
        // Related-group (topic anchor) grouping is a later port; it is
        // informational only and never affects apply.
        related_groups: Vec::new(),
        resolved,
        stale,
        summary,
    }
}

/// Apply a consolidation plan atomically inside one SQLite transaction:
/// delete resolved/stale memos and replace each live duplicate group with its
/// merged record.
pub fn apply_consolidation(
    store: &MemoStore,
    plan: &ConsolidationPlan,
) -> Result<ApplyResult, MemoryError> {
    store.run_in_tx(|tx| {
        let mut result = ApplyResult::default();

        for memo in plan.resolved.iter().chain(plan.stale.iter()) {
            // Only prune memos that are STILL live `Pending` entries matching the
            // planned `recorded_at`, protecting permanent `Task`/`Preference`
            // knowledge against hallucinated or replayed consolidation plans.
            match crate::store::find_by_id_in_tx(tx, &memo.id)? {
                Some(live)
                    if live.kind == MemoKind::Pending
                        && live.recorded_at == memo.recorded_at
                        && crate::store::delete_in_tx(tx, &memo.id)? =>
                {
                    result.deleted += 1;
                }
                _ => {
                    result.skipped += 1;
                }
            }
        }

        for group in &plan.duplicate_groups {
            let Some(newest) = group.memos.iter().max_by_key(|memo| memo.recorded_at) else {
                continue;
            };
            // Pre-verify every source memo is still live with the same `recorded_at`
            // before inserting a replacement, so replayed/stale plans cannot create
            // phantom duplicate records.
            let mut all_live = true;
            for memo in &group.memos {
                match crate::store::find_by_id_in_tx(tx, &memo.id)? {
                    Some(live) if live.recorded_at == memo.recorded_at => {}
                    _ => {
                        all_live = false;
                        break;
                    }
                }
            }
            if !all_live {
                result.skipped += group.memos.len();
                continue;
            }
            // Inherit project scope / kind only when every original shares it.
            let first_project = &group.memos[0].project_dir;
            let shared_project = group
                .memos
                .iter()
                .all(|memo| memo.project_dir == *first_project);
            let first_kind = group.memos[0].kind;
            let shared_kind = group.memos.iter().all(|memo| memo.kind == first_kind);
            let merged_tags = group.merged.tags.clone().unwrap_or_else(|| {
                normalize_tags(
                    group
                        .memos
                        .iter()
                        .flat_map(|memo| memo.tags.clone())
                        .collect::<Vec<_>>(),
                    5,
                )
            });

            let mut merged = MemoryMemo::new(
                group.merged.user_need.clone(),
                group.merged.approach.clone(),
                group.merged.outcome.clone(),
                newest.source_session_id.clone(),
                if shared_project {
                    first_project.clone()
                } else {
                    String::new()
                },
                if shared_kind {
                    first_kind
                } else {
                    MemoKind::Task
                },
                merged_tags,
            );
            merged.source_session_title = newest.source_session_title.clone();
            merged.what_failed = group.merged.what_failed.clone();
            merged.what_worked = group.merged.what_worked.clone();
            merged.extraction_source = "compaction".to_string();

            // Append BEFORE deleting: a failed append leaves the group untouched.
            crate::store::append_in_tx(tx, &merged)?;
            result.created += 1;

            for memo in &group.memos {
                if crate::store::delete_in_tx(tx, &memo.id)? {
                    result.deleted += 1;
                } else {
                    result.skipped += 1;
                }
            }
        }

        Ok(result)
    })
}

fn memo_similarity_keywords(memo: &MemoryMemo) -> Vec<String> {
    extract_keywords(&format!("{} {}", memo.user_need, memo.approach))
}

fn find_duplicate_groups(memos: &[MemoryMemo]) -> Vec<DuplicateGroup> {
    let mut used: HashSet<String> = HashSet::new();
    let mut groups = Vec::new();
    let keyword_cache: Vec<Vec<String>> = memos.iter().map(memo_similarity_keywords).collect();

    for (index, first) in memos.iter().enumerate() {
        if used.contains(&first.id) {
            continue;
        }
        let mut cluster_indices = vec![index];
        for candidate_idx in (index + 1)..memos.len() {
            if used.contains(&memos[candidate_idx].id) {
                continue;
            }
            // Use pure keyword Jaccard (no recency/project inflation) so fresh
            // unrelated memos are never merged together and older duplicates
            // still cluster reliably.
            let is_similar = cluster_indices.iter().any(|&member_idx| {
                jaccard(&keyword_cache[member_idx], &keyword_cache[candidate_idx])
                    >= SIMILARITY_THRESHOLD
            });
            if is_similar {
                cluster_indices.push(candidate_idx);
            }
        }
        if cluster_indices.len() > 1 {
            let cluster: Vec<MemoryMemo> = cluster_indices
                .into_iter()
                .map(|i| {
                    used.insert(memos[i].id.clone());
                    memos[i].clone()
                })
                .collect();
            groups.push(build_duplicate_group(cluster));
        }
    }
    groups
}

fn build_duplicate_group(cluster: Vec<MemoryMemo>) -> DuplicateGroup {
    let mut sorted = cluster.clone();
    sorted.sort_by_key(|memo| std::cmp::Reverse(memo.recorded_at));
    let newest = sorted[0].clone();

    // Newer half by median time: keep all newer claims verbatim and only drop
    // older claims that directly contradict a newer memo.
    let mid = sorted.len().div_ceil(2);
    let (newer, older) = sorted.split_at(mid);
    let newer_failed: HashSet<String> = newer
        .iter()
        .flat_map(|memo| split_claims(&memo.what_failed))
        .collect();
    let newer_worked: HashSet<String> = newer
        .iter()
        .flat_map(|memo| split_claims(&memo.what_worked))
        .collect();

    let mut failures: Vec<String> = Vec::new();
    let mut successes: Vec<String> = Vec::new();
    for memo in newer {
        for claim in split_claims(&memo.what_failed) {
            push_unique(&mut failures, claim);
        }
        for claim in split_claims(&memo.what_worked) {
            push_unique(&mut successes, claim);
        }
    }
    for memo in older {
        for claim in split_claims(&memo.what_failed) {
            if !claims_overlap(&claim, &newer_worked) {
                push_unique(&mut failures, claim);
            }
        }
        for claim in split_claims(&memo.what_worked) {
            if !claims_overlap(&claim, &newer_failed) {
                push_unique(&mut successes, claim);
            }
        }
    }

    // Keep the newest memo's outcome verbatim: forcing "完成" whenever any
    // sibling finished would misreport an unfinished merge and, for pending
    // memos, later make find_resolved delete work that is still open.
    let best_outcome = newest.outcome.clone();

    DuplicateGroup {
        reason: format!(
            "发现 {} 条相似记录（关键词重叠 > {}%）",
            cluster.len(),
            (SIMILARITY_THRESHOLD * 100.0).round() as u64
        ),
        merged: MergedMemo {
            user_need: newest.user_need.clone(),
            approach: format!(
                "合并 {} 条相关记录。最新方案: {}",
                cluster.len(),
                newest.approach
            ),
            outcome: best_outcome,
            what_failed: if failures.is_empty() {
                "none".to_string()
            } else {
                failures.join("; ")
            },
            what_worked: if successes.is_empty() {
                "none".to_string()
            } else {
                successes.join("; ")
            },
            tags: None,
        },
        memos: cluster,
    }
}

/// Whether an outcome indicates a clean completion.
///
/// Negation markers win over positive ones: `contains("完成")` alone would
/// sweep in "部分完成" / "未完成", and deletion is irreversible. Mirrors the
/// TS `isOutcomeCompleted` rule.
fn is_completed_outcome(outcome: &str) -> bool {
    let lower = outcome.to_lowercase();
    const INCOMPLETE_MARKERS: [&str; 18] = [
        "未完成",
        "尚未完成",
        "没有完成",
        "未做完",
        "部分完成",
        "未成功",
        "失败",
        "取消",
        "blocked",
        "incomplete",
        "unfinished",
        "undone",
        "not completed",
        "not done",
        "partial",
        "failed",
        "cancelled",
        "canceled",
    ];
    if INCOMPLETE_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
    {
        return false;
    }
    lower.contains("完成")
        || lower.contains("done")
        || lower.contains("completed")
        || lower.contains("成功")
        || lower.contains("success")
}

/// How long a finished pending item stays visible before it is written off.
const RESOLVED_AFTER_DAYS: i64 = 7;

/// Pending items whose work is done and can be written off.
///
/// Deliberately scoped to `Pending`: task memos are long-term experience and
/// must survive consolidation no matter how old they are. A completed task is
/// knowledge, not a closed TODO.
fn find_resolved(memos: &[MemoryMemo]) -> Vec<MemoryMemo> {
    let cutoff = now_millis() - RESOLVED_AFTER_DAYS * 24 * 60 * 60 * 1000;
    memos
        .iter()
        .filter(|memo| {
            memo.kind == MemoKind::Pending
                && is_completed_outcome(&memo.outcome)
                && memo.recorded_at < cutoff
        })
        .cloned()
        .collect()
}

/// Pending items that have gone cold without ever being finished.
///
/// Scoped to `Pending` for the same reason as [`find_resolved`]: an old task
/// or preference memo is still reference material, not stale state.
fn find_stale(memos: &[MemoryMemo], stale_days: i64) -> Vec<MemoryMemo> {
    let cutoff = now_millis() - stale_days * 24 * 60 * 60 * 1000;
    memos
        .iter()
        .filter(|memo| {
            memo.kind == MemoKind::Pending
                && memo.recorded_at < cutoff
                && !is_completed_outcome(&memo.outcome)
                && !memo.outcome.to_lowercase().contains("blocked")
        })
        .cloned()
        .collect()
}

/// Split a whatFailed/whatWorked field into individual claims.
fn split_claims(text: &str) -> Vec<String> {
    if text.is_empty() || text == "none" || text == "无" {
        return Vec::new();
    }
    text.split([';', '；'])
        .map(str::trim)
        .filter(|claim| !claim.is_empty())
        .map(str::to_string)
        .collect()
}

/// Whether `claim` shares enough significant words with any claim in `others`
/// to constitute a real contradiction (requires >= 2 overlapping words when the
/// claim has multiple words, avoiding false positives on a single generic word).
fn claims_overlap(claim: &str, others: &HashSet<String>) -> bool {
    let claim_words = significant_words(claim);
    if claim_words.is_empty() {
        return false;
    }
    let required = claim_words.len().min(2);
    others.iter().any(|other| {
        let other_words = significant_words(other);
        let shared = claim_words
            .iter()
            .filter(|word| other_words.contains(*word))
            .count();
        shared >= required
    })
}

/// Significant words for contradiction detection: ASCII runs >= 3 chars plus
/// CJK 2-grams (mirrors the TS helper).
fn significant_words(text: &str) -> HashSet<String> {
    let lower = text.to_lowercase();
    let mut words = HashSet::new();
    let mut ascii_run = String::new();
    let mut cjk_run: Vec<char> = Vec::new();

    let flush = |words: &mut HashSet<String>, ascii_run: &mut String, cjk_run: &mut Vec<char>| {
        if ascii_run.len() >= 3 {
            words.insert(ascii_run.clone());
        }
        ascii_run.clear();
        for window in cjk_run.windows(2) {
            words.insert(format!("{}{}", window[0], window[1]));
        }
        cjk_run.clear();
    };

    for character in lower.chars() {
        if character.is_ascii_alphanumeric() {
            if !cjk_run.is_empty() {
                flush(&mut words, &mut ascii_run, &mut cjk_run);
            }
            ascii_run.push(character);
        } else if is_cjk(character) {
            if !ascii_run.is_empty() {
                flush(&mut words, &mut ascii_run, &mut cjk_run);
            }
            cjk_run.push(character);
        } else {
            flush(&mut words, &mut ascii_run, &mut cjk_run);
        }
    }
    flush(&mut words, &mut ascii_run, &mut cjk_run);
    words
}

fn is_cjk(character: char) -> bool {
    matches!(character, '\u{4E00}'..='\u{9FFF}' | '\u{3400}'..='\u{4DBF}')
}

fn push_unique(list: &mut Vec<String>, value: String) {
    if !list.contains(&value) {
        list.push(value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn memo(user_need: &str, approach: &str, outcome: &str, offset_ms: i64) -> MemoryMemo {
        let mut memo = MemoryMemo::new(
            user_need,
            approach,
            outcome,
            "s1",
            "/proj",
            MemoKind::Task,
            vec![],
        );
        memo.recorded_at = now_millis() + offset_ms;
        memo
    }

    #[test]
    fn clusters_similar_memos_and_ignores_unrelated() {
        let memos = vec![
            memo("修复 redis 连接池泄漏", "调整连接池上限", "完成", -3000),
            memo("修复 redis 连接池泄漏问题", "调整连接池配置", "完成", -2000),
            memo("重写 css 布局", "改用 flexbox", "完成", -1000),
        ];
        let groups = find_duplicate_groups(&memos);
        assert_eq!(groups.len(), 1, "only the redis pair clusters");
        assert_eq!(groups[0].memos.len(), 2);
        assert!(groups[0].reason.contains("2 条相似记录"));
    }

    #[test]
    fn merged_record_keeps_newest_outcome() {
        let memos = vec![
            memo("部署脚本修复", "旧方案：手动拷贝", "部分完成", -5000),
            memo("部署脚本修复", "新方案：rsync 同步", "完成", -1000),
        ];
        let group = build_duplicate_group(memos);
        assert_eq!(group.merged.outcome, "完成");
        assert!(group.merged.approach.contains("新方案：rsync 同步"));
        assert!(group.merged.approach.starts_with("合并 2 条相关记录"));
    }

    #[test]
    fn merged_record_does_not_upgrade_unfinished_newest_outcome() {
        let memos = vec![
            memo("部署脚本修复", "旧方案：手动拷贝", "完成", -5000),
            memo(
                "部署脚本修复",
                "新方案：rsync 同步",
                "部分完成：回滚未验证",
                -1000,
            ),
        ];
        let group = build_duplicate_group(memos);
        assert_eq!(
            group.merged.outcome, "部分完成：回滚未验证",
            "an unfinished newest outcome must not be reported as 完成"
        );
    }

    #[test]
    fn newer_claims_override_older_contradictions() {
        let mut older = memo("缓存穿透修复", "方案 A", "完成", -5000);
        older.what_failed = "布隆过滤器误判".to_string();
        let mut newer = memo("缓存穿透修复", "方案 A", "完成", -1000);
        newer.what_worked = "布隆过滤器误判已通过调参解决".to_string();
        let group = build_duplicate_group(vec![older, newer]);
        assert_eq!(
            group.merged.what_failed, "none",
            "older failure dropped when newer memo solved it"
        );
        assert!(group.merged.what_worked.contains("布隆过滤器误判"));
    }

    fn pending(need: &str, outcome: &str, age_days: i64) -> MemoryMemo {
        let mut memo = memo(need, "a", outcome, 0);
        memo.kind = MemoKind::Pending;
        memo.recorded_at = now_millis() - age_days * 24 * 60 * 60 * 1000;
        memo
    }

    fn aged_task(need: &str, outcome: &str, age_days: i64) -> MemoryMemo {
        let mut memo = memo(need, "a", outcome, 0);
        memo.recorded_at = now_millis() - age_days * 24 * 60 * 60 * 1000;
        memo
    }

    #[test]
    fn resolved_and_stale_only_touch_pending_items() {
        let mut long_preference = memo("长期偏好", "a", "已记录为长期偏好", 0);
        long_preference.kind = MemoKind::Preference;
        long_preference.recorded_at = now_millis() - 40 * 24 * 60 * 60 * 1000;

        let memos = vec![
            pending("已完成的待续事项", "完成：已交付", 8),
            pending("未完成的待续事项", "未完成", 8),
            pending("部分完成的待续事项", "部分完成", 40),
            pending("阻塞的待续事项", "blocked：等上游", 40),
            aged_task("已完成的任务知识", "完成", 40),
            aged_task("进行中的任务知识", "进行中", 40),
            long_preference,
        ];

        let resolved = find_resolved(&memos);
        assert_eq!(resolved.len(), 1, "only finished pending items resolve");
        assert_eq!(resolved[0].user_need, "已完成的待续事项");

        let stale = find_stale(&memos, STALE_DAYS);
        assert_eq!(stale.len(), 1, "only cold pending items go stale");
        assert_eq!(stale[0].user_need, "部分完成的待续事项");
    }

    #[test]
    fn finished_pending_younger_than_a_week_is_kept() {
        let memos = vec![
            pending("刚完成的待续事项", "完成", 3),
            pending("多年前的待续事项", "完成", 8),
        ];
        let resolved = find_resolved(&memos);
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].user_need, "多年前的待续事项");
    }

    #[test]
    fn plan_summary_counts_are_consistent() {
        let memos = vec![
            memo("redis 泄漏", "修连接池", "完成", -3000),
            memo("redis 泄漏问题", "修连接池配置", "完成", -2000),
            aged_task("hexo 主题配色记录", "完成", 40),
            pending("迁移旧照片", "未完成", 40),
        ];
        let plan = build_consolidation_plan(&memos);
        assert_eq!(plan.summary.total_memos, 4);
        assert_eq!(plan.summary.duplicates_found, 1);
        assert_eq!(plan.duplicate_groups.len(), 1);
        assert_eq!(
            plan.summary.resolved_found, 0,
            "completed tasks are knowledge, not closed TODOs"
        );
        assert_eq!(plan.summary.stale_found, 1);
        assert_eq!(plan.summary.memos_after_consolidation, 2);
    }

    #[test]
    fn apply_replaces_groups_and_deletes_marked_memos() {
        let dir = tempfile::tempdir().unwrap();
        let store = MemoStore::open(&dir.path().join("memos.sqlite")).unwrap();

        let a = memo("redis 泄漏", "修连接池", "完成", -3000);
        let b = memo("redis 泄漏问题", "修连接池配置", "完成", -2000);
        let old_task = aged_task("hexo 主题配色记录", "完成", 40);
        let stale_pending = pending("迁移旧照片", "未完成", 40);
        for entry in [&a, &b, &old_task, &stale_pending] {
            store.append(entry).unwrap();
        }

        let plan = build_consolidation_plan(&store.all().unwrap());
        let result = apply_consolidation(&store, &plan).unwrap();

        assert_eq!(result.created, 1);
        assert_eq!(
            result.deleted, 3,
            "2 group originals + 1 stale pending; the old task survives"
        );
        let remaining = store.all().unwrap();
        assert_eq!(remaining.len(), 2, "merged record + preserved task");
        assert!(
            remaining
                .iter()
                .any(|memo| memo.approach.contains("合并 2 条相关记录"))
        );
        assert!(
            remaining
                .iter()
                .any(|memo| memo.user_need == "hexo 主题配色记录"),
            "old task knowledge must not be pruned"
        );
        let merged = remaining
            .iter()
            .find(|memo| memo.approach.contains("合并 2 条相关记录"))
            .unwrap();
        assert_eq!(merged.extraction_source, "compaction");
        assert_eq!(merged.project_dir, "/proj", "shared project inherited");
    }

    #[test]
    fn merged_kind_stays_task_for_mixed_groups() {
        let dir = tempfile::tempdir().unwrap();
        let store = MemoStore::open(&dir.path().join("memos.sqlite")).unwrap();
        let a = memo("偏好：用 pnpm", "记录偏好", "完成", -3000);
        let mut b = memo("偏好：用 pnpm 安装", "记录偏好安装方式", "完成", -2000);
        b.kind = MemoKind::Preference;
        store.append(&a).unwrap();
        store.append(&b).unwrap();

        let plan = build_consolidation_plan(&store.all().unwrap());
        apply_consolidation(&store, &plan).unwrap();
        let remaining = store.all().unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(
            remaining[0].kind,
            MemoKind::Task,
            "mixed group falls back to task"
        );
    }

    #[test]
    fn apply_consolidation_refuses_to_delete_non_pending_or_stale_timestamp_memos() {
        let dir = tempfile::tempdir().unwrap();
        let store = MemoStore::open(&dir.path().join("memos.sqlite")).unwrap();

        let task_memo = memo("架构决策：使用 Rust", "核心记录", "完成", -1000);
        let mut pref_memo = memo("偏好：使用 pnpm", "全局偏好", "完成", -1000);
        pref_memo.kind = MemoKind::Preference;
        let mut pending_live = memo("待办：清理缓存", "待办", "待跟进", -1000);
        pending_live.kind = MemoKind::Pending;
        let mut pending_mismatch = memo("待办：版本已变", "待办", "待跟进", -500);
        pending_mismatch.kind = MemoKind::Pending;

        store.append(&task_memo).unwrap();
        store.append(&pref_memo).unwrap();
        store.append(&pending_live).unwrap();
        store.append(&pending_mismatch).unwrap();

        let mut stale_timestamp_copy = pending_mismatch.clone();
        stale_timestamp_copy.recorded_at = -9999;

        let plan = ConsolidationPlan {
            resolved: vec![task_memo.clone(), pending_live.clone()],
            stale: vec![pref_memo.clone(), stale_timestamp_copy],
            duplicate_groups: Vec::new(),
            related_groups: Vec::new(),
            summary: PlanSummary::default(),
        };

        let applied = apply_consolidation(&store, &plan).unwrap();
        assert_eq!(applied.deleted, 1, "only matching live Pending is deleted");
        assert_eq!(
            applied.skipped, 3,
            "Task, Preference, and mismatched-timestamp Pending must be skipped"
        );
        let ids: Vec<String> = store.all().unwrap().into_iter().map(|m| m.id).collect();
        assert!(ids.contains(&task_memo.id));
        assert!(ids.contains(&pref_memo.id));
        assert!(ids.contains(&pending_mismatch.id));
        assert!(!ids.contains(&pending_live.id));
    }
}
