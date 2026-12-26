//! `Grep` tool — regex content search on a native Rust engine.
//!
//! Uses the `ignore` + `regex` crates (the same components ripgrep is built
//! on) instead of shelling out, keeping the CLI a self-contained binary.
//! Mirrors the observable contract of `file/grep.ts`: output modes, pagination
//! via `head_limit` / `offset`, case-insensitivity, and context lines.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use ignore::WalkBuilder;
use regex::RegexBuilder;
use serde_json::json;

use super::Tool;
use super::resolve_path;

const DEFAULT_HEAD_LIMIT: u64 = 250;
const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_LINE_CHARS: usize = 500;
const MAX_CONTEXT_LINES: usize = 100;
const MAX_COLLECTED_ENTRIES: usize = 10_000;

pub struct GrepTool;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputMode {
    Content,
    FilesWithMatches,
    CountMatches,
}

impl OutputMode {
    fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "content" => Ok(Self::Content),
            "files_with_matches" => Ok(Self::FilesWithMatches),
            "count_matches" => Ok(Self::CountMatches),
            other => Err(format!(
                "invalid `output_mode` {other:?}: expected \"content\", \
                 \"files_with_matches\", or \"count_matches\""
            )),
        }
    }
}

#[async_trait]
impl Tool for GrepTool {
    fn name(&self) -> &str {
        "Grep"
    }

    fn description(&self) -> &str {
        "Search file contents with a regular expression (Rust regex syntax). \
         Returns matching files by default; use output_mode=\"content\" for matching lines."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": "Regular expression to search for."
                },
                "path": {
                    "type": "string",
                    "description": "File or directory to search (absolute, or relative to the working directory). Omit to search the working directory."
                },
                "glob": {
                    "type": "string",
                    "description": "Optional glob filter for candidate files (e.g. `*.ts` or `src/**`)."
                },
                "output_mode": {
                    "type": "string",
                    "enum": ["content", "files_with_matches", "count_matches"],
                    "description": "Shape of the result. `content` shows matching lines; `files_with_matches` shows only file paths; `count_matches` shows per-file match counts. Defaults to `files_with_matches`."
                },
                "-i": {
                    "type": "boolean",
                    "description": "Perform a case-insensitive search. Defaults to false."
                },
                "-n": {
                    "type": "boolean",
                    "description": "Prefix each matching line with its line number (content mode). Defaults to true."
                },
                "-A": {
                    "type": "integer",
                    "description": "Number of lines to show after each match (content mode)."
                },
                "-B": {
                    "type": "integer",
                    "description": "Number of lines to show before each match (content mode)."
                },
                "-C": {
                    "type": "integer",
                    "description": "Lines before and after each match (content mode; takes precedence over -A/-B)."
                },
                "head_limit": {
                    "type": "integer",
                    "description": "Limit output to the first N lines/entries after offset. Defaults to 250. Pass 0 for unlimited."
                },
                "offset": {
                    "type": "integer",
                    "description": "Entries to skip before applying head_limit (pagination). Defaults to 0."
                }
            },
            "required": ["pattern"]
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
        super::path_arg_match_in(arguments, "path", pattern, is_allow, Some(cwd), true)
    }

    fn declared_file_accesses(
        &self,
        arguments: &serde_json::Value,
    ) -> Vec<crate::permission::FileAccess> {
        super::path_access(arguments, "path", crate::permission::FileOperation::Search)
    }

    async fn execute(&self, arguments: &serde_json::Value, cwd: &Path) -> Result<String, String> {
        let pattern = arguments["pattern"]
            .as_str()
            .ok_or("missing `pattern` argument")?
            .to_string();
        let root = match arguments["path"].as_str() {
            Some(path) => {
                if let Some(message) = crate::permission::sensitive_file_block_in(path, cwd) {
                    return Err(message);
                }
                resolve_path(path, cwd)
            }
            None => cwd.to_path_buf(),
        };
        let glob = arguments["glob"].as_str().map(str::to_string);
        let output_mode = OutputMode::parse(
            arguments["output_mode"]
                .as_str()
                .unwrap_or("files_with_matches"),
        )?;
        let case_insensitive = arguments["-i"].as_bool().unwrap_or(false);
        let line_numbers = arguments["-n"].as_bool().unwrap_or(true);
        let context = (arguments["-C"].as_u64().unwrap_or(0) as usize).min(MAX_CONTEXT_LINES);
        let (before, after) = if context > 0 {
            (context, context)
        } else {
            (
                (arguments["-B"].as_u64().unwrap_or(0) as usize).min(MAX_CONTEXT_LINES),
                (arguments["-A"].as_u64().unwrap_or(0) as usize).min(MAX_CONTEXT_LINES),
            )
        };
        let head_limit = arguments["head_limit"]
            .as_u64()
            .unwrap_or(DEFAULT_HEAD_LIMIT) as usize;
        let offset = arguments["offset"].as_u64().unwrap_or(0) as usize;

        let options = SearchOptions {
            pattern,
            root,
            glob,
            output_mode,
            case_insensitive,
            line_numbers,
            before,
            after,
            head_limit,
            offset,
        };
        tokio::task::spawn_blocking(move || run_search(options))
            .await
            .map_err(|join_error| format!("search task failed: {join_error}"))?
    }
}

