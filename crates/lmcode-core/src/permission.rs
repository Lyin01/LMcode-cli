//! Permission helpers — sensitive-path detection and session approval memory.
//!
//! The decision chain lives in [`crate::permission_chain`]. Sensitive files
//! (`.env`, cloud credentials, SSH private keys) are rejected by the file
//! tools themselves, in every mode including yolo. `.git` paths are not
//! sensitive files; the chain asks about them unless the mode is yolo.

use std::collections::HashSet;

/// Sensitive file names that always require confirmation.
const SENSITIVE_NAMES: &[&str] = &[
    ".npmrc",
    ".netrc",
    ".pgpass",
    "credentials",
    "id_rsa",
    "id_ed25519",
];

/// Strip a leading Windows drive prefix (`C:`, `E:`) from a path segment so
/// drive-relative paths like `C:.env` or `E:.git/hooks/pre-commit` do not lose
/// their filename when stripping NTFS Alternate Data Streams (`:stream`).
fn strip_windows_drive_prefix(segment: &str) -> &str {
    let b = segment.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        &segment[2..]
    } else {
        segment
    }
}

/// Strip Windows NTFS Alternate Data Stream suffixes (`:stream` / `::$DATA`)
/// when `:` appears after the first character, then trim trailing Windows
/// ignored spaces and dots.
pub(crate) fn canonical_segment(segment: &str) -> &str {
    let after_drive = strip_windows_drive_prefix(segment);
    let without_ads = match after_drive.find(':') {
        Some(idx) if idx > 0 => &after_drive[..idx],
        _ => after_drive,
    };
    without_ads.trim_end_matches([' ', '.'])
}

/// Whether a path refers to a sensitive file (credentials, keys, VCS metadata).
pub fn is_sensitive_path(path: &str) -> bool {
    let normalized = path.to_lowercase().replace('\\', "/");
    let raw_name = normalized.rsplit('/').next().unwrap_or(&normalized);
    let name = canonical_segment(raw_name);

    if name == ".env" || name.starts_with(".env.") {
        return true;
    }
    if SENSITIVE_NAMES.contains(&name) {
        return true;
    }
    if name.starts_with("id_rsa.") || name.starts_with("id_ed25519.") {
        return true;
    }
    if name.ends_with(".pem") || name.ends_with(".key") {
        return true;
    }
    // Git control paths (any `.git` path segment, including Windows ADS/dot forms).
    if normalized
        .split('/')
        .any(|segment| canonical_segment(segment) == ".git")
    {
        return true;
    }
    false
}

/// File access declared by a tool, in the shape the permission chain consumes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileAccess {
    pub path: String,
    pub operation: FileOperation,
    pub recursive: bool,
}

/// What a tool said it will do with [`FileAccess::path`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileOperation {
    Read,
    Write,
    ReadWrite,
    Search,
}

impl FileOperation {
    pub fn is_write(self) -> bool {
        matches!(self, Self::Write | Self::ReadWrite)
    }
}

impl FileAccess {
    pub fn new(path: impl Into<String>, operation: FileOperation) -> Self {
        Self {
            path: path.into(),
            operation,
            recursive: matches!(operation, FileOperation::Search),
        }
    }
}

/// Strip Windows verbatim prefix (`\\?\` / `\\?\UNC\`).
fn strip_windows_verbatim(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        path.to_string()
    }
}

const MAX_SYMLINK_DEPTH: usize = 40;

/// Resolve symlinks and `..` components accurately even when the leaf or
/// intermediate suffix does not yet exist on disk.
///
/// Walks component-by-component left-to-right so `<cwd>/sym_outside/nonexistent/../evil`
/// resolves `sym_outside` first (never letting lexical `..` bypass a symlink),
/// and follows dangling leaf symlinks via `read_link` so a dangling link to
/// `.env` or `/etc/passwd` cannot escape sensitive-file or sandbox checks.
pub fn canonicalize_for_containment(path: &str) -> String {
    let mut visited = HashSet::new();
    canonicalize_for_containment_inner(path, 0, &mut visited)
}

