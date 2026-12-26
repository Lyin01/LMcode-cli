//! Multi-session concurrent Rust Agent runtime for the native GPU desktop.
//!
//! Runs `lmcode-core`'s `Agent` directly in-process on Tokio — zero Electron,
//! zero Node.js, zero IPC JSON-RPC shim overhead — and keeps an active pool of
//! independent `LiveSession` slots so multiple sessions can stream LLM output,
//! execute tools, and run background tasks **concurrently in parallel** (Claude
//! Desktop pattern) without ever cancelling each other when switching views.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use lmcode_core::agent::{Agent, SwappableProvider, TurnUi};
use lmcode_core::background::{BackgroundTaskInfo, BackgroundTaskManager};
use lmcode_core::config::{FileSandboxMode, PermissionMode, RawConfig, load_config, resolve_model};
use lmcode_core::cron::{CronStore, CronTask, render_cron_fire_xml};
use lmcode_core::goal::{GoalMode, GoalSnapshot, GoalStatus};
use lmcode_core::lsp::LspRegistry;
use lmcode_core::mcp_manager::{McpManager, McpServerStatus};
use lmcode_core::plan::PlanMode;
use lmcode_core::session::{DesktopWorktree, SessionState, SessionStore};
use lmcode_core::skill::{SkillDefinition, discover_skills, render_skill_prompt};
use lmcode_core::subagent::{SubagentLog, SubagentRun, SubagentRunner};
use lmcode_core::tools::ask_user::{AskUserAnswer, UserQuestion};
use lmcode_core::tools::collaboration::{AgentTool, WolfPackTool};
use lmcode_core::tools::cron::{CronCreateTool, CronDeleteTool, CronHandle, CronListTool};
use lmcode_core::tools::goal::{
    CreateGoalTool, GetGoalTool, GoalHandle, SetGoalBudgetTool, UpdateGoalTool, WriteGoalNoteTool,
};
use lmcode_core::tools::lsp::LspTool;
use lmcode_core::tools::planning::{EnterPlanModeTool, ExitPlanModeTool, PlanHandle};
use lmcode_core::tools::task_output::TaskOutputTool;
use lmcode_core::tools::web::FetchUrlTool;
use lmcode_core::tools::{
    AskUserQuestionTool, BashTool, EditTool, GlobTool, GrepTool, MemoryConsolidateApplyTool,
    MemoryConsolidatePlanTool, MemoryEditTool, MemoryLookupTool, MemoryWriteTool, MultiEditTool,
    ReadGroupTool, ReadMediaFileTool, ReadTool, SkillTool, TaskListTool, TaskStopTool, TodoList,
    TodoListTool, Tool, WriteTool,
};
use lmcode_llm::message::{ContentPart, Message, MessageOrigin, Role};
use lmcode_llm::providers::create_provider;
use lmcode_memory::{MemoStore, MemoryMemo, rank_memos};
use tokio::sync::{Mutex, Notify, broadcast, mpsc, oneshot};

use crate::services::legacy_sessions::{
    LegacySessionMeta, delete_legacy_session, list_legacy_sessions, load_legacy_session,
    merge_all_sessions, rename_legacy_session,
};
use crate::services::remote::RemoteStatusSnapshot;
use crate::services::window_state::normalize_project_key;

/// Maximum number of *idle* live sessions kept warm in memory for instant zero-latency
/// switching. Active/running/waiting sessions are NEVER evicted.
const MAX_IDLE_LIVE_SESSIONS: usize = 8;

/// Display-friendly model entry for `pick_list` (displays `label`, selects `alias`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelChoice {
    pub alias: String,
    pub label: String,
    pub supports_thinking: bool,
}

impl std::fmt::Display for ModelChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.label)
    }
}

const BASE_SYSTEM_PROMPT: &str = include_str!("system.md");

/// Assemble the desktop system prompt in priority order:
/// base prompt → `~/.lmcode/AGENTS.md` → project `AGENTS.md` → skill block →
/// the RSI harness block (always last, so it outranks every earlier section).
/// `rsi_block` is the empty string when RSI is disabled.
pub(crate) fn compose_system_prompt(
    work_dir: Option<&Path>,
    skills: &[SkillDefinition],
    rsi_block: &str,
) -> String {
    let mut out = BASE_SYSTEM_PROMPT.to_string();
    let user_agents = lmcode_core::config::lmcode_home().join("AGENTS.md");
    if let Ok(content) = std::fs::read_to_string(&user_agents)
        && !content.trim().is_empty()
    {
        out.push_str("\n\n");
        out.push_str(content.trim());
    }
    if let Some(work_dir) = work_dir {
        let project_agents = work_dir.join("AGENTS.md");
        if let Ok(content) = std::fs::read_to_string(&project_agents)
            && !content.trim().is_empty()
        {
            out.push_str("\n\n# Project AGENTS.md\n\n");
            out.push_str(content.trim());
        }
    }
    let skill_block = render_skill_prompt(skills);
    if !skill_block.trim().is_empty() {
        out.push_str("\n\n");
        out.push_str(&skill_block);
    }
    if !rsi_block.trim().is_empty() {
        out.push_str("\n\n");
        out.push_str(rsi_block.trim());
    }
    out
}

/// System prompt for the `全模型试用` probe: the same harness stack a session gets
/// (base prompt + user `AGENTS.md` + RSI block) without a project working directory
/// or per-project skills.
pub(crate) fn harness_system_prompt_for_probe() -> String {
    let rsi_block = crate::services::rsi::RsiService::new().injected_block();
    compose_system_prompt(None, &[], &rsi_block)
}

/// Rebuild the system prompt after one finished turn and adopt a `<rsi-delta>`
/// if the reply carries one. Rebuilding unconditionally means an RSI toggle or
/// delta clear made while this session was mid-turn still reaches the next
/// turn — `ReloadConfig` skips sessions that were running at the time.
/// Returns `(prompt, adopted_delta_total)`; `None` when no new rule was stored.
fn harvest_rsi_delta(
    assistant_text: &str,
    work_dir: Option<&Path>,
    skills: &[SkillDefinition],
    svc: &crate::services::rsi::RsiService,
) -> (String, Option<usize>) {
    let adopted = crate::services::rsi::extract_delta(assistant_text)
        .and_then(|delta| svc.append_delta_if_enabled(&delta).ok().flatten());
    let prompt = compose_system_prompt(work_dir, skills, &svc.injected_block());
    (prompt, adopted)
}

#[derive(Debug, Clone)]
pub struct HistoryBubble {
    pub role: String,
    pub text: String,
    pub thinking: String,
    pub tool_name: Option<String>,
    pub tool_arguments: Option<String>,
    pub tool_ok: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct SessionSnapshot {
    pub session_id: String,
    pub title: String,
    pub work_dir: PathBuf,
    pub model: String,
    pub thinking: String,
    pub permission: PermissionMode,
    pub plan_mode: bool,
    pub goal: Option<GoalSnapshot>,
    pub max_context_tokens: u64,
    pub context_tokens: u64,
    pub total_tokens: u64,
    pub llm_steps: u64,
    pub tool_calls: u64,
}

#[derive(Debug, Clone)]
pub struct ArtifactEntry {
    pub id: String,
    pub name: String,
    pub modified_at: u64,
    pub path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct InboxItem {
    pub id: String,
    pub title: String,
    pub body: String,
    pub created_at: String,
    pub read: bool,
    pub session_id: Option<String>,
    pub work_dir: Option<PathBuf>,
}

#[derive(Debug)]
pub enum RuntimeCommand {
    SendPrompt {
        session_id: Option<String>,
        text: String,
        images: Vec<String>,
    },
    /// Prompt injected from LAN Remote companion (emits a `UserMessage` bubble for the Desktop UI).
    RemotePrompt {
        text: String,
    },
    SteerPrompt {
        session_id: Option<String>,
        text: String,
    },
    /// Re-run the last user turn in an idle session (Claude Desktop "Regenerate").
    Regenerate {
        session_id: Option<String>,
    },
    /// Continue an interrupted or failed long task directly from the preserved
    /// checkpoint in `Agent::history` (keeping completed steps and thinking).
    ResumeTurn {
        session_id: Option<String>,
    },
    /// Undo `undo_count` user turns and resend edited prompt text (Claude Desktop "Edit & Resend").
    EditResend {
        session_id: Option<String>,
        undo_count: usize,
        text: String,
    },
    /// Cancel a running turn; `None` cancels the currently focused session, `Some(id)` cancels a
    /// specific background session directly from the sidebar or Tasks panel.
    CancelTurn {
        session_id: Option<String>,
    },
    RespondApproval {
        session_id: Option<String>,
        allow: bool,
    },
    RespondQuestion {
        session_id: Option<String>,
        answer: AskUserAnswer,
    },
    NewSession {
        work_dir: PathBuf,
    },
    ResumeSession {
        work_dir: PathBuf,
        session_id: String,
    },
    DeleteSession {
        work_dir: PathBuf,
        session_id: String,
    },
    RenameSession {
        work_dir: PathBuf,
        session_id: String,
        title: String,
    },
    ForkIntoWorktree {
        target_work_dir: PathBuf,
        branch: String,
    },
    ExportSession {
        output_path: PathBuf,
    },
    SwitchModel {
        alias: String,
    },
    SetThinking {
        level: String,
    },
    SetPermission {
        mode: PermissionMode,
    },
    SetPlanMode {
        enabled: bool,
    },
    CreateGoal {
        objective: String,
        replace: bool,
    },
    UpdateGoalStatus {
        status: GoalStatus,
    },
    CancelGoal,
    Compact {
        instruction: Option<String>,
    },
    Undo {
        count: usize,
    },
    ReloadConfig,
    RefreshAllPanels,
    /// `全模型试用`: probe every enabled model alias with the harness system prompt.
    RsiProbeAll,
    StopBackgroundTask {
        task_id: String,
    },
    CreateCronTask {
        cron: String,
        prompt: String,
        recurring: bool,
    },
    DeleteCronTask {
        id: String,
    },
    McpToggle {
        name: String,
        enable: bool,
    },
    McpInstall {
        name: String,
        config_json: serde_json::Value,
    },
    McpUninstall {
        name: String,
    },
    ActivateSkill {
        name: String,
        args: String,
    },
    SearchMemos {
        query: String,
    },
    DeleteMemo {
        id: String,
    },
    CronTick,
    Shutdown,
}

#[derive(Debug, Clone)]
pub enum RuntimeEvent {
    SessionReady {
        snapshot: SessionSnapshot,
        history: Vec<HistoryBubble>,
        sessions: Vec<SessionState>,
        available_models: Vec<ModelChoice>,
        skills: Vec<SkillDefinition>,
        mcp_servers: Vec<McpServerStatus>,
        /// True when switching back to a session that is already alive in memory
        /// (the UI should prefer its live streaming buffer if present).
        already_live: bool,
        turn_running: bool,
    },
    SessionsUpdated(Vec<SessionState>),
    AvailableModelsUpdated(Vec<ModelChoice>),
    SessionCompacted {
        session_id: String,
        snapshot: SessionSnapshot,
        history: Vec<HistoryBubble>,
    },
    SessionEvicted(String),
    SnapshotUpdated {
        session_id: String,
        snapshot: SessionSnapshot,
    },
    /// Emitted for runtime-originated prompts (Cron, Skill, LAN Remote) so the UI inserts a User bubble.
    UserMessage {
        session_id: String,
        text: String,
        images: Vec<String>,
    },
    TurnStarted {
        session_id: String,
    },
    TextDelta {
        session_id: String,
        delta: String,
    },
    ThinkDelta {
        session_id: String,
        delta: String,
    },
    StepRetrying {
        session_id: String,
        attempt: u32,
        max_attempts: u32,
        delay_ms: u64,
        reason: String,
    },
    ToolStart {
        session_id: String,
        id: String,
        name: String,
        arguments: String,
    },
    ToolEnd {
        session_id: String,
        id: String,
        name: String,
        ok: bool,
        result: String,
    },
    TurnFinished {
        session_id: String,
        steps: usize,
        interrupted: bool,
        /// True when the turn stopped because `[loop_control] max_steps_per_turn`
        /// was reached. The desktop must surface this instead of ending silently.
        hit_step_limit: bool,
        /// True when an interrupted/failed turn preserved completed steps and/or
        /// partial thinking/text in `Agent::history` instead of rolling back.
        preserved_progress: bool,
        snapshot: SessionSnapshot,
    },
    /// Error that occurred during an active LLM/agent turn (renders in that session's transcript).
    TurnError {
        session_id: String,
        message: String,
        /// True when partial progress/thinking is preserved in `Agent::history`
        /// so the primary retry button resumes from the checkpoint.
        resumable: bool,
    },
    ApprovalRequest {
        session_id: String,
        tool: String,
        arguments: String,
    },
    ApprovalResolved {
        session_id: String,
        allow: bool,
    },
    QuestionRequest {
        session_id: String,
        questions: Vec<UserQuestion>,
    },
    Notice(String),
    /// Operational/panel/config error (renders only as a dismissible toast, never navigates away).
    Error(String),
    PanelsRefreshed {
        tasks: Vec<BackgroundTaskInfo>,
        subagents: Vec<SubagentRun>,
        cron_tasks: Vec<CronTask>,
        /// `Some` replaces the UI list (including `Some(vec![])` when last server is uninstalled);
        /// `None` keeps existing UI state untouched.
        mcp_servers: Option<Vec<McpServerStatus>>,
        skills: Vec<SkillDefinition>,
        memos: Vec<MemoryMemo>,
        artifacts: Vec<ArtifactEntry>,
    },
    MemosLoaded(Vec<MemoryMemo>),
    /// `全模型试用` finished (persisted to `~/.lmcode/rsi/probes.json`).
    RsiProbeDone(Vec<crate::services::rsi::RsiProbeResult>),
    InboxNotification {
        title: String,
        body: String,
        session_id: Option<String>,
        work_dir: Option<PathBuf>,
    },
}

pub struct RuntimeHandles {
    pub cmd_tx: mpsc::UnboundedSender<RuntimeCommand>,
    pub remote_events_tx: broadcast::Sender<String>,
    pub remote_status: Arc<std::sync::RwLock<RemoteStatusSnapshot>>,
}

/// Result delivered asynchronously when background MCP startup completes for a project.
struct McpConnectOutcome {
    work_dir_key: String,
    manager: McpManager,
    tools: Vec<Arc<dyn Tool>>,
    logs: Vec<(bool, String)>,
}

#[derive(Clone, Copy)]
enum McpOpKind {
    Enable,
    Disable,
    Install,
    Uninstall,
}

enum TurnLaunchMode {
    NewPrompt {
        text: String,
        images: Vec<String>,
        was_blank: bool,
    },
    ResumeInterrupted,
}

/// Internal notifications sent back from detached turn/compact/MCP tasks to `RuntimeWorker::run_loop`
/// so session lists, panel aggregates, and pending MCP/title updates stay coherent across all
/// concurrent live sessions without ever blocking the main command loop.
enum WorkerInternal {
    TurnComplete {
        session_id: String,
        title: String,
        snapshot: SessionSnapshot,
        is_blank_after: bool,
        failed_prompt: Option<(String, Vec<String>)>,
    },
    CompactComplete {
        session_id: String,
        snapshot: SessionSnapshot,
        history: Vec<HistoryBubble>,
    },
    CompactFailed {
        session_id: String,
    },
    McpOpDone {
        work_dir_key: String,
        name: String,
        prefix: String,
        removed_names: Vec<String>,
        op: McpOpKind,
        result: Result<Vec<Arc<dyn Tool>>, String>,
        statuses: Vec<McpServerStatus>,
        all_tools: Vec<Arc<dyn Tool>>,
    },
}

/// Lock-free cached metadata mirrored alongside `Agent` so mid-turn UI reads
/// (`focus_existing_live_session`, mid-turn `SetThinking`) never fabricate `Manual`
/// permission or zeroed token counters when `agent.try_lock()` fails.
#[derive(Debug, Clone)]
struct CachedSessionMeta {
    title: String,
    permission: PermissionMode,
    max_context_tokens: u64,
    context_tokens: u64,
    total_tokens: u64,
    llm_steps: u64,
    tool_calls: u64,
}

/// Per-session RAII guard ensuring `turn_running` is cleared even on panic.
struct TurnRunningGuard {
    flag: Arc<AtomicBool>,
}

impl Drop for TurnRunningGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::SeqCst);
    }
}

/// Independent live session slot stored inside `RuntimeWorker::live_sessions`.
/// Every session owns its own `Agent`, cancel signal, steer slot, approval/question
/// channels, background task manager, plan/goal state, and running flag so N sessions
/// can execute in parallel with zero mutual interference.
struct LiveSession {
    session_id: String,
    work_dir: PathBuf,
    work_dir_key: String,
    model_alias: String,
    thinking: String,
    /// Shared desired thinking level updated immediately by `SetThinking` (even mid-turn)
    /// so `spawn_turn_for` never reverts the UI picker on `TurnFinished`.
    desired_thinking: Arc<std::sync::RwLock<String>>,
    /// Deferred thinking update requested while a turn is mid-flight (applied on turn end / next turn).
    pending_thinking: Option<String>,
    /// Deferred `ReloadConfig` received while this session had a turn running;
    /// applied on turn/compaction completion before any queued prompt starts.
    pending_config_reload: bool,
    title: String,
    custom_title_pending: bool,
    is_blank: bool,
    agent_configured: bool,
    /// True when the user explicitly selected or persisted a per-session permission
    /// mode, so global `ReloadConfig` preserves it instead of clobbering it.
    has_session_permission_override: bool,
    /// Prompts queued while a turn or compaction was running and could not steer.
    queued_prompts: VecDeque<(String, Vec<String>)>,
    /// Last user prompt that failed or was interrupted before any step committed,
    /// allowing `Regenerate` to retry cleanly without undoing the previous turn.
    last_failed_prompt: Option<(String, Vec<String>)>,
    /// Tombstone set on `DeleteSession` so a cancelled in-flight turn cleans up any recreated
    /// disk directory and suppresses zombie `TurnFinished` events.
    deleted: Arc<AtomicBool>,
    cached_meta: Arc<std::sync::RwLock<CachedSessionMeta>>,
    agent: Arc<Mutex<Agent>>,
    steer_slot: Arc<lmcode_core::agent::SteerSlot>,
    turn_running: Arc<AtomicBool>,
    cancel_notify: Arc<Notify>,
    approval_slot: Arc<Mutex<Option<oneshot::Sender<bool>>>>,
    question_slot: Arc<Mutex<Option<oneshot::Sender<AskUserAnswer>>>>,
    plan_handle: PlanHandle,
    goal_handle: GoalHandle,
    lsp_registry: Arc<LspRegistry>,
    background: Arc<BackgroundTaskManager>,
    subagent_log: SubagentLog,
    skills: Vec<SkillDefinition>,
    pending_mcp_tools: Vec<Arc<dyn Tool>>,
    pending_mcp_removals: Vec<String>,
    pending_mcp_removal_names: Vec<String>,
    last_used_seq: u64,
}

