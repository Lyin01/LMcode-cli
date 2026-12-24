//! Complete Git Review and Worktree management backend in pure Rust.
//!
//! Mirrors `apps/lmcode-desktop/src/main/git-review.ts` and `git-worktree.ts`:
//! repository snapshot, staged/unstaged/untracked unified diffs, per-hunk
//! stage/unstage/discard via `git apply`, commit, and worktree CRUD.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use tokio::io::AsyncWriteExt;

const UNTRACKED_PREVIEW_MAX_BYTES: u64 = 4 * 1024 * 1024;
const UNTRACKED_PREVIEW_MAX_LINES: usize = 3_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitChangeKind {
    Modified,
    Added,
    Deleted,
    Renamed,
    Copied,
    Untracked,
    Unmerged,
}

impl GitChangeKind {
    pub fn short_label(self) -> &'static str {
        match self {
            Self::Modified => "M",
            Self::Added => "A",
            Self::Deleted => "D",
            Self::Renamed => "R",
            Self::Copied => "C",
            Self::Untracked => "?",
            Self::Unmerged => "U",
        }
    }
}

#[derive(Debug, Clone)]
pub struct GitFileChange {
    pub path: String,
    pub original_path: Option<String>,
    pub kind: GitChangeKind,
    pub staged: bool,
    pub unstaged: bool,
}

