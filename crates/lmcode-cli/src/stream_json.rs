//! stream-json prompt-mode output (Claude Code compatible NDJSON).
//!
//! `lm -p "…" --output-format stream-json` and `lm stream-json` emit one JSON
//! event per line on stdout: a `system/init` event, `assistant` message events
//! carrying text / thinking / tool_use content blocks, `user` events carrying
//! tool_result blocks, `control_request` events for bidirectional approvals,
//! and a final `result` event (with `session_id` and `usage`).

use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use lmcode_core::agent::TurnUi;
use lmcode_core::config::PermissionMode;
use serde_json::json;
use tokio::sync::{mpsc, oneshot};

#[derive(Default)]
struct PendingApprovalState {
    closed: bool,
    waiters: HashMap<String, oneshot::Sender<bool>>,
}

type PendingApprovals = Arc<Mutex<PendingApprovalState>>;

const ALLOWED_IMAGE_MIMES: &[&str] = &["image/png", "image/jpeg", "image/gif", "image/webp"];
const MAX_STDIN_IMAGE_BYTES: usize = 20 * 1024 * 1024;

/// NDJSON UI for `--output-format stream-json` and `lm stream-json`.
pub struct StreamJsonUi {
    session_id: Option<String>,
    pending_text: String,
    pending_thinking: String,
    /// Only true when the caller explicitly opted into yolo / bypass-permissions
    /// mode. Otherwise headless `Ask` outcomes either route through
    /// `control_request` (when `pending_approvals` is wired) or fail closed.
    allow_headless_approve: bool,
    pending_approvals: Option<PendingApprovals>,
    req_counter: u64,
}

impl StreamJsonUi {
    /// Emit the `system/init` event and return the UI (fail-closed approvals by default).
    pub fn new(session_id: Option<&str>) -> Self {
        write_line(&json!({
            "type": "system",
            "subtype": "init",
            "session_id": session_id,
        }));
        Self {
            session_id: session_id.map(str::to_string),
            pending_text: String::new(),
            pending_thinking: String::new(),
            allow_headless_approve: false,
            pending_approvals: None,
            req_counter: 0,
        }
    }

    /// Allow headless auto-approval (only for explicit yolo / bypass-permissions mode).
    pub fn with_headless_approval(mut self, allow: bool) -> Self {
        self.allow_headless_approve = allow;
        self
    }

    /// Enable bidirectional `control_request` / `control_response` approval flow.
    fn with_pending_approvals(mut self, pending: PendingApprovals) -> Self {
        self.pending_approvals = Some(pending);
        self
    }

    fn flush_thinking(&mut self) {
        if self.pending_thinking.is_empty() {
            return;
        }
        let thinking = std::mem::take(&mut self.pending_thinking);
        write_line(&json!({
            "type": "assistant",
            "session_id": self.session_id,
            "message": {
                "role": "assistant",
                "content": [{ "type": "thinking", "thinking": thinking }],
            },
        }));
    }

    fn flush_text(&mut self) {
        if self.pending_text.is_empty() {
            return;
        }
        let text = std::mem::take(&mut self.pending_text);
        write_line(&json!({
            "type": "assistant",
            "session_id": self.session_id,
            "message": {
                "role": "assistant",
                "content": [{ "type": "text", "text": text }],
            },
        }));
    }

    /// Emit the final `result` event with optional token usage counters.
    pub fn finish_with_usage(&mut self, interrupted: bool, usage: Option<(u64, u64)>) {
        self.flush_thinking();
        self.flush_text();
        let mut payload = json!({
            "type": "result",
            "subtype": if interrupted { "error" } else { "success" },
            "is_error": interrupted,
            "result": if interrupted { "interrupted" } else { "ok" },
            "session_id": self.session_id,
        });
        if let Some((input_tokens, output_tokens)) = usage
            && (input_tokens > 0 || output_tokens > 0)
        {
            payload["usage"] = json!({
                "input_tokens": input_tokens,
                "output_tokens": output_tokens,
            });
        }
        write_line(&payload);
    }

    /// Emit an error `result` event without crashing the persistent stream-json loop.
    pub fn finish_error(&mut self, message: &str) {
        self.flush_thinking();
        self.flush_text();
        write_line(&json!({
            "type": "result",
            "subtype": "error",
            "is_error": true,
            "result": message,
            "session_id": self.session_id,
        }));
    }

