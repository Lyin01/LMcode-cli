//! Session persistence — saves and restores conversations.
//!
//! The bucket scheme mirrors the TS store (`wd_<slug>_<hash12>/<session-id>`)
//! so sessions can be relocated later, but Rust-side data lives under
//! `~/.lmcode/rust-sessions/` while both implementations coexist — the two
//! stores never interfere with each other.

use std::path::{Path, PathBuf};

use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use lmcode_llm::message::Message;

use crate::error::CoreError;

const WORKDIR_KEY_PREFIX: &str = "wd_";
const HASH_LENGTH: usize = 12;
const MAX_SLUG_LENGTH: usize = 40;
const STATE_FILE: &str = "state.json";
const MESSAGES_FILE: &str = "messages.jsonl";
const TITLE_MAX_CHARS: usize = 60;

/// Root directory for Rust-side sessions.
pub fn sessions_root() -> PathBuf {
    crate::config::lmcode_home().join("rust-sessions")
}

/// Walk up from `work_dir` to the nearest project root (a directory holding
/// `.git` or `package.json`), mirroring `normalizeWorkDir` in the TS store.
pub fn normalize_workdir(work_dir: &Path) -> PathBuf {
    let resolved = std::path::absolute(work_dir).unwrap_or_else(|_| work_dir.to_path_buf());
    let mut dir: &Path = &resolved;
    loop {
        if dir.join(".git").exists() || dir.join("package.json").exists() {
            return dir.to_path_buf();
        }
        match dir.parent() {
            Some(parent) => dir = parent,
            None => break,
        }
    }
    resolved
}

/// Encode a working directory into a stable bucket key: `wd_<slug>_<hash12>`.
pub fn encode_workdir_key(work_dir: &Path) -> String {
    let normalized = normalize_workdir(work_dir);
    let name = normalized
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default();
    let slug = slugify_workdir_name(&name);
    let mut hasher = Sha256::new();
    // Hash the forward-slash form so the key matches the TS encoding.
    hasher.update(normalized.to_string_lossy().replace('\\', "/").as_bytes());
    let digest = hasher.finalize();
    let hash = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!("{WORKDIR_KEY_PREFIX}{slug}_{}", &hash[..HASH_LENGTH])
}

fn slugify_workdir_name(name: &str) -> String {
    let lower = name.to_lowercase();
    let mut slug = String::new();
    let mut last_dash = false;
    for character in lower.chars() {
        if character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-') {
            slug.push(character);
            last_dash = false;
        } else if !last_dash {
            slug.push('-');
            last_dash = true;
        }
    }
    let slug: String = slug.chars().take(MAX_SLUG_LENGTH).collect();
    let slug = slug.trim_matches('-').to_string();
    if slug.is_empty() || slug == "." || slug == ".." {
        "workspace".to_string()
    } else {
        slug
    }
}

fn default_thinking() -> String {
    "off".to_string()
}

/// Worktree the desktop forked this session into.
///
/// The renderer reads these three fields back from the session summary after
/// a second process resumes the fork.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopWorktree {
    pub branch: String,
    pub path: String,
    #[serde(rename = "sourceSessionId")]
    pub source_session_id: String,
}

/// Persisted session metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionState {
    pub id: String,
    #[serde(rename = "workDir")]
    pub work_dir: String,
    pub model: String,
    /// Thinking effort the desktop status line shows (`off`, `low`, `high`, …).
    #[serde(default = "default_thinking")]
    pub thinking: String,
    /// `yolo` / `manual` / `auto`. Absent means the config default still applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission: Option<String>,
    #[serde(default, rename = "planMode")]
    pub plan_mode: bool,
    #[serde(
        default,
        rename = "desktopWorktree",
        skip_serializing_if = "Option::is_none"
    )]
    pub desktop_worktree: Option<DesktopWorktree>,
    #[serde(default)]
    pub title: Option<String>,
    /// Set by rename. While this is false, save refreshes the title from the
    /// first real user prompt. A custom title is left alone.
    #[serde(default, rename = "isCustomTitle")]
    pub is_custom_title: bool,
    /// Source session id when this session was produced by [`SessionStore::fork`].
    #[serde(
        default,
        rename = "forkedFrom",
        skip_serializing_if = "Option::is_none"
    )]
    pub forked_from: Option<String>,
    #[serde(rename = "createdAt")]
    pub created_at: String,
    #[serde(rename = "updatedAt")]
    pub updated_at: String,
}

