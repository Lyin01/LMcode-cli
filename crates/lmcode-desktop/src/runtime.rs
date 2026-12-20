//! Multi-session Rust Agent runtime for the native GPU desktop.
//!
//! Runs `lmcode-core`'s `Agent` directly in-process on Tokio — zero Electron,
//! zero Node.js, zero IPC JSON-RPC shim overhead — and streams structured
//! `RuntimeEvent` updates directly to the `iced` UI subscription and the
//! optional LAN Remote SSE broadcaster.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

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

/// Display-friendly model entry for `pick_list` (displays `label`, selects `alias`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelChoice {
    pub alias: String,
    pub label: String,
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
    CancelTurn,
    RespondApproval {
        allow: bool,
    },
    RespondQuestion {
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
    },
    SessionsUpdated(Vec<SessionState>),
    SnapshotUpdated(SessionSnapshot),
    /// Emitted for runtime-originated prompts (Cron, Skill, LAN Remote) so the UI inserts a User bubble.
    UserMessage {
        text: String,
        images: Vec<String>,
    },
    TurnStarted,
    TextDelta(String),
    ThinkDelta(String),
    StepRetrying {
        attempt: u32,
        max_attempts: u32,
        delay_ms: u64,
        reason: String,
    },
    ToolStart {
        id: String,
        name: String,
        arguments: String,
    },
    ToolEnd {
        id: String,
        name: String,
        ok: bool,
        result: String,
    },
    TurnFinished {
        steps: usize,
        interrupted: bool,
        snapshot: SessionSnapshot,
    },
    /// Error that occurred during an active LLM/agent turn (renders in chat transcript).
    TurnError(String),
    ApprovalRequest {
        tool: String,
        arguments: String,
    },
    ApprovalResolved {
        allow: bool,
    },
    QuestionRequest {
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

/// Result delivered asynchronously when background MCP startup completes.
struct McpConnectOutcome {
    start_gen: u64,
    work_dir: PathBuf,
    manager: McpManager,
    tools: Vec<Arc<dyn Tool>>,
    logs: Vec<(bool, String)>,
}

/// RAII guard ensuring `turn_running` is cleared even on panic, without ever
/// clobbering a newer session's running flag after a mid-turn session switch.
struct TurnRunningGuard {
    flag: Arc<AtomicBool>,
    my_gen: u64,
    active_gen: Arc<AtomicU64>,
}

impl Drop for TurnRunningGuard {
    fn drop(&mut self) {
        if self.active_gen.load(Ordering::SeqCst) == self.my_gen {
            self.flag.store(false, Ordering::SeqCst);
        }
    }
}

/// Spawn the background Tokio agent worker and return command/event handles.
pub fn spawn_runtime(
    initial_work_dir: PathBuf,
    initial_session_id: Option<String>,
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
    ev_tx: mpsc::UnboundedSender<RuntimeEvent>,
    remote_tx: broadcast::Sender<String>,
    approval_slot: Arc<Mutex<Option<oneshot::Sender<bool>>>>,
    question_slot: Arc<Mutex<Option<oneshot::Sender<AskUserAnswer>>>>,
    my_gen: u64,
    active_gen: Arc<AtomicU64>,
}

impl DesktopTurnUi {
    fn is_current(&self) -> bool {
        self.active_gen.load(Ordering::SeqCst) == self.my_gen
    }
}

#[async_trait]
impl TurnUi for DesktopTurnUi {
    async fn text_delta(&mut self, text: &str) {
        if !self.is_current() {
            return;
        }
        let _ = self.ev_tx.send(RuntimeEvent::TextDelta(text.to_string()));
        let _ = self
            .remote_tx
            .send(serde_json::json!({"type": "text_delta", "delta": text}).to_string());
    }

    async fn think_delta(&mut self, text: &str) {
        if !self.is_current() {
            return;
        }
        let _ = self.ev_tx.send(RuntimeEvent::ThinkDelta(text.to_string()));
    }

    async fn tool_start(&mut self, id: &str, name: &str, arguments: &str) {
        if !self.is_current() {
            return;
        }
        let summary: String = arguments.chars().take(120).collect();
        let _ = self.ev_tx.send(RuntimeEvent::ToolStart {
            id: id.to_string(),
            name: name.to_string(),
            arguments: arguments.to_string(),
        });
        let _ = self.remote_tx.send(
            serde_json::json!({"type": "tool_start", "tool": name, "summary": summary}).to_string(),
        );
    }

    async fn tool_end(&mut self, id: &str, name: &str, ok: bool, result: &str) {
        if !self.is_current() {
            return;
        }
        let _ = self.ev_tx.send(RuntimeEvent::ToolEnd {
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
        if !self.is_current() {
            return;
        }
        let _ = self.ev_tx.send(RuntimeEvent::StepRetrying {
            attempt: next_attempt,
            max_attempts,
            delay_ms,
            reason: reason.to_string(),
        });
    }

    async fn approve(&mut self, name: &str, arguments: &str) -> bool {
        if !self.is_current() {
            return false;
        }
        let (tx, rx) = oneshot::channel();
        *self.approval_slot.lock().await = Some(tx);
        let _ = self.ev_tx.send(RuntimeEvent::ApprovalRequest {
            tool: name.to_string(),
            arguments: arguments.to_string(),
        });
        let _ = self.remote_tx.send(
            serde_json::json!({"type": "approval", "tool": name, "arguments": arguments})
                .to_string(),
        );
        rx.await.unwrap_or(false)
    }

    async fn ask_user(&mut self, questions: &[UserQuestion]) -> AskUserAnswer {
        if !self.is_current() {
            return AskUserAnswer::Payload(serde_json::Value::Null);
        }
        let (tx, rx) = oneshot::channel();
        *self.question_slot.lock().await = Some(tx);
        let _ = self.ev_tx.send(RuntimeEvent::QuestionRequest {
            questions: questions.to_vec(),
        });
        rx.await
            .unwrap_or(AskUserAnswer::Payload(serde_json::Value::Null))
    }

    async fn notice(&mut self, message: &str) {
        if !self.is_current() {
            return;
        }
        let _ = self.ev_tx.send(RuntimeEvent::Notice(message.to_string()));
    }
}

struct RuntimeWorker {
    work_dir: PathBuf,
    store: SessionStore,
    /// Cached legacy sessions (refreshed in `spawn_blocking` on init/reload, mutated in place on rename/delete).
    cached_legacy: Arc<std::sync::RwLock<Vec<LegacySessionMeta>>>,
    legacy_sessions: HashMap<String, LegacySessionMeta>,
    raw_config: RawConfig,
    active_model_alias: String,
    active_thinking: String,
    active_session_title: String,
    active_session_id: String,
    active_session_is_blank: bool,
    agent_configured: bool,
    agent: Option<Arc<Mutex<Agent>>>,
    steer_slot: Option<Arc<lmcode_core::agent::SteerSlot>>,
    turn_running: Arc<AtomicBool>,
    session_gen: Arc<AtomicU64>,
    cancel_notify: Arc<Notify>,
    approval_slot: Arc<Mutex<Option<oneshot::Sender<bool>>>>,
    question_slot: Arc<Mutex<Option<oneshot::Sender<AskUserAnswer>>>>,
    plan_handle: PlanHandle,
    goal_handle: GoalHandle,
    cron_handle: CronHandle,
    background: Arc<BackgroundTaskManager>,
    subagent_log: SubagentLog,
    mcp_manager: Option<McpManager>,
    mcp_work_dir: Option<PathBuf>,
    mcp_start_gen: u64,
    pending_mcp_tools: Vec<Arc<dyn Tool>>,
    mcp_tx: mpsc::UnboundedSender<McpConnectOutcome>,
    memo_store: Option<Arc<MemoStore>>,
    skills: Vec<SkillDefinition>,
    ev_tx: mpsc::UnboundedSender<RuntimeEvent>,
    remote_tx: broadcast::Sender<String>,
    remote_status: Arc<std::sync::RwLock<RemoteStatusSnapshot>>,
}

impl RuntimeWorker {
    fn new(
        work_dir: PathBuf,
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
        let background = Arc::new(BackgroundTaskManager::new(home.join("tasks")));
        Self {
            work_dir,
            store: SessionStore::new(),
            cached_legacy: Arc::new(std::sync::RwLock::new(Vec::new())),
            legacy_sessions: HashMap::new(),
            raw_config: RawConfig::default(),
            active_model_alias: String::new(),
            active_thinking: "high".to_string(),
            active_session_title: "新对话".to_string(),
            active_session_id: String::new(),
            active_session_is_blank: true,
            agent_configured: false,
            agent: None,
            steer_slot: None,
            turn_running: Arc::new(AtomicBool::new(false)),
            session_gen: Arc::new(AtomicU64::new(1)),
            cancel_notify: Arc::new(Notify::new()),
            approval_slot: Arc::new(Mutex::new(None)),
            question_slot: Arc::new(Mutex::new(None)),
            plan_handle: Arc::new(Mutex::new(PlanMode::default())),
            goal_handle: Arc::new(Mutex::new(GoalMode::default())),
            cron_handle,
            background,
            subagent_log: Arc::new(std::sync::Mutex::new(Vec::new())),
            mcp_manager: None,
            mcp_work_dir: None,
            mcp_start_gen: 0,
            pending_mcp_tools: Vec::new(),
            mcp_tx,
            memo_store,
            skills: Vec::new(),
            ev_tx,
            remote_tx,
            remote_status,
        }
    }

    fn is_turn_running(&self) -> bool {
        self.turn_running.load(Ordering::SeqCst)
    }

    async fn drain_interactive_slots(&self) {
        if let Some(tx) = self.approval_slot.lock().await.take() {
            let _ = tx.send(false);
            let _ = self
                .ev_tx
                .send(RuntimeEvent::ApprovalResolved { allow: false });
            let _ = self
                .remote_tx
                .send(serde_json::json!({"type": "approval_resolved", "allow": false}).to_string());
        }
        if let Some(tx) = self.question_slot.lock().await.take() {
            let _ = tx.send(AskUserAnswer::Payload(serde_json::Value::Null));
        }
    }

    async fn begin_session_switch(&mut self) {
        self.session_gen.fetch_add(1, Ordering::SeqCst);
        if self.is_turn_running() {
            self.cancel_notify.notify_waiters();
        }
        self.drain_interactive_slots().await;
        self.turn_running.store(false, Ordering::SeqCst);
    }

    fn reject_if_turn_running(&self, action: &str) -> bool {
        if self.is_turn_running() {
            let _ = self.ev_tx.send(RuntimeEvent::Notice(format!(
                "当前轮次正在运行，请等待完成或按 Esc 中断后再{action}"
            )));
            true
        } else {
            false
        }
    }

    async fn flush_pending_mcp_tools_if_idle(&mut self) {
        if self.pending_mcp_tools.is_empty() || self.is_turn_running() {
            return;
        }
        if let Some(agent_arc) = &self.agent
            && let Ok(mut agent) = agent_arc.try_lock()
        {
            let tools = std::mem::take(&mut self.pending_mcp_tools);
            agent.extend_tools(tools);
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
        let (merged, legacy_map) = merge_all_sessions(rust_sessions, legacy);
        self.legacy_sessions = legacy_map;
        merged
    }

    async fn initialize(&mut self, resume_id: Option<String>) {
        self.load_raw_config();
        self.reload_legacy_cache().await;
        let all_sessions = self.merge_cached_sessions().await;

        // Pick a sensible initial work_dir from the most recent session if the
        // saved/default dir has no sessions yet.
        if !all_sessions.is_empty()
            && self.work_dir == dirs::home_dir().unwrap_or_default()
            && let Some(first_dir) = all_sessions
                .iter()
                .map(|s| PathBuf::from(&s.work_dir))
                .find(|p| p.is_dir())
        {
            self.work_dir = first_dir;
        }

        if let Some(id) = resume_id.as_deref()
            && let Some((session, override_bubbles)) =
                self.load_any_session(&self.work_dir.clone(), id).await
        {
            self.work_dir = PathBuf::from(&session.state.work_dir);
            self.attach_and_build_agent(session, override_bubbles).await;
            return;
        }

        // Start cleanly on the Welcome screen with an in-memory session (never
        // pollutes disk with empty sessions until the user sends a message).
        match self.create_blank_in_memory_session(&self.work_dir, false) {
            Ok(session) => self.attach_and_build_agent(session, None).await,
            Err(err) => {
                let _ = self
                    .ev_tx
                    .send(RuntimeEvent::Error(format!("创建初始会话失败: {err}")));
            }
        }
    }

    fn create_blank_in_memory_session(
        &self,
        work_dir: &Path,
        preserve_active_selection: bool,
    ) -> Result<lmcode_core::session::Session, lmcode_core::CoreError> {
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let model = if preserve_active_selection
            && !self.active_model_alias.trim().is_empty()
            && self
                .raw_config
                .models
                .contains_key(&self.active_model_alias)
        {
            self.active_model_alias.clone()
        } else {
            self.default_model_alias()
        };
        let thinking = if preserve_active_selection && !self.active_thinking.trim().is_empty() {
            self.active_thinking.clone()
        } else {
            self.default_thinking_level()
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
        // Try Rust store across any work_dir
        let store = self.store.clone();
        let all_rust = tokio::task::spawn_blocking(move || store.list_all().unwrap_or_default())
            .await
            .unwrap_or_default();
        if let Some(found) = all_rust.into_iter().find(|s| s.id == id)
            && let Ok(session) = self.store.load(Path::new(&found.work_dir), id)
        {
            return Some((session, None));
        }
        // Fallback: load from legacy `~/.lmcode/sessions/` (`wire.jsonl`)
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

    fn default_thinking_level(&self) -> String {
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
            if let Some(effort) = thinking_tbl.get("effort").and_then(|v| v.as_str()) {
                let norm = effort.trim().to_ascii_lowercase();
                if matches!(norm.as_str(), "off" | "low" | "medium" | "high" | "max") {
                    return norm;
                }
            }
        }
        if self.raw_config.default_thinking == Some(true) {
            "high".to_string()
        } else {
            "off".to_string()
        }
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
        // Put default model first for instant visibility.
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
                ModelChoice {
                    alias: alias.clone(),
                    label,
                }
            })
            .collect()
    }

    fn build_system_prompt(&self, skills: &[SkillDefinition]) -> String {
        let mut out = BASE_SYSTEM_PROMPT.to_string();
        // Inject user-level ~/.lmcode/AGENTS.md (including LMD Purge block)
        let user_agents = lmcode_core::config::lmcode_home().join("AGENTS.md");
        if let Ok(content) = std::fs::read_to_string(&user_agents)
            && !content.trim().is_empty()
        {
            out.push_str("\n\n");
            out.push_str(content.trim());
        }
        // Inject workspace AGENTS.md
        let project_agents = self.work_dir.join("AGENTS.md");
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

    fn collect_active_mcp_tools(&self) -> Vec<Arc<dyn Tool>> {
        let Some(mgr) = &self.mcp_manager else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for status in mgr.statuses() {
            out.extend(mgr.tools_for(&status.name));
        }
        out
    }

    async fn attach_and_build_agent(
        &mut self,
        session: lmcode_core::session::Session,
        override_bubbles: Option<Vec<HistoryBubble>>,
    ) {
        // Stop lingering background tasks from previous session (Win32 Job Object cleans children).
        self.background.stop_all("Switched session");

        let new_work_dir = PathBuf::from(&session.state.work_dir);
        let work_dir_unchanged = self.mcp_manager.is_some()
            && self.mcp_work_dir.as_deref() == Some(new_work_dir.as_path());
        self.work_dir = new_work_dir;

        self.active_thinking = if session.state.thinking.trim().is_empty() {
            self.default_thinking_level()
        } else {
            session.state.thinking.clone()
        };
        self.active_session_id = session.id().to_string();
        self.active_session_is_blank = session.messages.is_empty();
        self.active_session_title = session
            .state
            .title
            .clone()
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| "新对话".to_string());
        let chosen_alias = if !session.state.model.is_empty()
            && self.raw_config.models.contains_key(&session.state.model)
        {
            session.state.model.clone()
        } else {
            self.default_model_alias()
        };
        self.active_model_alias = chosen_alias.clone();

        // Reload per-session goal & plan handles.
        let goal_path = session.directory().join("goal.json");
        self.goal_handle = Arc::new(Mutex::new(GoalMode::with_path(goal_path)));
        self.plan_handle = Arc::new(Mutex::new(PlanMode::default()));
        if session.state.plan_mode {
            let mut plan = self.plan_handle.lock().await;
            let _ = plan.enter(&lmcode_core::config::lmcode_home(), false);
        }

        // Discover skills immediately (fast local read).
        self.skills = discover_skills(&self.work_dir);

        // Reuse existing MCP manager when staying in the same work_dir so we don't
        // respawn MCP processes or leak child trees on every session click.
        let existing_mcp_tools = if work_dir_unchanged {
            self.collect_active_mcp_tools()
        } else {
            // Drop old MCP servers before spawning new ones so old stdio trees die first.
            self.mcp_manager = None;
            self.mcp_work_dir = None;
            self.pending_mcp_tools.clear();
            Vec::new()
        };
        let mcp_statuses = self
            .mcp_manager
            .as_ref()
            .map(McpManager::statuses)
            .unwrap_or_default();

        // Resolve LLM provider (graceful fallback placeholder when config.toml has no key yet).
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
        self.agent_configured = configured;

        let (swappable, provider_slot) = SwappableProvider::new(Arc::clone(&provider_arc));
        let swappable_arc: Arc<dyn lmcode_llm::provider::ChatProvider> = Arc::new(swappable);

        // Assemble full tool suite.
        let lsp_registry = Arc::new(LspRegistry::default());
        let session_id_for_mem = session.id().to_string();

        let mut base_tools: Vec<Arc<dyn Tool>> = vec![
            Arc::new(ReadTool),
            Arc::new(WriteTool),
            Arc::new(EditTool),
            Arc::new(MultiEditTool),
            Arc::new(BashTool::with_background(Arc::clone(&self.background))),
            Arc::new(GrepTool),
            Arc::new(GlobTool),
            Arc::new(ReadGroupTool),
            Arc::new(TodoListTool::new(TodoList::new())),
            Arc::new(TaskListTool::new(Arc::clone(&self.background))),
            Arc::new(TaskOutputTool::new(Arc::clone(&self.background))),
            Arc::new(TaskStopTool::new(Arc::clone(&self.background))),
            Arc::new(FetchUrlTool::new()),
            Arc::new(LspTool::new(lsp_registry)),
            Arc::new(SkillTool::new(self.skills.clone())),
            Arc::new(AskUserQuestionTool::new()),
            Arc::new(EnterPlanModeTool::new(Arc::clone(&self.plan_handle))),
            Arc::new(ExitPlanModeTool::new(Arc::clone(&self.plan_handle))),
            Arc::new(CreateGoalTool::new(Arc::clone(&self.goal_handle))),
            Arc::new(GetGoalTool::new(Arc::clone(&self.goal_handle))),
            Arc::new(SetGoalBudgetTool::new(Arc::clone(&self.goal_handle))),
            Arc::new(UpdateGoalTool::new(Arc::clone(&self.goal_handle))),
            Arc::new(WriteGoalNoteTool::new(Arc::clone(&self.goal_handle))),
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
                self.work_dir.clone(),
                None,
            )));
            base_tools.push(Arc::new(MemoryWriteTool::new(
                Arc::clone(memo_store),
                self.work_dir.clone(),
                session_id_for_mem,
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
        // Include reused MCP tools before constructing SubagentRunner so subagents see MCP tools too.
        if !existing_mcp_tools.is_empty() {
            base_tools.extend(existing_mcp_tools);
        }

        let system_prompt = self.build_system_prompt(&self.skills);
        let mut agent = Agent::new(
            Arc::clone(&swappable_arc),
            Vec::new(),
            system_prompt,
            self.work_dir.clone(),
        );
        agent.attach_provider_slot(provider_slot);
        agent.apply_permission_config(&self.raw_config);
        agent.apply_loop_control_config(&self.raw_config);
        agent.set_compaction_limits(max_ctx, max_out);
        agent.set_image_in(image_in);
        agent.set_thinking_level(Some(self.active_thinking.clone()));
        agent.attach_plan(Arc::clone(&self.plan_handle));
        agent.attach_goal(Arc::clone(&self.goal_handle));
        agent.attach_cron(Arc::clone(&self.cron_handle));
        if let Some(memo_store) = &self.memo_store {
            agent.attach_memo_store(Arc::clone(memo_store));
        }

        // Wire subagent runner sharing parent live permissions & plan handle.
        let sub_runner = Arc::new(
            SubagentRunner::new(
                Arc::clone(&swappable_arc),
                base_tools.clone(),
                self.work_dir.clone(),
            )
            .with_log(Arc::clone(&self.subagent_log))
            .with_permissions(
                agent.permission_handle(),
                Some(Arc::clone(&self.plan_handle)),
            )
            .with_compaction_limits(max_ctx, max_out),
        );
        base_tools.push(Arc::new(AgentTool::new(Arc::clone(&sub_runner))));
        base_tools.push(Arc::new(WolfPackTool::new(sub_runner)));
        agent.extend_tools(base_tools);

        if let Some(perm) = session.state.permission.as_deref() {
            let mode = parse_permission_mode(perm);
            agent.set_permission_mode(mode);
        }
        let history_bubbles =
            override_bubbles.unwrap_or_else(|| messages_to_bubbles(&session.messages));
        agent.attach_session(session);
        agent.set_cancel_signal(Arc::clone(&self.cancel_notify));

        self.steer_slot = Some(agent.steer_slot());
        let snapshot = self.build_snapshot(&agent).await;
        self.update_remote_status(&snapshot);
        self.agent = Some(Arc::new(Mutex::new(agent)));

        let sessions = self.merge_cached_sessions().await;
        let _ = self.ev_tx.send(RuntimeEvent::SessionReady {
            snapshot,
            history: history_bubbles,
            sessions,
            available_models: self.available_models(),
            skills: self.skills.clone(),
            mcp_servers: mcp_statuses,
        });

        // Connect MCP servers asynchronously on a background task (never stall `run_loop`!).
        if !work_dir_unchanged {
            self.mcp_start_gen = self.mcp_start_gen.wrapping_add(1);
            let start_gen = self.mcp_start_gen;
            let work_dir = self.work_dir.clone();
            let mcp_tx = self.mcp_tx.clone();
            tokio::spawn(async move {
                let (manager, tools, logs) = McpManager::start_all(&work_dir).await;
                let _ = mcp_tx.send(McpConnectOutcome {
                    start_gen,
                    work_dir,
                    manager,
                    tools,
                    logs,
                });
            });
        }
    }

    async fn build_snapshot(&self, agent: &Agent) -> SessionSnapshot {
        let usage = agent.usage();
        let plan_mode = self.plan_handle.lock().await.is_active();
        let goal = self.goal_handle.lock().await.snapshot();
        let sid = agent.session_id().unwrap_or_default().to_string();
        let title = agent
            .session_title()
            .filter(|t| !t.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| self.active_session_title.clone());
        SessionSnapshot {
            session_id: sid,
            title,
            work_dir: self.work_dir.clone(),
            model: self.active_model_alias.clone(),
            thinking: self.active_thinking.clone(),
            permission: agent.permission_mode(),
            plan_mode,
            goal,
            context_tokens: agent.current_context_tokens(),
            total_tokens: usage.total.total(),
            llm_steps: usage.llm_steps,
            tool_calls: usage.tool_calls,
        }
    }

    fn update_remote_status(&self, snap: &SessionSnapshot) {
        if let Ok(mut guard) = self.remote_status.write() {
            guard.model = snap.model.clone();
            guard.session_id = snap.session_id.clone();
            guard.work_dir = snap.work_dir.display().to_string();
        }
    }

    async fn emit_panels_refresh(&self, include_mcp: bool) {
        let tasks = self.background.list();
        let subagents = self
            .subagent_log
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        let cron_tasks = self.cron_handle.lock().await.list().to_vec();
        let mcp_servers = if include_mcp {
            Some(
                self.mcp_manager
                    .as_ref()
                    .map(McpManager::statuses)
                    .unwrap_or_default(),
            )
        } else {
            None
        };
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
            skills: self.skills.clone(),
            memos,
            artifacts,
        });
    }

    async fn handle_mcp_connected(&mut self, outcome: McpConnectOutcome) {
        // Stale connection from an earlier project switch — drop cleanly so its children exit.
        if outcome.start_gen != self.mcp_start_gen {
            return;
        }
        for (ok, line) in &outcome.logs {
            if !ok {
                let _ = self.ev_tx.send(RuntimeEvent::Notice(line.clone()));
            }
        }
        self.mcp_manager = Some(outcome.manager);
        self.mcp_work_dir = Some(outcome.work_dir);
        if !outcome.tools.is_empty() {
            if !self.is_turn_running()
                && let Some(agent_arc) = &self.agent
                && let Ok(mut agent) = agent_arc.try_lock()
            {
                agent.extend_tools(outcome.tools);
            } else {
                self.pending_mcp_tools.extend(outcome.tools);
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

            self.flush_pending_mcp_tools_if_idle().await;

            match cmd {
                RuntimeCommand::Shutdown => {
                    self.session_gen.fetch_add(1, Ordering::SeqCst);
                    self.cancel_notify.notify_waiters();
                    self.drain_interactive_slots().await;
                    self.background.stop_all("Desktop shutting down");
                    self.mcp_manager = None;
                    break;
                }
                RuntimeCommand::RespondApproval { allow } => {
                    if let Some(tx) = self.approval_slot.lock().await.take() {
                        let _ = tx.send(allow);
                    }
                    let _ = self.ev_tx.send(RuntimeEvent::ApprovalResolved { allow });
                    let _ = self.remote_tx.send(
                        serde_json::json!({"type": "approval_resolved", "allow": allow})
                            .to_string(),
                    );
                }
                RuntimeCommand::RespondQuestion { answer } => {
                    if let Some(tx) = self.question_slot.lock().await.take() {
                        let _ = tx.send(answer);
                    }
                }
                RuntimeCommand::CancelTurn => {
                    self.cancel_notify.notify_waiters();
                    self.drain_interactive_slots().await;
                }
                RuntimeCommand::SteerPrompt { text } => {
                    if let Some(slot) = &self.steer_slot {
                        if slot.submit(&text) {
                            let _ = self
                                .ev_tx
                                .send(RuntimeEvent::Notice("已将追加指令插入当前轮次".to_string()));
                        } else {
                            self.active_session_is_blank = false;
                            self.spawn_turn(text, Vec::new());
                        }
                    }
                }
                RuntimeCommand::SendPrompt { text, images } => {
                    if self.is_turn_running()
                        && let Some(slot) = &self.steer_slot
                        && slot.submit(&text)
                    {
                        let _ = self.ev_tx.send(RuntimeEvent::Notice(
                            "当前轮次运行中，消息已作为追问插入".to_string(),
                        ));
                        continue;
                    }
                    self.active_session_is_blank = false;
                    self.spawn_turn(text, images);
                }
                RuntimeCommand::RemotePrompt { text } => {
                    if self.is_turn_running()
                        && let Some(slot) = &self.steer_slot
                        && slot.submit(&text)
                    {
                        let _ = self.ev_tx.send(RuntimeEvent::UserMessage {
                            text: text.clone(),
                            images: Vec::new(),
                        });
                        let _ = self
                            .ev_tx
                            .send(RuntimeEvent::Notice("远程追问已插入当前轮次".to_string()));
                        continue;
                    }
                    let _ = self.ev_tx.send(RuntimeEvent::UserMessage {
                        text: text.clone(),
                        images: Vec::new(),
                    });
                    self.active_session_is_blank = false;
                    self.spawn_turn(text, Vec::new());
                }
                RuntimeCommand::NewSession { work_dir } => {
                    let preserve_selection = self.active_session_is_blank;
                    self.begin_session_switch().await;
                    self.load_raw_config();
                    match self.create_blank_in_memory_session(&work_dir, preserve_selection) {
                        Ok(session) => self.attach_and_build_agent(session, None).await,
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
                    self.begin_session_switch().await;
                    self.load_raw_config();
                    match self.load_any_session(&work_dir, &session_id).await {
                        Some((session, override_bubbles)) => {
                            self.attach_and_build_agent(session, override_bubbles).await;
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
                    if deleted {
                        if was_active {
                            self.begin_session_switch().await;
                            if let Ok(session) =
                                self.create_blank_in_memory_session(&self.work_dir, true)
                            {
                                self.attach_and_build_agent(session, None).await;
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
                    let is_active = self.active_session_id == session_id;
                    if is_active && self.reject_if_turn_running("重命名当前会话") {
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
                            if is_active && let Some(agent_arc) = &self.agent {
                                let mut agent = agent_arc.lock().await;
                                self.active_session_title = trimmed.clone();
                                let _ = agent.rename_session(&trimmed);
                                let snap = self.build_snapshot(&agent).await;
                                let _ = self.ev_tx.send(RuntimeEvent::SnapshotUpdated(snap));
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
                    if self.reject_if_turn_running("分叉会话到工作树") {
                        continue;
                    }
                    let Some(agent_arc) = &self.agent else {
                        continue;
                    };
                    let source_id = {
                        let mut agent = agent_arc.lock().await;
                        // Flush in-memory / legacy session to rust-sessions so `fork_into` finds it on disk.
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
                        &self.work_dir,
                        &source_id,
                        &target_work_dir,
                        &new_id,
                        Some(&format!("Worktree: {branch}")),
                        Some(wt),
                    ) {
                        Ok(session) => {
                            self.begin_session_switch().await;
                            let _ = self
                                .ev_tx
                                .send(RuntimeEvent::Notice(format!("已分叉会话到工作树 {branch}")));
                            self.attach_and_build_agent(session, None).await;
                        }
                        Err(err) => {
                            let _ = self
                                .ev_tx
                                .send(RuntimeEvent::Error(format!("工作树切换失败: {err}")));
                        }
                    }
                }
                RuntimeCommand::ExportSession { output_path } => {
                    if self.reject_if_turn_running("导出会话") {
                        continue;
                    }
                    let Some(agent_arc) = &self.agent else {
                        continue;
                    };
                    let (sid, history) = {
                        let mut agent = agent_arc.lock().await;
                        let _ = agent.save_session();
                        let sid = agent.session_id().unwrap_or("session").to_string();
                        let history = agent.history().to_vec();
                        (sid, history)
                    };
                    let work_dir = self.work_dir.clone();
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
                    if self.reject_if_turn_running("切换模型") {
                        continue;
                    }
                    self.load_raw_config();
                    let Some(agent_arc) = &self.agent else {
                        continue;
                    };
                    match resolve_model(&self.raw_config, Some(&alias)).and_then(|r| {
                        let max_ctx = r.max_context_size.unwrap_or(128_000);
                        let max_out = r.max_output_size.unwrap_or(8_192);
                        let image_in = r.image_in;
                        let video_in = r.video_in;
                        let cfg = r.into_provider_config();
                        create_provider(cfg)
                            .map(|p| (p, max_ctx, max_out, image_in, video_in))
                            .map_err(|e| lmcode_core::CoreError::Config(e.to_string()))
                    }) {
                        Ok((provider, max_ctx, max_out, image_in, video_in)) => {
                            self.active_model_alias = alias.clone();
                            self.agent_configured = true;
                            let mut agent = agent_arc.lock().await;
                            agent.set_provider(provider);
                            agent.set_compaction_limits(max_ctx, max_out);
                            agent.set_image_in(image_in);
                            agent.remove_tools_by_prefix("ReadMediaFile");
                            if let Some(media) = ReadMediaFileTool::new(image_in, video_in) {
                                agent.extend_tools(vec![Arc::new(media)]);
                            }
                            let _ = agent.persist_model(&alias);
                            let snap = self.build_snapshot(&agent).await;
                            self.update_remote_status(&snap);
                            let _ = self.ev_tx.send(RuntimeEvent::SnapshotUpdated(snap));
                        }
                        Err(err) => {
                            let _ = self
                                .ev_tx
                                .send(RuntimeEvent::Error(format!("切换模型失败: {err}")));
                        }
                    }
                }
                RuntimeCommand::SetThinking { level } => {
                    if self.reject_if_turn_running("切换思考强度") {
                        continue;
                    }
                    self.active_thinking = level.clone();
                    if let Some(agent_arc) = &self.agent {
                        let mut agent = agent_arc.lock().await;
                        agent.set_thinking_level(Some(level.clone()));
                        let _ = agent.persist_thinking(&level);
                        let snap = self.build_snapshot(&agent).await;
                        let _ = self.ev_tx.send(RuntimeEvent::SnapshotUpdated(snap));
                    }
                }
                RuntimeCommand::SetPermission { mode } => {
                    if self.reject_if_turn_running("切换权限模式") {
                        continue;
                    }
                    if let Some(agent_arc) = &self.agent {
                        let mut agent = agent_arc.lock().await;
                        agent.set_permission_mode(mode);
                        let label = match mode {
                            PermissionMode::Manual => "manual",
                            PermissionMode::Auto => "auto",
                            PermissionMode::Yolo => "yolo",
                        };
                        let _ = agent.persist_permission(label);
                        let snap = self.build_snapshot(&agent).await;
                        let _ = self.ev_tx.send(RuntimeEvent::SnapshotUpdated(snap));
                    }
                }
                RuntimeCommand::SetPlanMode { enabled } => {
                    if self.reject_if_turn_running("切换 Plan 模式") {
                        continue;
                    }
                    {
                        let mut plan = self.plan_handle.lock().await;
                        if enabled && !plan.is_active() {
                            let _ = plan.enter(&lmcode_core::config::lmcode_home(), false);
                        } else if !enabled && plan.is_active() {
                            plan.exit();
                        }
                    }
                    if let Some(agent_arc) = &self.agent {
                        let mut agent = agent_arc.lock().await;
                        let _ = agent.persist_plan_mode(enabled);
                        let snap = self.build_snapshot(&agent).await;
                        let _ = self.ev_tx.send(RuntimeEvent::SnapshotUpdated(snap));
                    }
                }
                RuntimeCommand::CreateGoal { objective, replace } => {
                    if self.reject_if_turn_running("设置长期目标") {
                        continue;
                    }
                    let res = self
                        .goal_handle
                        .lock()
                        .await
                        .create(&objective, None, replace);
                    match res {
                        Ok(_) => {
                            if let Some(agent_arc) = &self.agent {
                                let agent = agent_arc.lock().await;
                                let snap = self.build_snapshot(&agent).await;
                                let _ = self.ev_tx.send(RuntimeEvent::SnapshotUpdated(snap));
                            }
                        }
                        Err(err) => {
                            let _ = self
                                .ev_tx
                                .send(RuntimeEvent::Error(format!("创建目标失败: {err}")));
                        }
                    }
                }
                RuntimeCommand::UpdateGoalStatus { status } => {
                    if self.reject_if_turn_running("更新目标状态") {
                        continue;
                    }
                    let _ = self.goal_handle.lock().await.update_status(status, None);
                    if let Some(agent_arc) = &self.agent {
                        let agent = agent_arc.lock().await;
                        let snap = self.build_snapshot(&agent).await;
                        let _ = self.ev_tx.send(RuntimeEvent::SnapshotUpdated(snap));
                    }
                }
                RuntimeCommand::CancelGoal => {
                    if self.reject_if_turn_running("取消目标") {
                        continue;
                    }
                    self.goal_handle.lock().await.clear();
                    if let Some(agent_arc) = &self.agent {
                        let agent = agent_arc.lock().await;
                        let snap = self.build_snapshot(&agent).await;
                        let _ = self.ev_tx.send(RuntimeEvent::SnapshotUpdated(snap));
                    }
                }
                RuntimeCommand::Compact { instruction } => {
                    if self.reject_if_turn_running("压缩上下文") {
                        continue;
                    }
                    self.spawn_compact(instruction);
                }
                RuntimeCommand::Undo { count } => {
                    if self.reject_if_turn_running("撤销对话") {
                        continue;
                    }
                    let Some(agent_arc) = &self.agent else {
                        continue;
                    };
                    let mut agent = agent_arc.lock().await;
                    let before = agent.history().len();
                    agent.undo(count);
                    let after = agent.history().len();
                    if after == before {
                        drop(agent);
                        let _ = self
                            .ev_tx
                            .send(RuntimeEvent::Notice("当前没有可撤销的对话轮次".to_string()));
                        continue;
                    }
                    let _ = agent.save_session();
                    let snap = self.build_snapshot(&agent).await;
                    let history = messages_to_bubbles(agent.history());
                    self.active_session_is_blank = agent.history().is_empty();
                    drop(agent);
                    let sessions = self.merge_cached_sessions().await;
                    let _ = self.ev_tx.send(RuntimeEvent::SessionReady {
                        snapshot: snap,
                        history,
                        sessions,
                        available_models: self.available_models(),
                        skills: self.skills.clone(),
                        mcp_servers: self
                            .mcp_manager
                            .as_ref()
                            .map(McpManager::statuses)
                            .unwrap_or_default(),
                    });
                    let _ = self
                        .ev_tx
                        .send(RuntimeEvent::Notice("已撤销最近一轮对话".to_string()));
                }
                RuntimeCommand::ReloadConfig => {
                    if self.reject_if_turn_running("热重载配置") {
                        continue;
                    }
                    self.begin_session_switch().await;
                    self.load_raw_config();
                    self.reload_legacy_cache().await;
                    let sid = if !self.active_session_id.is_empty() {
                        Some(self.active_session_id.clone())
                    } else {
                        None
                    };
                    if let Some(id) = sid
                        && let Some((session, bubbles)) =
                            self.load_any_session(&self.work_dir.clone(), &id).await
                    {
                        self.attach_and_build_agent(session, bubbles).await;
                        let _ = self
                            .ev_tx
                            .send(RuntimeEvent::Notice("配置已热重载并生效".to_string()));
                    } else if let Ok(session) =
                        self.create_blank_in_memory_session(&self.work_dir, false)
                    {
                        self.attach_and_build_agent(session, None).await;
                        let _ = self
                            .ev_tx
                            .send(RuntimeEvent::Notice("配置已热重载并生效".to_string()));
                    }
                }
                RuntimeCommand::RefreshAllPanels => {
                    self.emit_panels_refresh(true).await;
                }
                RuntimeCommand::StopBackgroundTask { task_id } => {
                    match self.background.stop(&task_id, "用户在桌面端停止") {
                        Ok(_) => {
                            let _ = self
                                .ev_tx
                                .send(RuntimeEvent::Notice(format!("已停止后台任务 {task_id}")));
                            self.emit_panels_refresh(false).await;
                        }
                        Err(err) => {
                            let _ = self.ev_tx.send(RuntimeEvent::Error(err));
                        }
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
                    if self.reject_if_turn_running("启停 MCP 服务") {
                        continue;
                    }
                    let prefix = format!("mcp__{}__", lmcode_mcp::sanitize_name_part(&name));
                    if let Some(mgr) = self.mcp_manager.as_mut() {
                        if enable {
                            match mgr.enable(&name).await {
                                Ok(tools) => {
                                    if let Some(agent_arc) = &self.agent {
                                        let mut agent = agent_arc.lock().await;
                                        agent.remove_tools_by_prefix(&prefix);
                                        agent.extend_tools(tools);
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
                            if let Some(agent_arc) = &self.agent {
                                agent_arc.lock().await.remove_tools_by_prefix(&prefix);
                            }
                            let _ = self
                                .ev_tx
                                .send(RuntimeEvent::Notice(format!("MCP 服务 `{name}` 已停止")));
                        }
                    }
                    self.emit_panels_refresh(true).await;
                }
                RuntimeCommand::McpInstall { name, config_json } => {
                    if self.reject_if_turn_running("安装 MCP 服务") {
                        continue;
                    }
                    let prefix = format!("mcp__{}__", lmcode_mcp::sanitize_name_part(&name));
                    if let Some(mgr) = self.mcp_manager.as_mut() {
                        match mgr.install(&name, &config_json).await {
                            Ok(()) => {
                                let tools = mgr.tools_for(&name);
                                if let Some(agent_arc) = &self.agent {
                                    let mut agent = agent_arc.lock().await;
                                    agent.remove_tools_by_prefix(&prefix);
                                    agent.extend_tools(tools);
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
                    if self.reject_if_turn_running("卸载 MCP 服务") {
                        continue;
                    }
                    let prefix = format!("mcp__{}__", lmcode_mcp::sanitize_name_part(&name));
                    if let Some(mgr) = self.mcp_manager.as_mut() {
                        match mgr.uninstall(&name).await {
                            Ok(_) => {
                                if let Some(agent_arc) = &self.agent {
                                    agent_arc.lock().await.remove_tools_by_prefix(&prefix);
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
                    if self.reject_if_turn_running("触发 Skill") {
                        continue;
                    }
                    let prompt = if args.trim().is_empty() {
                        format!("请使用 Skill `{name}` 完成当前任务。")
                    } else {
                        format!("请使用 Skill `{name}` 处理：{args}")
                    };
                    let _ = self.ev_tx.send(RuntimeEvent::UserMessage {
                        text: prompt.clone(),
                        images: Vec::new(),
                    });
                    self.active_session_is_blank = false;
                    self.spawn_turn(prompt, Vec::new());
                }
                RuntimeCommand::SearchMemos { query } => {
                    let memos = if let Some(store) = &self.memo_store {
                        let all = store.all().unwrap_or_default();
                        if query.trim().is_empty() {
                            all
                        } else {
                            let cwd_str = self.work_dir.to_string_lossy().replace('\\', "/");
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
                    if self.is_turn_running() || !self.agent_configured || self.agent.is_none() {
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
                            text: format!("[定时任务触发]\n{summary_body}"),
                            images: Vec::new(),
                        });
                        self.active_session_is_blank = false;
                        self.spawn_turn(combined, Vec::new());
                    }
                }
            }
        }
    }

    fn spawn_compact(&self, instruction: Option<String>) {
        let Some(agent_arc) = self.agent.as_ref().map(Arc::clone) else {
            return;
        };
        let my_gen = self.session_gen.load(Ordering::SeqCst);
        let active_gen = Arc::clone(&self.session_gen);
        self.turn_running.store(true, Ordering::SeqCst);
        let turn_running = Arc::clone(&self.turn_running);
        let ev_tx = self.ev_tx.clone();
        let plan_handle = Arc::clone(&self.plan_handle);
        let goal_handle = Arc::clone(&self.goal_handle);
        let work_dir = self.work_dir.clone();
        let model = self.active_model_alias.clone();
        let thinking = self.active_thinking.clone();
        let fallback_title = self.active_session_title.clone();
        let store = self.store.clone();
        let cached_legacy = Arc::clone(&self.cached_legacy);
        let available_models = self.available_models();
        let skills = self.skills.clone();
        let mcp_servers = self
            .mcp_manager
            .as_ref()
            .map(McpManager::statuses)
            .unwrap_or_default();

        tokio::spawn(async move {
            let _guard = TurnRunningGuard {
                flag: turn_running,
                my_gen,
                active_gen: Arc::clone(&active_gen),
            };
            let _ = ev_tx.send(RuntimeEvent::Notice("正在压缩对话上下文…".to_string()));
            let mut agent = agent_arc.lock().await;
            let result = agent.compact_now(instruction.as_deref()).await;
            if active_gen.load(Ordering::SeqCst) != my_gen {
                return;
            }
            match result {
                Ok(outcome) => {
                    let _ = agent.save_session();
                    let usage = agent.usage();
                    let sid = agent.session_id().unwrap_or_default().to_string();
                    let title = agent
                        .session_title()
                        .filter(|t| !t.trim().is_empty())
                        .map(str::to_string)
                        .unwrap_or(fallback_title);
                    let plan_mode = plan_handle.lock().await.is_active();
                    let goal = goal_handle.lock().await.snapshot();
                    let snap = SessionSnapshot {
                        session_id: sid,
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
                    let _ = ev_tx.send(RuntimeEvent::SessionReady {
                        snapshot: snap,
                        history,
                        sessions,
                        available_models,
                        skills,
                        mcp_servers,
                    });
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

    fn spawn_turn(&self, text: String, images: Vec<String>) {
        let Some(agent_arc) = self.agent.as_ref().map(Arc::clone) else {
            let _ = self
                .ev_tx
                .send(RuntimeEvent::Error("Agent 尚未就绪".to_string()));
            return;
        };
        let my_gen = self.session_gen.load(Ordering::SeqCst);
        let active_gen = Arc::clone(&self.session_gen);
        self.turn_running.store(true, Ordering::SeqCst);
        let turn_running = Arc::clone(&self.turn_running);
        let ev_tx = self.ev_tx.clone();
        let remote_tx = self.remote_tx.clone();
        let approval_slot = Arc::clone(&self.approval_slot);
        let question_slot = Arc::clone(&self.question_slot);
        let plan_handle = Arc::clone(&self.plan_handle);
        let goal_handle = Arc::clone(&self.goal_handle);
        let work_dir = self.work_dir.clone();
        let model = self.active_model_alias.clone();
        let thinking = self.active_thinking.clone();
        let fallback_title = self.active_session_title.clone();
        let store = self.store.clone();
        let cached_legacy = Arc::clone(&self.cached_legacy);
        let background = Arc::clone(&self.background);
        let subagent_log = Arc::clone(&self.subagent_log);
        let cron_handle = Arc::clone(&self.cron_handle);
        let memo_store = self.memo_store.clone();
        let skills = self.skills.clone();

        tokio::spawn(async move {
            let _guard = TurnRunningGuard {
                flag: turn_running,
                my_gen,
                active_gen: Arc::clone(&active_gen),
            };
            let _ = ev_tx.send(RuntimeEvent::TurnStarted);
            let mut ui = DesktopTurnUi {
                ev_tx: ev_tx.clone(),
                remote_tx: remote_tx.clone(),
                approval_slot,
                question_slot,
                my_gen,
                active_gen: Arc::clone(&active_gen),
            };
            let mut agent = agent_arc.lock().await;
            let outcome = agent.run_turn_with_images(&text, &images, &mut ui).await;
            let usage = agent.usage();
            let sid = agent.session_id().unwrap_or_default().to_string();
            let title = agent
                .session_title()
                .filter(|t| !t.trim().is_empty())
                .map(str::to_string)
                .unwrap_or(fallback_title);
            let plan_mode = plan_handle.lock().await.is_active();
            let goal = goal_handle.lock().await.snapshot();
            let snapshot = SessionSnapshot {
                session_id: sid,
                title,
                work_dir: work_dir.clone(),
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
            drop(agent);

            // If user already switched sessions while this turn was winding down, do NOT
            // overwrite the new session's UI state or snapshot.
            if active_gen.load(Ordering::SeqCst) != my_gen {
                return;
            }

            // Release `turn_running` before emitting `TurnFinished` so any immediate UI
            // command triggered by `TurnFinished` sees idle state.
            drop(_guard);
            let _ = remote_tx.send(serde_json::json!({"type": "turn_done"}).to_string());

            match outcome {
                Ok(done) => {
                    let _ = ev_tx.send(RuntimeEvent::TurnFinished {
                        steps: done.steps,
                        interrupted: done.interrupted,
                        snapshot,
                    });
                }
                Err(err) => {
                    let err_text = format!("执行失败: {err}");
                    let _ = remote_tx.send(
                        serde_json::json!({"type": "error", "message": err_text}).to_string(),
                    );
                    let _ = ev_tx.send(RuntimeEvent::TurnError(err_text));
                    let _ = ev_tx.send(RuntimeEvent::TurnFinished {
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
