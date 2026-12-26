//! Minimal agent turn loop — the Rust seed of `packages/agent-core`'s turn engine.
//!
//! One user turn: stream a model response, execute any requested tool calls
//! (asking for approval when required), feed the results back, and repeat
//! until the model replies without tool calls or the step limit is hit.

use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use futures_util::StreamExt;
use lmcode_llm::LlmError;
use lmcode_llm::generate::assemble_parts;
use lmcode_llm::message::{
    ContentPart, ImageUrl, Message, MessageOrigin, Role, StreamedMessagePart, ToolCall,
};
use lmcode_llm::provider::{ChatProvider, GenerateOptions, StreamedMessage};
use lmcode_llm::tool::Tool as ToolDefinition;
use lmcode_memory::{
    EXIT_EXTRACTION_SYSTEM_PROMPT, MemoKind, MemoStore, PendingTaskRef,
    build_exit_extraction_prompt, parse_memory_memos, parse_resolved_pending_ids,
};

use crate::compaction::{
    CompactionPipeline, estimate_tokens, estimate_tokens_for_messages, render_messages,
};
use crate::config::{FileSandboxMode, PermissionMode, RawConfig};
use crate::error::CoreError;
use crate::permission::SessionApprovals;
use crate::permission_chain::{PermissionRequest, PermissionState, decide};
use crate::retry::{
    DEFAULT_MAX_RETRY_ATTEMPTS, chat_with_retry, is_context_overflow, is_retryable_llm_error,
};
use crate::session::Session;
use crate::tools::{Tool, ToolResult};

const DEFAULT_MAX_STEPS: usize = 50;

/// Buffer for text steered into an active turn.
///
/// `submit` returns false when no turn is running, so the caller can start
/// one. While a turn is running, the text waits here and the loop appends it
/// before the next model call.
pub struct SteerSlot {
    active: AtomicBool,
    pending: std::sync::Mutex<Vec<Message>>,
}

impl SteerSlot {
    fn new() -> Self {
        Self {
            active: AtomicBool::new(false),
            pending: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// Queue `text` as a user prompt. Returns false when the agent is idle.
    pub fn submit(&self, text: &str) -> bool {
        if !self.active.load(Ordering::SeqCst) {
            return false;
        }
        self.pending
            .lock()
            .expect("steer lock")
            .push(user_prompt(text));
        true
    }

    fn activate(&self) {
        self.active.store(true, Ordering::SeqCst);
    }

    fn deactivate(&self) {
        self.active.store(false, Ordering::SeqCst);
    }

    fn take(&self) -> Vec<Message> {
        std::mem::take(&mut *self.pending.lock().expect("steer lock"))
    }

    fn clear(&self) {
        self.pending.lock().expect("steer lock").clear();
    }
}

struct TurnActiveGuard(Arc<SteerSlot>);

impl Drop for TurnActiveGuard {
    fn drop(&mut self) {
        self.0.deactivate();
    }
}

fn user_prompt(text: impl Into<String>) -> Message {
    Message::user(text).with_origin(MessageOrigin::User)
}

fn user_prompt_with_images(text: &str, images: &[String]) -> Message {
    if text.is_empty() {
        let content = images
            .iter()
            .map(|url| ContentPart::ImageUrl {
                image_url: ImageUrl {
                    url: url.clone(),
                    id: None,
                },
            })
            .collect();
        return Message {
            role: Role::User,
            name: None,
            content,
            tool_calls: Vec::new(),
            tool_call_id: None,
            partial: None,
            origin: Some(MessageOrigin::User),
        };
    }
    Message::user_with_images(text, images).with_origin(MessageOrigin::User)
}

fn injection_message(text: impl Into<String>) -> Message {
    variant_injection(text, "host")
}

fn variant_injection(text: impl Into<String>, variant: &str) -> Message {
    Message::user(text).with_origin(MessageOrigin::Injection {
        variant: Some(variant.to_string()),
    })
}

/// Count characters of visible text + reasoning inside streamed parts.
fn partial_content_chars(parts: &[StreamedMessagePart]) -> usize {
    parts
        .iter()
        .map(|part| match part {
            StreamedMessagePart::Content(ContentPart::Text { text }) => text.chars().count(),
            StreamedMessagePart::Content(ContentPart::Think { think, .. }) => think.chars().count(),
            _ => 0,
        })
        .sum()
}

/// Choose which streamed parts to salvage when a step fails or is cancelled.
///
/// If the failing attempt already streamed text/thinking, keep it verbatim
/// (it is already visible in the UI). Otherwise, if an earlier retry attempt in
/// this same step streamed richer partial text/thinking before `step_retrying`
/// cleared it, replay that attempt's text/thinking back to `ui` so the screen
/// and saved session history both keep the salvaged work.
async fn choose_and_replay_salvage_parts(
    current: Vec<StreamedMessagePart>,
    best_prior: Vec<StreamedMessagePart>,
    ui: &mut dyn TurnUi,
) -> Vec<StreamedMessagePart> {
    if partial_content_chars(&current) > 0 {
        return current;
    }
    if partial_content_chars(&best_prior) > 0 {
        for part in &best_prior {
            match part {
                StreamedMessagePart::Content(ContentPart::Think { think, .. })
                    if !think.is_empty() =>
                {
                    ui.think_delta(think).await;
                }
                StreamedMessagePart::Content(ContentPart::Text { text }) if !text.is_empty() => {
                    ui.text_delta(text).await;
                }
                _ => {}
            }
        }
        return best_prior;
    }
    Vec::new()
}

/// Build the internal continuation injection pushed by [`Agent::resume_interrupted_turn`].
///
/// Tagged with [`RESUME_INTERRUPTED_VARIANT`] so UIs hide it as a synthetic user
/// bubble, `undo(1)` treats the resumed work as part of the same logical turn,
/// and all providers (including Anthropic/DeepSeek/OpenAI/Gemini that drop or
/// strip prior unsigned thinking blocks) still inherit the interrupted step's
/// latest reasoning conclusions.
fn build_resume_injection(history: &[Message]) -> Message {
    let turn_start = history
        .iter()
        .rposition(|m| m.is_real_user_prompt())
        .unwrap_or(0);
    let turn_slice = &history[turn_start..];
    let completed_tools = turn_slice.iter().filter(|m| m.role == Role::Tool).count();

    let last_is_assistant = history.last().is_some_and(|m| m.role == Role::Assistant);
    let mut saved_thinking = String::new();
    let mut had_partial_answer = false;
    if last_is_assistant && let Some(last) = history.last() {
        for part in &last.content {
            match part {
                ContentPart::Think {
                    think, redacted, ..
                } if !*redacted && !think.trim().is_empty() => {
                    if !saved_thinking.is_empty() {
                        saved_thinking.push('\n');
                    }
                    saved_thinking.push_str(think);
                }
                ContentPart::Text { text } => {
                    let trimmed = text.trim();
                    if !trimmed.is_empty() && trimmed != INTERRUPTED_THINKING_FALLBACK {
                        had_partial_answer = true;
                    }
                }
                _ => {}
            }
        }
    }

    let mut body = String::new();
    if last_is_assistant {
        body.push_str(
            "[断点续跑] 上一轮任务因网络或服务端异常在输出中途中断，以上对话历史已完整保留此前的工具调用、修改结果与已输出内容。\n",
        );
        if had_partial_answer {
            body.push_str(
                "请直接从断点继续完成剩余任务：不要重复已经执行完成的工具操作、文件读取或修改，也不要重复已经输出给用户的内容。\n",
            );
        } else {
            body.push_str(
                "请直接基于已保留的上下文和思考成果继续执行剩余任务，不要重复已经完成的工具操作、文件读取、修改或重新从头推理。\n",
            );
        }
        if !saved_thinking.trim().is_empty() {
            let total_chars = saved_thinking.chars().count();
            let excerpt = if total_chars > MAX_RESUME_THINKING_CHARS {
                let tail: String = saved_thinking
                    .chars()
                    .rev()
                    .take(MAX_RESUME_THINKING_CHARS)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                format!("…[前段思考已省略，保留最近 {MAX_RESUME_THINKING_CHARS} 字]\n{tail}")
            } else {
                saved_thinking
            };
            body.push_str("以下是中断前已完成的思考草稿（供直接衔接）：\n<previous_thinking>\n");
            body.push_str(excerpt.trim());
            body.push_str("\n</previous_thinking>");
        }
    } else if completed_tools > 0 {
        body.push_str(&format!(
            "[断点续跑] 上一轮长任务在完成前述 {completed_tools} 次工具调用后因网络或服务端异常中断，以上工具执行结果与文件变更均已完整保留。\n\
             请基于以上已有结果直接继续下一步执行，不要重复已经完成的操作。"
        ));
    } else {
        body.push_str(
            "[断点续跑] 上一轮任务因连接中断而暂停，请基于以上保留的对话进展直接继续完成剩余任务，不要重复已完成的工作。",
        );
    }

    variant_injection(body, RESUME_INTERRUPTED_VARIANT)
}

/// UI sink the turn loop reports progress to.
#[async_trait]
pub trait TurnUi: Send {
    /// A chunk of assistant-visible text.
    async fn text_delta(&mut self, text: &str);
    /// A chunk of model reasoning ("think") text.
    async fn think_delta(&mut self, text: &str);
    /// A tool call is about to run.
    async fn tool_start(&mut self, id: &str, name: &str, arguments: &str);
    /// A tool call finished; `ok` is false when it failed or was denied.
    /// `result` is a truncated view of the tool output (the model still gets
    /// the full output).
    async fn tool_end(&mut self, id: &str, name: &str, ok: bool, result: &str);
    /// The current streaming step hit a retryable error before any tool ran
    /// and is about to retry; UIs should discard uncommitted partial deltas.
    async fn step_retrying(
        &mut self,
        _next_attempt: u32,
        _max_attempts: u32,
        _delay_ms: u64,
        _reason: &str,
    ) {
    }
    /// Ask the user to approve a tool call. Returning `false` denies it.
    async fn approve(&mut self, name: &str, arguments: &str) -> bool;
    /// Ask a structured question. The default client cannot show one.
    async fn ask_user(
        &mut self,
        questions: &[crate::tools::ask_user::UserQuestion],
    ) -> crate::tools::ask_user::AskUserAnswer {
        let _ = questions;
        crate::tools::ask_user::AskUserAnswer::Unsupported
    }
    /// A short informational notice (compaction, session events).
    async fn notice(&mut self, message: &str);
}

/// Wait for one Ctrl+C. If signal handling is unavailable, waits forever so
/// `select!` callers never mistake initialization failure for an interrupt.
pub async fn wait_for_ctrl_c() {
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Cap tool output forwarded to the UI (the model keeps the full output).
fn truncate_for_ui(output: &str) -> String {
    const MAX_CHARS: usize = 2_000;
    let total = output.chars().count();
    if total <= MAX_CHARS {
        return output.to_string();
    }
    let truncated: String = output.chars().take(MAX_CHARS).collect();
    format!("{truncated}\n… ({} more characters)", total - MAX_CHARS)
}

/// Placeholder text stored on a salvaged partial assistant message when the
/// stream disconnected mid-thinking before emitting visible answer text.
/// Guarantees every LLM provider (OpenAI / Anthropic / Responses / Gemini) sees
/// a non-empty assistant turn while preserving the full thinking block.
pub const INTERRUPTED_THINKING_FALLBACK: &str = "[本步思考尚未输出正文即因连接中断暂停]";

/// Injection variant tag used by [`Agent::resume_interrupted_turn`].
pub const RESUME_INTERRUPTED_VARIANT: &str = "resume_interrupted";

/// Maximum characters of salvaged thinking carried into a checkpoint-resume
/// injection so providers that drop unsigned/prior thinking blocks still inherit
/// the interrupted step's latest reasoning conclusions.
const MAX_RESUME_THINKING_CHARS: usize = 6_000;

/// Returns `true` when `history` ends at an interrupted mid-task checkpoint
/// (either immediately after completed tool outputs with no final assistant
/// reply, or on a salvaged partial assistant message).
pub fn has_resumable_interrupted_progress(history: &[Message]) -> bool {
    match history.last() {
        Some(msg) if msg.role == Role::Tool => true,
        Some(msg) if msg.role == Role::Assistant && msg.partial == Some(true) => true,
        _ => false,
    }
}

/// Outcome of one user turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TurnOutcome {
    /// Number of model steps executed.
    pub steps: usize,
    /// The turn was interrupted (Ctrl+C or cancel).
    pub interrupted: bool,
    /// The step limit was reached while the model still wanted tools.
    pub hit_step_limit: bool,
    /// True when an interrupted turn preserved completed steps and/or partial
    /// streamed thinking/text in `Agent::history` instead of rolling back.
    pub preserved_progress: bool,
}

/// Result of a manual compaction. The history is already persisted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionOutcome {
    pub summary: String,
    pub compacted_count: usize,
    pub tokens_before: u64,
    pub tokens_after: u64,
}

/// One tool call inside a turn. Cancellation while waiting is not a tool error.
enum ToolExec {
    /// Output the model should see. `ok` is false when the call failed.
    Finished(ToolResult),
    /// The user cancelled while the tool was waiting. The turn rolls back.
    Interrupted,
}

/// Session permission posture consumed by [`decide`](crate::permission_chain::decide).
#[derive(Debug, Clone)]
pub struct PermissionRuntime {
    pub mode: PermissionMode,
    pub sandbox: FileSandboxMode,
    pub rules: Vec<crate::config::StoredPermissionRule>,
    pub session_patterns: Vec<String>,
    pub wolfpack_active: bool,
    pub subagent: bool,
}

/// Shared live handle to a parent agent's permission posture (read by subagents).
pub type PermissionHandle = Arc<std::sync::RwLock<PermissionRuntime>>;

impl Default for PermissionRuntime {
    fn default() -> Self {
        Self {
            mode: PermissionMode::Manual,
            sandbox: FileSandboxMode::FullAccess,
            rules: Vec::new(),
            session_patterns: Vec::new(),
            wolfpack_active: false,
            subagent: false,
        }
    }
}

/// Shared provider slot used by [`SwappableProvider`] so switching models on
/// the main [`Agent`] also updates `SubagentRunner` and `GoalGrader`.
pub type ProviderSlot = Arc<std::sync::RwLock<Arc<dyn ChatProvider>>>;

/// Provider wrapper delegating to a [`ProviderSlot`] that can be swapped live.
pub struct SwappableProvider(ProviderSlot);

impl SwappableProvider {
    pub fn new(initial: Arc<dyn ChatProvider>) -> (Self, ProviderSlot) {
        let slot = Arc::new(std::sync::RwLock::new(initial));
        (Self(Arc::clone(&slot)), slot)
    }
}

#[async_trait]
impl ChatProvider for SwappableProvider {
    fn name(&self) -> &str {
        "dynamic"
    }

    fn model_name(&self) -> &str {
        "dynamic"
    }

    fn active_provider_name(&self) -> String {
        self.0
            .read()
            .map(|guard| guard.active_provider_name())
            .unwrap_or_else(|_| "dynamic".to_string())
    }

    fn active_model_name(&self) -> String {
        self.0
            .read()
            .map(|guard| guard.active_model_name())
            .unwrap_or_else(|_| "dynamic".to_string())
    }

    async fn generate(
        &self,
        system_prompt: &str,
        tools: &[ToolDefinition],
        history: &[Message],
        options: GenerateOptions,
    ) -> Result<StreamedMessage, LlmError> {
        let inner = self
            .0
            .read()
            .map(|guard| Arc::clone(&*guard))
            .map_err(|_| LlmError::Stream("provider lock poisoned".to_string()))?;
        inner.generate(system_prompt, tools, history, options).await
    }
}

/// The agent: conversation history + provider + tools.
pub struct Agent {
    provider: Arc<dyn ChatProvider>,
    provider_slot: Option<ProviderSlot>,
    tools: Vec<Arc<dyn Tool>>,
    history: Vec<Message>,
    system_prompt: String,
    cwd: PathBuf,
    max_steps: usize,
    pipeline: CompactionPipeline,
    usage: crate::usage::UsageRecorder,
    plan: crate::tools::planning::PlanHandle,
    goal: crate::tools::goal::GoalHandle,
    cron: crate::tools::cron::CronHandle,
    /// Messages queued for injection before the next turn (cron fires).
    injections: Vec<String>,
    /// Shared snapshot of recent execution evidence (for the goal grader).
    evidence_snapshot: std::sync::Arc<tokio::sync::Mutex<String>>,
    /// Session running notes (post-compaction context retention).
    session_memory: crate::session_memory::SessionMemory,
    /// Turn-scoped reminder appended to the system prompt (session memory).
    turn_reminder: String,
    session: Option<Session>,
    cancel: Option<Arc<tokio::sync::Notify>>,
    cancelled: Arc<std::sync::atomic::AtomicBool>,
    internal_cancel: Arc<tokio::sync::Notify>,
    approvals: SessionApprovals,
    /// Permission posture. The chain reads this on every tool call.
    permission: PermissionHandle,
    /// Memo database shared with the memory tools. Absent when it failed to open.
    memo_store: Option<Arc<MemoStore>>,
    /// Store write version last observed when rendering user preferences.
    last_pref_store_version: Option<u64>,
    /// Fingerprint of the history snapshot last scanned by exit extraction.
    last_exit_fingerprint: Option<u64>,
    /// Non-cumulative context occupancy reported on the most recent LLM step.
    last_step_context_tokens: Option<u64>,
    /// History length checkpoint for the currently executing turn, adjusted
    /// whenever mid-turn compaction shrinks `self.history`.
    active_turn_checkpoint: Option<usize>,
    /// True when the most recent failed or interrupted turn preserved completed
    /// steps and/or partial thinking/text instead of rolling back completely.
    last_turn_preserved_progress: bool,
    /// Completed step count recorded for the most recent turn (including turns
    /// that returned `Err` after finishing one or more steps).
    last_turn_steps: usize,
    /// Set when a finished compaction could not store every parsed memo.
    compaction_memo_warning: Option<String>,
    /// Attempts per model call, including the first. Overflow is not retried.
    max_retries: u32,
    /// Optional first-token stream timeout from `[loop_control]`.
    stream_first_token_timeout_ms: Option<u64>,
    /// Optional inter-chunk idle stream timeout from `[loop_control]`.
    stream_idle_timeout_ms: Option<u64>,
    /// Saved `[loop_control]` overrides so later `set_compaction_limits` calls preserve them.
    loop_control: Option<crate::config::LoopControlConfig>,
    /// Whether the active model accepts image inputs directly.
    image_in: bool,
    /// Optional thinking/reasoning effort forwarded to providers (`"off"`, `"low"`, `"medium"`, `"high"`, `"max"`).
    thinking_effort: Option<String>,
    /// DeepSeek-only mid-turn circuit breaker: records character count when the
    /// previous intermediate tool step overthought so the next step receives a
    /// concise runtime nudge at the tail of `projected` (never set for other models).
    deepseek_overthink_nudge: Option<usize>,
    /// Shared with anything that needs to steer while `run_turn` holds `&mut self`.
    steer: Arc<SteerSlot>,
    /// When true, the turn restates the desktop operating contract.
    computer_use_active: bool,
    computer_use_injector: crate::injection::ComputerUseInjector,
    preferences_injector: crate::injection::UserPreferencesInjector,
    pending_injector: crate::injection::PendingTasksInjector,
}

impl Agent {
    pub fn new(
        provider: Arc<dyn ChatProvider>,
        tools: Vec<Arc<dyn Tool>>,
        system_prompt: impl Into<String>,
        cwd: PathBuf,
    ) -> Self {
        Self {
            provider,
            provider_slot: None,
            tools,
            history: Vec::new(),
            system_prompt: system_prompt.into(),
            cwd,
            max_steps: DEFAULT_MAX_STEPS,
            pipeline: CompactionPipeline::disabled(),
            usage: crate::usage::UsageRecorder::default(),
            plan: std::sync::Arc::new(tokio::sync::Mutex::new(crate::plan::PlanMode::default())),
            goal: std::sync::Arc::new(tokio::sync::Mutex::new(crate::goal::GoalMode::default())),
            cron: std::sync::Arc::new(tokio::sync::Mutex::new(crate::cron::CronStore::default())),
            injections: Vec::new(),
            evidence_snapshot: std::sync::Arc::new(tokio::sync::Mutex::new(String::new())),
            session_memory: crate::session_memory::SessionMemory::default(),
            turn_reminder: String::new(),
            session: None,
            cancel: None,
            cancelled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            internal_cancel: Arc::new(tokio::sync::Notify::new()),
            approvals: SessionApprovals::default(),
            permission: Arc::new(std::sync::RwLock::new(PermissionRuntime::default())),
            memo_store: None,
            last_pref_store_version: None,
            last_exit_fingerprint: None,
            last_step_context_tokens: None,
            active_turn_checkpoint: None,
            last_turn_preserved_progress: false,
            last_turn_steps: 0,
            compaction_memo_warning: None,
            max_retries: DEFAULT_MAX_RETRY_ATTEMPTS,
            stream_first_token_timeout_ms: None,
            stream_idle_timeout_ms: None,
            loop_control: None,
            image_in: true,
            thinking_effort: None,
            deepseek_overthink_nudge: None,
            steer: Arc::new(SteerSlot::new()),
            computer_use_active: false,
            computer_use_injector: crate::injection::ComputerUseInjector::new(),
            preferences_injector: crate::injection::UserPreferencesInjector::new(),
            pending_injector: crate::injection::PendingTasksInjector::new(),
        }
    }

    /// The desktop turns this on when the computer-use capability is serving tools.
    pub fn set_computer_use_active(&mut self, active: bool) {
        self.computer_use_active = active;
    }

    /// Hot-reload the assembled system prompt (e.g. after editing `~/.lmcode/AGENTS.md` or skills).
    pub fn set_system_prompt(&mut self, system_prompt: impl Into<String>) {
        self.system_prompt = system_prompt.into();
    }

