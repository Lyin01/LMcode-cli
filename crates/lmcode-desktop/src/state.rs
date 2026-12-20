//! Complete Elm application state and message catalog for LMcode Native Desktop.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use iced::widget::{image, markdown, qr_code, scrollable, text_editor};
use lmcode_core::background::BackgroundTaskInfo;
use lmcode_core::config::{FileSandboxMode, PermissionMode, RawConfig};
use lmcode_core::cron::CronTask;
use lmcode_core::goal::GoalStatus;
use lmcode_core::mcp_manager::McpServerStatus;
use lmcode_core::session::SessionState;
use lmcode_core::skill::SkillDefinition;
use lmcode_core::subagent::SubagentRun;
use lmcode_core::tools::ask_user::UserQuestion;
use lmcode_memory::MemoryMemo;
use tokio::sync::{Mutex, mpsc};

use crate::runtime::{
    ArtifactEntry, HistoryBubble, InboxItem, ModelChoice, RuntimeEvent, RuntimeHandles,
    SessionSnapshot,
};
use crate::services::attachments::PendingAttachment;
use crate::services::git::{
    DiffSectionKind, GitFileDiff, GitRepoSnapshot, HunkAction, WorktreeEntry,
};
use crate::services::purge::{PresetApplyMode, PurgePreset, PurgeSkill, PurgeStatus};
use crate::services::remote::{RemoteInfo, RemoteService};
use crate::services::system::{NativeOsHandles, SystemAction};
use crate::services::terminal::{ProjectTerminal, TerminalEvent};
use crate::services::updater::{ReleaseInfo, UpdateStatus};
use crate::services::usage::ProviderUsageSnapshot;
use crate::services::window_state::DesktopState;
use crate::theme::ThemeMode;

