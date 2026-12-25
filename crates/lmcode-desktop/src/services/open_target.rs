//! Clickable local file, directory, and web URL detection for Assistant Markdown messages.
//!
//! Converts:
//! - Inline backtick local paths (e.g. `` `E:/06-项目代码/pelican-bike-ride/` ``, `` `index.html` ``,
//!   `` `src/main.rs:42` ``) and backtick URLs (`` `https://...` ``)
//! - Bare `https://` / `http://` URLs and bare Windows absolute paths outside backticks
//!
//! Converts all of the above into clickable Markdown links while leaving fenced code blocks
//! and existing `[...](...)` links untouched. Strictly blocks UNC/SMB remote paths (including
//! mixed slashes `/\`, `\/`), Windows device prefixes (`\\?\`, `\\.\`), and
//! `javascript:`/`data:`/`vbscript:` schemes.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

pub const LOCAL_LINK_SCHEME: &str = "lmcode-open://";

const LATIN_ABBREVIATIONS: &[&str] = &[
    "e.g", "e.g.", "i.e", "i.e.", "etc", "etc.", "vs", "vs.", "cf", "cf.", "fig", "fig.", "eq",
    "eq.", "nb", "nb.", "aka", "wrt",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkTarget {
    ExternalUrl(String),
    LocalPath(PathBuf),
    Unsupported(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferencedPath {
    pub path: PathBuf,
    pub is_dir: bool,
}

#[derive(Debug, Clone)]
pub struct LinkifiedMarkdown {
    pub markdown: String,
    /// Deduplicated existing local files/directories referenced in the message (max 4),
    /// precomputed once off the render hot path.
    pub referenced_paths: Vec<ReferencedPath>,
}

/// Transform inline local paths & bare URLs into clickable Markdown links while leaving
/// fenced code blocks and existing Markdown links untouched.
pub fn linkify_local_paths(raw: &str, work_dir: &Path) -> LinkifiedMarkdown {
    // Prevent raw LLM prose from smuggling our internal scheme directly.
    let sanitized;
    let source = if raw.to_ascii_lowercase().contains(LOCAL_LINK_SCHEME) {
        sanitized = sanitize_internal_scheme(raw);
        sanitized.as_str()
    } else {
        raw
    };

    let mut out = String::with_capacity(source.len() + 64);
    let mut mentioned_dirs: Vec<PathBuf> = Vec::new();
    let mut referenced_paths: Vec<ReferencedPath> = Vec::new();
    let mut seen_ref_keys: HashSet<String> = HashSet::new();
    let mut exists_cache: HashMap<PathBuf, bool> = HashMap::new();

    let mut in_fence = false;
    let mut fence_char: u8 = 0;
    let mut fence_len: usize = 0;

    for segment in source.split_inclusive('\n') {
        let trimmed = segment.trim_start();
        if let Some((ch, count)) = fence_delimiter(trimmed) {
            if !in_fence {
                in_fence = true;
                fence_char = ch;
                fence_len = count;
                out.push_str(segment);
                continue;
            } else if ch == fence_char && count >= fence_len && trimmed[count..].trim().is_empty() {
                in_fence = false;
                out.push_str(segment);
                continue;
            }
        }

        if in_fence {
            out.push_str(segment);
            continue;
        }

        linkify_line(
            segment,
            work_dir,
            &mut mentioned_dirs,
            &mut referenced_paths,
            &mut seen_ref_keys,
            &mut exists_cache,
            &mut out,
        );
    }

    LinkifiedMarkdown {
        markdown: out,
        referenced_paths,
    }
}

fn sanitize_internal_scheme(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    while let Some(pos) = lower[i..].find(LOCAL_LINK_SCHEME) {
        let abs = i + pos;
        out.push_str(&raw[i..abs]);
        out.push_str("blocked://");
        i = abs + LOCAL_LINK_SCHEME.len();
    }
    out.push_str(&raw[i..]);
    out
}

fn fence_delimiter(trimmed: &str) -> Option<(u8, usize)> {
    let first = *trimmed.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let count = trimmed.bytes().take_while(|&b| b == first).count();
    if count >= 3 {
        if first == b'`' && trimmed[count..].contains('`') {
            return None;
        }
        Some((first, count))
    } else {
        None
    }
}

/// Find byte ranges `[start, end)` of existing Markdown inline/reference links `[...](...)`
/// and `[...][...]` on a line so we NEVER nest links inside existing link labels or URLs.
fn find_existing_link_ranges(line: &str) -> Vec<(usize, usize)> {
    let bytes = line.as_bytes();
    let mut ranges = Vec::new();
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'`' {
            let run = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            i += run;
            while i < bytes.len() {
                if bytes[i] == b'`' {
                    let close = bytes[i..].iter().take_while(|&&b| b == b'`').count();
                    i += close;
                    if close == run {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            continue;
        }

        if bytes[i] == b'[' {
            let start = i;
            let mut depth = 1usize;
            let mut j = i + 1;
            while j < bytes.len() && depth > 0 {
                if bytes[j] == b'\\' && j + 1 < bytes.len() {
                    j += 2;
                    continue;
                }
                if bytes[j] == b'`' {
                    let run = bytes[j..].iter().take_while(|&&b| b == b'`').count();
                    j += run;
                    while j < bytes.len() {
                        if bytes[j] == b'`' {
                            let close = bytes[j..].iter().take_while(|&&b| b == b'`').count();
                            j += close;
                            if close == run {
                                break;
                            }
                        } else {
                            j += 1;
                        }
                    }
                    continue;
                }
                match bytes[j] {
                    b'[' => depth += 1,
                    b']' => depth -= 1,
                    _ => {}
                }
                j += 1;
            }
            if depth == 0 && j < bytes.len() {
                if bytes[j] == b'(' {
                    let mut pdepth = 1usize;
                    let mut k = j + 1;
                    while k < bytes.len() && pdepth > 0 {
                        if bytes[k] == b'\\' && k + 1 < bytes.len() {
                            k += 2;
                            continue;
                        }
                        match bytes[k] {
                            b'(' => pdepth += 1,
                            b')' => pdepth -= 1,
                            _ => {}
                        }
                        k += 1;
                    }
                    if pdepth == 0 {
                        ranges.push((start, k));
                        i = k;
                        continue;
                    }
                } else if bytes[j] == b'[' {
                    let mut k = j + 1;
                    while k < bytes.len() && bytes[k] != b']' {
                        k += 1;
                    }
                    if k < bytes.len() {
                        ranges.push((start, k + 1));
                        i = k + 1;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }

    ranges
}

fn inside_ranges(pos: usize, ranges: &[(usize, usize)]) -> Option<usize> {
    for &(s, e) in ranges {
        if pos >= s && pos < e {
            return Some(e);
        }
    }
    None
}

fn linkify_line(
    line: &str,
    work_dir: &Path,
    mentioned_dirs: &mut Vec<PathBuf>,
    referenced_paths: &mut Vec<ReferencedPath>,
    seen_ref_keys: &mut HashSet<String>,
    exists_cache: &mut HashMap<PathBuf, bool>,
    out: &mut String,
) {
    let link_ranges = find_existing_link_ranges(line);
    let bytes = line.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        // Leave existing Markdown links `[...](...)` / `[...][...]` completely untouched.
        if let Some(end) = inside_ranges(i, &link_ranges) {
            out.push_str(&line[i..end]);
            i = end;
            continue;
        }

        if bytes[i] == b'`' {
            let tick_start = i;
            let tick_len = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            i += tick_len;

            let mut close_pos = None;
            let mut scan = i;
            while scan < bytes.len() {
                if bytes[scan] == b'`' {
                    let run = bytes[scan..].iter().take_while(|&&b| b == b'`').count();
                    if run == tick_len {
                        close_pos = Some(scan);
                        break;
                    }
                    scan += run;
                } else {
                    scan += 1;
                }
            }

            let Some(end_content) = close_pos else {
                out.push_str(&line[tick_start..]);
                return;
            };

            let content = &line[i..end_content];
            let after_ticks = end_content + tick_len;
            let raw_span = &line[tick_start..after_ticks];

            if tick_len == 1 {
                let trimmed = content.trim();
                if is_safe_http_url(trimmed) && !trimmed.chars().any(char::is_whitespace) {
                    out.push('[');
                    out.push_str(raw_span);
                    out.push_str("](");
                    out.push_str(trimmed);
                    out.push(')');
                } else if let Some(resolved) =
                    resolve_inline_code_path(content, work_dir, mentioned_dirs, exists_cache)
                {
                    record_mentioned_dir(&resolved, mentioned_dirs);
                    record_referenced_path(&resolved, referenced_paths, seen_ref_keys);
                    let encoded = percent_encode_path(&resolved.to_string_lossy());
                    out.push('[');
                    out.push_str(raw_span);
                    out.push_str("](");
                    out.push_str(LOCAL_LINK_SCHEME);
                    out.push_str(&encoded);
                    out.push(')');
                } else {
                    out.push_str(raw_span);
                }
            } else {
                out.push_str(raw_span);
            }

            i = after_ticks;
            continue;
        }

        // Plain prose chunk up to the next backtick or existing Markdown link start.
        let mut next_stop = bytes.len();
        if let Some(off) = line[i..].find('`') {
            next_stop = next_stop.min(i + off);
        }
        for &(s, _) in &link_ranges {
            if s > i {
                next_stop = next_stop.min(s);
                break;
            }
        }

        linkify_plain_prose(
            &line[i..next_stop],
            mentioned_dirs,
            referenced_paths,
            seen_ref_keys,
            out,
        );
        i = next_stop;
    }
}

/// Detect bare `https://` / `http://` URLs and bare Windows absolute paths (`C:\...`, `E:/...`)
/// in plain prose outside backticks and Markdown links.
fn linkify_plain_prose(
    chunk: &str,
    mentioned_dirs: &mut Vec<PathBuf>,
    referenced_paths: &mut Vec<ReferencedPath>,
    seen_ref_keys: &mut HashSet<String>,
    out: &mut String,
) {
    let bytes = chunk.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        // 1. Bare http:// or https:// URL
        let rem = &chunk[i..];
        let at_word_boundary = i == 0
            || !chunk[..i]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        let rem_bytes = rem.as_bytes();
        let is_bare_http = rem_bytes
            .get(..8)
            .is_some_and(|b| b.eq_ignore_ascii_case(b"https://"))
            || rem_bytes
                .get(..7)
                .is_some_and(|b| b.eq_ignore_ascii_case(b"http://"));
        if at_word_boundary && is_bare_http {
            let end = scan_bare_url_end(rem);
            if end > 8 {
                let url = &rem[..end];
                out.push('[');
                out.push_str(url);
                out.push_str("](");
                out.push_str(url);
                out.push(')');
                i += end;
                continue;
            }
        }

        // 2. Bare Windows absolute path (`E:/...` or `C:\...`)
        if at_word_boundary && is_windows_drive_path(rem) {
            let end = scan_bare_win_path_end(rem);
            if end >= 4 {
                let raw_path = &rem[..end];
                let clean = strip_line_suffix(raw_path);
                if !is_unsafe_remote_or_unc(clean) {
                    let resolved = normalize_platform_path(clean);
                    if !is_unsafe_remote_or_unc(&resolved.to_string_lossy()) {
                        record_mentioned_dir(&resolved, mentioned_dirs);
                        record_referenced_path(&resolved, referenced_paths, seen_ref_keys);
                        let encoded = percent_encode_path(&resolved.to_string_lossy());
                        out.push('[');
                        out.push('`');
                        out.push_str(raw_path);
                        out.push('`');
                        out.push_str("](");
                        out.push_str(LOCAL_LINK_SCHEME);
                        out.push_str(&encoded);
                        out.push(')');
                        i += end;
                        continue;
                    }
                }
            }
        }

        let ch_len = rem.chars().next().map(char::len_utf8).unwrap_or(1);
        out.push_str(&rem[..ch_len]);
        i += ch_len;
    }
}

fn scan_bare_url_end(s: &str) -> usize {
    let mut end = 0usize;
    let mut open_parens = 0usize;
    for (idx, ch) in s.char_indices() {
        if ch.is_whitespace()
            || matches!(
                ch,
                '<' | '>'
                    | '"'
                    | '\''
                    | '`'
                    | '（'
                    | '）'
                    | '，'
                    | '。'
                    | '；'
                    | '：'
                    | '、'
                    | '】'
                    | '」'
                    | '》'
            )
        {
            break;
        }
        if ch == '(' {
            open_parens += 1;
        } else if ch == ')' {
            if open_parens == 0 {
                break;
            }
            open_parens -= 1;
        }
        end = idx + ch.len_utf8();
    }
    let trimmed = s[..end].trim_end_matches(['.', ',', ';', ':', '!', '?', ']']);
    trimmed.len()
}

fn scan_bare_win_path_end(s: &str) -> usize {
    let mut end = 0usize;
    for (idx, ch) in s.char_indices() {
        if ch.is_whitespace()
            || matches!(
                ch,
                '<' | '>'
                    | '"'
                    | '\''
                    | '`'
                    | '|'
                    | '*'
                    | '?'
                    | '('
                    | ')'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | '（'
                    | '）'
                    | '，'
                    | '。'
                    | '；'
                    | '：'
                    | '、'
                    | '！'
                    | '？'
                    | '【'
                    | '】'
                    | '「'
                    | '」'
                    | '《'
                    | '》'
            )
        {
            break;
        }
        end = idx + ch.len_utf8();
    }
    let trimmed = s[..end].trim_end_matches(['.', ',', ';', '!', '?']);
    trimmed.len()
}

fn record_referenced_path(
    resolved: &Path,
    referenced_paths: &mut Vec<ReferencedPath>,
    seen_ref_keys: &mut HashSet<String>,
) {
    if let Ok(meta) = std::fs::metadata(resolved)
        && referenced_paths.len() < 4
    {
        let key = canonical_dedup_key(resolved);
        if seen_ref_keys.insert(key) {
            referenced_paths.push(ReferencedPath {
                path: resolved.to_path_buf(),
                is_dir: meta.is_dir(),
            });
        }
    }
}

fn record_mentioned_dir(path: &Path, mentioned_dirs: &mut Vec<PathBuf>) {
    let dir = if path.is_dir() {
        Some(path.to_path_buf())
    } else if path.is_file() {
        path.parent().map(Path::to_path_buf)
    } else {
        let s = path.to_string_lossy();
        if s.ends_with('/') || s.ends_with('\\') {
            Some(path.to_path_buf())
        } else {
            path.parent().filter(|p| p.is_dir()).map(Path::to_path_buf)
        }
    };
    if let Some(d) = dir {
        let key = canonical_dedup_key(&d);
        if !mentioned_dirs
            .iter()
            .any(|existing| canonical_dedup_key(existing) == key)
        {
            mentioned_dirs.push(d);
        }
    }
}

fn canonical_dedup_key(path: &Path) -> String {
    let mut norm = path.to_string_lossy().replace('\\', "/");
    while norm.len() > 3 && norm.ends_with('/') {
        norm.pop();
    }
    if cfg!(windows) {
        norm.to_ascii_lowercase()
    } else {
        norm
    }
}

/// Extract a real local file/directory path from a Read/Write/Edit ToolCall's JSON arguments.
pub fn extract_tool_local_path(
    tool_name: &str,
    arguments: &str,
    work_dir: &Path,
) -> Option<PathBuf> {
    let lower = tool_name.to_ascii_lowercase();
    if !(lower.contains("read") || lower.contains("write") || lower.contains("edit")) {
        return None;
    }
    let val = serde_json::from_str::<serde_json::Value>(arguments.trim()).ok()?;
    let raw = ["path", "file_path", "filePath", "target"]
        .iter()
        .find_map(|k| val.get(*k).and_then(|v| v.as_str()))
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let clean = strip_line_suffix(raw);
    if is_unsafe_remote_or_unc(clean) {
        return None;
    }
    let resolved = if is_windows_drive_path(clean) {
        normalize_platform_path(clean)
    } else if clean.starts_with('/') && !cfg!(windows) {
        PathBuf::from(clean)
    } else {
        clean_join(work_dir, clean)
    };
    if is_unsafe_remote_or_unc(&resolved.to_string_lossy()) {
        return None;
    }
    Some(resolved)
}

fn path_exists_cached(path: &Path, cache: &mut HashMap<PathBuf, bool>) -> bool {
    if let Some(&cached) = cache.get(path) {
        return cached;
    }
    let exists = path.exists();
    cache.insert(path.to_path_buf(), exists);
    exists
}

/// Resolve an inline backtick code span into a safe local `PathBuf` when it represents a local path.
fn resolve_inline_code_path(
    raw: &str,
    work_dir: &Path,
    mentioned_dirs: &[PathBuf],
    exists_cache: &mut HashMap<PathBuf, bool>,
) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 512
        || trimmed.contains('\0')
        || trimmed.contains('\n')
        || trimmed.contains('\r')
    {
        return None;
    }

    let candidate_str = strip_line_suffix(trimmed);
    if candidate_str.is_empty() || is_unsafe_remote_or_unc(candidate_str) {
        return None;
    }

    // Explicit `file://` URL inside backticks.
    if candidate_str.to_ascii_lowercase().starts_with("file://") {
        let local = file_url_to_local_path(candidate_str)?;
        return (!is_unsafe_remote_or_unc(&local.to_string_lossy())).then_some(local);
    }

    if has_url_scheme(candidate_str) {
        return None;
    }

    // 1. Windows absolute path (`C:\...` or `E:/...`)
    if is_windows_drive_path(candidate_str) {
        let norm = normalize_platform_path(candidate_str);
        return (!is_unsafe_remote_or_unc(&norm.to_string_lossy())).then_some(norm);
    }

    // 2. Home tilde path (`~/...` or `~\...`)
    if let Some(rest) = candidate_str
        .strip_prefix("~/")
        .or_else(|| candidate_str.strip_prefix("~\\"))
        && let Some(home) = dirs::home_dir()
    {
        let joined = clean_join(&home, rest);
        if path_exists_cached(&joined, exists_cache) {
            return Some(joined);
        }
    }

    // 3. MSYS / Git Bash Windows path (`/c/Users/...`) — ONLY when the target actually exists
    // so API routes like `/v/1/users` or `/r/rust` are never falsely linkified.
    if (cfg!(windows) || is_windows_drive_path(&work_dir.to_string_lossy()))
        && let Some(win_path) = msys_to_windows_path(candidate_str)
        && path_exists_cached(&win_path, exists_cache)
    {
        return Some(win_path);
    }

    // 4. Unix absolute path (`/Users/...`, `/home/...`) — strictly Unix-only to prevent
    // Windows Win32 from probing mixed-slash `/\host/share` via SMB/NTLM!
    #[cfg(not(windows))]
    if candidate_str.starts_with('/') && !is_unsafe_remote_or_unc(candidate_str) {
        let p = PathBuf::from(candidate_str);
        if path_exists_cached(&p, exists_cache)
            || (candidate_str.matches('/').count() >= 2 && !candidate_str.contains(' '))
        {
            return Some(p);
        }
        return None;
    }

    // 5. Relative file or directory path: ONLY linkify when it resolves to a real existing path on disk
    // (either under `work_dir` or under a directory mentioned earlier in the same message!).
    if !looks_like_relative_path(candidate_str) {
        return None;
    }

    let from_work = clean_join(work_dir, candidate_str);
    if !is_unsafe_remote_or_unc(&from_work.to_string_lossy())
        && path_exists_cached(&from_work, exists_cache)
    {
        return Some(from_work);
    }
    for dir in mentioned_dirs.iter().rev() {
        let from_mentioned = clean_join(dir, candidate_str);
        if !is_unsafe_remote_or_unc(&from_mentioned.to_string_lossy())
            && path_exists_cached(&from_mentioned, exists_cache)
        {
            return Some(from_mentioned);
        }
    }

    None
}

/// Resolve any clicked Markdown URI (`lmcode-open://`, `file://`, `https://`, `http://`, or bare local path).
pub fn resolve_markdown_link(uri: &str, work_dir: &Path) -> LinkTarget {
    let trimmed = uri.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return LinkTarget::Unsupported("空链接，无法打开".to_string());
    }

    if let Some(encoded) = strip_prefix_ignore_ascii_case(trimmed, LOCAL_LINK_SCHEME) {
        let decoded = percent_decode(encoded);
        let cleaned = strip_line_suffix(decoded.trim());
        if cleaned.is_empty() || is_unsafe_remote_or_unc(cleaned) {
            return LinkTarget::Unsupported("已拦截不安全的远程/UNC 路径".to_string());
        }
        let norm = normalize_platform_path(cleaned);
        if is_unsafe_remote_or_unc(&norm.to_string_lossy()) {
            return LinkTarget::Unsupported("已拦截不安全的远程/UNC 路径".to_string());
        }
        return LinkTarget::LocalPath(norm);
    }

    if is_safe_http_url(trimmed) {
        return LinkTarget::ExternalUrl(trimmed.to_string());
    }

    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("javascript:")
        || lower.starts_with("vbscript:")
        || lower.starts_with("data:")
        || lower.starts_with("blocked:")
    {
        return LinkTarget::Unsupported("出于安全原因，禁止打开脚本或受限链接".to_string());
    }
    if lower.starts_with("file://") {
        return match file_url_to_local_path(trimmed) {
            Some(p) if !is_unsafe_remote_or_unc(&p.to_string_lossy()) => LinkTarget::LocalPath(p),
            _ => LinkTarget::Unsupported("无效或受限的 file:// 本地路径".to_string()),
        };
    }

    // Bare local path inside a Markdown link `[label](E:/foo/bar.html)` or `[label](docs/foo%20(1).pdf)`
    let decoded = percent_decode(trimmed);
    let cleaned = strip_line_suffix(decoded.trim());
    if cleaned.is_empty() || is_unsafe_remote_or_unc(cleaned) {
        return LinkTarget::Unsupported("已拦截不安全的远程/UNC 路径".to_string());
    }
    if is_windows_drive_path(cleaned) {
        let norm = normalize_platform_path(cleaned);
        if is_unsafe_remote_or_unc(&norm.to_string_lossy()) {
            return LinkTarget::Unsupported("已拦截不安全的远程/UNC 路径".to_string());
        }
        return LinkTarget::LocalPath(norm);
    }
    #[cfg(not(windows))]
    if cleaned.starts_with('/') && !has_url_scheme(cleaned) {
        let p = PathBuf::from(cleaned);
        if p.exists() {
            return LinkTarget::LocalPath(p);
        }
    }
    if !has_url_scheme(cleaned) && !cleaned.starts_with('#') {
        let joined = clean_join(work_dir, cleaned);
        if !is_unsafe_remote_or_unc(&joined.to_string_lossy()) && joined.exists() {
            return LinkTarget::LocalPath(joined);
        }
    }

    LinkTarget::Unsupported(format!("不支持打开该链接: {trimmed}"))
}

fn is_safe_http_url(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://")
}

fn strip_prefix_ignore_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.as_bytes()
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix.as_bytes()))
    {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

fn is_windows_drive_path(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
}

/// Reject UNC/SMB remote paths (including mixed-slash `/\` or `\/`) and Windows device prefixes (`\\?\`, `\\.\`).
pub fn is_unsafe_remote_or_unc(s: &str) -> bool {
    let t = s.trim();
    let b = t.as_bytes();
    if b.len() >= 2 && (b[0] == b'\\' || b[0] == b'/') && (b[1] == b'\\' || b[1] == b'/') {
        return true;
    }
    let norm = t.replace('/', "\\");
    norm.starts_with("\\\\") || norm.starts_with("\\??\\")
}

fn has_url_scheme(s: &str) -> bool {
    if is_windows_drive_path(s) {
        return false;
    }
    if let Some(idx) = s.find(':')
        && idx >= 2
    {
        let scheme = &s[..idx];
        if scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'-' || b == b'.')
            && s[idx + 1..].starts_with("//")
        {
            return true;
        }
        if matches!(
            scheme.to_ascii_lowercase().as_str(),
            "mailto" | "javascript" | "vbscript" | "data" | "tel" | "blocked"
        ) {
            return true;
        }
    }
    false
}

fn looks_like_relative_path(s: &str) -> bool {
    if s.ends_with('.') || s.starts_with('-') || s.starts_with('/') || s.starts_with('\\') {
        return false;
    }
    let lower = s.to_ascii_lowercase();
    if LATIN_ABBREVIATIONS.contains(&lower.as_str()) {
        return false;
    }
    if s.starts_with("./")
        || s.starts_with("../")
        || s.starts_with(".\\")
        || s.starts_with("..\\")
        || s.contains('/')
        || s.contains('\\')
    {
        return true;
    }
    if let Some((stem, ext)) = s.rsplit_once('.') {
        !stem.is_empty()
            && !ext.is_empty()
            && is_known_bare_file_extension(&ext.to_ascii_lowercase())
    } else {
        false
    }
}

/// Restrict bare `name.ext` (without any `/` or `\`) to known file extensions
/// so code identifiers (`self.store`, `app.messages`, `res.ok`, `v0.10.7`)
/// never trigger redundant synchronous `Path::exists()` syscalls.
fn is_known_bare_file_extension(ext: &str) -> bool {
    matches!(
        ext,
        "rs" | "ts"
            | "tsx"
            | "js"
            | "jsx"
            | "mjs"
            | "cjs"
            | "py"
            | "pyi"
            | "go"
            | "java"
            | "kt"
            | "kts"
            | "c"
            | "cc"
            | "cpp"
            | "cxx"
            | "h"
            | "hh"
            | "hpp"
            | "cs"
            | "rb"
            | "php"
            | "swift"
            | "scala"
            | "lua"
            | "zig"
            | "dart"
            | "ex"
            | "exs"
            | "erl"
            | "hs"
            | "ml"
            | "r"
            | "jl"
            | "vue"
            | "svelte"
            | "astro"
            | "html"
            | "htm"
            | "css"
            | "scss"
            | "sass"
            | "less"
            | "xml"
            | "svg"
            | "json"
            | "jsonc"
            | "jsonl"
            | "toml"
            | "yaml"
            | "yml"
            | "ini"
            | "cfg"
            | "conf"
            | "env"
            | "properties"
            | "md"
            | "mdx"
            | "txt"
            | "rst"
            | "adoc"
            | "csv"
            | "tsv"
            | "sql"
            | "graphql"
            | "gql"
            | "proto"
            | "prisma"
            | "sh"
            | "bash"
            | "zsh"
            | "fish"
            | "ps1"
            | "psm1"
            | "bat"
            | "cmd"
            | "nsi"
            | "nsh"
            | "lock"
            | "log"
            | "diff"
            | "patch"
            | "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "webp"
            | "bmp"
            | "ico"
            | "pdf"
            | "doc"
            | "docx"
            | "xls"
            | "xlsx"
            | "ppt"
            | "pptx"
            | "zip"
            | "tar"
            | "gz"
            | "7z"
            | "rar"
            | "wasm"
            | "exe"
            | "dll"
            | "so"
            | "dylib"
            | "pem"
            | "crt"
            | "key"
            | "dockerfile"
            | "makefile"
            | "cmake"
            | "gradle"
            | "tf"
            | "hcl"
            | "nix"
            | "tex"
            | "bib"
            | "ipynb"
    )
}

fn strip_line_suffix(raw: &str) -> &str {
    let s = if let Some(hash_idx) = raw.rfind("#L") {
        let after = &raw[hash_idx + 2..];
        if !after.is_empty()
            && after
                .bytes()
                .all(|b| b.is_ascii_digit() || b == b'-' || b == b'L')
        {
            &raw[..hash_idx]
        } else {
            raw
        }
    } else {
        raw
    };

    let min_colon_pos = if is_windows_drive_path(s) { 2 } else { 0 };
    let mut cur = s;
    for _ in 0..2 {
        if let Some(colon) = cur.rfind(':')
            && colon > min_colon_pos
        {
            let tail = &cur[colon + 1..];
            if !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) {
                cur = &cur[..colon];
                continue;
            }
        }
        break;
    }
    cur
}

fn msys_to_windows_path(s: &str) -> Option<PathBuf> {
    let b = s.as_bytes();
    if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b'/' {
        let drive = (b[1] as char).to_ascii_uppercase();
        let rest = s[3..].replace('/', "\\");
        return Some(PathBuf::from(format!("{drive}:\\{rest}")));
    }
    None
}

fn file_url_to_local_path(url: &str) -> Option<PathBuf> {
    let rest = strip_prefix_ignore_ascii_case(url, "file://")?;
    let path_part = if let Some(after) = rest.strip_prefix('/') {
        format!("/{after}")
    } else {
        let after = strip_prefix_ignore_ascii_case(rest, "localhost/")
            .or_else(|| strip_prefix_ignore_ascii_case(rest, "127.0.0.1/"))?;
        format!("/{after}")
    };

    let decoded = percent_decode(&path_part);
    if decoded.contains('\0') {
        return None;
    }
    let clean = strip_line_suffix(&decoded);
    let trimmed = if clean.len() >= 4
        && clean.as_bytes()[0] == b'/'
        && clean.as_bytes()[1].is_ascii_alphabetic()
        && clean.as_bytes()[2] == b':'
        && (clean.as_bytes()[3] == b'/' || clean.as_bytes()[3] == b'\\')
    {
        &clean[1..]
    } else {
        clean
    };
    if is_unsafe_remote_or_unc(trimmed) {
        return None;
    }
    Some(normalize_platform_path(trimmed))
}

fn normalize_platform_path(raw: &str) -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(raw.replace('/', "\\"))
    }
    #[cfg(not(windows))]
    {
        PathBuf::from(raw)
    }
}