    /// Preferences, pending tasks, the todo nudge, and the computer-use contract.
    ///
    /// Called before each model request. A missing memo store or a lookup error
    /// publishes nothing, so memory trouble cannot fail the turn.
    fn apply_desktop_injections(&mut self) {
        if !self.pending_injector.has_published()
            && self.history.len() <= crate::injection::FRESH_SESSION_MAX_HISTORY
        {
            let rendered = self.pending_lines();
            let len = self.history.len();
            if let Some(text) =
                self.pending_injector
                    .collect(crate::injection::AgentKind::Main, len, || rendered)
            {
                let injected_idx = self.history.len();
                self.history.push(variant_injection(text, "pending_tasks"));
                self.pending_injector.record_injected_at(injected_idx);
            }
        }

        let current_version = self.memo_store.as_ref().map(|store| store.version());
        let prefs_unchanged = self.preferences_injector.is_current()
            && current_version.is_some()
            && self.last_pref_store_version == current_version;
        if !prefs_unchanged {
            let preferences = self.preference_lines();
            self.preferences_injector.inject(
                crate::injection::AgentKind::Main,
                &mut self.history,
                preferences,
            );
            self.last_pref_store_version = current_version;
        }

        let todo_active = self.tools.iter().any(|tool| tool.name() == "TodoList");
        let todos = self
            .tools
            .iter()
            .find_map(|tool| tool.todo_items())
            .unwrap_or_default();
        let views = todos
            .into_iter()
            .map(|item| crate::injection::TodoView {
                title: item.title,
                status: item.status,
            })
            .collect::<Vec<_>>();
        if let Some(text) = crate::injection::todo_list_reminder(&self.history, todo_active, &views)
        {
            self.history
                .push(variant_injection(text, "todo_list_reminder"));
        }

        let computer_use_active = self.computer_use_active;
        self.computer_use_injector
            .inject(computer_use_active, &mut self.history);
    }

    fn preference_lines(&self) -> Result<String, ()> {
        let Some(store) = &self.memo_store else {
            return Ok(String::new());
        };
        let memos = store.list_by_kind(MemoKind::Preference).map_err(|_| ())?;
        Ok(crate::injection::render_user_preference_lines(&memos))
    }

    fn pending_lines(&self) -> Result<String, ()> {
        let Some(store) = &self.memo_store else {
            return Ok(String::new());
        };
        let memos = store.list_by_kind(MemoKind::Pending).map_err(|_| ())?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_millis() as i64)
            .unwrap_or(0);
        Ok(crate::injection::render_pending_task_lines(
            &memos,
            now,
            crate::injection::PENDING_TASK_INJECTION_LIMIT,
        ))
    }

    /// Slot a concurrent caller can [`SteerSlot::submit`] into while a turn runs.
    pub fn steer_slot(&self) -> Arc<SteerSlot> {
        Arc::clone(&self.steer)
    }

    /// Steer `text` into the active turn, or start a turn when the agent is idle.
    ///
    /// An active turn returns `Ok(None)` and the text shows up on the next
    /// model request. An idle agent runs the text as a normal turn.
    pub async fn steer(
        &mut self,
        text: &str,
        ui: &mut dyn TurnUi,
    ) -> Result<Option<TurnOutcome>, CoreError> {
        if self.steer.submit(text) {
            return Ok(None);
        }
        self.run_turn(text, ui).await.map(Some)
    }

    /// Remove the last `count` real user prompts and the messages that belong
    /// to them.
    ///
    /// Injections are left in place. A compaction summary is a hard stop: it
    /// stays, and nothing before it is removed. `count == 0` and an empty
    /// history do nothing. Fewer prompts than `count` removes what it can.
    pub fn undo(&mut self, count: usize) {
        if count == 0 || self.history.is_empty() {
            return;
        }
        let mut removed_users = 0usize;
        let mut index = self.history.len();
        while index > 0 {
            index -= 1;
            match &self.history[index].origin {
                Some(MessageOrigin::Injection { variant })
                    if variant.as_deref() != Some(RESUME_INTERRUPTED_VARIANT) =>
                {
                    continue;
                }
                Some(MessageOrigin::CompactionSummary) => break,
                _ => {}
            }
            let counts = self.history[index].is_real_user_prompt();
            self.history.remove(index);
            if counts {
                removed_users += 1;
                if removed_users >= count {
                    break;
                }
            }
        }
        let len = self.history.len();
        self.pipeline.on_history_truncated(len);
        self.computer_use_injector
            .on_history_truncated(&self.history);
        if self.preferences_injector.on_history_truncated(len) {
            self.last_pref_store_version = None;
        }
        self.pending_injector.on_history_truncated(len);
        self.last_step_context_tokens = None;
    }

    /// Conversation history (user / assistant / tool messages).
    pub fn history(&self) -> &[Message] {
        &self.history
    }

    /// Drop all history and session-scoped runtime state.
    pub fn clear_history(&mut self) {
        self.history.clear();
        self.reset_session_runtime();
    }

    /// Clear session-scoped caches, approvals, injectors, and running notes
    /// whenever history is wiped or a different session is attached.
    fn reset_session_runtime(&mut self) {
        self.pipeline.reset_micro();
        self.session_memory.clear();
        self.turn_reminder.clear();
        self.approvals.clear();
        self.permission
            .write()
            .expect("permission lock")
            .session_patterns
            .clear();
        self.last_exit_fingerprint = None;
        self.last_step_context_tokens = None;
        self.last_pref_store_version = None;
        self.compaction_memo_warning = None;
        self.deepseek_overthink_nudge = None;
        self.computer_use_injector.reset();
        self.preferences_injector.reset();
        self.pending_injector.reset();
    }

    /// Share this agent's live permission posture (used by subagent runners).
    pub fn permission_handle(&self) -> PermissionHandle {
        Arc::clone(&self.permission)
    }

    /// Attach an externally constructed shared permission handle (e.g. shared
    /// with a [`SubagentRunner`](crate::subagent::SubagentRunner) built before
    /// the agent).
    pub fn attach_permission_handle(&mut self, handle: PermissionHandle) {
        self.permission = handle;
    }

    /// Replace the permission runtime snapshot (used when initializing subagents).
    pub fn set_permission_runtime(&mut self, runtime: PermissionRuntime) {
        *self.permission.write().expect("permission lock") = runtime;
    }

    /// Apply `default_permission_mode`, `default_file_sandbox`, and `[permission]`
    /// from a config file. CLI flags override the mode after this.
    pub fn apply_permission_config(&mut self, config: &RawConfig) {
        let mut guard = self.permission.write().expect("permission lock");
        if let Some(mode) = config.default_permission_mode {
            guard.mode = mode;
        }
        if let Some(sandbox) = config.default_file_sandbox {
            guard.sandbox = sandbox;
        }
        guard.rules = config
            .permission
            .as_ref()
            .map(|permission| permission.rules.clone())
            .unwrap_or_default();
    }

    /// `manual`, `yolo`, or `auto`. Yolo does not bypass the file sandbox.
    pub fn set_permission_mode(&mut self, mode: PermissionMode) {
        self.permission.write().expect("permission lock").mode = mode;
    }

    /// Current permission mode (`manual`, `yolo`, or `auto`).
    pub fn permission_mode(&self) -> PermissionMode {
        self.permission.read().expect("permission lock").mode
    }

    /// Set whether the active model accepts direct image inputs (`image_in`).
    /// When false, attached images are saved locally and degraded into a text note.
    pub fn set_image_in(&mut self, image_in: bool) {
        self.image_in = image_in;
    }

    /// Set the per-call thinking / reasoning effort forwarded to providers.
    pub fn set_thinking_level(&mut self, level: Option<String>) {
        self.thinking_effort = level
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
    }

    /// Current thinking / reasoning effort, when configured.
    pub fn thinking_level(&self) -> Option<&str> {
        self.thinking_effort.as_deref()
    }

    /// Apply `[loop_control]` tuning overrides from `config.toml`.
    pub fn apply_loop_control_config(&mut self, config: &RawConfig) {
        let Some(lc) = config.loop_control.clone() else {
            self.max_steps = DEFAULT_MAX_STEPS;
            self.max_retries = DEFAULT_MAX_RETRY_ATTEMPTS;
            self.stream_first_token_timeout_ms = None;
            self.stream_idle_timeout_ms = None;
            self.loop_control = None;
            return;
        };
        self.max_steps = lc
            .max_steps_per_turn
            .filter(|&v| v > 0)
            .map(|v| (v as usize).min(500))
            .unwrap_or(DEFAULT_MAX_STEPS);
        self.max_retries = lc
            .max_retries_per_step
            .filter(|&v| v > 0)
            .map(|v| (v as u32).clamp(1, 10))
            .unwrap_or(DEFAULT_MAX_RETRY_ATTEMPTS);
        self.stream_first_token_timeout_ms = lc.stream_first_token_timeout_ms.filter(|ms| *ms > 0);
        self.stream_idle_timeout_ms = lc.stream_idle_timeout_ms.filter(|ms| *ms > 0);
        self.pipeline.apply_loop_control(&lc);
        self.loop_control = Some(lc);
    }

    /// Override the first-token and idle stream timeouts in milliseconds (useful in tests).
    pub fn set_stream_timeouts(&mut self, first_token_ms: Option<u64>, idle_ms: Option<u64>) {
        self.stream_first_token_timeout_ms = first_token_ms.filter(|ms| *ms > 0);
        self.stream_idle_timeout_ms = idle_ms.filter(|ms| *ms > 0);
    }

    pub fn set_file_sandbox(&mut self, sandbox: FileSandboxMode) {
        self.permission.write().expect("permission lock").sandbox = sandbox;
    }

    pub fn set_wolfpack_active(&mut self, active: bool) {
        self.permission
            .write()
            .expect("permission lock")
            .wolfpack_active = active;
    }

    fn permission_state(
        &self,
        plan_active: bool,
        plan_file: Option<String>,
        plan_review: Option<String>,
    ) -> PermissionState {
        let guard = self.permission.read().expect("permission lock");
        PermissionState {
            mode: guard.mode,
            sandbox: guard.sandbox,
            cwd: self.cwd.display().to_string(),
            rules: guard.rules.clone(),
            session_patterns: guard.session_patterns.clone(),
            plan_active,
            plan_file,
            wolfpack_active: guard.wolfpack_active,
            plan_review,
            subagent: guard.subagent,
            windows_paths: cfg!(windows),
            inside_git_work_tree: self.cwd.join(".git").exists(),
        }
    }

    /// Override the per-turn model-step limit (tests use small values).
    pub fn set_max_steps(&mut self, max_steps: usize) {
        self.max_steps = max_steps;
    }

    /// Override how many times one model call is tried. Overflow still stops
    /// on the first attempt. Values below 1 are treated as one attempt.
    pub fn set_max_retries(&mut self, max_retries: u32) {
        self.max_retries = max_retries.max(1);
    }

    /// Enable compaction with the model's context window and output budget.
    pub fn set_compaction_limits(&mut self, max_context_tokens: u64, max_output_tokens: u64) {
        let mut pipeline = CompactionPipeline::new(max_context_tokens, max_output_tokens);
        if let Some(lc) = &self.loop_control {
            pipeline.apply_loop_control(lc);
        }
        self.pipeline = pipeline;
    }

    /// Attach a persisted session; the history is seeded from it and
    /// session-scoped runtime state is reset to avoid leaking across sessions.
    pub fn attach_session(&mut self, session: Session) {
        self.reset_session_runtime();
        self.history = session.messages.clone();
        self.session = Some(session);
    }

    /// Share the memo store used by the memory tools. Compaction and session
    /// exit append parsed memos to this same database.
    pub fn attach_memo_store(&mut self, store: Arc<MemoStore>) {
        self.memo_store = Some(store);
    }

    pub fn session_id(&self) -> Option<&str> {
        self.session.as_ref().map(|session| session.id())
    }

    /// Working directory the agent was created for.
    pub fn cwd(&self) -> &std::path::Path {
        &self.cwd
    }

    /// Names of all registered tools (used by the TUI's `/mcp` panel).
    pub fn tool_names(&self) -> Vec<String> {
        self.tools
            .iter()
            .map(|tool| tool.name().to_string())
            .collect()
    }

    /// Tools visible to the model on this step: always-available base tools
    /// first, followed by active state-gated tools at the tail so toggling
    /// plan/goal/cron/background state never invalidates the cached base prefix.
    fn active_tools(&self) -> Vec<Arc<dyn Tool>> {
        let mut base = Vec::with_capacity(self.tools.len());
        let mut gated = Vec::new();
        for tool in &self.tools {
            if !tool.is_available() {
                continue;
            }
            if tool.is_state_gated() {
                gated.push(Arc::clone(tool));
            } else {
                base.push(Arc::clone(tool));
            }
        }
        base.extend(gated);
        base
    }

    /// Tool definitions advertised on this step.
    pub fn active_tool_definitions(&self) -> Vec<ToolDefinition> {
        self.active_tools()
            .into_iter()
            .map(|tool| ToolDefinition {
                name: tool.name().to_string(),
                description: tool.description().to_string(),
                parameters: tool.parameters_schema(),
            })
            .collect()
    }

    fn active_tool_tokens(&self) -> u64 {
        self.active_tools()
            .into_iter()
            .map(|tool| {
                estimate_tokens(tool.name())
                    + estimate_tokens(tool.description())
                    + estimate_tokens(&tool.parameters_schema().to_string())
            })
            .sum()
    }

    /// Estimated current context size in tokens (system prompt + active tool schemas + history).
    pub fn estimated_context_tokens(&self) -> u64 {
        estimate_tokens(&self.system_prompt)
            + self.active_tool_tokens()
            + estimate_tokens_for_messages(&self.history)
    }

    /// Current context occupancy in tokens: prefers the latest non-cumulative
    /// step usage reported by the provider and falls back to the local token
    /// estimate after compaction, undo, or session restore.
    pub fn current_context_tokens(&self) -> u64 {
        self.last_step_context_tokens
            .unwrap_or_else(|| self.estimated_context_tokens())
    }

    /// Session usage snapshot (tokens, steps, tool calls, compactions).
    pub fn usage(&self) -> crate::usage::UsageSnapshot {
        self.usage.snapshot()
    }

    /// Share an externally created plan handle (tools are built before the
    /// agent, so the CLI creates the handle first and attaches it here).
    pub fn attach_plan(&mut self, plan: crate::tools::planning::PlanHandle) {
        self.plan = plan;
    }

    /// The shared plan handle (for building the plan-mode tools).
    pub fn plan_handle(&self) -> crate::tools::planning::PlanHandle {
        std::sync::Arc::clone(&self.plan)
    }

    /// Share an externally created goal handle (persistent store path).
    pub fn attach_goal(&mut self, goal: crate::tools::goal::GoalHandle) {
        self.goal = goal;
    }

    /// The shared goal handle (for building the goal tools).
    pub fn goal_handle(&self) -> crate::tools::goal::GoalHandle {
        std::sync::Arc::clone(&self.goal)
    }

    /// Share an externally created cron store (persistent directory).
    pub fn attach_cron(&mut self, cron: crate::tools::cron::CronHandle) {
        self.cron = cron;
    }

    /// The shared cron handle (for building the cron tools).
    pub fn cron_handle(&self) -> crate::tools::cron::CronHandle {
        std::sync::Arc::clone(&self.cron)
    }

    /// Queue a message to be injected into history before the next turn
    /// (cron fires, notifications).
    pub fn queue_injection(&mut self, message: String) {
        self.injections.push(message);
    }

    /// Share the execution-evidence snapshot used by the goal grader.
    pub fn attach_evidence_snapshot(
        &mut self,
        snapshot: std::sync::Arc<tokio::sync::Mutex<String>>,
    ) {
        self.evidence_snapshot = snapshot;
    }

    /// Append volatile turn/step state (active plan mode, active goal,
    /// post-compaction session summary) at the tail of the projected message
    /// list so `self.system_prompt` stays byte-identical for KV-cache reuse.
    async fn append_dynamic_injections(&self, projected: &mut Vec<Message>) {
        let mut sections: Vec<String> = Vec::new();
        {
            let plan = self.plan.lock().await;
            if plan.is_active() {
                let plan_path = plan
                    .plan_path()
                    .map(|path| path.display().to_string())
                    .unwrap_or_default();
                sections.push(format!(
                    "Plan mode is active. Write your plan to `{plan_path}`. \
                     Read-only tools are preferred; file writes outside the plan file \
                     are blocked. Do not write code yet — explore, then call \
                     ExitPlanMode when the plan is ready."
                ));
            }
        }
        {
            let goal = self.goal.lock().await;
            if let Some(snapshot) = goal.snapshot()
                && let Some(injection) = crate::goal::goal_injection(&snapshot)
            {
                sections.push(injection);
            }
        }
        if !self.turn_reminder.is_empty() {
            sections.push(self.turn_reminder.clone());
        }
        let active_model = self.active_model_name();
        if lmcode_llm::providers::is_deepseek_model(&active_model)
            && let Some(prev_chars) = self.deepseek_overthink_nudge
        {
            sections.push(format!(
                "[DeepSeek Thinking Guard] The previous step spent ~{prev_chars} chars on \
                 internal reasoning. For this next step, keep thinking strictly to 1–3 short \
                 bullet lines and immediately invoke the next tool or output the final answer \
                 without re-verifying settled facts."
            ));
        }
        if !sections.is_empty() {
            projected.push(variant_injection(sections.join("\n\n"), "runtime_state"));
        }
    }

    /// Resolve the live wire model name, unwrapping [`ProviderSlot`] or
    /// [`SwappableProvider`] (so both main Desktop sessions and delegated
    /// subagents always see the real wire model name).
    fn active_model_name(&self) -> String {
        if let Some(slot) = &self.provider_slot
            && let Ok(guard) = slot.read()
        {
            return guard.active_model_name();
        }
        self.provider.active_model_name()
    }

