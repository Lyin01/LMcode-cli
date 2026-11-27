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
        if let Some(message) = crate::permission::sensitive_file_block(path) {
            return Err(message);
        }
        let replace_all = arguments["replace_all"].as_bool().unwrap_or(false);

        if old_string.is_empty() {
            return Err("old_string must not be empty".to_string());
        }
        if old_string == new_string {
            return Err(
                "no changes to make: old_string and new_string are exactly the same".to_string(),
            );
        }

        let resolved = resolve_path(path, cwd);
        let raw = tokio::fs::read_to_string(&resolved)
            .await
            .map_err(|error| format!("failed to read {}: {error}", resolved.display()))?;

        let uses_crlf = is_pure_crlf(&raw);
        let view = raw.replace("\r\n", "\n");
        let old_string_norm = old_string.replace("\r\n", "\n");
        let new_string_norm = new_string.replace("\r\n", "\n");

        let occurrences = view.matches(&old_string_norm).count();
        if occurrences == 0 {
            let diag = diagnose_old_string_mismatch(&view, &old_string_norm);
            return Err(format!("{}{diag}", not_found_message(path)));
        }

        let (new_view, message) = if replace_all {
            (
                view.replace(&old_string_norm, &new_string_norm),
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
                view.replacen(&old_string_norm, &new_string_norm, 1),
                format!("Replaced 1 occurrence in {path}"),
            )
        };

        write_back(&resolved, &new_view, uses_crlf).await?;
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

/// A file is treated as pure CRLF only when every `\n` belongs to a `\r\n`
/// pair; mixed endings are left untouched on write-back.
pub(crate) fn is_pure_crlf(raw: &str) -> bool {
    let crlf = raw.matches("\r\n").count();
    let total_lf = raw.matches('\n').count();
    crlf > 0 && crlf == total_lf
}

pub(crate) async fn write_back(path: &Path, view: &str, uses_crlf: bool) -> Result<(), String> {
    let content = if uses_crlf {
        view.replace('\n', "\r\n")
    } else {
        view.to_string()
    };
    tokio::fs::write(path, content)
        .await
        .map_err(|error| format!("failed to write {}: {error}", path.display()))
}