impl SessionState {
    /// Reject a blank model. The stored value is trimmed.
    pub fn apply_model(&mut self, model: &str) -> Result<(), CoreError> {
        let model = model.trim();
        if model.is_empty() {
            return Err(CoreError::Session(
                "Session model cannot be empty".to_string(),
            ));
        }
        self.model = model.to_string();
        Ok(())
    }

    /// Reject a blank thinking level. The stored value is trimmed.
    pub fn apply_thinking(&mut self, level: &str) -> Result<(), CoreError> {
        let level = level.trim();
        if level.is_empty() {
            return Err(CoreError::Session(
                "Session thinking level cannot be empty".to_string(),
            ));
        }
        self.thinking = level.to_string();
        Ok(())
    }

    /// Accept only `yolo`, `manual`, or `auto`.
    pub fn apply_permission(&mut self, mode: &str) -> Result<(), CoreError> {
        let mode = mode.trim();
        if !matches!(mode, "yolo" | "manual" | "auto") {
            return Err(CoreError::Session(
                "Session permission mode must be yolo, manual, or auto".to_string(),
            ));
        }
        self.permission = Some(mode.to_string());
        Ok(())
    }
}

/// A loaded session: metadata + conversation history.
#[derive(Debug)]
pub struct Session {
    pub state: SessionState,
    pub messages: Vec<Message>,
    dir: PathBuf,
}

impl Session {
    pub fn id(&self) -> &str {
        &self.state.id
    }

    /// Directory that holds `state.json`, `messages.jsonl`, `goal.json`, and `cron/`.
    pub fn directory(&self) -> &Path {
        &self.dir
    }

    /// Persist metadata and history to disk.
    pub fn save(&mut self, messages: &[Message]) -> Result<(), CoreError> {
        self.messages = messages.to_vec();
        self.state.updated_at = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        if !self.state.is_custom_title
            && let Some(first_user) = messages
                .iter()
                .find(|message| message.is_real_user_prompt())
        {
            let text = first_user.text();
            if let Some(derived) = derive_auto_title(&text) {
                self.state.title = Some(derived);
            } else if first_user.content.iter().any(|part| {
                matches!(
                    part,
                    lmcode_llm::ContentPart::ImageUrl { .. }
                        | lmcode_llm::ContentPart::VideoUrl { .. }
                        | lmcode_llm::ContentPart::AudioUrl { .. }
                )
            }) {
                self.state.title = Some("(图片)".to_string());
            }
        }

        let mut buffer = String::new();
        for message in messages {
            let line = serde_json::to_string(message).map_err(|error| {
                CoreError::Session(format!("failed to serialize message: {error}"))
            })?;
            buffer.push_str(&line);
            buffer.push('\n');
        }
        // Write messages before state so `state.json` never points to truncated
        // or unsaved history after a crash.
        std::fs::create_dir_all(&self.dir).map_err(|error| {
            CoreError::Session(format!("failed to create session dir: {error}"))
        })?;
        write_atomic(&self.dir.join(MESSAGES_FILE), buffer.as_bytes()).map_err(|error| {
            CoreError::Session(format!("failed to write session messages: {error}"))
        })?;

        let state_json = serde_json::to_string_pretty(&self.state).map_err(|error| {
            CoreError::Session(format!("failed to serialize session state: {error}"))
        })?;
        write_atomic(
            &self.dir.join(STATE_FILE),
            format!("{state_json}\n").as_bytes(),
        )
        .map_err(|error| CoreError::Session(format!("failed to write session state: {error}")))?;
        Ok(())
    }
}

/// Reads and writes sessions under a root directory.
#[derive(Debug, Clone)]
pub struct SessionStore {
    root: PathBuf,
}

impl Default for SessionStore {
    fn default() -> Self {
        Self::new()
    }
}