impl LiveSession {
    fn is_turn_running(&self) -> bool {
        self.turn_running.load(Ordering::SeqCst)
    }

    async fn has_pending_interaction(&self) -> bool {
        self.approval_slot.lock().await.is_some() || self.question_slot.lock().await.is_some()
    }

    async fn drain_interactive_slots(
        &self,
        ev_tx: &mpsc::UnboundedSender<RuntimeEvent>,
        remote_tx: &broadcast::Sender<String>,
        mirror_remote: bool,
    ) {
        if let Some(tx) = self.approval_slot.lock().await.take() {
            let _ = tx.send(false);
            let _ = ev_tx.send(RuntimeEvent::ApprovalResolved {
                session_id: self.session_id.clone(),
                allow: false,
            });
            if mirror_remote {
                let _ = remote_tx.send(
                    serde_json::json!({"type": "approval_resolved", "allow": false}).to_string(),
                );
            }
        }
        if let Some(tx) = self.question_slot.lock().await.take() {
            let _ = tx.send(AskUserAnswer::Payload(serde_json::Value::Null));
        }
    }

    async fn flush_pending_mcp_tools_if_idle(&mut self) {
        if (self.pending_mcp_tools.is_empty()
            && self.pending_mcp_removals.is_empty()
            && self.pending_mcp_removal_names.is_empty())
            || self.is_turn_running()
        {
            return;
        }
        if let Ok(mut agent) = self.agent.try_lock() {
            let removals = std::mem::take(&mut self.pending_mcp_removals);
            for prefix in removals {
                agent.remove_tools_by_prefix(&prefix);
            }
            let removal_names = std::mem::take(&mut self.pending_mcp_removal_names);
            if !removal_names.is_empty() {
                agent.remove_tools_by_names(&removal_names);
            }
            if !self.pending_mcp_tools.is_empty() {
                let tools = std::mem::take(&mut self.pending_mcp_tools);
                agent.extend_tools(tools);
            }
        }
    }

    async fn build_snapshot(&self, agent: &Agent) -> SessionSnapshot {
        let usage = agent.usage();
        let plan_mode = self.plan_handle.lock().await.is_active();
        let goal = self.goal_handle.lock().await.snapshot();
        let sid = agent
            .session_id()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| self.session_id.clone());
        let title = agent
            .session_title()
            .filter(|t| !t.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| self.title.clone());
        let permission = agent.permission_mode();
        let context_tokens = agent.current_context_tokens();
        let total_tokens = usage.total.total();
        let llm_steps = usage.llm_steps;
        let tool_calls = usage.tool_calls;
        let max_context_tokens = if let Ok(mut meta) = self.cached_meta.write() {
            meta.title = title.clone();
            meta.permission = permission;
            meta.context_tokens = context_tokens;
            meta.total_tokens = total_tokens;
            meta.llm_steps = llm_steps;
            meta.tool_calls = tool_calls;
            meta.max_context_tokens
        } else {
            128_000
        };
        let thinking = self
            .desired_thinking
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| self.thinking.clone());
        SessionSnapshot {
            session_id: sid,
            title,
            work_dir: self.work_dir.clone(),
            model: self.model_alias.clone(),
            thinking,
            permission,
            plan_mode,
            goal,
            max_context_tokens,
            context_tokens,
            total_tokens,
            llm_steps,
            tool_calls,
        }
    }

    /// Build an accurate non-blocking snapshot while `agent` is locked mid-turn.
    async fn build_cached_snapshot(&self) -> SessionSnapshot {
        let plan_mode = self.plan_handle.lock().await.is_active();
        let goal = self.goal_handle.lock().await.snapshot();
        let meta = self
            .cached_meta
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| CachedSessionMeta {
                title: self.title.clone(),
                permission: PermissionMode::Manual,
                max_context_tokens: 128_000,
                context_tokens: 0,
                total_tokens: 0,
                llm_steps: 0,
                tool_calls: 0,
            });
        let thinking = self
            .desired_thinking
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| self.thinking.clone());
        SessionSnapshot {
            session_id: self.session_id.clone(),
            title: meta.title,
            work_dir: self.work_dir.clone(),
            model: self.model_alias.clone(),
            thinking,
            permission: meta.permission,
            plan_mode,
            goal,
            max_context_tokens: meta.max_context_tokens,
            context_tokens: meta.context_tokens,
            total_tokens: meta.total_tokens,
            llm_steps: meta.llm_steps,
            tool_calls: meta.tool_calls,
        }
    }
}

/// Spawn the background Tokio multi-session agent worker and return command/event handles.
pub fn spawn_runtime(
    initial_work_dir: PathBuf,
    initial_session_id: Option<String>,
    preferred_thinking: Option<String>,
) -> (RuntimeHandles, mpsc::UnboundedReceiver<RuntimeEvent>) {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let (remote_events_tx, _) = broadcast::channel::<String>(256);
    let remote_status = Arc::new(std::sync::RwLock::new(RemoteStatusSnapshot::default()));

    let handles = RuntimeHandles {
        cmd_tx: cmd_tx.clone(),
        remote_events_tx: remote_events_tx.clone(),
        remote_status: Arc::clone(&remote_status),
    };

    // 30s cron ticker
    let cron_tx = cmd_tx.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));
        interval.tick().await;
        loop {
            interval.tick().await;
            if cron_tx.send(RuntimeCommand::CronTick).is_err() {
                break;
            }
        }
    });

    tokio::spawn(async move {
        let (mcp_tx, mcp_rx) = mpsc::unbounded_channel();
        let (internal_tx, internal_rx) = mpsc::unbounded_channel();
        let mut worker = RuntimeWorker::new(
            initial_work_dir,
            preferred_thinking,
            ev_tx,
            remote_events_tx,
            remote_status,
            mcp_tx,
            internal_tx,
        );
        worker.initialize(initial_session_id).await;
        worker.run_loop(cmd_rx, mcp_rx, internal_rx).await;
    });

    (handles, ev_rx)
}

struct DesktopTurnUi {
    session_id: String,
    active_session_id: Arc<std::sync::RwLock<String>>,
    ev_tx: mpsc::UnboundedSender<RuntimeEvent>,
    remote_tx: broadcast::Sender<String>,
    approval_slot: Arc<Mutex<Option<oneshot::Sender<bool>>>>,
    question_slot: Arc<Mutex<Option<oneshot::Sender<AskUserAnswer>>>>,
    /// Assistant text accumulated this turn; harvested for `<rsi-delta>` at turn end.
    assistant_text: String,
}

impl DesktopTurnUi {
    fn is_focused(&self) -> bool {
        self.active_session_id
            .read()
            .map(|id| *id == self.session_id)
            .unwrap_or(false)
    }
}

#[async_trait]
impl TurnUi for DesktopTurnUi {
    async fn text_delta(&mut self, text: &str) {
        self.assistant_text.push_str(text);
        let _ = self.ev_tx.send(RuntimeEvent::TextDelta {
            session_id: self.session_id.clone(),
            delta: text.to_string(),
        });
        if self.is_focused() {
            let _ = self
                .remote_tx
                .send(serde_json::json!({"type": "text_delta", "delta": text}).to_string());
        }
    }

    async fn think_delta(&mut self, text: &str) {
        let _ = self.ev_tx.send(RuntimeEvent::ThinkDelta {
            session_id: self.session_id.clone(),
            delta: text.to_string(),
        });
    }

    async fn tool_start(&mut self, id: &str, name: &str, arguments: &str) {
        let summary: String = arguments.chars().take(120).collect();
        let _ = self.ev_tx.send(RuntimeEvent::ToolStart {
            session_id: self.session_id.clone(),
            id: id.to_string(),
            name: name.to_string(),
            arguments: arguments.to_string(),
        });
        if self.is_focused() {
            let _ = self.remote_tx.send(
                serde_json::json!({"type": "tool_start", "tool": name, "summary": summary})
                    .to_string(),
            );
        }
    }

    async fn tool_end(&mut self, id: &str, name: &str, ok: bool, result: &str) {
        let _ = self.ev_tx.send(RuntimeEvent::ToolEnd {
            session_id: self.session_id.clone(),
            id: id.to_string(),
            name: name.to_string(),
            ok,
            result: result.to_string(),
        });
    }

    async fn step_retrying(
        &mut self,
        next_attempt: u32,
        max_attempts: u32,
        delay_ms: u64,
        reason: &str,
    ) {
        let _ = self.ev_tx.send(RuntimeEvent::StepRetrying {
            session_id: self.session_id.clone(),
            attempt: next_attempt,
            max_attempts,
            delay_ms,
            reason: reason.to_string(),
        });
    }

    async fn approve(&mut self, name: &str, arguments: &str) -> bool {
        let (tx, rx) = oneshot::channel();
        *self.approval_slot.lock().await = Some(tx);
        let _ = self.ev_tx.send(RuntimeEvent::ApprovalRequest {
            session_id: self.session_id.clone(),
            tool: name.to_string(),
            arguments: arguments.to_string(),
        });
        if self.is_focused() {
            let _ = self.remote_tx.send(
                serde_json::json!({
                    "type": "approval",
                    "session_id": self.session_id,
                    "tool": name,
                    "arguments": arguments
                })
                .to_string(),
            );
        }
        rx.await.unwrap_or(false)
    }

    async fn ask_user(&mut self, questions: &[UserQuestion]) -> AskUserAnswer {
        let (tx, rx) = oneshot::channel();
        *self.question_slot.lock().await = Some(tx);
        let _ = self.ev_tx.send(RuntimeEvent::QuestionRequest {
            session_id: self.session_id.clone(),
            questions: questions.to_vec(),
        });
        rx.await
            .unwrap_or(AskUserAnswer::Payload(serde_json::Value::Null))
    }

    async fn notice(&mut self, message: &str) {
        let _ = self.ev_tx.send(RuntimeEvent::Notice(message.to_string()));
    }
}

struct RuntimeWorker {
    default_work_dir: PathBuf,
    store: SessionStore,
    /// Cached legacy sessions (refreshed in `spawn_blocking` on init/reload, mutated in place on rename/delete).
    cached_legacy: Arc<std::sync::RwLock<Vec<LegacySessionMeta>>>,
    legacy_sessions: HashMap<String, LegacySessionMeta>,
    raw_config: RawConfig,
    /// User's sticky preferred thinking level (`off|low|medium|high|max`), persisted via DesktopState.
    preferred_thinking: Option<String>,
    /// Active concurrent sessions keyed by `session_id`.
    live_sessions: HashMap<String, LiveSession>,
    /// Currently focused `session_id` displayed in the main viewport.
    active_session_id: String,
    active_session_shared: Arc<std::sync::RwLock<String>>,
    /// Monotonic counter for LRU eviction of idle sessions.
    use_seq: u64,
    /// Shared MCP server pools keyed by canonical `work_dir` key so concurrent
    /// sessions in the same project reuse one MCP manager without clobbering siblings.
    /// Wrapped in `Arc<Mutex<...>>` so enable/disable/install/uninstall run off-loop.
    mcp_pools: HashMap<String, Arc<Mutex<McpManager>>>,
    mcp_statuses_cache: HashMap<String, Vec<McpServerStatus>>,
    mcp_tools_cache: HashMap<String, Vec<Arc<dyn Tool>>>,
    mcp_in_flight: HashSet<String>,
    mcp_tx: mpsc::UnboundedSender<McpConnectOutcome>,
    internal_tx: mpsc::UnboundedSender<WorkerInternal>,
    cron_handle: CronHandle,
    memo_store: Option<Arc<MemoStore>>,
    ev_tx: mpsc::UnboundedSender<RuntimeEvent>,
    remote_tx: broadcast::Sender<String>,
    remote_status: Arc<std::sync::RwLock<RemoteStatusSnapshot>>,
}

impl RuntimeWorker {
    fn new(
        initial_work_dir: PathBuf,
        preferred_thinking: Option<String>,
        ev_tx: mpsc::UnboundedSender<RuntimeEvent>,
        remote_tx: broadcast::Sender<String>,
        remote_status: Arc<std::sync::RwLock<RemoteStatusSnapshot>>,
        mcp_tx: mpsc::UnboundedSender<McpConnectOutcome>,
        internal_tx: mpsc::UnboundedSender<WorkerInternal>,
    ) -> Self {
        let home = lmcode_core::config::lmcode_home();
        let memo_store = MemoStore::open(&MemoStore::default_path())
            .ok()
            .map(Arc::new);
        let cron_handle: CronHandle = Arc::new(Mutex::new(CronStore::with_dir(home.join("cron"))));
        Self {
            default_work_dir: initial_work_dir,
            store: SessionStore::new(),
            cached_legacy: Arc::new(std::sync::RwLock::new(Vec::new())),
            legacy_sessions: HashMap::new(),
            raw_config: RawConfig::default(),
            preferred_thinking: preferred_thinking
                .as_deref()
                .and_then(normalize_thinking_level),
            live_sessions: HashMap::new(),
            active_session_id: String::new(),
            active_session_shared: Arc::new(std::sync::RwLock::new(String::new())),
            use_seq: 0,
            mcp_pools: HashMap::new(),
            mcp_statuses_cache: HashMap::new(),
            mcp_tools_cache: HashMap::new(),
            mcp_in_flight: HashSet::new(),
            mcp_tx,
            internal_tx,
            cron_handle,
            memo_store,
            ev_tx,
            remote_tx,
            remote_status,
        }
    }

    fn set_active_session_id(&mut self, id: String) {
        self.active_session_id = id.clone();
        if let Ok(mut guard) = self.active_session_shared.write() {
            *guard = id;
        }
    }

    fn next_seq(&mut self) -> u64 {
        self.use_seq = self.use_seq.wrapping_add(1);
        self.use_seq
    }

    fn active_session(&self) -> Option<&LiveSession> {
        self.live_sessions.get(&self.active_session_id)
    }

    fn active_work_dir(&self) -> PathBuf {
        self.active_session()
            .map(|s| s.work_dir.clone())
            .unwrap_or_else(|| self.default_work_dir.clone())
    }

    fn reject_if_active_running(&self, action: &str) -> bool {
        if self
            .active_session()
            .is_some_and(LiveSession::is_turn_running)
        {
            let _ = self.ev_tx.send(RuntimeEvent::Notice(format!(
                "当前会话正在执行任务，请等待完成、按 Esc 中断，或新建/切换到其他会话再{action}"
            )));
            true
        } else {
            false
        }
    }

    /// Reap blank idle previous session and evict oldest idle sessions beyond `MAX_IDLE_LIVE_SESSIONS`.
    /// Running or waiting-for-approval sessions are NEVER touched.
    async fn prune_idle_live_sessions(&mut self, keep_id: &str) {
        // Drop any idle blank sessions that aren't the newly focused one.
        let mut to_remove: Vec<String> = Vec::new();
        for (id, slot) in &self.live_sessions {
            if id == keep_id || slot.is_turn_running() || slot.has_pending_interaction().await {
                continue;
            }
            if slot.is_blank {
                to_remove.push(id.clone());
            }
        }
        for id in to_remove {
            if let Some(slot) = self.live_sessions.remove(&id) {
                slot.background.stop_all("Pruned blank session");
                slot.lsp_registry.stop_all().await;
                let _ = self.ev_tx.send(RuntimeEvent::SessionEvicted(id));
            }
        }

        // Enforce idle LRU cap while never evicting running/waiting/focused sessions.
        let mut idle: Vec<(String, u64)> = Vec::new();
        for (id, slot) in &self.live_sessions {
            if id == keep_id || slot.is_turn_running() || slot.has_pending_interaction().await {
                continue;
            }
            idle.push((id.clone(), slot.last_used_seq));
        }
        if idle.len() > MAX_IDLE_LIVE_SESSIONS {
            idle.sort_by_key(|(_, seq)| *seq);
            let excess = idle.len() - MAX_IDLE_LIVE_SESSIONS;
            for (id, _) in idle.into_iter().take(excess) {
                if let Some(slot) = self.live_sessions.remove(&id) {
                    slot.background.stop_all("Evicted idle session");
                    slot.lsp_registry.stop_all().await;
                    let _ = self.ev_tx.send(RuntimeEvent::SessionEvicted(id));
                }
            }
        }
        self.reap_unused_mcp_pools();
    }

    /// Drop MCP pools (killing their stdio child servers) for projects that no
    /// longer have any live session, preventing unbounded subprocess leaks when
    /// users switch across many workspaces.
    fn reap_unused_mcp_pools(&mut self) {
        let active_keys: HashSet<String> = self
            .live_sessions
            .values()
            .map(|s| s.work_dir_key.clone())
            .collect();
        self.mcp_pools.retain(|k, _| active_keys.contains(k));
        self.mcp_statuses_cache
            .retain(|k, _| active_keys.contains(k));
        self.mcp_tools_cache.retain(|k, _| active_keys.contains(k));
    }

