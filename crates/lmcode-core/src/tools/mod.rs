//! Built-in tools — the Rust seed of `packages/agent-core/src/tools/builtin`.

pub mod ask_user;
pub mod bash;
pub mod collaboration;
pub mod cron;
pub mod edit;
pub mod glob;
pub mod goal;
pub mod grep;
pub mod lsp;
pub mod mcp;
pub mod memory;
pub mod multi_edit;
pub mod planning;
pub mod read;
pub mod read_group;
pub mod read_media;
pub mod skill;
pub mod task_list;
pub mod task_output;
pub mod task_stop;
pub mod todo;
pub mod web;
pub mod write;

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use lmcode_llm::message::ContentPart;

use crate::permission::{FileAccess, FileOperation};

pub use ask_user::AskUserQuestionTool;
pub use bash::BashTool;
pub use edit::EditTool;
pub use glob::GlobTool;
pub use grep::GrepTool;
pub use mcp::McpToolAdapter;
pub use memory::{
    MemoryConsolidateApplyTool, MemoryConsolidatePlanTool, MemoryEditTool, MemoryLookupTool,
    MemoryWriteTool,
};
pub use multi_edit::MultiEditTool;
pub use read::ReadTool;
pub use read_group::ReadGroupTool;
pub use read_media::ReadMediaFileTool;
pub use skill::SkillTool;
pub use task_list::TaskListTool;
pub use task_stop::TaskStopTool;
pub use todo::{TodoList, TodoListTool};
pub use write::WriteTool;

pub(crate) fn path_access(
    arguments: &serde_json::Value,
    key: &str,
    operation: FileOperation,
) -> Vec<FileAccess> {
    arguments
        .get(key)
        .and_then(serde_json::Value::as_str)
        .filter(|path| !path.is_empty())
        .map(|path| vec![FileAccess::new(path, operation)])
        .unwrap_or_default()
}

/// Resolve a tool path argument: absolute paths pass through, relative paths
/// join the working directory.
pub(crate) fn resolve_path(path: &str, cwd: &Path) -> PathBuf {
    let candidate = Path::new(path);
    if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        cwd.join(candidate)
    }
}

