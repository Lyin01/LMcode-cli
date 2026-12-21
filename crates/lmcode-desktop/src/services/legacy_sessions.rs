//! Unified reader for TypeScript / Electron LMcode sessions stored under
//! `~/.lmcode/sessions/` and indexed by `~/.lmcode/session_index.jsonl`.
//!
//! Lets the pure-Rust desktop seamlessly list, view, rename, delete, and
//! continue all historical sessions created by Electron LMcode Desktop or
//! legacy CLI without mutating or corrupting `wire.jsonl`.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use lmcode_core::session::SessionState;
use lmcode_llm::message::{ContentPart, ImageUrl, Message, MessageOrigin, Role, ToolCall};
use serde::Deserialize;
use serde_json::Value;

use crate::runtime::{HistoryBubble, messages_to_bubbles};

#[derive(Debug, Clone)]
pub struct LegacySessionMeta {
    pub state: SessionState,
    pub dir: PathBuf,
}

#[derive(Debug, Clone)]
pub struct LoadedLegacySession {
    pub state: SessionState,
    pub messages: Vec<Message>,
    pub bubbles: Vec<HistoryBubble>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct IndexEntry {
    session_id: String,
    session_dir: String,
    work_dir: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyStateJson {
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    updated_at: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    is_custom_title: bool,
    #[serde(default)]
    last_prompt: Option<String>,
    #[serde(default)]
    work_dir: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    thinking: Option<String>,
    #[serde(default)]
    permission: Option<String>,
}

fn legacy_root() -> PathBuf {
    lmcode_core::config::lmcode_home().join("sessions")
}

fn index_path() -> PathBuf {
    lmcode_core::config::lmcode_home().join("session_index.jsonl")
}

/// Discover all legacy sessions from `~/.lmcode/session_index.jsonl` plus a
/// fallback scan of `~/.lmcode/sessions/*/*/state.json`.
pub fn list_legacy_sessions() -> Vec<LegacySessionMeta> {
    list_legacy_sessions_from(&index_path(), &legacy_root())
}

pub fn list_legacy_sessions_from(idx_path: &Path, sessions_root: &Path) -> Vec<LegacySessionMeta> {
    let mut dir_by_id: HashMap<String, (PathBuf, String)> = HashMap::new();

    if let Ok(file) = File::open(idx_path) {
        let reader = BufReader::new(file);
        for line in reader.lines().map_while(Result::ok) {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(entry) = serde_json::from_str::<IndexEntry>(trimmed) {
                let dir = PathBuf::from(&entry.session_dir);
                if dir.is_dir() {
                    dir_by_id.insert(entry.session_id, (dir, entry.work_dir));
                }
            }
        }
    }

    // Fallback scan for any session folders not listed in session_index.jsonl.
    if let Ok(buckets) = std::fs::read_dir(sessions_root) {
        for bucket in buckets.flatten() {
            let bucket_path = bucket.path();
            if !bucket_path.is_dir() {
                continue;
            }
            let Ok(sessions) = std::fs::read_dir(&bucket_path) else {
                continue;
            };
            for sess in sessions.flatten() {
                let sess_path = sess.path();
                if !sess_path.is_dir() {
                    continue;
                }
                let Some(id) = sess_path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if dir_by_id.contains_key(id) {
                    continue;
                }
                if sess_path.join("state.json").is_file() {
                    dir_by_id.insert(id.to_string(), (sess_path, String::new()));
                }
            }
        }
    }

    let mut out = Vec::with_capacity(dir_by_id.len());
    for (id, (dir, indexed_work_dir)) in dir_by_id {
        let state_path = dir.join("state.json");
        let Ok(raw) = std::fs::read_to_string(&state_path) else {
            continue;
        };
        let Ok(parsed) = serde_json::from_str::<LegacyStateJson>(&raw) else {
            continue;
        };
        let work_dir = if !indexed_work_dir.trim().is_empty() {
            indexed_work_dir
        } else {
            parsed.work_dir.unwrap_or_default()
        };
        let title = parsed.title.filter(|t| !t.trim().is_empty()).or_else(|| {
            parsed
                .last_prompt
                .map(|p| p.trim().chars().take(80).collect::<String>())
                .filter(|p| !p.is_empty())
        });
        let updated_at = if parsed.updated_at.is_empty() {
            parsed.created_at.clone()
        } else {
            parsed.updated_at
        };
        out.push(LegacySessionMeta {
            state: SessionState {
                id,
                work_dir,
                model: parsed.model.unwrap_or_default(),
                thinking: parsed.thinking.unwrap_or_else(|| "high".to_string()),
                permission: parsed.permission,
                plan_mode: false,
                desktop_worktree: None,
                title,
                is_custom_title: parsed.is_custom_title,
                forked_from: None,
                created_at: parsed.created_at,
                updated_at,
            },
            dir,
        });
    }

    out.sort_by(|a, b| b.state.updated_at.cmp(&a.state.updated_at));
    out
}

/// Load a legacy session's full conversation history from `agents/main/wire.jsonl`.
pub fn load_legacy_session(meta: &LegacySessionMeta) -> LoadedLegacySession {
    let wire_path = meta.dir.join("agents").join("main").join("wire.jsonl");
    let mut state = meta.state.clone();
    let parsed = parse_wire_jsonl(&wire_path);
    if let Some(m) = parsed.model {
        state.model = m;
    }
    if let Some(th) = parsed.thinking {
        state.thinking = th;
    }
    if let Some(perm) = parsed.permission {
        state.permission = Some(perm);
    }
    if state.work_dir.trim().is_empty()
        && let Some(wd) = parsed.work_dir
        && !wd.trim().is_empty()
    {
        state.work_dir = wd;
    }
    LoadedLegacySession {
        state,
        messages: parsed.messages,
        bubbles: parsed.bubbles,
    }
}

fn write_file_atomic(target: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let tmp = parent.join(format!(
        ".tmp.{}.{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .map_err(|err| format!("创建临时文件失败: {err}"))?;
    if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("写入临时文件失败: {err}"));
    }
    drop(file);
    if let Err(err) = std::fs::rename(&tmp, target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("原子替换文件失败: {err}"));
    }
    Ok(())
}

pub fn rename_legacy_session(session_dir: &Path, new_title: &str) -> Result<(), String> {
    let trimmed = new_title.trim();
    if trimmed.is_empty() {
        return Err("会话标题不能为空".to_string());
    }
    let state_path = session_dir.join("state.json");
    let raw = std::fs::read_to_string(&state_path)
        .map_err(|err| format!("读取会话 state.json 失败: {err}"))?;
    let mut val: Value =
        serde_json::from_str(&raw).map_err(|err| format!("解析 state.json 失败: {err}"))?;
    if let Some(obj) = val.as_object_mut() {
        obj.insert("title".to_string(), Value::String(trimmed.to_string()));
        obj.insert("isCustomTitle".to_string(), Value::Bool(true));
        obj.insert(
            "updatedAt".to_string(),
            Value::String(chrono::Utc::now().to_rfc3339()),
        );
    }
    let pretty = serde_json::to_string_pretty(&val)
        .map_err(|err| format!("序列化 state.json 失败: {err}"))?;
    write_file_atomic(&state_path, format!("{pretty}\n").as_bytes())
}

pub fn delete_legacy_session(session_dir: &Path, session_id: &str) -> Result<(), String> {
    if session_dir.exists() {
        std::fs::remove_dir_all(session_dir)
            .map_err(|err| format!("删除历史会话目录失败: {err}"))?;
    }
    prune_session_index(&index_path(), session_id);
    Ok(())
}

fn prune_session_index(idx_path: &Path, session_id: &str) {
    let Ok(raw) = std::fs::read_to_string(idx_path) else {
        return;
    };
    let mut kept = String::with_capacity(raw.len());
    let mut changed = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let matches_deleted = serde_json::from_str::<IndexEntry>(trimmed)
            .map(|entry| entry.session_id == session_id)
            .unwrap_or(false);
        if matches_deleted {
            changed = true;
            continue;
        }
        kept.push_str(line);
        kept.push('\n');
    }
    if changed {
        let _ = write_file_atomic(idx_path, kept.as_bytes());
    }
}