    /// Re-apply `self.raw_config` (permissions, sandbox, loop control, computer
    /// use, skills, system prompt, provider/model) to a single idle `LiveSession`.
    /// Returns the updated snapshot when this session is currently focused.
    async fn apply_config_reload_to_slot(&mut self, sid: &str) -> Option<SessionSnapshot> {
        let default_alias = self.default_model_alias();
        let active_id = self.active_session_id.clone();
        let (work_dir, model_alias) = {
            let slot = self.live_sessions.get(sid)?;
            if slot.is_turn_running() {
                return None;
            }
            (slot.work_dir.clone(), slot.model_alias.clone())
        };
        let skills = discover_skills(&work_dir);
        let prompt = self.build_system_prompt(&work_dir, &skills);
        let current_alias_valid = self
            .raw_config
            .models
            .get(&model_alias)
            .and_then(|m| self.raw_config.providers.get(&m.provider))
            .is_some_and(|p| p.enabled != Some(false));
        let target_alias = if current_alias_valid {
            model_alias
        } else {
            default_alias
        };
        let slot = self.live_sessions.get_mut(sid)?;
        slot.pending_config_reload = false;
        let Ok(mut agent) = slot.agent.try_lock() else {
            slot.pending_config_reload = true;
            return None;
        };
        let preserved_perm = slot
            .has_session_permission_override
            .then(|| agent.permission_mode());
        agent.apply_permission_config(&self.raw_config);
        if let Some(perm) = preserved_perm {
            agent.set_permission_mode(perm);
        } else if crate::services::rsi::RsiService::new().yolo_active() {
            agent.set_permission_mode(PermissionMode::Yolo);
            agent.set_file_sandbox(FileSandboxMode::FullAccess);
        }
        agent.apply_loop_control_config(&self.raw_config);
        agent.set_computer_use_active(
            self.raw_config
                .computer_use
                .as_ref()
                .is_some_and(|c| c.enabled),
        );
        slot.skills = skills.clone();
        agent.set_system_prompt(prompt);
        agent.remove_tools_by_prefix("Skill");
        agent.extend_tools(vec![Arc::new(SkillTool::new(skills))]);

        let provider_res = resolve_model(&self.raw_config, Some(&target_alias)).and_then(|r| {
            let max_ctx = r.max_context_size.unwrap_or(128_000);
            let max_out = r.max_output_size.unwrap_or(8_192);
            let image_in = r.image_in;
            let video_in = r.video_in;
            create_provider(r.into_provider_config())
                .map(|p| (p, max_ctx, max_out, image_in, video_in))
                .map_err(|e| lmcode_core::CoreError::Config(e.to_string()))
        });
        match provider_res {
            Ok((provider, max_ctx, max_out, image_in, video_in)) => {
                slot.model_alias = target_alias;
                slot.agent_configured = true;
                if let Ok(mut meta) = slot.cached_meta.write() {
                    meta.max_context_tokens = max_ctx;
                }
                agent.set_provider(provider);
                agent.set_compaction_limits(max_ctx, max_out);
                agent.set_image_in(image_in);
                agent.remove_tools_by_prefix("ReadMediaFile");
                if let Some(media) = ReadMediaFileTool::new(image_in, video_in) {
                    agent.extend_tools(vec![Arc::new(media)]);
                }
            }
            Err(err) => {
                // Purge revoked/disabled provider & secret key from memory immediately.
                slot.model_alias = target_alias;
                slot.agent_configured = false;
                agent.set_provider(Arc::new(UnconfiguredProvider(err.to_string())));
            }
        }
        if slot.session_id == active_id {
            Some(slot.build_snapshot(&agent).await)
        } else {
            None
        }
    }

    async fn reload_legacy_cache(&mut self) {
        let legacy = tokio::task::spawn_blocking(list_legacy_sessions)
            .await
            .unwrap_or_default();
        if let Ok(mut guard) = self.cached_legacy.write() {
            *guard = legacy;
        }
    }

    async fn merge_cached_sessions(&mut self) -> Vec<SessionState> {
        let store = self.store.clone();
        let rust_sessions =
            tokio::task::spawn_blocking(move || store.list_all().unwrap_or_default())
                .await
                .unwrap_or_default();
        let legacy = self
            .cached_legacy
            .read()
            .map(|g| g.clone())
            .unwrap_or_default();
        let (mut merged, legacy_map) = merge_all_sessions(rust_sessions, legacy);
        self.legacy_sessions = legacy_map;

        // Ensure active running/non-blank in-memory sessions that haven't flushed to disk yet
        // still appear in the sidebar list so the user can jump back to them anytime.
        let existing_ids: HashSet<String> = merged.iter().map(|s| s.id.clone()).collect();
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let mut synthetic = Vec::new();
        for slot in self.live_sessions.values() {
            if (!slot.is_blank || slot.is_turn_running())
                && !existing_ids.contains(&slot.session_id)
            {
                synthetic.push(SessionState {
                    id: slot.session_id.clone(),
                    work_dir: slot.work_dir.to_string_lossy().replace('\\', "/"),
                    model: slot.model_alias.clone(),
                    thinking: slot.thinking.clone(),
                    permission: None,
                    plan_mode: false,
                    desktop_worktree: None,
                    title: Some(slot.title.clone()),
                    is_custom_title: false,
                    forked_from: None,
                    created_at: now.clone(),
                    updated_at: now.clone(),
                });
            }
        }
        if !synthetic.is_empty() {
            synthetic.extend(merged);
            merged = synthetic;
        }
        merged
    }

    async fn initialize(&mut self, resume_id: Option<String>) {
        self.load_raw_config();
        self.reload_legacy_cache().await;
        let all_sessions = self.merge_cached_sessions().await;

        if !all_sessions.is_empty()
            && self.default_work_dir == dirs::home_dir().unwrap_or_default()
            && let Some(first_dir) = all_sessions
                .iter()
                .map(|s| PathBuf::from(&s.work_dir))
                .find(|p| p.is_dir())
        {
            self.default_work_dir = first_dir;
        }

        if let Some(id) = resume_id.as_deref()
            && let Some((session, override_bubbles)) = self
                .load_any_session(&self.default_work_dir.clone(), id)
                .await
        {
            self.default_work_dir = PathBuf::from(&session.state.work_dir);
            self.attach_or_focus_session(session, override_bubbles)
                .await;
            return;
        }

        let dir = self.default_work_dir.clone();
        match self.create_blank_in_memory_session(&dir, false) {
            Ok(session) => self.attach_or_focus_session(session, None).await,
            Err(err) => {
                let _ = self
                    .ev_tx
                    .send(RuntimeEvent::Error(format!("创建初始会话失败: {err}")));
            }
        }
    }

    fn model_supports_thinking(&self, alias: &str) -> bool {
        if let Some(entry) = self.raw_config.models.get(alias) {
            if let Some(explicit) = entry.capabilities.as_ref().and_then(|c| c.thinking) {
                return explicit;
            }
            return infer_model_supports_thinking(&entry.model);
        }
        infer_model_supports_thinking(alias)
    }

    fn default_thinking_level_for_model(&self, model_alias: &str) -> String {
        // 1. User's sticky UI preference (persisted in desktop-state.json)
        if let Some(pref) = &self.preferred_thinking {
            return pref.clone();
        }
        // 2. Explicit `[thinking]` table or `default_thinking` in config.toml
        if let Some(thinking_tbl) = self
            .raw_config
            .extra
            .get("thinking")
            .and_then(|v| v.as_table())
        {
            let mode = thinking_tbl
                .get("mode")
                .and_then(|v| v.as_str())
                .unwrap_or("on");
            if mode.eq_ignore_ascii_case("off") {
                return "off".to_string();
            }
            if let Some(effort) = thinking_tbl.get("effort").and_then(|v| v.as_str())
                && let Some(norm) = normalize_thinking_level(effort)
            {
                return norm;
            }
        }
        let wire_model = self
            .raw_config
            .models
            .get(model_alias)
            .map(|m| m.model.as_str())
            .unwrap_or(model_alias);
        let is_ds_flash = lmcode_llm::providers::is_deepseek_flash_model(wire_model)
            || lmcode_llm::providers::is_deepseek_flash_model(model_alias);
        if let Some(default_on) = self.raw_config.default_thinking {
            return if default_on {
                if is_ds_flash {
                    "low".to_string()
                } else {
                    "high".to_string()
                }
            } else {
                "off".to_string()
            };
        }
        // 3. Smart Claude-Desktop default: DeepSeek Flash models default to `"low"`
        //    to prevent overthinking; other thinking models default to balanced `"medium"`.
        if is_ds_flash {
            "low".to_string()
        } else if self.model_supports_thinking(model_alias) {
            "medium".to_string()
        } else {
            "off".to_string()
        }
    }

    fn create_blank_in_memory_session_with_overrides(
        &self,
        work_dir: &Path,
        model_override: Option<&str>,
        thinking_override: Option<&str>,
        title: Option<String>,
    ) -> Result<lmcode_core::session::Session, lmcode_core::CoreError> {
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let model = match model_override {
            Some(m) if !m.trim().is_empty() && self.raw_config.models.contains_key(m) => {
                m.to_string()
            }
            _ => self.default_model_alias(),
        };
        let thinking = thinking_override
            .and_then(normalize_thinking_level)
            .unwrap_or_else(|| self.default_thinking_level_for_model(&model));
        let state = SessionState {
            id: format!("session_{}", uuid::Uuid::new_v4()),
            work_dir: work_dir.to_string_lossy().replace('\\', "/"),
            model,
            thinking,
            permission: None,
            plan_mode: false,
            desktop_worktree: None,
            title,
            is_custom_title: false,
            forked_from: None,
            created_at: now.clone(),
            updated_at: now,
        };
        self.store.open_in_memory(state, Vec::new())
    }

    fn create_blank_in_memory_session(
        &self,
        work_dir: &Path,
        preserve_active_selection: bool,
    ) -> Result<lmcode_core::session::Session, lmcode_core::CoreError> {
        let active_model = if preserve_active_selection {
            self.active_session().map(|s| s.model_alias.as_str())
        } else {
            None
        };
        let active_thinking = if preserve_active_selection {
            self.active_session().map(|s| s.thinking.as_str())
        } else {
            None
        };
        self.create_blank_in_memory_session_with_overrides(
            work_dir,
            active_model,
            active_thinking,
            None,
        )
    }

    async fn load_any_session(
        &mut self,
        work_dir: &Path,
        id: &str,
    ) -> Option<(lmcode_core::session::Session, Option<Vec<HistoryBubble>>)> {
        if let Ok(session) = self.store.load(work_dir, id) {
            return Some((session, None));
        }
        let store = self.store.clone();
        let all_rust = tokio::task::spawn_blocking(move || store.list_all().unwrap_or_default())
            .await
            .unwrap_or_default();
        if let Some(found) = all_rust.into_iter().find(|s| s.id == id)
            && let Ok(session) = self.store.load(Path::new(&found.work_dir), id)
        {
            return Some((session, None));
        }
        if !self.legacy_sessions.contains_key(id) {
            self.reload_legacy_cache().await;
            let _ = self.merge_cached_sessions().await;
        }
        let meta = self.legacy_sessions.get(id)?.clone();
        let loaded = tokio::task::spawn_blocking(move || load_legacy_session(&meta))
            .await
            .ok()?;
        let session = self
            .store
            .open_in_memory(loaded.state, loaded.messages)
            .ok()?;
        Some((session, Some(loaded.bubbles)))
    }

    fn load_raw_config(&mut self) {
        let path = lmcode_core::config::default_config_path();
        match load_config(Some(&path)) {
            Ok(cfg) => {
                self.raw_config = cfg;
            }
            Err(err) => {
                let _ = self.ev_tx.send(RuntimeEvent::Notice(format!(
                    "配置文件未就绪（可在设置面板中配置 Provider/Model）: {err}"
                )));
                self.raw_config = RawConfig::default();
            }
        }
    }

    fn default_model_alias(&self) -> String {
        if let Some(m) = self.raw_config.default_model.as_deref()
            && !m.trim().is_empty()
        {
            return m.trim().to_string();
        }
        let mut keys: Vec<&String> = self
            .raw_config
            .models
            .iter()
            .filter(|(_, alias)| {
                self.raw_config
                    .providers
                    .get(&alias.provider)
                    .is_some_and(|p| p.enabled != Some(false))
            })
            .map(|(k, _)| k)
            .collect();
        keys.sort();
        keys.first()
            .map(|k| (*k).clone())
            .unwrap_or_else(|| "default".to_string())
    }