    /// Emit a session resume hint meta event (Claude Code / TS CLI parity).
    pub fn emit_resume_hint(&self, session_id: &str) {
        write_line(&json!({
            "role": "meta",
            "type": "session.resume_hint",
            "session_id": session_id,
            "command": format!("lm -r {session_id}"),
            "content": format!("恢复此会话：lm -r {session_id}"),
        }));
    }
}

#[async_trait::async_trait]
impl TurnUi for StreamJsonUi {
    async fn text_delta(&mut self, text: &str) {
        self.pending_text.push_str(text);
    }

    async fn think_delta(&mut self, text: &str) {
        self.pending_thinking.push_str(text);
    }

    async fn tool_start(&mut self, id: &str, name: &str, arguments: &str) {
        self.flush_thinking();
        self.flush_text();
        let input: serde_json::Value =
            serde_json::from_str(arguments).unwrap_or(serde_json::Value::Null);
        write_line(&json!({
            "type": "assistant",
            "session_id": self.session_id,
            "message": {
                "role": "assistant",
                "content": [{ "type": "tool_use", "id": id, "name": name, "input": input }],
            },
        }));
    }

    async fn tool_end(&mut self, id: &str, name: &str, ok: bool, result: &str) {
        write_line(&json!({
            "type": "user",
            "session_id": self.session_id,
            "message": {
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": id,
                    "tool_name": name,
                    "is_error": !ok,
                    "content": result,
                }],
            },
        }));
    }

    async fn step_retrying(
        &mut self,
        _next_attempt: u32,
        _max_attempts: u32,
        _delay_ms: u64,
        _reason: &str,
    ) {
        self.pending_text.clear();
        self.pending_thinking.clear();
    }

    async fn approve(&mut self, name: &str, arguments: &str) -> bool {
        if self.allow_headless_approve {
            return true;
        }
        if let Some(pending) = &self.pending_approvals {
            self.req_counter += 1;
            let request_id = format!("req_{}_{}", std::process::id(), self.req_counter);
            let input: serde_json::Value =
                serde_json::from_str(arguments).unwrap_or(serde_json::Value::Null);
            let (tx, rx) = oneshot::channel();
            {
                let Ok(mut guard) = pending.lock() else {
                    return false;
                };
                if guard.closed {
                    return false;
                }
                guard.waiters.insert(request_id.clone(), tx);
            }
            write_line(&json!({
                "type": "control_request",
                "request_id": request_id,
                "tool_use": {
                    "id": request_id,
                    "name": name,
                    "input": input,
                },
            }));
            return rx.await.unwrap_or(false);
        }
        self.notice(&format!(
            "headless stream-json mode denied interactive approval for {name} (use yolo permission mode to auto-approve)"
        ))
        .await;
        false
    }

    async fn notice(&mut self, message: &str) {
        write_line(&json!({
            "type": "system",
            "subtype": "notice",
            "session_id": self.session_id,
            "message": message,
        }));
    }
}

fn write_line(value: &serde_json::Value) {
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, "{value}");
    let _ = stdout.flush();
}

/// Options for the hidden `stream-json` sub-command (cc-connect protocol).
pub struct StreamJsonCommand {
    pub config_path: Option<PathBuf>,
    pub resume: Option<String>,
    pub model: Option<String>,
    pub system_prompt: Option<String>,
    pub append_system_prompt: Option<String>,
    pub permission_mode: Option<String>,
    pub allowed_tools: Option<String>,
    pub disallowed_tools: Option<String>,
    pub effort: Option<String>,
    pub max_context_tokens: Option<u64>,
    pub skills_dirs: Vec<PathBuf>,
}

fn parse_tool_list(raw: Option<&str>) -> Vec<String> {
    raw.unwrap_or("")
        .split([',', ' '])
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect()
}

fn filter_tools(
    tools: Vec<Arc<dyn lmcode_core::tools::Tool>>,
    allowed: &[String],
    disallowed: &[String],
) -> Vec<Arc<dyn lmcode_core::tools::Tool>> {
    tools
        .into_iter()
        .filter(|tool| {
            let name = tool.name();
            if !allowed.is_empty() && !allowed.iter().any(|a| a.eq_ignore_ascii_case(name)) {
                return false;
            }
            if disallowed.iter().any(|d| d.eq_ignore_ascii_case(name)) {
                return false;
            }
            true
        })
        .collect()
}