fn canonicalize_for_containment_inner(
    path: &str,
    depth: usize,
    visited: &mut HashSet<std::path::PathBuf>,
) -> String {
    let candidate = std::path::Path::new(path);
    if let Ok(canon) = std::fs::canonicalize(candidate) {
        return strip_windows_verbatim(&canon.to_string_lossy());
    }

    let mut current = std::path::PathBuf::new();
    let mut resolved_existing = false;
    for component in candidate.components() {
        match component {
            std::path::Component::Prefix(prefix) => {
                current.push(prefix.as_os_str());
            }
            std::path::Component::RootDir => {
                current.push(component.as_os_str());
            }
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if current.exists()
                    && let Ok(canon) = std::fs::canonicalize(&current)
                {
                    current =
                        std::path::PathBuf::from(strip_windows_verbatim(&canon.to_string_lossy()));
                    resolved_existing = true;
                }
                if !current.pop() {
                    current.push("..");
                }
            }
            std::path::Component::Normal(part) => {
                current.push(part);
                if let Ok(canon) = std::fs::canonicalize(&current) {
                    current =
                        std::path::PathBuf::from(strip_windows_verbatim(&canon.to_string_lossy()));
                    resolved_existing = true;
                } else if let Ok(meta) = std::fs::symlink_metadata(&current)
                    && meta.file_type().is_symlink()
                    && let Ok(link_target) = std::fs::read_link(&current)
                    && depth < MAX_SYMLINK_DEPTH
                    && visited.insert(current.clone())
                {
                    // Dangling symlink: resolve its target relative to parent so
                    // containment and sensitive-file checks inspect the real target,
                    // while guarding against cyclic symlink chains.
                    let link_key = current.clone();
                    let target_path = if link_target.is_absolute() {
                        link_target
                    } else {
                        current
                            .parent()
                            .map(|p| p.join(&link_target))
                            .unwrap_or(link_target)
                    };
                    let resolved = canonicalize_for_containment_inner(
                        &target_path.to_string_lossy(),
                        depth + 1,
                        visited,
                    );
                    visited.remove(&link_key);
                    current = std::path::PathBuf::from(resolved);
                    resolved_existing = true;
                }
            }
        }
    }

    if resolved_existing || !current.as_os_str().is_empty() {
        strip_windows_verbatim(&current.to_string_lossy())
    } else {
        path.to_string()
    }
}

/// Tool-layer rejection message. `None` when the path is not a sensitive file.
///
/// Matches `resolvePathAccess` in `tools/policies/path-access.ts`: there is
/// no approval channel for these paths, including yolo. Checks both the raw
/// path and its symlink/canonical target so symlinks to `.env` / SSH keys
/// cannot bypass secret protection.
pub fn sensitive_file_block(path: &str) -> Option<String> {
    let canonical = canonicalize_for_containment(path);
    if !is_sensitive_file(path) && !is_sensitive_file(&canonical) {
        return None;
    }
    Some(format!(
        "\"{path}\" matches a sensitive-file pattern (env / credential / SSH key). \
         Access is blocked to protect secrets."
    ))
}

/// Resolve `path` against `cwd` before applying sensitive-file protection so
/// relative paths or symlinks inside a different working directory cannot
/// bypass secret blocking.
pub fn sensitive_file_block_in(path: &str, cwd: &std::path::Path) -> Option<String> {
    if let Some(blocked) = sensitive_file_block(path) {
        return Some(blocked);
    }
    let resolved = if std::path::Path::new(path).is_absolute() {
        std::path::PathBuf::from(path)
    } else {
        cwd.join(path)
    };
    let resolved_str = resolved.to_string_lossy();
    let canonical = canonicalize_for_containment(&resolved_str);
    if is_sensitive_file(&resolved_str) || is_sensitive_file(&canonical) {
        return Some(format!(
            "\"{path}\" matches a sensitive-file pattern (env / credential / SSH key). \
             Access is blocked to protect secrets."
        ));
    }
    None
}