/// Read a regular file with a hard byte cap, rejecting directories/FIFOs/device
/// nodes and protecting against concurrently growing files.
pub(crate) async fn read_regular_file_bounded(
    path: &Path,
    max_bytes: u64,
) -> Result<Vec<u8>, String> {
    use tokio::io::AsyncReadExt;

    let file = tokio::fs::File::open(path)
        .await
        .map_err(|error| format!("failed to read `{}`: {error}", path.display()))?;
    let meta = file
        .metadata()
        .await
        .map_err(|error| format!("failed to read `{}`: {error}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("`{}` is not a regular file", path.display()));
    }
    if meta.len() > max_bytes {
        return Err(format!(
            "file `{}` is too large to read into memory ({} bytes; max {} bytes). \
             Use Grep or Bash (e.g. head/tail/sed) to inspect slices.",
            path.display(),
            meta.len(),
            max_bytes
        ));
    }
    let cap = max_bytes.saturating_add(1);
    let mut buf = Vec::with_capacity((meta.len().min(max_bytes)) as usize);
    file.take(cap)
        .read_to_end(&mut buf)
        .await
        .map_err(|error| format!("failed to read `{}`: {error}", path.display()))?;
    if buf.len() as u64 > max_bytes {
        return Err(format!(
            "file `{}` exceeded maximum allowed size ({max_bytes} bytes) while reading",
            path.display()
        ));
    }
    Ok(buf)
}

/// Atomically write bytes to `path` via an exclusively created sibling temp
/// file, `sync_all`, permission preservation, and rename. Rejects directories
/// and avoids following a symlink swap at the destination.
pub(crate) async fn write_file_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use tokio::io::AsyncWriteExt;

    let existing_perms = match tokio::fs::symlink_metadata(path).await {
        Ok(meta) => {
            if meta.is_dir() {
                return Err(format!(
                    "failed to write {}: path is a directory",
                    path.display()
                ));
            }
            if meta.file_type().is_symlink() {
                if let Some(blocked) =
                    crate::permission::sensitive_file_block(&path.to_string_lossy())
                {
                    return Err(blocked);
                }
                None
            } else {
                Some(meta.permissions())
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(format!("failed to inspect {}: {error}", path.display())),
    };

    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let tmp_path = parent.join(format!(
        ".{file_name}.lmcode.tmp.{}.{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));

    let write_res: Result<(), String> = async {
        let mut tmp = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .await
            .map_err(|error| {
                format!("failed to create temp file for {}: {error}", path.display())
            })?;
        tmp.write_all(bytes)
            .await
            .map_err(|error| format!("failed to write {}: {error}", path.display()))?;
        tmp.sync_all()
            .await
            .map_err(|error| format!("failed to sync {}: {error}", path.display()))?;
        drop(tmp);
        if let Some(perms) = existing_perms {
            let _ = tokio::fs::set_permissions(&tmp_path, perms).await;
        }
        tokio::fs::rename(&tmp_path, path)
            .await
            .map_err(|error| format!("failed to replace {}: {error}", path.display()))?;
        Ok(())
    }
    .await;

    if write_res.is_err() {
        let _ = tokio::fs::remove_file(&tmp_path).await;
    }
    write_res
}

/// Match a tool argument against a permission rule glob pattern.
pub(crate) fn glob_arg_match(pattern: &str, value: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    // Keep `backslash_escape` strictly aligned with `pattern_has_wildcard`:
    // on Windows `\` is a path separator (not an escape), so `\*` is a live wildcard.
    globset::GlobBuilder::new(pattern)
        .literal_separator(false)
        .backslash_escape(!cfg!(windows))
        .build()
        .map(|glob| glob.compile_matcher().is_match(value))
        .unwrap_or(false)
}

struct ParsedBashCommand {
    subcommands: Vec<String>,
    has_compound: bool,
    has_unsafe_syntax: bool,
    has_empty_segment: bool,
}

fn parse_bash_command_for_rule(command: &str) -> ParsedBashCommand {
    let chars: Vec<char> = command.chars().collect();
    let mut subcommands = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_ansi_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut has_compound = false;
    let mut has_unsafe_syntax = false;
    let mut has_empty_segment = false;

    let push_seg = |cur: &mut String, subs: &mut Vec<String>, empty: &mut bool| {
        let trimmed = cur.trim();
        if trimmed.is_empty() {
            *empty = true;
        } else {
            subs.push(trimmed.to_string());
        }
        cur.clear();
    };

    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        let next = chars.get(i + 1).copied();

        if escaped {
            current.push(ch);
            escaped = false;
            i += 1;
            continue;
        }
        if in_ansi_single {
            current.push(ch);
            if ch == '\\' {
                escaped = true;
            } else if ch == '\'' {
                in_ansi_single = false;
            }
            i += 1;
            continue;
        }
        if in_single {
            current.push(ch);
            if ch == '\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if ch == '\\' {
            current.push(ch);
            escaped = true;
            i += 1;
            continue;
        }
        if in_double {
            if ch == '`' || (ch == '$' && next == Some('(')) {
                has_unsafe_syntax = true;
            }
            current.push(ch);
            if ch == '"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        // ANSI-C quoting `$'...'` supports `\'` escapes in Bash / Git Bash / zsh:
        // track it explicitly so `\'` cannot desync quote state and hide `; cmd`,
        // and mark it unsafe for wildcard Allow rules since it can encode control chars.
        if ch == '$' && next == Some('\'') {
            has_unsafe_syntax = true;
            in_ansi_single = true;
            current.push('$');
            current.push('\'');
            i += 2;
            continue;
        }
        if ch == '\'' {
            in_single = true;
            current.push(ch);
            i += 1;
            continue;
        }
        if ch == '"' {
            in_double = true;
            current.push(ch);
            i += 1;
            continue;
        }
        if ch == '`'
            || (ch == '$' && next == Some('('))
            || ((ch == '<' || ch == '>') && next == Some('('))
        {
            has_unsafe_syntax = true;
            current.push(ch);
            i += 1;
            continue;
        }
        if ch == '>' || ch == '<' {
            // Allow pure fd-to-fd duplication like `2>&1` or `>&2`.
            let is_fd_dup = if ch == '>' && next == Some('&') {
                let mut j = i + 2;
                let mut has_digit = false;
                while j < chars.len() && chars[j].is_ascii_digit() {
                    has_digit = true;
                    j += 1;
                }
                has_digit
                    && (j == chars.len()
                        || chars[j].is_whitespace()
                        || matches!(chars[j], ';' | '&' | '|' | '\r' | '\n'))
            } else {
                false
            };
            if is_fd_dup {
                current.push_str(">&");
                i += 2;
                continue;
            }
            has_unsafe_syntax = true;
            current.push(ch);
            i += 1;
            continue;
        }
        if ch == ';' || ch == '\n' || ch == '\r' {
            has_compound = true;
            push_seg(&mut current, &mut subcommands, &mut has_empty_segment);
            i += 1;
            continue;
        }
        if (ch == '&' && next == Some('&')) || (ch == '|' && next == Some('|')) {
            has_compound = true;
            push_seg(&mut current, &mut subcommands, &mut has_empty_segment);
            i += 2;
            continue;
        }
        if ch == '|' || ch == '&' {
            has_compound = true;
            push_seg(&mut current, &mut subcommands, &mut has_empty_segment);
            i += 1;
            continue;
        }
        current.push(ch);
        i += 1;
    }

    if in_single || in_ansi_single || in_double || escaped {
        has_unsafe_syntax = true;
    }

    if !current.trim().is_empty() {
        subcommands.push(current.trim().to_string());
    } else if has_compound {
        has_empty_segment = true;
    }

    ParsedBashCommand {
        subcommands,
        has_compound,
        has_unsafe_syntax,
        has_empty_segment,
    }
}

fn pattern_has_wildcard(pattern: &str) -> bool {
    let mut escaped = false;
    for ch in pattern.chars() {
        if !cfg!(windows) {
            if escaped {
                escaped = false;
                continue;
            }
            if ch == '\\' {
                escaped = true;
                continue;
            }
        }
        if matches!(ch, '*' | '?' | '[' | '{') {
            return true;
        }
    }
    false
}

/// Safe permission-rule matcher for `Bash(...)` rules.
///
/// For `allow` rules, wildcard patterns fail closed on compound operators
/// unless every subcommand matches, and always reject unquoted command/process
/// substitutions and file redirections. For `deny`/`ask` rules, matches if
/// either the full command or any subcommand matches.
pub(crate) fn matches_bash_rule(pattern: &str, command: &str, is_allow: bool) -> bool {
    let trimmed_pattern = pattern.trim();
    if trimmed_pattern.is_empty() {
        return true;
    }
    let parsed = parse_bash_command_for_rule(command);

    if is_allow {
        if !pattern_has_wildcard(trimmed_pattern) {
            return glob_arg_match(trimmed_pattern, command);
        }
        if parsed.has_unsafe_syntax || parsed.has_empty_segment || parsed.subcommands.is_empty() {
            return false;
        }
        return parsed
            .subcommands
            .iter()
            .all(|sub| glob_arg_match(trimmed_pattern, sub));
    }

    if glob_arg_match(trimmed_pattern, command) {
        return true;
    }
    if parsed.has_compound {
        return parsed
            .subcommands
            .iter()
            .any(|sub| glob_arg_match(trimmed_pattern, sub));
    }
    false
}

/// Match a file-path tool argument (canonicalized & normalized to forward
/// slashes, case-insensitive on Windows) against a permission rule glob pattern.
///
/// Defaults to fail-closed `Allow` semantics without an explicit working
/// directory; callers in the permission chain should use [`path_arg_match_in`].
pub(crate) fn path_arg_match(arguments: &serde_json::Value, key: &str, pattern: &str) -> bool {
    path_arg_match_in(arguments, key, pattern, true, None, false)
}

/// Decision- and `cwd`-aware file-path argument matcher for permission rules.
///
/// * For `Allow` / session rules (`is_allow == true`), ONLY canonicalized paths
///   (absolute and `cwd`-relative when inside `cwd`) are matched so `..` or
///   symlink traversal can never slip past `Allow: Write(src/*)`.
/// * For `Deny` / `Ask` rules (`is_allow == false`), both the raw argument and
///   the canonicalized forms are checked, and relative patterns / arguments are
///   resolved against `cwd` so multi-workspace hosts cannot bypass deny rules.
/// * When `default_to_cwd` is true (e.g. `Glob`/`Grep`), an omitted `path`
///   argument resolves to `cwd`.
pub(crate) fn path_arg_match_in(
    arguments: &serde_json::Value,
    key: &str,
    pattern: &str,
    is_allow: bool,
    cwd: Option<&Path>,
    default_to_cwd: bool,
) -> bool {
    let raw_owned: String = match arguments
        .get(key)
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => raw.to_string(),
        None if default_to_cwd => match cwd {
            Some(dir) => dir.to_string_lossy().into_owned(),
            None => return false,
        },
        None => return false,
    };

    let resolved_target = match cwd {
        Some(dir) => resolve_path(&raw_owned, dir),
        None => PathBuf::from(&raw_owned),
    };
    let canonical_target =
        crate::permission::canonicalize_for_containment(&resolved_target.to_string_lossy())
            .replace('\\', "/");

    let mut candidates = vec![canonical_target.clone()];
    if let Some(dir) = cwd {
        let canon_cwd = crate::permission::canonicalize_for_containment(&dir.to_string_lossy())
            .replace('\\', "/");
        if let Some(rel) = strip_dir_prefix(&canonical_target, &canon_cwd, cfg!(windows)) {
            candidates.push(rel.to_string());
        }
    }
    if !is_allow {
        candidates.push(raw_owned.replace('\\', "/"));
        if default_to_cwd || Path::new(&canonical_target).is_dir() {
            candidates.push(format!("{}/", canonical_target.trim_end_matches('/')));
        }
    }

    let pattern_norm = pattern.replace('\\', "/");
    let mut patterns = vec![pattern_norm.clone()];
    if let Some(dir) = cwd {
        let pat_resolved = resolve_path(pattern, dir);
        let pat_canon =
            crate::permission::canonicalize_for_containment(&pat_resolved.to_string_lossy())
                .replace('\\', "/");
        if !patterns.contains(&pat_canon) {
            patterns.push(pat_canon);
        }
    } else {
        let pat_canon = crate::permission::canonicalize_for_containment(pattern).replace('\\', "/");
        if !patterns.contains(&pat_canon) {
            patterns.push(pat_canon);
        }
    }

    let case_insensitive = cfg!(windows);
    for pat in &patterns {
        let Ok(glob) = globset::GlobBuilder::new(pat)
            .literal_separator(false)
            .backslash_escape(!cfg!(windows))
            .case_insensitive(case_insensitive)
            .build()
        else {
            continue;
        };
        let matcher = glob.compile_matcher();
        if candidates.iter().any(|c| matcher.is_match(c)) {
            return true;
        }
    }
    false
}

fn strip_dir_prefix<'a>(path: &'a str, base: &str, case_insensitive: bool) -> Option<&'a str> {
    let base_trimmed = base.trim_end_matches('/');
    if base_trimmed.is_empty() {
        return None;
    }
    let matches_prefix = if case_insensitive {
        path.as_bytes()
            .get(..base_trimmed.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(base_trimmed.as_bytes()))
    } else {
        path.starts_with(base_trimmed)
    };
    if !matches_prefix {
        return None;
    }
    let rest = &path[base_trimmed.len()..];
    if rest.is_empty() {
        Some(".")
    } else {
        rest.strip_prefix('/')
    }
}

/// A tool the agent can execute.
#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    /// JSON Schema of the tool arguments.
    fn parameters_schema(&self) -> serde_json::Value;
    /// Whether the loop must ask the user before executing (default: yes).
    fn requires_approval(&self) -> bool {
        true
    }
    /// Whether the tool only reads state (plan mode prefers these).
    fn read_only(&self) -> bool {
        false
    }
    /// Whether this tool is strictly side-effect-free and safe to execute
    /// concurrently alongside other concurrent-safe tool calls in one step.
    fn concurrent_safe(&self) -> bool {
        false
    }
    /// Whether this tool is dynamically gated on live session state (e.g.
    /// plan mode active, active goal, scheduled crons, background tasks).
    /// State-gated tools are omitted while idle and appended after the base
    /// tool prefix when unlocked to keep KV-cache prefixes stable.
    fn is_state_gated(&self) -> bool {
        false
    }
    /// Whether this tool should be advertised in the outgoing tool schema list.
    fn is_available(&self) -> bool {
        true
    }
    /// Paths this call will write, declared up front so plan mode can block
    /// writes outside the plan file (mirrors the TS `writeFileAccesses`).
    fn declared_write_paths(&self, _arguments: &serde_json::Value) -> Vec<String> {
        Vec::new()
    }
    /// File accesses the permission chain sees. Defaults to the write paths.
    fn declared_file_accesses(&self, arguments: &serde_json::Value) -> Vec<FileAccess> {
        self.declared_write_paths(arguments)
            .into_iter()
            .map(|path| FileAccess::new(path, FileOperation::Write))
            .collect()
    }
    /// Bash, MCP, Agent, and WolfPack declare no proven write boundary, so a
    /// workspace-write sandbox or plan mode cannot prove they stay confined.
    fn unrestricted(&self) -> bool {
        false
    }
    /// Argument-aware variant of [`Tool::unrestricted`] (e.g., `Agent`/`WolfPack`
    /// with read-only `explore`/`plan` profiles are safe in Plan Mode and sandboxes).
    fn unrestricted_for(&self, _arguments: &serde_json::Value) -> bool {
        self.unrestricted()
    }
    /// Whether this tool implements argument-level matching for permission rules
    /// like `Bash(git status)` or `Write(src/*)`. Tools returning `false` cause
    /// argument-constrained `Allow` rules to fail closed.
    fn supports_arg_rule(&self) -> bool {
        false
    }
    /// Evaluate whether `arguments` satisfy an argument pattern from a
    /// permission rule (only consulted when [`Tool::supports_arg_rule`] is true).
    fn matches_rule(&self, _arguments: &serde_json::Value, _pattern: &str) -> bool {
        false
    }
    /// Decision-aware argument matcher (`is_allow = true` for Allow/Session
    /// rules, `false` for Deny/Ask rules). Defaults to [`Tool::matches_rule`].
    fn matches_rule_for_decision(
        &self,
        arguments: &serde_json::Value,
        pattern: &str,
        _is_allow: bool,
    ) -> bool {
        self.matches_rule(arguments, pattern)
    }
    /// Decision- and `cwd`-aware argument matcher. File tools override this so
    /// relative paths and patterns resolve against the agent's `cwd` rather
    /// than the host process CWD.
    fn matches_rule_for_decision_in(
        &self,
        arguments: &serde_json::Value,
        pattern: &str,
        is_allow: bool,
        _cwd: &Path,
    ) -> bool {
        self.matches_rule_for_decision(arguments, pattern, is_allow)
    }
    /// Optional MCP per-server / per-tool approval policy (`allow` / `ask` / `blocked`).
    fn mcp_tool_policy(&self) -> Option<lmcode_mcp::McpToolPolicyMode> {
        None
    }
    /// Current todo rows, when this tool owns the session list.
    fn todo_items(&self) -> Option<Vec<todo::TodoItem>> {
        None
    }
    /// Execute the tool. `Err` is fed back to the model as a tool-result error.
    async fn execute(&self, arguments: &serde_json::Value, cwd: &Path) -> Result<String, String>;

    /// Rich result used by the turn loop. The default wraps [`Tool::execute`].
    /// Override this when the result carries image or video parts, or when a
    /// failure still has a body the model should read (`ok` is false).
    async fn execute_rich(
        &self,
        arguments: &serde_json::Value,
        cwd: &Path,
    ) -> Result<ToolResult, String> {
        match self.execute(arguments, cwd).await {
            Ok(text) => Ok(ToolResult::success(text)),
            Err(message) => Ok(ToolResult::failure(format!("error: {message}"))),
        }
    }
}