/// Validate that a session id is a single safe path segment with no traversal
/// (`..`, `.`), separators (`/`, `\`), drive/ADS colons (`:`), or NUL bytes.
pub fn validate_session_id(id: &str) -> Result<(), CoreError> {
    if id.is_empty() || id == "." || id == ".." || id.contains(['/', '\\', ':', '\0']) {
        return Err(CoreError::Session(format!("invalid session id `{id}`")));
    }
    let mut components = Path::new(id).components();
    match (components.next(), components.next()) {
        (Some(std::path::Component::Normal(_)), None) => Ok(()),
        _ => Err(CoreError::Session(format!("invalid session id `{id}`"))),
    }
}

impl SessionStore {
    /// Store rooted at `~/.lmcode/rust-sessions`.
    pub fn new() -> Self {
        Self {
            root: sessions_root(),
        }
    }

    /// Store rooted at an explicit directory (tests).
    pub fn with_root(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn bucket_dir(&self, work_dir: &Path) -> PathBuf {
        self.root.join(encode_workdir_key(work_dir))
    }

    /// Fallback scan across all workdir buckets when a session's stored bucket
    /// differs from `work_dir` (e.g. after worktree switch or path normalization).
    fn find_dir_by_id(&self, id: &str) -> Option<PathBuf> {
        let entries = std::fs::read_dir(&self.root).ok()?;
        for entry in entries.flatten() {
            let bucket = entry.path();
            if !bucket.is_dir() {
                continue;
            }
            let candidate = bucket.join(id);
            if candidate.join(STATE_FILE).is_file() {
                return Some(candidate);
            }
        }
        None
    }

    /// Create a fresh session for `work_dir` and persist its state.
    pub fn create(&self, work_dir: &Path, model: &str) -> Result<Session, CoreError> {
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        let state = SessionState {
            id: format!("session_{}", uuid::Uuid::new_v4()),
            work_dir: work_dir.to_string_lossy().replace('\\', "/"),
            model: model.to_string(),
            thinking: default_thinking(),
            permission: None,
            plan_mode: false,
            desktop_worktree: None,
            title: None,
            is_custom_title: false,
            forked_from: None,
            created_at: now.clone(),
            updated_at: now,
        };
        let dir = self.bucket_dir(work_dir).join(&state.id);
        std::fs::create_dir_all(&dir).map_err(|error| {
            CoreError::Session(format!("failed to create session dir: {error}"))
        })?;
        let mut session = Session {
            state,
            messages: Vec::new(),
            dir,
        };
        session.save(&[])?;
        Ok(session)
    }

    /// Construct an in-memory session (e.g. imported from legacy `wire.jsonl`)
    /// targeting this store's bucket without touching disk until [`Session::save`]
    /// is called on the next turn.
    pub fn open_in_memory(
        &self,
        state: SessionState,
        messages: Vec<Message>,
    ) -> Result<Session, CoreError> {
        validate_session_id(&state.id)?;
        let dir = self.bucket_dir(Path::new(&state.work_dir)).join(&state.id);
        Ok(Session {
            state,
            messages,
            dir,
        })
    }

    /// Load a session by id.
    pub fn load(&self, work_dir: &Path, id: &str) -> Result<Session, CoreError> {
        validate_session_id(id)?;
        let primary = self.bucket_dir(work_dir).join(id);
        let dir = if primary.join(STATE_FILE).is_file() {
            primary
        } else if let Some(found) = self.find_dir_by_id(id) {
            found
        } else {
            primary
        };
        let state_path = dir.join(STATE_FILE);
        let state_text = std::fs::read_to_string(&state_path).map_err(|error| {
            CoreError::Session(format!(
                "session `{id}` not found at {}: {error}",
                state_path.display()
            ))
        })?;
        let state: SessionState = serde_json::from_str(&state_text).map_err(|error| {
            CoreError::Session(format!("session `{id}` state is invalid: {error}"))
        })?;
        validate_session_id(&state.id)?;
        if state.id != id {
            return Err(CoreError::Session(format!(
                "session `{id}` state id mismatch (found `{}`)",
                state.id
            )));
        }
        let messages = read_messages(&dir)?;
        Ok(Session {
            state,
            messages,
            dir,
        })
    }

    /// The most recently updated session for `work_dir`, if any.
    pub fn latest(&self, work_dir: &Path) -> Result<Option<Session>, CoreError> {
        let Some(state) = self.list(work_dir)?.into_iter().next() else {
            return Ok(None);
        };
        self.load(work_dir, &state.id).map(Some)
    }

    /// All sessions for `work_dir`, most recently updated first.
    pub fn list(&self, work_dir: &Path) -> Result<Vec<SessionState>, CoreError> {
        let bucket = self.bucket_dir(work_dir);
        Ok(read_states(&bucket))
    }

    /// Every session under the store root, most recently updated first.
    ///
    /// The desktop sidebar is not scoped to one project. A missing root is an
    /// empty list, the same as a project that has no sessions yet.
    pub fn list_all(&self) -> Result<Vec<SessionState>, CoreError> {
        let entries = match std::fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(_) => return Ok(Vec::new()),
        };
        let mut states = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                states.extend(read_states(&path));
            }
        }
        states.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        Ok(states)
    }

    /// Directory that holds `state` on disk.
    pub fn directory_of(&self, state: &SessionState) -> PathBuf {
        self.bucket_dir(Path::new(&state.work_dir)).join(&state.id)
    }

    /// Remove the session directory. A session that is already gone is success.
    pub fn delete(&self, work_dir: &Path, id: &str) -> Result<(), CoreError> {
        validate_session_id(id)?;
        let primary = self.bucket_dir(work_dir).join(id);
        let dir = if primary.exists() {
            primary
        } else if let Some(found) = self.find_dir_by_id(id) {
            found
        } else {
            primary
        };
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(CoreError::Session(format!(
                "failed to delete session `{id}`: {error}"
            ))),
        }
    }

    /// Set a custom title. Blank titles are rejected and the file is left as it was.
    pub fn rename(&self, work_dir: &Path, id: &str, title: &str) -> Result<(), CoreError> {
        let normalized = title.trim();
        if normalized.is_empty() {
            return Err(CoreError::Session(
                "Session title cannot be empty".to_string(),
            ));
        }
        let mut session = self.load(work_dir, id)?;
        session.state.title = Some(normalized.to_string());
        session.state.is_custom_title = true;
        let messages = session.messages.clone();
        session.save(&messages)
    }

    /// Copy `source_id` to a new session id in the same workdir bucket.
    ///
    /// The source directory is not modified. The copy gets a new id, fresh
    /// timestamps, and `forkedFrom` pointing at the source. Messages are the
    /// source messages.
    pub fn fork(
        &self,
        work_dir: &Path,
        source_id: &str,
        target_id: &str,
    ) -> Result<Session, CoreError> {
        self.fork_into(work_dir, source_id, work_dir, target_id, None, None)
    }

    /// Copy a session, optionally into another workdir bucket and with a new title.
    ///
    /// The desktop worktree panel forks into a different directory. Omitting a
    /// distinct target keeps the original same-bucket copy. `worktree`, when
    /// set, is stored on the new session only.
    pub fn fork_into(
        &self,
        source_work_dir: &Path,
        source_id: &str,
        target_work_dir: &Path,
        target_id: &str,
        title: Option<&str>,
        worktree: Option<DesktopWorktree>,
    ) -> Result<Session, CoreError> {
        if target_id.trim().is_empty() {
            return Err(CoreError::Session("Session id cannot be empty".to_string()));
        }
        validate_session_id(source_id)?;
        validate_session_id(target_id)?;
        let source = self.load(source_work_dir, source_id)?;
        let dir = self.bucket_dir(target_work_dir).join(target_id);
        if let Some(parent) = dir.parent() {
            std::fs::create_dir_all(parent).map_err(|error| {
                CoreError::Session(format!("failed to create session bucket: {error}"))
            })?;
        }
        // Atomically reserve the target directory so concurrent forks on the
        // same `target_id` cannot clobber each other (no exists() TOCTOU race).
        match std::fs::create_dir(&dir) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(CoreError::Session(format!(
                    "Session \"{target_id}\" already exists"
                )));
            }
            Err(error) => {
                return Err(CoreError::Session(format!(
                    "failed to create session directory `{target_id}`: {error}"
                )));
            }
        }
        if let Err(error) = copy_dir(&source.dir, &dir) {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(CoreError::Session(format!(
                "failed to copy session `{source_id}`: {error}"
            )));
        }
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        let mut forked = Session {
            state: source.state.clone(),
            messages: source.messages.clone(),
            dir,
        };
        forked.state.id = target_id.to_string();
        forked.state.created_at.clone_from(&now);
        forked.state.updated_at = now;
        forked.state.forked_from = Some(source_id.to_string());
        if self.bucket_dir(source_work_dir) != self.bucket_dir(target_work_dir) {
            forked.state.work_dir = target_work_dir.to_string_lossy().replace('\\', "/");
        }
        if let Some(title) = title.map(str::trim).filter(|title| !title.is_empty()) {
            forked.state.title = Some(title.to_string());
            forked.state.is_custom_title = true;
        }
        if let Some(worktree) = worktree {
            forked.state.desktop_worktree = Some(worktree);
        }
        let messages = forked.messages.clone();
        if let Err(error) = forked.save(&messages) {
            let _ = std::fs::remove_dir_all(&forked.dir);
            return Err(error);
        }
        Ok(forked)
    }
}

