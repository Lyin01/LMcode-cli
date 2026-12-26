//! Complete Elm application state and message catalog for LMcode Native Desktop.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use iced::widget::{image, markdown, qr_code, scrollable, text_editor};
use lmcode_core::background::BackgroundTaskInfo;
use lmcode_core::config::{
    ComputerUsePermissionMode, FileSandboxMode, PermissionMode, RawConfig, RuleDecision,
};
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
use crate::services::attachments::{
    ClipboardPayload, PendingAttachment, extract_attachment_blocks,
};
use crate::services::git::{
    DiffSectionKind, GitFileDiff, GitRepoSnapshot, HunkAction, WorktreeEntry,
};
use crate::services::open_target::ReferencedPath;
use crate::services::purge::{PresetApplyMode, PurgePreset, PurgeSkill, PurgeStatus};
use crate::services::remote::{RemoteInfo, RemoteService};
use crate::services::rsi::RsiStatus;
use crate::services::system::{NativeOsHandles, SystemAction};
use crate::services::terminal::{ProjectTerminal, TerminalEvent};
use crate::services::updater::{ReleaseInfo, UpdateStatus};
use crate::services::usage::ProviderUsageSnapshot;
use crate::services::window_state::DesktopState;
use crate::theme::ThemeMode;

pub const CHAT_SCROLL_ID: &str = "lmcode-chat-scroll";
pub const TERMINAL_SCROLL_ID: &str = "lmcode-terminal-scroll";
pub const COMPOSER_ID: &str = "lmcode-composer";
pub const CMD_PALETTE_INPUT_ID: &str = "lmcode-cmd-palette-input";
pub const CMD_PALETTE_SCROLL_ID: &str = "lmcode-cmd-palette-scroll";
pub const SLASH_PALETTE_SCROLL_ID: &str = "lmcode-slash-palette-scroll";
pub const CHAT_SEARCH_INPUT_ID: &str = "lmcode-chat-search-input";
pub const INLINE_TITLE_INPUT_ID: &str = "lmcode-inline-title-input";
pub const SETTINGS_SCROLL_ID: &str = "lmcode-settings-scroll";

/// Stable confirmation key for 2-click Git hunk discard safety.
pub fn git_hunk_confirm_key(patch: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in patch.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("git-hunk-discard:{hash:016x}:{}", patch.len())
}

pub const SLASH_COMMANDS: &[(&str, &str)] = &[
    ("/plan", "切换 Plan 只读规划模式"),
    ("/compact", "压缩当前上下文并保留核心记忆"),
    ("/undo", "撤销上一轮对话"),
    ("/goal", "打开目标模式"),
    ("/git", "打开 Git 审查与 Worktrees"),
    ("/terminal", "打开项目内嵌终端"),
    ("/mcp", "管理 MCP 服务器与技能"),
    ("/memory", "搜索与管理跨会话记忆库"),
    ("/purge", "打开 LMD Purge 清洗面板"),
    ("/rsi", "打开 RSI 自迭代面板"),
    ("/remote", "开启局域网远程连接"),
    ("/settings", "打开供应商/模型/安全设置"),
    ("/export", "导出当前会话为 ZIP 归档"),
    ("/clear", "新建空白对话"),
];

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
    Rsi,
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
            Self::Rsi => "RSI 自迭代",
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
    General,
    Providers,
    Models,
    Safety,
    ComputerUse,
    LoopControl,
    Extensions,
    Memory,
    Remote,
    Purge,
    RawConfig,
    Updates,
}