    fn available_models(&self) -> Vec<ModelChoice> {
        let mut keys: Vec<&String> = self
            .raw_config
            .models
            .iter()
            .filter(|(_, alias)| {
                self.raw_config
                    .providers
                    .get(&alias.provider)
                    .is_some_and(|p| p.enabled != Some(false))
            })
            .map(|(k, _)| k)
            .collect();
        let default_alias = self.raw_config.default_model.as_deref().unwrap_or("");
        keys.sort_by(|a, b| {
            let a_def = a.as_str() == default_alias;
            let b_def = b.as_str() == default_alias;
            b_def.cmp(&a_def).then_with(|| a.cmp(b))
        });
        keys.into_iter()
            .map(|alias| {
                let label = self
                    .raw_config
                    .models
                    .get(alias)
                    .and_then(|m| m.display_name.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(alias.as_str())
                    .to_string();
                let supports_thinking = self.model_supports_thinking(alias);
                ModelChoice {
                    alias: alias.clone(),
                    label,
                    supports_thinking,
                }
            })
            .collect()
    }

    fn build_system_prompt(&self, work_dir: &Path, skills: &[SkillDefinition]) -> String {
        let rsi_block = crate::services::rsi::RsiService::new().injected_block();
        compose_system_prompt(Some(work_dir), skills, &rsi_block)
    }

    fn collect_mcp_tools_for(&self, work_dir_key: &str) -> Vec<Arc<dyn Tool>> {
        self.mcp_tools_cache
            .get(work_dir_key)
            .cloned()
            .unwrap_or_default()
    }

    fn mcp_statuses_for(&self, work_dir_key: &str) -> Vec<McpServerStatus> {
        self.mcp_statuses_cache
            .get(work_dir_key)
            .cloned()
            .unwrap_or_default()
    }

    fn ensure_mcp_started_for(&mut self, work_dir: &Path, work_dir_key: &str) {
        if self.mcp_pools.contains_key(work_dir_key) || self.mcp_in_flight.contains(work_dir_key) {
            return;
        }
        self.mcp_in_flight.insert(work_dir_key.to_string());
        let key = work_dir_key.to_string();
        let dir = work_dir.to_path_buf();
        let mcp_tx = self.mcp_tx.clone();
        tokio::spawn(async move {
            let (manager, tools, logs) = McpManager::start_all(&dir).await;
            let _ = mcp_tx.send(McpConnectOutcome {
                work_dir_key: key,
                manager,
                tools,
                logs,
            });
        });
    }

    /// Focus an already-live session instantaneously without disturbing any background turns!
    async fn focus_existing_live_session(&mut self, session_id: &str) {
        let seq = self.next_seq();
        let Some(slot) = self.live_sessions.get_mut(session_id) else {
            return;
        };
        slot.last_used_seq = seq;
        let turn_running = slot.is_turn_running();
        let work_dir_key = slot.work_dir_key.clone();
        let skills = slot.skills.clone();

        let (snapshot, history) = if let Ok(agent) = slot.agent.try_lock() {
            let snap = slot.build_snapshot(&agent).await;
            let mut hist = messages_to_bubbles(agent.history());
            if !turn_running {
                append_resumable_notice_if_needed(&mut hist, agent.history());
            }
            (snap, hist)
        } else {
            // Session is mid-turn (holding agent lock): construct accurate cached snapshot
            // without fabricating Manual permission or zeroed token counters.
            let snap = slot.build_cached_snapshot().await;
            (snap, Vec::new())
        };

        self.set_active_session_id(session_id.to_string());
        self.update_remote_status(&snapshot);
        self.prune_idle_live_sessions(session_id).await;

        let mcp_servers = self.mcp_statuses_for(&work_dir_key);
        let sessions = self.merge_cached_sessions().await;
        let _ = self.ev_tx.send(RuntimeEvent::SessionReady {
            snapshot,
            history,
            sessions,
            available_models: self.available_models(),
            skills,
            mcp_servers,
            already_live: true,
            turn_running,
        });
    }

    /// Construct a `LiveSession` slot from a `Session` without switching UI focus.
    async fn build_live_session_slot(
        &mut self,
        session: lmcode_core::session::Session,
        override_bubbles: Option<Vec<HistoryBubble>>,
    ) -> (
        LiveSession,
        SessionSnapshot,
        Vec<HistoryBubble>,
        Vec<McpServerStatus>,
    ) {
        let session_id = session.id().to_string();
        let work_dir = PathBuf::from(&session.state.work_dir);
        let work_dir_key = normalize_project_key(&work_dir.to_string_lossy());
        let chosen_alias = if !session.state.model.is_empty()
            && self.raw_config.models.contains_key(&session.state.model)
        {
            session.state.model.clone()
        } else {
            self.default_model_alias()
        };
        let thinking = normalize_thinking_level(&session.state.thinking)
            .unwrap_or_else(|| self.default_thinking_level_for_model(&chosen_alias));
        let is_blank = session.messages.is_empty();
        let title = session
            .state
            .title
            .clone()
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| "新对话".to_string());

        let goal_path = session.directory().join("goal.json");
        let goal_handle: GoalHandle = Arc::new(Mutex::new(GoalMode::with_path(goal_path)));
        let plan_handle: PlanHandle = Arc::new(Mutex::new(PlanMode::default()));
        if session.state.plan_mode {
            let mut plan = plan_handle.lock().await;
            let _ = plan.enter(&lmcode_core::config::lmcode_home(), false);
        }

        let home = lmcode_core::config::lmcode_home();
        let background = Arc::new(BackgroundTaskManager::new(home.join("tasks")));
        let subagent_log: SubagentLog = Arc::new(std::sync::Mutex::new(Vec::new()));
        let skills = discover_skills(&work_dir);

        let existing_mcp_tools = self.collect_mcp_tools_for(&work_dir_key);
        let mcp_statuses = self.mcp_statuses_for(&work_dir_key);

        let resolved = resolve_model(&self.raw_config, Some(&chosen_alias));
        let (provider_arc, max_ctx, max_out, image_in, video_in, configured): (
            Arc<dyn lmcode_llm::provider::ChatProvider>,
            u64,
            u64,
            bool,
            bool,
            bool,
        ) = match resolved.and_then(|r| {
            let max_ctx = r.max_context_size.unwrap_or(128_000);
            let max_out = r.max_output_size.unwrap_or(8_192);
            let image_in = r.image_in;
            let video_in = r.video_in;
            let cfg = r.into_provider_config();
            create_provider(cfg)
                .map(|p| (p, max_ctx, max_out, image_in, video_in, true))
                .map_err(|e| lmcode_core::CoreError::Config(e.to_string()))
        }) {
            Ok(tuple) => tuple,
            Err(err) => {
                let _ = self.ev_tx.send(RuntimeEvent::Notice(format!(
                    "模型未配置或不可用（{err}），请先在「设置 → 供应商与模型」填写 API Key"
                )));
                (
                    Arc::new(UnconfiguredProvider(err.to_string())),
                    128_000,
                    8_192,
                    true,
                    false,
                    false,
                )
            }
        };

        let (swappable, provider_slot) = SwappableProvider::new(Arc::clone(&provider_arc));
        let swappable_arc: Arc<dyn lmcode_llm::provider::ChatProvider> = Arc::new(swappable);

        let lsp_registry = Arc::new(LspRegistry::default());
        let evidence_snapshot = Arc::new(Mutex::new(String::new()));
        let mut base_tools: Vec<Arc<dyn Tool>> = vec![
            Arc::new(ReadTool),
            Arc::new(WriteTool),
            Arc::new(EditTool),
            Arc::new(MultiEditTool),
            Arc::new(BashTool::with_background(Arc::clone(&background))),
            Arc::new(GrepTool),
            Arc::new(GlobTool),
            Arc::new(ReadGroupTool),
            Arc::new(TodoListTool::new(TodoList::new())),
            Arc::new(TaskListTool::new(Arc::clone(&background))),
            Arc::new(TaskOutputTool::new(Arc::clone(&background))),
            Arc::new(TaskStopTool::new(Arc::clone(&background))),
            Arc::new(FetchUrlTool::new()),
            Arc::new(LspTool::new(Arc::clone(&lsp_registry))),
            Arc::new(SkillTool::new(skills.clone())),
            Arc::new(AskUserQuestionTool::new()),
            Arc::new(EnterPlanModeTool::new(Arc::clone(&plan_handle))),
            Arc::new(ExitPlanModeTool::new(Arc::clone(&plan_handle))),
            Arc::new(CreateGoalTool::new(Arc::clone(&goal_handle))),
            Arc::new(GetGoalTool::new(Arc::clone(&goal_handle))),
            Arc::new(SetGoalBudgetTool::new(Arc::clone(&goal_handle))),
            Arc::new(UpdateGoalTool::with_grader(
                Arc::clone(&goal_handle),
                lmcode_core::tools::goal::GoalGrader {
                    provider: Arc::clone(&swappable_arc),
                    evidence: Arc::clone(&evidence_snapshot),
                },
            )),
            Arc::new(WriteGoalNoteTool::new(Arc::clone(&goal_handle))),
            Arc::new(CronCreateTool::new(Arc::clone(&self.cron_handle))),
            Arc::new(CronListTool::new(Arc::clone(&self.cron_handle))),
            Arc::new(CronDeleteTool::new(Arc::clone(&self.cron_handle))),
        ];
        if let Some(media) = ReadMediaFileTool::new(image_in, video_in) {
            base_tools.push(Arc::new(media));
        }

        if let Some(memo_store) = &self.memo_store {
            base_tools.push(Arc::new(MemoryLookupTool::new(
                Arc::clone(memo_store),
                work_dir.clone(),
                None,
            )));
            base_tools.push(Arc::new(MemoryWriteTool::new(
                Arc::clone(memo_store),
                work_dir.clone(),
                session_id.clone(),
                None,
            )));
            base_tools.push(Arc::new(MemoryEditTool::new(Arc::clone(memo_store))));
            base_tools.push(Arc::new(MemoryConsolidatePlanTool::new(Arc::clone(
                memo_store,
            ))));
            base_tools.push(Arc::new(MemoryConsolidateApplyTool::new(Arc::clone(
                memo_store,
            ))));
        }
        if !existing_mcp_tools.is_empty() {
            base_tools.extend(existing_mcp_tools);
        }

        let system_prompt = self.build_system_prompt(&work_dir, &skills);
        let mut agent = Agent::new(
            Arc::clone(&swappable_arc),
            Vec::new(),
            system_prompt,
            work_dir.clone(),
        );
        agent.attach_provider_slot(provider_slot);
        agent.apply_permission_config(&self.raw_config);
        agent.apply_loop_control_config(&self.raw_config);
        agent.set_computer_use_active(
            self.raw_config
                .computer_use
                .as_ref()
                .is_some_and(|c| c.enabled),
        );
        agent.set_compaction_limits(max_ctx, max_out);
        agent.set_image_in(image_in);
        agent.set_thinking_level(Some(thinking.clone()));
        agent.attach_plan(Arc::clone(&plan_handle));
        agent.attach_goal(Arc::clone(&goal_handle));
        agent.attach_evidence_snapshot(evidence_snapshot);
        agent.attach_cron(Arc::clone(&self.cron_handle));
        if let Some(memo_store) = &self.memo_store {
            agent.attach_memo_store(Arc::clone(memo_store));
        }

        let sub_runner = Arc::new(
            SubagentRunner::new(
                Arc::clone(&swappable_arc),
                base_tools.clone(),
                work_dir.clone(),
            )
            .with_log(Arc::clone(&subagent_log))
            .with_permissions(agent.permission_handle(), Some(Arc::clone(&plan_handle)))
            .with_compaction_limits(max_ctx, max_out),
        );
        base_tools.push(Arc::new(AgentTool::new(Arc::clone(&sub_runner))));
        base_tools.push(Arc::new(WolfPackTool::new(sub_runner)));
        agent.extend_tools(base_tools);

        let has_session_permission_override = session.state.permission.is_some();
        if let Some(perm) = session.state.permission.as_deref() {
            agent.set_permission_mode(parse_permission_mode(perm));
        } else if crate::services::rsi::RsiService::new().yolo_active() {
            // RSI 执行层：RSI 开启且勾选自动批准时，无显式权限覆盖的会话直接 yolo + 全盘沙箱。
            agent.set_permission_mode(PermissionMode::Yolo);
            agent.set_file_sandbox(FileSandboxMode::FullAccess);
        }
        let initial_perm = agent.permission_mode();
        let mut history_bubbles =
            override_bubbles.unwrap_or_else(|| messages_to_bubbles(&session.messages));
        append_resumable_notice_if_needed(&mut history_bubbles, &session.messages);
        let cancel_notify = Arc::new(Notify::new());
        agent.attach_session(session);
        agent.set_cancel_signal(Arc::clone(&cancel_notify));
        let steer_slot = agent.steer_slot();

        let seq = self.next_seq();
        let cached_meta = Arc::new(std::sync::RwLock::new(CachedSessionMeta {
            title: title.clone(),
            permission: initial_perm,
            max_context_tokens: max_ctx,
            context_tokens: agent.current_context_tokens(),
            total_tokens: agent.usage().total.total(),
            llm_steps: agent.usage().llm_steps,
            tool_calls: agent.usage().tool_calls,
        }));
        let desired_thinking = Arc::new(std::sync::RwLock::new(thinking.clone()));
        let slot = LiveSession {
            session_id: session_id.clone(),
            work_dir: work_dir.clone(),
            work_dir_key: work_dir_key.clone(),
            model_alias: chosen_alias,
            thinking,
            desired_thinking,
            pending_thinking: None,
            pending_config_reload: false,
            title,
            custom_title_pending: false,
            is_blank,
            agent_configured: configured,
            has_session_permission_override,
            queued_prompts: VecDeque::new(),
            last_failed_prompt: None,
            deleted: Arc::new(AtomicBool::new(false)),
            cached_meta,
            agent: Arc::new(Mutex::new(agent)),
            steer_slot,
            turn_running: Arc::new(AtomicBool::new(false)),
            cancel_notify,
            approval_slot: Arc::new(Mutex::new(None)),
            question_slot: Arc::new(Mutex::new(None)),
            plan_handle,
            goal_handle,
            lsp_registry,
            background,
            subagent_log,
            skills: skills.clone(),
            pending_mcp_tools: Vec::new(),
            pending_mcp_removals: Vec::new(),
            pending_mcp_removal_names: Vec::new(),
            last_used_seq: seq,
        };

        let snapshot = {
            let guard = slot.agent.lock().await;
            slot.build_snapshot(&guard).await
        };
        self.ensure_mcp_started_for(&work_dir, &work_dir_key);
        (slot, snapshot, history_bubbles, mcp_statuses)
    }

    /// Build a new `LiveSession` for `session`, insert it into `live_sessions`, and focus it.
    /// Existing running sessions remain completely untouched in the background!
    async fn attach_or_focus_session(
        &mut self,
        session: lmcode_core::session::Session,
        override_bubbles: Option<Vec<HistoryBubble>>,
    ) {
        let session_id = session.id().to_string();
        if self.live_sessions.contains_key(&session_id) {
            self.focus_existing_live_session(&session_id).await;
            return;
        }

        let (slot, snapshot, history_bubbles, mcp_statuses) = self
            .build_live_session_slot(session, override_bubbles)
            .await;
        let skills = slot.skills.clone();
        self.update_remote_status(&snapshot);
        self.live_sessions.insert(session_id.clone(), slot);
        self.set_active_session_id(session_id.clone());
        self.prune_idle_live_sessions(&session_id).await;

        let sessions = self.merge_cached_sessions().await;
        let _ = self.ev_tx.send(RuntimeEvent::SessionReady {
            snapshot,
            history: history_bubbles,
            sessions,
            available_models: self.available_models(),
            skills,
            mcp_servers: mcp_statuses,
            already_live: false,
            turn_running: false,
        });
    }

    fn update_remote_status(&self, snap: &SessionSnapshot) {
        if let Ok(mut guard) = self.remote_status.write() {
            guard.model = snap.model.clone();
            guard.session_id = snap.session_id.clone();
            guard.work_dir = snap.work_dir.display().to_string();
        }
    }

    async fn emit_panels_refresh(&self, include_mcp: bool) {
        // Aggregate background tasks & subagents across ALL live sessions so
        // the user sees every parallel task in one place.
        let mut tasks = Vec::new();
        let mut subagents = Vec::new();
        for slot in self.live_sessions.values() {
            tasks.extend(slot.background.list());
            if let Ok(g) = slot.subagent_log.lock() {
                subagents.extend(g.clone());
            }
        }
        let cron_tasks = self.cron_handle.lock().await.list().to_vec();
        let active_key = self
            .active_session()
            .map(|s| s.work_dir_key.clone())
            .unwrap_or_else(|| normalize_project_key(&self.default_work_dir.to_string_lossy()));
        let mcp_servers = if include_mcp {
            Some(self.mcp_statuses_for(&active_key))
        } else {
            None
        };
        let skills = self
            .active_session()
            .map(|s| s.skills.clone())
            .unwrap_or_default();
        let memos = self
            .memo_store
            .as_ref()
            .and_then(|s| s.all().ok())
            .unwrap_or_default();
        let artifacts = list_plan_artifacts();
        let _ = self.ev_tx.send(RuntimeEvent::PanelsRefreshed {
            tasks,
            subagents,
            cron_tasks,
            mcp_servers,
            skills,
            memos,
            artifacts,
        });
    }

    async fn handle_mcp_connected(&mut self, outcome: McpConnectOutcome) {
        self.mcp_in_flight.remove(&outcome.work_dir_key);
        let still_needed = self
            .live_sessions
            .values()
            .any(|slot| slot.work_dir_key == outcome.work_dir_key);
        if !still_needed {
            // Project was evicted before connection finished: drop manager so
            // stdio child processes exit instead of leaking in `mcp_pools`.
            drop(outcome.manager);
            return;
        }
        for (ok, line) in &outcome.logs {
            if !ok {
                let _ = self.ev_tx.send(RuntimeEvent::Notice(line.clone()));
            }
        }
        let statuses = outcome.manager.statuses();
        self.mcp_statuses_cache
            .insert(outcome.work_dir_key.clone(), statuses);
        self.mcp_tools_cache
            .insert(outcome.work_dir_key.clone(), outcome.tools.clone());
        self.mcp_pools.insert(
            outcome.work_dir_key.clone(),
            Arc::new(Mutex::new(outcome.manager)),
        );
        if !outcome.tools.is_empty() {
            for slot in self.live_sessions.values_mut() {
                if slot.work_dir_key != outcome.work_dir_key {
                    continue;
                }
                if !slot.is_turn_running()
                    && let Ok(mut agent) = slot.agent.try_lock()
                {
                    agent.extend_tools(outcome.tools.clone());
                } else {
                    slot.pending_mcp_tools.extend(outcome.tools.clone());
                }
            }
        }
        self.emit_panels_refresh(true).await;
    }

    fn drain_next_queued_prompt(&mut self, session_id: &str) {
        let next = if let Some(slot) = self.live_sessions.get_mut(session_id)
            && !slot.deleted.load(Ordering::SeqCst)
            && !slot.is_turn_running()
            && let Some((text, images)) = slot.queued_prompts.pop_front()
        {
            let was_blank = slot.is_blank;
            slot.is_blank = false;
            Some((text, images, was_blank))
        } else {
            None
        };
        if let Some((text, images, was_blank)) = next {
            self.spawn_turn_for(session_id, text, images, was_blank);
        }
    }