/// `tools/policies/sensitive.ts` — narrower than [`is_sensitive_path`].
///
/// `.env.example` and public keys are allowed. `.git` is not a sensitive
/// file; git control paths have their own ask policy.
pub fn is_sensitive_file(path: &str) -> bool {
    const BASENAMES: &[&str] = &[".env", "id_rsa", "id_ed25519", "id_ecdsa", "credentials"];
    const PREFIXES: &[&str] = &["id_rsa", "id_ed25519", "id_ecdsa", "credentials"];
    const DOT_SUFFIXES: &[&str] = &[
        ".bak",
        ".backup",
        ".copy",
        ".disabled",
        ".key",
        ".old",
        ".orig",
        ".pem",
        ".save",
        ".tmp",
    ];
    const EXEMPT: &[&str] = &[".env.example", ".env.sample", ".env.template"];
    const PUBLIC_KEYS: &[&str] = &["id_rsa.pub", "id_ed25519.pub", "id_ecdsa.pub"];

    let name = canonical_segment(basename(path)).to_lowercase();
    if EXEMPT.contains(&name.as_str()) || PUBLIC_KEYS.contains(&name.as_str()) {
        return false;
    }
    if BASENAMES.contains(&name.as_str()) || name.starts_with(".env.") {
        return true;
    }
    for prefix in PREFIXES {
        if name.len() > prefix.len() && name.starts_with(prefix) {
            let suffix = &name[prefix.len()..];
            let next = suffix.chars().next().unwrap_or('\0');
            if next == '-' || next == '_' || (next == '.' && DOT_SUFFIXES.contains(&suffix)) {
                return true;
            }
        }
    }
    let comparable = path
        .replace('\\', "/")
        .split('/')
        .map(canonical_segment)
        .collect::<Vec<_>>()
        .join("/")
        .to_lowercase();
    for suffix in [".aws/credentials", ".gcp/credentials"] {
        if comparable == suffix
            || comparable.starts_with(&format!("{suffix}/"))
            || comparable.ends_with(&format!("/{suffix}"))
            || comparable.contains(&format!("/{suffix}/"))
        {
            return true;
        }
    }
    false
}

