//! Multi-session concurrent Rust Agent runtime for the native GPU desktop.
//!
//! Runs `lmcode-core`'s `Agent` directly in-process on Tokio — zero Electron,
//! zero Node.js, zero IPC JSON-RPC shim overhead — and keeps an active pool of
//! independent `LiveSession` slots so multiple sessions can stream LLM output,
//! execute tools, and run background tasks **concurrently in parallel** (Claude
//! Desktop pattern) without ever cancelling each other when switching views.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use lmcode_core::agent::{Agent, SwappableProvider, TurnUi};
use lmcode_core::background::{BackgroundTaskInfo, BackgroundTaskManager};
use lmcode_core::config::{PermissionMode, RawConfig, load_config, resolve_model};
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
}

#[derive(Debug)]
pub enum RuntimeCommand {
    SendPrompt {
        text: String,
        images: Vec<String>,
    },
    /// Prompt injected from LAN Remote companion (emits a `UserMessage` bubble for the Desktop UI).
    RemotePrompt {
        text: String,
    },
    SteerPrompt {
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
        snapshot: SessionSnapshot,
    },
    /// Error that occurred during an active LLM/agent turn (renders in that session's transcript).
    TurnError {
        session_id: String,
        message: String,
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
    InboxNotification {
        title: String,
        body: String,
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
    /// Deferred thinking update requested while a turn is mid-flight (applied on next turn).
    pending_thinking: Option<String>,
    title: String,
    is_blank: bool,
    agent_configured: bool,
    agent: Arc<Mutex<Agent>>,
    steer_slot: Arc<lmcode_core::agent::SteerSlot>,
    turn_running: Arc<AtomicBool>,
    cancel_notify: Arc<Notify>,
    approval_slot: Arc<Mutex<Option<oneshot::Sender<bool>>>>,
    question_slot: Arc<Mutex<Option<oneshot::Sender<AskUserAnswer>>>>,
    plan_handle: PlanHandle,
    goal_handle: GoalHandle,
    background: Arc<BackgroundTaskManager>,
    subagent_log: SubagentLog,
    skills: Vec<SkillDefinition>,
    pending_mcp_tools: Vec<Arc<dyn Tool>>,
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
        if self.pending_mcp_tools.is_empty() || self.is_turn_running() {
            return;
        }
        if let Ok(mut agent) = self.agent.try_lock() {
            let tools = std::mem::take(&mut self.pending_mcp_tools);
            agent.extend_tools(tools);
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
        SessionSnapshot {
            session_id: sid,
            title,
            work_dir: self.work_dir.clone(),
            model: self.model_alias.clone(),
            thinking: self.thinking.clone(),
            permission: agent.permission_mode(),
            plan_mode,
            goal,
            context_tokens: agent.current_context_tokens(),
            total_tokens: usage.total.total(),
            llm_steps: usage.llm_steps,
            tool_calls: usage.tool_calls,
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
        let mut worker = RuntimeWorker::new(
            initial_work_dir,
            preferred_thinking,
            ev_tx,
            remote_events_tx,
            remote_status,
            mcp_tx,
        );
        worker.initialize(initial_session_id).await;
        worker.run_loop(cmd_rx, mcp_rx).await;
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
                serde_json::json!({"type": "approval", "tool": name, "arguments": arguments})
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
    mcp_pools: HashMap<String, McpManager>,
    mcp_in_flight: HashSet<String>,
    mcp_tx: mpsc::UnboundedSender<McpConnectOutcome>,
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
            mcp_in_flight: HashSet::new(),
            mcp_tx,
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
                }
            }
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
        if let Some(default_on) = self.raw_config.default_thinking {
            return if default_on {
                "high".to_string()
            } else {
                "off".to_string()
            };
        }
        // 3. Smart Claude-Desktop default: enable balanced `"medium"` thinking out of the box
        //    when the selected model declares/supports reasoning capability.
        if self.model_supports_thinking(model_alias) {
            "medium".to_string()
        } else {
            "off".to_string()
        }
    }

    fn create_blank_in_memory_session(
        &self,
        work_dir: &Path,
        preserve_active_selection: bool,
    ) -> Result<lmcode_core::session::Session, lmcode_core::CoreError> {
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let active_model = self.active_session().map(|s| s.model_alias.as_str());
        let active_thinking = self.active_session().map(|s| s.thinking.as_str());

        let model = if preserve_active_selection
            && let Some(m) = active_model
            && !m.trim().is_empty()
            && self.raw_config.models.contains_key(m)
        {
            m.to_string()
        } else {
            self.default_model_alias()
        };
        let thinking = if preserve_active_selection
            && let Some(th) = active_thinking
            && let Some(norm) = normalize_thinking_level(th)
        {
            norm
        } else {
            self.default_thinking_level_for_model(&model)
        };
        let state = SessionState {
            id: format!("session_{}", uuid::Uuid::new_v4()),
            work_dir: work_dir.to_string_lossy().replace('\\', "/"),
            model,
            thinking,
            permission: None,
            plan_mode: false,
            desktop_worktree: None,
            title: None,
            is_custom_title: false,
            forked_from: None,
            created_at: now.clone(),
            updated_at: now,
        };
        self.store.open_in_memory(state, Vec::new())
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
        let mut out = BASE_SYSTEM_PROMPT.to_string();
        let user_agents = lmcode_core::config::lmcode_home().join("AGENTS.md");
        if let Ok(content) = std::fs::read_to_string(&user_agents)
            && !content.trim().is_empty()
        {
            out.push_str("\n\n");
            out.push_str(content.trim());
        }
        let project_agents = work_dir.join("AGENTS.md");
        if let Ok(content) = std::fs::read_to_string(&project_agents)
            && !content.trim().is_empty()
        {
            out.push_str("\n\n# Project AGENTS.md\n\n");
            out.push_str(content.trim());
        }
        let skill_block = render_skill_prompt(skills);
        if !skill_block.trim().is_empty() {
            out.push_str("\n\n");
            out.push_str(&skill_block);
        }
        out
    }

    fn collect_mcp_tools_for(&self, work_dir_key: &str) -> Vec<Arc<dyn Tool>> {
        let Some(mgr) = self.mcp_pools.get(work_dir_key) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for status in mgr.statuses() {
            out.extend(mgr.tools_for(&status.name));
        }
        out
    }

    fn mcp_statuses_for(&self, work_dir_key: &str) -> Vec<McpServerStatus> {
        self.mcp_pools
            .get(work_dir_key)
            .map(McpManager::statuses)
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
            let hist = messages_to_bubbles(agent.history());
            (snap, hist)
        } else {
            // Session is mid-turn (holding agent lock): construct non-blocking live snapshot
            // and let UI display its live `bg_sessions[id]` buffer immediately!
            let plan_mode = slot.plan_handle.lock().await.is_active();
            let goal = slot.goal_handle.lock().await.snapshot();
            let snap = SessionSnapshot {
                session_id: slot.session_id.clone(),
                title: slot.title.clone(),
                work_dir: slot.work_dir.clone(),
                model: slot.model_alias.clone(),
                thinking: slot.thinking.clone(),
                permission: PermissionMode::Manual,
                plan_mode,
                goal,
                context_tokens: 0,
                total_tokens: 0,
                llm_steps: 0,
                tool_calls: 0,
            };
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
            Arc::new(LspTool::new(lsp_registry)),
            Arc::new(SkillTool::new(skills.clone())),
            Arc::new(AskUserQuestionTool::new()),
            Arc::new(EnterPlanModeTool::new(Arc::clone(&plan_handle))),
            Arc::new(ExitPlanModeTool::new(Arc::clone(&plan_handle))),
            Arc::new(CreateGoalTool::new(Arc::clone(&goal_handle))),
            Arc::new(GetGoalTool::new(Arc::clone(&goal_handle))),
            Arc::new(SetGoalBudgetTool::new(Arc::clone(&goal_handle))),
            Arc::new(UpdateGoalTool::new(Arc::clone(&goal_handle))),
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
        agent.set_compaction_limits(max_ctx, max_out);
        agent.set_image_in(image_in);
        agent.set_thinking_level(Some(thinking.clone()));
        agent.attach_plan(Arc::clone(&plan_handle));
        agent.attach_goal(Arc::clone(&goal_handle));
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

        if let Some(perm) = session.state.permission.as_deref() {
            agent.set_permission_mode(parse_permission_mode(perm));
        }
        let history_bubbles =
            override_bubbles.unwrap_or_else(|| messages_to_bubbles(&session.messages));
        let cancel_notify = Arc::new(Notify::new());
        agent.attach_session(session);
        agent.set_cancel_signal(Arc::clone(&cancel_notify));
        let steer_slot = agent.steer_slot();

        let seq = self.next_seq();
        let slot = LiveSession {
            session_id: session_id.clone(),
            work_dir: work_dir.clone(),
            work_dir_key: work_dir_key.clone(),
            model_alias: chosen_alias,
            thinking,
            pending_thinking: None,
            title,
            is_blank,
            agent_configured: configured,
            agent: Arc::new(Mutex::new(agent)),
            steer_slot,
            turn_running: Arc::new(AtomicBool::new(false)),
            cancel_notify,
            approval_slot: Arc::new(Mutex::new(None)),
            question_slot: Arc::new(Mutex::new(None)),
            plan_handle,
            goal_handle,
            background,
            subagent_log,
            skills: skills.clone(),
            pending_mcp_tools: Vec::new(),
            last_used_seq: seq,
        };

        let snapshot = {
            let guard = slot.agent.lock().await;
            slot.build_snapshot(&guard).await
        };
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

        // Start project MCP servers asynchronously if not yet started for this work_dir.
        self.ensure_mcp_started_for(&work_dir, &work_dir_key);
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
        for (ok, line) in &outcome.logs {
            if !ok {
                let _ = self.ev_tx.send(RuntimeEvent::Notice(line.clone()));
            }
        }
        self.mcp_pools
            .insert(outcome.work_dir_key.clone(), outcome.manager);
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

    async fn run_loop(
        &mut self,
        mut cmd_rx: mpsc::UnboundedReceiver<RuntimeCommand>,
        mut mcp_rx: mpsc::UnboundedReceiver<McpConnectOutcome>,
    ) {
        loop {
            let cmd = tokio::select! {
                biased;
                Some(outcome) = mcp_rx.recv() => {
                    self.handle_mcp_connected(outcome).await;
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
                    if let Some(slot) = self.live_sessions.get(&target_id) {
                        slot.cancel_notify.notify_waiters();
                        slot.drain_interactive_slots(&self.ev_tx, &self.remote_tx, is_focused)
                            .await;
                    }
                }
                RuntimeCommand::SteerPrompt { text } => {
                    let sid = self.active_session_id.clone();
                    if let Some(slot) = self.live_sessions.get_mut(&sid) {
                        if slot.is_turn_running() && slot.steer_slot.submit(&text) {
                            let _ = self
                                .ev_tx
                                .send(RuntimeEvent::Notice("已将追加指令插入当前轮次".to_string()));
                        } else {
                            slot.is_blank = false;
                            self.spawn_turn_for(&sid, text, Vec::new());
                        }
                    }
                }
                RuntimeCommand::SendPrompt { text, images } => {
                    let sid = self.active_session_id.clone();
                    if let Some(slot) = self.live_sessions.get_mut(&sid) {
                        if slot.is_turn_running() && slot.steer_slot.submit(&text) {
                            let _ = self.ev_tx.send(RuntimeEvent::Notice(
                                "当前轮次运行中，消息已作为追问插入".to_string(),
                            ));
                            continue;
                        }
                        slot.is_blank = false;
                        self.spawn_turn_for(&sid, text, images);
                    }
                }
                RuntimeCommand::RemotePrompt { text } => {
                    let sid = self.active_session_id.clone();
                    if let Some(slot) = self.live_sessions.get_mut(&sid) {
                        if slot.is_turn_running() && slot.steer_slot.submit(&text) {
                            let _ = self.ev_tx.send(RuntimeEvent::UserMessage {
                                session_id: sid.clone(),
                                text: text.clone(),
                                images: Vec::new(),
                            });
                            let _ = self
                                .ev_tx
                                .send(RuntimeEvent::Notice("远程追问已插入当前轮次".to_string()));
                            continue;
                        }
                        let _ = self.ev_tx.send(RuntimeEvent::UserMessage {
                            session_id: sid.clone(),
                            text: text.clone(),
                            images: Vec::new(),
                        });
                        slot.is_blank = false;
                        self.spawn_turn_for(&sid, text, Vec::new());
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
                    if let Some(slot) = self.live_sessions.remove(&session_id) {
                        slot.cancel_notify.notify_waiters();
                        slot.drain_interactive_slots(&self.ev_tx, &self.remote_tx, was_active)
                            .await;
                        slot.background.stop_all("Session deleted");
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
                            let dir = self.active_work_dir();
                            if let Ok(session) = self.create_blank_in_memory_session(&dir, true) {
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
                    let res = if let Some(meta) = self.legacy_sessions.get(&session_id).cloned() {
                        let _ = self.store.rename(&work_dir, &session_id, &trimmed);
                        rename_legacy_session(&meta.dir, &trimmed)
                    } else {
                        self.store
                            .rename(&work_dir, &session_id, &trimmed)
                            .map_err(|e| e.to_string())
                    };
                    match res {
                        Ok(()) => {
                            if let Ok(mut guard) = self.cached_legacy.write()
                                && let Some(item) =
                                    guard.iter_mut().find(|m| m.state.id == session_id)
                            {
                                item.state.title = Some(trimmed.clone());
                                item.state.is_custom_title = true;
                            }
                            if let Some(slot) = self.live_sessions.get_mut(&session_id) {
                                slot.title = trimmed.clone();
                                let mut agent = slot.agent.lock().await;
                                let _ = agent.rename_session(&trimmed);
                                let snap = slot.build_snapshot(&agent).await;
                                let _ = self.ev_tx.send(RuntimeEvent::SnapshotUpdated {
                                    session_id: session_id.clone(),
                                    snapshot: snap,
                                });
                            }
                            let sessions = self.merge_cached_sessions().await;
                            let _ = self.ev_tx.send(RuntimeEvent::SessionsUpdated(sessions));
                        }
                        Err(err) => {
                            let _ = self
                                .ev_tx
                                .send(RuntimeEvent::Error(format!("重命名失败: {err}")));
                        }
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
                                let mut agent = slot.agent.lock().await;
                                agent.set_provider(provider);
                                agent.set_compaction_limits(max_ctx, max_out);
                                agent.set_image_in(image_in);
                                agent.set_thinking_level(Some(slot.thinking.clone()));
                                agent.remove_tools_by_prefix("ReadMediaFile");
                                if let Some(media) = ReadMediaFileTool::new(image_in, video_in) {
                                    agent.extend_tools(vec![Arc::new(media)]);
                                }
                                let _ = agent.persist_model(&alias);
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
                        if slot.is_turn_running() {
                            slot.pending_thinking = Some(norm.clone());
                            let plan_mode = slot.plan_handle.lock().await.is_active();
                            let goal = slot.goal_handle.lock().await.snapshot();
                            let snap = SessionSnapshot {
                                session_id: slot.session_id.clone(),
                                title: slot.title.clone(),
                                work_dir: slot.work_dir.clone(),
                                model: slot.model_alias.clone(),
                                thinking: norm,
                                permission: PermissionMode::Manual,
                                plan_mode,
                                goal,
                                context_tokens: 0,
                                total_tokens: 0,
                                llm_steps: 0,
                                tool_calls: 0,
                            };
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
                            let _ = agent.persist_thinking(&norm);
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
                    if let Some(slot) = self.live_sessions.get(&sid) {
                        let mut agent = slot.agent.lock().await;
                        agent.set_permission_mode(mode);
                        let label = match mode {
                            PermissionMode::Manual => "manual",
                            PermissionMode::Auto => "auto",
                            PermissionMode::Yolo => "yolo",
                        };
                        let _ = agent.persist_permission(label);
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
                        let _ = agent.persist_plan_mode(enabled);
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
                    let sid = self.active_session_id.clone();
                    if self
                        .live_sessions
                        .get(&sid)
                        .is_some_and(LiveSession::is_turn_running)
                    {
                        let _ = self.ev_tx.send(RuntimeEvent::Notice(
                            "配置已保存（将在当前轮次完成后或新会话中生效）".to_string(),
                        ));
                        continue;
                    }
                    // Rebuild only the active idle session without touching background tasks!
                    let dir = self.active_work_dir();
                    self.live_sessions.remove(&sid);
                    if !sid.is_empty()
                        && let Some((session, bubbles)) = self.load_any_session(&dir, &sid).await
                    {
                        self.attach_or_focus_session(session, bubbles).await;
                        let _ = self
                            .ev_tx
                            .send(RuntimeEvent::Notice("配置已热重载并生效".to_string()));
                    } else if let Ok(session) = self.create_blank_in_memory_session(&dir, false) {
                        self.attach_or_focus_session(session, None).await;
                        let _ = self
                            .ev_tx
                            .send(RuntimeEvent::Notice("配置已热重载并生效".to_string()));
                    }
                }
                RuntimeCommand::RefreshAllPanels => {
                    self.emit_panels_refresh(true).await;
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
                    if let Some(mgr) = self.mcp_pools.get_mut(&active_key) {
                        if enable {
                            match mgr.enable(&name).await {
                                Ok(tools) => {
                                    for slot in self.live_sessions.values_mut() {
                                        if slot.work_dir_key != active_key {
                                            continue;
                                        }
                                        if !slot.is_turn_running()
                                            && let Ok(mut agent) = slot.agent.try_lock()
                                        {
                                            agent.remove_tools_by_prefix(&prefix);
                                            agent.extend_tools(tools.clone());
                                        } else {
                                            slot.pending_mcp_tools.extend(tools.clone());
                                        }
                                    }
                                    let _ = self.ev_tx.send(RuntimeEvent::Notice(format!(
                                        "MCP 服务 `{name}` 已启动"
                                    )));
                                }
                                Err(err) => {
                                    let _ = self.ev_tx.send(RuntimeEvent::Error(format!(
                                        "启动 MCP `{name}` 失败: {err}"
                                    )));
                                }
                            }
                        } else {
                            let _ = mgr.disable(&name).await;
                            for slot in self.live_sessions.values() {
                                if slot.work_dir_key == active_key
                                    && !slot.is_turn_running()
                                    && let Ok(mut agent) = slot.agent.try_lock()
                                {
                                    agent.remove_tools_by_prefix(&prefix);
                                }
                            }
                            let _ = self
                                .ev_tx
                                .send(RuntimeEvent::Notice(format!("MCP 服务 `{name}` 已停止")));
                        }
                    }
                    self.emit_panels_refresh(true).await;
                }
                RuntimeCommand::McpInstall { name, config_json } => {
                    let active_key = self
                        .active_session()
                        .map(|s| s.work_dir_key.clone())
                        .unwrap_or_else(|| {
                            normalize_project_key(&self.default_work_dir.to_string_lossy())
                        });
                    let prefix = format!("mcp__{}__", lmcode_mcp::sanitize_name_part(&name));
                    if let Some(mgr) = self.mcp_pools.get_mut(&active_key) {
                        match mgr.install(&name, &config_json).await {
                            Ok(()) => {
                                let tools = mgr.tools_for(&name);
                                for slot in self.live_sessions.values_mut() {
                                    if slot.work_dir_key != active_key {
                                        continue;
                                    }
                                    if !slot.is_turn_running()
                                        && let Ok(mut agent) = slot.agent.try_lock()
                                    {
                                        agent.remove_tools_by_prefix(&prefix);
                                        agent.extend_tools(tools.clone());
                                    } else {
                                        slot.pending_mcp_tools.extend(tools.clone());
                                    }
                                }
                                let _ = self.ev_tx.send(RuntimeEvent::Notice(format!(
                                    "已安装并连接 MCP `{name}`"
                                )));
                            }
                            Err(err) => {
                                let _ = self.ev_tx.send(RuntimeEvent::Error(format!(
                                    "安装 MCP `{name}` 失败: {err}"
                                )));
                            }
                        }
                    } else {
                        let _ = self.ev_tx.send(RuntimeEvent::Notice(
                            "MCP 正在初始化，请稍候重试".to_string(),
                        ));
                    }
                    self.emit_panels_refresh(true).await;
                }
                RuntimeCommand::McpUninstall { name } => {
                    let active_key = self
                        .active_session()
                        .map(|s| s.work_dir_key.clone())
                        .unwrap_or_else(|| {
                            normalize_project_key(&self.default_work_dir.to_string_lossy())
                        });
                    let prefix = format!("mcp__{}__", lmcode_mcp::sanitize_name_part(&name));
                    if let Some(mgr) = self.mcp_pools.get_mut(&active_key) {
                        match mgr.uninstall(&name).await {
                            Ok(_) => {
                                for slot in self.live_sessions.values() {
                                    if slot.work_dir_key == active_key
                                        && !slot.is_turn_running()
                                        && let Ok(mut agent) = slot.agent.try_lock()
                                    {
                                        agent.remove_tools_by_prefix(&prefix);
                                    }
                                }
                                let _ = self
                                    .ev_tx
                                    .send(RuntimeEvent::Notice(format!("已卸载 MCP `{name}`")));
                            }
                            Err(err) => {
                                let _ = self.ev_tx.send(RuntimeEvent::Error(format!(
                                    "卸载 MCP `{name}` 失败: {err}"
                                )));
                            }
                        }
                    }
                    self.emit_panels_refresh(true).await;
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
                        slot.is_blank = false;
                        self.spawn_turn_for(&sid, prompt, Vec::new());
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
                    let sid = self.active_session_id.clone();
                    let ready = self
                        .live_sessions
                        .get(&sid)
                        .is_some_and(|s| !s.is_turn_running() && s.agent_configured);
                    if !ready {
                        continue;
                    }
                    let now_ms = chrono::Utc::now().timestamp_millis().max(0) as u64;
                    let due = self.cron_handle.lock().await.due_fires(now_ms);
                    if !due.is_empty() {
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
                        let _ = self.ev_tx.send(RuntimeEvent::InboxNotification {
                            title: format!("定时任务触发（{} 项）", due.len()),
                            body: summary_body.clone(),
                        });
                        let _ = self.ev_tx.send(RuntimeEvent::UserMessage {
                            session_id: sid.clone(),
                            text: format!("[定时任务触发]\n{summary_body}"),
                            images: Vec::new(),
                        });
                        if let Some(slot) = self.live_sessions.get_mut(&sid) {
                            slot.is_blank = false;
                        }
                        self.spawn_turn_for(&sid, combined, Vec::new());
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
        let ev_tx = self.ev_tx.clone();
        let active_shared = Arc::clone(&self.active_session_shared);
        let sid_owned = slot.session_id.clone();
        let plan_handle = Arc::clone(&slot.plan_handle);
        let goal_handle = Arc::clone(&slot.goal_handle);
        let work_dir = slot.work_dir.clone();
        let model = slot.model_alias.clone();
        let thinking = slot.thinking.clone();
        let fallback_title = slot.title.clone();
        let store = self.store.clone();
        let cached_legacy = Arc::clone(&self.cached_legacy);
        let available_models = self.available_models();
        let skills = slot.skills.clone();
        let mcp_servers = self.mcp_statuses_for(&slot.work_dir_key);

        tokio::spawn(async move {
            let _guard = TurnRunningGuard { flag: turn_running };
            let _ = ev_tx.send(RuntimeEvent::Notice("正在压缩对话上下文…".to_string()));
            let mut agent = agent_arc.lock().await;
            let result = agent.compact_now(instruction.as_deref()).await;
            match result {
                Ok(outcome) => {
                    let _ = agent.save_session();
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
                    let snap = SessionSnapshot {
                        session_id: sid.clone(),
                        title,
                        work_dir,
                        model,
                        thinking,
                        permission: agent.permission_mode(),
                        plan_mode,
                        goal,
                        context_tokens: agent.current_context_tokens(),
                        total_tokens: usage.total.total(),
                        llm_steps: usage.llm_steps,
                        tool_calls: usage.tool_calls,
                    };
                    let history = messages_to_bubbles(agent.history());
                    drop(agent);
                    let rust_sessions =
                        tokio::task::spawn_blocking(move || store.list_all().unwrap_or_default())
                            .await
                            .unwrap_or_default();
                    let legacy = cached_legacy.read().map(|g| g.clone()).unwrap_or_default();
                    let (sessions, _) = merge_all_sessions(rust_sessions, legacy);
                    let is_focused = active_shared.read().map(|cur| *cur == sid).unwrap_or(false);
                    if is_focused {
                        let _ = ev_tx.send(RuntimeEvent::SessionReady {
                            snapshot: snap,
                            history,
                            sessions,
                            available_models,
                            skills,
                            mcp_servers,
                            already_live: false,
                            turn_running: false,
                        });
                    } else {
                        let _ = ev_tx.send(RuntimeEvent::SessionsUpdated(sessions));
                    }
                    let _ = ev_tx.send(RuntimeEvent::Notice(format!(
                        "上下文已压缩：{} 条消息 ({} → {} tokens)",
                        outcome.compacted_count, outcome.tokens_before, outcome.tokens_after
                    )));
                }
                Err(err) => {
                    let _ = ev_tx.send(RuntimeEvent::Error(format!("压缩失败: {err}")));
                }
            }
        });
    }

    fn spawn_turn_for(&mut self, session_id: &str, text: String, images: Vec<String>) {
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
        let agent_arc = Arc::clone(&slot.agent);
        let turn_running = Arc::clone(&slot.turn_running);
        let ev_tx = self.ev_tx.clone();
        let remote_tx = self.remote_tx.clone();
        let active_shared = Arc::clone(&self.active_session_shared);
        let approval_slot = Arc::clone(&slot.approval_slot);
        let question_slot = Arc::clone(&slot.question_slot);
        let plan_handle = Arc::clone(&slot.plan_handle);
        let goal_handle = Arc::clone(&slot.goal_handle);
        let work_dir = slot.work_dir.clone();
        let model = slot.model_alias.clone();
        let thinking = pending_thinking
            .clone()
            .unwrap_or_else(|| slot.thinking.clone());
        let fallback_title = slot.title.clone();
        let sid_key = slot.session_id.clone();
        let store = self.store.clone();
        let cached_legacy = Arc::clone(&self.cached_legacy);
        let background = Arc::clone(&slot.background);
        let subagent_log = Arc::clone(&slot.subagent_log);
        let cron_handle = Arc::clone(&self.cron_handle);
        let memo_store = self.memo_store.clone();
        let skills = slot.skills.clone();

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
            };
            let mut agent = agent_arc.lock().await;
            if let Some(next_th) = pending_thinking {
                agent.set_thinking_level(Some(next_th.clone()));
                let _ = agent.persist_thinking(&next_th);
            }
            let outcome = agent.run_turn_with_images(&text, &images, &mut ui).await;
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
            let plan_mode = plan_handle.lock().await.is_active();
            let goal = goal_handle.lock().await.snapshot();
            let effective_thinking = agent
                .thinking_level()
                .map(str::to_string)
                .unwrap_or(thinking);
            let snapshot = SessionSnapshot {
                session_id: sid.clone(),
                title,
                work_dir: work_dir.clone(),
                model,
                thinking: effective_thinking,
                permission: agent.permission_mode(),
                plan_mode,
                goal,
                context_tokens: agent.current_context_tokens(),
                total_tokens: usage.total.total(),
                llm_steps: usage.llm_steps,
                tool_calls: usage.tool_calls,
            };
            drop(agent);

            // Release `turn_running` BEFORE emitting `TurnFinished` so any immediate UI
            // command triggered by `TurnFinished` sees idle state on this session.
            drop(_guard);

            let is_focused = active_shared.read().map(|cur| *cur == sid).unwrap_or(false);
            if is_focused {
                let _ = remote_tx.send(serde_json::json!({"type": "turn_done"}).to_string());
            }

            match outcome {
                Ok(done) => {
                    let _ = ev_tx.send(RuntimeEvent::TurnFinished {
                        session_id: sid.clone(),
                        steps: done.steps,
                        interrupted: done.interrupted,
                        snapshot,
                    });
                }
                Err(err) => {
                    let err_text = format!("执行失败: {err}");
                    if is_focused {
                        let _ = remote_tx.send(
                            serde_json::json!({"type": "error", "message": err_text}).to_string(),
                        );
                    }
                    let _ = ev_tx.send(RuntimeEvent::TurnError {
                        session_id: sid.clone(),
                        message: err_text,
                    });
                    let _ = ev_tx.send(RuntimeEvent::TurnFinished {
                        session_id: sid.clone(),
                        steps: 0,
                        interrupted: true,
                        snapshot,
                    });
                }
            }

            let rust_sessions =
                tokio::task::spawn_blocking(move || store.list_all().unwrap_or_default())
                    .await
                    .unwrap_or_default();
            let legacy = cached_legacy.read().map(|g| g.clone()).unwrap_or_default();
            let (sessions, _) = merge_all_sessions(rust_sessions, legacy);
            let _ = ev_tx.send(RuntimeEvent::SessionsUpdated(sessions));

            let tasks = background.list();
            let subagents = subagent_log.lock().map(|g| g.clone()).unwrap_or_default();
            let cron_tasks = cron_handle.lock().await.list().to_vec();
            let memos = memo_store
                .as_ref()
                .and_then(|s| s.all().ok())
                .unwrap_or_default();
            let _ = ev_tx.send(RuntimeEvent::PanelsRefreshed {
                tasks,
                subagents,
                cron_tasks,
                mcp_servers: None,
                skills,
                memos,
                artifacts: list_plan_artifacts(),
            });
        });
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