/// Merge Rust sessions and Legacy sessions into a single deduplicated,
/// newest-first list, while also returning a lookup map of legacy session dirs.
/// Empty untitled placeholder sessions (with no recorded title) are omitted so
/// the sidebar and "欢迎回来" list always highlight real conversations.
pub fn merge_all_sessions(
    rust_sessions: Vec<SessionState>,
    legacy: Vec<LegacySessionMeta>,
) -> (Vec<SessionState>, HashMap<String, LegacySessionMeta>) {
    let mut seen: HashSet<String> = HashSet::new();
    let mut merged = Vec::with_capacity(rust_sessions.len() + legacy.len());
    for s in rust_sessions {
        let has_title = s
            .title
            .as_deref()
            .is_some_and(|t| !t.trim().is_empty() && t.trim() != "新对话");
        if !has_title {
            continue;
        }
        seen.insert(s.id.clone());
        merged.push(s);
    }
    let mut legacy_map = HashMap::new();
    for meta in legacy {
        let id = meta.state.id.clone();
        let has_title = meta
            .state
            .title
            .as_deref()
            .is_some_and(|t| !t.trim().is_empty() && t.trim() != "新对话");
        if has_title && !seen.contains(&id) {
            merged.push(meta.state.clone());
            seen.insert(id.clone());
        }
        legacy_map.insert(id, meta);
    }
    merged.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    (merged, legacy_map)
}