#[derive(Debug, Clone, Default)]
pub struct GitRepoSnapshot {
    pub is_repo: bool,
    pub root: Option<PathBuf>,
    pub branch: Option<String>,
    pub detached: bool,
    pub ahead: u32,
    pub behind: u32,
    pub changes: Vec<GitFileChange>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffSectionKind {
    Staged,
    Unstaged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HunkAction {
    Stage,
    Unstage,
    Discard,
}

#[derive(Debug, Clone)]
pub struct DiffHunk {
    pub header: String,
    pub lines: Vec<String>,
    /// Complete apply-ready unified patch for this single hunk (preserving CRLF).
    pub patch: String,
}

#[derive(Debug, Clone, Default)]
pub struct GitFileDiff {
    pub path: String,
    pub staged_hunks: Vec<DiffHunk>,
    pub unstaged_hunks: Vec<DiffHunk>,
    pub raw_preview: String,
    pub is_untracked: bool,
    pub is_binary: bool,
}

#[derive(Debug, Clone)]
pub struct WorktreeEntry {
    pub path: String,
    pub head: String,
    pub branch: Option<String>,
    pub bare: bool,
}

fn hide_console(cmd: &mut tokio::process::Command) {
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}

async fn run_git(
    work_dir: &Path,
    args: &[&str],
    stdin_data: Option<&str>,
) -> Result<(bool, String, String), String> {
    let mut cmd = tokio::process::Command::new("git");
    hide_console(&mut cmd);
    cmd.args(["-c", "core.quotepath=false"])
        .args(args)
        .current_dir(work_dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if stdin_data.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }

    let mut child = cmd
        .spawn()
        .map_err(|err| format!("无法启动 git（请确认系统已安装 Git）: {err}"))?;
    if let Some(input) = stdin_data
        && let Some(mut stdin) = child.stdin.take()
    {
        let _ = stdin.write_all(input.as_bytes()).await;
        let _ = stdin.shutdown().await;
    }
    let output = child
        .wait_with_output()
        .await
        .map_err(|err| format!("git 执行失败: {err}"))?;
    Ok((
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    ))
}

pub async fn inspect_repo(work_dir: &Path) -> GitRepoSnapshot {
    let Ok((ok, stdout, stderr)) = run_git(work_dir, &["rev-parse", "--show-toplevel"], None).await
    else {
        return GitRepoSnapshot {
            error: Some("系统中未找到 Git".to_string()),
            ..Default::default()
        };
    };
    if !ok {
        return GitRepoSnapshot {
            is_repo: false,
            error: Some(
                if stderr.to_ascii_lowercase().contains("not a git repository") {
                    "当前目录不是 Git 仓库".to_string()
                } else {
                    stderr
                        .lines()
                        .next()
                        .unwrap_or("Git 状态读取失败")
                        .to_string()
                },
            ),
            ..Default::default()
        };
    }
    let root = PathBuf::from(stdout.trim());

    let (branch, detached) =
        match run_git(&root, &["symbolic-ref", "--quiet", "--short", "HEAD"], None).await {
            Ok((true, out, _)) if !out.trim().is_empty() => (Some(out.trim().to_string()), false),
            _ => {
                let short = run_git(&root, &["rev-parse", "--short", "HEAD"], None)
                    .await
                    .ok()
                    .filter(|(ok, _, _)| *ok)
                    .map(|(_, out, _)| out.trim().to_string());
                (short, true)
            }
        };

    let (ahead, behind) = match run_git(
        &root,
        &["rev-list", "--left-right", "--count", "HEAD...@{upstream}"],
        None,
    )
    .await
    {
        Ok((true, out, _)) => {
            let mut parts = out.split_whitespace();
            let a = parts
                .next()
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(0);
            let b = parts
                .next()
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(0);
            (a, b)
        }
        _ => (0, 0),
    };

    let changes = match run_git(&root, &["status", "--porcelain=v1", "-z", "-uall"], None).await {
        Ok((true, out, _)) => parse_porcelain_z(&out),
        _ => Vec::new(),
    };

    GitRepoSnapshot {
        is_repo: true,
        root: Some(root),
        branch,
        detached,
        ahead,
        behind,
        changes,
        error: None,
    }
}

pub fn parse_porcelain_z(output: &str) -> Vec<GitFileChange> {
    let records: Vec<&str> = output.split('\0').collect();
    let mut changes = Vec::new();
    let mut idx = 0;
    while idx < records.len() {
        let rec = records[idx];
        idx += 1;
        if rec.len() < 4 {
            continue;
        }
        let bytes = rec.as_bytes();
        let x = bytes[0] as char;
        let y = bytes[1] as char;
        if x == '!' && y == '!' {
            continue;
        }
        let path = rec[3..].to_string();
        let is_rename = matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C');
        let original_path = if is_rename && idx < records.len() {
            let orig = records[idx];
            idx += 1;
            if orig.is_empty() {
                None
            } else {
                Some(orig.to_string())
            }
        } else {
            None
        };
        let kind = match (x, y) {
            ('?', '?') => GitChangeKind::Untracked,
            ('U', _) | (_, 'U') | ('A', 'A') | ('D', 'D') => GitChangeKind::Unmerged,
            ('R', _) | (_, 'R') => GitChangeKind::Renamed,
            ('C', _) | (_, 'C') => GitChangeKind::Copied,
            ('D', _) | (_, 'D') => GitChangeKind::Deleted,
            ('A', _) | (_, 'A') => GitChangeKind::Added,
            _ => GitChangeKind::Modified,
        };
        changes.push(GitFileChange {
            path,
            original_path,
            kind,
            staged: x != ' ' && x != '?',
            unstaged: y != ' ',
        });
    }
    changes
}

fn diff_header_is_binary(diff_text: &str) -> bool {
    for line in diff_text.lines() {
        if line.starts_with("@@ ") {
            break;
        }
        if line.starts_with("Binary files ") || line == "GIT binary patch" {
            return true;
        }
    }
    false
}

pub async fn inspect_file_diff(
    work_dir: &Path,
    rel_path: &str,
    is_untracked: bool,
) -> Result<GitFileDiff, String> {
    let mut diff = GitFileDiff {
        path: rel_path.to_string(),
        is_untracked,
        ..Default::default()
    };

    if is_untracked {
        let full = work_dir.join(rel_path);
        let meta = std::fs::metadata(&full).map_err(|err| format!("无法读取未跟踪文件: {err}"))?;
        if meta.len() > UNTRACKED_PREVIEW_MAX_BYTES {
            diff.raw_preview = format!("文件过大（{} bytes），已跳过预览。", meta.len());
            return Ok(diff);
        }
        let bytes = std::fs::read(&full).map_err(|err| format!("读取失败: {err}"))?;
        if bytes.iter().take(4096).any(|&b| b == 0) {
            diff.is_binary = true;
            diff.raw_preview = "二进制文件".to_string();
            return Ok(diff);
        }
        let content = String::from_utf8_lossy(&bytes);
        let lines: Vec<String> = content
            .lines()
            .take(UNTRACKED_PREVIEW_MAX_LINES)
            .map(|line| format!("+{line}"))
            .collect();
        diff.raw_preview = lines.join("\n");
        return Ok(diff);
    }

    let (_, staged_out, _) = run_git(
        work_dir,
        &[
            "diff",
            "--cached",
            "--no-ext-diff",
            "--no-color",
            "--unified=3",
            "--",
            rel_path,
        ],
        None,
    )
    .await?;
    let (_, unstaged_out, _) = run_git(
        work_dir,
        &[
            "diff",
            "--no-ext-diff",
            "--no-color",
            "--unified=3",
            "--",
            rel_path,
        ],
        None,
    )
    .await?;

    if diff_header_is_binary(&staged_out) || diff_header_is_binary(&unstaged_out) {
        diff.is_binary = true;
    }
    diff.staged_hunks = parse_unified_hunks(&staged_out);
    diff.unstaged_hunks = parse_unified_hunks(&unstaged_out);
    let mut raw = String::new();
    if !staged_out.trim().is_empty() {
        raw.push_str("# ── Staged ──\n");
        raw.push_str(&staged_out);
    }
    if !unstaged_out.trim().is_empty() {
        if !raw.is_empty() {
            raw.push('\n');
        }
        raw.push_str("# ── Unstaged ──\n");
        raw.push_str(&unstaged_out);
    }
    diff.raw_preview = raw;
    Ok(diff)
}

/// Split a unified diff into independently apply-ready hunks while preserving
/// exact `\r` bytes on CRLF files so `git apply` works reliably on Windows.
pub fn parse_unified_hunks(diff_text: &str) -> Vec<DiffHunk> {
    let mut file_header_lines: Vec<&str> = Vec::new();
    let mut hunks: Vec<DiffHunk> = Vec::new();
    let mut current_header: Option<String> = None;
    let mut current_raw_lines: Vec<&str> = Vec::new();

    for raw_line in diff_text.split_inclusive('\n') {
        let without_lf = raw_line.strip_suffix('\n').unwrap_or(raw_line);
        if without_lf.starts_with("@@ ") {
            if let Some(prev_header) = current_header.take() {
                hunks.push(build_hunk(
                    &file_header_lines,
                    prev_header,
                    std::mem::take(&mut current_raw_lines),
                ));
            }
            current_header = Some(
                without_lf
                    .strip_suffix('\r')
                    .unwrap_or(without_lf)
                    .to_string(),
            );
        } else if current_header.is_some() {
            current_raw_lines.push(without_lf);
        } else {
            file_header_lines.push(without_lf);
        }
    }
    if let Some(prev_header) = current_header {
        hunks.push(build_hunk(
            &file_header_lines,
            prev_header,
            current_raw_lines,
        ));
    }
    hunks
}

fn build_hunk(file_headers: &[&str], header: String, raw_lines: Vec<&str>) -> DiffHunk {
    let mut patch = String::new();
    for h in file_headers {
        patch.push_str(h);
        patch.push('\n');
    }
    patch.push_str(&header);
    patch.push('\n');
    let mut display_lines = Vec::with_capacity(raw_lines.len());
    for l in &raw_lines {
        patch.push_str(l);
        patch.push('\n');
        display_lines.push(l.strip_suffix('\r').unwrap_or(l).to_string());
    }
    DiffHunk {
        header,
        lines: display_lines,
        patch,
    }
}

pub async fn set_file_staged(
    work_dir: &Path,
    path: &str,
    original_path: Option<&str>,
    staged: bool,
) -> Result<(), String> {
    if staged {
        let mut args = vec!["add", "--", path];
        if let Some(orig) = original_path {
            args.push(orig);
        }
        let (ok, _, stderr) = run_git(work_dir, &args, None).await?;
        if !ok {
            return Err(stderr.trim().to_string());
        }
        return Ok(());
    }

    let mut args = vec!["reset", "HEAD", "--", path];
    if let Some(orig) = original_path {
        args.push(orig);
    }
    let (ok, _, stderr) = run_git(work_dir, &args, None).await?;
    if ok {
        return Ok(());
    }
    // Unborn HEAD (brand-new repo with zero commits): fall back to `git rm --cached`.
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("head") || lower.contains("unborn") || lower.contains("ambiguous") {
        let mut rm_args = vec!["rm", "--cached", "--", path];
        if let Some(orig) = original_path {
            rm_args.push(orig);
        }
        let (ok2, _, stderr2) = run_git(work_dir, &rm_args, None).await?;
        if ok2 {
            return Ok(());
        }
        return Err(stderr2.trim().to_string());
    }
    Err(stderr.trim().to_string())
}

pub async fn set_all_staged(work_dir: &Path, staged: bool) -> Result<(), String> {
    if staged {
        let (ok, _, stderr) = run_git(work_dir, &["add", "-A"], None).await?;
        if !ok {
            return Err(stderr.trim().to_string());
        }
        return Ok(());
    }
    let (ok, _, stderr) = run_git(work_dir, &["reset", "HEAD"], None).await?;
    if ok {
        return Ok(());
    }
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("head") || lower.contains("unborn") || lower.contains("ambiguous") {
        let (ok2, _, stderr2) = run_git(work_dir, &["rm", "--cached", "-r", "."], None).await?;
        if ok2 {
            return Ok(());
        }
        return Err(stderr2.trim().to_string());
    }
    Err(stderr.trim().to_string())
}

pub async fn apply_hunk_action(
    work_dir: &Path,
    section: DiffSectionKind,
    hunk_patch: &str,
    action: HunkAction,
) -> Result<(), String> {
    let args: Vec<&str> = match (section, action) {
        (DiffSectionKind::Unstaged, HunkAction::Stage) => {
            vec!["apply", "--cached", "--recount", "--whitespace=nowarn", "-"]
        }
        (DiffSectionKind::Staged, HunkAction::Unstage) => {
            vec![
                "apply",
                "--cached",
                "--reverse",
                "--recount",
                "--whitespace=nowarn",
                "-",
            ]
        }
        (DiffSectionKind::Unstaged, HunkAction::Discard) => {
            vec![
                "apply",
                "--reverse",
                "--recount",
                "--whitespace=nowarn",
                "-",
            ]
        }
        _ => return Err("当前分组不支持此 Hunk 操作".to_string()),
    };
    let (ok, _, stderr) = run_git(work_dir, &args, Some(hunk_patch)).await?;
    if !ok {
        return Err(stderr.trim().to_string());
    }
    Ok(())
}

pub async fn discard_file(
    work_dir: &Path,
    path: &str,
    original_path: Option<&str>,
    is_untracked: bool,
) -> Result<(), String> {
    if is_untracked {
        let target = work_dir.join(path);
        let Ok(meta) = std::fs::symlink_metadata(&target) else {
            return Ok(());
        };
        if meta.file_type().is_symlink() || meta.is_file() {
            std::fs::remove_file(&target).map_err(|err| format!("删除文件失败: {err}"))?;
        } else if meta.is_dir() {
            std::fs::remove_dir_all(&target).map_err(|err| format!("删除目录失败: {err}"))?;
        }
        return Ok(());
    }
    // Staged rename/copy: `git checkout HEAD -- path` cannot succeed (the new
    // path is absent from HEAD) and `git checkout -- path` exits 0 without
    // undoing the rename, so handle it explicitly instead of reporting a
    // no-op as success.
    if let Some(orig) = original_path.filter(|orig| !orig.is_empty() && *orig != path) {
        let (ok, _, stderr) = run_git(work_dir, &["reset", "HEAD", "--", path, orig], None).await?;
        if !ok {
            return Err(stderr.trim().to_string());
        }
        let (ok_head, _, stderr_head) =
            run_git(work_dir, &["checkout", "HEAD", "--", orig], None).await?;
        if !ok_head {
            return Err(stderr_head.trim().to_string());
        }
        // After the unstage the new path is an untracked leftover copy.
        let target = work_dir.join(path);
        if target.is_file() {
            std::fs::remove_file(&target)
                .map_err(|err| format!("删除重命名目标 {path} 失败: {err}"))?;
        }
        return Ok(());
    }
    // Try restoring both index & worktree from HEAD first (covers staged modifications too).
    let (ok, _, _) = run_git(work_dir, &["checkout", "HEAD", "--", path], None).await?;
    if ok {
        return Ok(());
    }
    let (ok2, _, stderr) = run_git(work_dir, &["checkout", "--", path], None).await?;
    if ok2 {
        return Ok(());
    }
    // Staged new file (`A `): absent from HEAD, so remove from both index and worktree.
    let (ok3, _, _) = run_git(work_dir, &["rm", "-f", "--", path], None).await?;
    if ok3 {
        return Ok(());
    }
    // Fallback for unborn HEAD: unstage and remove from disk.
    let (ok4, _, _) = run_git(work_dir, &["reset", "HEAD", "--", path], None).await?;
    let target = work_dir.join(path);
    if ok4 && (!target.exists() || std::fs::remove_file(&target).is_ok()) {
        return Ok(());
    }
    Err(stderr.trim().to_string())
}

pub async fn commit_changes(work_dir: &Path, message: &str) -> Result<String, String> {
    let trimmed = message.trim();
    if trimmed.is_empty() {
        return Err("提交信息不能为空".to_string());
    }
    let (ok, stdout, stderr) = run_git(work_dir, &["commit", "-m", trimmed], None).await?;
    if !ok {
        return Err(stderr.trim().to_string());
    }
    Ok(stdout.lines().next().unwrap_or("已提交").to_string())
}

pub async fn list_worktrees(work_dir: &Path) -> Result<Vec<WorktreeEntry>, String> {
    let (ok, stdout, stderr) =
        run_git(work_dir, &["worktree", "list", "--porcelain"], None).await?;
    if !ok {
        return Err(stderr.trim().to_string());
    }
    Ok(parse_worktree_porcelain(&stdout))
}

pub fn parse_worktree_porcelain(output: &str) -> Vec<WorktreeEntry> {
    let mut entries = Vec::new();
    let mut current: Option<WorktreeEntry> = None;
    for line in output.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            if let Some(prev) = current.take() {
                entries.push(prev);
            }
            current = Some(WorktreeEntry {
                path: path.to_string(),
                head: String::new(),
                branch: None,
                bare: false,
            });
        } else if let Some(entry) = current.as_mut() {
            if let Some(head) = line.strip_prefix("HEAD ") {
                entry.head = head.chars().take(8).collect();
            } else if let Some(branch) = line.strip_prefix("branch ") {
                entry.branch = Some(
                    branch
                        .strip_prefix("refs/heads/")
                        .unwrap_or(branch)
                        .to_string(),
                );
            } else if line == "bare" {
                entry.bare = true;
            }
        }
    }
    if let Some(prev) = current {
        entries.push(prev);
    }
    entries
}