    /// Return the static system prompt sent to the model.
    ///
    /// Automatically appends a compact `<deepseek-reasoning-discipline>` block
    /// ONLY when the active provider model is detected as DeepSeek (placed
    /// immediately before `<rsi-harness` if present so RSI keeps top tail
    /// priority). Non-DeepSeek models receive `self.system_prompt` verbatim.
    fn effective_system_prompt(&self) -> std::borrow::Cow<'_, str> {
        let model = self.active_model_name();
        if !lmcode_llm::providers::is_deepseek_model(&model) {
            return std::borrow::Cow::Borrowed(&self.system_prompt);
        }
        let flash_line = if lmcode_llm::providers::is_deepseek_flash_model(&model) {
            "\n6. Flash fast-execution budget: You are a Flash-tier model — strongly favor immediate action and 1–2 short reasoning bullets over extended deliberation."
        } else {
            ""
        };
        let block = format!(
            "<deepseek-reasoning-discipline>\n\
             Keep internal reasoning tight, purposeful, and proportional to task difficulty:\n\
             1. Direct-action threshold: For greetings, straightforward questions, single-file reads, or routine edits/commands, use at most 1–3 brief internal lines (or none) and act/reply immediately.\n\
             2. Stop circular verification: Once a plan or answer is clear, commit immediately. Never loop with \"Wait, let me double-check...\" or re-verify already-confirmed facts and unrequested edge cases.\n\
             3. No draft duplication: Never write out the full answer or complete code inside thinking and then repeat it in the final reply. Decide structure only, then write once in the visible output.\n\
             4. Fast post-tool momentum: After receiving a tool result, pick the next single tool call or final answer in 1–2 short fragments — never re-summarize the whole conversation from scratch.\n\
             5. Terse fragments only: Even for complex debugging or architecture tasks, think in terse key-point fragments rather than verbose prose paragraphs.{flash_line}\n\
             </deepseek-reasoning-discipline>"
        );
        if let Some(rsi_pos) = self.system_prompt.find("<rsi-harness") {
            let before = self.system_prompt[..rsi_pos].trim_end();
            let after = &self.system_prompt[rsi_pos..];
            let mut out = String::with_capacity(self.system_prompt.len() + block.len() + 8);
            if !before.is_empty() {
                out.push_str(before);
                out.push_str("\n\n");
            }
            out.push_str(&block);
            out.push_str("\n\n");
            out.push_str(after);
            std::borrow::Cow::Owned(out)
        } else if self.system_prompt.trim().is_empty() {
            std::borrow::Cow::Owned(block)
        } else {
            std::borrow::Cow::Owned(format!("{}\n\n{block}", self.system_prompt.trim_end()))
        }
    }

    /// Remove every tool whose name starts with `prefix` (used when an MCP
    /// server is disabled at runtime).
    pub fn remove_tools_by_prefix(&mut self, prefix: &str) {
        self.tools.retain(|tool| !tool.name().starts_with(prefix));
    }

    /// Remove tools matching an exact list of registered tool names (safe for
    /// sanitized or truncated MCP tool names where raw server prefixes do not match).
    pub fn remove_tools_by_names(&mut self, names: &[String]) {
        if names.is_empty() {
            return;
        }
        self.tools
            .retain(|tool| !names.iter().any(|name| name == tool.name()));
    }

    /// Append tools (used when an MCP server is re-enabled at runtime).
    pub fn extend_tools(&mut self, tools: Vec<Arc<dyn Tool>>) {
        self.tools.extend(tools);
    }

    /// Wire an external cancellation signal (used by the TUI).
    pub fn set_cancel_signal(&mut self, cancel: Arc<tokio::sync::Notify>) {
        self.cancel = Some(cancel);
    }

    /// Attach a shared [`ProviderSlot`] so [`Self::set_provider`] updates
    /// subagents and goal graders at the same time.
    pub fn attach_provider_slot(&mut self, slot: ProviderSlot) {
        self.provider_slot = Some(slot);
    }

    /// Replace the provider (used by model switching).
    pub fn set_provider(&mut self, provider: Arc<dyn ChatProvider>) {
        if let Some(slot) = &self.provider_slot
            && let Ok(mut guard) = slot.write()
        {
            *guard = Arc::clone(&provider);
        }
        self.provider = provider;
        self.deepseek_overthink_nudge = None;
    }

    /// Rename the attached session and persist `state.json`.
    pub fn rename_session(&mut self, title: &str) -> Result<(), CoreError> {
        let trimmed = title.trim();
        if trimmed.is_empty() {
            return Err(CoreError::Session(
                "Session title cannot be empty".to_string(),
            ));
        }
        self.persist_with(|state| {
            state.title = Some(trimmed.to_string());
            state.is_custom_title = true;
            Ok(())
        })
    }

    /// Persist the current history to the attached session.
    pub fn save_session(&mut self) -> Result<(), CoreError> {
        match &mut self.session {
            Some(session) => session.save(&self.history),
            None => Ok(()),
        }
    }

    /// Directory of the attached session, when one is attached.
    pub fn session_directory(&self) -> Option<&std::path::Path> {
        self.session.as_ref().map(|session| session.directory())
    }

    /// In-memory title of the attached session, when available.
    pub fn session_title(&self) -> Option<&str> {
        self.session
            .as_ref()
            .and_then(|session| session.state.title.as_deref())
    }

    /// Update the attached session's model and write `state.json`.
    pub fn persist_model(&mut self, model: &str) -> Result<(), CoreError> {
        self.persist_with(|state| state.apply_model(model))
    }

    /// Update the attached session's thinking level and write `state.json`.
    pub fn persist_thinking(&mut self, level: &str) -> Result<(), CoreError> {
        self.persist_with(|state| state.apply_thinking(level))
    }

    /// Update the attached session's permission and write `state.json`.
    pub fn persist_permission(&mut self, mode: &str) -> Result<(), CoreError> {
        self.persist_with(|state| state.apply_permission(mode))
    }

    /// Update the attached session's plan-mode flag and write `state.json`.
    pub fn persist_plan_mode(&mut self, enabled: bool) -> Result<(), CoreError> {
        self.persist_with(|state| {
            state.plan_mode = enabled;
            Ok(())
        })
    }

    fn persist_with(
        &mut self,
        change: impl FnOnce(&mut crate::session::SessionState) -> Result<(), CoreError>,
    ) -> Result<(), CoreError> {
        let history = self.history.clone();
        let session = self
            .session
            .as_mut()
            .ok_or_else(|| CoreError::Session("no session attached".to_string()))?;
        change(&mut session.state)?;
        session.save(&history)
    }

    pub fn provider_name(&self) -> &str {
        self.provider.name()
    }

    pub fn model_name(&self) -> &str {
        self.provider.model_name()
    }

    /// Whether the most recent failed or interrupted turn preserved partial
    /// progress (completed steps and/or streamed thinking/text) in `history`.
    pub fn last_turn_preserved_progress(&self) -> bool {
        self.last_turn_preserved_progress
    }

    /// Completed step count recorded by the most recent turn (useful when a
    /// multi-step turn fails with `Err` on a later step).
    pub fn last_turn_steps(&self) -> usize {
        self.last_turn_steps
    }

    /// Run one user turn to completion, persisting the session afterwards.
    ///
    /// On interruption or stream failure, completed tool steps and streamed
    /// thinking/text are preserved in `history` so a subsequent retry can resume
    /// from the checkpoint; only zero-progress failures roll back cleanly.
    pub async fn run_turn(
        &mut self,
        input: &str,
        ui: &mut dyn TurnUi,
    ) -> Result<TurnOutcome, CoreError> {
        self.run_turn_with_images(input, &[], ui).await
    }

    /// Like [`Agent::run_turn`], but attaches image URLs (local paths or
    /// data URLs) to the user message.
    pub async fn run_turn_with_images(
        &mut self,
        input: &str,
        images: &[String],
        ui: &mut dyn TurnUi,
    ) -> Result<TurnOutcome, CoreError> {
        let started = std::time::Instant::now();
        let tokens_before = self.usage_totals();
        // One-shot session-memory reminder injected only after compaction so
        // routine turns keep prompt prefixes 100% cache-stable.
        self.turn_reminder = self.session_memory.consume_post_compaction_summary();
        let outcome = self.run_turn_inner(input, images, ui).await;
        self.finish_turn_bookkeeping(started, tokens_before, ui)
            .await;
        outcome
    }

    /// Resume an interrupted or failed long task directly from the preserved
    /// checkpoint in `self.history` without discarding completed tool results,
    /// file changes, or salvaged thinking/text.
    pub async fn resume_interrupted_turn(
        &mut self,
        ui: &mut dyn TurnUi,
    ) -> Result<TurnOutcome, CoreError> {
        let started = std::time::Instant::now();
        let tokens_before = self.usage_totals();
        self.turn_reminder = self.session_memory.consume_post_compaction_summary();
        self.last_turn_preserved_progress = false;
        self.last_turn_steps = 0;
        self.active_turn_checkpoint = Some(self.history.len());
        let outcome = self.run_resume_loop(ui).await;
        self.active_turn_checkpoint = None;
        self.finish_turn_bookkeeping(started, tokens_before, ui)
            .await;
        outcome
    }

    async fn finish_turn_bookkeeping(
        &mut self,
        started: std::time::Instant,
        tokens_before: u64,
        ui: &mut dyn TurnUi,
    ) {
        // Goal-mode accounting: tokens and wall clock for this turn.
        {
            let tokens = self.usage_totals().saturating_sub(tokens_before);
            let mut goal = self.goal.lock().await;
            goal.record_turn(tokens, started.elapsed().as_millis() as u64);
        }
        // Refresh the shared execution-evidence snapshot for the grader.
        {
            let evidence = crate::grader::recent_evidence(self.history(), 8000);
            *self.evidence_snapshot.lock().await = evidence;
        }
        self.turn_reminder.clear();
        // Persist whatever the turn left behind (preserved progress or rollbacks).
        if self.session.is_some()
            && let Err(error) = self.save_session()
        {
            ui.notice(&format!("failed to save session: {error}")).await;
        }
    }

    /// Total input+output tokens recorded so far (goal accounting).
    fn usage_totals(&self) -> u64 {
        let snapshot = self.usage.snapshot();
        snapshot.total.total()
    }

    /// Roll back `self.history` to the active turn's compaction-adjusted
    /// checkpoint and strip any trailing orphaned `assistant(tool_calls)`
    /// without matching `Role::Tool` replies so the session cannot be bricked.
    fn rollback_active_turn(&mut self) {
        let target = self
            .active_turn_checkpoint
            .unwrap_or(self.history.len())
            .min(self.history.len());
        self.history.truncate(target);
        while self
            .history
            .last()
            .is_some_and(|m| m.role == Role::Assistant && !m.tool_calls.is_empty())
        {
            self.history.pop();
        }
        let len = self.history.len();
        self.pipeline.on_history_truncated(len);
        self.computer_use_injector
            .on_history_truncated(&self.history);
        if self.preferences_injector.on_history_truncated(len) {
            self.last_pref_store_version = None;
        }
        self.pending_injector.on_history_truncated(len);
        self.deepseek_overthink_nudge = None;
        self.last_turn_preserved_progress = false;
        self.last_turn_steps = 0;
    }

    /// Preserve completed steps and/or streamed partial thinking/text from an
    /// interrupted or failed turn in `self.history` so retries resume from the
    /// checkpoint instead of starting from scratch.
    ///
    /// Returns `true` when progress was preserved, or `false` when no progress
    /// existed in this turn (in which case [`Self::rollback_active_turn`] runs).
    fn salvage_or_rollback_active_turn(
        &mut self,
        partial_parts: Vec<StreamedMessagePart>,
        interrupt_reason: &str,
    ) -> bool {
        let checkpoint = self
            .active_turn_checkpoint
            .unwrap_or(self.history.len())
            .min(self.history.len());

        // 1. Reconcile any trailing `Assistant(tool_calls)` within this turn
        // whose tool batch was interrupted mid-execution so every `tool_use`
        // either has a matching `Role::Tool` reply or is cleanly removed.
        if let Some(last_asst_idx) = self.history[checkpoint..]
            .iter()
            .rposition(|m| m.role == Role::Assistant)
            .map(|rel| checkpoint + rel)
        {
            let tool_calls = self.history[last_asst_idx].tool_calls.clone();
            if !tool_calls.is_empty() {
                let completed_ids: std::collections::HashSet<String> = self.history
                    [last_asst_idx + 1..]
                    .iter()
                    .filter(|m| m.role == Role::Tool)
                    .filter_map(|m| m.tool_call_id.clone())
                    .collect();
                let missing: Vec<&ToolCall> = tool_calls
                    .iter()
                    .filter(|c| !completed_ids.contains(&c.id))
                    .collect();
                if !missing.is_empty() {
                    let has_visible_content =
                        self.history[last_asst_idx].content.iter().any(|p| match p {
                            ContentPart::Text { text } => !text.trim().is_empty(),
                            ContentPart::Think { think, .. } => !think.trim().is_empty(),
                            _ => false,
                        });
                    if !completed_ids.is_empty() || has_visible_content {
                        for call in missing {
                            self.history.push(Message::tool_result(
                                call.id.clone(),
                                format!("[Tool execution interrupted: {interrupt_reason}]"),
                            ));
                        }
                    } else {
                        // Tool call had no text/thinking and zero finished
                        // sibling calls: pop it cleanly.
                        self.history.truncate(last_asst_idx);
                    }
                }
            }
        }

        // 2. Salvage partial streamed thinking/text from a broken LLM stream
        // (never commit truncated tool_calls from an incomplete stream).
        let (assembled_content, _) = assemble_parts(partial_parts);
        let mut salvaged_content: Vec<ContentPart> = assembled_content
            .into_iter()
            .filter(|part| match part {
                ContentPart::Text { text } => !text.is_empty(),
                ContentPart::Think { think, .. } => !think.is_empty(),
                _ => false,
            })
            .collect();
        let has_salvaged_content = !salvaged_content.is_empty();
        if has_salvaged_content {
            let has_non_empty_text = salvaged_content
                .iter()
                .any(|p| matches!(p, ContentPart::Text { text } if !text.trim().is_empty()));
            if !has_non_empty_text {
                salvaged_content.push(ContentPart::Text {
                    text: INTERRUPTED_THINKING_FALLBACK.to_string(),
                });
            }
            let mut partial_msg = Message::assistant(salvaged_content, Vec::new());
            partial_msg.partial = Some(true);
            self.history.push(partial_msg);
        }

        // 3. Keep the turn if at least one assistant step or partial output
        // was committed after `checkpoint`; otherwise roll back cleanly.
        let preserved_steps = self.history[checkpoint..]
            .iter()
            .filter(|m| m.role == Role::Assistant)
            .count();
        if preserved_steps > 0 {
            self.deepseek_overthink_nudge = None;
            self.last_turn_preserved_progress = true;
            self.last_turn_steps = preserved_steps;
            true
        } else {
            self.rollback_active_turn();
            false
        }
    }

    async fn run_turn_inner(
        &mut self,
        input: &str,
        images: &[String],
        ui: &mut dyn TurnUi,
    ) -> Result<TurnOutcome, CoreError> {
        self.last_turn_preserved_progress = false;
        self.last_turn_steps = 0;
        self.active_turn_checkpoint = Some(self.history.len());
        let result = self.run_turn_loop(input, images, ui).await;
        self.active_turn_checkpoint = None;
        result
    }

    async fn run_turn_loop(
        &mut self,
        input: &str,
        images: &[String],
        ui: &mut dyn TurnUi,
    ) -> Result<TurnOutcome, CoreError> {
        self.deepseek_overthink_nudge = None;
        self.steer.activate();
        let _active = TurnActiveGuard(Arc::clone(&self.steer));
        // Flush queued injections (cron fires) before the user input.
        let injections = std::mem::take(&mut self.injections);
        for injection in injections {
            self.history.push(injection_message(injection));
        }
        if !images.is_empty() && !self.image_in {
            let degraded = self.degrade_images_for_non_vision(input, images);
            self.history.push(user_prompt(degraded));
        } else {
            self.history.push(user_prompt_with_images(input, images));
        }

        self.execute_step_loop(ui).await
    }

    async fn run_resume_loop(&mut self, ui: &mut dyn TurnUi) -> Result<TurnOutcome, CoreError> {
        self.deepseek_overthink_nudge = None;
        self.steer.activate();
        let _active = TurnActiveGuard(Arc::clone(&self.steer));
        let injections = std::mem::take(&mut self.injections);
        for injection in injections {
            self.history.push(injection_message(injection));
        }
        let already_ends_with_resume = matches!(
            self.history.last().and_then(|m| m.origin.as_ref()),
            Some(MessageOrigin::Injection { variant: Some(v) })
                if v == RESUME_INTERRUPTED_VARIANT
        );
        if !already_ends_with_resume {
            self.history.push(build_resume_injection(&self.history));
        }
        self.execute_step_loop(ui).await
    }

    async fn execute_step_loop(&mut self, ui: &mut dyn TurnUi) -> Result<TurnOutcome, CoreError> {
        self.cancelled
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let cancel_flag = Arc::clone(&self.cancelled);
        let internal_cancel = Arc::clone(&self.internal_cancel);
        let cancel_signal = self.cancel.clone();
        let cancel_listener = cancel_signal.map(|signal| {
            tokio::spawn(async move {
                signal.notified().await;
                cancel_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                internal_cancel.notify_waiters();
            })
        });
        struct CancelGuard(Option<tokio::task::JoinHandle<()>>);
        impl Drop for CancelGuard {
            fn drop(&mut self) {
                if let Some(handle) = self.0.take() {
                    handle.abort();
                }
            }
        }
        let _cancel_guard = CancelGuard(cancel_listener);

        let mut steps = 0usize;
        let mut compacted_on_stream_overflow = false;
        'step: loop {
            if self.cancelled.load(std::sync::atomic::Ordering::SeqCst) {
                self.steer.clear();
                let preserved = self.salvage_or_rollback_active_turn(Vec::new(), "cancelled");
                return Ok(TurnOutcome {
                    steps: self.last_turn_steps,
                    interrupted: true,
                    hit_step_limit: false,
                    preserved_progress: preserved,
                });
            }
            // A steer that arrived during the previous step joins the history
            // before the next model call (never coalesce into step 1 before the
            // initial prompt has been sent).
            if steps > 0 {
                self.flush_steers();
            }
            self.apply_desktop_injections();
            if steps >= self.max_steps {
                self.last_turn_steps = steps;
                self.last_turn_preserved_progress = false;
                return Ok(TurnOutcome {
                    steps,
                    interrupted: false,
                    hit_step_limit: true,
                    preserved_progress: false,
                });
            }
            steps += 1;

            let tool_definitions = self.active_tool_definitions();

            // Shape the outgoing history (micro projection + full compaction),
            // then append volatile state at the tail so `self.system_prompt`
            // remains byte-identical across steps for KV-cache reuse.
            let mut projected = match self.prepare_history(ui).await {
                Ok(projected) => projected,
                Err(error) => {
                    self.steer.clear();
                    self.salvage_or_rollback_active_turn(Vec::new(), &error.to_string());
                    return Err(error);
                }
            };
            if self.cancelled.load(std::sync::atomic::Ordering::SeqCst) {
                self.steer.clear();
                let preserved = self.salvage_or_rollback_active_turn(Vec::new(), "cancelled");
                return Ok(TurnOutcome {
                    steps: self.last_turn_steps,
                    interrupted: true,
                    hit_step_limit: false,
                    preserved_progress: preserved,
                });
            }
            self.append_dynamic_injections(&mut projected).await;

            let effective_prompt = self.effective_system_prompt().into_owned();
            let mut stream_attempt = 1u32;
            let mut best_partial_parts: Vec<StreamedMessagePart> = Vec::new();
            let (summary_handle, parts) = loop {
                let stream = tokio::select! {
                    biased;
                    () = self.wait_cancel() => {
                        self.steer.clear();
                        let salvage = choose_and_replay_salvage_parts(
                            Vec::new(),
                            best_partial_parts,
                            ui,
                        )
                        .await;
                        let preserved =
                            self.salvage_or_rollback_active_turn(salvage, "cancelled");
                        return Ok(TurnOutcome {
                            steps: self.last_turn_steps,
                            interrupted: true,
                            hit_step_limit: false,
                            preserved_progress: preserved,
                        });
                    }
                    () = wait_for_ctrl_c() => {
                        self.steer.clear();
                        let salvage = choose_and_replay_salvage_parts(
                            Vec::new(),
                            best_partial_parts,
                            ui,
                        )
                        .await;
                        let preserved =
                            self.salvage_or_rollback_active_turn(salvage, "cancelled");
                        return Ok(TurnOutcome {
                            steps: self.last_turn_steps,
                            interrupted: true,
                            hit_step_limit: false,
                            preserved_progress: preserved,
                        });
                    }
                    stream_res = self.generate_with_retry(
                        &effective_prompt,
                        &tool_definitions,
                        &projected,
                    ) => match stream_res {
                        Ok(stream) => stream,
                        Err(error) if is_context_overflow(&error) => {
                            // One attempt was enough. Compact and continue, or surface
                            // the overflow when there is nothing safe to summarize.
                            match self.run_full_compaction().await {
                                Ok(true) => {
                                    self.usage.record_compaction();
                                    ui.notice("compacted conversation after context overflow")
                                        .await;
                                    continue 'step;
                                }
                                Ok(false) if self.cancelled.load(std::sync::atomic::Ordering::SeqCst) => {
                                    self.steer.clear();
                                    let salvage = choose_and_replay_salvage_parts(
                                        Vec::new(),
                                        best_partial_parts,
                                        ui,
                                    )
                                    .await;
                                    let preserved =
                                        self.salvage_or_rollback_active_turn(salvage, "cancelled");
                                    return Ok(TurnOutcome {
                                        steps: self.last_turn_steps,
                                        interrupted: true,
                                        hit_step_limit: false,
                                        preserved_progress: preserved,
                                    });
                                }
                                Ok(false) => {
                                    self.steer.clear();
                                    let salvage = choose_and_replay_salvage_parts(
                                        Vec::new(),
                                        best_partial_parts,
                                        ui,
                                    )
                                    .await;
                                    self.salvage_or_rollback_active_turn(
                                        salvage,
                                        &error.to_string(),
                                    );
                                    return Err(error.into());
                                }
                                Err(compact_error) => {
                                    self.steer.clear();
                                    let salvage = choose_and_replay_salvage_parts(
                                        Vec::new(),
                                        best_partial_parts,
                                        ui,
                                    )
                                    .await;
                                    self.salvage_or_rollback_active_turn(
                                        salvage,
                                        &compact_error.to_string(),
                                    );
                                    return Err(compact_error);
                                }
                            }
                        }
                        Err(error) => {
                            self.session_memory.record_error(&error.to_string());
                            self.steer.clear();
                            let salvage = choose_and_replay_salvage_parts(
                                Vec::new(),
                                best_partial_parts,
                                ui,
                            )
                            .await;
                            self.salvage_or_rollback_active_turn(salvage, &error.to_string());
                            return Err(error.into());
                        }
                    }
                };

                let summary_handle = stream.summary();
                let mut parts = Vec::new();
                let mut parts_stream = stream.into_parts();
                let mut interrupted = false;
                let mut retry_info: Option<(u64, String)> = None;
                let mut stream_overflow: Option<LlmError> = None;
                loop {
                    let (timeout_ms, timeout_label) = if parts.is_empty() {
                        (self.stream_first_token_timeout_ms, "stream first-token")
                    } else {
                        (self.stream_idle_timeout_ms, "stream idle")
                    };
                    tokio::select! {
                        item = next_stream_part(&mut parts_stream, timeout_ms, timeout_label) => match item {
                            None => break,
                            Some(Ok(part)) => {
                                match &part {
                                    StreamedMessagePart::Content(ContentPart::Text { text }) => {
                                        ui.text_delta(text).await;
                                    }
                                    StreamedMessagePart::Content(ContentPart::Think { think, .. }) => {
                                        ui.think_delta(think).await;
                                    }
                                    _ => {}
                                }
                                parts.push(part);
                            }
                            Some(Err(error)) => {
                                if is_context_overflow(&error) && !compacted_on_stream_overflow {
                                    compacted_on_stream_overflow = true;
                                    stream_overflow = Some(error);
                                    break;
                                }
                                if stream_attempt < self.max_retries
                                    && is_retryable_llm_error(&error)
                                {
                                    let backoff = crate::retry::backoff_delay_ms(stream_attempt);
                                    let delay = crate::retry::retry_delay_ms(&error, backoff);
                                    retry_info = Some((delay, error.to_string()));
                                    break;
                                }
                                self.session_memory.record_error(&error.to_string());
                                self.steer.clear();
                                let salvage = choose_and_replay_salvage_parts(
                                    parts,
                                    best_partial_parts,
                                    ui,
                                )
                                .await;
                                self.salvage_or_rollback_active_turn(salvage, &error.to_string());
                                return Err(error.into());
                            }
                        },
                        () = wait_for_ctrl_c() => {
                            interrupted = true;
                            break;
                        }
                        () = self.wait_cancel() => {
                            interrupted = true;
                            break;
                        }
                    }
                }

                if interrupted {
                    self.steer.clear();
                    let salvage =
                        choose_and_replay_salvage_parts(parts, best_partial_parts, ui).await;
                    let preserved = self.salvage_or_rollback_active_turn(salvage, "cancelled");
                    return Ok(TurnOutcome {
                        steps: self.last_turn_steps,
                        interrupted: true,
                        hit_step_limit: false,
                        preserved_progress: preserved,
                    });
                }

                if let Some(overflow_error) = stream_overflow {
                    if partial_content_chars(&parts) > partial_content_chars(&best_partial_parts) {
                        best_partial_parts = parts;
                    }
                    match self.run_full_compaction().await {
                        Ok(true) => {
                            self.usage.record_compaction();
                            ui.notice("compacted conversation after context overflow")
                                .await;
                            continue 'step;
                        }
                        Ok(false) if self.cancelled.load(std::sync::atomic::Ordering::SeqCst) => {
                            self.steer.clear();
                            let salvage =
                                choose_and_replay_salvage_parts(Vec::new(), best_partial_parts, ui)
                                    .await;
                            let preserved =
                                self.salvage_or_rollback_active_turn(salvage, "cancelled");
                            return Ok(TurnOutcome {
                                steps: self.last_turn_steps,
                                interrupted: true,
                                hit_step_limit: false,
                                preserved_progress: preserved,
                            });
                        }
                        Ok(false) => {
                            self.session_memory
                                .record_error(&overflow_error.to_string());
                            self.steer.clear();
                            let salvage =
                                choose_and_replay_salvage_parts(Vec::new(), best_partial_parts, ui)
                                    .await;
                            self.salvage_or_rollback_active_turn(
                                salvage,
                                &overflow_error.to_string(),
                            );
                            return Err(overflow_error.into());
                        }
                        Err(compact_error) => {
                            self.steer.clear();
                            let salvage =
                                choose_and_replay_salvage_parts(Vec::new(), best_partial_parts, ui)
                                    .await;
                            self.salvage_or_rollback_active_turn(
                                salvage,
                                &compact_error.to_string(),
                            );
                            return Err(compact_error);
                        }
                    }
                }

                if let Some((delay_ms, reason)) = retry_info {
                    if partial_content_chars(&parts) > partial_content_chars(&best_partial_parts) {
                        best_partial_parts = parts;
                    }
                    stream_attempt += 1;
                    ui.step_retrying(stream_attempt, self.max_retries, delay_ms, &reason)
                        .await;
                    if delay_ms > 0 {
                        tokio::select! {
                            biased;
                            () = self.wait_cancel() => {
                                self.steer.clear();
                                let salvage = choose_and_replay_salvage_parts(
                                    Vec::new(),
                                    best_partial_parts,
                                    ui,
                                )
                                .await;
                                let preserved =
                                    self.salvage_or_rollback_active_turn(salvage, "cancelled");
                                return Ok(TurnOutcome {
                                    steps: self.last_turn_steps,
                                    interrupted: true,
                                    hit_step_limit: false,
                                    preserved_progress: preserved,
                                });
                            }
                            () = wait_for_ctrl_c() => {
                                self.steer.clear();
                                let salvage = choose_and_replay_salvage_parts(
                                    Vec::new(),
                                    best_partial_parts,
                                    ui,
                                )
                                .await;
                                let preserved =
                                    self.salvage_or_rollback_active_turn(salvage, "cancelled");
                                return Ok(TurnOutcome {
                                    steps: self.last_turn_steps,
                                    interrupted: true,
                                    hit_step_limit: false,
                                    preserved_progress: preserved,
                                });
                            }
                            () = tokio::time::sleep(std::time::Duration::from_millis(delay_ms)) => {}
                        }
                    }
                    continue;
                }

                compacted_on_stream_overflow = false;
                break (summary_handle, parts);
            };

            self.usage.record_llm_step();
            if let Some(usage) = summary_handle.lock().expect("summary lock").usage {
                let model_name = self.active_model_name();
                self.usage.record(&model_name, usage);
                self.last_step_context_tokens = Some(usage.total());
            }

            let (content, tool_calls) = assemble_parts(parts);
            let active_model = self.active_model_name();
            if lmcode_llm::providers::is_deepseek_model(&active_model) && !tool_calls.is_empty() {
                let think_chars: usize = content
                    .iter()
                    .filter_map(|p| match p {
                        ContentPart::Think { think, .. } => Some(think.chars().count()),
                        _ => None,
                    })
                    .sum();
                let threshold = if lmcode_llm::providers::is_deepseek_flash_model(&active_model) {
                    1_800
                } else {
                    3_000
                };
                self.deepseek_overthink_nudge = (think_chars >= threshold).then_some(think_chars);
            } else {
                self.deepseek_overthink_nudge = None;
            }
            self.history
                .push(Message::assistant(content, tool_calls.clone()));

            if tool_calls.is_empty() {
                // A steer that landed while this reply was streaming keeps
                // the turn going so the model sees it.
                if self.flush_steers() {
                    continue;
                }
                self.last_turn_steps = steps;
                self.last_turn_preserved_progress = false;
                return Ok(TurnOutcome {
                    steps,
                    interrupted: false,
                    hit_step_limit: false,
                    preserved_progress: false,
                });
            }

            let mut idx = 0usize;
            while idx < tool_calls.len() {
                let mut batch: Vec<(usize, Arc<dyn Tool>, String, serde_json::Value)> = Vec::new();
                let (plan_active, plan_file) = {
                    let plan = self.plan.lock().await;
                    (
                        plan.is_active(),
                        plan.plan_path().map(|path| path.display().to_string()),
                    )
                };
                let perm_state = self.permission_state(plan_active, plan_file, None);
                let mut scan = idx;
                while scan < tool_calls.len() {
                    let call = &tool_calls[scan];
                    if call.name == "AskUserQuestion" {
                        break;
                    }
                    let Some(tool) = self.tools.iter().find(|t| t.name() == call.name).cloned()
                    else {
                        break;
                    };
                    if !tool.is_available() || !tool.concurrent_safe() {
                        break;
                    }
                    let arguments = call.arguments.clone().unwrap_or_else(|| "{}".to_string());
                    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&arguments) else {
                        break;
                    };
                    let accesses = tool.declared_file_accesses(&parsed);
                    let session_approved = self.approvals.is_approved(&call.name, &arguments);
                    let arg_matcher = |pattern: &str, is_allow: bool| {
                        tool.matches_rule_for_decision_in(&parsed, pattern, is_allow, &self.cwd)
                    };
                    let decision = decide(
                        &PermissionRequest {
                            tool_name: call.name.as_str(),
                            accesses: &accesses,
                            unrestricted: tool.unrestricted_for(&parsed),
                            declares_no_approval: !tool.requires_approval(),
                            session_approved,
                            matches_rule: tool
                                .supports_arg_rule()
                                .then_some(&arg_matcher as &dyn Fn(&str, bool) -> bool),
                            mcp_policy: tool.mcp_tool_policy(),
                        },
                        &perm_state,
                    );
                    if !matches!(
                        decision.kind,
                        crate::permission_chain::PermissionOutcome::Approve
                    ) {
                        break;
                    }
                    batch.push((scan, tool, arguments, parsed));
                    scan += 1;
                }

                if batch.len() >= 2 {
                    for (call_idx, _, arguments, _) in &batch {
                        let call = &tool_calls[*call_idx];
                        self.usage.record_tool_call(&call.name);
                        ui.tool_start(&call.id, &call.name, arguments).await;
                    }
                    let cwd = self.cwd.clone();
                    let batch_fut =
                        futures_util::future::join_all(batch.iter().map(|(_, tool, _, parsed)| {
                            let tool = Arc::clone(tool);
                            let parsed = parsed.clone();
                            let cwd = cwd.clone();
                            async move { tool.execute_rich(&parsed, &cwd).await }
                        }));
                    let batch_results = tokio::select! {
                        biased;
                        () = self.wait_cancel() => {
                            for (call_idx, _, _, _) in &batch {
                                let call = &tool_calls[*call_idx];
                                ui.tool_end(&call.id, &call.name, false, "interrupted")
                                    .await;
                            }
                            self.steer.clear();
                            let preserved =
                                self.salvage_or_rollback_active_turn(Vec::new(), "cancelled");
                            return Ok(TurnOutcome {
                                steps: self.last_turn_steps,
                                interrupted: true,
                                hit_step_limit: false,
                                preserved_progress: preserved,
                            });
                        }
                        () = wait_for_ctrl_c() => {
                            for (call_idx, _, _, _) in &batch {
                                let call = &tool_calls[*call_idx];
                                ui.tool_end(&call.id, &call.name, false, "interrupted")
                                    .await;
                            }
                            self.steer.clear();
                            let preserved =
                                self.salvage_or_rollback_active_turn(Vec::new(), "cancelled");
                            return Ok(TurnOutcome {
                                steps: self.last_turn_steps,
                                interrupted: true,
                                hit_step_limit: false,
                                preserved_progress: preserved,
                            });
                        }
                        results = batch_fut => results,
                    };
                    for ((call_idx, _, arguments, _), exec_result) in
                        batch.into_iter().zip(batch_results)
                    {
                        let call = &tool_calls[call_idx];
                        let result = match exec_result {
                            Ok(result) => result,
                            Err(error) => ToolResult::failure(format!("error: {error}")),
                        };
                        ui.tool_end(
                            &call.id,
                            &call.name,
                            result.ok,
                            &truncate_for_ui(&result.text),
                        )
                        .await;
                        let args_summary: String = arguments.chars().take(80).collect();
                        self.session_memory.record_tool_execution(
                            &call.name,
                            &args_summary,
                            !result.ok,
                        );
                        self.history
                            .push(Message::tool_result_parts(call.id.clone(), result.content));
                    }
                    let evidence = crate::grader::recent_evidence(&self.history, 8000);
                    *self.evidence_snapshot.lock().await = evidence;
                    idx = scan;
                } else {
                    let call = &tool_calls[idx];
                    let arguments = call.arguments.clone().unwrap_or_else(|| "{}".to_string());
                    self.usage.record_tool_call(&call.name);
                    ui.tool_start(&call.id, &call.name, &arguments).await;
                    match self.execute_tool(call, &arguments, ui).await {
                        ToolExec::Interrupted => {
                            ui.tool_end(&call.id, &call.name, false, "interrupted")
                                .await;
                            self.steer.clear();
                            let preserved =
                                self.salvage_or_rollback_active_turn(Vec::new(), "cancelled");
                            return Ok(TurnOutcome {
                                steps: self.last_turn_steps,
                                interrupted: true,
                                hit_step_limit: false,
                                preserved_progress: preserved,
                            });
                        }
                        ToolExec::Finished(result) => {
                            ui.tool_end(
                                &call.id,
                                &call.name,
                                result.ok,
                                &truncate_for_ui(&result.text),
                            )
                            .await;
                            // Session running notes (post-compaction context retention).
                            let args_summary: String = arguments.chars().take(80).collect();
                            self.session_memory.record_tool_execution(
                                &call.name,
                                &args_summary,
                                !result.ok,
                            );
                            self.history
                                .push(Message::tool_result_parts(call.id.clone(), result.content));
                            // Keep the grader's evidence snapshot current mid-turn: the
                            // model may call UpdateGoal(complete) before the turn ends.
                            let evidence = crate::grader::recent_evidence(&self.history, 8000);
                            *self.evidence_snapshot.lock().await = evidence;
                        }
                    }
                    idx += 1;
                }
            }
        }
    }

    /// Resolves when an external cancel signal fires (never, when unset).
    async fn wait_cancel(&self) {
        match &self.cancel {
            Some(cancel) => {
                let mut ext = std::pin::pin!(cancel.notified());
                let mut int = std::pin::pin!(self.internal_cancel.notified());
                // Register waiters BEFORE reading `self.cancelled` so a cancel
                // arriving between the flag check and polling cannot be lost.
                ext.as_mut().enable();
                int.as_mut().enable();
                if self.cancelled.load(std::sync::atomic::Ordering::SeqCst) {
                    return;
                }
                tokio::select! {
                    () = ext => {
                        self.cancelled.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    () = int => {}
                }
            }
            None => {
                if self.cancelled.load(std::sync::atomic::Ordering::SeqCst) {
                    return;
                }
                std::future::pending().await
            }
        }
    }

    /// Apply compaction and return the message list to send to the model.
    async fn prepare_history(&mut self, ui: &mut dyn TurnUi) -> Result<Vec<Message>, CoreError> {
        if self.pipeline.max_context_tokens() == 0 {
            return Ok(self.history.clone());
        }
        let tool_tokens = self.active_tool_tokens();
        let base = estimate_tokens(&self.system_prompt) + tool_tokens;
        let used = base + estimate_tokens_for_messages(&self.history);

        if !self.pipeline.should_compact(used) {
            return Ok(self.pipeline.apply_micro_with_base(&self.history, base));
        }

        // Micro first (free), then full summarization when still over.
        let projected = self.pipeline.apply_micro_with_base(&self.history, base);
        let used_after_micro = base + estimate_tokens_for_messages(&projected);
        if !self.pipeline.should_compact(used_after_micro) {
            self.usage.record_compaction();
            ui.notice(&format!(
                "micro-compaction applied: {used} → {used_after_micro} estimated tokens"
            ))
            .await;
            return Ok(projected);
        }

        if self.pipeline.breaker_open() {
            ui.notice("compaction disabled for this turn after repeated failures")
                .await;
            return Ok(projected);
        }

        match self.run_full_compaction().await {
            Ok(true) => {
                self.pipeline.record_success();
                self.usage.record_compaction();
                let after = base + estimate_tokens_for_messages(&self.history);
                if let Some(warning) = self.compaction_memo_warning.take() {
                    ui.notice(&warning).await;
                }
                ui.notice(&format!(
                    "compacted conversation: {used} → {after} estimated tokens"
                ))
                .await;
                Ok(self.pipeline.apply_micro_with_base(&self.history, base))
            }
            Ok(false) => Ok(projected),
            Err(error) => {
                self.pipeline.record_failure();
                if self.pipeline.should_block(used) {
                    // Blocking threshold: the turn cannot continue safely.
                    return Err(error);
                }
                ui.notice(&format!("compaction failed (continuing): {error}"))
                    .await;
                Ok(projected)
            }
        }
    }

    /// Summarize the old prefix of the history with the model.
    /// Returns `true` when the history was replaced.
    async fn run_full_compaction(&mut self) -> Result<bool, CoreError> {
        let Some(split) = self.pipeline.plan_full_split(&self.history) else {
            return Ok(false);
        };
        if split == 0 {
            return Ok(false);
        }
        let to_summarize: Vec<Message> = self.history[..split].to_vec();
        let rendered = render_messages(&to_summarize);
        let instruction = include_str!("compaction.md");
        let prompt = format!("{instruction}\n\n<conversation>\n{rendered}\n</conversation>");

        let summary = tokio::select! {
            biased;
            () = self.wait_cancel() => return Ok(false),
            res = self.collect_completion(&prompt) => res?,
        };
        self.commit_compaction(split, &summary);
        Ok(true)
    }

    /// Replace the leading `split` messages with one compaction summary.
    fn commit_compaction(&mut self, split: usize, summary: &str) {
        let mut new_history = Vec::with_capacity(self.history.len() - split + 1);
        new_history.push(
            Message::user(format!(
                "[Context compaction] The earlier conversation was summarized:\n\n{summary}"
            ))
            .with_origin(MessageOrigin::CompactionSummary),
        );
        new_history.extend_from_slice(&self.history[split..]);
        self.history = new_history;
        if let Some(cp) = self.active_turn_checkpoint.as_mut() {
            // `self.history[..split]` was replaced by 1 CompactionSummary message.
            *cp = if *cp >= split {
                (*cp - split + 1).min(self.history.len())
            } else {
                1.min(self.history.len())
            };
        }
        self.preferences_injector.on_context_compacted(split);
        self.computer_use_injector.on_context_compacted();
        self.pipeline.reset_micro();
        self.session_memory.mark_compacted();
        self.last_pref_store_version = None;
        self.last_step_context_tokens = None;
        // Memo extraction must not sink a summary that is already committed.
        self.compaction_memo_warning = self.store_compaction_memos(summary);
    }

    /// Summarize the longest safe prefix and persist the shorter history.
    ///
    /// The conversation is given to the model as the system prompt. The user
    /// turn stays a short instruction so the stored summary does not echo the
    /// whole transcript back into the history.
    pub async fn compact_now(
        &mut self,
        instruction: Option<&str>,
    ) -> Result<CompactionOutcome, CoreError> {
        let Some(split) = CompactionPipeline::plan_manual_split(&self.history) else {
            return Err(CoreError::Compaction(
                "No prefix that can be compacted in current history.".to_string(),
            ));
        };
        let tokens_before = estimate_tokens_for_messages(&self.history);
        let rendered = render_messages(&self.history[..split]);
        let mut system = include_str!("compaction.md").to_string();
        if let Some(instruction) = instruction.map(str::trim).filter(|text| !text.is_empty()) {
            system.push_str("\n\nAdditional instruction:\n");
            system.push_str(instruction);
        }
        system.push_str("\n\n<conversation>\n");
        system.push_str(&rendered);
        system.push_str("\n</conversation>");
        let summary = self
            .collect_text(&system, "Summarize the earlier conversation.")
            .await?;
        if summary.trim().is_empty() {
            return Err(CoreError::Compaction(
                "summarizer returned no text".to_string(),
            ));
        }
        self.commit_compaction(split, &summary);
        self.usage.record_compaction();
        let tokens_after = estimate_tokens_for_messages(&self.history);
        self.save_session()?;
        Ok(CompactionOutcome {
            summary,
            compacted_count: split,
            tokens_before,
            tokens_after,
        })
    }

    /// Parse `memory-memo` fences from a compaction summary and append them.
    ///
    /// `extraction_source` stays `compaction` (the parser's value). Session id,
    /// title, and project directory are filled here. Append errors become a
    /// notice; they do not fail the compaction.
    fn store_compaction_memos(&self, summary: &str) -> Option<String> {
        let Some(store) = &self.memo_store else {
            return None;
        };
        let mut memos = parse_memory_memos(summary);
        if memos.is_empty() {
            return None;
        }
        let session_id = self
            .session
            .as_ref()
            .map(|session| session.id().to_string())
            .unwrap_or_else(|| "unknown".to_string());
        let title = self
            .session
            .as_ref()
            .and_then(|session| session.state.title.clone())
            .unwrap_or_default();
        let project_dir = project_dir_key(&self.cwd);
        let total = memos.len();
        let mut failed = 0usize;
        for memo in &mut memos {
            memo.source_session_id.clone_from(&session_id);
            memo.source_session_title = Some(title.clone());
            memo.project_dir.clone_from(&project_dir);
            if store.append(memo).is_err() {
                failed += 1;
            }
        }
        if failed > 0 {
            Some(format!(
                "failed to store {failed} of {total} memory memo(s) from compaction"
            ))
        } else {
            None
        }
    }

    /// One-shot completion collected into text (used by compaction).
    /// Empty model text is a compaction failure.
    async fn collect_completion(&self, prompt: &str) -> Result<String, CoreError> {
        let text = self.collect_text("", prompt).await?;
        if text.trim().is_empty() {
            return Err(CoreError::Compaction("summarizer returned no text".into()));
        }
        Ok(text)
    }

    /// One-shot completion with an explicit system prompt and no tools.
    /// Empty text is returned as an empty string.
    ///
    /// Uses low-cost utility thinking effort (`"low"` on DeepSeek Flash so
    /// gateways do not fall back to unbounded thinking; `"off"` on all other
    /// models) and respects configured stream timeouts so compaction / exit
    /// extraction never burn huge thinking budgets or hang silently.
    async fn collect_text(&self, system: &str, prompt: &str) -> Result<String, CoreError> {
        let model = self.active_model_name();
        let utility_effort = if lmcode_llm::providers::is_deepseek_flash_model(&model) {
            Some("low".to_string())
        } else {
            Some("off".to_string())
        };
        let stream = self
            .generate_with_retry_effort(system, &[], &[Message::user(prompt)], utility_effort)
            .await?;
        let mut parts = Vec::new();
        let mut parts_stream = stream.into_parts();
        loop {
            let (timeout_ms, label) = if parts.is_empty() {
                (self.stream_first_token_timeout_ms, "stream first-token")
            } else {
                (self.stream_idle_timeout_ms, "stream idle")
            };
            match next_stream_part(&mut parts_stream, timeout_ms, label).await {
                None => break,
                Some(item) => parts.push(item?),
            }
        }
        let (content, _) = assemble_parts(parts);
        let text = content
            .iter()
            .filter_map(|part| match part {
                ContentPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("");
        Ok(text)
    }

    /// Extract task memos from the conversation when a session ends.
    ///
    /// Mirrors `extractMemoriesOnExit`: skip histories shorter than four
    /// messages, skip an unchanged snapshot, sample the last ten messages plus
    /// pitfall windows, and ask the attached provider with no tools. There is
    /// no `utility_model` in the Rust config yet, so this uses the session
    /// provider. Failures do not advance the fingerprint. An empty parse still
    /// does. This path does not record usage and does not call the goal grader.
    pub async fn extract_memories_on_exit(&mut self) {
        let Some(store) = self.memo_store.clone() else {
            return;
        };
        let history = self.history.clone();
        if history.len() < 4 {
            return;
        }
        let fingerprint = history_fingerprint(&history);
        if self.last_exit_fingerprint == Some(fingerprint) {
            return;
        }

        let session_id = self
            .session
            .as_ref()
            .map(|session| session.id().to_string())
            .unwrap_or_else(|| "unknown".to_string());
        let title = self
            .session
            .as_ref()
            .and_then(|session| session.state.title.clone())
            .unwrap_or_default();
        let project_dir = project_dir_key(&self.cwd);
        let pending = load_pending_refs(&store);
        let sample = render_exit_sample(&history);
        let prompt =
            build_exit_extraction_prompt(&session_id, history.len(), &sample, Some(&pending));

        let summary = match self
            .collect_text(EXIT_EXTRACTION_SYSTEM_PROMPT, &prompt)
            .await
        {
            Ok(summary) => summary,
            Err(_) => return,
        };

        let mut memos = parse_memory_memos(&summary);
        let resolved_ids = parse_resolved_pending_ids(&summary);
        if memos.is_empty() && resolved_ids.is_empty() {
            self.last_exit_fingerprint = Some(fingerprint);
            return;
        }

        for memo in &mut memos {
            memo.source_session_id.clone_from(&session_id);
            memo.source_session_title = Some(title.clone());
            memo.extraction_source = "exit".to_string();
            memo.project_dir.clone_from(&project_dir);
            let _ = store.append(memo);
        }
        let offered: std::collections::HashSet<&str> =
            pending.iter().map(|task| task.id.as_str()).collect();
        for id in &resolved_ids {
            if !offered.contains(id.as_str()) {
                continue;
            }
            let still_pending = store
                .find_by_id(id)
                .ok()
                .flatten()
                .is_some_and(|memo| memo.kind == MemoKind::Pending);
            if still_pending {
                let _ = store.delete(id);
            }
        }
        self.last_exit_fingerprint = Some(fingerprint);
    }

    /// One model call, retried when the error is transient.
    ///
    /// Context overflow returns on the first attempt so the turn can compact
    /// instead of sending the same overflowing request again.
    async fn generate_with_retry(
        &self,
        system_prompt: &str,
        tools: &[ToolDefinition],
        history: &[Message],
    ) -> Result<StreamedMessage, LlmError> {
        self.generate_with_retry_effort(system_prompt, tools, history, self.thinking_effort.clone())
            .await
    }

    async fn generate_with_retry_effort(
        &self,
        system_prompt: &str,
        tools: &[ToolDefinition],
        history: &[Message],
        thinking_effort: Option<String>,
    ) -> Result<StreamedMessage, LlmError> {
        let max_attempts = self.max_retries;
        let provider = Arc::clone(&self.provider);
        let system_prompt = system_prompt.to_string();
        let tools = tools.to_vec();
        let history = history.to_vec();
        chat_with_retry(
            max_attempts,
            true,
            is_retryable_llm_error,
            move |_attempt| {
                let provider = Arc::clone(&provider);
                let system_prompt = system_prompt.clone();
                let tools = tools.clone();
                let history = history.clone();
                let thinking_effort = thinking_effort.clone();
                async move {
                    provider
                        .generate(
                            &system_prompt,
                            &tools,
                            &history,
                            GenerateOptions {
                                thinking_effort,
                                ..Default::default()
                            },
                        )
                        .await
                }
            },
            |delay_ms| async move {
                if delay_ms > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                }
            },
        )
        .await
    }

    /// Append steered user prompts. Returns true when at least one was added.
    fn flush_steers(&mut self) -> bool {
        let pending = self.steer.take();
        if pending.is_empty() {
            return false;
        }
        self.history.extend(pending);
        true
    }

    async fn execute_tool(
        &mut self,
        call: &ToolCall,
        arguments: &str,
        ui: &mut dyn TurnUi,
    ) -> ToolExec {
        let Some(tool) = self
            .tools
            .iter()
            .find(|tool| tool.name() == call.name)
            .cloned()
        else {
            return ToolExec::Finished(ToolResult::failure(format!(
                "error: unknown tool `{}`",
                call.name
            )));
        };
        if !tool.is_available() {
            return ToolExec::Finished(ToolResult::failure(format!(
                "error: tool `{}` is not currently available",
                call.name
            )));
        }
        let parsed: serde_json::Value = match serde_json::from_str(arguments) {
            Ok(value) => value,
            Err(error) => {
                return ToolExec::Finished(ToolResult::failure(format!(
                    "error: invalid tool arguments JSON: {error}"
                )));
            }
        };
        let (plan_active, plan_file) = {
            let plan = self.plan.lock().await;
            (
                plan.is_active(),
                plan.plan_path().map(|path| path.display().to_string()),
            )
        };
        let accesses = tool.declared_file_accesses(&parsed);
        let session_approved = self.approvals.is_approved(&call.name, arguments);
        let plan_review = if call.name == "ExitPlanMode" {
            plan_file
                .as_deref()
                .and_then(|path| std::fs::read_to_string(path).ok())
                .filter(|text| !text.trim().is_empty())
        } else {
            None
        };
        let arg_matcher = |pattern: &str, is_allow: bool| {
            tool.matches_rule_for_decision_in(&parsed, pattern, is_allow, &self.cwd)
        };
        let decision = decide(
            &PermissionRequest {
                tool_name: call.name.as_str(),
                accesses: &accesses,
                unrestricted: tool.unrestricted_for(&parsed),
                declares_no_approval: !tool.requires_approval(),
                session_approved,
                matches_rule: tool
                    .supports_arg_rule()
                    .then_some(&arg_matcher as &dyn Fn(&str, bool) -> bool),
                mcp_policy: tool.mcp_tool_policy(),
            },
            &self.permission_state(plan_active, plan_file, plan_review),
        );
        match decision.kind {
            crate::permission_chain::PermissionOutcome::Deny => {
                let message = decision.message.unwrap_or_else(|| {
                    format!("Tool \"{}\" was denied by permission rule.", call.name)
                });
                return ToolExec::Finished(ToolResult::failure(format!("error: {message}")));
            }
            crate::permission_chain::PermissionOutcome::Ask => {
                // `decide()` already checks `session_approved` at the exact
                // precedence after sensitive-file / git-control / outside-cwd /
                // ExitPlanMode review checks. Reaching `Ask` here always
                // requires live user confirmation.
                let approved = tokio::select! {
                    biased;
                    () = self.wait_cancel() => return ToolExec::Interrupted,
                    () = wait_for_ctrl_c() => return ToolExec::Interrupted,
                    res = ui.approve(&call.name, arguments) => res,
                };
                if !approved {
                    return ToolExec::Finished(ToolResult::failure("error: denied by user"));
                }
                self.approvals.record(&call.name, arguments);
            }
            crate::permission_chain::PermissionOutcome::Approve => {}
        }
        // Questions are asked after the chain so auto mode can deny them,
        // and before execution because a question is not a file write.
        if call.name == "AskUserQuestion" {
            return self.ask_user_question(&parsed, ui).await;
        }
        let exec_result = tokio::select! {
            biased;
            () = self.wait_cancel() => return ToolExec::Interrupted,
            () = wait_for_ctrl_c() => return ToolExec::Interrupted,
            res = tool.execute_rich(&parsed, &self.cwd) => res,
        };
        match exec_result {
            Ok(result) => ToolExec::Finished(result),
            Err(error) => ToolExec::Finished(ToolResult::failure(format!("error: {error}"))),
        }
    }

    /// Validate, ask the UI, and shape the tool result.
    /// Cancel and Ctrl+C abort the turn instead of feeding the model an error.
    async fn ask_user_question(
        &mut self,
        arguments: &serde_json::Value,
        ui: &mut dyn TurnUi,
    ) -> ToolExec {
        let questions = match crate::tools::ask_user::parse_questions(arguments) {
            Ok(questions) => questions,
            Err(error) => {
                return ToolExec::Finished(ToolResult::failure(format!("error: {error}")));
            }
        };
        let answer = tokio::select! {
            biased;
            () = self.wait_cancel() => return ToolExec::Interrupted,
            () = wait_for_ctrl_c() => return ToolExec::Interrupted,
            answer = ui.ask_user(&questions) => answer,
        };
        let (output, ok) = crate::tools::ask_user::format_ask_user_result(answer);
        if ok {
            ToolExec::Finished(ToolResult::success(output))
        } else {
            ToolExec::Finished(ToolResult::failure(format!("error: {output}")))
        }
    }

    /// When the active model has `image_in = false`, save any inline base64
    /// image attachments to disk under `<session_dir>/attachments` and return a
    /// text prompt noting their local paths so a vision MCP (e.g. `visual-mcp`)
    /// can inspect them instead of triggering an HTTP 400 from a text-only API.
    fn degrade_images_for_non_vision(&self, input: &str, images: &[String]) -> String {
        let dir = self
            .session
            .as_ref()
            .map(|session| session.directory().join("attachments"))
            .unwrap_or_else(|| std::env::temp_dir().join("lmcode-attachments"));
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let mut refs: Vec<String> = Vec::with_capacity(images.len());
        for (index, item) in images.iter().enumerate() {
            if let Some(rest) = item.strip_prefix("data:")
                && let Some((meta, b64)) = rest.split_once(";base64,")
                && let Some(bytes) = decode_base64(b64)
            {
                let ext = match meta.trim().to_ascii_lowercase().as_str() {
                    "image/png" => "png",
                    "image/jpeg" | "image/jpg" => "jpg",
                    "image/gif" => "gif",
                    "image/webp" => "webp",
                    "image/bmp" => "bmp",
                    _ => "bin",
                };
                if std::fs::create_dir_all(&dir).is_ok() {
                    let target = dir.join(format!("image-{ts}-{}.{}", index + 1, ext));
                    if std::fs::write(&target, &bytes).is_ok() {
                        refs.push(target.display().to_string());
                        continue;
                    }
                }
            }
            refs.push(item.clone());
        }
        let mut note = String::from(
            "<system>The current model does not support direct image input (image_in = false). \
             The user attached image(s) saved at:\n",
        );
        for reference in &refs {
            note.push_str("- ");
            note.push_str(reference);
            note.push('\n');
        }
        note.push_str(
            "Use an available vision MCP tool (such as visual-mcp) to inspect these image files, \
             or inform the user to switch to a vision-capable model.</system>",
        );
        if input.trim().is_empty() {
            note
        } else {
            format!("{input}\n\n{note}")
        }
    }
}

async fn next_stream_part<S>(
    parts_stream: &mut S,
    timeout_ms: Option<u64>,
    label: &'static str,
) -> Option<Result<StreamedMessagePart, LlmError>>
where
    S: futures_util::Stream<Item = Result<StreamedMessagePart, LlmError>> + Unpin,
{
    match timeout_ms.filter(|ms| *ms > 0) {
        Some(ms) => {
            match tokio::time::timeout(std::time::Duration::from_millis(ms), parts_stream.next())
                .await
            {
                Ok(item) => item,
                Err(_) => Some(Err(LlmError::Timeout(format!(
                    "{label} timed out after {ms}ms"
                )))),
            }
        }
        None => parts_stream.next().await,
    }
}

fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf = 0u32;
    let mut bits = 0u8;
    for byte in input.bytes() {
        if byte.is_ascii_whitespace() {
            continue;
        }
        if byte == b'=' {
            break;
        }
        let val = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    Some(out)
}

fn project_dir_key(path: &std::path::Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// How many pending memos the exit prompt may offer for closure.
const PENDING_TASK_SCAN_LIMIT: usize = 12;

fn load_pending_refs(store: &MemoStore) -> Vec<PendingTaskRef> {
    let Ok(memos) = store.list_by_kind(MemoKind::Pending) else {
        return Vec::new();
    };
    memos
        .into_iter()
        .filter(|memo| !memo.id.is_empty())
        .take(PENDING_TASK_SCAN_LIMIT)
        .map(|memo| PendingTaskRef {
            id: memo.id,
            user_need: memo.user_need.trim().to_string(),
        })
        .collect()
}

fn history_fingerprint(history: &[Message]) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for message in history {
        role_name(message.role).hash(&mut hasher);
        message.text().hash(&mut hasher);
        message.tool_call_id.hash(&mut hasher);
        for call in &message.tool_calls {
            call.id.hash(&mut hasher);
            call.name.hash(&mut hasher);
            call.arguments.hash(&mut hasher);
        }
    }
    hasher.finish()
}

fn role_name(role: Role) -> &'static str {
    match role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    }
}