#[derive(Default)]
struct StepAccumulator {
    thinking: String,
    text: String,
    tool_calls: Vec<ToolCall>,
}

impl StepAccumulator {
    fn is_empty(&self) -> bool {
        self.thinking.is_empty() && self.text.is_empty() && self.tool_calls.is_empty()
    }

    fn clear(&mut self) {
        self.thinking.clear();
        self.text.clear();
        self.tool_calls.clear();
    }

    fn flush(
        &mut self,
        messages: &mut Vec<Message>,
        bubbles: &mut Vec<HistoryBubble>,
        tool_bubble_idx: &mut HashMap<String, usize>,
    ) {
        if self.is_empty() {
            return;
        }
        let thinking = std::mem::take(&mut self.thinking);
        let text = std::mem::take(&mut self.text);
        let tool_calls = std::mem::take(&mut self.tool_calls);

        let mut parts = Vec::new();
        if !thinking.is_empty() {
            parts.push(ContentPart::Think {
                think: thinking.clone(),
                encrypted: None,
                redacted: false,
                provider: None,
            });
        }
        if !text.is_empty() {
            parts.push(ContentPart::Text { text: text.clone() });
        }
        messages.push(Message {
            role: Role::Assistant,
            content: parts,
            name: None,
            tool_calls: tool_calls.clone(),
            tool_call_id: None,
            partial: None,
            origin: None,
        });

        if !text.trim().is_empty() || !thinking.trim().is_empty() {
            bubbles.push(HistoryBubble {
                role: "assistant".to_string(),
                text,
                thinking,
                tool_name: None,
                tool_arguments: None,
                tool_ok: None,
            });
        }

        for tc in tool_calls {
            let idx = bubbles.len();
            let args = tc.arguments.unwrap_or_else(|| "{}".to_string());
            bubbles.push(HistoryBubble {
                role: "tool".to_string(),
                text: String::new(),
                thinking: String::new(),
                tool_name: Some(tc.name.clone()),
                tool_arguments: Some(args),
                tool_ok: Some(true),
            });
            tool_bubble_idx.insert(tc.id, idx);
        }
    }
}

#[derive(Debug, Default)]
pub struct ParsedWire {
    pub messages: Vec<Message>,
    pub bubbles: Vec<HistoryBubble>,
    pub model: Option<String>,
    pub thinking: Option<String>,
    pub permission: Option<String>,
    pub work_dir: Option<String>,
}

fn undo_messages(messages: &mut Vec<Message>, count: usize) {
    if count == 0 || messages.is_empty() {
        return;
    }
    let mut removed_users = 0usize;
    let mut index = messages.len();
    while index > 0 {
        index -= 1;
        match &messages[index].origin {
            Some(MessageOrigin::Injection { .. }) => continue,
            Some(MessageOrigin::CompactionSummary) => break,
            _ => {}
        }
        let counts = messages[index].is_real_user_prompt();
        messages.remove(index);
        if counts {
            removed_users += 1;
            if removed_users >= count {
                break;
            }
        }
    }
}

fn flush_deferred_users(
    deferred: &mut Vec<(Message, HistoryBubble)>,
    messages: &mut Vec<Message>,
    bubbles: &mut Vec<HistoryBubble>,
) {
    for (msg, bubble) in deferred.drain(..) {
        messages.push(msg);
        bubbles.push(bubble);
    }
}