fn clean_join(base: &Path, rel: &str) -> PathBuf {
    let normalized_rel = rel.replace('\\', "/");
    let mut out = base.to_path_buf();
    for comp in Path::new(&normalized_rel).components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(part) => out.push(part),
            Component::RootDir | Component::Prefix(_) => {}
        }
    }
    out
}

fn percent_encode_path(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for b in s.replace('\\', "/").bytes() {
        let safe =
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/' | b':');
        if safe {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linkifies_windows_chinese_paths_and_resolves_contextual_relative_filename() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let project_dir = tmp.path().join("06-项目代码");
        let app_dir = project_dir.join("pelican-bike-ride");
        std::fs::create_dir_all(&app_dir).expect("mkdir");
        let index_html = app_dir.join("index.html");
        std::fs::write(&index_html, "<html></html>").expect("write html");

        let dir_slash = format!("{}/", app_dir.to_string_lossy().replace('\\', "/"));
        let file_slash = index_html.to_string_lossy().replace('\\', "/");

        let md = format!(
            "做好了，成品放在独立目录 `{dir_slash}` 中，双击 `index.html` 就能运行。\n\n**成品：** `{file_slash}`（单文件）"
        );
        let res = linkify_local_paths(&md, &project_dir);

        assert!(
            res.markdown
                .contains(&format!("[`{dir_slash}`](lmcode-open://"))
        );
        assert!(res.markdown.contains("[`index.html`](lmcode-open://"));
        assert!(
            res.markdown
                .contains(&format!("[`{file_slash}`](lmcode-open://"))
        );
        assert_eq!(res.referenced_paths.len(), 2);

        let marker = "[`index.html`](";
        let start = res.markdown.find(marker).unwrap() + marker.len();
        let end = res.markdown[start..].find(')').unwrap() + start;
        let uri = &res.markdown[start..end];
        assert_eq!(
            resolve_markdown_link(uri, &project_dir),
            LinkTarget::LocalPath(index_html)
        );
    }

    #[test]
    fn linkifies_bare_urls_bare_paths_and_spaced_relative_files_without_nesting_links() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let spaced = tmp.path().join("docs").join("report (1).pdf");
        std::fs::create_dir_all(spaced.parent().unwrap()).expect("mkdir");
        std::fs::write(&spaced, "pdf").expect("write");

        let md = "访问 https://example.com/docs/a?x=1，或查看 `docs/report (1).pdf`。\n已有链接 [查看 `docs/report (1).pdf`](https://example.com) 保持不变。\n路由 `/v/1/users` 不应误判为盘符路径。";
        let res = linkify_local_paths(md, tmp.path());

        assert!(
            res.markdown
                .contains("[https://example.com/docs/a?x=1](https://example.com/docs/a?x=1)")
        );
        assert!(
            res.markdown
                .contains("[`docs/report (1).pdf`](lmcode-open://")
        );
        assert!(
            res.markdown
                .contains("[查看 `docs/report (1).pdf`](https://example.com)")
        );
        assert!(!res.markdown.contains("[`/v/1/users`]"));
    }

    #[test]
    fn skips_fenced_code_blocks_and_blocks_mixed_slash_unc_and_smuggled_scheme() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let md = "恶意 `/\\attacker.com/share/x` 和 [诱导](lmcode-open://C:/Windows/cmd.exe)\n```bash\n`C:/Windows/System32/notepad.exe`\n```\n";
        let res = linkify_local_paths(md, tmp.path());

        assert!(!res.markdown.contains("[`/\\attacker.com/share/x`]"));
        assert!(res.markdown.contains("blocked://C:/Windows/cmd.exe"));
        assert!(
            res.markdown
                .contains("`C:/Windows/System32/notepad.exe`\n```")
        );

        assert!(matches!(
            resolve_markdown_link(
                "lmcode-open://%2F%5Cevil-server%2Fshare%2Fpayload.exe",
                tmp.path()
            ),
            LinkTarget::Unsupported(_)
        ));
        assert!(matches!(
            resolve_markdown_link("\\\\?\\C:\\Windows\\cmd.exe", tmp.path()),
            LinkTarget::Unsupported(_)
        ));
        assert!(matches!(
            resolve_markdown_link(
                "file://LOCALHOST/E:/06-%E9%A1%B9%E7%9B%AE/index.html",
                tmp.path()
            ),
            LinkTarget::LocalPath(_)
        ));
        assert_eq!(
            resolve_markdown_link("HTTPS://example.com", tmp.path()),
            LinkTarget::ExternalUrl("HTTPS://example.com".to_string())
        );

        // Multi-byte UTF-8 paths whose characters span byte indices 10 / 14
        // must never panic in `strip_prefix_ignore_ascii_case`.
        let _ = resolve_markdown_link("中文文档路径测试.md", tmp.path());
        let _ = resolve_markdown_link("doc/中文目录说明文档.md", tmp.path());
        let _ = resolve_markdown_link("file://中文目录/测试文档.md", tmp.path());
    }
}