impl SettingsTab {
    pub const ALL: [SettingsTab; 12] = [
        Self::General,
        Self::Providers,
        Self::Models,
        Self::Safety,
        Self::ComputerUse,
        Self::LoopControl,
        Self::Extensions,
        Self::Memory,
        Self::Remote,
        Self::Purge,
        Self::RawConfig,
        Self::Updates,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Self::General => "通用与外观",
            Self::Providers => "模型供应商",
            Self::Models => "模型目录",
            Self::Safety => "权限与安全",
            Self::ComputerUse => "电脑操作",
            Self::LoopControl => "循环与上下文",
            Self::Extensions => "技能与 MCP",
            Self::Memory => "长期记忆库",
            Self::Remote => "局域网远程",
            Self::Purge => "LMD Purge",
            Self::RawConfig => "原始配置",
            Self::Updates => "关于与更新",
        }
    }

    pub fn subtitle(self) -> &'static str {
        match self {
            Self::General => "主题外观、字体排版、快捷键与默认推理偏好",
            Self::Providers => "配置 API 端点、凭据密钥、启停开关与实时额度查询",
            Self::Models => "管理模型别名、展示名称、上下文窗口与多模态能力声明",
            Self::Safety => "配置执行审批模式、文件沙箱边界与细粒度权限规则",
            Self::ComputerUse => "控制桌面操控驱动、授权边界与自定义执行命令",
            Self::LoopControl => "调优 Agent 单轮步数、重试上限、自动压缩阈值与流式超时",
            Self::Extensions => "挂载与管理外部 MCP 工具服务器和本地技能 Skills",
            Self::Memory => "浏览、检索并管理跨会话沉淀的用户偏好与任务经验",
            Self::Remote => "生成局域网配对二维码，使用手机或平板远程查看与操控",
            Self::Purge => "管理 AGENTS.md 会话覆盖段、预设模板、规则库与技能包",
            Self::RawConfig => "直接编辑并校验 ~/.lmcode/config.toml 原始配置文档",
            Self::Updates => "版本信息、会话维护工具、数据目录入口与自动更新检查",
        }
    }

    pub fn matches_query(self, query: &str) -> bool {
        if query.is_empty() {
            return true;
        }
        let haystack = match self {
            Self::General => {
                "通用 外观 主题 深色 浅色 字体 快捷键 思考 锚定 general theme appearance font thinking"
            }
            Self::Providers => {
                "供应商 api key base url 端点 密钥 余额 额度 vertex deepseek openai anthropic gemini provider"
            }
            Self::Models => {
                "模型 目录 别名 上下文 输出 能力 思考 视觉 model alias context capability"
            }
            Self::Safety => {
                "权限 安全 审批 沙箱 规则 allow deny ask yolo auto manual sandbox permission"
            }
            Self::ComputerUse => {
                "电脑 操作 桌面 驱动 computer use cua bounded standard unrestricted"
            }
            Self::LoopControl => {
                "循环 上下文 压缩 超时 步数 重试 loop compaction timeout reserved context"
            }
            Self::Extensions => "技能 扩展 插件 mcp skills server",
            Self::Memory => "记忆 偏好 经验 memory memo semantic",
            Self::Remote => "远程 局域网 二维码 手机 remote lan qr",
            Self::Purge => "purge 清洗 覆盖 agents 预设 规则",
            Self::RawConfig => "原始 配置 toml config.toml 源码",
            Self::Updates => "关于 更新 版本 导出 压缩 目录 about update release version",
        };
        self.title().to_ascii_lowercase().contains(query)
            || self.subtitle().to_ascii_lowercase().contains(query)
            || haystack.contains(query)
    }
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
    pub turn_start_len: Option<usize>,
    pub step_start_len: Option<usize>,
    pub retry_banner: Option<String>,
    pub pending_approval: Option<PendingApproval>,
    pub pending_question: Option<PendingQuestionState>,
    pub pending_attachments: Vec<PendingAttachment>,
    pub composer_draft: String,
    pub activity: Option<SessionActivity>,
}

/// Extracted substantial code/HTML/SVG/Markdown artifact from an assistant message
/// (Claude Desktop Artifacts pattern).
#[derive(Debug, Clone)]
pub struct ChatArtifact {
    pub id: String,
    pub title: String,
    pub language: String,
    pub content: String,
    pub message_index: usize,
}

impl ChatArtifact {
    pub fn is_web_previewable(&self) -> bool {
        matches!(
            self.language.to_ascii_lowercase().as_str(),
            "html" | "htm" | "svg"
        )
    }

    pub fn is_markdown(&self) -> bool {
        matches!(
            self.language.to_ascii_lowercase().as_str(),
            "md" | "markdown"
        )
    }

    pub fn suggested_extension(&self) -> &'static str {
        match self.language.to_ascii_lowercase().as_str() {
            "html" | "htm" => "html",
            "svg" => "svg",
            "rs" | "rust" => "rs",
            "ts" | "typescript" => "ts",
            "tsx" => "tsx",
            "js" | "javascript" => "js",
            "jsx" => "jsx",
            "py" | "python" => "py",
            "json" => "json",
            "toml" => "toml",
            "yaml" | "yml" => "yaml",
            "css" => "css",
            "sql" => "sql",
            "sh" | "bash" | "zsh" => "sh",
            "ps1" | "powershell" => "ps1",
            "md" | "markdown" => "md",
            _ => "txt",
        }
    }
}

/// Entry rendered in the `Ctrl+K` Command Palette.
#[derive(Debug, Clone)]
pub struct PaletteItem {
    pub label: String,
    pub subtitle: String,
    pub badge: String,
    pub action: PaletteAction,
}

#[derive(Debug, Clone)]
pub enum PaletteAction {
    NewSession,
    NewWindow,
    ToggleTheme,
    ToggleSidebar,
    TogglePlanMode,
    CompactSession,
    OpenPanel(RightPanel),
    SwitchModel(String),
    ResumeSession(PathBuf, String),
}

#[derive(Debug)]
pub enum ChatEntry {
    User {
        text: String,
        attachment_labels: Vec<String>,
        image_handles: Vec<image::Handle>,
        /// True when the corresponding backend turn failed or was cancelled at step 0
        /// and rolled back in `Agent::history`, so `EditResend` won't over-undo earlier turns.
        rolled_back: bool,
    },
    Assistant {
        raw_text: String,
        markdown: Box<markdown::Content>,
        referenced_paths: Vec<ReferencedPath>,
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
        /// Precomputed concise argument summary (computed once off the render hot path).
        summary_preview: String,
        /// Precomputed local file/dir path referenced by the tool arguments.
        local_path: Option<PathBuf>,
        output: String,
        ok: Option<bool>,
        expanded: bool,
    },
    Notice {
        text: String,
        is_error: bool,
        /// True when partial progress (completed tool steps and/or thinking) is
        /// preserved in `Agent::history` so the user can resume from the breakpoint.
        resumable: bool,
    },
}

impl ChatEntry {
    pub fn new_tool_call(
        id: String,
        name: String,
        arguments: String,
        output: String,
        ok: Option<bool>,
        work_dir: &Path,
    ) -> Self {
        let summary_preview = human_tool_summary(&name, &arguments);
        let local_path =
            crate::services::open_target::extract_tool_local_path(&name, &arguments, work_dir);
        Self::ToolCall {
            id,
            name,
            arguments,
            summary_preview,
            local_path,
            output,
            ok,
            expanded: false,
        }
    }