pub const CHAT_SCROLL_ID: &str = "lmcode-chat-scroll";
pub const TERMINAL_SCROLL_ID: &str = "lmcode-terminal-scroll";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarTab {
    Recent,
    Projects,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RightPanel {
    GitReview,
    Terminal,
    Extensions,
    Memory,
    Automations,
    Tasks,
    Inbox,
    Artifacts,
    Purge,
    Remote,
    Settings,
    Shortcuts,
}

impl RightPanel {
    pub fn title(self) -> &'static str {
        match self {
            Self::GitReview => "Git 审查与 Worktrees",
            Self::Terminal => "项目终端",
            Self::Extensions => "技能与 MCP",
            Self::Memory => "记忆库",
            Self::Automations => "自动化与定时任务",
            Self::Tasks => "后台任务与子代理",
            Self::Inbox => "收件箱",
            Self::Artifacts => "计划与产物",
            Self::Purge => "LMD Purge 清洗",
            Self::Remote => "局域网远程连接",
            Self::Settings => "设置",
            Self::Shortcuts => "快捷键",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitTab {
    Changes,
    Worktrees,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtensionsTab {
    Mcp,
    Skills,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TasksTab {
    Background,
    Subagents,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PurgeTab {
    Override,
    Presets,
    Rules,
    Skills,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsTab {
    Providers,
    Models,
    Safety,
    LoopControl,
    RawConfig,
    Updates,
}

/// Live multitasking status badge shown on sidebar sessions & Tasks panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionActivity {
    Running,
    WaitingApproval,
    WaitingQuestion,
    CompletedUnread,
    FailedUnread,
}

impl SessionActivity {
    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Running | Self::WaitingApproval | Self::WaitingQuestion
        )
    }

    pub fn sort_rank(self) -> u8 {
        match self {
            Self::WaitingApproval => 0,
            Self::WaitingQuestion => 1,
            Self::Running => 2,
            Self::FailedUnread => 3,
            Self::CompletedUnread => 4,
        }
    }
}

/// Summary row for the sidebar "进行中的任务" strip and Tasks panel.
#[derive(Debug, Clone)]
pub struct ParallelSessionSummary {
    pub session_id: String,
    pub title: String,
    pub work_dir: PathBuf,
    pub model: String,
    pub activity: SessionActivity,
    pub is_focused: bool,
}

/// Live in-memory buffer for a non-focused session running or cached in the background.
pub struct BackgroundSessionBuffer {
    pub snapshot: SessionSnapshot,
    pub messages: Vec<ChatEntry>,
    pub turn_running: bool,
    pub retry_banner: Option<String>,
    pub pending_approval: Option<PendingApproval>,
    pub pending_question: Option<PendingQuestionState>,
    pub composer_draft: String,
    pub activity: Option<SessionActivity>,
}

#[derive(Debug)]
pub enum ChatEntry {
    User {
        text: String,
        attachment_labels: Vec<String>,
        image_handles: Vec<image::Handle>,
    },
    Assistant {
        raw_text: String,
        markdown: Box<markdown::Content>,
        thinking: String,
        thinking_expanded: bool,
        thinking_user_toggled: bool,
        thinking_started_at: Option<Instant>,
        thinking_duration_ms: Option<u64>,
    },
    ToolCall {
        id: String,
        name: String,
        arguments: String,
        output: String,
        ok: Option<bool>,
        expanded: bool,
    },
    Notice {
        text: String,
        is_error: bool,
    },
}

impl ChatEntry {
    pub fn from_history(bubble: HistoryBubble) -> Self {
        match bubble.role.as_str() {
            "user" => Self::User {
                text: bubble.text,
                attachment_labels: Vec::new(),
                image_handles: Vec::new(),
            },
            "tool" => Self::ToolCall {
                id: uuid::Uuid::new_v4().to_string(),
                name: bubble.tool_name.unwrap_or_else(|| "Tool".to_string()),
                arguments: bubble.tool_arguments.unwrap_or_default(),
                output: bubble.text,
                ok: bubble.tool_ok,
                expanded: false,
            },
            "notice" => Self::Notice {
                text: bubble.text,
                is_error: false,
            },
            _ => Self::Assistant {
                markdown: Box::new(markdown::Content::parse(&bubble.text)),
                raw_text: bubble.text,
                thinking: bubble.thinking,
                thinking_expanded: false,
                thinking_user_toggled: false,
                thinking_started_at: None,
                thinking_duration_ms: None,
            },
        }
    }

    /// Seal thinking timer and auto-collapse (unless the user explicitly toggled it).
    pub fn finalize_thinking(&mut self) {
        if let Self::Assistant {
            thinking_started_at,
            thinking_duration_ms,
            thinking_expanded,
            thinking_user_toggled,
            ..
        } = self
        {
            if let Some(started) = thinking_started_at.take() {
                *thinking_duration_ms = Some(started.elapsed().as_millis() as u64);
            }
            if !*thinking_user_toggled {
                *thinking_expanded = false;
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct PendingApproval {
    pub tool: String,
    pub arguments: String,
}

#[derive(Debug, Clone)]
pub struct PendingQuestionState {
    pub questions: Vec<UserQuestion>,
    /// Selected option indices per question index (ordered deterministically).
    pub selected: HashMap<usize, BTreeSet<usize>>,
    /// Optional custom "Other" text per question index.
    pub custom_text: HashMap<usize, String>,
}

impl PendingQuestionState {
    pub fn new(questions: Vec<UserQuestion>) -> Self {
        Self {
            questions,
            selected: HashMap::new(),
            custom_text: HashMap::new(),
        }
    }

    pub fn build_answer_json(&self) -> serde_json::Value {
        let mut answers = serde_json::Map::new();
        for (idx, q) in self.questions.iter().enumerate() {
            let custom = self
                .custom_text
                .get(&idx)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let mut chosen: Vec<String> = self
                .selected
                .get(&idx)
                .into_iter()
                .flat_map(|set| set.iter().copied())
                .filter_map(|opt_idx| q.options.get(opt_idx).map(|o| o.label.clone()))
                .collect();
            let val_str = if q.multi_select {
                if let Some(other) = custom {
                    chosen.push(other);
                }
                chosen.join(", ")
            } else if let Some(other) = custom {
                other
            } else {
                chosen.into_iter().next().unwrap_or_default()
            };
            if !val_str.is_empty() {
                answers.insert(q.question.clone(), serde_json::Value::String(val_str));
            }
        }
        serde_json::json!({ "answers": answers })
    }
}

#[derive(Debug, Clone)]
pub enum Message {
    // ── Runtime & System subscriptions ──────────────────────────
    RuntimeBatch(Vec<RuntimeEvent>),
    TerminalBatch(Vec<TerminalEvent>),
    SystemTick,
    WindowResized(iced::Size),
    WindowCloseRequested(iced::window::Id),
    KeyboardShortcut(ShortcutAction),

    // ── Navigation & Appearance ─────────────────────────────────
    ToggleTheme,
    ToggleSidebar,
    SetSidebarTab(SidebarTab),
    ToggleProjectGroup(String),
    SidebarSearchChanged(String),
    TogglePanel(RightPanel),
    ClosePanel,
    DismissToast,
    OpenUrl(String),
    OpenLocalPath(PathBuf),
    RevealInExplorer(PathBuf),
    OpenInVscode(PathBuf),
    CopyText(String),

    // ── Session lifecycle ───────────────────────────────────────
    NewSession,
    OpenNewWindow,
    CancelSessionTurn(String),
    PickProjectDirectory,
    ProjectDirectoryPicked(Option<PathBuf>),
    SelectProjectWorkDir(String),
    ResumeSession(PathBuf, String),
    DeleteSession(PathBuf, String),
    TogglePinSession(String),
    StartRenameSession(PathBuf, String, String),
    RenameDraftChanged(String),
    ConfirmRenameSession,
    CancelRenameSession,
    ExportSessionDialog,
    ExportSessionChosen(Option<PathBuf>),

    // ── Chat, Composer, Attachments & Controls ──────────────────
    ChatScrolled(scrollable::Viewport),
    ScrollToBottom,
    ComposerAction(text_editor::Action),
    SendOrSteer,
    CancelTurn,
    PickAttachments,
    AttachmentsLoaded(Result<Vec<PendingAttachment>, String>),
    PasteClipboardImage,
    ClipboardImageLoaded(Result<Option<PendingAttachment>, String>),
    RemoveAttachment(String),
    ToggleThinkingBlock(usize),
    ToggleToolBlock(usize),
    SwitchModel(String),
    SwitchThinking(String),
    SwitchPermission(PermissionMode),
    TogglePlanMode,
    CompactSession,
    UndoTurn,
    ToggleGoalBar,
    GoalDraftChanged(String),
    CreateGoal,
    UpdateGoalStatus(GoalStatus),
    CancelGoal,
    ToggleSlashPalette,
    RunSlashCommand(String),
    ApproveTool(bool),
    QuestionToggleOption(usize, usize),
    QuestionCustomChanged(usize, String),
    SubmitQuestion,
    DismissQuestion,

    // ── Git Review & Worktrees ──────────────────────────────────
    SetGitTab(GitTab),
    RefreshGit,
    GitLoaded(GitRepoSnapshot),
    SelectGitFile(String, bool),
    GitDiffLoaded(Result<GitFileDiff, String>),
    GitStageFile(String, bool),
    GitStageAll(bool),
    GitHunkAction(DiffSectionKind, String, HunkAction),
    GitDiscardFile(String, bool),
    GitCommitMsgChanged(String),
    GitCommit,
    GitCommitDone(Result<String, String>),
    GitActionDone(Result<String, String>),
    RefreshWorktrees,
    WorktreesLoaded(Result<Vec<WorktreeEntry>, String>),
    WorktreeBranchChanged(String),
    AddWorktree,
    WorktreeAdded(Result<(PathBuf, String), String>),
    HandoffToWorktree(PathBuf, String),
    RemoveWorktree(String),
    WorktreeRemoved(Result<String, String>),

    // ── Project Terminal ────────────────────────────────────────
    TerminalStart,
    TerminalStop,
    TerminalInputChanged(String),
    TerminalSendInput,
    TerminalClear,

    // ── Extensions (MCP & Skills) ───────────────────────────────
    SetExtensionsTab(ExtensionsTab),
    McpToggle(String, bool),
    McpNewNameChanged(String),
    McpNewCommandChanged(String),
    McpNewArgsChanged(String),
    McpNewUrlChanged(String),
    McpInstall,
    McpUninstall(String),
    SkillArgsChanged(String),
    ActivateSkill(String),

    // ── Memory Browser ──────────────────────────────────────────
    MemoSearchChanged(String),
    SearchMemos,
    DeleteMemo(String),

    // ── Automations (Cron) ──────────────────────────────────────
    CronExprChanged(String),
    CronPromptChanged(String),
    CronRecurringToggled(bool),
    CreateCronTask,
    DeleteCronTask(String),

    // ── Tasks, Subagents, Inbox, Artifacts ──────────────────────
    SetTasksTab(TasksTab),
    StopBackgroundTask(String),
    MarkInboxRead(String),
    ClearInbox,
    SelectArtifact(String),
    SaveArtifactAs,
    ArtifactSaved(Result<String, String>),

    // ── LMD Purge ───────────────────────────────────────────────
    SetPurgeTab(PurgeTab),
    RefreshPurge { reload_editor: bool },
    PurgePromptAction(text_editor::Action),
    PurgeSavePrompt,
    PurgeClearPrompt,
    PurgeApply,
    PurgeRevert,
    PurgeUsePreset(String, PresetApplyMode),
    PurgeNewRuleIdChanged(String),
    PurgeNewRuleBodyChanged(String),
    PurgeSaveRule,
    PurgeToggleRule(String, bool),
    PurgeDeleteRule(String),
    PurgeSyncSkills,
    PurgeImportSkillDialog,
    PurgeImportSkillChosen(Option<PathBuf>),
    PurgeDeleteSkill(String),
    PurgeRevealDir,

    // ── Remote Connect ──────────────────────────────────────────
    RemotePortChanged(String),
    RemoteStart,
    RemoteStarted(Result<(RemoteInfo, Arc<Mutex<RemoteService>>), String>),
    RemoteStop,
    RemoteRegenerateToken,
    RemoteTokenRegenerated(RemoteInfo),

    // ── Settings & Updater ──────────────────────────────────────
    SetSettingsTab(SettingsTab),
    ReloadSettings,
    ProviderIdChanged(String),
    ProviderTypeChanged(String),
    ProviderBaseUrlChanged(String),
    ProviderApiKeyChanged(String),
    EditProvider(String),
    SaveProvider,
    RemoveProvider(String),
    ModelAliasChanged(String),
    ModelProviderChanged(String),
    ModelWireNameChanged(String),
    ModelContextChanged(String),
    EditModel(String),
    SaveModel,
    RemoveModel(String),
    SetDefaultModelConfig(String),
    SetDefaultPermissionConfig(PermissionMode),
    SetDefaultSandboxConfig(FileSandboxMode),
    LoopMaxStepsChanged(String),
    LoopMaxRetriesChanged(String),
    SaveLoopControl,
    RawConfigAction(text_editor::Action),
    SaveRawConfig,
    FetchProviderUsage,
    ProviderUsageLoaded(ProviderUsageSnapshot),
    CheckUpdates,
    UpdateChecked(Result<Option<ReleaseInfo>, String>),
    DownloadUpdate,
    UpdateDownloaded(Result<(String, PathBuf), String>),
    InstallUpdate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortcutAction {
    ToggleSidebar,
    NewSession,
    NewWindow,
    OpenSettings,
    ToggleGit,
    ToggleTerminal,
    OpenShortcuts,
    CancelOrClose,
    PasteClipboard,
}

pub struct App {
    pub persisted: DesktopState,
    pub theme_mode: ThemeMode,
    pub sidebar_open: bool,
    pub sidebar_tab: SidebarTab,
    pub sidebar_search: String,
    pub collapsed_projects: HashSet<String>,
    pub active_panel: Option<RightPanel>,
    pub toast: Option<(String, bool)>,

    // Runtime & OS bridges
    pub runtime: RuntimeHandles,
    pub runtime_rx: mpsc::UnboundedReceiver<RuntimeEvent>,
    pub os_handles: Option<NativeOsHandles>,

    // Active session state
    pub snapshot: SessionSnapshot,
    pub sessions: Vec<SessionState>,
    pub available_models: Vec<ModelChoice>,
    pub messages: Vec<ChatEntry>,
    pub composer: text_editor::Content,
    pub chat_stick_to_bottom: bool,
    pub last_chat_scroll_y: f32,
    pub pending_attachments: Vec<PendingAttachment>,
    pub turn_running: bool,
    pub retry_banner: Option<String>,
    pub pending_approval: Option<PendingApproval>,
    pub pending_question: Option<PendingQuestionState>,
    /// Live background session buffers (running, waiting, or warm-cached) keyed by `session_id`.
    pub bg_sessions: HashMap<String, BackgroundSessionBuffer>,
    pub slash_palette_open: bool,
    pub goal_bar_open: bool,
    pub goal_draft: String,
    pub renaming_session: Option<(PathBuf, String, String)>,

    // Git & Worktrees
    pub git_tab: GitTab,
    pub git_repo: GitRepoSnapshot,
    pub selected_git_file: Option<(String, bool)>,
    pub git_diff: Option<GitFileDiff>,
    pub commit_message: String,
    pub worktrees: Vec<WorktreeEntry>,
    pub new_worktree_branch: String,

    // Terminal
    pub terminal: Option<Arc<Mutex<ProjectTerminal>>>,
    pub terminal_rx: Option<mpsc::UnboundedReceiver<TerminalEvent>>,
    pub terminal_output: String,
    pub terminal_input: String,
    pub terminal_running: bool,

    // Extensions (MCP + Skills)
    pub extensions_tab: ExtensionsTab,
    pub mcp_servers: Vec<McpServerStatus>,
    pub mcp_new_name: String,
    pub mcp_new_command: String,
    pub mcp_new_args: String,
    pub mcp_new_url: String,
    pub skills: Vec<SkillDefinition>,
    pub skill_args_draft: String,

    // Memory
    pub memos: Vec<MemoryMemo>,
    pub memo_search: String,

    // Automations
    pub cron_tasks: Vec<CronTask>,
    pub cron_expr_input: String,
    pub cron_prompt_input: String,
    pub cron_recurring: bool,

    // Tasks, Subagents, Inbox, Artifacts
    pub tasks_tab: TasksTab,
    pub tasks: Vec<BackgroundTaskInfo>,
    pub subagents: Vec<SubagentRun>,
    pub inbox: Vec<InboxItem>,
    pub artifacts: Vec<ArtifactEntry>,
    pub selected_artifact_id: Option<String>,
    pub artifact_raw: String,
    pub artifact_markdown: markdown::Content,

    // LMD Purge
    pub purge_tab: PurgeTab,
    pub purge_status: PurgeStatus,
    pub purge_prompt_editor: text_editor::Content,
    pub purge_presets: Vec<PurgePreset>,
    pub purge_skills: Vec<PurgeSkill>,
    pub purge_new_rule_id: String,
    pub purge_new_rule_body: String,

    // Remote Connect
    pub remote_service: Option<Arc<Mutex<RemoteService>>>,
    pub remote_info: Option<RemoteInfo>,
    pub remote_port_input: String,
    pub remote_qr: Option<qr_code::Data>,
    pub remote_starting: bool,

    // Settings & Updates
    pub settings_tab: SettingsTab,
    pub raw_config: RawConfig,
    pub config_load_error: Option<String>,
    pub raw_config_editor: text_editor::Content,
    pub provider_id_input: String,
    pub provider_type_input: String,
    pub provider_base_url_input: String,
    pub provider_api_key_input: String,
    pub model_alias_input: String,
    pub model_provider_input: String,
    pub model_wire_name_input: String,
    pub model_context_input: String,
    pub loop_max_steps_input: String,
    pub loop_max_retries_input: String,
    pub provider_usage: ProviderUsageSnapshot,
    pub update_status: UpdateStatus,
}

impl App {
    pub fn scroll_chat_to_bottom() -> iced::Task<Message> {
        iced::widget::operation::snap_to(
            iced::widget::Id::new(CHAT_SCROLL_ID),
            scrollable::RelativeOffset::END,
        )
    }

    pub fn scroll_terminal_to_bottom() -> iced::Task<Message> {
        iced::widget::operation::snap_to(
            iced::widget::Id::new(TERMINAL_SCROLL_ID),
            scrollable::RelativeOffset::END,
        )
    }

    pub fn unread_inbox_count(&self) -> usize {
        self.inbox.iter().filter(|i| !i.read).count()
    }

    pub fn running_tasks_count(&self) -> usize {
        let bg_shells = self
            .tasks
            .iter()
            .filter(|t| !t.status.is_terminal())
            .count();
        bg_shells + self.parallel_running_count()
    }

    pub fn focused_session_activity(&self) -> Option<SessionActivity> {
        if self.pending_approval.is_some() {
            Some(SessionActivity::WaitingApproval)
        } else if self.pending_question.is_some() {
            Some(SessionActivity::WaitingQuestion)
        } else if self.turn_running {
            Some(SessionActivity::Running)
        } else {
            None
        }
    }

    pub fn session_activity(&self, session_id: &str) -> Option<SessionActivity> {
        if !self.snapshot.session_id.is_empty() && self.snapshot.session_id == session_id {
            return self.focused_session_activity();
        }
        self.bg_sessions.get(session_id).and_then(|bg| {
            if bg.pending_approval.is_some() {
                Some(SessionActivity::WaitingApproval)
            } else if bg.pending_question.is_some() {
                Some(SessionActivity::WaitingQuestion)
            } else if bg.turn_running {
                Some(SessionActivity::Running)
            } else {
                bg.activity
            }
        })
    }

    pub fn parallel_running_count(&self) -> usize {
        let mut n = usize::from(
            self.focused_session_activity()
                .is_some_and(SessionActivity::is_active),
        );
        for (sid, bg) in &self.bg_sessions {
            if sid == &self.snapshot.session_id {
                continue;
            }
            if bg.turn_running || bg.pending_approval.is_some() || bg.pending_question.is_some() {
                n += 1;
            }
        }
        n
    }

    pub fn has_any_running_turn(&self) -> bool {
        self.turn_running
            || self.bg_sessions.values().any(|bg| bg.turn_running)
            || self.terminal_running
    }

    /// Ordered list of active/waiting/unread parallel sessions for the sidebar strip & Tasks panel.
    pub fn parallel_sessions_summary(&self) -> Vec<ParallelSessionSummary> {
        let mut rows = Vec::new();
        if !self.snapshot.session_id.is_empty()
            && let Some(act) = self.focused_session_activity()
        {
            rows.push(ParallelSessionSummary {
                session_id: self.snapshot.session_id.clone(),
                title: self.snapshot.title.clone(),
                work_dir: self.snapshot.work_dir.clone(),
                model: self.snapshot.model.clone(),
                activity: act,
                is_focused: true,
            });
        }
        for (sid, bg) in &self.bg_sessions {
            if sid == &self.snapshot.session_id {
                continue;
            }
            let act = if bg.pending_approval.is_some() {
                Some(SessionActivity::WaitingApproval)
            } else if bg.pending_question.is_some() {
                Some(SessionActivity::WaitingQuestion)
            } else if bg.turn_running {
                Some(SessionActivity::Running)
            } else {
                bg.activity
            };
            if let Some(activity) = act {
                rows.push(ParallelSessionSummary {
                    session_id: sid.clone(),
                    title: bg.snapshot.title.clone(),
                    work_dir: bg.snapshot.work_dir.clone(),
                    model: bg.snapshot.model.clone(),
                    activity,
                    is_focused: false,
                });
            }
        }
        rows.sort_by_key(|r| (r.activity.sort_rank(), !r.is_focused));
        rows
    }

    pub fn apply_system_actions(&mut self, actions: Vec<SystemAction>) -> iced::Task<Message> {
        let mut tasks = Vec::new();
        for action in actions {
            match action {
                SystemAction::ShowWindow => {
                    tasks.push(iced::window::oldest().and_then(|id| {
                        iced::Task::batch([
                            iced::window::minimize(id, false),
                            iced::window::gain_focus(id),
                        ])
                    }));
                }
                SystemAction::MinimizeWindow => {
                    tasks.push(
                        iced::window::oldest().and_then(|id| iced::window::minimize(id, true)),
                    );
                }
                SystemAction::NewSession => {
                    tasks.push(iced::window::oldest().and_then(|id| {
                        iced::Task::batch([
                            iced::window::minimize(id, false),
                            iced::window::gain_focus(id),
                        ])
                    }));
                    tasks.push(iced::Task::done(Message::NewSession));
                }
                SystemAction::NewWindow => {
                    tasks.push(iced::Task::done(Message::OpenNewWindow));
                }
                SystemAction::OpenSettings => {
                    self.active_panel = Some(RightPanel::Settings);
                    tasks.push(iced::window::oldest().and_then(|id| {
                        iced::Task::batch([
                            iced::window::minimize(id, false),
                            iced::window::gain_focus(id),
                        ])
                    }));
                    tasks.push(iced::Task::done(Message::ReloadSettings));
                }
                SystemAction::QuitApp => {
                    tasks.push(crate::update::shutdown_app(self, None));
                }
            }
        }
        iced::Task::batch(tasks)
    }
}