struct SearchOptions {
    pattern: String,
    root: PathBuf,
    glob: Option<String>,
    output_mode: OutputMode,
    case_insensitive: bool,
    line_numbers: bool,
    before: usize,
    after: usize,
    head_limit: usize,
    offset: usize,
}

fn run_search(options: SearchOptions) -> Result<String, String> {
    if !options.root.exists() {
        return Err(format!("{} does not exist", options.root.display()));
    }

    let regex = RegexBuilder::new(&options.pattern)
        .case_insensitive(options.case_insensitive)
        .multi_line(true)
        .crlf(true)
        .build()
        .map_err(|error| format!("invalid regex pattern: {error}"))?;

    let glob_matcher = match &options.glob {
        Some(pattern) => {
            let normalized = pattern.replace('\\', "/");
            Some(
                globset::Glob::new(&normalized)
                    .map_err(|error| format!("invalid glob filter {pattern:?}: {error}"))?
                    .compile_matcher(),
            )
        }
        None => None,
    };

    // (sort key, rendered output line); sorted for stable, testable output.
    let mut collected: Vec<((String, usize), String)> = Vec::new();
    let mut hit_collection_cap = false;

    let walker = build_walker(&options.root);
    for entry in walker {
        if collected.len() >= MAX_COLLECTED_ENTRIES {
            hit_collection_cap = true;
            break;
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => continue,
        };
        if !entry
            .file_type()
            .map(|file_type| file_type.is_file())
            .unwrap_or(false)
        {
            continue;
        }
        let path = entry.path();
        let relative = display_path(path, &options.root);
        if let Some(matcher) = &glob_matcher
            && !matcher.is_match(relative.replace('\\', "/"))
        {
            continue;
        }
        let content = match read_searchable_text(path) {
            Some(content) => content,
            None => continue,
        };
        if content.contains('\0') {
            continue; // skip binary files
        }

        match options.output_mode {
            OutputMode::FilesWithMatches => {
                if regex.is_match(&content) {
                    collected.push(((relative.clone(), 0), relative));
                }
            }
            OutputMode::CountMatches => {
                let count = regex.find_iter(&content).count();
                if count > 0 {
                    collected.push(((relative.clone(), 0), format!("{relative}:{count}")));
                }
            }
            OutputMode::Content => {
                collect_content_lines(&regex, &content, &relative, &options, &mut collected);
            }
        }
        if collected.len() >= MAX_COLLECTED_ENTRIES {
            hit_collection_cap = true;
            break;
        }
    }

    collected.sort_by(|a, b| a.0.cmp(&b.0));
    let total = collected.len();
    let page: Vec<String> = collected
        .into_iter()
        .skip(options.offset)
        .take(if options.head_limit == 0 {
            usize::MAX
        } else {
            options.head_limit
        })
        .map(|(_, line)| line)
        .collect();

    if page.is_empty() {
        return Ok(format!(
            "No matches found for pattern `{}`.",
            options.pattern
        ));
    }

    let mut result = page.join("\n");
    let page_end = options.offset.saturating_add(options.head_limit);
    if options.head_limit > 0 && total > page_end {
        result.push_str(&format!(
            "\n\nResults truncated to {} lines (total: {}). Use offset={page_end} to see more.",
            options.head_limit, total
        ));
    } else if hit_collection_cap {
        result.push_str(&format!(
            "\n\nSearch stopped at {MAX_COLLECTED_ENTRIES} collected entries; narrow `path` or `glob` to refine results."
        ));
    }
    Ok(result)
}