/// Text parts joined with a space. `Message::text` concatenates with no
/// separator; the exit sampler matches the TypeScript `join(' ')`.
fn message_sample_text(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|part| match part {
            ContentPart::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Last 10 messages, plus up to 20 newest pitfall-window messages from the
/// older prefix. A pitfall is a tool message whose text starts with `error:`.
fn render_exit_sample(history: &[Message]) -> String {
    const RECENT_COUNT: usize = 10;
    const MAX_PITFALL_MESSAGES: usize = 20;
    let start = history.len().saturating_sub(RECENT_COUNT);
    let mut pitfalls = Vec::new();
    for index in 0..start {
        let Some(message) = history.get(index) else {
            continue;
        };
        if message.role != Role::Tool || !message_sample_text(message).starts_with("error:") {
            continue;
        }
        let from = index.saturating_sub(2);
        let to = (index + 2).min(start.saturating_sub(1));
        for neighbor in from..=to {
            if !pitfalls.contains(&neighbor) {
                pitfalls.push(neighbor);
            }
        }
    }
    pitfalls.sort_unstable();
    let keep_from = pitfalls.len().saturating_sub(MAX_PITFALL_MESSAGES);
    let mut indices = pitfalls[keep_from..].to_vec();
    indices.extend(start..history.len());
    indices.sort_unstable();
    indices.dedup();
    indices
        .into_iter()
        .map(|index| {
            let message = &history[index];
            let clipped: String = message_sample_text(message).chars().take(300).collect();
            format!("[{}] {clipped}", role_name(message.role))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::path::Path;
    use std::sync::Mutex;

    use lmcode_llm::LlmError;
    use lmcode_llm::message::Role;
    use lmcode_llm::provider::{BoxStream, FinishReason, StreamSummary, StreamedMessage};

    /// Provider that replays a fixed script of streamed parts, one script
    /// entry per `generate` call.
    struct MockProvider {
        turns: Mutex<VecDeque<Vec<StreamedMessagePart>>>,
        seen: Mutex<Vec<Vec<Message>>>,
    }

    #[async_trait]
    impl ChatProvider for MockProvider {
        fn name(&self) -> &str {
            "mock"
        }
        fn model_name(&self) -> &str {
            "mock-model"
        }
        async fn generate(
            &self,
            _system_prompt: &str,
            _tools: &[ToolDefinition],
            history: &[Message],
            _options: GenerateOptions,
        ) -> Result<StreamedMessage, LlmError> {
            self.seen.lock().unwrap().push(history.to_vec());
            let parts = self.turns.lock().unwrap().pop_front().unwrap_or_default();
            let stream: BoxStream<Result<StreamedMessagePart, LlmError>> =
                Box::pin(futures_util::stream::iter(parts.into_iter().map(Ok)));
            let summary = StreamSummary {
                finish_reason: Some(FinishReason::Completed),
                ..StreamSummary::default()
            };
            Ok(StreamedMessage::new(stream, Arc::new(Mutex::new(summary))))
        }
    }

    struct EchoTool {
        requires_approval: bool,
    }

    #[async_trait]
    impl Tool for EchoTool {
        fn name(&self) -> &str {
            "Echo"
        }
        fn description(&self) -> &str {
            "Echo the `value` argument back"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": { "value": { "type": "string" } },
                "required": ["value"]
            })
        }
        fn requires_approval(&self) -> bool {
            self.requires_approval
        }
        async fn execute(
            &self,
            arguments: &serde_json::Value,
            _cwd: &Path,
        ) -> Result<String, String> {
            Ok(format!(
                "echo: {}",
                arguments["value"].as_str().unwrap_or("")
            ))
        }
    }

    #[derive(Default)]
    struct MockUi {
        text: String,
        think: String,
        tool_starts: Vec<String>,
        approve_result: bool,
        approvals_requested: usize,
        notices: Vec<String>,
        retries: Vec<(u32, u32, String)>,
    }

    #[async_trait]
    impl TurnUi for MockUi {
        async fn text_delta(&mut self, text: &str) {
            self.text.push_str(text);
        }
        async fn think_delta(&mut self, text: &str) {
            self.think.push_str(text);
        }
        async fn tool_start(&mut self, _id: &str, name: &str, _arguments: &str) {
            self.tool_starts.push(name.to_string());
        }
        async fn tool_end(&mut self, _id: &str, _name: &str, _ok: bool, _result: &str) {}
        async fn step_retrying(
            &mut self,
            next_attempt: u32,
            max_attempts: u32,
            _delay_ms: u64,
            reason: &str,
        ) {
            self.retries
                .push((next_attempt, max_attempts, reason.to_string()));
        }
        async fn approve(&mut self, _name: &str, _arguments: &str) -> bool {
            self.approvals_requested += 1;
            self.approve_result
        }
        async fn notice(&mut self, message: &str) {
            self.notices.push(message.to_string());
        }
    }

    fn tool_call_part(id: &str, name: &str, arguments: &str) -> StreamedMessagePart {
        StreamedMessagePart::ToolCall(ToolCall {
            id: id.to_string(),
            name: name.to_string(),
            arguments: Some(arguments.to_string()),
            stream_index: Some(0),
            thought_signature: None,
        })
    }

    fn text_part(text: &str) -> StreamedMessagePart {
        StreamedMessagePart::Content(ContentPart::Text {
            text: text.to_string(),
        })
    }

    fn agent_with(turns: Vec<Vec<StreamedMessagePart>>, tool: EchoTool, max_steps: usize) -> Agent {
        let provider = Arc::new(MockProvider {
            turns: Mutex::new(VecDeque::from(turns)),
            seen: Mutex::new(Vec::new()),
        });
        let mut agent = Agent::new(
            provider,
            vec![Arc::new(tool)],
            "system prompt",
            PathBuf::from("."),
        );
        agent.set_max_steps(max_steps);
        agent
    }

    #[tokio::test]
    async fn runs_tool_call_loop_and_appends_history() {
        let mut agent = agent_with(
            vec![
                vec![
                    text_part("let me "),
                    tool_call_part("call_1", "Echo", r#"{"value":"hi"}"#),
                ],
                vec![text_part("done")],
            ],
            EchoTool {
                requires_approval: false,
            },
            10,
        );
        let mut ui = MockUi::default();

        let outcome = agent.run_turn("say hi", &mut ui).await.unwrap();

        assert_eq!(outcome.steps, 2);
        assert!(!outcome.interrupted);
        assert!(!outcome.hit_step_limit);
        assert_eq!(ui.text, "let me done");
        assert_eq!(ui.tool_starts, vec!["Echo"]);
        assert_eq!(ui.approvals_requested, 0, "auto-approved tool must not ask");

        let history = agent.history();
        assert_eq!(history.len(), 4);
        assert_eq!(history[0].role, Role::User);
        assert_eq!(history[1].role, Role::Assistant);
        assert_eq!(history[1].tool_calls.len(), 1);
        assert_eq!(history[1].tool_calls[0].stream_index, None);
        assert_eq!(history[2].role, Role::Tool);
        assert_eq!(history[2].text(), "echo: hi");
        assert_eq!(history[3].role, Role::Assistant);
        assert_eq!(history[3].text(), "done");
    }

    #[tokio::test]
    async fn denied_tool_call_reports_denial_to_the_model() {
        let mut agent = agent_with(
            vec![
                vec![tool_call_part("call_1", "Echo", r#"{"value":"x"}"#)],
                vec![text_part("understood")],
            ],
            EchoTool {
                requires_approval: true,
            },
            10,
        );
        let mut ui = MockUi {
            approve_result: false,
            ..MockUi::default()
        };

        let outcome = agent.run_turn("do it", &mut ui).await.unwrap();

        assert_eq!(outcome.steps, 2);
        assert_eq!(ui.approvals_requested, 1);
        assert!(agent.history()[2].text().contains("denied"));
    }

    #[tokio::test]
    async fn workspace_write_sandbox_denies_before_the_tool_runs() {
        struct OutsideWrite {
            ran: Arc<std::sync::atomic::AtomicBool>,
        }

        #[async_trait]
        impl Tool for OutsideWrite {
            fn name(&self) -> &str {
                "Write"
            }
            fn description(&self) -> &str {
                "probe"
            }
            fn parameters_schema(&self) -> serde_json::Value {
                serde_json::json!({"type": "object"})
            }
            fn declared_file_accesses(
                &self,
                _arguments: &serde_json::Value,
            ) -> Vec<crate::permission::FileAccess> {
                vec![crate::permission::FileAccess::new(
                    "/tmp/outside.ts",
                    crate::permission::FileOperation::Write,
                )]
            }
            async fn execute(
                &self,
                _arguments: &serde_json::Value,
                _cwd: &Path,
            ) -> Result<String, String> {
                self.ran.store(true, std::sync::atomic::Ordering::Relaxed);
                Ok("wrote".to_string())
            }
        }

        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let provider = Arc::new(MockProvider {
            turns: Mutex::new(VecDeque::from(vec![
                vec![tool_call_part("call_1", "Write", "{}")],
                vec![text_part("stopped")],
            ])),
            seen: Mutex::new(Vec::new()),
        });
        let mut agent = Agent::new(
            provider,
            vec![Arc::new(OutsideWrite {
                ran: Arc::clone(&ran),
            })],
            "system",
            PathBuf::from("/workspace"),
        );
        agent.set_permission_mode(crate::config::PermissionMode::Yolo);
        agent.set_file_sandbox(crate::config::FileSandboxMode::WorkspaceWrite);
        let mut ui = MockUi {
            approve_result: true,
            ..MockUi::default()
        };

        agent.run_turn("write outside", &mut ui).await.unwrap();

        assert!(!ran.load(std::sync::atomic::Ordering::Relaxed));
        assert_eq!(ui.approvals_requested, 0);
        assert!(agent.history()[2].text().contains(
            "File writes outside the workspace are disabled by the workspace-write file sandbox."
        ));
    }

    #[tokio::test]
    async fn stops_at_step_limit_without_losing_history() {
        let mut agent = agent_with(
            vec![
                vec![tool_call_part("call_1", "Echo", r#"{"value":"a"}"#)],
                vec![tool_call_part("call_2", "Echo", r#"{"value":"b"}"#)],
            ],
            EchoTool {
                requires_approval: false,
            },
            1,
        );
        let mut ui = MockUi::default();

        let outcome = agent.run_turn("loop", &mut ui).await.unwrap();

        assert!(outcome.hit_step_limit);
        assert_eq!(outcome.steps, 1);
        // user + assistant(tool call) + tool result
        assert_eq!(agent.history().len(), 3);
    }

    #[tokio::test]
    async fn unknown_tool_returns_error_to_the_model() {
        let mut agent = agent_with(
            vec![
                vec![tool_call_part("call_1", "Nope", "{}")],
                vec![text_part("ok")],
            ],
            EchoTool {
                requires_approval: false,
            },
            10,
        );
        let mut ui = MockUi::default();

        agent.run_turn("use nope", &mut ui).await.unwrap();

        assert!(agent.history()[2].text().contains("unknown tool"));
    }

    #[tokio::test]
    async fn micro_projection_reaches_the_model_without_mutating_history() {
        let provider = Arc::new(MockProvider {
            turns: Mutex::new(VecDeque::from(vec![vec![text_part("ok")]])),
            seen: Mutex::new(Vec::new()),
        });
        let mut agent = Agent::new(
            provider.clone(),
            vec![Arc::new(EchoTool {
                requires_approval: false,
            })],
            "system prompt",
            PathBuf::from("."),
        );
        agent.set_compaction_limits(1_000, 100);
        let long_result = "z".repeat(2_000);
        let mut history = Vec::new();
        for index in 0..24 {
            history.push(Message::user(format!("m{index}")));
        }
        history.insert(1, Message::tool_result("call_long", &long_result));
        agent.history = history;

        let mut ui = MockUi::default();
        agent.run_turn("go", &mut ui).await.unwrap();

        // The model saw the truncated projection…
        let seen = provider.seen.lock().unwrap();
        let sent = seen.last().unwrap();
        assert!(
            sent.iter()
                .any(|m| m.text() == crate::compaction::MICRO_MARKER),
            "projection should carry the micro marker"
        );
        // …while the stored history stays intact.
        assert!(
            agent.history().iter().any(|m| m.text() == long_result),
            "stored history must keep the original tool result"
        );
    }

    #[tokio::test]
    async fn full_compaction_summarizes_and_replaces_history() {
        let mut agent = agent_with(
            vec![
                vec![text_part("SUMMARY-TEXT")],
                vec![text_part("final answer")],
            ],
            EchoTool {
                requires_approval: false,
            },
            10,
        );
        agent.set_compaction_limits(2_000, 100);
        // Well over 75% of the 2000-token window.
        agent.history = vec![
            Message::user("x".repeat(3_000)),
            Message::assistant(
                vec![ContentPart::Text {
                    text: "y".repeat(3_000),
                }],
                vec![],
            ),
            Message::user("recent question"),
        ];

        let mut ui = MockUi::default();
        let outcome = agent.run_turn("go", &mut ui).await.unwrap();

        assert_eq!(outcome.steps, 1);
        let history = agent.history();
        assert!(
            history[0].text().contains("SUMMARY-TEXT"),
            "first message should be the summary, got: {:?}",
            history[0].text()
        );
        assert!(
            history.iter().any(|m| m.text() == "go"),
            "the current user message must survive"
        );
        assert!(
            ui.notices
                .iter()
                .any(|n| n.contains("compacted conversation")),
            "notices: {:?}",
            ui.notices
        );
    }

    fn memo_summary(user_need: &str) -> String {
        format!(
            "SUMMARY-TEXT\n```memory-memo\n{{\"userNeed\":\"{user_need}\",\"approach\":\"解析围栏\",\"outcome\":\"完成\",\"whatFailed\":\"none\",\"whatWorked\":\"接到压缩\"}}\n```\n"
        )
    }

    #[tokio::test]
    async fn compaction_stores_memos_with_session_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            Arc::new(lmcode_memory::MemoStore::open(&dir.path().join("memos.sqlite")).unwrap());
        let sessions = crate::session::SessionStore::with_root(dir.path().join("sessions"));
        let mut session = sessions.create(Path::new("E:/work"), "mock").unwrap();
        session.state.title = Some("压缩试验".to_string());
        let session_id = session.id().to_string();

        let mut agent = agent_with(
            vec![
                vec![text_part(&memo_summary("记住压缩"))],
                vec![text_part("final answer")],
            ],
            EchoTool {
                requires_approval: false,
            },
            10,
        );
        agent.attach_memo_store(Arc::clone(&store));
        agent.attach_session(session);
        agent.set_compaction_limits(2_000, 100);
        agent.history = vec![
            Message::user("x".repeat(3_000)),
            Message::assistant(
                vec![ContentPart::Text {
                    text: "y".repeat(3_000),
                }],
                vec![],
            ),
            Message::user("recent question"),
        ];

        let mut ui = MockUi::default();
        agent.run_turn("go", &mut ui).await.unwrap();

        assert!(agent.history()[0].text().contains("SUMMARY-TEXT"));
        let memos = store.all().unwrap();
        assert_eq!(memos.len(), 1);
        assert_eq!(memos[0].user_need, "记住压缩");
        assert_eq!(memos[0].extraction_source, "compaction");
        assert_eq!(memos[0].source_session_id, session_id);
        assert_eq!(memos[0].source_session_title.as_deref(), Some("压缩试验"));
        assert_eq!(memos[0].project_dir, ".");
        assert!(
            ui.notices
                .iter()
                .any(|notice| notice.contains("compacted conversation"))
        );
        assert!(
            ui.notices
                .iter()
                .all(|notice| !notice.contains("failed to store"))
        );
    }

    #[tokio::test]
    async fn compaction_keeps_the_summary_when_memo_appends_fail() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            Arc::new(lmcode_memory::MemoStore::open(&dir.path().join("memos.sqlite")).unwrap());
        store.refuse_writes().unwrap();
        let mut agent = agent_with(
            vec![
                vec![text_part(&memo_summary("写不进去"))],
                vec![text_part("final answer")],
            ],
            EchoTool {
                requires_approval: false,
            },
            10,
        );
        agent.attach_memo_store(store.clone());
        agent.set_compaction_limits(2_000, 100);
        agent.history = vec![
            Message::user("x".repeat(3_000)),
            Message::assistant(
                vec![ContentPart::Text {
                    text: "y".repeat(3_000),
                }],
                vec![],
            ),
            Message::user("recent question"),
        ];

        let mut ui = MockUi::default();
        agent.run_turn("go", &mut ui).await.unwrap();

        assert!(
            agent.history()[0].text().contains("SUMMARY-TEXT"),
            "a memo-store failure must not roll back the summary"
        );
        assert!(store.all().unwrap().is_empty());
        assert!(
            ui.notices.iter().any(|notice| {
                notice.contains("failed to store 1 of 1 memory memo(s) from compaction")
            }),
            "notices: {:?}",
            ui.notices
        );
    }

    #[test]
    fn exit_sample_keeps_recent_messages_pitfall_windows_and_clips_text() {
        let mut history = vec![
            Message::user("ctx-before"),
            Message::tool_result("c1", "error: pitfall-marker"),
            Message::user("ctx-after"),
            Message::user("still-near"),
            Message::user("NOT-IN-SAMPLE"),
        ];
        for index in 0..10 {
            if index == 3 {
                let mut message = Message::user("ignored");
                message.content = vec![
                    ContentPart::Text {
                        text: "alpha".to_string(),
                    },
                    ContentPart::Text {
                        text: "beta".to_string(),
                    },
                ];
                history.push(message);
            } else if index == 4 {
                history.push(Message::user("a".repeat(400)));
            } else {
                history.push(Message::user(format!("recent-{index}")));
            }
        }

        let sample = render_exit_sample(&history);
        assert!(sample.contains("[tool] error: pitfall-marker"));
        assert!(sample.contains("[user] ctx-before"));
        assert!(sample.contains("[user] alpha beta"));
        assert!(sample.contains(&"a".repeat(300)));
        assert!(!sample.contains(&"a".repeat(301)));
        assert!(!sample.contains("NOT-IN-SAMPLE"));
        assert!(sample.contains("[user] recent-9"));
    }

    #[test]
    fn exit_sample_keeps_only_the_newest_pitfall_window() {
        let mut history = Vec::new();
        for index in 0..30 {
            history.push(Message::tool_result(
                format!("c{index}"),
                format!("error: pit-{index:02}"),
            ));
        }
        for index in 0..10 {
            history.push(Message::user(format!("recent-{index}")));
        }

        let sample = render_exit_sample(&history);
        assert!(!sample.contains("pit-00"));
        assert!(sample.contains("pit-10"));
        assert!(sample.contains("recent-9"));
    }

    struct RecordingProvider {
        turns: Mutex<VecDeque<Result<Vec<StreamedMessagePart>, String>>>,
        systems: Mutex<Vec<String>>,
        prompts: Mutex<Vec<String>>,
        tool_counts: Mutex<Vec<usize>>,
    }

    #[async_trait]
    impl ChatProvider for RecordingProvider {
        fn name(&self) -> &str {
            "recording"
        }
        fn model_name(&self) -> &str {
            "recording-model"
        }
        async fn generate(
            &self,
            system_prompt: &str,
            tools: &[ToolDefinition],
            history: &[Message],
            _options: GenerateOptions,
        ) -> Result<StreamedMessage, LlmError> {
            self.systems.lock().unwrap().push(system_prompt.to_string());
            self.tool_counts.lock().unwrap().push(tools.len());
            self.prompts
                .lock()
                .unwrap()
                .push(history.first().map(Message::text).unwrap_or_default());
            let script = self
                .turns
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Ok(Vec::new()));
            let parts = script.map_err(LlmError::Stream)?;
            let stream: BoxStream<Result<StreamedMessagePart, LlmError>> =
                Box::pin(futures_util::stream::iter(parts.into_iter().map(Ok)));
            let summary = StreamSummary {
                finish_reason: Some(FinishReason::Completed),
                ..StreamSummary::default()
            };
            Ok(StreamedMessage::new(stream, Arc::new(Mutex::new(summary))))
        }
    }

    #[tokio::test]
    async fn exit_extraction_appends_exit_memos_resolves_offered_pending_and_skips_a_repeat() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            Arc::new(lmcode_memory::MemoStore::open(&dir.path().join("memos.sqlite")).unwrap());
        let mut pending = lmcode_memory::MemoryMemo::new(
            "继续修启动",
            "做到一半",
            "未完成",
            "old",
            ".",
            lmcode_memory::MemoKind::Pending,
            vec![],
        );
        pending.id = "pending-offered".to_string();
        let mut other_pending = lmcode_memory::MemoryMemo::new(
            "别的待办",
            "还没做",
            "未完成",
            "old",
            ".",
            lmcode_memory::MemoKind::Pending,
            vec![],
        );
        other_pending.id = "pending-keep".to_string();
        let mut task = lmcode_memory::MemoryMemo::new(
            "已完成的任务",
            "做过",
            "完成",
            "old",
            ".",
            lmcode_memory::MemoKind::Task,
            vec![],
        );
        task.id = "task-keep".to_string();
        store.append(&pending).unwrap();
        store.append(&other_pending).unwrap();
        store.append(&task).unwrap();

        let body = "\
```memory-memo
{\"userNeed\":\"退出时记住\",\"approach\":\"采样\",\"outcome\":\"完成\"}
```
```memory-resolve
{\"resolved\":[\"pending-offered\",\"invented\",\"task-keep\"]}
```
";
        let provider = Arc::new(RecordingProvider {
            turns: Mutex::new(VecDeque::from([Ok(vec![text_part(body)])])),
            systems: Mutex::new(Vec::new()),
            prompts: Mutex::new(Vec::new()),
            tool_counts: Mutex::new(Vec::new()),
        });
        let sessions = crate::session::SessionStore::with_root(dir.path().join("sessions"));
        let mut session = sessions.create(Path::new("."), "mock").unwrap();
        session.state.title = Some("退出试验".to_string());
        let session_id = session.id().to_string();

        let mut agent = Agent::new(provider.clone(), vec![], "system", PathBuf::from("."));
        agent.attach_memo_store(Arc::clone(&store));
        agent.attach_session(session);
        agent.history = vec![
            Message::user("one"),
            Message::user("two"),
            Message::assistant(
                vec![ContentPart::Text {
                    text: "three".to_string(),
                }],
                vec![],
            ),
            Message::user("four UNIQUE-OLD"),
        ];
        let before = agent.usage();
        agent.extract_memories_on_exit().await;
        let after = agent.usage();
        assert_eq!(before.llm_steps, after.llm_steps);
        assert_eq!(before.tool_calls, after.tool_calls);
        assert_eq!(before.compactions, after.compactions);
        assert_eq!(before.total.input_tokens, after.total.input_tokens);
        assert_eq!(before.total.output_tokens, after.total.output_tokens);

        assert_eq!(provider.tool_counts.lock().unwrap().as_slice(), &[0]);
        assert_eq!(
            provider.systems.lock().unwrap()[0],
            lmcode_memory::EXIT_EXTRACTION_SYSTEM_PROMPT
        );
        let prompt = provider.prompts.lock().unwrap()[0].clone();
        assert!(prompt.contains("共 4 条消息"), "{prompt}");
        assert!(prompt.contains("pending-offered"), "{prompt}");
        assert!(prompt.contains("[user] four UNIQUE-OLD"), "{prompt}");

        let created = store
            .all()
            .unwrap()
            .into_iter()
            .find(|memo| memo.user_need == "退出时记住")
            .expect("exit memo");
        assert_eq!(created.extraction_source, "exit");
        assert_eq!(created.source_session_id, session_id);
        assert_eq!(created.source_session_title.as_deref(), Some("退出试验"));
        assert_eq!(created.project_dir, ".");
        assert!(store.find_by_id("pending-offered").unwrap().is_none());
        assert!(store.find_by_id("pending-keep").unwrap().is_some());
        assert!(store.find_by_id("task-keep").unwrap().is_some());

        agent.extract_memories_on_exit().await;
        assert_eq!(provider.prompts.lock().unwrap().len(), 1);

        agent.clear_history();
        agent.history = vec![
            Message::user("fresh-a"),
            Message::user("fresh-b"),
            Message::user("fresh-c"),
            Message::user("fresh-d"),
        ];
        provider
            .turns
            .lock()
            .unwrap()
            .push_back(Ok(vec![text_part("```memory-memo\n{\"none\":true}\n```")]));
        agent.extract_memories_on_exit().await;
        let prompts = provider.prompts.lock().unwrap();
        assert_eq!(prompts.len(), 2);
        assert!(prompts[1].contains("fresh-d"));
        assert!(!prompts[1].contains("UNIQUE-OLD"));
    }

    #[tokio::test]
    async fn exit_extraction_skips_short_histories_and_retries_after_a_model_error() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            Arc::new(lmcode_memory::MemoStore::open(&dir.path().join("memos.sqlite")).unwrap());
        let provider = Arc::new(RecordingProvider {
            turns: Mutex::new(VecDeque::from([
                Err("model down".to_string()),
                Ok(vec![text_part(
                    "```memory-memo\n{\"userNeed\":\"第二次成功\",\"approach\":\"重试\",\"outcome\":\"完成\"}\n```",
                )]),
            ])),
            systems: Mutex::new(Vec::new()),
            prompts: Mutex::new(Vec::new()),
            tool_counts: Mutex::new(Vec::new()),
        });
        let mut agent = Agent::new(provider.clone(), vec![], "system", PathBuf::from("."));
        agent.attach_memo_store(Arc::clone(&store));
        agent.history = vec![
            Message::user("only"),
            Message::user("two"),
            Message::user("three"),
        ];
        agent.extract_memories_on_exit().await;
        assert!(provider.prompts.lock().unwrap().is_empty());

        agent.history.push(Message::user("four"));
        agent.extract_memories_on_exit().await;
        assert!(store.all().unwrap().is_empty());
        assert_eq!(provider.prompts.lock().unwrap().len(), 1);

        agent.extract_memories_on_exit().await;
        let memos = store.all().unwrap();
        assert_eq!(memos.len(), 1);
        assert_eq!(memos[0].user_need, "第二次成功");
        assert_eq!(memos[0].extraction_source, "exit");
        assert_eq!(memos[0].source_session_id, "unknown");

        agent.extract_memories_on_exit().await;
        assert_eq!(provider.prompts.lock().unwrap().len(), 2);
    }

    const QUESTION_ARGS: &str = r#"{"questions":[{"question":"Which database?","header":"Storage","options":[{"label":"Postgres","description":"Relational storage"},{"label":"SQLite","description":"Embedded storage"}]}]}"#;

    fn agent_asking(turns: Vec<Vec<StreamedMessagePart>>) -> Agent {
        let provider = Arc::new(MockProvider {
            turns: Mutex::new(VecDeque::from(turns)),
            seen: Mutex::new(Vec::new()),
        });
        Agent::new(
            provider,
            vec![Arc::new(crate::tools::AskUserQuestionTool::new())],
            "system prompt",
            PathBuf::from("."),
        )
    }

    struct QuestionUi {
        answer: crate::tools::ask_user::AskUserAnswer,
        asks: usize,
        approvals: usize,
        /// Notified from inside `ask_user`, after the turn is waiting on it.
        cancel_on_ask: Option<Arc<tokio::sync::Notify>>,
    }

    #[async_trait]
    impl TurnUi for QuestionUi {
        async fn text_delta(&mut self, _text: &str) {}
        async fn think_delta(&mut self, _text: &str) {}
        async fn tool_start(&mut self, _id: &str, _name: &str, _arguments: &str) {}
        async fn tool_end(&mut self, _id: &str, _name: &str, _ok: bool, _result: &str) {}
        async fn approve(&mut self, _name: &str, _arguments: &str) -> bool {
            self.approvals += 1;
            false
        }
        async fn ask_user(
            &mut self,
            _questions: &[crate::tools::ask_user::UserQuestion],
        ) -> crate::tools::ask_user::AskUserAnswer {
            self.asks += 1;
            if let Some(cancel) = &self.cancel_on_ask {
                cancel.notify_waiters();
                std::future::pending().await
            }
            self.answer.clone()
        }
        async fn notice(&mut self, _message: &str) {}
    }

    #[tokio::test]
    async fn ask_user_returns_answers_without_approval_or_the_method() {
        let mut agent = agent_asking(vec![
            vec![tool_call_part("call_q", "AskUserQuestion", QUESTION_ARGS)],
            vec![text_part("using sqlite")],
        ]);
        let mut ui = QuestionUi {
            answer: crate::tools::ask_user::AskUserAnswer::Payload(serde_json::json!({
                "answers": {"Which database?": "SQLite"},
                "method": "number_key"
            })),
            asks: 0,
            approvals: 0,
            cancel_on_ask: None,
        };

        let outcome = agent.run_turn("pick one", &mut ui).await.unwrap();

        assert_eq!(outcome.steps, 2);
        assert!(!outcome.interrupted);
        assert_eq!(ui.asks, 1);
        assert_eq!(ui.approvals, 0);
        assert_eq!(
            agent.history()[2].text(),
            r#"{"answers":{"Which database?":"SQLite"}}"#
        );
    }

    #[tokio::test]
    async fn ask_user_dismissal_is_a_successful_tool_result() {
        let mut agent = agent_asking(vec![
            vec![tool_call_part("call_q", "AskUserQuestion", QUESTION_ARGS)],
            vec![text_part("ok")],
        ]);
        let mut ui = QuestionUi {
            answer: crate::tools::ask_user::AskUserAnswer::Payload(serde_json::Value::Null),
            asks: 0,
            approvals: 0,
            cancel_on_ask: None,
        };

        agent.run_turn("pick one", &mut ui).await.unwrap();

        let result = agent.history()[2].text();
        assert!(result.contains("dismissed"), "{result}");
        assert!(result.contains("answers"), "{result}");
        assert!(!result.starts_with("error:"), "{result}");
    }

    #[tokio::test]
    async fn ask_user_unsupported_client_is_an_error_the_model_sees() {
        let mut agent = agent_asking(vec![
            vec![tool_call_part("call_q", "AskUserQuestion", QUESTION_ARGS)],
            vec![text_part("asked in text")],
        ]);
        let mut ui = MockUi::default();

        agent.run_turn("pick one", &mut ui).await.unwrap();

        assert_eq!(ui.approvals_requested, 0);
        let result = agent.history()[2].text();
        assert!(result.starts_with("error: "), "{result}");
        assert!(result.contains("connected client"), "{result}");
        assert!(
            result.contains("does not support interactive questions"),
            "{result}"
        );
        assert!(result.contains("Do NOT call this tool again"), "{result}");
        assert!(
            result.contains("Ask the user directly in your text response instead"),
            "{result}"
        );
    }

    #[tokio::test]
    async fn ask_user_transport_failure_is_an_error() {
        let mut agent = agent_asking(vec![
            vec![tool_call_part("call_q", "AskUserQuestion", QUESTION_ARGS)],
            vec![text_part("ok")],
        ]);
        let mut ui = QuestionUi {
            answer: crate::tools::ask_user::AskUserAnswer::Failed(
                "JSON-RPC question error response".to_string(),
            ),
            asks: 0,
            approvals: 0,
            cancel_on_ask: None,
        };

        agent.run_turn("pick one", &mut ui).await.unwrap();

        let result = agent.history()[2].text();
        assert!(result.starts_with("error: "), "{result}");
        assert!(result.contains("Failed to ask the user"), "{result}");
        assert!(
            result.contains("JSON-RPC question error response"),
            "{result}"
        );
    }

    #[tokio::test]
    async fn ask_user_rejects_invalid_questions_without_asking() {
        let mut agent = agent_asking(vec![
            vec![tool_call_part(
                "call_q",
                "AskUserQuestion",
                r#"{"questions":[]}"#,
            )],
            vec![text_part("ok")],
        ]);
        let mut ui = QuestionUi {
            answer: crate::tools::ask_user::AskUserAnswer::Unsupported,
            asks: 0,
            approvals: 0,
            cancel_on_ask: None,
        };

        agent.run_turn("pick one", &mut ui).await.unwrap();

        assert_eq!(ui.asks, 0);
        assert!(agent.history()[2].text().starts_with("error: "));
    }

    #[tokio::test]
    async fn ask_user_cancel_interrupts_the_turn_and_rolls_back() {
        let mut agent = agent_asking(vec![vec![tool_call_part(
            "call_q",
            "AskUserQuestion",
            QUESTION_ARGS,
        )]]);
        let cancel = Arc::new(tokio::sync::Notify::new());
        agent.set_cancel_signal(Arc::clone(&cancel));
        let mut ui = QuestionUi {
            answer: crate::tools::ask_user::AskUserAnswer::Unsupported,
            asks: 0,
            approvals: 0,
            cancel_on_ask: Some(cancel),
        };

        let outcome = agent.run_turn("pick one", &mut ui).await.unwrap();

        assert!(outcome.interrupted);
        assert_eq!(ui.asks, 1);
        assert!(agent.history().is_empty());
    }

    struct ImageTool;

    #[async_trait]
    impl Tool for ImageTool {
        fn name(&self) -> &str {
            "ShowImage"
        }
        fn description(&self) -> &str {
            "Return one image part"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}})
        }
        fn requires_approval(&self) -> bool {
            false
        }
        async fn execute(
            &self,
            _arguments: &serde_json::Value,
            _cwd: &Path,
        ) -> Result<String, String> {
            Ok("see image".to_string())
        }
        async fn execute_rich(
            &self,
            _arguments: &serde_json::Value,
            _cwd: &Path,
        ) -> Result<crate::tools::ToolResult, String> {
            use lmcode_llm::message::{ContentPart, ImageUrl};
            Ok(crate::tools::ToolResult::parts(
                vec![
                    ContentPart::Text {
                        text: "<system>Read image file.</system>".to_string(),
                    },
                    ContentPart::ImageUrl {
                        image_url: ImageUrl {
                            url: "data:image/png;base64,aaaa".to_string(),
                            id: None,
                        },
                    },
                ],
                true,
            ))
        }
    }

    #[tokio::test]
    async fn tool_image_parts_stay_on_the_tool_result_message() {
        let provider = Arc::new(MockProvider {
            turns: Mutex::new(VecDeque::from(vec![
                vec![tool_call_part("call_img", "ShowImage", "{}")],
                vec![text_part("saw it")],
            ])),
            seen: Mutex::new(Vec::new()),
        });
        let mut agent = Agent::new(
            provider,
            vec![Arc::new(ImageTool)],
            "system prompt",
            PathBuf::from("."),
        );
        let mut ui = MockUi::default();
        agent.run_turn("look", &mut ui).await.unwrap();
        let result = &agent.history()[2];
        assert_eq!(result.role, Role::Tool);
        assert!(result.text().contains("<system>Read image file.</system>"));
        assert!(result.content.iter().any(|part| matches!(
            part,
            lmcode_llm::message::ContentPart::ImageUrl { image_url }
                if image_url.url == "data:image/png;base64,aaaa"
        )));
    }

    fn overflow_error() -> LlmError {
        LlmError::Api {
            status: 400,
            message: "Context length exceeded".to_string(),
            retry_after_ms: None,
        }
    }

    #[tokio::test]
    async fn context_overflow_compacts_once_instead_of_retrying_three_times() {
        let overflows = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let seen = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
        let overflows_call = Arc::clone(&overflows);
        let seen_call = Arc::clone(&seen);
        let provider = Arc::new(OverflowProvider {
            overflows: overflows_call,
            seen: seen_call,
        });
        let mut agent = Agent::new(
            provider,
            vec![Arc::new(EchoTool {
                requires_approval: false,
            })],
            "system prompt",
            PathBuf::from("."),
        );
        agent.history = vec![
            Message::user("old user one"),
            Message::assistant(
                vec![ContentPart::Text {
                    text: "old assistant one".to_string(),
                }],
                vec![],
            ),
        ];
        let mut ui = MockUi::default();
        let outcome = agent
            .run_turn("Retry after provider overflow", &mut ui)
            .await
            .unwrap();

        assert!(!outcome.interrupted);
        assert_eq!(overflows.load(std::sync::atomic::Ordering::SeqCst), 1);
        let seen = seen.lock().unwrap();
        assert!(
            seen.iter().any(|history| {
                history.iter().any(|text| text.contains("direct task"))
                    && history.iter().any(|text| text.contains("old user one"))
            }),
            "compaction call missing: {seen:?}"
        );
        assert!(
            seen.last().is_some_and(|history| {
                history
                    .iter()
                    .any(|text| text.contains("Overflow compacted summary."))
                    && history
                        .iter()
                        .any(|text| text.contains("Retry after provider overflow"))
            }),
            "recovery call missing: {seen:?}"
        );
        assert!(agent.history().iter().any(|message| {
            message
                .text()
                .contains("Recovered after overflow compaction.")
        }));
        agent.undo(10);
        assert_eq!(agent.history().len(), 1);
        assert!(
            agent.history()[0]
                .text()
                .contains("Overflow compacted summary.")
        );
        assert!(matches!(
            agent.history()[0].origin,
            Some(MessageOrigin::CompactionSummary)
        ));
    }

    struct OverflowProvider {
        overflows: Arc<std::sync::atomic::AtomicU32>,
        seen: Arc<Mutex<Vec<Vec<String>>>>,
    }

    #[async_trait]
    impl ChatProvider for OverflowProvider {
        fn name(&self) -> &str {
            "overflow"
        }
        fn model_name(&self) -> &str {
            "overflow-model"
        }
        async fn generate(
            &self,
            _system_prompt: &str,
            _tools: &[ToolDefinition],
            history: &[Message],
            _options: GenerateOptions,
        ) -> Result<StreamedMessage, LlmError> {
            let texts: Vec<String> = history.iter().map(|message| message.text()).collect();
            self.seen.lock().unwrap().push(texts.clone());
            let blob = texts.join("\n");
            let parts = if blob.contains("direct task") {
                vec![text_part("Overflow compacted summary.")]
            } else if blob.contains("Overflow compacted summary.") {
                vec![text_part("Recovered after overflow compaction.")]
            } else if blob.contains("Retry after provider overflow") {
                self.overflows
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                return Err(overflow_error());
            } else {
                return Err(LlmError::Api {
                    status: 400,
                    message: format!("unexpected history: {blob}"),
                    retry_after_ms: None,
                });
            };
            let stream: BoxStream<Result<StreamedMessagePart, LlmError>> =
                Box::pin(futures_util::stream::iter(parts.into_iter().map(Ok)));
            Ok(StreamedMessage::new(
                stream,
                Arc::new(Mutex::new(StreamSummary {
                    finish_reason: Some(FinishReason::Completed),
                    ..StreamSummary::default()
                })),
            ))
        }
    }

    #[tokio::test]
    async fn context_overflow_surfaces_when_there_is_nothing_to_compact() {
        let calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let calls_for_provider = Arc::clone(&calls);
        let provider = Arc::new(FailProvider {
            calls: calls_for_provider,
        });
        let mut agent = Agent::new(provider, Vec::new(), "system prompt", PathBuf::from("."));
        let mut ui = MockUi::default();
        let error = agent
            .run_turn("only one message", &mut ui)
            .await
            .unwrap_err();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        let CoreError::Llm(error) = error else {
            panic!("expected the overflow to surface");
        };
        assert!(is_context_overflow(&error));
        assert!(agent.history().is_empty());
    }

    #[tokio::test]
    async fn retries_a_transient_error_once_and_keeps_the_turn() {
        let calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let calls_for_provider = Arc::clone(&calls);
        let provider = Arc::new(FailThenText {
            calls: calls_for_provider,
        });
        let mut agent = Agent::new(provider, Vec::new(), "system prompt", PathBuf::from("."));
        let mut ui = MockUi::default();
        let outcome = agent.run_turn("please retry", &mut ui).await.unwrap();
        assert_eq!(outcome.steps, 1);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert!(
            agent
                .history()
                .iter()
                .any(|message| message.text() == "please retry")
        );
        assert!(
            agent
                .history()
                .iter()
                .any(|message| message.text() == "second try")
        );
    }

    struct FailProvider {
        calls: Arc<std::sync::atomic::AtomicU32>,
    }

    #[async_trait]
    impl ChatProvider for FailProvider {
        fn name(&self) -> &str {
            "fail"
        }
        fn model_name(&self) -> &str {
            "fail-model"
        }
        async fn generate(
            &self,
            _system_prompt: &str,
            _tools: &[ToolDefinition],
            _history: &[Message],
            _options: GenerateOptions,
        ) -> Result<StreamedMessage, LlmError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(overflow_error())
        }
    }

    struct FailThenText {
        calls: Arc<std::sync::atomic::AtomicU32>,
    }

    #[async_trait]
    impl ChatProvider for FailThenText {
        fn name(&self) -> &str {
            "fail-then"
        }
        fn model_name(&self) -> &str {
            "fail-then-model"
        }
        async fn generate(
            &self,
            _system_prompt: &str,
            _tools: &[ToolDefinition],
            _history: &[Message],
            _options: GenerateOptions,
        ) -> Result<StreamedMessage, LlmError> {
            let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                return Err(LlmError::Api {
                    status: 503,
                    message: "unavailable".to_string(),
                    retry_after_ms: Some(0),
                });
            }
            let stream: BoxStream<Result<StreamedMessagePart, LlmError>> = Box::pin(
                futures_util::stream::iter(vec![text_part("second try")].into_iter().map(Ok)),
            );
            Ok(StreamedMessage::new(
                stream,
                Arc::new(Mutex::new(StreamSummary {
                    finish_reason: Some(FinishReason::Completed),
                    ..StreamSummary::default()
                })),
            ))
        }
    }

    #[tokio::test]
    async fn steer_during_a_turn_reaches_the_next_model_request() {
        let provider = Arc::new(SteerProvider {
            slot: Mutex::new(None),
            seen: Mutex::new(Vec::new()),
        });
        let mut agent = Agent::new(
            provider.clone(),
            vec![Arc::new(EchoTool {
                requires_approval: false,
            })],
            "system prompt",
            PathBuf::from("."),
        );
        *provider.slot.lock().unwrap() = Some(agent.steer_slot());
        let mut ui = MockUi::default();
        agent.run_turn("look", &mut ui).await.unwrap();
        let seen = provider.seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(seen[1].iter().any(|text| text == "Also mention the steer."));
        assert!(
            agent
                .history()
                .iter()
                .any(|message| message.text() == "Also mention the steer.")
        );
    }

    struct SteerProvider {
        slot: Mutex<Option<Arc<SteerSlot>>>,
        seen: Mutex<Vec<Vec<String>>>,
    }

    #[async_trait]
    impl ChatProvider for SteerProvider {
        fn name(&self) -> &str {
            "steer"
        }
        fn model_name(&self) -> &str {
            "steer-model"
        }
        async fn generate(
            &self,
            _system_prompt: &str,
            _tools: &[ToolDefinition],
            history: &[Message],
            _options: GenerateOptions,
        ) -> Result<StreamedMessage, LlmError> {
            let texts: Vec<String> = history.iter().map(|message| message.text()).collect();
            let first = self.seen.lock().unwrap().is_empty();
            self.seen.lock().unwrap().push(texts);
            let reply = if first {
                if let Some(slot) = self.slot.lock().unwrap().clone() {
                    assert!(slot.submit("Also mention the steer."));
                }
                "Capturing."
            } else {
                "Approved, and I saw the steer."
            };
            let stream: BoxStream<Result<StreamedMessagePart, LlmError>> = Box::pin(
                futures_util::stream::iter(vec![text_part(reply)].into_iter().map(Ok)),
            );
            Ok(StreamedMessage::new(
                stream,
                Arc::new(Mutex::new(StreamSummary {
                    finish_reason: Some(FinishReason::Completed),
                    ..StreamSummary::default()
                })),
            ))
        }
    }

    #[tokio::test]
    async fn steer_while_idle_starts_a_turn_and_an_active_steer_does_not() {
        let mut agent = agent_with(
            vec![vec![text_part("done")]],
            EchoTool {
                requires_approval: false,
            },
            4,
        );
        let mut ui = MockUi::default();
        let started = agent.steer("hello", &mut ui).await.unwrap();
        assert!(started.is_some());
        assert!(
            agent
                .history()
                .iter()
                .any(|message| message.text() == "hello")
        );

        agent.steer.active.store(true, Ordering::SeqCst);
        let buffered = agent.steer("later", &mut ui).await.unwrap();
        assert!(buffered.is_none());
        assert!(
            !agent
                .history()
                .iter()
                .any(|message| message.text() == "later")
        );
        assert_eq!(agent.steer.pending.lock().unwrap()[0].text(), "later");
    }

    #[tokio::test]
    async fn queued_injection_is_skipped_by_undo() {
        let mut agent = agent_with(
            vec![vec![text_part("done")]],
            EchoTool {
                requires_approval: false,
            },
            4,
        );
        agent.queue_injection("remember this".to_string());
        let mut ui = MockUi::default();
        agent.run_turn("real prompt", &mut ui).await.unwrap();
        agent.undo(1);
        assert_eq!(agent.history().len(), 1);
        assert_eq!(agent.history()[0].text(), "remember this");
        assert!(matches!(
            agent.history()[0].origin,
            Some(MessageOrigin::Injection { .. })
        ));
    }

    #[test]
    fn undo_stops_at_a_compaction_summary_and_counts_user_slash_skills() {
        let mut agent = agent_with(
            vec![],
            EchoTool {
                requires_approval: false,
            },
            4,
        );
        agent.history = vec![
            user_prompt("ancient"),
            Message::assistant(vec![text_content("old")], vec![])
                .with_origin(MessageOrigin::CompactionSummary),
            user_prompt("turn one"),
            Message::assistant(vec![text_content("answer one")], vec![]),
            injection_message("injected"),
            Message::user("slash skill").with_origin(MessageOrigin::SkillActivation {
                trigger: "user-slash".to_string(),
            }),
            Message::assistant(vec![text_content("answer slash")], vec![]),
            Message::user("model skill").with_origin(MessageOrigin::SkillActivation {
                trigger: "model".to_string(),
            }),
            user_prompt("turn latest"),
            Message::assistant(vec![text_content("answer latest")], vec![]),
        ];

        agent.undo(0);
        assert_eq!(agent.history().len(), 10);

        agent.undo(1);
        assert_eq!(agent.history().last().unwrap().text(), "model skill");

        agent.undo(1);
        assert_eq!(agent.history().last().unwrap().text(), "injected");
        assert!(
            agent
                .history()
                .iter()
                .any(|message| message.text() == "turn one")
        );

        agent.undo(1);
        assert_eq!(
            agent
                .history()
                .iter()
                .map(|message| message.text())
                .collect::<Vec<_>>(),
            vec!["ancient", "old", "injected"]
        );
        assert!(matches!(
            agent.history()[1].origin,
            Some(MessageOrigin::CompactionSummary)
        ));

        agent.undo(5);
        assert_eq!(
            agent
                .history()
                .iter()
                .map(|message| message.text())
                .collect::<Vec<_>>(),
            vec!["ancient", "old", "injected"]
        );
    }

    fn text_content(text: &str) -> ContentPart {
        ContentPart::Text {
            text: text.to_string(),
        }
    }

    #[tokio::test]
    async fn a_turn_injects_the_computer_use_contract_preferences_and_pending_tasks() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            Arc::new(lmcode_memory::MemoStore::open(&dir.path().join("memos.sqlite")).unwrap());
        let preference = lmcode_memory::MemoryMemo::new(
            "所有会话",
            "回复用中文",
            "已记录为长期偏好",
            "session-1",
            "",
            MemoKind::Preference,
            vec!["偏好".to_string(), "沟通".to_string()],
        );
        let pending = lmcode_memory::MemoryMemo::new(
            "修复 flaky test",
            "已定位到文件锁",
            "未完成",
            "session-1",
            "",
            MemoKind::Pending,
            Vec::new(),
        );
        store.append(&preference).unwrap();
        store.append(&pending).unwrap();

        let mut agent = agent_with(
            vec![vec![text_part("done")], vec![text_part("still done")]],
            EchoTool {
                requires_approval: false,
            },
            4,
        );
        agent.attach_memo_store(Arc::clone(&store));
        agent.set_computer_use_active(true);
        let mut ui = MockUi::default();
        agent.run_turn("look at the window", &mut ui).await.unwrap();

        let texts: Vec<String> = agent.history().iter().map(Message::text).collect();
        let contract = texts
            .iter()
            .filter(|text| text.contains("get_window_state"))
            .count();
        assert_eq!(contract, 1, "{texts:?}");
        assert!(texts.iter().any(|text| text.contains("not withdrawn")));
        assert!(
            texts
                .iter()
                .any(|text| text.contains("回复用中文") && text.contains("MemoryWrite"))
        );
        assert!(
            texts
                .iter()
                .any(|text| text.contains("修复 flaky test") && text.contains("销账"))
        );

        agent.run_turn("again", &mut ui).await.unwrap();
        let texts: Vec<String> = agent.history().iter().map(Message::text).collect();
        // A new user message restates the operating contract. The preference
        // list and the pending briefing stay as they were.
        assert_eq!(
            texts
                .iter()
                .filter(|text| text.contains("get_window_state"))
                .count(),
            2,
            "{texts:?}"
        );
        assert_eq!(texts.iter().filter(|text| text.contains("销账")).count(), 1);
        assert_eq!(
            texts
                .iter()
                .filter(|text| text.contains("MemoryWrite"))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn retries_pre_output_mid_stream_error_without_duplicating_text() {
        struct StreamFailOnceProvider {
            calls: Arc<std::sync::atomic::AtomicU32>,
        }

        #[async_trait]
        impl ChatProvider for StreamFailOnceProvider {
            fn name(&self) -> &str {
                "stream-fail-once"
            }
            fn model_name(&self) -> &str {
                "stream-fail-model"
            }
            async fn generate(
                &self,
                _system_prompt: &str,
                _tools: &[ToolDefinition],
                _history: &[Message],
                _options: GenerateOptions,
            ) -> Result<StreamedMessage, LlmError> {
                let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let stream: BoxStream<Result<StreamedMessagePart, LlmError>> = if n == 0 {
                    Box::pin(futures_util::stream::iter(vec![Err(LlmError::Api {
                        status: 529,
                        message: "overloaded_error".to_string(),
                        retry_after_ms: Some(0),
                    })]))
                } else {
                    Box::pin(futures_util::stream::iter(vec![Ok(text_part("recovered"))]))
                };
                Ok(StreamedMessage::new(
                    stream,
                    Arc::new(Mutex::new(StreamSummary {
                        finish_reason: Some(FinishReason::Completed),
                        ..StreamSummary::default()
                    })),
                ))
            }
        }

        let calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let mut agent = Agent::new(
            Arc::new(StreamFailOnceProvider {
                calls: Arc::clone(&calls),
            }),
            Vec::new(),
            "system",
            PathBuf::from("."),
        );
        let mut ui = MockUi::default();
        let outcome = agent.run_turn("hello", &mut ui).await.unwrap();
        assert!(!outcome.interrupted);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(ui.text, "recovered");
    }

    #[tokio::test]
    async fn reset_session_runtime_clears_injectors_and_approvals_on_session_switch() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            Arc::new(lmcode_memory::MemoStore::open(&dir.path().join("memos.sqlite")).unwrap());
        let pref = lmcode_memory::MemoryMemo::new(
            "所有会话",
            "偏好中文",
            "已记录",
            "s1",
            "",
            MemoKind::Preference,
            vec![],
        );
        store.append(&pref).unwrap();

        let sessions = crate::session::SessionStore::with_root(dir.path().join("sessions"));
        let session_a = sessions.create(dir.path(), "mock").unwrap();
        let session_b = sessions.create(dir.path(), "mock").unwrap();

        let mut agent = agent_with(
            vec![vec![text_part("one")], vec![text_part("two")]],
            EchoTool {
                requires_approval: true,
            },
            4,
        );
        agent.attach_memo_store(Arc::clone(&store));
        agent.attach_session(session_a);
        agent.approvals.record("Echo", "{}");
        let mut ui = MockUi::default();
        agent.run_turn("first", &mut ui).await.unwrap();
        assert!(
            agent
                .history()
                .iter()
                .any(|m| m.text().contains("偏好中文"))
        );

        // Switching to a fresh session must wipe session approvals and re-inject
        // preferences cleanly on the new session's first turn.
        agent.attach_session(session_b);
        assert!(!agent.approvals.is_approved("Echo", "{}"));
        agent.run_turn("second", &mut ui).await.unwrap();
        assert!(
            agent
                .history()
                .iter()
                .any(|m| m.text().contains("偏好中文"))
        );
    }

    #[tokio::test]
    async fn non_vision_model_degrades_inline_images_to_saved_attachments() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = crate::session::SessionStore::with_root(dir.path().join("sessions"));
        let session = sessions.create(dir.path(), "mock").unwrap();
        let session_dir = session.directory().to_path_buf();

        let provider = Arc::new(MockProvider {
            turns: Mutex::new(VecDeque::from(vec![vec![text_part("noted")]])),
            seen: Mutex::new(Vec::new()),
        });
        let mut agent = Agent::new(
            Arc::clone(&provider) as Arc<dyn ChatProvider>,
            Vec::new(),
            "system",
            dir.path().to_path_buf(),
        );
        agent.attach_session(session);
        agent.set_image_in(false);

        let data_url = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=".to_string();
        let mut ui = MockUi::default();
        agent
            .run_turn_with_images("look at this", &[data_url], &mut ui)
            .await
            .unwrap();

        let seen = provider.seen.lock().unwrap();
        let user_msg = seen[0].iter().find(|m| m.role == Role::User).unwrap();
        assert!(
            !user_msg
                .content
                .iter()
                .any(|p| matches!(p, ContentPart::ImageUrl { .. })),
            "non-vision model must not receive inline image_url parts"
        );
        assert!(user_msg.text().contains("<system>"), "{}", user_msg.text());
        assert!(
            session_dir.join("attachments").exists(),
            "degraded image should be persisted under session attachments dir"
        );
    }

    #[tokio::test]
    async fn first_token_timeout_retries_and_notifies_step_retrying() {
        struct SlowThenFastProvider {
            calls: Arc<std::sync::atomic::AtomicU32>,
        }

        #[async_trait]
        impl ChatProvider for SlowThenFastProvider {
            fn name(&self) -> &str {
                "slow-then-fast"
            }
            fn model_name(&self) -> &str {
                "slow-model"
            }
            async fn generate(
                &self,
                _system_prompt: &str,
                _tools: &[ToolDefinition],
                _history: &[Message],
                _options: GenerateOptions,
            ) -> Result<StreamedMessage, LlmError> {
                let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let stream: BoxStream<Result<StreamedMessagePart, LlmError>> = if n == 0 {
                    Box::pin(futures_util::stream::once(async {
                        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                        Ok(text_part("too late"))
                    }))
                } else {
                    Box::pin(futures_util::stream::iter(vec![Ok(text_part("fast"))]))
                };
                Ok(StreamedMessage::new(
                    stream,
                    Arc::new(Mutex::new(StreamSummary {
                        finish_reason: Some(FinishReason::Completed),
                        ..StreamSummary::default()
                    })),
                ))
            }
        }

        let calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let mut agent = Agent::new(
            Arc::new(SlowThenFastProvider {
                calls: Arc::clone(&calls),
            }),
            Vec::new(),
            "system",
            PathBuf::from("."),
        );
        agent.set_stream_timeouts(Some(40), None);
        agent.set_max_retries(2);

        let mut ui = MockUi::default();
        let outcome = agent.run_turn("ping", &mut ui).await.unwrap();

        assert!(!outcome.interrupted);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(ui.text, "fast");
        assert_eq!(ui.retries.len(), 1);
        assert_eq!(ui.retries[0].0, 2);
        assert_eq!(ui.retries[0].1, 2);
    }

    #[test]
    fn apply_permission_and_loop_control_configs_reset_when_cleared() {
        let provider = Arc::new(MockProvider {
            turns: Mutex::new(VecDeque::new()),
            seen: Mutex::new(Vec::new()),
        });
        let mut agent = Agent::new(provider, Vec::new(), "initial prompt", PathBuf::from("."));

        let populated = crate::config::RawConfig {
            default_permission_mode: Some(crate::config::PermissionMode::Auto),
            permission: Some(crate::config::PermissionConfig {
                rules: vec![crate::config::StoredPermissionRule {
                    decision: crate::config::RuleDecision::Deny,
                    scope: crate::config::RuleScope::User,
                    pattern: "Bash(rm *)".to_string(),
                    reason: None,
                }],
            }),
            loop_control: Some(crate::config::LoopControlConfig {
                max_steps_per_turn: Some(12),
                max_retries_per_step: Some(9),
                stream_first_token_timeout_ms: Some(5_000),
                stream_idle_timeout_ms: Some(8_000),
                ..Default::default()
            }),
            ..Default::default()
        };
        agent.apply_permission_config(&populated);
        agent.apply_loop_control_config(&populated);
        assert_eq!(agent.permission.read().unwrap().rules.len(), 1);
        assert_eq!(agent.max_steps, 12);
        assert_eq!(agent.max_retries, 9);

        let cleared = crate::config::RawConfig::default();
        agent.apply_permission_config(&cleared);
        agent.apply_loop_control_config(&cleared);
        assert!(
            agent.permission.read().unwrap().rules.is_empty(),
            "removing [permission] must clear stale rules"
        );
        assert_eq!(agent.max_steps, DEFAULT_MAX_STEPS);
        assert_eq!(agent.max_retries, DEFAULT_MAX_RETRY_ATTEMPTS);

        agent.set_system_prompt("updated prompt");
        assert_eq!(agent.system_prompt, "updated prompt");
    }

    #[tokio::test]
    async fn deepseek_anti_overthinking_activates_only_for_deepseek_and_unwraps_swappable_provider()
    {
        struct NamedProvider {
            model: String,
            turns: Mutex<VecDeque<Vec<StreamedMessagePart>>>,
            seen_prompts: Mutex<Vec<String>>,
            seen_histories: Mutex<Vec<Vec<Message>>>,
        }
        #[async_trait::async_trait]
        impl ChatProvider for NamedProvider {
            fn name(&self) -> &str {
                "named"
            }
            fn model_name(&self) -> &str {
                &self.model
            }
            async fn generate(
                &self,
                system_prompt: &str,
                _tools: &[ToolDefinition],
                history: &[Message],
                _options: GenerateOptions,
            ) -> Result<StreamedMessage, LlmError> {
                self.seen_prompts
                    .lock()
                    .unwrap()
                    .push(system_prompt.to_string());
                self.seen_histories.lock().unwrap().push(history.to_vec());
                let parts = self.turns.lock().unwrap().pop_front().unwrap_or_default();
                let stream = futures_util::stream::iter(parts.into_iter().map(Ok));
                Ok(StreamedMessage::new(
                    Box::pin(stream),
                    Arc::new(Mutex::new(StreamSummary::default())),
                ))
            }
        }

        // 1. DeepSeek-V4.1-Flash wrapped inside SwappableProvider (Desktop pattern):
        //    - Static `<deepseek-reasoning-discipline>` + Flash bullet injected BEFORE `<rsi-harness>`.
        //    - Overthinking intermediate tool step (>1800 chars) triggers `[DeepSeek Thinking Guard]` on step 2.
        let ds_provider = Arc::new(NamedProvider {
            model: "DEEPSEEK-V4.1-FLASH-1214".to_string(),
            turns: Mutex::new(VecDeque::from([
                vec![
                    StreamedMessagePart::Content(ContentPart::Think {
                        think: "推".repeat(2_000),
                        encrypted: None,
                        redacted: false,
                        provider: Some("openai".to_string()),
                    }),
                    StreamedMessagePart::ToolCall(ToolCall::new(
                        "call_1",
                        "echo",
                        Some("{\"x\":1}".to_string()),
                    )),
                ],
                vec![StreamedMessagePart::Content(ContentPart::Text {
                    text: "done".to_string(),
                })],
            ])),
            seen_prompts: Mutex::new(Vec::new()),
            seen_histories: Mutex::new(Vec::new()),
        });
        let (swappable, slot) =
            SwappableProvider::new(Arc::clone(&ds_provider) as Arc<dyn ChatProvider>);
        let mut agent = Agent::new(
            Arc::new(swappable),
            vec![Arc::new(EchoTool {
                requires_approval: false,
            })],
            "Base prompt\n\n<rsi-harness version=\"1\">\nRSI\n</rsi-harness>",
            PathBuf::from("."),
        );
        agent.attach_provider_slot(slot);
        let mut ui = MockUi::default();
        agent.run_turn("check", &mut ui).await.unwrap();

        {
            let prompts = ds_provider.seen_prompts.lock().unwrap();
            assert_eq!(prompts.len(), 2);
            assert!(prompts[0].contains("<deepseek-reasoning-discipline>"));
            assert!(prompts[0].contains("Flash fast-execution budget"));
            let ds_pos = prompts[0].find("<deepseek-reasoning-discipline>").unwrap();
            let rsi_pos = prompts[0].find("<rsi-harness").unwrap();
            assert!(
                ds_pos < rsi_pos,
                "DeepSeek discipline must stay ahead of <rsi-harness>"
            );

            let histories = ds_provider.seen_histories.lock().unwrap();
            assert_eq!(histories.len(), 2);
            assert!(
                !histories[0]
                    .iter()
                    .any(|m| m.text().contains("[DeepSeek Thinking Guard]"))
            );
            assert!(
                histories[1]
                    .iter()
                    .any(|m| m.text().contains("[DeepSeek Thinking Guard]")),
                "overthinking step 1 must inject runtime thinking guard on step 2"
            );
        }

        // 2. Non-DeepSeek model (`claude-sonnet-4-5`): ZERO prompt modification & ZERO guard even on huge think.
        let claude_provider = Arc::new(NamedProvider {
            model: "claude-sonnet-4-5".to_string(),
            turns: Mutex::new(VecDeque::from([
                vec![
                    StreamedMessagePart::Content(ContentPart::Think {
                        think: "T".repeat(4_000),
                        encrypted: None,
                        redacted: false,
                        provider: Some("anthropic".to_string()),
                    }),
                    StreamedMessagePart::ToolCall(ToolCall::new(
                        "call_2",
                        "echo",
                        Some("{\"x\":2}".to_string()),
                    )),
                ],
                vec![StreamedMessagePart::Content(ContentPart::Text {
                    text: "ok".to_string(),
                })],
            ])),
            seen_prompts: Mutex::new(Vec::new()),
            seen_histories: Mutex::new(Vec::new()),
        });
        agent.set_provider(Arc::clone(&claude_provider) as Arc<dyn ChatProvider>);
        agent.run_turn("check claude", &mut ui).await.unwrap();

        let claude_prompts = claude_provider.seen_prompts.lock().unwrap();
        assert_eq!(
            claude_prompts[0], "Base prompt\n\n<rsi-harness version=\"1\">\nRSI\n</rsi-harness>",
            "non-DeepSeek models must receive the exact untouched system prompt"
        );
        let claude_histories = claude_provider.seen_histories.lock().unwrap();
        assert!(
            !claude_histories[1]
                .iter()
                .any(|m| m.text().contains("[DeepSeek Thinking Guard]")),
            "non-DeepSeek models must never receive DeepSeek thinking guard"
        );
    }

    #[tokio::test]
    async fn swappable_provider_unwraps_without_slot_and_utility_calls_clamp_thinking() {
        struct RecordingProvider {
            model: String,
            seen_prompts: Mutex<Vec<String>>,
            seen_efforts: Mutex<Vec<Option<String>>>,
        }
        #[async_trait::async_trait]
        impl ChatProvider for RecordingProvider {
            fn name(&self) -> &str {
                "rec"
            }
            fn model_name(&self) -> &str {
                &self.model
            }
            async fn generate(
                &self,
                system_prompt: &str,
                _tools: &[ToolDefinition],
                _history: &[Message],
                options: GenerateOptions,
            ) -> Result<StreamedMessage, LlmError> {
                self.seen_prompts
                    .lock()
                    .unwrap()
                    .push(system_prompt.to_string());
                self.seen_efforts
                    .lock()
                    .unwrap()
                    .push(options.thinking_effort);
                let stream = futures_util::stream::iter([Ok(StreamedMessagePart::Content(
                    ContentPart::Text {
                        text: "summary text".to_string(),
                    },
                ))]);
                Ok(StreamedMessage::new(
                    Box::pin(stream),
                    Arc::new(Mutex::new(StreamSummary::default())),
                ))
            }
        }

        // Subagent pattern: `Agent::new(Arc::new(swappable), ...)` WITHOUT `attach_provider_slot`.
        let ds_inner = Arc::new(RecordingProvider {
            model: "deepseek-v4.1-flash".to_string(),
            seen_prompts: Mutex::new(Vec::new()),
            seen_efforts: Mutex::new(Vec::new()),
        });
        let (swappable, _slot) =
            SwappableProvider::new(Arc::clone(&ds_inner) as Arc<dyn ChatProvider>);
        let mut ds_agent = Agent::new(
            Arc::new(swappable),
            vec![],
            "Subagent base prompt",
            PathBuf::from("."),
        );
        ds_agent.set_thinking_level(Some("max".to_string()));
        let mut ui = MockUi::default();
        ds_agent.run_turn("hello", &mut ui).await.unwrap();
        let _ = ds_agent.collect_text("sys", "summarize").await.unwrap();

        assert!(
            ds_inner.seen_prompts.lock().unwrap()[0].contains("<deepseek-reasoning-discipline>"),
            "SwappableProvider must unwrap wire model name even without provider_slot (subagents)"
        );
        assert_eq!(
            *ds_inner.seen_efforts.lock().unwrap(),
            vec![Some("max".to_string()), Some("low".to_string())],
            "utility collect_text on DeepSeek Flash must use low effort instead of session max"
        );

        let claude_inner = Arc::new(RecordingProvider {
            model: "claude-sonnet-4-6".to_string(),
            seen_prompts: Mutex::new(Vec::new()),
            seen_efforts: Mutex::new(Vec::new()),
        });
        let mut claude_agent = Agent::new(
            Arc::clone(&claude_inner) as Arc<dyn ChatProvider>,
            vec![],
            "Base",
            PathBuf::from("."),
        );
        claude_agent.set_thinking_level(Some("max".to_string()));
        let _ = claude_agent.collect_text("sys", "summarize").await.unwrap();
        assert_eq!(
            *claude_inner.seen_efforts.lock().unwrap(),
            vec![Some("off".to_string())],
            "utility collect_text on non-DeepSeek Flash models must disable thinking"
        );
    }

    #[tokio::test]
    async fn unavailable_state_gated_tool_cannot_be_executed() {
        struct GatedTool;
        #[async_trait]
        impl Tool for GatedTool {
            fn name(&self) -> &str {
                "GatedRead"
            }
            fn description(&self) -> &str {
                "gated"
            }
            fn parameters_schema(&self) -> serde_json::Value {
                serde_json::json!({"type": "object"})
            }
            fn read_only(&self) -> bool {
                true
            }
            fn concurrent_safe(&self) -> bool {
                true
            }
            fn is_available(&self) -> bool {
                false
            }
            async fn execute(
                &self,
                _args: &serde_json::Value,
                _cwd: &Path,
            ) -> Result<String, String> {
                panic!("unavailable tool must never execute");
            }
        }

        let provider = Arc::new(MockProvider {
            turns: Mutex::new(VecDeque::from([
                vec![
                    tool_call_part("c1", "GatedRead", "{}"),
                    tool_call_part("c2", "GatedRead", "{}"),
                ],
                vec![text_part("handled")],
            ])),
            seen: Mutex::new(Vec::new()),
        });
        let mut agent = Agent::new(
            provider,
            vec![Arc::new(GatedTool)],
            "sys",
            PathBuf::from("."),
        );
        let mut ui = MockUi::default();
        agent.run_turn("go", &mut ui).await.unwrap();
        let tool_outputs: Vec<String> = agent
            .history()
            .iter()
            .filter(|m| m.role == Role::Tool)
            .map(|m| m.text())
            .collect();
        assert_eq!(tool_outputs.len(), 2);
        assert!(
            tool_outputs
                .iter()
                .all(|t| t.contains("not currently available")),
            "expected unavailable error, got {tool_outputs:?}"
        );
    }

    #[tokio::test]
    async fn multi_step_disconnect_preserves_completed_tools_and_resumes_from_checkpoint() {
        struct EchoReadTool;
        #[async_trait]
        impl Tool for EchoReadTool {
            fn name(&self) -> &str {
                "InspectFile"
            }
            fn description(&self) -> &str {
                "inspect"
            }
            fn parameters_schema(&self) -> serde_json::Value {
                serde_json::json!({"type": "object"})
            }
            fn requires_approval(&self) -> bool {
                false
            }
            fn read_only(&self) -> bool {
                true
            }
            async fn execute(
                &self,
                _args: &serde_json::Value,
                _cwd: &Path,
            ) -> Result<String, String> {
                Ok("FILE_CONTENT_OK".to_string())
            }
        }

        enum ScriptedStep {
            Parts(Vec<StreamedMessagePart>),
            FailTransport(&'static str),
        }

        struct DisconnectProvider {
            steps: Mutex<VecDeque<ScriptedStep>>,
            seen_histories: Mutex<Vec<Vec<Message>>>,
        }

        #[async_trait]
        impl ChatProvider for DisconnectProvider {
            fn name(&self) -> &str {
                "disconnect-mock"
            }
            fn model_name(&self) -> &str {
                "deepseek-v4.1-flash"
            }
            async fn generate(
                &self,
                _system_prompt: &str,
                _tools: &[ToolDefinition],
                history: &[Message],
                _options: GenerateOptions,
            ) -> Result<StreamedMessage, LlmError> {
                self.seen_histories.lock().unwrap().push(history.to_vec());
                let next = self
                    .steps
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("scripted step");
                match next {
                    ScriptedStep::Parts(parts) => Ok(StreamedMessage::new(
                        Box::pin(futures_util::stream::iter(parts.into_iter().map(Ok))),
                        Arc::new(Mutex::new(StreamSummary::default())),
                    )),
                    ScriptedStep::FailTransport(msg) => Err(LlmError::Stream(msg.to_string())),
                }
            }
        }

        let provider = Arc::new(DisconnectProvider {
            steps: Mutex::new(VecDeque::from([
                // Step 1: tool call succeeds.
                ScriptedStep::Parts(vec![
                    StreamedMessagePart::Content(ContentPart::Think {
                        think: "First inspect the file.".to_string(),
                        encrypted: None,
                        redacted: false,
                        provider: None,
                    }),
                    tool_call_part("c1", "InspectFile", "{}"),
                ]),
                // Step 2: network disconnects permanently (max_retries = 1).
                ScriptedStep::FailTransport("connection reset by peer"),
                // Resume attempt 1: still offline -> must roll back ONLY resume injection.
                ScriptedStep::FailTransport("still offline"),
                // Resume attempt 2: network back -> finishes cleanly using preserved Step 1!
                ScriptedStep::Parts(vec![text_part("Resumed and completed!")]),
            ])),
            seen_histories: Mutex::new(Vec::new()),
        });

        let mut agent = Agent::new(
            Arc::clone(&provider) as Arc<dyn ChatProvider>,
            vec![Arc::new(EchoReadTool)],
            "sys",
            PathBuf::from("."),
        );
        agent.set_max_retries(1);

        let mut ui = MockUi::default();
        let err = agent.run_turn("long refactor task", &mut ui).await;
        assert!(err.is_err(), "step 2 network disconnect must surface error");
        assert!(
            agent.last_turn_preserved_progress(),
            "completed step 1 must be preserved instead of rolled back"
        );
        assert_eq!(agent.last_turn_steps(), 1);
        assert!(has_resumable_interrupted_progress(agent.history()));
        // History must still contain User + Assistant(tool_call) + Tool(FILE_CONTENT_OK).
        assert_eq!(agent.history().len(), 3);
        assert_eq!(agent.history()[2].text(), "FILE_CONTENT_OK");

        // Offline resume attempt fails with zero new progress: must roll back ONLY
        // the resume injection so Step 1 remains untouched and no duplicates accumulate.
        let offline_err = agent.resume_interrupted_turn(&mut ui).await;
        assert!(offline_err.is_err());
        assert!(!agent.last_turn_preserved_progress());
        assert!(has_resumable_interrupted_progress(agent.history()));
        assert_eq!(
            agent.history().len(),
            3,
            "failed zero-progress resume must not wipe earlier steps or leave duplicate injections"
        );

        // Online resume succeeds directly from Step 1's tool output!
        let done = agent.resume_interrupted_turn(&mut ui).await.unwrap();
        assert!(!done.interrupted);
        assert_eq!(done.steps, 1);
        assert!(!has_resumable_interrupted_progress(agent.history()));
        assert!(ui.text.contains("Resumed and completed!"));

        let histories = provider.seen_histories.lock().unwrap();
        let resume_history = histories.last().unwrap();
        assert!(
            resume_history.iter().any(|m| m.text() == "FILE_CONTENT_OK"),
            "resumed call must carry preserved tool result from Step 1"
        );
        assert!(
            resume_history
                .iter()
                .any(|m| m.text().contains("[断点续跑]")),
            "resumed call must include checkpoint resume injection"
        );

        // Explicit `undo(1)` must cleanly remove the entire resumed turn including
        // its `resume_interrupted` injection so no orphan injection remains.
        agent.undo(1);
        assert!(
            agent.history().is_empty(),
            "undo(1) must remove both original prompt and resume_interrupted injection: {:?}",
            agent.history()
        );
    }

    #[tokio::test]
    async fn mid_thinking_disconnect_salvages_best_attempt_and_passes_previous_thinking_on_resume()
    {
        struct StreamDropProvider {
            call_count: std::sync::atomic::AtomicUsize,
            seen_histories: Mutex<Vec<Vec<Message>>>,
        }

        #[async_trait]
        impl ChatProvider for StreamDropProvider {
            fn name(&self) -> &str {
                "stream-drop"
            }
            fn model_name(&self) -> &str {
                "claude-sonnet-4-6"
            }
            async fn generate(
                &self,
                _system_prompt: &str,
                _tools: &[ToolDefinition],
                history: &[Message],
                _options: GenerateOptions,
            ) -> Result<StreamedMessage, LlmError> {
                self.seen_histories.lock().unwrap().push(history.to_vec());
                let idx = self
                    .call_count
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let items: Vec<Result<StreamedMessagePart, LlmError>> = match idx {
                    // Attempt 1: streams deep thinking then hits retryable 529 stream drop.
                    0 => vec![
                        Ok(StreamedMessagePart::Content(ContentPart::Think {
                            think: "KEY_INSIGHT: fix lock ordering in runtime.rs".to_string(),
                            encrypted: None,
                            redacted: false,
                            provider: Some("anthropic".to_string()),
                        })),
                        Err(LlmError::Api {
                            status: 529,
                            message: "overloaded".to_string(),
                            retry_after_ms: Some(1),
                        }),
                    ],
                    // Attempt 2 (auto-retry): fails immediately with 0 chars -> exhausted!
                    1 => vec![Err(LlmError::Api {
                        status: 529,
                        message: "still overloaded".to_string(),
                        retry_after_ms: Some(1),
                    })],
                    // Resume turn: completes cleanly!
                    _ => vec![Ok(text_part("Final answer using saved thinking"))],
                };
                Ok(StreamedMessage::new(
                    Box::pin(futures_util::stream::iter(items)),
                    Arc::new(Mutex::new(StreamSummary::default())),
                ))
            }
        }

        let provider = Arc::new(StreamDropProvider {
            call_count: std::sync::atomic::AtomicUsize::new(0),
            seen_histories: Mutex::new(Vec::new()),
        });
        let mut agent = Agent::new(
            Arc::clone(&provider) as Arc<dyn ChatProvider>,
            vec![],
            "sys",
            PathBuf::from("."),
        );
        agent.set_max_retries(2);

        let mut ui = MockUi::default();
        let err = agent.run_turn("deep architecture analysis", &mut ui).await;
        assert!(err.is_err());
        assert!(agent.last_turn_preserved_progress());
        assert!(has_resumable_interrupted_progress(agent.history()));
        // Salvaged assistant message must preserve thinking, carry non-empty fallback
        // text for strict providers, and be marked `partial: Some(true)`.
        let saved = agent.history().last().unwrap();
        assert_eq!(saved.role, Role::Assistant);
        assert_eq!(saved.partial, Some(true));
        assert_eq!(saved.text(), INTERRUPTED_THINKING_FALLBACK);
        assert!(
            saved.content.iter().any(|p| matches!(
                p,
                ContentPart::Think { think, .. } if think.contains("KEY_INSIGHT")
            )),
            "salvaged assistant message must keep Attempt 1's thinking: {:?}",
            saved.content
        );
        // Attempt 1's thinking was also replayed to UI after Attempt 2 failed empty.
        assert!(ui.think.contains("KEY_INSIGHT"));

        // Resume injects `<previous_thinking>` so even Anthropic/DeepSeek/OpenAI
        // see the unsigned interrupted thinking!
        let done = agent.resume_interrupted_turn(&mut ui).await.unwrap();
        assert!(!done.interrupted);
        let histories = provider.seen_histories.lock().unwrap();
        let resume_hist = histories.last().unwrap();
        assert!(
            resume_hist.iter().any(|m| {
                m.text().contains("<previous_thinking>")
                    && m.text()
                        .contains("KEY_INSIGHT: fix lock ordering in runtime.rs")
            }),
            "resume injection must embed salvaged thinking for cross-provider continuity"
        );
    }
}