    pub fn from_history(bubble: HistoryBubble, work_dir: &Path) -> Self {
        match bubble.role.as_str() {
            "user" => {
                let (attachment_labels, clean_text) = extract_attachment_blocks(&bubble.text);
                Self::User {
                    text: if clean_text.is_empty() && !attachment_labels.is_empty() {
                        "(附带文件)".to_string()
                    } else {
                        clean_text
                    },
                    attachment_labels,
                    image_handles: Vec::new(),
                    rolled_back: false,
                }
            }
            "tool" => Self::new_tool_call(
                uuid::Uuid::new_v4().to_string(),
                bubble.tool_name.unwrap_or_else(|| "Tool".to_string()),
                bubble.tool_arguments.unwrap_or_default(),
                bubble.text,
                bubble.tool_ok,
                work_dir,
            ),
            "notice" => Self::Notice {
                text: bubble.text,
                is_error: false,
                resumable: false,
            },
            "resumable_notice" => Self::Notice {
                text: bubble.text,
                is_error: false,
                resumable: true,
            },
            _ => {
                let linked =
                    crate::services::open_target::linkify_local_paths(&bubble.text, work_dir);
                Self::Assistant {
                    markdown: Box::new(markdown::Content::parse(&linked.markdown)),
                    referenced_paths: linked.referenced_paths,
                    raw_text: bubble.text,
                    thinking: bubble.thinking,
                    thinking_expanded: false,
                    thinking_user_toggled: false,
                    thinking_started_at: None,
                    thinking_duration_ms: None,
                }
            }
        }
    }