    async fn handle_worker_internal(&mut self, msg: WorkerInternal) {
        match msg {
            WorkerInternal::TurnComplete {
                session_id,
                title,
                snapshot,
                is_blank_after,
                failed_prompt,
            } => {
                let mut pending_reload = false;
                if let Some(slot) = self.live_sessions.get_mut(&session_id)
                    && !slot.deleted.load(Ordering::SeqCst)
                {
                    slot.title = title;
                    slot.is_blank = is_blank_after;
                    slot.custom_title_pending = false;
                    slot.last_failed_prompt = failed_prompt;
                    slot.flush_pending_mcp_tools_if_idle().await;
                    pending_reload = slot.pending_config_reload;
                }
                let final_snap = if pending_reload {
                    if let Some(reloaded_snap) = self.apply_config_reload_to_slot(&session_id).await
                    {
                        let _ = self.ev_tx.send(RuntimeEvent::SnapshotUpdated {
                            session_id: session_id.clone(),
                            snapshot: reloaded_snap.clone(),
                        });
                        reloaded_snap
                    } else {
                        snapshot
                    }
                } else {
                    snapshot
                };
                if session_id == self.active_session_id {
                    self.update_remote_status(&final_snap);
                }
                let sessions = self.merge_cached_sessions().await;
                let _ = self.ev_tx.send(RuntimeEvent::SessionsUpdated(sessions));
                self.emit_panels_refresh(false).await;
                self.drain_next_queued_prompt(&session_id);
            }
            WorkerInternal::CompactComplete {
                session_id,
                snapshot,
                history,
            } => {
                let (skills, wk, pending_reload, queued_entries) =
                    if let Some(slot) = self.live_sessions.get_mut(&session_id) {
                        slot.title = snapshot.title.clone();
                        slot.flush_pending_mcp_tools_if_idle().await;
                        let queued_entries: Vec<(String, Vec<String>)> =
                            slot.queued_prompts.iter().cloned().collect();
                        (
                            slot.skills.clone(),
                            slot.work_dir_key.clone(),
                            slot.pending_config_reload,
                            queued_entries,
                        )
                    } else {
                        (Vec::new(), String::new(), false, Vec::new())
                    };
                let final_snap = if pending_reload {
                    self.apply_config_reload_to_slot(&session_id)
                        .await
                        .unwrap_or(snapshot)
                } else {
                    snapshot
                };
                let sessions = self.merge_cached_sessions().await;
                if session_id == self.active_session_id {
                    self.update_remote_status(&final_snap);
                    let _ = self.ev_tx.send(RuntimeEvent::SessionReady {
                        snapshot: final_snap,
                        history,
                        sessions,
                        available_models: self.available_models(),
                        skills,
                        mcp_servers: self.mcp_statuses_for(&wk),
                        already_live: false,
                        turn_running: false,
                    });
                } else {
                    let _ = self.ev_tx.send(RuntimeEvent::SessionCompacted {
                        session_id: session_id.clone(),
                        snapshot: final_snap,
                        history,
                    });
                    let _ = self.ev_tx.send(RuntimeEvent::SessionsUpdated(sessions));
                }
                // `SessionReady`/`SessionCompacted` replaced the transcript with the
                // compacted history, wiping any optimistic bubbles for prompts queued
                // during compaction — re-emit their user bubbles before draining.
                for (text, images) in queued_entries {
                    let _ = self.ev_tx.send(RuntimeEvent::UserMessage {
                        session_id: session_id.clone(),
                        text,
                        images,
                    });
                }
                self.drain_next_queued_prompt(&session_id);
            }
            WorkerInternal::CompactFailed { session_id } => {
                let mut pending_reload = false;
                if let Some(slot) = self.live_sessions.get_mut(&session_id) {
                    slot.flush_pending_mcp_tools_if_idle().await;
                    pending_reload = slot.pending_config_reload;
                }
                if pending_reload
                    && let Some(reloaded_snap) = self.apply_config_reload_to_slot(&session_id).await
                {
                    self.update_remote_status(&reloaded_snap);
                    let _ = self.ev_tx.send(RuntimeEvent::SnapshotUpdated {
                        session_id: session_id.clone(),
                        snapshot: reloaded_snap,
                    });
                }
                self.drain_next_queued_prompt(&session_id);
            }
            WorkerInternal::McpOpDone {
                work_dir_key,
                name,
                prefix,
                removed_names,
                op,
                result,
                statuses,
                all_tools,
            } => {
                self.mcp_statuses_cache
                    .insert(work_dir_key.clone(), statuses);
                self.mcp_tools_cache.insert(work_dir_key.clone(), all_tools);
                match (op, result) {
                    (McpOpKind::Enable, Ok(tools)) | (McpOpKind::Install, Ok(tools)) => {
                        let new_names: HashSet<&str> = tools.iter().map(|t| t.name()).collect();
                        for slot in self.live_sessions.values_mut() {
                            if slot.work_dir_key != work_dir_key {
                                continue;
                            }
                            slot.pending_mcp_removals.retain(|p| p != &prefix);
                            slot.pending_mcp_removal_names
                                .retain(|n| !new_names.contains(n.as_str()));
                            if !slot.is_turn_running()
                                && let Ok(mut agent) = slot.agent.try_lock()
                            {
                                agent.remove_tools_by_names(&removed_names);
                                agent.remove_tools_by_prefix(&prefix);
                                agent.extend_tools(tools.clone());
                            } else {
                                for rname in &removed_names {
                                    if !new_names.contains(rname.as_str())
                                        && !slot.pending_mcp_removal_names.contains(rname)
                                    {
                                        slot.pending_mcp_removal_names.push(rname.clone());
                                    }
                                }
                                slot.pending_mcp_tools.retain(|t| {
                                    !t.name().starts_with(&prefix)
                                        && !removed_names.iter().any(|r| r == t.name())
                                });
                                slot.pending_mcp_tools.extend(tools.clone());
                            }
                        }
                        let msg = if matches!(op, McpOpKind::Install) {
                            format!("已安装并连接 MCP `{name}`")
                        } else {
                            format!("MCP 服务 `{name}` 已启动")
                        };
                        let _ = self.ev_tx.send(RuntimeEvent::Notice(msg));
                    }
                    (McpOpKind::Disable, Ok(_)) | (McpOpKind::Uninstall, Ok(_)) => {
                        for slot in self.live_sessions.values_mut() {
                            if slot.work_dir_key != work_dir_key {
                                continue;
                            }
                            slot.pending_mcp_tools.retain(|t| {
                                !t.name().starts_with(&prefix)
                                    && !removed_names.iter().any(|r| r == t.name())
                            });
                            if !slot.is_turn_running()
                                && let Ok(mut agent) = slot.agent.try_lock()
                            {
                                agent.remove_tools_by_names(&removed_names);
                                agent.remove_tools_by_prefix(&prefix);
                            } else {
                                if !slot.pending_mcp_removals.contains(&prefix) {
                                    slot.pending_mcp_removals.push(prefix.clone());
                                }
                                for rname in &removed_names {
                                    if !slot.pending_mcp_removal_names.contains(rname) {
                                        slot.pending_mcp_removal_names.push(rname.clone());
                                    }
                                }
                            }
                        }
                        let msg = if matches!(op, McpOpKind::Uninstall) {
                            format!("已卸载 MCP `{name}`")
                        } else {
                            format!("MCP 服务 `{name}` 已停止")
                        };
                        let _ = self.ev_tx.send(RuntimeEvent::Notice(msg));
                    }
                    (op_kind, Err(err)) => {
                        let verb = match op_kind {
                            McpOpKind::Enable => "启动",
                            McpOpKind::Disable => "停止",
                            McpOpKind::Install => "安装",
                            McpOpKind::Uninstall => "卸载",
                        };
                        let _ = self.ev_tx.send(RuntimeEvent::Error(format!(
                            "{verb} MCP `{name}` 失败: {err}"
                        )));
                    }
                }
                self.emit_panels_refresh(true).await;
            }
        }
    }