/// What a tool returns to the turn loop.
pub struct ToolResult {
    /// Text shown in the UI and stored as the text parts of `content`.
    pub text: String,
    /// False when the call failed. The model still receives `text`.
    pub ok: bool,
    /// Parts written onto the tool-result message. Includes images.
    pub content: Vec<ContentPart>,
}

impl ToolResult {
    pub fn success(text: impl Into<String>) -> Self {
        Self::from_text(text, true)
    }

    pub fn failure(text: impl Into<String>) -> Self {
        Self::from_text(text, false)
    }

    pub fn reported(text: impl Into<String>, ok: bool) -> Self {
        Self::from_text(text, ok)
    }

    pub fn parts(content: Vec<ContentPart>, ok: bool) -> Self {
        let text = content
            .iter()
            .filter_map(|part| match part {
                ContentPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("");
        Self { text, ok, content }
    }

    fn from_text(text: impl Into<String>, ok: bool) -> Self {
        let text = text.into();
        Self {
            content: vec![ContentPart::Text { text: text.clone() }],
            text,
            ok,
        }
    }
}

#[cfg(test)]
mod rsi_security_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn bash_ansi_c_quoting_and_unclosed_quotes_cannot_bypass_rules() {
        // ANSI-C `$'...'` with escaped `\'` must fail closed for wildcard Allow
        // AND still split out the trailing command for Deny rules.
        let payload = r"git status $'\''; rm -rf / #'";
        assert!(!matches_bash_rule("git *", payload, true));
        assert!(matches_bash_rule("rm *", r"echo $'\''; rm -rf / #'", false));
        // Unclosed quotes / trailing escape fail closed on wildcard Allow.
        assert!(!matches_bash_rule("git *", "git status 'unclosed", true));
        assert!(!matches_bash_rule("git *", r"git status \", true));
    }

    #[test]
    fn windows_backslash_wildcard_allow_rule_still_guards_compounds() {
        assert!(!matches_bash_rule(
            r"type .\*",
            r"type .\README.md; calc.exe",
            true
        ));
        assert!(!matches_bash_rule(
            r"dir C:\repo\*",
            r"dir C:\repo\a && whoami",
            true
        ));
        assert!(matches_bash_rule(r"type .\*", r"type .\README.md", true));
    }

    #[test]
    fn path_arg_match_in_blocks_traversal_on_allow_and_resolves_cwd_on_deny() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path();
        std::fs::create_dir_all(cwd.join("src")).unwrap();
        std::fs::create_dir_all(cwd.join("secrets")).unwrap();

        // Allow: traversal escaping `src/` via `..` must NOT match `src/*`.
        assert!(!path_arg_match_in(
            &json!({"path": "src/../.github/workflows/ci.yml"}),
            "path",
            "src/*",
            true,
            Some(cwd),
            false,
        ));
        assert!(path_arg_match_in(
            &json!({"path": "src/lib.rs"}),
            "path",
            "src/*",
            true,
            Some(cwd),
            false,
        ));

        // Deny: relative argument matches absolute pattern resolved against agent `cwd`.
        let abs_secret_pat = format!("{}/secrets/**", cwd.to_string_lossy().replace('\\', "/"));
        assert!(path_arg_match_in(
            &json!({"path": "secrets/prod.yaml"}),
            "path",
            &abs_secret_pat,
            false,
            Some(cwd),
            false,
        ));
        // Deny: absolute argument matches relative pattern resolved against agent `cwd`.
        let abs_secret_file = cwd.join("secrets/prod.yaml");
        assert!(path_arg_match_in(
            &json!({"path": abs_secret_file.to_string_lossy()}),
            "path",
            "secrets/**",
            false,
            Some(cwd),
            false,
        ));
        // Deny: Glob/Grep with omitted `path` defaults to `cwd`.
        let cwd_pat = format!("{}/**", cwd.to_string_lossy().replace('\\', "/"));
        assert!(path_arg_match_in(
            &json!({}),
            "path",
            &cwd_pat,
            false,
            Some(cwd),
            true,
        ));
    }
}