fn read_searchable_text(path: &Path) -> Option<String> {
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
        return None;
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_FILE_BYTES.saturating_add(1))
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() as u64 > MAX_FILE_BYTES {
        return None;
    }
    String::from_utf8(buf).ok()
}

fn collect_content_lines(
    regex: &regex::Regex,
    content: &str,
    relative: &str,
    options: &SearchOptions,
    collected: &mut Vec<((String, usize), String)>,
) {
    let lines: Vec<&str> = content.lines().collect();
    let match_indices: BTreeSet<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| regex.is_match(line))
        .map(|(index, _)| index)
        .collect();
    if match_indices.is_empty() {
        return;
    }

    // Merge per-match context windows so overlapping ranges print once.
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for &index in &match_indices {
        let start = index.saturating_sub(options.before);
        let end = index.saturating_add(options.after).min(lines.len() - 1);
        match ranges.last_mut() {
            Some(last) if start <= last.1.saturating_add(1) => last.1 = last.1.max(end),
            _ => ranges.push((start, end)),
        }
    }

    for (start, end) in ranges {
        for (index, line) in lines
            .iter()
            .enumerate()
            .take(end.saturating_add(1))
            .skip(start)
        {
            if collected.len() >= MAX_COLLECTED_ENTRIES {
                return;
            }
            let line: String = line.chars().take(MAX_LINE_CHARS).collect();
            let rendered = if options.line_numbers {
                format!("{relative}:{}:{line}", index + 1)
            } else {
                format!("{relative}:{line}")
            };
            collected.push(((relative.to_string(), index + 1), rendered));
        }
    }
}

/// Build a walker that searches hidden files but respects ignore files and
/// skips VCS metadata plus common sensitive files.
fn build_walker(root: &Path) -> ignore::Walk {
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .ignore(true)
        .filter_entry(|entry| {
            let name = entry.file_name().to_string_lossy();
            if entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
                !matches!(
                    name.as_ref(),
                    ".git" | ".hg" | ".svn" | "node_modules" | "target"
                )
            } else {
                !crate::permission::is_sensitive_path(&name)
                    && crate::permission::sensitive_file_block(&entry.path().to_string_lossy())
                        .is_none()
            }
        });
    builder.build()
}

fn display_path(path: &Path, root: &Path) -> String {
    let stripped = path.strip_prefix(root).unwrap_or(path);
    let chosen = if stripped.as_os_str().is_empty() {
        path.file_name().map(Path::new).unwrap_or(path)
    } else {
        stripped
    };
    chosen.to_string_lossy().replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn single_file_path_reports_filename_and_respects_glob() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sample.rs");
        std::fs::write(&file, "fn needle() {}\n").unwrap();
        let tool = GrepTool;
        let out = tool
            .execute(
                &json!({
                    "pattern": "needle",
                    "path": "sample.rs",
                    "glob": "*.rs",
                    "output_mode": "content"
                }),
                dir.path(),
            )
            .await
            .unwrap();
        assert!(
            out.starts_with("sample.rs:1:fn needle()"),
            "unexpected single-file grep output: {out:?}"
        );
    }

    #[tokio::test]
    async fn multiline_anchors_crlf_backslash_glob_and_missing_path() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(
            sub.join("target.rs"),
            "header\r\nfn anchored() {}\r\ntrailer\r\n",
        )
        .unwrap();
        std::fs::write(sub.join("other.txt"), "fn anchored() {}\r\n").unwrap();

        let tool = GrepTool;
        let files = tool
            .execute(
                &json!({
                    "pattern": "^fn anchored\\(\\) \\{\\}$",
                    "glob": "sub\\*.rs",
                    "output_mode": "files_with_matches"
                }),
                dir.path(),
            )
            .await
            .unwrap();
        assert_eq!(files.trim(), "sub/target.rs");

        let counts = tool
            .execute(
                &json!({
                    "pattern": "^fn anchored\\(\\) \\{\\}$",
                    "glob": "sub\\*.rs",
                    "output_mode": "count_matches"
                }),
                dir.path(),
            )
            .await
            .unwrap();
        assert_eq!(counts.trim(), "sub/target.rs:1");

        let err = tool
            .execute(
                &json!({
                    "pattern": "anything",
                    "path": "does-not-exist"
                }),
                dir.path(),
            )
            .await
            .unwrap_err();
        assert!(err.contains("does not exist"), "{err}");
    }
}