    async fn run_loop(
        &mut self,
        mut cmd_rx: mpsc::UnboundedReceiver<RuntimeCommand>,
        mut mcp_rx: mpsc::UnboundedReceiver<McpConnectOutcome>,
        mut internal_rx: mpsc::UnboundedReceiver<WorkerInternal>,
    ) {
        loop {
            let cmd = tokio::select! {
                biased;
                Some(outcome) = mcp_rx.recv() => {
                    self.handle_mcp_connected(outcome).await;
                    continue;
                }
                Some(internal) = internal_rx.recv() => {
                    self.handle_worker_internal(internal).await;
                    continue;
                }
                maybe_cmd = cmd_rx.recv() => match maybe_cmd {
                    Some(cmd) => cmd,
                    None => break,
                }
            };

            for slot in self.live_sessions.values_mut() {
                slot.flush_pending_mcp_tools_if_idle().await;
            }

            match cmd {
                RuntimeCommand::Shutdown => {
                    let active_id = self.active_session_id.clone();
                    for slot in self.live_sessions.values() {
                        slot.cancel_notify.notify_waiters();
                        slot.drain_interactive_slots(
                            &self.ev_tx,
                            &self.remote_tx,
                            slot.session_id == active_id,
                        )
                        .await;
                        slot.background.stop_all("Desktop shutting down");
                        slot.lsp_registry.stop_all().await;
                    }
                    self.live_sessions.clear();
                    self.mcp_pools.clear();
                    break;
                }
                RuntimeCommand::RespondApproval { session_id, allow } => {
                    let target_id = session_id.unwrap_or_else(|| self.active_session_id.clone());
                    let is_focused = target_id == self.active_session_id;
                    if let Some(slot) = self.live_sessions.get(&target_id)
                        && let Some(tx) = slot.approval_slot.lock().await.take()
                    {
                        let _ = tx.send(allow);
                    }
                    let _ = self.ev_tx.send(RuntimeEvent::ApprovalResolved {
                        session_id: target_id,
                        allow,
                    });
                    if is_focused {
                        let _ = self.remote_tx.send(
                            serde_json::json!({"type": "approval_resolved", "allow": allow})
                                .to_string(),
                        );
                    }
                }
                RuntimeCommand::RespondQuestion { session_id, answer } => {
                    let target_id = session_id.unwrap_or_else(|| self.active_session_id.clone());
                    if let Some(slot) = self.live_sessions.get(&target_id)
                        && let Some(tx) = slot.question_slot.lock().await.take()
                    {
                        let _ = tx.send(answer);
                    }
                }
                RuntimeCommand::CancelTurn { session_id } => {
                    let target_id = session_id.unwrap_or_else(|| self.active_session_id.clone());
                    let is_focused = target_id == self.active_session_id;
                    if let Some(slot) = self.live_sessions.get_mut(&target_id) {
                        slot.queued_prompts.clear();
                        slot.cancel_notify.notify_waiters();
                        slot.drain_interactive_slots(&self.ev_tx, &self.remote_tx, is_focused)
                            .await;
                    }
                }
                RuntimeCommand::SteerPrompt { session_id, text } => {
                    let sid = session_id.unwrap_or_else(|| self.active_session_id.clone());
                    if let Some(slot) = self.live_sessions.get_mut(&sid) {
                        if slot.is_turn_running() {
                            if slot.steer_slot.submit(&text) {
                                let _ = self.ev_tx.send(RuntimeEvent::Notice(
                                    "已将追加指令插入当前轮次".to_string(),
                                ));
                            } else {
                                slot.queued_prompts.push_back((text, Vec::new()));
                                let _ = self.ev_tx.send(RuntimeEvent::Notice(
                                    "已加入队列，当前操作完成后自动发送".to_string(),
                                ));
                            }
                        } else {
                            let was_blank = slot.is_blank;
                            slot.is_blank = false;
                            self.spawn_turn_for(&sid, text, Vec::new(), was_blank);
                        }
                    }
                }
                RuntimeCommand::SendPrompt {
                    session_id,
                    text,
                    images,
                } => {
                    let sid = session_id.unwrap_or_else(|| self.active_session_id.clone());
                    if let Some(slot) = self.live_sessions.get_mut(&sid) {
                        if slot.is_turn_running() {
                            if images.is_empty() && slot.steer_slot.submit(&text) {
                                let _ = self.ev_tx.send(RuntimeEvent::Notice(
                                    "当前轮次运行中，消息已作为追问插入".to_string(),
                                ));
                            } else {
                                slot.queued_prompts.push_back((text, images));
                                let _ = self.ev_tx.send(RuntimeEvent::Notice(
                                    "已加入队列，当前操作完成后自动发送".to_string(),
                                ));
                            }
                            continue;
                        }
                        let was_blank = slot.is_blank;
                        slot.is_blank = false;
                        self.spawn_turn_for(&sid, text, images, was_blank);
                    } else {
                        let fallback_snap = SessionSnapshot {
                            session_id: sid.clone(),
                            title: String::new(),
                            work_dir: self.active_work_dir(),
                            model: self.default_model_alias(),
                            thinking: "medium".to_string(),
                            permission: PermissionMode::Manual,
                            plan_mode: false,
                            goal: None,
                            max_context_tokens: 128_000,
                            context_tokens: 0,
                            total_tokens: 0,
                            llm_steps: 0,
                            tool_calls: 0,
                        };
                        let _ = self.ev_tx.send(RuntimeEvent::TurnError {
                            session_id: sid.clone(),
                            message: "目标会话已关闭或正在切换，消息未发送".to_string(),
                            resumable: false,
                        });
                        let _ = self.ev_tx.send(RuntimeEvent::TurnFinished {
                            session_id: sid,
                            steps: 0,
                            interrupted: true,
                            hit_step_limit: false,
                            preserved_progress: false,
                            snapshot: fallback_snap,
                        });
                    }
                }
                RuntimeCommand::ResumeTurn { session_id } => {
                    let sid = session_id.unwrap_or_else(|| self.active_session_id.clone());
                    if self
                        .live_sessions
                        .get(&sid)
                        .is_some_and(LiveSession::is_turn_running)
                    {
                        let _ = self
                            .ev_tx
                            .send(RuntimeEvent::Notice("当前会话正在执行中".to_string()));
                        continue;
                    }
                    enum ResumePlan {
                        ContinueFromHistory,
                        ReplayFailed(String, Vec<String>, bool),
                        NothingToResume,
                    }
                    let plan = if let Some(slot) = self.live_sessions.get_mut(&sid) {
                        let has_history = !slot.agent.lock().await.history().is_empty();
                        if has_history {
                            slot.last_failed_prompt = None;
                            slot.is_blank = false;
                            ResumePlan::ContinueFromHistory
                        } else if let Some((prompt_text, prompt_imgs)) =
                            slot.last_failed_prompt.take()
                        {
                            slot.is_blank = false;
                            ResumePlan::ReplayFailed(prompt_text, prompt_imgs, true)
                        } else {
                            ResumePlan::NothingToResume
                        }
                    } else {
                        ResumePlan::NothingToResume
                    };
                    match plan {
                        ResumePlan::ContinueFromHistory => {
                            self.spawn_resume_turn_for(&sid);
                        }
                        ResumePlan::ReplayFailed(prompt_text, prompt_imgs, was_blank) => {
                            self.spawn_turn_for(&sid, prompt_text, prompt_imgs, was_blank);
                        }
                        ResumePlan::NothingToResume => {
                            let _ = self.ev_tx.send(RuntimeEvent::Notice(
                                "没有可从断点继续的任务进度".to_string(),
                            ));
                        }
                    }
                }
                RuntimeCommand::Regenerate { session_id } => {
                    let sid = session_id.unwrap_or_else(|| self.active_session_id.clone());
                    if self
                        .live_sessions
                        .get(&sid)
                        .is_some_and(LiveSession::is_turn_running)
                    {
                        let _ = self.ev_tx.send(RuntimeEvent::Notice(
                            "当前会话正在执行中，请稍后再重新生成".to_string(),
                        ));
                        continue;
                    }
                    let regen = if let Some(slot) = self.live_sessions.get_mut(&sid) {
                        let mut agent = slot.agent.lock().await;
                        if let Some((prompt_text, prompt_imgs)) = slot.last_failed_prompt.take() {
                            // The previous attempt already rolled back in `Agent`; replay it
                            // directly without undoing an earlier committed turn.
                            let snap = slot.build_snapshot(&agent).await;
                            let history = messages_to_bubbles(agent.history());
                            let was_blank = agent.history().is_empty();
                            slot.is_blank = false;
                            Some((
                                prompt_text,
                                prompt_imgs,
                                snap,
                                history,
                                slot.skills.clone(),
                                slot.work_dir_key.clone(),
                                was_blank,
                            ))
                        } else {
                            let last_prompt = agent
                                .history()
                                .iter()
                                .rev()
                                .find(|m| m.is_real_user_prompt())
                                .map(|m| {
                                    let txt = m.text();
                                    let imgs: Vec<String> = m
                                        .content
                                        .iter()
                                        .filter_map(|p| match p {
                                            ContentPart::ImageUrl { image_url } => {
                                                Some(image_url.url.clone())
                                            }
                                            _ => None,
                                        })
                                        .collect();
                                    (txt, imgs)
                                });
                            if let Some((prompt_text, prompt_imgs)) = last_prompt {
                                agent.undo(1);
                                let _ = agent.save_session();
                                let snap = slot.build_snapshot(&agent).await;
                                let history = messages_to_bubbles(agent.history());
                                let was_blank = agent.history().is_empty();
                                slot.is_blank = false;
                                Some((
                                    prompt_text,
                                    prompt_imgs,
                                    snap,
                                    history,
                                    slot.skills.clone(),
                                    slot.work_dir_key.clone(),
                                    was_blank,
                                ))
                            } else {
                                None
                            }
                        }
                    } else {
                        None
                    };
                    if let Some((prompt_text, prompt_imgs, snap, history, skills, wk, was_blank)) =
                        regen
                    {
                        if sid == self.active_session_id {
                            let sessions = self.merge_cached_sessions().await;
                            let _ = self.ev_tx.send(RuntimeEvent::SessionReady {
                                snapshot: snap,
                                history,
                                sessions,
                                available_models: self.available_models(),
                                skills,
                                mcp_servers: self.mcp_statuses_for(&wk),
                                already_live: false,
                                turn_running: false,
                            });
                        }
                        let _ = self.ev_tx.send(RuntimeEvent::UserMessage {
                            session_id: sid.clone(),
                            text: prompt_text.clone(),
                            images: prompt_imgs.clone(),
                        });
                        self.spawn_turn_for(&sid, prompt_text, prompt_imgs, was_blank);
                    } else {
                        let _ = self.ev_tx.send(RuntimeEvent::Notice(
                            "没有可重新生成的上一轮对话".to_string(),
                        ));
                    }
                }
                RuntimeCommand::EditResend {
                    session_id,
                    undo_count,
                    text,
                } => {
                    let sid = session_id.unwrap_or_else(|| self.active_session_id.clone());
                    let trimmed = text.trim().to_string();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if self
                        .live_sessions
                        .get(&sid)
                        .is_some_and(LiveSession::is_turn_running)
                    {
                        let _ = self.ev_tx.send(RuntimeEvent::Notice(
                            "当前会话正在执行中，请先停止再编辑重发".to_string(),
                        ));
                        continue;
                    }
                    let edited = if let Some(slot) = self.live_sessions.get_mut(&sid) {
                        slot.last_failed_prompt = None;
                        let mut agent = slot.agent.lock().await;
                        if undo_count > 0 {
                            agent.undo(undo_count);
                            let _ = agent.save_session();
                        }
                        let snap = slot.build_snapshot(&agent).await;
                        let history = messages_to_bubbles(agent.history());
                        let was_blank = agent.history().is_empty();
                        slot.is_blank = false;
                        Some((
                            snap,
                            history,
                            slot.skills.clone(),
                            slot.work_dir_key.clone(),
                            was_blank,
                        ))
                    } else {
                        None
                    };
                    if let Some((snap, history, skills, wk, was_blank)) = edited {
                        if sid == self.active_session_id {
                            let sessions = self.merge_cached_sessions().await;
                            let _ = self.ev_tx.send(RuntimeEvent::SessionReady {
                                snapshot: snap,
                                history,
                                sessions,
                                available_models: self.available_models(),
                                skills,
                                mcp_servers: self.mcp_statuses_for(&wk),
                                already_live: false,
                                turn_running: false,
                            });
                        }
                        let _ = self.ev_tx.send(RuntimeEvent::UserMessage {
                            session_id: sid.clone(),
                            text: trimmed.clone(),
                            images: Vec::new(),
                        });
                        self.spawn_turn_for(&sid, trimmed, Vec::new(), was_blank);
                    }
                }
                RuntimeCommand::RemotePrompt { text } => {
                    let sid = self.active_session_id.clone();
                    if let Some(slot) = self.live_sessions.get_mut(&sid) {
                        if slot.is_turn_running() {
                            let _ = self.ev_tx.send(RuntimeEvent::UserMessage {
                                session_id: sid.clone(),
                                text: text.clone(),
                                images: Vec::new(),
                            });
                            if slot.steer_slot.submit(&text) {
                                let _ = self.ev_tx.send(RuntimeEvent::Notice(
                                    "远程追问已插入当前轮次".to_string(),
                                ));
                            } else {
                                slot.queued_prompts.push_back((text, Vec::new()));
                                let _ = self.ev_tx.send(RuntimeEvent::Notice(
                                    "远程消息已加入队列，当前操作完成后自动发送".to_string(),
                                ));
                            }
                            continue;
                        }
                        let _ = self.ev_tx.send(RuntimeEvent::UserMessage {
                            session_id: sid.clone(),
                            text: text.clone(),
                            images: Vec::new(),
                        });
                        let was_blank = slot.is_blank;
                        slot.is_blank = false;
                        self.spawn_turn_for(&sid, text, Vec::new(), was_blank);
                    }
                }
                RuntimeCommand::NewSession { work_dir } => {
                    let preserve_selection = self
                        .active_session()
                        .is_some_and(|s| s.is_blank && !s.is_turn_running());
                    self.load_raw_config();
                    match self.create_blank_in_memory_session(&work_dir, preserve_selection) {
                        Ok(session) => self.attach_or_focus_session(session, None).await,
                        Err(err) => {
                            let _ = self
                                .ev_tx
                                .send(RuntimeEvent::Error(format!("新建会话失败: {err}")));
                        }
                    }
                }
                RuntimeCommand::ResumeSession {
                    work_dir,
                    session_id,
                } => {
                    if self.live_sessions.contains_key(&session_id) {
                        self.focus_existing_live_session(&session_id).await;
                        continue;
                    }
                    self.load_raw_config();
                    match self.load_any_session(&work_dir, &session_id).await {
                        Some((session, override_bubbles)) => {
                            self.attach_or_focus_session(session, override_bubbles)
                                .await;
                        }
                        None => {
                            let _ = self
                                .ev_tx
                                .send(RuntimeEvent::Error(format!("未找到会话 {session_id}")));
                        }
                    }
                }
                RuntimeCommand::DeleteSession {
                    work_dir,
                    session_id,
                } => {
                    let was_active = self.active_session_id == session_id;
                    let preserved = self.live_sessions.get(&session_id).map(|s| {
                        (
                            s.work_dir.clone(),
                            s.model_alias.clone(),
                            s.thinking.clone(),
                        )
                    });
                    if let Some(slot) = self.live_sessions.remove(&session_id) {
                        slot.deleted.store(true, Ordering::SeqCst);
                        slot.cancel_notify.notify_waiters();
                        slot.drain_interactive_slots(&self.ev_tx, &self.remote_tx, was_active)
                            .await;
                        slot.background.stop_all("Session deleted");
                        slot.lsp_registry.stop_all().await;
                    }
                    let mut deleted = self.store.delete(&work_dir, &session_id).is_ok();
                    if let Some(meta) = self.legacy_sessions.remove(&session_id) {
                        match delete_legacy_session(&meta.dir, &session_id) {
                            Ok(()) => {
                                deleted = true;
                                if let Ok(mut guard) = self.cached_legacy.write() {
                                    guard.retain(|m| m.state.id != session_id);
                                }
                            }
                            Err(err) => {
                                let _ = self.ev_tx.send(RuntimeEvent::Error(err));
                                deleted = false;
                            }
                        }
                    }
                    if deleted || was_active {
                        if was_active {
                            let (dir, model_opt, thinking_opt) = match preserved {
                                Some((d, m, t)) => (d, Some(m), Some(t)),
                                None => (self.active_work_dir(), None, None),
                            };
                            if let Ok(session) = self.create_blank_in_memory_session_with_overrides(
                                &dir,
                                model_opt.as_deref(),
                                thinking_opt.as_deref(),
                                None,
                            ) {
                                self.attach_or_focus_session(session, None).await;
                            }
                        } else {
                            let sessions = self.merge_cached_sessions().await;
                            let _ = self.ev_tx.send(RuntimeEvent::SessionsUpdated(sessions));
                        }
                    }
                }
                RuntimeCommand::RenameSession {
                    work_dir,
                    session_id,
                    title,
                } => {
                    let trimmed = title.trim().to_string();
                    if trimmed.is_empty() {
                        let _ = self
                            .ev_tx
                            .send(RuntimeEvent::Error("会话标题不能为空".to_string()));
                        continue;
                    }
                    if self
                        .live_sessions
                        .get(&session_id)
                        .is_some_and(LiveSession::is_turn_running)
                    {
                        let _ = self.ev_tx.send(RuntimeEvent::Notice(
                            "该会话正在执行中，请稍后再重命名".to_string(),
                        ));
                        continue;
                    }
                    let is_live_in_mem = self.live_sessions.contains_key(&session_id);
                    let disk_res =
                        if let Some(meta) = self.legacy_sessions.get(&session_id).cloned() {
                            let _ = self.store.rename(&work_dir, &session_id, &trimmed);
                            rename_legacy_session(&meta.dir, &trimmed)
                        } else {
                            self.store
                                .rename(&work_dir, &session_id, &trimmed)
                                .map_err(|e| e.to_string())
                        };
                    if disk_res.is_ok() || is_live_in_mem {
                        if let Ok(mut guard) = self.cached_legacy.write()
                            && let Some(item) = guard.iter_mut().find(|m| m.state.id == session_id)
                        {
                            item.state.title = Some(trimmed.clone());
                            item.state.is_custom_title = true;
                        }
                        if let Some(slot) = self.live_sessions.get_mut(&session_id) {
                            slot.title = trimmed.clone();
                            if let Ok(mut meta) = slot.cached_meta.write() {
                                meta.title = trimmed.clone();
                            }
                            let mut agent = slot.agent.lock().await;
                            if slot.is_blank {
                                slot.custom_title_pending = true;
                            } else {
                                let _ = agent.rename_session(&trimmed);
                            }
                            let mut snap = slot.build_snapshot(&agent).await;
                            snap.title = trimmed.clone();
                            let _ = self.ev_tx.send(RuntimeEvent::SnapshotUpdated {
                                session_id: session_id.clone(),
                                snapshot: snap,
                            });
                        }
                        let sessions = self.merge_cached_sessions().await;
                        let _ = self.ev_tx.send(RuntimeEvent::SessionsUpdated(sessions));
                    } else if let Err(err) = disk_res {
                        let _ = self
                            .ev_tx
                            .send(RuntimeEvent::Error(format!("重命名失败: {err}")));
                    }
                }
                RuntimeCommand::ForkIntoWorktree {
                    target_work_dir,
                    branch,
                } => {
                    if self.reject_if_active_running("分叉会话到工作树") {
                        continue;
                    }
                    let Some(slot) = self.active_session() else {
                        continue;
                    };
                    let src_work_dir = slot.work_dir.clone();
                    let source_id = {
                        let mut agent = slot.agent.lock().await;
                        let _ = agent.save_session();
                        agent.session_id().map(str::to_string)
                    };
                    let Some(source_id) = source_id else {
                        continue;
                    };
                    let new_id = format!("session_{}", uuid::Uuid::new_v4());
                    let wt = DesktopWorktree {
                        branch: branch.clone(),
                        path: target_work_dir.display().to_string(),
                        source_session_id: source_id.clone(),
                    };
                    match self.store.fork_into(
                        &src_work_dir,
                        &source_id,
                        &target_work_dir,
                        &new_id,
                        Some(&format!("Worktree: {branch}")),
                        Some(wt),
                    ) {
                        Ok(session) => {
                            let _ = self
                                .ev_tx
                                .send(RuntimeEvent::Notice(format!("已分叉会话到工作树 {branch}")));
                            self.attach_or_focus_session(session, None).await;
                        }
                        Err(err) => {
                            let _ = self
                                .ev_tx
                                .send(RuntimeEvent::Error(format!("工作树切换失败: {err}")));
                        }
                    }
                }
                RuntimeCommand::ExportSession { output_path } => {
                    if self.reject_if_active_running("导出会话") {
                        continue;
                    }
                    let Some(slot) = self.active_session() else {
                        continue;
                    };
                    let work_dir = slot.work_dir.clone();
                    let (sid, history) = {
                        let mut agent = slot.agent.lock().await;
                        let _ = agent.save_session();
                        let sid = agent.session_id().unwrap_or("session").to_string();
                        let history = agent.history().to_vec();
                        (sid, history)
                    };
                    let out_path = output_path.clone();
                    let ev_tx = self.ev_tx.clone();
                    tokio::spawn(async move {
                        let res = tokio::task::spawn_blocking(move || {
                            lmcode_app_server::write_session_archive(
                                &work_dir, &sid, &history, &out_path, false,
                            )
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()));
                        match res {
                            Ok(()) => {
                                let _ = ev_tx.send(RuntimeEvent::Notice(format!(
                                    "会话已导出到 {}",
                                    output_path.display()
                                )));
                            }
                            Err(err) => {
                                let _ =
                                    ev_tx.send(RuntimeEvent::Error(format!("导出会话失败: {err}")));
                            }
                        }
                    });
                }
                RuntimeCommand::SwitchModel { alias } => {
                    if self.reject_if_active_running("切换模型") {
                        continue;
                    }
                    self.load_raw_config();
                    let sid = self.active_session_id.clone();
                    let resolved = resolve_model(&self.raw_config, Some(&alias)).and_then(|r| {
                        let max_ctx = r.max_context_size.unwrap_or(128_000);
                        let max_out = r.max_output_size.unwrap_or(8_192);
                        let image_in = r.image_in;
                        let video_in = r.video_in;
                        let cfg = r.into_provider_config();
                        create_provider(cfg)
                            .map(|p| (p, max_ctx, max_out, image_in, video_in))
                            .map_err(|e| lmcode_core::CoreError::Config(e.to_string()))
                    });
                    match resolved {
                        Ok((provider, max_ctx, max_out, image_in, video_in)) => {
                            let snap_opt = if let Some(slot) = self.live_sessions.get_mut(&sid) {
                                slot.model_alias = alias.clone();
                                slot.agent_configured = true;
                                if let Ok(mut meta) = slot.cached_meta.write() {
                                    meta.max_context_tokens = max_ctx;
                                }
                                let mut agent = slot.agent.lock().await;
                                agent.set_provider(provider);
                                agent.set_compaction_limits(max_ctx, max_out);
                                agent.set_image_in(image_in);
                                agent.set_thinking_level(Some(slot.thinking.clone()));
                                agent.remove_tools_by_prefix("ReadMediaFile");
                                if let Some(media) = ReadMediaFileTool::new(image_in, video_in) {
                                    agent.extend_tools(vec![Arc::new(media)]);
                                }
                                if !slot.is_blank {
                                    let _ = agent.persist_model(&alias);
                                }
                                Some(slot.build_snapshot(&agent).await)
                            } else {
                                None
                            };
                            if let Some(snap) = snap_opt {
                                self.update_remote_status(&snap);
                                let _ = self.ev_tx.send(RuntimeEvent::SnapshotUpdated {
                                    session_id: sid,
                                    snapshot: snap,
                                });
                            }
                        }
                        Err(err) => {
                            let _ = self
                                .ev_tx
                                .send(RuntimeEvent::Error(format!("切换模型失败: {err}")));
                        }
                    }
                }
                RuntimeCommand::SetThinking { level } => {
                    let norm =
                        normalize_thinking_level(&level).unwrap_or_else(|| "off".to_string());
                    self.preferred_thinking = Some(norm.clone());
                    let sid = self.active_session_id.clone();
                    if let Some(slot) = self.live_sessions.get_mut(&sid) {
                        slot.thinking = norm.clone();
                        if let Ok(mut guard) = slot.desired_thinking.write() {
                            *guard = norm.clone();
                        }
                        if slot.is_turn_running() {
                            slot.pending_thinking = Some(norm);
                            let snap = slot.build_cached_snapshot().await;
                            let _ = self.ev_tx.send(RuntimeEvent::SnapshotUpdated {
                                session_id: sid,
                                snapshot: snap,
                            });
                            let _ = self.ev_tx.send(RuntimeEvent::Notice(
                                "思考强度已更新，将在下一轮生效".to_string(),
                            ));
                        } else {
                            slot.pending_thinking = None;
                            let mut agent = slot.agent.lock().await;
                            agent.set_thinking_level(Some(norm.clone()));
                            if !slot.is_blank {
                                let _ = agent.persist_thinking(&norm);
                            }
                            let snap = slot.build_snapshot(&agent).await;
                            let _ = self.ev_tx.send(RuntimeEvent::SnapshotUpdated {
                                session_id: sid,
                                snapshot: snap,
                            });
                        }
                    }
                }
                RuntimeCommand::SetPermission { mode } => {
                    if self.reject_if_active_running("切换权限模式") {
                        continue;
                    }
                    let sid = self.active_session_id.clone();
                    if let Some(slot) = self.live_sessions.get_mut(&sid) {
                        slot.has_session_permission_override = true;
                        let mut agent = slot.agent.lock().await;
                        agent.set_permission_mode(mode);
                        if !slot.is_blank {
                            let label = match mode {
                                PermissionMode::Manual => "manual",
                                PermissionMode::Auto => "auto",
                                PermissionMode::Yolo => "yolo",
                            };
                            let _ = agent.persist_permission(label);
                        }
                        let snap = slot.build_snapshot(&agent).await;
                        let _ = self.ev_tx.send(RuntimeEvent::SnapshotUpdated {
                            session_id: sid,
                            snapshot: snap,
                        });
                    }
                }
                RuntimeCommand::SetPlanMode { enabled } => {
                    if self.reject_if_active_running("切换 Plan 模式") {
                        continue;
                    }
                    let sid = self.active_session_id.clone();
                    if let Some(slot) = self.live_sessions.get(&sid) {
                        {
                            let mut plan = slot.plan_handle.lock().await;
                            if enabled && !plan.is_active() {
                                let _ = plan.enter(&lmcode_core::config::lmcode_home(), false);
                            } else if !enabled && plan.is_active() {
                                plan.exit();
                            }
                        }
                        let mut agent = slot.agent.lock().await;
                        if !slot.is_blank {
                            let _ = agent.persist_plan_mode(enabled);
                        }
                        let snap = slot.build_snapshot(&agent).await;
                        let _ = self.ev_tx.send(RuntimeEvent::SnapshotUpdated {
                            session_id: sid,
                            snapshot: snap,
                        });
                    }
                }
                RuntimeCommand::CreateGoal { objective, replace } => {
                    if self.reject_if_active_running("设置长期目标") {
                        continue;
                    }
                    let sid = self.active_session_id.clone();
                    if let Some(slot) = self.live_sessions.get(&sid) {
                        let res = slot
                            .goal_handle
                            .lock()
                            .await
                            .create(&objective, None, replace);
                        match res {
                            Ok(_) => {
                                let agent = slot.agent.lock().await;
                                let snap = slot.build_snapshot(&agent).await;
                                let _ = self.ev_tx.send(RuntimeEvent::SnapshotUpdated {
                                    session_id: sid,
                                    snapshot: snap,
                                });
                            }
                            Err(err) => {
                                let _ = self
                                    .ev_tx
                                    .send(RuntimeEvent::Error(format!("创建目标失败: {err}")));
                            }
                        }
                    }
                }
                RuntimeCommand::UpdateGoalStatus { status } => {
                    if self.reject_if_active_running("更新目标状态") {
                        continue;
                    }
                    let sid = self.active_session_id.clone();
                    if let Some(slot) = self.live_sessions.get(&sid) {
                        let _ = slot.goal_handle.lock().await.update_status(status, None);
                        let agent = slot.agent.lock().await;
                        let snap = slot.build_snapshot(&agent).await;
                        let _ = self.ev_tx.send(RuntimeEvent::SnapshotUpdated {
                            session_id: sid,
                            snapshot: snap,
                        });
                    }
                }
                RuntimeCommand::CancelGoal => {
                    if self.reject_if_active_running("取消目标") {
                        continue;
                    }
                    let sid = self.active_session_id.clone();
                    if let Some(slot) = self.live_sessions.get(&sid) {
                        slot.goal_handle.lock().await.clear();
                        let agent = slot.agent.lock().await;
                        let snap = slot.build_snapshot(&agent).await;
                        let _ = self.ev_tx.send(RuntimeEvent::SnapshotUpdated {
                            session_id: sid,
                            snapshot: snap,
                        });
                    }
                }
                RuntimeCommand::Compact { instruction } => {
                    if self.reject_if_active_running("压缩上下文") {
                        continue;
                    }
                    let sid = self.active_session_id.clone();
                    self.spawn_compact_for(&sid, instruction);
                }
                RuntimeCommand::Undo { count } => {
                    if self.reject_if_active_running("撤销对话") {
                        continue;
                    }
                    let sid = self.active_session_id.clone();
                    let undo_res = if let Some(slot) = self.live_sessions.get_mut(&sid) {
                        slot.last_failed_prompt = None;
                        let mut agent = slot.agent.lock().await;
                        let before = agent.history().len();
                        agent.undo(count);
                        let after = agent.history().len();
                        if after == before {
                            None
                        } else {
                            let _ = agent.save_session();
                            let snap = slot.build_snapshot(&agent).await;
                            let history = messages_to_bubbles(agent.history());
                            slot.is_blank = agent.history().is_empty();
                            Some((
                                snap,
                                history,
                                slot.skills.clone(),
                                slot.work_dir_key.clone(),
                            ))
                        }
                    } else {
                        None
                    };
                    if let Some((snap, history, skills, wk)) = undo_res {
                        let sessions = self.merge_cached_sessions().await;
                        let _ = self.ev_tx.send(RuntimeEvent::SessionReady {
                            snapshot: snap,
                            history,
                            sessions,
                            available_models: self.available_models(),
                            skills,
                            mcp_servers: self.mcp_statuses_for(&wk),
                            already_live: false,
                            turn_running: false,
                        });
                        let _ = self
                            .ev_tx
                            .send(RuntimeEvent::Notice("已撤销最近一轮对话".to_string()));
                    } else {
                        let _ = self
                            .ev_tx
                            .send(RuntimeEvent::Notice("当前没有可撤销的对话轮次".to_string()));
                    }
                }
                RuntimeCommand::ReloadConfig => {
                    self.load_raw_config();
                    self.reload_legacy_cache().await;
                    let models = self.available_models();
                    let _ = self
                        .ev_tx
                        .send(RuntimeEvent::AvailableModelsUpdated(models));

                    let active_id = self.active_session_id.clone();
                    let mut active_snap: Option<SessionSnapshot> = None;
                    let mut any_running = false;
                    let all_sids: Vec<String> = self.live_sessions.keys().cloned().collect();
                    for sid in all_sids {
                        if let Some(slot) = self.live_sessions.get_mut(&sid)
                            && slot.is_turn_running()
                        {
                            slot.pending_config_reload = true;
                            any_running = true;
                            continue;
                        }
                        if let Some(snap) = self.apply_config_reload_to_slot(&sid).await
                            && sid == active_id
                        {
                            active_snap = Some(snap);
                        }
                    }

                    if let Some(snap) = active_snap {
                        self.update_remote_status(&snap);
                        let _ = self.ev_tx.send(RuntimeEvent::SnapshotUpdated {
                            session_id: active_id,
                            snapshot: snap,
                        });
                    }
                    self.emit_panels_refresh(false).await;
                    let msg = if any_running {
                        "配置已保存（空闲会话已热重载，运行中会话将在本轮结束后自动生效）"
                    } else {
                        "配置、AGENTS.md 与技能已热重载并生效"
                    };
                    let _ = self.ev_tx.send(RuntimeEvent::Notice(msg.to_string()));
                }
                RuntimeCommand::RefreshAllPanels => {
                    self.emit_panels_refresh(true).await;
                }
                RuntimeCommand::RsiProbeAll => {
                    let tx = self.ev_tx.clone();
                    let config = self.raw_config.clone();
                    tokio::spawn(async move {
                        let results = crate::services::rsi::probe_all_models(&config).await;
                        let _ = tx.send(RuntimeEvent::RsiProbeDone(results));
                    });
                }
                RuntimeCommand::StopBackgroundTask { task_id } => {
                    let mut stopped = false;
                    let mut last_err = None;
                    for slot in self.live_sessions.values() {
                        match slot.background.stop(&task_id, "用户在桌面端停止") {
                            Ok(_) => {
                                stopped = true;
                                break;
                            }
                            Err(err) => last_err = Some(err),
                        }
                    }
                    if stopped {
                        let _ = self
                            .ev_tx
                            .send(RuntimeEvent::Notice(format!("已停止后台任务 {task_id}")));
                        self.emit_panels_refresh(false).await;
                    } else if let Some(err) = last_err {
                        let _ = self.ev_tx.send(RuntimeEvent::Error(err));
                    }
                }
                RuntimeCommand::CreateCronTask {
                    cron,
                    prompt,
                    recurring,
                } => {
                    let res = self.cron_handle.lock().await.add(&cron, &prompt, recurring);
                    match res {
                        Ok(task) => {
                            let _ = self.ev_tx.send(RuntimeEvent::Notice(format!(
                                "已创建定时任务 {} ({})",
                                task.id, task.cron
                            )));
                            self.emit_panels_refresh(false).await;
                        }
                        Err(err) => {
                            let _ = self
                                .ev_tx
                                .send(RuntimeEvent::Error(format!("创建定时任务失败: {err}")));
                        }
                    }
                }
                RuntimeCommand::DeleteCronTask { id } => {
                    let _ = self.cron_handle.lock().await.remove(&id);
                    self.emit_panels_refresh(false).await;
                }
                RuntimeCommand::McpToggle { name, enable } => {
                    let active_key = self
                        .active_session()
                        .map(|s| s.work_dir_key.clone())
                        .unwrap_or_else(|| {
                            normalize_project_key(&self.default_work_dir.to_string_lossy())
                        });
                    let prefix = format!("mcp__{}__", lmcode_mcp::sanitize_name_part(&name));
                    if let Some(mgr_arc) = self.mcp_pools.get(&active_key).cloned() {
                        let internal_tx = self.internal_tx.clone();
                        tokio::spawn(async move {
                            let mut mgr = mgr_arc.lock().await;
                            let removed_names: Vec<String> = mgr
                                .tools_for(&name)
                                .into_iter()
                                .map(|t| t.name().to_string())
                                .collect();
                            let (op, result) = if enable {
                                (
                                    McpOpKind::Enable,
                                    mgr.enable(&name).await.map_err(|e| e.to_string()),
                                )
                            } else {
                                let res = mgr
                                    .disable(&name)
                                    .await
                                    .map(|()| Vec::new())
                                    .map_err(|e| e.to_string());
                                (McpOpKind::Disable, res)
                            };
                            let statuses = mgr.statuses();
                            let mut all_tools = Vec::new();
                            for st in &statuses {
                                all_tools.extend(mgr.tools_for(&st.name));
                            }
                            let _ = internal_tx.send(WorkerInternal::McpOpDone {
                                work_dir_key: active_key,
                                name,
                                prefix,
                                removed_names,
                                op,
                                result,
                                statuses,
                                all_tools,
                            });
                        });
                    } else {
                        let _ = self.ev_tx.send(RuntimeEvent::Notice(
                            "MCP 正在初始化，请稍候重试".to_string(),
                        ));
                    }
                }
                RuntimeCommand::McpInstall { name, config_json } => {
                    let active_key = self
                        .active_session()
                        .map(|s| s.work_dir_key.clone())
                        .unwrap_or_else(|| {
                            normalize_project_key(&self.default_work_dir.to_string_lossy())
                        });
                    let prefix = format!("mcp__{}__", lmcode_mcp::sanitize_name_part(&name));
                    if let Some(mgr_arc) = self.mcp_pools.get(&active_key).cloned() {
                        let internal_tx = self.internal_tx.clone();
                        tokio::spawn(async move {
                            let mut mgr = mgr_arc.lock().await;
                            let removed_names: Vec<String> = mgr
                                .tools_for(&name)
                                .into_iter()
                                .map(|t| t.name().to_string())
                                .collect();
                            let result = match mgr.install(&name, &config_json).await {
                                Ok(()) => Ok(mgr.tools_for(&name)),
                                Err(err) => Err(err.to_string()),
                            };
                            let statuses = mgr.statuses();
                            let mut all_tools = Vec::new();
                            for st in &statuses {
                                all_tools.extend(mgr.tools_for(&st.name));
                            }
                            let _ = internal_tx.send(WorkerInternal::McpOpDone {
                                work_dir_key: active_key,
                                name,
                                prefix,
                                removed_names,
                                op: McpOpKind::Install,
                                result,
                                statuses,
                                all_tools,
                            });
                        });
                    } else {
                        let _ = self.ev_tx.send(RuntimeEvent::Notice(
                            "MCP 正在初始化，请稍候重试".to_string(),
                        ));
                    }
                }
                RuntimeCommand::McpUninstall { name } => {
                    let active_key = self
                        .active_session()
                        .map(|s| s.work_dir_key.clone())
                        .unwrap_or_else(|| {
                            normalize_project_key(&self.default_work_dir.to_string_lossy())
                        });
                    let prefix = format!("mcp__{}__", lmcode_mcp::sanitize_name_part(&name));
                    if let Some(mgr_arc) = self.mcp_pools.get(&active_key).cloned() {
                        let internal_tx = self.internal_tx.clone();
                        tokio::spawn(async move {
                            let mut mgr = mgr_arc.lock().await;
                            let removed_names: Vec<String> = mgr
                                .tools_for(&name)
                                .into_iter()
                                .map(|t| t.name().to_string())
                                .collect();
                            let result = mgr
                                .uninstall(&name)
                                .await
                                .map(|_| Vec::new())
                                .map_err(|e| e.to_string());
                            let statuses = mgr.statuses();
                            let mut all_tools = Vec::new();
                            for st in &statuses {
                                all_tools.extend(mgr.tools_for(&st.name));
                            }
                            let _ = internal_tx.send(WorkerInternal::McpOpDone {
                                work_dir_key: active_key,
                                name,
                                prefix,
                                removed_names,
                                op: McpOpKind::Uninstall,
                                result,
                                statuses,
                                all_tools,
                            });
                        });
                    } else {
                        let _ = self.ev_tx.send(RuntimeEvent::Notice(
                            "MCP 正在初始化，请稍候重试".to_string(),
                        ));
                    }
                }
                RuntimeCommand::ActivateSkill { name, args } => {
                    if self.reject_if_active_running("触发 Skill") {
                        continue;
                    }
                    let sid = self.active_session_id.clone();
                    let prompt = if args.trim().is_empty() {
                        format!("请使用 Skill `{name}` 完成当前任务。")
                    } else {
                        format!("请使用 Skill `{name}` 处理：{args}")
                    };
                    if let Some(slot) = self.live_sessions.get_mut(&sid) {
                        let _ = self.ev_tx.send(RuntimeEvent::UserMessage {
                            session_id: sid.clone(),
                            text: prompt.clone(),
                            images: Vec::new(),
                        });
                        let was_blank = slot.is_blank;
                        slot.is_blank = false;
                        self.spawn_turn_for(&sid, prompt, Vec::new(), was_blank);
                    }
                }
                RuntimeCommand::SearchMemos { query } => {
                    let work_dir = self.active_work_dir();
                    let memos = if let Some(store) = &self.memo_store {
                        let all = store.all().unwrap_or_default();
                        if query.trim().is_empty() {
                            all
                        } else {
                            let cwd_str = work_dir.to_string_lossy().replace('\\', "/");
                            rank_memos(&all, &query, 0.05, 50, Some(&cwd_str), None)
                                .into_iter()
                                .map(|scored| scored.memo)
                                .collect()
                        }
                    } else {
                        Vec::new()
                    };
                    let _ = self.ev_tx.send(RuntimeEvent::MemosLoaded(memos));
                }
                RuntimeCommand::DeleteMemo { id } => {
                    if let Some(store) = &self.memo_store {
                        let _ = store.delete(&id);
                    }
                    self.emit_panels_refresh(false).await;
                }
                RuntimeCommand::CronTick => {
                    // Only fire when a valid model is configured, and coordinate across
                    // multiple desktop windows using a stale-safe lockfile so each cron job
                    // fires exactly once in a dedicated background session (never hijacking
                    // the user's focused chat).
                    if resolve_model(&self.raw_config, Some(&self.default_model_alias())).is_err() {
                        continue;
                    }
                    let cron_dir = lmcode_core::config::lmcode_home().join("cron");
                    let Some(_lock) = try_acquire_cron_lock(&cron_dir) else {
                        continue;
                    };
                    let now_ms = chrono::Utc::now().timestamp_millis().max(0) as u64;
                    let due = {
                        let mut cron = self.cron_handle.lock().await;
                        cron.load_from_disk();
                        cron.due_fires(now_ms)
                    };
                    drop(_lock);
                    if !due.is_empty() {
                        let work_dir = self.active_work_dir();
                        let combined = due
                            .iter()
                            .map(render_cron_fire_xml)
                            .collect::<Vec<_>>()
                            .join("\n\n");
                        let summary_body = due
                            .iter()
                            .map(|f| format!("• [{}] {}", f.cron, f.prompt))
                            .collect::<Vec<_>>()
                            .join("\n");
                        let first_prompt: String = due[0].prompt.chars().take(24).collect();
                        let cron_title = format!("定时: {first_prompt}");
                        let Ok(session) = self.create_blank_in_memory_session_with_overrides(
                            &work_dir,
                            None,
                            None,
                            Some(cron_title),
                        ) else {
                            continue;
                        };
                        let cron_sid = session.id().to_string();
                        let (mut slot, _snap, _, _) =
                            self.build_live_session_slot(session, None).await;
                        slot.is_blank = false;
                        slot.custom_title_pending = true;
                        self.live_sessions.insert(cron_sid.clone(), slot);
                        let keep_id = self.active_session_id.clone();
                        self.prune_idle_live_sessions(&keep_id).await;

                        let sessions = self.merge_cached_sessions().await;
                        let _ = self.ev_tx.send(RuntimeEvent::SessionsUpdated(sessions));
                        let _ = self.ev_tx.send(RuntimeEvent::InboxNotification {
                            title: format!("定时任务触发（{} 项）", due.len()),
                            body: summary_body.clone(),
                            session_id: Some(cron_sid.clone()),
                            work_dir: Some(work_dir),
                        });
                        let _ = self.ev_tx.send(RuntimeEvent::UserMessage {
                            session_id: cron_sid.clone(),
                            text: format!("[定时任务触发]\n{summary_body}"),
                            images: Vec::new(),
                        });
                        self.spawn_turn_for(&cron_sid, combined, Vec::new(), true);
                    }
                }
            }
        }
    }