pub fn parse_wire_jsonl(wire_path: &Path) -> ParsedWire {
    let mut messages = Vec::new();
    let mut bubbles = Vec::new();
    let mut model = None;
    let mut thinking = None;
    let mut permission = None;
    let mut work_dir = None;

    let Ok(file) = File::open(wire_path) else {
        return ParsedWire::default();
    };
    let reader = BufReader::new(file);
    let mut step = StepAccumulator::default();
    let mut tool_bubble_idx: HashMap<String, usize> = HashMap::new();
    let mut tool_names: HashMap<String, String> = HashMap::new();
    let mut pending_tool_ids: HashSet<String> = HashSet::new();
    let mut deferred_users: Vec<(Message, HistoryBubble)> = Vec::new();

    for line in reader.lines().map_while(Result::ok) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(kind) = val.get("type").and_then(Value::as_str) else {
            continue;
        };

        if let Some(wd) = val
            .get("workDir")
            .or_else(|| val.get("cwd"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            work_dir = Some(wd.to_string());
        }

        match kind {
            "config.update" => {
                if let Some(m) = val.get("modelAlias").and_then(Value::as_str)
                    && !m.trim().is_empty()
                {
                    model = Some(m.to_string());
                }
                if let Some(th) = val.get("thinkingLevel").and_then(Value::as_str)
                    && !th.trim().is_empty()
                {
                    thinking = Some(th.to_string());
                }
            }
            "permission.set_mode" => {
                if let Some(m) = val.get("mode").and_then(Value::as_str) {
                    permission = Some(m.to_string());
                }
            }
            "context.clear" => {
                step.clear();
                messages.clear();
                bubbles.clear();
                tool_bubble_idx.clear();
                tool_names.clear();
                pending_tool_ids.clear();
                deferred_users.clear();
            }
            "context.undo" => {
                step.flush(&mut messages, &mut bubbles, &mut tool_bubble_idx);
                flush_deferred_users(&mut deferred_users, &mut messages, &mut bubbles);
                pending_tool_ids.clear();
                let count = val.get("count").and_then(Value::as_u64).unwrap_or(1).max(1) as usize;
                undo_messages(&mut messages, count);
                bubbles = messages_to_bubbles(&messages);
                tool_bubble_idx.clear();
            }
            "context.apply_compaction" => {
                step.flush(&mut messages, &mut bubbles, &mut tool_bubble_idx);
                let summary_text = val
                    .get("summary")
                    .and_then(Value::as_str)
                    .or_else(|| val.get("text").and_then(Value::as_str))
                    .unwrap_or("")
                    .trim();
                let compacted_count = val
                    .get("compactedCount")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize)
                    .unwrap_or(messages.len())
                    .min(messages.len());
                let summary_msg = Message::user(format!(
                    "[Context compaction] The earlier conversation was summarized:\n\n{summary_text}"
                ))
                .with_origin(MessageOrigin::CompactionSummary);
                let mut rebuilt = Vec::with_capacity(messages.len() - compacted_count + 1);
                rebuilt.push(summary_msg);
                rebuilt.extend_from_slice(&messages[compacted_count..]);
                messages = rebuilt;
                if pending_tool_ids.is_empty() {
                    flush_deferred_users(&mut deferred_users, &mut messages, &mut bubbles);
                }
                bubbles = messages_to_bubbles(&messages);
                tool_bubble_idx.clear();
            }
            "context.append_message" => {
                let Some(msg) = val.get("message") else {
                    continue;
                };
                let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
                if role != "user" {
                    continue;
                }
                let origin_kind = msg
                    .get("origin")
                    .and_then(|o| o.get("kind"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if origin_kind == "injection" {
                    continue;
                }
                let (text, media_parts) = extract_user_parts(msg.get("content"));
                let clean = text.trim();
                if clean.is_empty() && media_parts.is_empty() {
                    continue;
                }
                if media_parts.is_empty() && clean.starts_with("<system-reminder>") {
                    continue;
                }
                let mut content_parts = Vec::new();
                if !clean.is_empty() {
                    content_parts.push(ContentPart::Text {
                        text: clean.to_string(),
                    });
                }
                content_parts.extend(media_parts);
                let wire_msg = Message {
                    role: Role::User,
                    content: content_parts,
                    name: None,
                    tool_calls: Vec::new(),
                    tool_call_id: None,
                    partial: None,
                    origin: None,
                };
                let bubble = HistoryBubble {
                    role: "user".to_string(),
                    text: if clean.is_empty() {
                        "(图片)".to_string()
                    } else {
                        clean.to_string()
                    },
                    thinking: String::new(),
                    tool_name: None,
                    tool_arguments: None,
                    tool_ok: None,
                };
                if !pending_tool_ids.is_empty() {
                    deferred_users.push((wire_msg, bubble));
                } else {
                    step.flush(&mut messages, &mut bubbles, &mut tool_bubble_idx);
                    messages.push(wire_msg);
                    bubbles.push(bubble);
                }
            }
            "context.append_loop_event" => {
                let Some(ev) = val.get("event") else {
                    continue;
                };
                let ev_type = ev.get("type").and_then(Value::as_str).unwrap_or("");
                match ev_type {
                    "step.begin" => {
                        step.flush(&mut messages, &mut bubbles, &mut tool_bubble_idx);
                    }
                    "content.part" => {
                        if let Some(part) = ev.get("part") {
                            match part.get("type").and_then(Value::as_str).unwrap_or("") {
                                "think" => {
                                    if let Some(th) = part.get("think").and_then(Value::as_str) {
                                        step.thinking.push_str(th);
                                    }
                                }
                                "text" => {
                                    if let Some(tx) = part.get("text").and_then(Value::as_str) {
                                        step.text.push_str(tx);
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    "tool.call" => {
                        let id = ev
                            .get("toolCallId")
                            .or_else(|| ev.get("uuid"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let name = ev
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("Tool")
                            .to_string();
                        let args = ev
                            .get("args")
                            .map(|v| {
                                if let Some(s) = v.as_str() {
                                    if s.trim().is_empty() {
                                        "{}".to_string()
                                    } else {
                                        s.to_string()
                                    }
                                } else if v.is_null() {
                                    "{}".to_string()
                                } else {
                                    v.to_string()
                                }
                            })
                            .unwrap_or_else(|| "{}".to_string());
                        if !id.is_empty() {
                            tool_names.insert(id.clone(), name.clone());
                            pending_tool_ids.insert(id.clone());
                            step.tool_calls.push(ToolCall {
                                id,
                                name,
                                arguments: Some(args),
                                thought_signature: None,
                                stream_index: None,
                            });
                        }
                    }
                    "step.end" => {
                        step.flush(&mut messages, &mut bubbles, &mut tool_bubble_idx);
                    }
                    "tool.result" => {
                        step.flush(&mut messages, &mut bubbles, &mut tool_bubble_idx);
                        let id = ev
                            .get("toolCallId")
                            .or_else(|| ev.get("parentUuid"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let res = ev.get("result");
                        let output = extract_tool_result_text(res);
                        let is_error = res
                            .and_then(|r| r.get("isError"))
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let name = tool_names
                            .get(&id)
                            .cloned()
                            .unwrap_or_else(|| "Tool".to_string());
                        if !id.is_empty() {
                            pending_tool_ids.remove(&id);
                            let mut tool_msg = Message::tool_result(&id, &output);
                            tool_msg.name = Some(name.clone());
                            messages.push(tool_msg);
                        }
                        if let Some(&idx) = tool_bubble_idx.get(&id)
                            && let Some(b) = bubbles.get_mut(idx)
                        {
                            if !output.trim().is_empty() {
                                b.text = output;
                            }
                            b.tool_ok = Some(!is_error);
                        } else if !output.trim().is_empty() {
                            bubbles.push(HistoryBubble {
                                role: "tool".to_string(),
                                text: output,
                                thinking: String::new(),
                                tool_name: Some(name),
                                tool_arguments: None,
                                tool_ok: Some(!is_error),
                            });
                        }
                        if pending_tool_ids.is_empty() {
                            flush_deferred_users(&mut deferred_users, &mut messages, &mut bubbles);
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    step.flush(&mut messages, &mut bubbles, &mut tool_bubble_idx);
    flush_deferred_users(&mut deferred_users, &mut messages, &mut bubbles);
    ParsedWire {
        messages,
        bubbles,
        model,
        thinking,
        permission,
        work_dir,
    }
}

fn extract_tool_result_text(result: Option<&Value>) -> String {
    let Some(res) = result else {
        return String::new();
    };
    if let Some(output) = res.get("output") {
        let extracted = extract_text_from_parts(Some(output));
        if !extracted.is_empty() {
            return extracted;
        }
        if !output.is_null() {
            return output.to_string();
        }
    }
    if let Some(err) = res.get("error") {
        let extracted = extract_text_from_parts(Some(err));
        if !extracted.is_empty() {
            return extracted;
        }
    }
    if let Some(msg) = res.get("message").and_then(Value::as_str) {
        return msg.to_string();
    }
    String::new()
}

fn extract_user_parts(content: Option<&Value>) -> (String, Vec<ContentPart>) {
    let Some(val) = content else {
        return (String::new(), Vec::new());
    };
    if let Some(s) = val.as_str() {
        return (s.to_string(), Vec::new());
    }
    let Some(arr) = val.as_array() else {
        return (String::new(), Vec::new());
    };
    let mut texts = Vec::new();
    let mut media = Vec::new();
    for part in arr {
        match part.get("type").and_then(Value::as_str).unwrap_or("") {
            "text" => {
                if let Some(t) = part.get("text").and_then(Value::as_str) {
                    texts.push(t);
                }
            }
            "image_url" => {
                let url = part
                    .get("imageUrl")
                    .or_else(|| part.get("image_url"))
                    .and_then(|v| v.get("url").and_then(Value::as_str).or_else(|| v.as_str()));
                if let Some(u) = url
                    && !u.is_empty()
                {
                    media.push(ContentPart::ImageUrl {
                        image_url: ImageUrl {
                            url: u.to_string(),
                            id: None,
                        },
                    });
                }
            }
            _ => {}
        }
    }
    (texts.join("\n"), media)
}

fn extract_text_from_parts(content: Option<&Value>) -> String {
    let Some(val) = content else {
        return String::new();
    };
    if let Some(s) = val.as_str() {
        return s.to_string();
    }
    let Some(arr) = val.as_array() else {
        return String::new();
    };
    let mut out = Vec::new();
    for part in arr {
        if part.get("type").and_then(Value::as_str) == Some("text")
            && let Some(t) = part.get("text").and_then(Value::as_str)
        {
            out.push(t);
        }
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_wire_jsonl_filtering_injections_and_reconstructing_turns() {
        let dir = tempfile::tempdir().unwrap();
        let wire = dir.path().join("wire.jsonl");
        let lines = [
            r#"{"type":"config.update","modelAlias":"commandcode/deepseek/deepseek-v4.1-flash","thinkingLevel":"high"}"#,
            r#"{"type":"permission.set_mode","mode":"auto"}"#,
            r#"{"type":"context.append_message","message":{"role":"user","content":[{"type":"text","text":"<system-reminder>env</system-reminder>"}],"origin":{"kind":"injection"}}}"#,
            r#"{"type":"context.append_message","message":{"role":"user","content":[{"type":"text","text":"你是什么模型"}],"origin":{"kind":"user"}}}"#,
            r#"{"type":"context.append_loop_event","event":{"type":"step.begin","step":1}}"#,
            r#"{"type":"context.append_loop_event","event":{"type":"content.part","part":{"type":"think","think":"简短回答"}}}"#,
            r#"{"type":"context.append_loop_event","event":{"type":"content.part","part":{"type":"text","text":"我是 LMcode。"}}}"#,
            r#"{"type":"context.append_loop_event","event":{"type":"tool.call","toolCallId":"c1","name":"Read","args":{"path":"a.rs"}}}"#,
            r#"{"type":"context.append_loop_event","event":{"type":"step.end"}}"#,
            r#"{"type":"context.append_loop_event","event":{"type":"tool.result","toolCallId":"c1","result":{"output":"fn main() {}"}}}"#,
        ];
        std::fs::write(&wire, lines.join("\n")).unwrap();

        let parsed = parse_wire_jsonl(&wire);
        assert_eq!(
            parsed.model.as_deref(),
            Some("commandcode/deepseek/deepseek-v4.1-flash")
        );
        assert_eq!(parsed.thinking.as_deref(), Some("high"));
        assert_eq!(parsed.permission.as_deref(), Some("auto"));
        assert_eq!(parsed.messages.len(), 3); // user, assistant, tool_result
        assert_eq!(parsed.bubbles.len(), 3);
        assert_eq!(parsed.bubbles[0].role, "user");
        assert_eq!(parsed.bubbles[0].text, "你是什么模型");
        assert_eq!(parsed.bubbles[1].role, "assistant");
        assert_eq!(parsed.bubbles[1].thinking, "简短回答");
        assert_eq!(parsed.bubbles[1].text, "我是 LMcode。");
        assert_eq!(parsed.bubbles[2].role, "tool");
        assert_eq!(parsed.bubbles[2].tool_name.as_deref(), Some("Read"));
        assert_eq!(
            parsed.bubbles[2].tool_arguments.as_deref(),
            Some(r#"{"path":"a.rs"}"#)
        );
        assert_eq!(parsed.bubbles[2].text, "fn main() {}");
    }

    #[test]
    fn parses_undo_clear_compaction_array_tool_results_and_deferred_steers() {
        let dir = tempfile::tempdir().unwrap();
        let wire = dir.path().join("wire.jsonl");
        let lines = [
            r#"{"type":"context.append_message","message":{"role":"user","content":[{"type":"text","text":"old turn"}],"origin":{"kind":"user"}}}"#,
            r#"{"type":"context.clear"}"#,
            r#"{"type":"context.append_message","message":{"role":"user","content":[{"type":"text","text":"first"}],"origin":{"kind":"user"}}}"#,
            r#"{"type":"context.append_loop_event","event":{"type":"step.begin","step":1}}"#,
            r#"{"type":"context.append_loop_event","event":{"type":"tool.call","toolCallId":"c1","name":"Bash"}}"#,
            r#"{"type":"context.append_loop_event","event":{"type":"step.end"}}"#,
            // Steer arrives while tool call c1 is still pending — must be deferred after tool result!
            r#"{"type":"context.append_message","message":{"role":"user","content":[{"type":"text","text":"steered"}],"origin":{"kind":"user"}}}"#,
            r#"{"type":"context.append_loop_event","event":{"type":"tool.result","toolCallId":"c1","result":{"output":[{"type":"text","text":"line1"},{"type":"text","text":"line2"}]}}}"#,
            r#"{"type":"context.undo","count":1}"#,
            r#"{"type":"context.apply_compaction","summary":"kept summary","compactedCount":2}"#,
        ];
        std::fs::write(&wire, lines.join("\n")).unwrap();

        let parsed = parse_wire_jsonl(&wire);
        // After clear -> [first, assistant(c1), tool(c1), steered] -> undo(1) removes steered -> [first, assistant(c1), tool(c1)]
        // -> apply_compaction(compactedCount=2) replaces [first, assistant(c1)] with CompactionSummary -> [summary, tool(c1)]
        assert_eq!(parsed.messages.len(), 2);
        assert!(matches!(
            parsed.messages[0].origin,
            Some(MessageOrigin::CompactionSummary)
        ));
        assert!(parsed.messages[0].text().contains("kept summary"));
        assert_eq!(parsed.messages[1].role, Role::Tool);
        assert_eq!(parsed.messages[1].text(), "line1\nline2");
        assert!(parsed.bubbles.iter().any(|b| b.role == "notice"));
    }

    #[test]
    fn rename_legacy_session_rejects_blank_and_prunes_deleted_index() {
        let dir = tempfile::tempdir().unwrap();
        let sess_dir = dir.path().join("s1");
        std::fs::create_dir_all(&sess_dir).unwrap();
        std::fs::write(sess_dir.join("state.json"), r#"{"title":"old"}"#).unwrap();
        assert!(rename_legacy_session(&sess_dir, "   ").is_err());
        rename_legacy_session(&sess_dir, "  New Title  ").unwrap();
        let updated: Value =
            serde_json::from_str(&std::fs::read_to_string(sess_dir.join("state.json")).unwrap())
                .unwrap();
        assert_eq!(updated["title"], "New Title");

        let idx = dir.path().join("session_index.jsonl");
        std::fs::write(
            &idx,
            "{\"sessionId\":\"s1\",\"sessionDir\":\"a\",\"workDir\":\"w\"}\n{\"sessionId\":\"s2\",\"sessionDir\":\"b\",\"workDir\":\"w\"}\n",
        )
        .unwrap();
        prune_session_index(&idx, "s1");
        let after = std::fs::read_to_string(&idx).unwrap();
        assert!(!after.contains("\"s1\""));
        assert!(after.contains("\"s2\""));
    }
}
