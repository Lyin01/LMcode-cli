//! `Edit` tool — exact string replacement with uniqueness checks.
//!
//! Mirrors the observable contract of `packages/agent-core/src/tools/builtin/file/edit.ts`:
//! a missing or non-unique `old_string` fails with a guiding message, and
//! `replace_all` opts into replacing every occurrence. Matching happens on the
//! LF "model view"; pure-CRLF files round-trip with their line endings intact.

use std::path::Path;

use async_trait::async_trait;
use serde_json::json;

use super::Tool;
use super::resolve_path;

pub(crate) const MAX_EDIT_READ_BYTES: u64 = 16 * 1024 * 1024;

pub struct EditTool;

#[async_trait]
impl Tool for EditTool {
    fn name(&self) -> &str {
        "Edit"
    }

    fn description(&self) -> &str {
        "Replace exact strings in a file. Fails when old_string is missing or \
         not unique (unless replace_all is set). Read the file first."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to the text file to edit. Relative paths resolve against the working directory."
                },
                "old_string": {
                    "type": "string",
                    "description": "Exact content to replace from the Read output view, without the line-number prefix. Must be non-empty and unique in the file unless replace_all is set."
                },
                "new_string": {
                    "type": "string",
                    "description": "Replacement text in the same Read output view. LF is written back as CRLF only for pure CRLF files."
                },
                "replace_all": {
                    "type": "boolean",
                    "description": "Set true only when every occurrence of old_string should be replaced."
                }
            },
            "required": ["path", "old_string", "new_string"]
        })
    }

    fn declared_write_paths(&self, arguments: &serde_json::Value) -> Vec<String> {
        arguments["path"]
            .as_str()
            .map(|path| vec![path.to_string()])
            .unwrap_or_default()
    }

    fn supports_arg_rule(&self) -> bool {
        true
    }

    fn matches_rule(&self, arguments: &serde_json::Value, pattern: &str) -> bool {
        super::path_arg_match(arguments, "path", pattern)
    }

    fn matches_rule_for_decision_in(
        &self,
        arguments: &serde_json::Value,
        pattern: &str,
        is_allow: bool,
        cwd: &Path,
    ) -> bool {
        super::path_arg_match_in(arguments, "path", pattern, is_allow, Some(cwd), false)
    }

    async fn execute(&self, arguments: &serde_json::Value, cwd: &Path) -> Result<String, String> {
        let path = arguments["path"]
            .as_str()
            .ok_or("missing `path` argument")?;
        let old_string = arguments["old_string"]
            .as_str()
            .ok_or("missing `old_string` argument")?;
        let new_string = arguments["new_string"]
            .as_str()
            .ok_or("missing `new_string` argument")?;
        if let Some(message) = crate::permission::sensitive_file_block_in(path, cwd) {
            return Err(message);
        }
        let replace_all = arguments["replace_all"].as_bool().unwrap_or(false);

        let old_string_norm = old_string.replace("\r\n", "\n");
        let new_string_norm = new_string.replace("\r\n", "\n");
        if old_string_norm.is_empty() {
            return Err("old_string must not be empty".to_string());
        }
        if old_string_norm == new_string_norm {
            return Err(
                "no changes to make: old_string and new_string are exactly the same".to_string(),
            );
        }

        let resolved = resolve_path(path, cwd);
        let raw_bytes = super::read_regular_file_bounded(&resolved, MAX_EDIT_READ_BYTES).await?;
        let raw = String::from_utf8(raw_bytes)
            .map_err(|error| format!("failed to read {} as UTF-8: {error}", resolved.display()))?;

        let uses_crlf = is_pure_crlf(&raw);
        let (view, view_to_raw) = build_lf_view_with_map(&raw);

        let occurrences = view.matches(&old_string_norm).count();
        if occurrences == 0 {
            let diag = diagnose_old_string_mismatch(&view, &old_string_norm);
            return Err(format!("{}{diag}", not_found_message(path)));
        }

        let replacement = if uses_crlf {
            new_string_norm.replace('\n', "\r\n")
        } else {
            new_string_norm
        };
        let (updated_raw, message) = if replace_all {
            (
                apply_mapped_replace(
                    &raw,
                    &view,
                    &view_to_raw,
                    &old_string_norm,
                    &replacement,
                    true,
                ),
                format!("Replaced {occurrences} occurrences in {path}"),
            )
        } else {
            if occurrences > 1 {
                return Err(format!(
                    "old_string is not unique in {path} (found {occurrences} occurrences). \
                     To replace every occurrence, set replace_all=true. To replace only one \
                     occurrence, include more surrounding context in old_string."
                ));
            }
            (
                apply_mapped_replace(
                    &raw,
                    &view,
                    &view_to_raw,
                    &old_string_norm,
                    &replacement,
                    false,
                ),
                format!("Replaced 1 occurrence in {path}"),
            )
        };

        super::write_file_atomic(&resolved, updated_raw.as_bytes()).await?;
        Ok(message)
    }
}