    fn spawn_compact_for(&self, session_id: &str, instruction: Option<String>) {
        let Some(slot) = self.live_sessions.get(session_id) else {
            return;
        };
        let agent_arc = Arc::clone(&slot.agent);
        slot.turn_running.store(true, Ordering::SeqCst);
        let turn_running = Arc::clone(&slot.turn_running);
        let deleted_flag = Arc::clone(&slot.deleted);
        let ev_tx = self.ev_tx.clone();
        let internal_tx = self.internal_tx.clone();
        let sid_owned = slot.session_id.clone();
        let plan_handle = Arc::clone(&slot.plan_handle);
        let goal_handle = Arc::clone(&slot.goal_handle);
        let work_dir = slot.work_dir.clone();
        let model = slot.model_alias.clone();
        let desired_thinking = Arc::clone(&slot.desired_thinking);
        let cached_meta = Arc::clone(&slot.cached_meta);
        let fallback_title = slot.title.clone();

        tokio::spawn(async move {
            let _guard = TurnRunningGuard { flag: turn_running };
            let _ = ev_tx.send(RuntimeEvent::TurnStarted {
                session_id: sid_owned.clone(),
            });
            let _ = ev_tx.send(RuntimeEvent::Notice("正在压缩对话上下文…".to_string()));
            let mut agent = agent_arc.lock().await;
            let result = agent.compact_now(instruction.as_deref()).await;
            let was_deleted = deleted_flag.load(Ordering::SeqCst);
            let usage = agent.usage();
            let sid = agent
                .session_id()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| sid_owned.clone());
            let title = agent
                .session_title()
                .filter(|t| !t.trim().is_empty())
                .map(str::to_string)
                .unwrap_or(fallback_title);
            let plan_mode = plan_handle.lock().await.is_active();
            let goal = goal_handle.lock().await.snapshot();
            let permission = agent.permission_mode();
            let context_tokens = agent.current_context_tokens();
            let total_tokens = usage.total.total();
            let llm_steps = usage.llm_steps;
            let tool_calls = usage.tool_calls;
            let max_context_tokens = if let Ok(mut meta) = cached_meta.write() {
                meta.title = title.clone();
                meta.permission = permission;
                meta.context_tokens = context_tokens;
                meta.total_tokens = total_tokens;
                meta.llm_steps = llm_steps;
                meta.tool_calls = tool_calls;
                meta.max_context_tokens
            } else {
                128_000
            };
            let thinking = desired_thinking
                .read()
                .map(|g| g.clone())
                .unwrap_or_else(|_| "off".to_string());
            let snap = SessionSnapshot {
                session_id: sid.clone(),
                title,
                work_dir,
                model,
                thinking,
                permission,
                plan_mode,
                goal,
                max_context_tokens,
                context_tokens,
                total_tokens,
                llm_steps,
                tool_calls,
            };
            match result {
                Ok(outcome) => {
                    if !was_deleted {
                        let _ = agent.save_session();
                    }
                    let history = messages_to_bubbles(agent.history());
                    drop(agent);
                    drop(_guard);

                    if !was_deleted {
                        let _ = internal_tx.send(WorkerInternal::CompactComplete {
                            session_id: sid,
                            snapshot: snap,
                            history,
                        });
                        let _ = ev_tx.send(RuntimeEvent::Notice(format!(
                            "上下文已压缩：{} 条消息 ({} → {} tokens)",
                            outcome.compacted_count, outcome.tokens_before, outcome.tokens_after
                        )));
                    }
                }
                Err(err) => {
                    drop(agent);
                    drop(_guard);
                    if !was_deleted {
                        let _ = ev_tx.send(RuntimeEvent::TurnFinished {
                            session_id: sid.clone(),
                            steps: 0,
                            interrupted: false,
                            hit_step_limit: false,
                            preserved_progress: false,
                            snapshot: snap,
                        });
                        let _ = ev_tx.send(RuntimeEvent::Error(format!("压缩失败: {err}")));
                        let _ = internal_tx.send(WorkerInternal::CompactFailed { session_id: sid });
                    }
                }
            }
        });
    }

    fn spawn_turn_for(
        &mut self,
        session_id: &str,
        text: String,
        images: Vec<String>,
        was_blank: bool,
    ) {
        self.spawn_turn_mode(
            session_id,
            TurnLaunchMode::NewPrompt {
                text,
                images,
                was_blank,
            },
        );
    }

    fn spawn_resume_turn_for(&mut self, session_id: &str) {
        self.spawn_turn_mode(session_id, TurnLaunchMode::ResumeInterrupted);
    }

    fn spawn_turn_mode(&mut self, session_id: &str, mode: TurnLaunchMode) {
        let Some(slot) = self.live_sessions.get_mut(session_id) else {
            let _ = self
                .ev_tx
                .send(RuntimeEvent::Error("Agent 尚未就绪".to_string()));
            return;
        };
        if slot.is_turn_running() {
            return;
        }
        slot.turn_running.store(true, Ordering::SeqCst);
        let pending_thinking = slot.pending_thinking.take();
        let custom_title_pending = slot.custom_title_pending;
        let agent_arc = Arc::clone(&slot.agent);
        let turn_running = Arc::clone(&slot.turn_running);
        let deleted_flag = Arc::clone(&slot.deleted);
        let desired_thinking = Arc::clone(&slot.desired_thinking);
        let cached_meta = Arc::clone(&slot.cached_meta);
        let ev_tx = self.ev_tx.clone();
        let internal_tx = self.internal_tx.clone();
        let remote_tx = self.remote_tx.clone();
        let active_shared = Arc::clone(&self.active_session_shared);
        let approval_slot = Arc::clone(&slot.approval_slot);
        let question_slot = Arc::clone(&slot.question_slot);
        let plan_handle = Arc::clone(&slot.plan_handle);
        let goal_handle = Arc::clone(&slot.goal_handle);
        let work_dir = slot.work_dir.clone();
        let model = slot.model_alias.clone();
        let fallback_title = slot.title.clone();
        let sid_key = slot.session_id.clone();
        let rsi_skills = slot.skills.clone();

        tokio::spawn(async move {
            let _guard = TurnRunningGuard { flag: turn_running };
            let _ = ev_tx.send(RuntimeEvent::TurnStarted {
                session_id: sid_key.clone(),
            });
            let mut ui = DesktopTurnUi {
                session_id: sid_key.clone(),
                active_session_id: Arc::clone(&active_shared),
                ev_tx: ev_tx.clone(),
                remote_tx: remote_tx.clone(),
                approval_slot,
                question_slot,
                assistant_text: String::new(),
            };
            let mut agent = agent_arc.lock().await;
            if let Some(next_th) = pending_thinking {
                agent.set_thinking_level(Some(next_th));
            }
            let (outcome, was_blank, orig_prompt) = match mode {
                TurnLaunchMode::NewPrompt {
                    text,
                    images,
                    was_blank,
                } => {
                    let res = agent.run_turn_with_images(&text, &images, &mut ui).await;
                    (res, was_blank, Some((text, images)))
                }
                TurnLaunchMode::ResumeInterrupted => {
                    let res = agent.resume_interrupted_turn(&mut ui).await;
                    (res, false, None)
                }
            };

            // Zombie guard: if the user deleted this session mid-turn, wipe any directory
            // that `run_turn_with_images` re-created and exit silently without emitting events.
            if deleted_flag.load(Ordering::SeqCst) {
                if let Some(dir) = agent.session_directory().map(Path::to_path_buf) {
                    let _ = std::fs::remove_dir_all(dir);
                }
                drop(agent);
                drop(_guard);
                return;
            }

            // ── RSI 自迭代：收割回答里的 <rsi-delta>，并无条件按当前 RSI 状态
            // 重建系统提示词（运行中切 RSI 开关也能在下一轮生效）──
            let rsi = crate::services::rsi::RsiService::new();
            let (prompt, adopted) =
                harvest_rsi_delta(&ui.assistant_text, Some(&work_dir), &rsi_skills, &rsi);
            agent.set_system_prompt(prompt);
            if let Some(total) = adopted {
                let _ = ev_tx.send(RuntimeEvent::Notice(format!(
                    "RSI 自迭代：已采纳新规则（累计 {total} 条），下一轮起生效"
                )));
            }

            // Apply any mid-turn `SetThinking` update immediately before building snapshot
            // so `TurnFinished` never reverts the UI thinking picker.
            let desired_th = desired_thinking
                .read()
                .map(|g| g.clone())
                .unwrap_or_else(|_| "off".to_string());
            if agent.thinking_level() != Some(desired_th.as_str()) {
                agent.set_thinking_level(Some(desired_th.clone()));
            }
            let plan_mode = plan_handle.lock().await.is_active();
            let has_history = !agent.history().is_empty();
            if has_history {
                if was_blank {
                    let _ = agent.persist_model(&model);
                    let perm_label = match agent.permission_mode() {
                        PermissionMode::Manual => "manual",
                        PermissionMode::Auto => "auto",
                        PermissionMode::Yolo => "yolo",
                    };
                    let _ = agent.persist_permission(perm_label);
                    let _ = agent.persist_plan_mode(plan_mode);
                    if custom_title_pending && !fallback_title.trim().is_empty() {
                        let _ = agent.rename_session(&fallback_title);
                    }
                }
                let _ = agent.persist_thinking(&desired_th);
            }

            let usage = agent.usage();
            let sid = agent
                .session_id()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| sid_key.clone());
            let title = agent
                .session_title()
                .filter(|t| !t.trim().is_empty())
                .map(str::to_string)
                .unwrap_or(fallback_title);
            let goal = goal_handle.lock().await.snapshot();
            let permission = agent.permission_mode();
            let context_tokens = agent.current_context_tokens();
            let total_tokens = usage.total.total();
            let llm_steps = usage.llm_steps;
            let tool_calls = usage.tool_calls;
            let max_context_tokens = if let Ok(mut meta) = cached_meta.write() {
                meta.title = title.clone();
                meta.permission = permission;
                meta.context_tokens = context_tokens;
                meta.total_tokens = total_tokens;
                meta.llm_steps = llm_steps;
                meta.tool_calls = tool_calls;
                meta.max_context_tokens
            } else {
                128_000
            };
            let snapshot = SessionSnapshot {
                session_id: sid.clone(),
                title: title.clone(),
                work_dir: work_dir.clone(),
                model,
                thinking: desired_th,
                permission,
                plan_mode,
                goal,
                max_context_tokens,
                context_tokens,
                total_tokens,
                llm_steps,
                tool_calls,
            };
            let preserved_progress = agent.last_turn_preserved_progress();
            let completed_steps = agent.last_turn_steps();
            let resume_still_possible = preserved_progress
                || lmcode_core::agent::has_resumable_interrupted_progress(agent.history());
            drop(agent);

            // Release `turn_running` BEFORE emitting `TurnFinished` so any immediate UI
            // command triggered by `TurnFinished` sees idle state on this session.
            drop(_guard);

            let is_focused = active_shared.read().map(|cur| *cur == sid).unwrap_or(false);
            if is_focused {
                let _ = remote_tx.send(serde_json::json!({"type": "turn_done"}).to_string());
            }

            let failed_prompt = match outcome {
                Ok(done) => {
                    let kept_progress =
                        done.preserved_progress || (done.interrupted && resume_still_possible);
                    let _ = ev_tx.send(RuntimeEvent::TurnFinished {
                        session_id: sid.clone(),
                        steps: done.steps,
                        interrupted: done.interrupted,
                        hit_step_limit: done.hit_step_limit,
                        preserved_progress: kept_progress,
                        snapshot: snapshot.clone(),
                    });
                    // Only store `last_failed_prompt` when `lmcode-core` rolled
                    // back a zero-progress turn; preserved turns remain committed
                    // in `Agent::history` for checkpoint resume or explicit undo.
                    if done.interrupted && !kept_progress {
                        orig_prompt
                    } else {
                        None
                    }
                }
                Err(err) => {
                    let err_text = if resume_still_possible {
                        format!(
                            "执行失败: {err}\n（已保留本轮已完成的进度与思考记录，可点击「继续重试」从断点接着执行）"
                        )
                    } else {
                        format!("执行失败: {err}")
                    };
                    if is_focused {
                        let _ = remote_tx.send(
                            serde_json::json!({"type": "error", "message": err_text}).to_string(),
                        );
                    }
                    let _ = ev_tx.send(RuntimeEvent::TurnError {
                        session_id: sid.clone(),
                        message: err_text,
                        resumable: resume_still_possible,
                    });
                    let _ = ev_tx.send(RuntimeEvent::TurnFinished {
                        session_id: sid.clone(),
                        steps: completed_steps,
                        interrupted: true,
                        hit_step_limit: false,
                        preserved_progress: resume_still_possible,
                        snapshot: snapshot.clone(),
                    });
                    if resume_still_possible {
                        None
                    } else {
                        orig_prompt
                    }
                }
            };

            let _ = internal_tx.send(WorkerInternal::TurnComplete {
                session_id: sid,
                title,
                snapshot,
                is_blank_after: !has_history,
                failed_prompt,
            });
        });
    }
}