/// Hidden `lm stream-json` entry point: reads stream-json user messages and
/// `control_response` replies on stdin while running turns on a worker task
/// so approvals never deadlock, and emits NDJSON events on stdout.
pub async fn run_stream_json(command: StreamJsonCommand) -> anyhow::Result<()> {
    use tokio::io::AsyncBufReadExt;

    const SYSTEM_PROMPT: &str = include_str!("system.md");

    let config = lmcode_core::config::load_config(command.config_path.as_deref())?;
    let resolved = lmcode_core::config::resolve_model(&config, command.model.as_deref())?;
    let wire_model = resolved.model.clone();
    let display_name = resolved.display_name.clone();
    let max_context_size = command.max_context_tokens.or(resolved.max_context_size);
    let max_output_size = resolved.max_output_size;
    let image_in = resolved.image_in;
    let video_in = resolved.video_in;
    let base_url = resolved.base_url.clone();
    let api_key = resolved.api_key.clone();
    let provider = lmcode_llm::providers::create_provider(resolved.into_provider_config())?;

    let cwd = std::env::current_dir()?;
    let store = lmcode_core::session::SessionStore::new();
    let session = if let Some(id) = &command.resume {
        match store.load(&cwd, id) {
            Ok(session) => session,
            Err(error) => {
                eprintln!("[stream-json] warning: cannot resume session {id}: {error}");
                store.create(&cwd, &display_name)?
            }
        }
    } else {
        store.create(&cwd, &display_name)?
    };
    let session_id = session.id().to_string();

    let assembled = crate::assemble_tools(crate::ToolAssemblyInput {
        cwd: &cwd,
        session_id: &session_id,
        provider: Arc::clone(&provider),
        base_url,
        api_key,
        image_in,
        video_in,
        max_context_size,
        max_output_size,
        skills_dirs: &command.skills_dirs,
    })
    .await;

    let allowed = parse_tool_list(command.allowed_tools.as_deref());
    let disallowed = parse_tool_list(command.disallowed_tools.as_deref());
    let tools = filter_tools(assembled.tools, &allowed, &disallowed);

    let mut system_prompt = command
        .system_prompt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(SYSTEM_PROMPT)
        .to_string();
    if let Some(extra) = &command.append_system_prompt {
        system_prompt.push_str("\n\n");
        system_prompt.push_str(extra);
    }
    if !assembled.skills.is_empty() {
        system_prompt.push_str("\n\n");
        system_prompt.push_str(&lmcode_core::skill::render_skill_prompt(&assembled.skills));
    }

    let mut agent = lmcode_core::agent::Agent::new(provider, tools, system_prompt, cwd.clone());
    agent.attach_provider_slot(assembled.provider_slot);
    agent.attach_permission_handle(assembled.permission_handle);
    agent.apply_permission_config(&config);
    agent.apply_loop_control_config(&config);
    agent.set_image_in(image_in);
    let resumed_thinking = command
        .resume
        .as_ref()
        .map(|_| session.state.thinking.as_str());
    if let Some(thinking) = crate::resolve_initial_thinking(
        &config,
        &wire_model,
        resumed_thinking,
        command.effort.as_deref(),
    ) {
        agent.set_thinking_level(Some(thinking));
    }
    let mut allow_headless_approve =
        matches!(config.default_permission_mode, Some(PermissionMode::Yolo));
    let mut plan_requested = false;
    if let Some(mode) = command.permission_mode.as_deref() {
        match mode.trim().to_ascii_lowercase().as_str() {
            "yolo" | "bypasspermissions" | "bypass-permissions" => {
                agent.set_permission_mode(PermissionMode::Yolo);
                allow_headless_approve = true;
            }
            "auto" | "acceptedits" | "accept-edits" => {
                agent.set_permission_mode(PermissionMode::Auto);
                allow_headless_approve = false;
            }
            "plan" => {
                agent.set_permission_mode(PermissionMode::Manual);
                allow_headless_approve = false;
                plan_requested = true;
            }
            "manual" | "default" | "dontask" => {
                agent.set_permission_mode(PermissionMode::Manual);
                allow_headless_approve = false;
            }
            _ => {}
        }
    }
    agent.attach_plan(Arc::clone(&assembled.plan_handle));
    agent.attach_goal(assembled.goal_handle);
    agent.attach_cron(assembled.cron_handle);
    agent.attach_evidence_snapshot(assembled.evidence_snapshot);
    agent.set_compaction_limits(
        max_context_size.unwrap_or(0),
        max_output_size.unwrap_or(8192),
    );
    agent.attach_session(session);
    if let Some(memo_store) = assembled.memo_store {
        agent.attach_memo_store(memo_store);
    }
    if plan_requested {
        let _ = assembled
            .plan_handle
            .lock()
            .await
            .enter(&lmcode_core::config::lmcode_home(), true);
    }

    let pending_approvals: PendingApprovals = Arc::new(Mutex::new(PendingApprovalState::default()));
    let mut ui = StreamJsonUi::new(agent.session_id())
        .with_headless_approval(allow_headless_approve)
        .with_pending_approvals(Arc::clone(&pending_approvals));

    // Decouple stdin reading from turn execution so `control_response` arrives
    // while a turn is suspended awaiting `TurnUi::approve`.
    let (turn_tx, mut turn_rx) = mpsc::unbounded_channel::<(String, Vec<String>)>();
    let lsp_registry = assembled.lsp_registry;
    let worker = tokio::spawn(async move {
        let _mcp_keepalive = assembled.mcp_manager;
        while let Some((text, images)) = turn_rx.recv().await {
            let before = agent.usage();
            let result = agent.run_turn_with_images(&text, &images, &mut ui).await;
            let after = agent.usage();
            let delta_in = after
                .total
                .input_tokens
                .saturating_sub(before.total.input_tokens);
            let delta_out = after
                .total
                .output_tokens
                .saturating_sub(before.total.output_tokens);
            match result {
                Ok(outcome) => {
                    ui.finish_with_usage(outcome.interrupted, Some((delta_in, delta_out)))
                }
                Err(error) => ui.finish_error(&error.to_string()),
            }
        }
        if let Some(id) = agent.session_id() {
            ui.emit_resume_hint(id);
        }
        agent.extract_memories_on_exit().await;
    });

    let stdin = tokio::io::BufReader::new(tokio::io::stdin());
    let mut lines = stdin.lines();
    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let value: serde_json::Value = match serde_json::from_str(trimmed) {
            Ok(value) => value,
            Err(_) => continue,
        };
        match value["type"].as_str() {
            Some("user") => {
                if let Some(payload) = extract_user_input(&value) {
                    let _ = turn_tx.send(payload);
                }
            }
            Some("control_response") => {
                if let Some(request_id) = value["response"]["request_id"].as_str() {
                    let allow = value["response"]["response"]["behavior"].as_str() == Some("allow");
                    if let Ok(mut guard) = pending_approvals.lock()
                        && let Some(responder) = guard.waiters.remove(request_id)
                    {
                        let _ = responder.send(allow);
                    }
                }
            }
            Some("control_request") => {
                let request_id = value["request_id"].clone();
                write_line(&json!({
                    "type": "control_response",
                    "response": { "subtype": "success", "request_id": request_id },
                }));
            }
            _ => {}
        }
    }

    // Stdin closed: mark closed and reject any pending approvals before joining
    // the worker so shutdown never deadlocks even if the worker asks for approval
    // after EOF.
    if let Ok(mut guard) = pending_approvals.lock() {
        guard.closed = true;
        for (_, responder) in guard.waiters.drain() {
            let _ = responder.send(false);
        }
    }
    drop(turn_tx);
    let _ = worker.await;
    lsp_registry.stop_all().await;
    Ok(())
}