fn not_found_message(path: &str) -> String {
    format!(
        "old_string not found in {path}. The file contents may be out of date. \
         Please use the Read Tool to reload the content."
    )
}

/// Produce a short diagnostic hint when `old_string` fails to match (mirrors
/// TS `diagnoseOldStringMismatch`: Read line-number prefix slip, UTF-8 BOM,
/// tab/space indentation drift, or nearest matching line).
pub(crate) fn diagnose_old_string_mismatch(view: &str, old_string: &str) -> String {
    let mut hints: Vec<String> = Vec::new();
    let has_line_prefix = old_string.lines().any(|line| {
        let trimmed = line.trim_start();
        let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
        digits > 0 && trimmed.as_bytes().get(digits) == Some(&b'\t')
    });
    if has_line_prefix {
        hints.push(
            "old_string appears to contain Read line-number prefixes (e.g. `12\\t`); omit line numbers."
                .to_string(),
        );
    }
    if view.starts_with('\u{feff}') && !old_string.starts_with('\u{feff}') {
        hints.push("file begins with a UTF-8 BOM (\\u{feff}).".to_string());
    }
    if let Some(first_non_empty) = old_string.lines().find(|line| !line.trim().is_empty()) {
        let needle = first_non_empty.trim();
        if let Some((idx, actual)) = view
            .lines()
            .enumerate()
            .find(|(_, line)| line.trim() == needle)
        {
            let actual_has_tabs = actual.starts_with('\t');
            let old_has_tabs = first_non_empty.starts_with('\t');
            if actual_has_tabs != old_has_tabs {
                hints.push(format!(
                    "line {} matches ignoring indentation, but uses {} instead of {}.",
                    idx + 1,
                    if actual_has_tabs { "tabs" } else { "spaces" },
                    if old_has_tabs { "tabs" } else { "spaces" }
                ));
            } else {
                let preview: String = actual.chars().take(120).collect();
                hints.push(format!(
                    "nearest trimmed match at line {}: `{preview}`",
                    idx + 1
                ));
            }
        }
    }
    if hints.is_empty() {
        String::new()
    } else {
        format!(" Hint: {}", hints.join(" "))
    }
}

/// Build an LF-normalized view of `raw` along with a byte-offset table mapping
/// every byte boundary in `view` (including `view.len()`) back to its exact
/// byte offset in `raw`. This allows replacing matched spans in `raw` while
/// leaving untouched lines' mixed CRLF/LF endings completely preserved.
pub(crate) fn build_lf_view_with_map(raw: &str) -> (String, Vec<usize>) {
    let bytes = raw.as_bytes();
    let mut view = String::with_capacity(raw.len());
    let mut map = Vec::with_capacity(raw.len() + 1);
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\r' && i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
            map.push(i);
            view.push('\n');
            i += 2;
        } else {
            let ch = raw[i..].chars().next().expect("valid utf-8 boundary");
            let len = ch.len_utf8();
            for offset in 0..len {
                map.push(i + offset);
            }
            view.push(ch);
            i += len;
        }
    }
    map.push(bytes.len());
    (view, map)
}

/// Replace occurrences of `old_norm` (found in `view`) directly in `raw` using
/// `view_to_raw`, preserving untouched line endings in mixed CRLF/LF files.
pub(crate) fn apply_mapped_replace(
    raw: &str,
    view: &str,
    view_to_raw: &[usize],
    old_norm: &str,
    replacement: &str,
    replace_all: bool,
) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut last_raw = 0usize;
    for (start_view, matched) in view.match_indices(old_norm) {
        let end_view = start_view + matched.len();
        let start_raw = view_to_raw[start_view];
        let end_raw = view_to_raw[end_view];
        out.push_str(&raw[last_raw..start_raw]);
        out.push_str(replacement);
        last_raw = end_raw;
        if !replace_all {
            break;
        }
    }
    out.push_str(&raw[last_raw..]);
    out
}

/// A file is treated as pure CRLF only when every `\n` belongs to a `\r\n`
/// pair; mixed endings are left untouched on write-back.
pub(crate) fn is_pure_crlf(raw: &str) -> bool {
    let crlf = raw.matches("\r\n").count();
    let total_lf = raw.matches('\n').count();
    crlf > 0 && crlf == total_lf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn edit_preserves_mixed_line_endings_and_rejects_normalized_noop() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("mixed.txt");
        let original = "first\r\nsecond\nthird\r\n";
        std::fs::write(&file, original).unwrap();

        let tool = EditTool;
        let noop_err = tool
            .execute(
                &json!({
                    "path": "mixed.txt",
                    "old_string": "first\r\nsecond",
                    "new_string": "first\nsecond"
                }),
                dir.path(),
            )
            .await
            .unwrap_err();
        assert!(noop_err.contains("exactly the same"), "got: {noop_err}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), original);

        tool.execute(
            &json!({
                "path": "mixed.txt",
                "old_string": "second",
                "new_string": "SECOND"
            }),
            dir.path(),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "first\r\nSECOND\nthird\r\n"
        );
    }
}