fn basename(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// Whether a tool call's arguments point at a sensitive path (checked for the
/// common path-parameter names used across the tool set).
pub fn call_touches_sensitive_path(arguments: &serde_json::Value) -> bool {
    for key in ["path", "file_path", "filePath"] {
        if let Some(path) = arguments.get(key).and_then(|value| value.as_str())
            && is_sensitive_path(path)
        {
            return true;
        }
    }
    false
}

/// Remembers tool calls the user approved during this session so identical
/// calls are not re-prompted (mirrors `session-approval-history.ts`).
#[derive(Debug, Default)]
pub struct SessionApprovals {
    approved: HashSet<String>,
}

impl SessionApprovals {
    pub fn is_approved(&self, tool_name: &str, arguments: &str) -> bool {
        self.approved.contains(&approval_key(tool_name, arguments))
    }

    pub fn record(&mut self, tool_name: &str, arguments: &str) {
        self.approved.insert(approval_key(tool_name, arguments));
    }

    pub fn clear(&mut self) {
        self.approved.clear();
    }
}

fn approval_key(tool_name: &str, arguments: &str) -> String {
    format!("{tool_name}:{:016x}", fnv1a(arguments))
}

fn fnv1a(input: &str) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in input.bytes() {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_sensitive_paths() {
        for path in [
            ".env",
            ".env.local",
            "config/.env.production",
            "secrets/id_rsa",
            "keys/server.pem",
            "certs/tls.key",
            ".git/config",
            "repo/.git/hooks/pre-commit",
            "/home/user/.npmrc",
            "C:\\Users\\me\\.netrc",
        ] {
            assert!(is_sensitive_path(path), "expected sensitive: {path}");
        }
    }

    #[test]
    fn sensitive_file_block_matches_the_tool_layer_contract() {
        let blocked = sensitive_file_block(".env").unwrap();
        assert!(blocked.contains("sensitive-file pattern"));
        assert!(blocked.contains("Access is blocked to protect secrets."));
        assert!(is_sensitive_file(".env.local"));
        assert!(is_sensitive_file("secrets/id_rsa"));
        assert!(is_sensitive_file("keys/id_ed25519.bak"));
        assert!(is_sensitive_file("C:/Users/me/.aws/credentials"));
        assert!(is_sensitive_file(".env "));
        assert!(is_sensitive_file(".env::$DATA"));
        assert!(is_sensitive_file("secrets/id_rsa::$DATA"));
        assert!(is_sensitive_file(".env:hidden"));
        assert!(is_sensitive_path("repo/.git::$DATA/config"));
        assert!(is_sensitive_path("repo/.git./config"));
        assert!(!is_sensitive_file(".env.example"));
        assert!(!is_sensitive_file(".env.sample"));
        assert!(!is_sensitive_file("id_rsa.pub"));
        assert!(!is_sensitive_file("credentials.json"));
        assert!(!is_sensitive_file("repo/.git/config"));
        assert!(sensitive_file_block("src/main.rs").is_none());
    }

    #[test]
    fn allows_ordinary_paths() {
        for path in [
            "src/main.rs",
            "README.md",
            ".gitignore",
            "env.rs",
            "keynote.md",
            "target/.gitkeep",
        ] {
            assert!(!is_sensitive_path(path), "expected safe: {path}");
        }
    }

    #[test]
    fn detects_sensitive_arguments() {
        assert!(call_touches_sensitive_path(
            &serde_json::json!({"path": ".env"})
        ));
        assert!(call_touches_sensitive_path(
            &serde_json::json!({"file_path": "deploy/id_rsa"})
        ));
        assert!(!call_touches_sensitive_path(
            &serde_json::json!({"path": "src/lib.rs"})
        ));
        assert!(!call_touches_sensitive_path(
            &serde_json::json!({"command": "echo .env"})
        ));
    }

    #[test]
    fn session_approvals_memoize_by_tool_and_arguments() {
        let mut approvals = SessionApprovals::default();
        assert!(!approvals.is_approved("Bash", "{\"command\":\"ls\"}"));
        approvals.record("Bash", "{\"command\":\"ls\"}");
        assert!(approvals.is_approved("Bash", "{\"command\":\"ls\"}"));
        assert!(!approvals.is_approved("Bash", "{\"command\":\"rm -rf /\"}"));
        assert!(!approvals.is_approved("Read", "{\"command\":\"ls\"}"));
        approvals.clear();
        assert!(!approvals.is_approved("Bash", "{\"command\":\"ls\"}"));
    }

    #[test]
    fn sensitive_file_block_in_resolves_relative_paths_against_explicit_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("sub");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(dir.path().join(".env"), "SECRET=1").unwrap();
        assert!(sensitive_file_block_in(".env", dir.path()).is_some());
        assert!(sensitive_file_block_in("../.env", &nested).is_some());
        assert!(sensitive_file_block_in("src/main.rs", dir.path()).is_none());
    }

    #[test]
    fn canonicalize_for_containment_bounds_cyclic_symlinks_without_overflow() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("loop_a");
        let b = dir.path().join("loop_b");
        #[cfg(unix)]
        let created = std::os::unix::fs::symlink(&b, &a).is_ok()
            && std::os::unix::fs::symlink(&a, &b).is_ok();
        #[cfg(windows)]
        let created = std::os::windows::fs::symlink_file(&b, &a).is_ok()
            && std::os::windows::fs::symlink_file(&a, &b).is_ok();
        if created {
            // Must terminate cleanly instead of recursing infinitely and overflowing the stack.
            let resolved = canonicalize_for_containment(&a.to_string_lossy());
            assert!(!resolved.is_empty());
        }
    }
}