pub async fn add_worktree(work_dir: &Path, branch: &str) -> Result<PathBuf, String> {
    let branch = branch.trim();
    if branch.is_empty()
        || branch.starts_with('-')
        || branch.contains("..")
        || branch.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err("无效的分支名称".to_string());
    }
    let slug: String = branch
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let parent = work_dir.parent().unwrap_or(work_dir);
    let base_name = work_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("repo");
    let target = parent.join(format!("{base_name}-wt-{slug}"));
    let target_str = target.to_string_lossy().to_string();

    let (ok, _, stderr) = run_git(
        work_dir,
        &["worktree", "add", "-b", branch, &target_str],
        None,
    )
    .await?;
    if !ok {
        // Fallback if branch already exists
        let (ok2, _, stderr2) =
            run_git(work_dir, &["worktree", "add", &target_str, branch], None).await?;
        if !ok2 {
            return Err(format!("{}\n{}", stderr.trim(), stderr2.trim()));
        }
    }
    Ok(target)
}

pub async fn remove_worktree(work_dir: &Path, target_path: &str) -> Result<(), String> {
    let (ok, _, stderr) = run_git(
        work_dir,
        &["worktree", "remove", "--force", "--", target_path],
        None,
    )
    .await?;
    if !ok {
        return Err(stderr.trim().to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_porcelain_z_with_renames_and_untracked() {
        let raw = "M  src/a.rs\0 M src/b.rs\0?? new.txt\0R  dest.rs\0orig.rs\0";
        let changes = parse_porcelain_z(raw);
        assert_eq!(changes.len(), 4);
        assert!(changes[0].staged && !changes[0].unstaged);
        assert!(!changes[1].staged && changes[1].unstaged);
        assert_eq!(changes[2].kind, GitChangeKind::Untracked);
        assert_eq!(changes[3].kind, GitChangeKind::Renamed);
        assert_eq!(changes[3].path, "dest.rs");
        assert_eq!(changes[3].original_path.as_deref(), Some("orig.rs"));
    }

    #[test]
    fn parses_unified_hunks_preserving_crlf_line_endings() {
        let diff = "diff --git a/foo.txt b/foo.txt\n--- a/foo.txt\n+++ b/foo.txt\n@@ -1,2 +1,2 @@\n-old\r\n+new\r\n ctx\r\n@@ -10,1 +10,2 @@\n a\r\n+b\r\n";
        let hunks = parse_unified_hunks(diff);
        assert_eq!(hunks.len(), 2);
        assert!(hunks[0].patch.contains("-old\r\n+new\r\n ctx\r\n"));
        // Display lines strip trailing `\r` cleanly while patch preserves `\r`.
        assert_eq!(hunks[0].lines, vec!["-old", "+new", " ctx"]);
        assert!(hunks[1].patch.contains("+b\r\n"));
    }

    #[test]
    fn detects_binary_only_in_diff_headers_not_code_body() {
        let text_diff = "diff --git a/src/git.rs b/src/git.rs\n--- a/src/git.rs\n+++ b/src/git.rs\n@@ -1,1 +1,1 @@\n+if s.contains(\"Binary files \") {}\n";
        assert!(!diff_header_is_binary(text_diff));
        let bin_diff = "diff --git a/a.png b/a.png\nBinary files a/a.png and b/a.png differ\n";
        assert!(diff_header_is_binary(bin_diff));
    }

    #[tokio::test]
    async fn add_worktree_rejects_flag_injection_branch_names() {
        let dir = Path::new(".");
        assert!(add_worktree(dir, "--detach").await.is_err());
        assert!(add_worktree(dir, "-b").await.is_err());
        assert!(add_worktree(dir, "feat\nline2").await.is_err());
        assert!(add_worktree(dir, "a..b").await.is_err());
    }

    fn git_cli(dir: &Path, args: &[&str]) -> std::process::Output {
        std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("git must be installed to run this test")
    }

    #[tokio::test]
    async fn discard_file_undoes_a_staged_rename() {
        if std::process::Command::new("git")
            .arg("--version")
            .output()
            .is_err()
        {
            return; // git unavailable on this machine — nothing to verify
        }
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        assert!(git_cli(dir, &["init", "-q"]).status.success());
        assert!(
            git_cli(dir, &["config", "user.email", "test@example.com"])
                .status
                .success()
        );
        assert!(
            git_cli(dir, &["config", "user.name", "Test"])
                .status
                .success()
        );
        std::fs::write(dir.join("a.txt"), "alpha\n").unwrap();
        assert!(git_cli(dir, &["add", "a.txt"]).status.success());
        let commit = git_cli(
            dir,
            &["-c", "commit.gpgsign=false", "commit", "-q", "-m", "init"],
        );
        assert!(
            commit.status.success(),
            "commit failed: stdout={} stderr={}",
            String::from_utf8_lossy(&commit.stdout),
            String::from_utf8_lossy(&commit.stderr)
        );
        assert!(git_cli(dir, &["mv", "a.txt", "b.txt"]).status.success());

        discard_file(dir, "b.txt", Some("a.txt"), false)
            .await
            .expect("discard staged rename");

        let status = git_cli(dir, &["status", "--porcelain"]);
        assert!(
            String::from_utf8_lossy(&status.stdout).trim().is_empty(),
            "working tree must be clean after discarding the rename"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt"))
                .unwrap()
                .replace("\r\n", "\n"),
            "alpha\n"
        );
        assert!(!dir.join("b.txt").exists());
    }
}
