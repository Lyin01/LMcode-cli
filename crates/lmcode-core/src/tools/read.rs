//! `Read` tool — read a file and return its content with line numbers.

use std::path::Path;

use async_trait::async_trait;
use serde_json::json;

use super::Tool;
use super::read_media::{ReadFileClass, classify_for_read};
use super::resolve_path;

const DEFAULT_LIMIT: u64 = 2000;
const MAX_LIMIT: u64 = 5000;
const MAX_LINE_CHARS: usize = 2000;
const MAX_TEXT_READ_BYTES: u64 = 16 * 1024 * 1024;
const MAX_OUTPUT_BYTES: usize = 100 * 1024;

pub struct ReadTool;

#[async_trait]
impl Tool for ReadTool {
    fn name(&self) -> &str {
        "Read"
    }

    fn description(&self) -> &str {
        "Read a text file from the local filesystem. Returns the content with line numbers. \
         Supports offset/line_offset (negative values read from the end) and limit/n_lines."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "File path (absolute, or relative to the working directory)"
                },
                "offset": {
                    "type": "integer",
                    "description": "1-based line number to start reading from (negative reads from end; default 1)"
                },
                "line_offset": {
                    "type": "integer",
                    "description": "Alias of offset: 1-based starting line number (negative reads from end)"
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of lines to read (default 2000, max 5000)"
                },
                "n_lines": {
                    "type": "integer",
                    "description": "Alias of limit: maximum number of lines to read"
                }
            },
            "required": ["path"]
        })
    }

    fn requires_approval(&self) -> bool {
        false
    }

    fn read_only(&self) -> bool {
        true
    }

    fn concurrent_safe(&self) -> bool {
        true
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

    fn declared_file_accesses(
        &self,
        arguments: &serde_json::Value,
    ) -> Vec<crate::permission::FileAccess> {
        super::path_access(arguments, "path", crate::permission::FileOperation::Read)
    }

    async fn execute(&self, arguments: &serde_json::Value, cwd: &Path) -> Result<String, String> {
        let path = arguments["path"]
            .as_str()
            .ok_or("missing `path` argument")?;
        if let Some(message) = crate::permission::sensitive_file_block_in(path, cwd) {
            return Err(message);
        }
        let resolved = resolve_path(path, cwd);
        let bytes = super::read_regular_file_bounded(&resolved, MAX_TEXT_READ_BYTES).await?;
        let sniff_len = bytes.len().min(512);
        match classify_for_read(path, &bytes[..sniff_len]) {
            ReadFileClass::Image(mime) => {
                return Err(format!(
                    "`{}` is an image file ({mime}). Use ReadMediaFile to inspect images.",
                    resolved.display()
                ));
            }
            ReadFileClass::Video(mime) => {
                return Err(format!(
                    "`{}` is a video file ({mime}). Use ReadMediaFile to inspect videos.",
                    resolved.display()
                ));
            }
            ReadFileClass::Binary => {
                return Err(format!(
                    "`{}` is a binary or non-text file and cannot be read with Read. \
                     Use Bash or an MCP tool to inspect this format.",
                    resolved.display()
                ));
            }
            ReadFileClass::Text => {}
        }
        if bytes.contains(&0) {
            return Err(format!(
                "`{}` contains NUL bytes and appears to be a binary file.",
                resolved.display()
            ));
        }
        let text = String::from_utf8(bytes).map_err(|error| {
            format!("failed to read `{}` as UTF-8: {error}", resolved.display())
        })?;

        let raw_offset = arguments
            .get("offset")
            .or_else(|| arguments.get("line_offset"))
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(1);
        let offset = if raw_offset < 0 {
            let total = text.lines().count() as i64;
            (total + raw_offset + 1).max(1) as usize
        } else {
            raw_offset.max(1) as usize
        };
        let limit = arguments
            .get("limit")
            .or_else(|| arguments.get("n_lines"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(DEFAULT_LIMIT)
            .min(MAX_LIMIT) as usize;
        Ok(render_numbered(&text, offset, limit))
    }
}

/// Numbered file view shared by Read and ReadGroup.
/// `offset` is the 1-based first line. `limit` is the maximum line count.
/// Also enforces a 100 KB UTF-8 byte ceiling so wide lines cannot blow up context.
pub(crate) fn render_numbered(text: &str, offset: usize, limit: usize) -> String {
    let total_lines = text.lines().count();
    if total_lines == 0 {
        return "(file is empty)\n".to_string();
    }
    if limit == 0 {
        return format!("(limit is 0; file has {total_lines} lines)\n");
    }
    if offset > total_lines {
        return format!("(offset {offset} is beyond end of file; file has {total_lines} lines)\n");
    }
    let mut output = String::new();
    let mut emitted = 0usize;
    for (index, line) in text.lines().enumerate() {
        let line_number = index + 1;
        if line_number < offset {
            continue;
        }
        if emitted >= limit {
            output.push_str(&format!(
                "... (truncated: showing {emitted} of {total_lines} lines)\n"
            ));
            break;
        }
        let rendered: String = line.chars().take(MAX_LINE_CHARS).collect();
        let entry = format!("{line_number}\t{rendered}\n");
        if emitted > 0 && output.len() + entry.len() > MAX_OUTPUT_BYTES {
            output.push_str(&format!(
                "... (truncated: exceeded 100 KB byte limit after {emitted} of {total_lines} lines)\n"
            ));
            break;
        }
        output.push_str(&entry);
        emitted += 1;
    }
    if output.is_empty() {
        output.push_str("(file is empty)\n");
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rejects_image_with_read_media_hint_and_supports_tail_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let png = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        tokio::fs::write(dir.path().join("pic.png"), png)
            .await
            .unwrap();
        tokio::fs::write(dir.path().join("lines.txt"), "a\nb\nc\nd\ne\n")
            .await
            .unwrap();

        let tool = ReadTool;
        let err = tool
            .execute(&json!({"path": "pic.png"}), dir.path())
            .await
            .unwrap_err();
        assert!(err.contains("ReadMediaFile"), "{err}");

        let tail = tool
            .execute(
                &json!({"path": "lines.txt", "line_offset": -2, "n_lines": 2}),
                dir.path(),
            )
            .await
            .unwrap();
        assert!(tail.contains("4\td\n"), "{tail}");
        assert!(tail.contains("5\te\n"), "{tail}");
        assert!(!tail.contains("1\ta\n"), "{tail}");
    }

    #[test]
    fn render_numbered_enforces_100kb_byte_cap() {
        let wide_line = "x".repeat(1500);
        let text = (0..120)
            .map(|_| wide_line.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let rendered = render_numbered(&text, 1, 500);
        assert!(rendered.contains("100 KB byte limit"), "{rendered}");
        assert!(rendered.len() <= MAX_OUTPUT_BYTES + 256);
    }

    #[test]
    fn render_numbered_distinguishes_empty_file_from_out_of_range_offset_and_zero_limit() {
        assert_eq!(render_numbered("", 1, 10), "(file is empty)\n");
        let past_end = render_numbered("a\nb\nc\n", 10, 5);
        assert!(
            past_end.contains("offset 10 is beyond end of file"),
            "{past_end}"
        );
        assert!(past_end.contains("3 lines"), "{past_end}");
        let zero_limit = render_numbered("a\nb\n", 1, 0);
        assert!(zero_limit.contains("limit is 0"), "{zero_limit}");
        assert!(zero_limit.contains("2 lines"), "{zero_limit}");
    }
}
