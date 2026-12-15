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
    globset::GlobBuilder::new(pattern)
        .literal_separator(false)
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
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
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
pub(crate) fn path_arg_match(arguments: &serde_json::Value, key: &str, pattern: &str) -> bool {
    let Some(raw) = arguments.get(key).and_then(serde_json::Value::as_str) else {
        return false;
    };
    let canonical = crate::permission::canonicalize_for_containment(raw);
    let candidates = [raw.replace('\\', "/"), canonical.replace('\\', "/")];
    let pattern_norm = pattern.replace('\\', "/");
    let pattern_canon = crate::permission::canonicalize_for_containment(pattern).replace('\\', "/");
    let patterns = [pattern_norm.as_str(), pattern_canon.as_str()];

    let case_insensitive = cfg!(windows);
    for pat in patterns {
        let Ok(glob) = globset::GlobBuilder::new(pat)
            .literal_separator(false)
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