fn estimate_base64_bytes(b64: &str) -> usize {
    let padding = if b64.ends_with("==") {
        2
    } else if b64.ends_with('=') {
        1
    } else {
        0
    };
    (b64.len() * 3 / 4).saturating_sub(padding)
}

/// Extract text and validated base64 image data URLs from a stream-json `user`
/// event. Supports both `"content": "plain string"` and `"content": [...]`.
pub(crate) fn extract_user_input(value: &serde_json::Value) -> Option<(String, Vec<String>)> {
    let content = value.get("message")?.get("content")?;
    if let Some(text) = content.as_str() {
        let trimmed = text.trim();
        return (!trimmed.is_empty()).then(|| (text.to_string(), Vec::new()));
    }
    let blocks = content.as_array()?;
    let mut texts: Vec<String> = Vec::new();
    let mut images: Vec<String> = Vec::new();
    for block in blocks {
        match block["type"].as_str() {
            Some("text") => {
                if let Some(text) = block["text"].as_str()
                    && !text.is_empty()
                {
                    texts.push(text.to_string());
                }
            }
            Some("image") => {
                if let Some(source) = block.get("source")
                    && source["type"].as_str() == Some("base64")
                    && let (Some(mime), Some(raw_data)) =
                        (source["media_type"].as_str(), source["data"].as_str())
                {
                    let mime_norm = mime.trim().to_ascii_lowercase();
                    let compact: String = raw_data
                        .chars()
                        .filter(|c| !c.is_ascii_whitespace())
                        .collect();
                    if ALLOWED_IMAGE_MIMES.contains(&mime_norm.as_str())
                        && !compact.is_empty()
                        && estimate_base64_bytes(&compact) <= MAX_STDIN_IMAGE_BYTES
                    {
                        images.push(format!("data:{mime_norm};base64,{compact}"));
                    }
                }
            }
            _ => {}
        }
    }
    let combined_text = texts.join("\n");
    if combined_text.trim().is_empty() && images.is_empty() {
        None
    } else {
        Some((combined_text, images))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn extract_user_input_handles_strings_arrays_and_images() {
        // Plain string content.
        let value = json!({"type":"user","message":{"content":"hello world"}});
        assert_eq!(
            extract_user_input(&value),
            Some(("hello world".to_string(), vec![]))
        );

        // Normal single text block.
        let value = json!({"type":"user","message":{"content":[{"type":"text","text":"hi"}]}});
        assert_eq!(extract_user_input(&value), Some(("hi".to_string(), vec![])));

        // Multiple text blocks are joined with newlines.
        let value = json!({"type":"user","message":{"content":[
            {"type":"text","text":"a"}, {"type":"text","text":"b"}
        ]}});
        assert_eq!(
            extract_user_input(&value),
            Some(("a\nb".to_string(), vec![]))
        );

        // Image-only message is preserved as data URL.
        let value = json!({"type":"user","message":{"content":[{
            "type":"image",
            "source":{"type":"base64","media_type":"image/png","data":"iVBORw=="}
        }]}});
        assert_eq!(
            extract_user_input(&value),
            Some((
                String::new(),
                vec!["data:image/png;base64,iVBORw==".to_string()]
            ))
        );

        // Unsupported image mime (e.g. SVG) is rejected.
        let value = json!({"type":"user","message":{"content":[{
            "type":"image",
            "source":{"type":"base64","media_type":"image/svg+xml","data":"PHN2Zz4="}
        }]}});
        assert_eq!(extract_user_input(&value), None);

        // Non-text blocks only → nothing to run.
        let value =
            json!({"type":"user","message":{"content":[{"type":"tool_result","content":"x"}]}});
        assert_eq!(extract_user_input(&value), None);

        // Malformed / missing fields never panic.
        assert_eq!(extract_user_input(&json!({"type":"user"})), None);
        assert_eq!(extract_user_input(&json!({})), None);
        assert_eq!(extract_user_input(&json!(null)), None);
    }

    #[tokio::test]
    async fn headless_approval_fails_closed_unless_explicitly_enabled() {
        let mut denied_ui = StreamJsonUi {
            session_id: None,
            pending_text: String::new(),
            pending_thinking: String::new(),
            allow_headless_approve: false,
            pending_approvals: None,
            req_counter: 0,
        };
        assert!(!denied_ui.approve("Bash", r#"{"command":"rm -rf /"}"#).await);

        let mut yolo_ui = StreamJsonUi {
            session_id: None,
            pending_text: String::new(),
            pending_thinking: String::new(),
            allow_headless_approve: true,
            pending_approvals: None,
            req_counter: 0,
        };
        assert!(yolo_ui.approve("Bash", r#"{"command":"echo ok"}"#).await);
    }

    #[tokio::test]
    async fn approval_after_stdin_eof_returns_false_without_deadlocking() {
        let pending: PendingApprovals = Arc::new(Mutex::new(PendingApprovalState {
            closed: true,
            waiters: HashMap::new(),
        }));
        let mut ui = StreamJsonUi {
            session_id: None,
            pending_text: String::new(),
            pending_thinking: String::new(),
            allow_headless_approve: false,
            pending_approvals: Some(Arc::clone(&pending)),
            req_counter: 0,
        };
        let approved = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            ui.approve("Bash", r#"{"command":"ls"}"#),
        )
        .await
        .expect("approve after EOF must not deadlock");
        assert!(!approved);
        assert!(pending.lock().unwrap().waiters.is_empty());
    }
}