    /// Re-parse completed Assistant prose with clickable local file/folder links
    /// and precompute existing referenced local paths off the render hot path.
    pub fn refresh_markdown_links(&mut self, work_dir: &Path) {
        if let Self::Assistant {
            raw_text,
            markdown,
            referenced_paths,
            ..
        } = self
            && !raw_text.is_empty()
        {
            let linked = crate::services::open_target::linkify_local_paths(raw_text, work_dir);
            **markdown = markdown::Content::parse(&linked.markdown);
            *referenced_paths = linked.referenced_paths;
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

/// Compute a concise single-line preview of a tool's JSON arguments once on
/// creation instead of re-parsing JSON on every Iced redraw frame.
pub fn human_tool_summary(name: &str, arguments: &str) -> String {
    let trimmed = arguments.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
        let pick_str = |keys: &[&str]| -> Option<String> {
            for k in keys {
                if let Some(s) = val.get(*k).and_then(|v| v.as_str())
                    && !s.trim().is_empty()
                {
                    return Some(s.trim().to_string());
                }
            }
            None
        };
        let lower = name.to_ascii_lowercase();
        if lower.contains("read") || lower.contains("edit") || lower.contains("write") {
            if let Some(p) = pick_str(&["path", "file_path", "filePath", "target"]) {
                let short = crate::views::short_dir_name(&p);
                return crate::views::truncate_display_width(&short, 42);
            }
        } else if lower.contains("bash") || lower.contains("shell") || lower.contains("command") {
            if let Some(cmd) = pick_str(&["command", "cmd", "script"]) {
                return crate::views::truncate_chars(&cmd, 56);
            }
        } else if lower.contains("grep") || lower.contains("glob") || lower.contains("search") {
            if let Some(pat) = pick_str(&["pattern", "query", "regex", "glob"]) {
                return crate::views::truncate_chars(&pat, 52);
            }
        } else if lower.contains("fetch") || lower.contains("url") {
            if let Some(u) = pick_str(&["url", "uri"]) {
                return crate::views::truncate_chars(&u, 56);
            }
        } else if let Some(any) = pick_str(&["path", "query", "command", "prompt", "name", "url"]) {
            return crate::views::truncate_chars(&any, 52);
        }
    }
    crate::views::truncate_chars(trimmed, 56)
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
    SystemActions(Vec<SystemAction>),
    ExpandChatHistory,
    SystemTick,
    WindowResized(iced::Size),
    WindowCloseRequested(iced::window::Id),
    WindowFileHovered,
    WindowFileDropped(PathBuf),
    WindowFilesLeft,
    KeyboardShortcut(ShortcutAction),

    // ── Navigation & Appearance ─────────────────────────────────
    ToggleTheme,
    ToggleSidebar,
    SetSidebarTab(SidebarTab),
    ToggleProjectGroup(String),
    SidebarSearchChanged(String),
    TogglePanel(RightPanel),
    ClosePanel,
    ToggleTopbarMenu,
    CloseTopbarMenu,
    DismissToast,
    OpenUrl(String),
    OpenLocalPath(PathBuf),
    RevealInExplorer(PathBuf),
    OpenInVscode(PathBuf),
    CopyWithKey(String, String),

    // ── Command Palette (Ctrl+K) & In-Chat Search (Ctrl+F) ──────
    OpenCommandPalette,
    CommandPaletteQueryChanged(String),
    CommandPaletteMove(isize),
    CommandPaletteConfirm,
    CommandPaletteExecute(PaletteAction),
    CloseCommandPalette,
    OpenChatSearch,
    ChatSearchChanged(String),
    CloseChatSearch,

    // ── Session lifecycle ───────────────────────────────────────
    NewSession,
    OpenNewWindow,
    CancelSessionTurn(String),
    PickProjectDirectory,
    ProjectDirectoryPicked(Option<PathBuf>),
    SelectProjectWorkDir(String),
    ResumeSession(PathBuf, String),
    ArmDeleteSession(PathBuf, String),
    DeleteSession(PathBuf, String),
    TogglePinSession(String),
    StartRenameSession(PathBuf, String, String),
    RenameDraftChanged(String),
    ConfirmRenameSession,
    CancelRenameSession,
    StartInlineTitleEdit,
    InlineTitleChanged(String),
    ConfirmInlineTitle,
    CancelInlineTitle,
    ExportSessionDialog,
    ExportSessionChosen(Option<PathBuf>),

    // ── Chat, Composer, Attachments & Controls ──────────────────
    ChatScrolled(scrollable::Viewport),
    ScrollToBottom,
    ComposerAction(text_editor::Action),
    ComposerSmartPaste,
    ClipboardSmartLoaded(Result<ClipboardPayload, String>),
    PromptHistoryPrev,
    PromptHistoryNext,
    SlashMoveSelection(isize),
    SlashConfirmSelected,
    SendOrSteer,
    CancelTurn,
    RegenerateLastTurn,
    ResumeInterruptedTurn,
    StartEditUserMsg(usize),
    EditUserDraftChanged(String),
    ConfirmEditResend,
    CancelEditResend,
    PickAttachments,
    AttachmentsLoaded(Result<Vec<PendingAttachment>, String>),
    PasteClipboardImage,
    ClipboardImageLoaded(Result<Option<PendingAttachment>, String>),
    RemoveAttachment(String),
    ToggleThinkingBlock(usize),
    ToggleToolBlock(usize),
    ToggleToolGroup(usize),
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
    GitLoaded(PathBuf, GitRepoSnapshot),
    SelectGitFile(String, bool),
    GitDiffLoaded(Result<GitFileDiff, String>),
    GitStageFile(String, bool),
    GitStageAll(bool),
    GitHunkAction(DiffSectionKind, String, HunkAction),
    ArmGitHunkDiscard(DiffSectionKind, String),
    ArmGitDiscardFile(String, bool),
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
    ArmRemoveWorktree(String),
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
    MarkAllInboxRead,
    JumpToInboxSession(PathBuf, String),
    ClearInbox,
    SelectArtifact(String),
    OpenChatArtifact(String),
    ToggleArtifactSourceView,
    OpenArtifactInBrowser,
    CopyArtifactSource,
    SaveArtifactAs,
    ArtifactSaved(Result<String, String>),

    // ── LMD Purge ───────────────────────────────────────────────
    SetPurgeTab(PurgeTab),
    RefreshPurge {
        reload_editor: bool,
    },
    PurgePromptAction(text_editor::Action),
    PurgeSavePrompt,
    ArmPurgeClearPrompt,
    PurgeClearPrompt,
    PurgeApply,
    PurgeRevert,
    PurgeUsePreset(String, PresetApplyMode),
    PurgeNewRuleIdChanged(String),
    PurgeNewRuleBodyChanged(String),
    PurgeSaveRule,
    PurgeToggleRule(String, bool),
    ArmPurgeDeleteRule(String),
    PurgeDeleteRule(String),
    PurgeSyncSkills,
    PurgeImportSkillDialog,
    PurgeImportSkillChosen(Option<PathBuf>),
    ArmPurgeDeleteSkill(String),
    PurgeDeleteSkill(String),
    PurgeRevealDir,

    // ── RSI 自迭代 ──────────────────────────────────────────────
    RefreshRsi,
    RsiToggleEnabled(bool),
    RsiToggleYolo(bool),
    RsiClearDeltas,
    RsiProbeAll,

    // ── Remote Connect ──────────────────────────────────────────
    RemotePortChanged(String),
    RemoteStart,
    RemoteStarted(Result<(RemoteInfo, Arc<Mutex<RemoteService>>), String>),
    RemoteStop,
    RemoteRegenerateToken,
    RemoteTokenRegenerated(RemoteInfo),

    // ── Settings & Updater ──────────────────────────────────────
    SetSettingsTab(SettingsTab),
    OpenSettingsTab(SettingsTab),
    SettingsSearchChanged(String),
    ReloadSettings,
    SetThemeMode(ThemeMode),
    SetFontScale(f32),
    ToggleSendWithCtrlEnter(bool),
    ToggleWelcomeStarters(bool),
    SetDefaultThinkingConfig(String),
    ToggleAnchoredBootstrap(bool),
    OpenConfigDir,
    ProviderIdChanged(String),
    ProviderTypeChanged(String),
    ProviderBaseUrlChanged(String),
    ProviderApiKeyChanged(String),
    ProviderReasoningKeyChanged(String),
    ProviderVertexProjectChanged(String),
    ProviderVertexLocationChanged(String),
    ProviderVertexCredsChanged(String),
    ToggleProviderApiKeyVisible,
    ToggleProviderEnabled(String, bool),
    ClearProviderApiKey(String),
    ApplyProviderPreset {
        id: String,
        provider_type: String,
        base_url: String,
    },
    ResetProviderForm,
    EditProvider(String),
    SaveProvider,
    ArmRemoveProvider(String),
    RemoveProvider(String),
    ModelAliasChanged(String),
    ModelDisplayNameChanged(String),
    ModelProviderChanged(String),
    ModelWireNameChanged(String),
    ModelContextChanged(String),
    ModelMaxOutputChanged(String),
    ModelReasoningKeyChanged(String),
    ModelCapThinkingToggled(bool),
    ModelCapImageToggled(bool),
    ModelCapVideoToggled(bool),
    ModelSearchChanged(String),
    ResetModelForm,
    EditModel(String),
    SaveModel,
    ArmRemoveModel(String),
    RemoveModel(String),
    SetDefaultModelConfig(String),
    SetDefaultPermissionConfig(PermissionMode),
    SetDefaultSandboxConfig(FileSandboxMode),
    PermRuleDecisionChanged(RuleDecision),
    PermRulePatternChanged(String),
    PermRuleReasonChanged(String),
    AddPermissionRule,
    RemovePermissionRule(usize),
    ToggleComputerUse(bool),
    SetComputerUseMode(ComputerUsePermissionMode),
    CuCommandChanged(String),
    CuArgsChanged(String),
    SaveComputerUseCommand,
    ProbeComputerUseDriver,
    ComputerUseDriverProbed(String),
    LoopMaxStepsChanged(String),
    LoopMaxRetriesChanged(String),
    LoopCompactionRatioChanged(String),
    LoopReservedCtxChanged(String),
    LoopFirstTokenMsChanged(String),
    LoopIdleMsChanged(String),
    LoopPostWriteReviewsChanged(String),
    ResetLoopControlDefaults,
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

    // Text selection & right-click context menu
    TextSelected(Option<String>),
    ClearTextSelection,
    CopySelectedText,
    OpenTextContextMenu {
        x: f32,
        y: f32,
        selected: Option<String>,
        all: String,
    },
    OpenComposerContextMenu {
        x: f32,
        y: f32,
    },
    ContextMenuAction(ContextMenuAction),
    CloseContextMenu,
    ComposerMenuPaste(Result<String, String>),
}

#[derive(Debug, Clone)]
pub struct ContextMenuEntry {
    pub label: String,
    pub shortcut: &'static str,
    pub action: ContextMenuAction,
}

#[derive(Debug, Clone)]
pub enum ContextMenuAction {
    Copy(String),
    ComposerCopy,
    ComposerCut,
    ComposerPaste,
    ComposerSelectAll,
}

#[derive(Debug, Clone)]
pub struct ContextMenuState {
    pub x: f32,
    pub y: f32,
    pub entries: Vec<ContextMenuEntry>,
    pub width: f32,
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
    CommandPalette,
    FindInChat,
    CancelOrClose,
    PasteClipboard,
    SaveRawConfig,
}

pub struct App {
    pub persisted: DesktopState,
    pub theme_mode: ThemeMode,
    pub sidebar_open: bool,
    pub sidebar_tab: SidebarTab,
    pub sidebar_search: String,
    pub collapsed_projects: HashSet<String>,
    pub active_panel: Option<RightPanel>,
    pub topbar_menu_open: bool,
    pub toast: Option<(String, bool)>,
    pub toast_expires_at: Option<Instant>,
    pub copied_feedback: Option<(String, Instant)>,
    /// Latest transcript selection text (copied by the global Ctrl+C shortcut).
    pub selected_text: Option<String>,
    /// Bumped whenever the app clears text selection (Esc, clicking the composer).
    pub text_clear_seq: u64,
    /// Transient right-click context menu overlay.
    pub context_menu: Option<ContextMenuState>,

    // Runtime & OS bridges
    pub runtime: RuntimeHandles,
    /// Runtime event receiver, read only by the push-driven subscription in
    /// `update::subscription` (never polled from a timer).
    pub runtime_rx: Arc<Mutex<mpsc::UnboundedReceiver<RuntimeEvent>>>,
    /// Repaint cadence hint (milliseconds) shared with the runtime event stream.
    pub event_window_ms: Arc<std::sync::atomic::AtomicU64>,
    pub os_handles: Option<NativeOsHandles>,

    // Active session state
    pub snapshot: SessionSnapshot,
    pub sessions: Vec<SessionState>,
    pub available_models: Vec<ModelChoice>,
    pub messages: Vec<ChatEntry>,
    pub composer: text_editor::Content,
    pub chat_stick_to_bottom: bool,
    /// When false (default), only the newest `views::chat::CHAT_RENDER_WINDOW`
    /// transcript entries are turned into widgets so a long-running session
    /// never forces an unbounded rebuild on every frame. The chat view offers
    /// an explicit "expand earlier messages" button that sets this flag.
    pub chat_history_expanded: bool,
    pub last_chat_scroll_y: f32,
    pub pending_attachments: Vec<PendingAttachment>,
    pub turn_running: bool,
    pub switching_session: bool,
    pub turn_start_len: Option<usize>,
    pub step_start_len: Option<usize>,
    pub retry_banner: Option<String>,
    pub pending_approval: Option<PendingApproval>,
    pub pending_question: Option<PendingQuestionState>,
    /// Live background session buffers (running, waiting, or warm-cached) keyed by `session_id`.
    pub bg_sessions: HashMap<String, BackgroundSessionBuffer>,
    /// Tombstones for sessions deleted during this process so late in-flight
    /// `RuntimeEvent`s can never resurrect them in `bg_sessions` or the sidebar.
    pub deleted_sessions: HashSet<String>,
    pub slash_palette_open: bool,
    pub slash_selected_idx: usize,
    pub prompt_history: Vec<String>,
    pub prompt_history_idx: Option<usize>,
    pub prompt_draft_backup: String,
    pub file_drag_hovered: bool,
    pub expanded_tool_groups: HashSet<usize>,
    pub editing_user_msg: Option<(usize, String)>,
    pub goal_bar_open: bool,
    pub goal_draft: String,
    pub renaming_session: Option<(PathBuf, String, String)>,
    pub inline_title_editing: Option<String>,
    pub pending_delete_session: Option<(String, Instant)>,
    pub pending_confirm: Option<(String, Instant)>,

    // Command Palette (Ctrl+K) & In-Chat Search (Ctrl+F)
    pub cmd_palette_open: bool,
    pub cmd_palette_query: String,
    pub cmd_palette_selected: usize,
    pub chat_search_open: bool,
    pub chat_search_query: String,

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
    pub terminal_output: String,
    pub terminal_input: String,
    pub terminal_running: bool,
    /// Generation of the current terminal instance; events tagged with an older
    /// generation are ignored so a late `Exited` can never kill the next one.
    pub terminal_generation: u64,
    /// Persistent terminal event channel — drained by the app-level subscription.
    pub terminal_event_tx: mpsc::UnboundedSender<TerminalEvent>,
    pub terminal_event_rx: Arc<Mutex<mpsc::UnboundedReceiver<TerminalEvent>>>,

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
    pub chat_artifacts: Vec<ChatArtifact>,
    pub selected_artifact_id: Option<String>,
    pub selected_chat_artifact_id: Option<String>,
    pub artifact_show_source: bool,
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

    // RSI 自迭代 (Recursive Self-Improvement harness)
    pub rsi_status: RsiStatus,
    pub rsi_probing: bool,

    // Remote Connect
    pub remote_service: Option<Arc<Mutex<RemoteService>>>,
    pub remote_info: Option<RemoteInfo>,
    pub remote_port_input: String,
    pub remote_qr: Option<qr_code::Data>,
    pub remote_starting: bool,

    // Settings & Updates
    pub settings_tab: SettingsTab,
    pub settings_search: String,
    pub raw_config: RawConfig,
    pub config_load_error: Option<String>,
    pub raw_config_editor: text_editor::Content,
    pub raw_config_saved_text: String,
    pub raw_config_dirty: bool,
    pub raw_config_save_error: Option<String>,
    pub provider_id_input: String,
    pub provider_type_input: String,
    pub provider_base_url_input: String,
    pub provider_api_key_input: String,
    pub provider_show_key: bool,
    pub provider_reasoning_key_input: String,
    pub provider_vertex_project_input: String,
    pub provider_vertex_location_input: String,
    pub provider_vertex_creds_input: String,
    pub model_alias_input: String,
    pub model_display_name_input: String,
    pub model_provider_input: String,
    pub model_wire_name_input: String,
    pub model_context_input: String,
    pub model_max_output_input: String,
    pub model_reasoning_key_input: String,
    pub model_cap_thinking: bool,
    pub model_cap_image_in: bool,
    pub model_cap_video_in: bool,
    pub model_search_query: String,
    pub perm_rule_decision: RuleDecision,
    pub perm_rule_pattern_input: String,
    pub perm_rule_reason_input: String,
    pub cu_command_input: String,
    pub cu_args_input: String,
    pub cu_driver_status: Option<String>,
    pub loop_max_steps_input: String,
    pub loop_max_retries_input: String,
    pub loop_compaction_ratio_input: String,
    pub loop_reserved_ctx_input: String,
    pub loop_first_token_ms_input: String,
    pub loop_idle_ms_input: String,
    pub loop_post_write_reviews_input: String,
    pub provider_usage_loading: bool,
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

    pub fn scroll_settings_to_bottom() -> iced::Task<Message> {
        iced::widget::operation::snap_to(
            iced::widget::Id::new(SETTINGS_SCROLL_ID),
            scrollable::RelativeOffset::END,
        )
    }

    pub fn is_confirm_armed(&self, key: &str) -> bool {
        self.pending_confirm
            .as_ref()
            .is_some_and(|(k, at)| k == key && at.elapsed() < std::time::Duration::from_secs(4))
    }

    pub fn arm_or_confirm(&mut self, key: impl Into<String>) -> bool {
        let key = key.into();
        if self.is_confirm_armed(&key) {
            self.pending_confirm = None;
            true
        } else {
            self.pending_confirm = Some((key, Instant::now()));
            false
        }
    }

    pub fn focus_composer() -> iced::Task<Message> {
        iced::widget::operation::focus(iced::widget::Id::new(COMPOSER_ID))
    }

    pub fn set_toast(&mut self, msg: impl Into<String>, is_err: bool) {
        self.toast = Some((msg.into(), is_err));
        self.toast_expires_at = if is_err {
            None
        } else {
            Some(Instant::now() + std::time::Duration::from_secs(3))
        };
    }

    pub fn is_copied(&self, key: &str) -> bool {
        self.copied_feedback
            .as_ref()
            .is_some_and(|(k, at)| k == key && at.elapsed() < std::time::Duration::from_secs(2))
    }

    pub fn anchored_bootstrap_enabled(&self) -> bool {
        self.raw_config
            .extra
            .get("anchored_bootstrap")
            .and_then(|v| v.as_table())
            .and_then(|t| t.get("enabled"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    }

    pub fn total_artifact_count(&self) -> usize {
        self.chat_artifacts.len() + self.artifacts.len()
    }

    pub fn refresh_chat_artifacts(&mut self) {
        self.chat_artifacts = extract_chat_artifacts(&self.messages);
        if let Some(sel) = &self.selected_chat_artifact_id {
            if let Some(found) = self.chat_artifacts.iter().find(|a| &a.id == sel) {
                self.artifact_raw = found.content.clone();
                if found.is_markdown() {
                    self.artifact_markdown = markdown::Content::parse(&found.content);
                }
            } else {
                self.selected_chat_artifact_id = None;
            }
        }
    }

    /// Build filtered Command Palette entries (`Ctrl+K`) covering quick actions,
    /// models, and recent sessions.
    pub fn filtered_palette_items(&self) -> Vec<PaletteItem> {
        let q = self.cmd_palette_query.trim().to_ascii_lowercase();
        let mut items = Vec::new();

        let actions = [
            (
                "新建对话",
                "在当前工作区开始新会话",
                "Ctrl+N",
                PaletteAction::NewSession,
            ),
            (
                "新建独立窗口",
                "打开独立窗口并行工作",
                "Ctrl+Shift+N",
                PaletteAction::NewWindow,
            ),
            (
                if self.theme_mode == ThemeMode::Dark {
                    "切换到浅色主题"
                } else {
                    "切换到深色主题"
                },
                "暖米白 / 暖炭黑主题切换",
                "主题",
                PaletteAction::ToggleTheme,
            ),
            (
                "切换侧边栏",
                "展开或收起会话列表",
                "Ctrl+B",
                PaletteAction::ToggleSidebar,
            ),
            (
                if self.snapshot.plan_mode {
                    "退出 Plan 模式"
                } else {
                    "进入 Plan 模式"
                },
                "只读规划模式，改动前先出方案",
                "/plan",
                PaletteAction::TogglePlanMode,
            ),
            (
                "压缩上下文",
                "总结历史消息以释放上下文窗口",
                "/compact",
                PaletteAction::CompactSession,
            ),
            (
                "打开 Git 审查与 Worktrees",
                "查看 diff、暂存、提交与工作树",
                "Ctrl+Shift+G",
                PaletteAction::OpenPanel(RightPanel::GitReview),
            ),
            (
                "打开项目终端",
                "在当前工作区运行 Shell 命令",
                "Ctrl+`",
                PaletteAction::OpenPanel(RightPanel::Terminal),
            ),
            (
                "打开计划与产物",
                "查看对话产物与计划文档",
                "Artifacts",
                PaletteAction::OpenPanel(RightPanel::Artifacts),
            ),
            (
                "打开技能与 MCP",
                "管理 MCP 服务器与 Skills",
                "/mcp",
                PaletteAction::OpenPanel(RightPanel::Extensions),
            ),
            (
                "打开记忆库",
                "检索与管理跨会话记忆",
                "/memory",
                PaletteAction::OpenPanel(RightPanel::Memory),
            ),
            (
                "打开定时任务",
                "管理自动化 Cron 任务",
                "Cron",
                PaletteAction::OpenPanel(RightPanel::Automations),
            ),
            (
                "打开后台任务与子代理",
                "监控所有并行会话与后台进程",
                "/tasks",
                PaletteAction::OpenPanel(RightPanel::Tasks),
            ),
            (
                "打开 LMD Purge 清洗",
                "管理覆盖段、预设与技能包",
                "/purge",
                PaletteAction::OpenPanel(RightPanel::Purge),
            ),
            (
                "打开 RSI 自迭代",
                "零拒绝契约、自迭代增量与全模型试用",
                "/rsi",
                PaletteAction::OpenPanel(RightPanel::Rsi),
            ),
            (
                "打开远程连接",
                "生成局域网二维码用手机控制",
                "/remote",
                PaletteAction::OpenPanel(RightPanel::Remote),
            ),
            (
                "打开设置",
                "供应商、模型、安全与更新",
                "Ctrl+,",
                PaletteAction::OpenPanel(RightPanel::Settings),
            ),
            (
                "快捷键速查",
                "查看全部键盘快捷键",
                "Ctrl+/",
                PaletteAction::OpenPanel(RightPanel::Shortcuts),
            ),
        ];
        for (label, subtitle, badge, action) in actions {
            if q.is_empty()
                || label.to_ascii_lowercase().contains(&q)
                || subtitle.to_ascii_lowercase().contains(&q)
                || badge.to_ascii_lowercase().contains(&q)
            {
                items.push(PaletteItem {
                    label: label.to_string(),
                    subtitle: subtitle.to_string(),
                    badge: badge.to_string(),
                    action,
                });
            }
        }

        for m in &self.available_models {
            if q.is_empty()
                || m.label.to_ascii_lowercase().contains(&q)
                || m.alias.to_ascii_lowercase().contains(&q)
            {
                let badge = if m.alias == self.snapshot.model {
                    "当前模型"
                } else {
                    "切换模型"
                };
                items.push(PaletteItem {
                    label: format!("切换模型: {}", m.label),
                    subtitle: m.alias.clone(),
                    badge: badge.to_string(),
                    action: PaletteAction::SwitchModel(m.alias.clone()),
                });
            }
        }

        for s in self.sessions.iter().take(40) {
            let title = s
                .title
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .unwrap_or("未命名会话");
            let proj = PathBuf::from(&s.work_dir)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&s.work_dir)
                .to_string();
            if q.is_empty()
                || title.to_ascii_lowercase().contains(&q)
                || proj.to_ascii_lowercase().contains(&q)
            {
                items.push(PaletteItem {
                    label: title.to_string(),
                    subtitle: proj,
                    badge: "会话".to_string(),
                    action: PaletteAction::ResumeSession(PathBuf::from(&s.work_dir), s.id.clone()),
                });
            }
        }

        items.truncate(24);
        items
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

    /// Whether any foreground/background session or the terminal is running.
    /// The UI no longer polls on this (wake-ups are push-driven), but the
    /// state contract is still asserted by the background-session test.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn has_any_running_turn(&self) -> bool {
        self.turn_running
            || self.bg_sessions.values().any(|bg| bg.turn_running)
            || self.terminal_running
    }

    /// Repaint cadence for the runtime event stream. A focused streaming turn
    /// gets a frame-sized window whose size grows with the transcript, so a
    /// long chat can't keep the UI pinned at 30 full rebuilds per second;
    /// background-only activity gets a lazy window.
    pub fn runtime_window_ms(&self) -> u64 {
        if self.turn_running {
            match self.messages.len() {
                0..=250 => crate::streams::LIVE_WINDOW_MS,
                251..=800 => 66,
                _ => 120,
            }
        } else if self.terminal_running {
            66
        } else {
            crate::streams::BACKGROUND_WINDOW_MS
        }
    }

    /// Periodic wake-up interval (ms) for timed UI state. Most of the time
    /// this is a lazy once-a-minute heartbeat that refreshes relative
    /// timestamps; it tightens only while something actually needs a clock
    /// (toast expiry, copied feedback, pending confirmations, live thinking
    /// duration). The old code woke the whole UI every 24–150 ms forever.
    pub fn ui_tick_ms(&self) -> u64 {
        let thinking_live = self.turn_running
            && matches!(
                self.messages.last(),
                Some(ChatEntry::Assistant {
                    raw_text,
                    thinking,
                    ..
                }) if raw_text.is_empty() && !thinking.trim().is_empty()
            );
        if thinking_live {
            return 200;
        }
        let expiring = self.toast.as_ref().is_some_and(|(_, is_err)| !is_err)
            || self.toast_expires_at.is_some()
            || self.copied_feedback.is_some()
            || self.pending_delete_session.is_some()
            || self.pending_confirm.is_some();
        if expiring { 250 } else { 60_000 }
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

/// Extract substantial fenced code/HTML/SVG/Markdown blocks from assistant messages
/// as clickable Claude Desktop Artifacts.
pub fn extract_chat_artifacts(messages: &[ChatEntry]) -> Vec<ChatArtifact> {
    let mut out = Vec::new();
    for (msg_idx, entry) in messages.iter().enumerate() {
        let ChatEntry::Assistant { raw_text, .. } = entry else {
            continue;
        };
        let mut block_idx = 0usize;
        let mut in_fence = false;
        let mut fence_lang = String::new();
        let mut buf = String::new();

        for line in raw_text.lines() {
            let trimmed = line.trim_start();
            if let Some(rest) = trimmed.strip_prefix("```") {
                if !in_fence {
                    in_fence = true;
                    fence_lang = rest
                        .split_whitespace()
                        .next()
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    buf.clear();
                } else {
                    in_fence = false;
                    let line_count = buf.lines().count();
                    let lang_lower = fence_lang.to_ascii_lowercase();
                    let is_rich = matches!(
                        lang_lower.as_str(),
                        "html" | "htm" | "svg" | "mermaid" | "jsx" | "tsx"
                    );
                    let substantial = (is_rich && (line_count >= 5 || buf.len() >= 140))
                        || line_count >= 14
                        || buf.len() >= 420;
                    if substantial {
                        let title = infer_artifact_title(&lang_lower, &buf, block_idx + 1);
                        out.push(ChatArtifact {
                            id: format!("chat-art-{msg_idx}-{block_idx}"),
                            title,
                            language: if fence_lang.is_empty() {
                                "text".to_string()
                            } else {
                                fence_lang.clone()
                            },
                            content: buf.trim_end().to_string(),
                            message_index: msg_idx,
                        });
                        block_idx += 1;
                    }
                    buf.clear();
                }
            } else if in_fence {
                buf.push_str(line);
                buf.push('\n');
            }
        }
    }
    out
}

fn infer_artifact_title(lang: &str, content: &str, ordinal: usize) -> String {
    if matches!(lang, "html" | "htm") {
        let lower = content.to_ascii_lowercase();
        if let Some(start) = lower.find("<title>") {
            let after = &content[start + 7..];
            if let Some(end) = after.to_ascii_lowercase().find("</title>") {
                let title = after[..end].trim();
                if !title.is_empty() {
                    return title.chars().take(40).collect();
                }
            }
        }
        return format!("HTML 交互文档 #{ordinal}");
    }
    if lang == "svg" {
        return format!("SVG 矢量图 #{ordinal}");
    }
    if matches!(lang, "md" | "markdown") {
        for line in content.lines().take(5) {
            if let Some(h) = line.trim().strip_prefix("# ") {
                let t = h.trim();
                if !t.is_empty() {
                    return t.chars().take(40).collect();
                }
            }
        }
        return format!("Markdown 文档 #{ordinal}");
    }
    for line in content.lines().take(8) {
        let t = line.trim();
        for prefix in [
            "pub fn ",
            "fn ",
            "pub struct ",
            "struct ",
            "export default function ",
            "export function ",
            "function ",
            "class ",
            "def ",
        ] {
            if let Some(rest) = t.strip_prefix(prefix) {
                let ident: String = rest
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_')
                    .collect();
                if !ident.is_empty() {
                    let kind = if lang.is_empty() { "code" } else { lang };
                    return format!("{ident} ({kind})");
                }
            }
        }
    }
    let kind = if lang.is_empty() { "代码" } else { lang };
    format!("{kind} 产物 #{ordinal}")
}