fn write_atomic(path: &Path, content: &[u8]) -> std::io::Result<()> {
    use std::io::Write;

    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let tmp = parent.join(format!(
        ".{name}.tmp.{}.{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)?;
    let res = file.write_all(content).and_then(|()| file.sync_all());
    drop(file);
    if let Err(error) = res {
        let _ = std::fs::remove_file(&tmp);
        return Err(error);
    }
    if let Err(error) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(error);
    }
    Ok(())
}

fn copy_dir(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            continue;
        }
        let target = dst.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else if file_type.is_file() {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn read_states(bucket: &Path) -> Vec<SessionState> {
    let entries = match std::fs::read_dir(bucket) {
        Ok(entries) => entries,
        Err(_) => return Vec::new(),
    };
    let mut states = Vec::new();
    for entry in entries.flatten() {
        let Some(dir_name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let state_path = entry.path().join(STATE_FILE);
        if let Ok(text) = std::fs::read_to_string(&state_path)
            && let Ok(state) = serde_json::from_str::<SessionState>(&text)
            && validate_session_id(&state.id).is_ok()
            && state.id == dir_name
        {
            states.push(state);
        }
    }
    states.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    states
}

fn derive_auto_title(raw: &str) -> Option<String> {
    let mut first_attachment_name: Option<String> = None;
    let mut had_attachment = false;
    let mut rest = raw;
    loop {
        let trimmed = rest.trim_start();
        let close_tag = if trimmed.starts_with("<attached_document ") {
            "</attached_document>"
        } else if trimmed.starts_with("<attached_file ") {
            "</attached_file>"
        } else {
            break;
        };
        let Some(open_end) = trimmed.find('>') else {
            break;
        };
        let Some(close_pos) = trimmed[open_end + 1..].find(close_tag) else {
            break;
        };
        had_attachment = true;
        if first_attachment_name.is_none() {
            let header = &trimmed[..open_end];
            if let Some(start) = header.find("name=\"") {
                let after = &header[start + 6..];
                if let Some(end) = after.find('"') {
                    let name = after[..end].trim();
                    if !name.is_empty() {
                        first_attachment_name = Some(name.to_string());
                    }
                }
            }
        }
        rest = &trimmed[open_end + 1 + close_pos + close_tag.len()..];
    }
    let prose = rest.trim();
    if !prose.is_empty() {
        return Some(prose.chars().take(TITLE_MAX_CHARS).collect());
    }
    if let Some(name) = first_attachment_name {
        return Some(
            format!("[附件] {name}")
                .chars()
                .take(TITLE_MAX_CHARS)
                .collect(),
        );
    }
    if had_attachment {
        return Some("(附件)".to_string());
    }
    None
}

fn read_messages(dir: &Path) -> Result<Vec<Message>, CoreError> {
    let path = dir.join(MESSAGES_FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(_) => return Ok(Vec::new()),
    };
    let mut messages = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        // Skip corrupted lines rather than failing the whole session load.
        if let Ok(message) = serde_json::from_str::<Message>(line) {
            messages.push(message);
        }
    }
    Ok(messages)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugify_matches_ts_rules() {
        assert_eq!(slugify_workdir_name("lmcode"), "lmcode");
        assert_eq!(slugify_workdir_name("LMcode Desktop"), "lmcode-desktop");
        assert_eq!(slugify_workdir_name("a  b"), "a-b");
        assert_eq!(slugify_workdir_name("--x--"), "x");
        assert_eq!(slugify_workdir_name("."), "workspace");
        assert_eq!(slugify_workdir_name(".."), "workspace");
        assert_eq!(slugify_workdir_name(""), "workspace");
    }

    #[test]
    fn workdir_key_is_stable_and_bucketed() {
        let key = encode_workdir_key(Path::new("E:/lmcode-desktop-source"));
        assert!(key.starts_with("wd_lmcode-desktop-source_"), "got: {key}");
        assert_eq!(key.len(), "wd_lmcode-desktop-source_".len() + 12);
        assert_eq!(
            key,
            encode_workdir_key(Path::new("E:/lmcode-desktop-source"))
        );
    }

    #[test]
    fn saves_and_loads_a_round_trip() {
        let root = tempfile::tempdir().unwrap();
        let work_dir = tempfile::tempdir().unwrap();
        let store = SessionStore::with_root(root.path());

        let mut session = store.create(work_dir.path(), "test/model").unwrap();
        let messages = vec![
            Message::user("hello world"),
            Message::assistant(vec![], vec![]),
        ];
        session.save(&messages).unwrap();

        let loaded = store.load(work_dir.path(), session.id()).unwrap();
        assert_eq!(loaded.state.model, "test/model");
        assert_eq!(loaded.state.title.as_deref(), Some("hello world"));
        assert_eq!(loaded.messages.len(), 2);
        assert_eq!(loaded.messages[0].text(), "hello world");

        let listed = store.list(work_dir.path()).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, session.id());

        let latest = store.latest(work_dir.path()).unwrap().unwrap();
        assert_eq!(latest.id(), session.id());
    }

    #[test]
    fn list_is_empty_for_unknown_workdir() {
        let root = tempfile::tempdir().unwrap();
        let work_dir = tempfile::tempdir().unwrap();
        let store = SessionStore::with_root(root.path());
        assert!(store.list(work_dir.path()).unwrap().is_empty());
        assert!(store.latest(work_dir.path()).unwrap().is_none());
    }

    #[test]
    fn rename_rejects_a_blank_title_and_a_custom_title_survives_later_saves() {
        let root = tempfile::tempdir().unwrap();
        let work_dir = tempfile::tempdir().unwrap();
        let store = SessionStore::with_root(root.path());
        let mut session = store.create(work_dir.path(), "test/model").unwrap();
        let id = session.id().to_string();
        session.save(&[Message::user("hello world")]).unwrap();

        let blank = store.rename(work_dir.path(), &id, "   ").unwrap_err();
        assert!(
            blank.to_string().contains("Session title cannot be empty"),
            "{blank}"
        );
        let unchanged = store.load(work_dir.path(), &id).unwrap();
        assert_eq!(unchanged.state.title.as_deref(), Some("hello world"));
        assert!(!unchanged.state.is_custom_title);

        store.rename(work_dir.path(), &id, " Keep me ").unwrap();
        let mut renamed = store.load(work_dir.path(), &id).unwrap();
        assert_eq!(renamed.state.title.as_deref(), Some("Keep me"));
        assert!(renamed.state.is_custom_title);
        renamed
            .save(&[Message::user("a different first prompt")])
            .unwrap();
        let reloaded = store.load(work_dir.path(), &id).unwrap();
        assert_eq!(reloaded.state.title.as_deref(), Some("Keep me"));
        assert_eq!(reloaded.messages[0].text(), "a different first prompt");
    }

    #[test]
    fn delete_removes_the_session_and_ignores_a_missing_one() {
        let root = tempfile::tempdir().unwrap();
        let work_dir = tempfile::tempdir().unwrap();
        let store = SessionStore::with_root(root.path());
        let session = store.create(work_dir.path(), "test/model").unwrap();
        let id = session.id().to_string();

        store.delete(work_dir.path(), &id).unwrap();
        assert!(store.load(work_dir.path(), &id).is_err());
        assert!(store.list(work_dir.path()).unwrap().is_empty());
        store.delete(work_dir.path(), &id).unwrap();
    }

    #[test]
    fn fork_copies_messages_and_leaves_the_source_unchanged() {
        let root = tempfile::tempdir().unwrap();
        let work_dir = tempfile::tempdir().unwrap();
        let store = SessionStore::with_root(root.path());
        let mut source = store.create(work_dir.path(), "test/model").unwrap();
        let source_id = source.id().to_string();
        let messages = vec![
            Message::user("original prompt"),
            Message::assistant(vec![], vec![]),
        ];
        source.save(&messages).unwrap();
        store
            .rename(work_dir.path(), &source_id, "Original")
            .unwrap();

        let forked = store.fork(work_dir.path(), &source_id, "forked-1").unwrap();
        assert_eq!(forked.id(), "forked-1");
        assert_eq!(
            forked.state.forked_from.as_deref(),
            Some(source_id.as_str())
        );
        assert_eq!(forked.state.title.as_deref(), Some("Original"));
        assert!(forked.state.is_custom_title);
        assert_eq!(forked.messages.len(), 2);
        assert_eq!(forked.messages[0].text(), "original prompt");

        let source_after = store.load(work_dir.path(), &source_id).unwrap();
        assert_eq!(source_after.id(), source_id);
        assert_eq!(source_after.state.title.as_deref(), Some("Original"));
        assert!(source_after.state.forked_from.is_none());
        assert_eq!(source_after.messages.len(), 2);
        assert_eq!(source_after.messages[0].text(), "original prompt");

        let again = store
            .fork(work_dir.path(), &source_id, "forked-1")
            .unwrap_err();
        assert!(again.to_string().contains("already exists"), "{again}");
        let listed = store.list(work_dir.path()).unwrap();
        assert_eq!(listed.len(), 2);
    }

    #[test]
    fn controls_reload_and_a_worktree_fork_keeps_its_metadata() {
        let root = tempfile::tempdir().unwrap();
        let work_dir = tempfile::tempdir().unwrap();
        let tree = tempfile::tempdir().unwrap();
        let store = SessionStore::with_root(root.path());
        let mut session = store.create(work_dir.path(), "script").unwrap();
        let id = session.id().to_string();
        assert_eq!(session.state.thinking, "off");
        assert!(session.state.permission.is_none());
        assert!(!session.state.plan_mode);
        assert!(session.state.desktop_worktree.is_none());

        session.state.apply_model("script-ask").unwrap();
        session.state.apply_thinking(" high ").unwrap();
        session.state.apply_permission(" yolo ").unwrap();
        session.state.plan_mode = true;
        let messages = session.messages.clone();
        session.save(&messages).unwrap();

        let mut loaded = store.load(work_dir.path(), &id).unwrap();
        assert_eq!(loaded.state.model, "script-ask");
        assert_eq!(loaded.state.thinking, "high");
        assert_eq!(loaded.state.permission.as_deref(), Some("yolo"));
        assert!(loaded.state.plan_mode);
        assert!(loaded.state.apply_model("  ").is_err());
        assert!(loaded.state.apply_thinking(" ").is_err());
        assert!(loaded.state.apply_permission("ask").is_err());
        assert_eq!(loaded.state.model, "script-ask");
        assert_eq!(loaded.state.thinking, "high");
        assert_eq!(loaded.state.permission.as_deref(), Some("yolo"));

        let worktree = DesktopWorktree {
            branch: "feature/rust".to_string(),
            path: tree.path().display().to_string(),
            source_session_id: id.clone(),
        };
        let forked = store
            .fork_into(
                work_dir.path(),
                &id,
                tree.path(),
                "forked-wt",
                Some("tree"),
                Some(worktree.clone()),
            )
            .unwrap();
        assert_eq!(forked.state.desktop_worktree.as_ref(), Some(&worktree));
        assert_eq!(forked.state.model, "script-ask");
        assert_eq!(forked.state.thinking, "high");
        assert_eq!(forked.state.permission.as_deref(), Some("yolo"));
        assert!(forked.state.plan_mode);
        let source = store.load(work_dir.path(), &id).unwrap();
        assert!(source.state.desktop_worktree.is_none());

        let plain = store.fork(work_dir.path(), &id, "plain-fork").unwrap();
        assert!(plain.state.desktop_worktree.is_none());
        assert_eq!(plain.state.permission.as_deref(), Some("yolo"));

        let legacy_dir = store
            .directory_of(&source.state)
            .parent()
            .unwrap()
            .join("legacy-1");
        std::fs::create_dir_all(&legacy_dir).unwrap();
        std::fs::write(
            legacy_dir.join("state.json"),
            r#"{
                "id": "legacy-1",
                "workDir": "E:/old",
                "model": "script",
                "createdAt": "2020-01-01T00:00:00.000Z",
                "updatedAt": "2020-01-01T00:00:00.000Z"
            }"#,
        )
        .unwrap();
        let legacy = store.load(work_dir.path(), "legacy-1").unwrap();
        assert_eq!(legacy.state.model, "script");
        assert_eq!(legacy.state.thinking, "off");
        assert!(legacy.state.permission.is_none());
        assert!(!legacy.state.plan_mode);
        assert!(legacy.state.desktop_worktree.is_none());
    }

    #[test]
    fn rejects_path_traversal_session_ids() {
        let root = tempfile::tempdir().unwrap();
        let work_dir = tempfile::tempdir().unwrap();
        let store = SessionStore::with_root(root.path());
        for bad in [
            "",
            ".",
            "..",
            "../../important",
            "a/b",
            r"a\b",
            "a:b",
            "id\0x",
        ] {
            assert!(store.load(work_dir.path(), bad).is_err(), "load `{bad}`");
            assert!(
                store.delete(work_dir.path(), bad).is_err(),
                "delete `{bad}`"
            );
            assert!(
                store
                    .fork_into(work_dir.path(), "valid", work_dir.path(), bad, None, None)
                    .is_err(),
                "fork target `{bad}`"
            );
        }
    }

    #[test]
    fn rejects_mismatched_state_id_on_load_and_list() {
        let root = tempfile::tempdir().unwrap();
        let work_dir = tempfile::tempdir().unwrap();
        let store = SessionStore::with_root(root.path());
        let session = store.create(work_dir.path(), "m").unwrap();
        let state_path = session.dir.join(STATE_FILE);
        let mut tampered = session.state.clone();
        tampered.id = "different-id".to_string();
        std::fs::write(&state_path, serde_json::to_string(&tampered).unwrap()).unwrap();

        assert!(store.load(work_dir.path(), &session.state.id).is_err());
        assert!(store.list(work_dir.path()).unwrap().is_empty());
    }

    #[test]
    fn load_rename_delete_fallback_across_buckets_and_strip_attachment_title() {
        let root = tempfile::tempdir().unwrap();
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let store = SessionStore::with_root(root.path());

        let mut session = store.create(dir_a.path(), "m").unwrap();
        let id = session.id().to_string();
        let msg = Message::user(
            "<attached_document name=\"spec.pdf\" format=\"PDF\">\nHuge PDF text\n</attached_document>\n\n帮我总结要点",
        );
        session.save(&[msg]).unwrap();
        assert_eq!(session.state.title.as_deref(), Some("帮我总结要点"));

        // Attachment-only prompt derives `[附件] <name>` instead of `<attached_document...`.
        let mut att_only = store.create(dir_a.path(), "m").unwrap();
        att_only
            .save(&[Message::user(
                "<attached_file name=\"report.csv\">\na,b\n1,2\n</attached_file>",
            )])
            .unwrap();
        assert_eq!(att_only.state.title.as_deref(), Some("[附件] report.csv"));

        // Passing a different work_dir still resolves via `find_dir_by_id` for load, rename, and delete!
        let loaded = store.load(dir_b.path(), &id).unwrap();
        assert_eq!(loaded.id(), id);
        store.rename(dir_b.path(), &id, "跨目录重命名").unwrap();
        assert_eq!(
            store
                .load(dir_a.path(), &id)
                .unwrap()
                .state
                .title
                .as_deref(),
            Some("跨目录重命名")
        );
        store.delete(dir_b.path(), &id).unwrap();
        assert!(store.load(dir_a.path(), &id).is_err());
    }
}