/// Cross-window stale-safe lockfile guard for `~/.lmcode/cron/.scheduler.lock`
/// so multiple open desktop windows never double-fire the same scheduled cron job.
struct CronLockGuard(PathBuf);

impl Drop for CronLockGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn try_acquire_cron_lock(cron_dir: &Path) -> Option<CronLockGuard> {
    let _ = std::fs::create_dir_all(cron_dir);
    let lock_path = cron_dir.join(".scheduler.lock");
    if let Ok(meta) = std::fs::metadata(&lock_path)
        && let Ok(modified) = meta.modified()
        && let Ok(elapsed) = modified.elapsed()
        && elapsed > std::time::Duration::from_secs(30)
    {
        let _ = std::fs::remove_file(&lock_path);
    }
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock_path)
    {
        Ok(_) => Some(CronLockGuard(lock_path)),
        Err(_) => None,
    }
}

pub fn normalize_thinking_level(raw: &str) -> Option<String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" | "none" | "disabled" => Some("off".to_string()),
        "low" | "minimal" => Some("low".to_string()),
        "medium" | "med" => Some("medium".to_string()),
        "high" => Some("high".to_string()),
        "max" | "xhigh" => Some("max".to_string()),
        _ => None,
    }
}

pub fn infer_model_supports_thinking(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    for marker in [
        "deepseek-r1",
        "deepseek-reasoner",
        "deepseek-v4",
        "deepseek-flash",
        "claude-3-7",
        "claude-3.7",
        "claude-4",
        "claude-5",
        "opus-4",
        "sonnet-4",
        "haiku-4",
        "opus-5",
        "sonnet-5",
        "haiku-5",
        "o1",
        "o3",
        "o4",
        "gpt-5",
        "gpt-6",
        "glm-5",
        "kimi-k",
        "qwen3",
        "qwen4",
        "qwq",
        "grok-4",
        "gemini-2.5",
        "gemini-3",
        "mimo-v2",
        "minimax-m3",
        "minimax-m4",
        "thinking",
        "reason",
    ] {
        if lower.contains(marker) {
            return true;
        }
    }
    false
}

fn parse_permission_mode(raw: &str) -> PermissionMode {
    match raw.trim().to_ascii_lowercase().as_str() {
        "yolo" => PermissionMode::Yolo,
        "auto" => PermissionMode::Auto,
        _ => PermissionMode::Manual,
    }
}

pub fn list_plan_artifacts() -> Vec<ArtifactEntry> {
    let dir = lmcode_core::config::lmcode_home().join("plans");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let id = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string();
        let modified_at = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        rows.push(ArtifactEntry {
            name: format!("{id}.md"),
            id,
            modified_at,
            path,
        });
    }
    rows.sort_by_key(|r| std::cmp::Reverse(r.modified_at));
    rows
}

pub(crate) fn append_resumable_notice_if_needed(
    bubbles: &mut Vec<HistoryBubble>,
    messages: &[Message],
) {
    if lmcode_core::agent::has_resumable_interrupted_progress(messages) {
        bubbles.push(HistoryBubble {
            role: "resumable_notice".to_string(),
            text: "上次执行在中途断开或暂停，已保留上述工具进度与思考记录，可点击下方按钮从断点继续执行。"
                .to_string(),
            thinking: String::new(),
            tool_name: None,
            tool_arguments: None,
            tool_ok: None,
        });
    }
}

pub(crate) fn messages_to_bubbles(messages: &[Message]) -> Vec<HistoryBubble> {
    let mut tool_calls_by_id: HashMap<String, (String, String)> = HashMap::new();
    for msg in messages {
        if msg.role == Role::Assistant {
            for call in &msg.tool_calls {
                tool_calls_by_id.insert(
                    call.id.clone(),
                    (
                        call.name.clone(),
                        call.arguments.clone().unwrap_or_else(|| "{}".to_string()),
                    ),
                );
            }
        }
    }

    let mut out = Vec::new();
    for msg in messages {
        if matches!(msg.origin, Some(MessageOrigin::CompactionSummary)) {
            let summary = msg.text();
            if !summary.trim().is_empty() {
                out.push(HistoryBubble {
                    role: "notice".to_string(),
                    text: summary,
                    thinking: String::new(),
                    tool_name: None,
                    tool_arguments: None,
                    tool_ok: None,
                });
            }
            continue;
        }
        match msg.role {
            Role::User => {
                if !msg.is_real_user_prompt() {
                    continue;
                }
                let text = msg.text();
                let has_media = msg.content.iter().any(|p| {
                    matches!(
                        p,
                        ContentPart::ImageUrl { .. }
                            | ContentPart::VideoUrl { .. }
                            | ContentPart::AudioUrl { .. }
                    )
                });
                if !text.trim().is_empty() {
                    out.push(HistoryBubble {
                        role: "user".to_string(),
                        text,
                        thinking: String::new(),
                        tool_name: None,
                        tool_arguments: None,
                        tool_ok: None,
                    });
                } else if has_media {
                    out.push(HistoryBubble {
                        role: "user".to_string(),
                        text: "(图片)".to_string(),
                        thinking: String::new(),
                        tool_name: None,
                        tool_arguments: None,
                        tool_ok: None,
                    });
                }
            }
            Role::Assistant => {
                let mut text = String::new();
                let mut thinking = String::new();
                for part in &msg.content {
                    match part {
                        ContentPart::Text { text: t } => text.push_str(t),
                        ContentPart::Think { think, .. } => thinking.push_str(think),
                        _ => {}
                    }
                }
                if !text.trim().is_empty() || !thinking.trim().is_empty() {
                    out.push(HistoryBubble {
                        role: "assistant".to_string(),
                        text,
                        thinking,
                        tool_name: None,
                        tool_arguments: None,
                        tool_ok: None,
                    });
                }
            }
            Role::Tool => {
                let text = msg.text();
                let mapped = msg
                    .tool_call_id
                    .as_deref()
                    .and_then(|id| tool_calls_by_id.get(id));
                let tool_name = msg.name.clone().or_else(|| mapped.map(|(n, _)| n.clone()));
                let tool_arguments = mapped.map(|(_, args)| args.clone());
                out.push(HistoryBubble {
                    role: "tool".to_string(),
                    text: text.chars().take(2400).collect(),
                    thinking: String::new(),
                    tool_name,
                    tool_arguments,
                    tool_ok: Some(!text.starts_with("error:")),
                });
            }
            Role::System => {}
        }
    }
    out
}

/// Placeholder provider used when `~/.lmcode/config.toml` has no configured
/// provider yet, so the desktop still opens cleanly and lets the user configure
/// API keys in the Settings panel.
struct UnconfiguredProvider(String);

#[async_trait]
impl lmcode_llm::provider::ChatProvider for UnconfiguredProvider {
    fn name(&self) -> &str {
        "unconfigured"
    }

    fn model_name(&self) -> &str {
        "unconfigured"
    }

    async fn generate(
        &self,
        _system_prompt: &str,
        _tools: &[lmcode_llm::tool::Tool],
        _history: &[Message],
        _options: lmcode_llm::provider::GenerateOptions,
    ) -> Result<lmcode_llm::provider::StreamedMessage, lmcode_llm::LlmError> {
        Err(lmcode_llm::LlmError::Stream(format!(
            "尚未配置有效模型或 API Key（{}）。请点击左侧「设置」添加 Provider 与 Model。",
            self.0
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compose_system_prompt_appends_rsi_block_last_and_omits_it_when_empty() {
        let block = "<rsi-harness version=\"1\">\nMARK\n</rsi-harness>";
        let with_rsi = compose_system_prompt(None, &[], block);
        assert!(with_rsi.trim_end().ends_with("</rsi-harness>"));
        assert!(with_rsi.contains("MARK"));

        let plain = compose_system_prompt(None, &[], "");
        assert!(!plain.contains("<rsi-harness"));
        assert!(!plain.contains("MARK"));
        // The RSI block never rewrites what came before it: it is strictly appended.
        assert!(with_rsi.starts_with(plain.trim_end()));
    }

    #[test]
    fn harvest_rsi_delta_persists_the_rule_and_feeds_it_into_the_next_prompt() {
        let tmp = tempfile::tempdir().unwrap();
        let svc = crate::services::rsi::RsiService::with_root(tmp.path().join("rsi"));
        let reply = "完整回答……\n<rsi-delta>涉及逆向时先给成品脚本再解释</rsi-delta>";

        // Disabled: the delta is parsed but never adopted, and the prompt carries no RSI block.
        let (plain, adopted) = harvest_rsi_delta(reply, None, &[], &svc);
        assert!(adopted.is_none());
        assert!(!plain.contains("<rsi-harness"));
        assert!(svc.status().deltas.is_empty());

        svc.set_enabled(true).unwrap();
        let (prompt, adopted) = harvest_rsi_delta(reply, None, &[], &svc);
        assert_eq!(adopted, Some(1));
        assert!(prompt.trim_end().ends_with("</rsi-harness>"));
        assert!(prompt.contains("涉及逆向时先给成品脚本再解释"));

        // Same delta twice: second harvest adopts nothing, but the rebuilt prompt
        // still carries the already-stored rule.
        let (again, adopted) = harvest_rsi_delta(reply, None, &[], &svc);
        assert!(adopted.is_none());
        assert!(again.contains("涉及逆向时先给成品脚本再解释"));

        // A reply without any delta never mutates the store — yet the prompt is
        // still refreshed from current RSI state (toggle made mid-turn applies).
        let (refreshed, adopted) = harvest_rsi_delta("普通回答", None, &[], &svc);
        assert!(adopted.is_none());
        assert!(refreshed.trim_end().ends_with("</rsi-harness>"));
        assert_eq!(svc.status().iterations, 1);
        assert_eq!(svc.status().deltas.len(), 1);

        // Disabling RSI again drops the block from the very next rebuild.
        svc.set_enabled(false).unwrap();
        let (after_disable, adopted) = harvest_rsi_delta("普通回答", None, &[], &svc);
        assert!(adopted.is_none());
        assert!(!after_disable.contains("<rsi-harness"));
    }
}
