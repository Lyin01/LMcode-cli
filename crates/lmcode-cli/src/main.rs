//! LMcode CLI — Rust rewrite of `apps/lmcode`.
//!
//! Interactive REPL around the minimal agent loop: streams responses, shows
//! reasoning and tool activity, and asks for approval before commands run.

mod channel;
mod export;
mod stream_json;
mod ui;

use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::Parser;
use lmcode_core::agent::{Agent, ProviderSlot, SwappableProvider, wait_for_ctrl_c};
use lmcode_core::config::{PermissionMode, load_config, resolve_model};
use lmcode_core::session::SessionStore;
use lmcode_core::tools::{
    AskUserQuestionTool, BashTool, EditTool, GlobTool, GrepTool, MemoryConsolidateApplyTool,
    MemoryConsolidatePlanTool, MemoryEditTool, MemoryLookupTool, MemoryWriteTool, MultiEditTool,
    ReadGroupTool, ReadMediaFileTool, ReadTool, SkillTool, TaskListTool, TaskStopTool, TodoList,
    TodoListTool, Tool, WriteTool,
};
use lmcode_llm::provider::ChatProvider;
use lmcode_llm::providers::create_provider;
use lmcode_memory::MemoStore;
use ui::TerminalUi;

pub(crate) struct ToolAssemblyInput<'a> {
    pub cwd: &'a Path,
    pub session_id: &'a str,
    pub provider: Arc<dyn ChatProvider>,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub image_in: bool,
    pub video_in: bool,
    pub max_context_size: Option<u64>,
    pub max_output_size: Option<u64>,
    pub skills_dirs: &'a [PathBuf],
}

pub(crate) struct AssembledTools {
    pub tools: Vec<Arc<dyn Tool>>,
    pub skills: Vec<lmcode_core::skill::SkillDefinition>,
    pub mcp_manager: lmcode_core::mcp_manager::McpManager,
    pub mcp_log: Vec<(bool, String)>,
    pub memo_store: Option<Arc<MemoStore>>,
    pub memo_error: Option<String>,
    pub plan_handle: lmcode_core::tools::planning::PlanHandle,
    pub goal_handle: lmcode_core::tools::goal::GoalHandle,
    pub cron_handle: lmcode_core::tools::cron::CronHandle,
    pub permission_handle: lmcode_core::agent::PermissionHandle,
    pub evidence_snapshot: Arc<tokio::sync::Mutex<String>>,
    pub lsp_registry: Arc<lmcode_core::lsp::LspRegistry>,
    pub provider_slot: ProviderSlot,
}

/// Shared tool assembler used by both interactive/prompt CLI and `lm stream-json`.
///
/// Builds MCP tools and skills BEFORE `SubagentRunner` so delegated subagents
/// inherit MCP tools, skills, live permission/plan posture, swappable model
/// provider, and compaction limits.
pub(crate) async fn assemble_tools(input: ToolAssemblyInput<'_>) -> AssembledTools {
    let cwd = input.cwd.to_path_buf();
    let (swappable, provider_slot) = SwappableProvider::new(Arc::clone(&input.provider));
    let shared_provider: Arc<dyn ChatProvider> = Arc::new(swappable);

    #[cfg(feature = "local-embeddings")]
    let embedding_engine: Option<Arc<dyn lmcode_memory::EmbeddingEngine>> =
        Some(Arc::new(lmcode_memory::LocalEmbeddingEngine::new()));
    #[cfg(not(feature = "local-embeddings"))]
    let embedding_engine: Option<Arc<dyn lmcode_memory::EmbeddingEngine>> = Some(Arc::new(
        lmcode_memory::OpenAiEmbeddingEngine::new(input.base_url, input.api_key, None),
    ));

    let background = Arc::new(lmcode_core::background::BackgroundTaskManager::new(
        lmcode_core::config::lmcode_home().join("tasks"),
    ));
    let lsp_registry = Arc::new(lmcode_core::lsp::LspRegistry::default());
    let mut tools: Vec<Arc<dyn Tool>> = vec![
        Arc::new(ReadTool),
        Arc::new(BashTool::with_background(Arc::clone(&background))),
        Arc::new(WriteTool),
        Arc::new(EditTool),
        Arc::new(GrepTool),
        Arc::new(GlobTool),
        Arc::new(lmcode_core::tools::task_output::TaskOutputTool::new(
            Arc::clone(&background),
        )),
        Arc::new(TaskListTool::new(Arc::clone(&background))),
        Arc::new(TaskStopTool::new(Arc::clone(&background))),
        Arc::new(MultiEditTool),
        Arc::new(ReadGroupTool),
        Arc::new(TodoListTool::new(TodoList::new())),
        Arc::new(lmcode_core::tools::web::FetchUrlTool::new()),
        Arc::new(lmcode_core::tools::lsp::LspTool::new(Arc::clone(
            &lsp_registry,
        ))),
    ];
    if let Some(media) = ReadMediaFileTool::new(input.image_in, input.video_in) {
        tools.push(Arc::new(media));
    }

    let plan_handle: lmcode_core::tools::planning::PlanHandle = Arc::new(tokio::sync::Mutex::new(
        lmcode_core::plan::PlanMode::default(),
    ));
    tools.push(Arc::new(
        lmcode_core::tools::planning::EnterPlanModeTool::new(Arc::clone(&plan_handle)),
    ));
    tools.push(Arc::new(
        lmcode_core::tools::planning::ExitPlanModeTool::new(Arc::clone(&plan_handle)),
    ));

    let goal_handle: lmcode_core::tools::goal::GoalHandle = Arc::new(tokio::sync::Mutex::new(
        lmcode_core::goal::GoalMode::with_path(
            lmcode_core::config::lmcode_home()
                .join("goals")
                .join("current.json"),
        ),
    ));
    tools.push(Arc::new(lmcode_core::tools::goal::CreateGoalTool::new(
        Arc::clone(&goal_handle),
    )));
    tools.push(Arc::new(lmcode_core::tools::goal::GetGoalTool::new(
        Arc::clone(&goal_handle),
    )));
    tools.push(Arc::new(lmcode_core::tools::goal::SetGoalBudgetTool::new(
        Arc::clone(&goal_handle),
    )));
    let evidence_snapshot = Arc::new(tokio::sync::Mutex::new(String::new()));
    tools.push(Arc::new(
        lmcode_core::tools::goal::UpdateGoalTool::with_grader(
            Arc::clone(&goal_handle),
            lmcode_core::tools::goal::GoalGrader {
                provider: Arc::clone(&shared_provider),
                evidence: Arc::clone(&evidence_snapshot),
            },
        ),
    ));
    tools.push(Arc::new(lmcode_core::tools::goal::WriteGoalNoteTool::new(
        Arc::clone(&goal_handle),
    )));

    let cron_handle: lmcode_core::tools::cron::CronHandle = Arc::new(tokio::sync::Mutex::new(
        lmcode_core::cron::CronStore::with_dir(lmcode_core::config::lmcode_home().join("cron")),
    ));
    tools.push(Arc::new(lmcode_core::tools::cron::CronCreateTool::new(
        Arc::clone(&cron_handle),
    )));
    tools.push(Arc::new(lmcode_core::tools::cron::CronDeleteTool::new(
        Arc::clone(&cron_handle),
    )));
    tools.push(Arc::new(lmcode_core::tools::cron::CronListTool::new(
        Arc::clone(&cron_handle),
    )));
    tools.push(Arc::new(AskUserQuestionTool::new()));

    let mut memo_store_out = None;
    let mut memo_error = None;
    match MemoStore::open(&MemoStore::default_path()) {
        Ok(memo_store) => {
            let memo_store = Arc::new(memo_store);
            memo_store_out = Some(Arc::clone(&memo_store));
            tools.push(Arc::new(MemoryLookupTool::new(
                Arc::clone(&memo_store),
                cwd.clone(),
                embedding_engine.clone(),
            )));
            tools.push(Arc::new(MemoryWriteTool::new(
                Arc::clone(&memo_store),
                cwd.clone(),
                input.session_id.to_string(),
                embedding_engine.clone(),
            )));
            tools.push(Arc::new(MemoryEditTool::new(Arc::clone(&memo_store))));
            tools.push(Arc::new(MemoryConsolidatePlanTool::new(Arc::clone(
                &memo_store,
            ))));
            tools.push(Arc::new(MemoryConsolidateApplyTool::new(memo_store)));
        }
        Err(error) => memo_error = Some(error.to_string()),
    }

    let (mcp_manager, mcp_tools, mcp_log) =
        lmcode_core::mcp_manager::McpManager::start_all(&cwd).await;
    tools.extend(mcp_tools);

    let skills = if input.skills_dirs.is_empty() {
        lmcode_core::skill::discover_skills(&cwd)
    } else {
        lmcode_core::skill::discover_skills_in(input.skills_dirs)
    };
    if !skills.is_empty() {
        tools.push(Arc::new(SkillTool::new(skills.clone())));
    }

    let permission_handle: lmcode_core::agent::PermissionHandle = Arc::new(std::sync::RwLock::new(
        lmcode_core::agent::PermissionRuntime::default(),
    ));
    let subagent_runner = Arc::new(
        lmcode_core::subagent::SubagentRunner::new(shared_provider, tools.clone(), cwd)
            .with_permissions(
                Arc::clone(&permission_handle),
                Some(Arc::clone(&plan_handle)),
            )
            .with_compaction_limits(
                input.max_context_size.unwrap_or(0),
                input.max_output_size.unwrap_or(8192),
            ),
    );
    tools.push(Arc::new(lmcode_core::tools::collaboration::AgentTool::new(
        Arc::clone(&subagent_runner),
    )));
    tools.push(Arc::new(
        lmcode_core::tools::collaboration::WolfPackTool::new(Arc::clone(&subagent_runner)),
    ));

    AssembledTools {
        tools,
        skills,
        mcp_manager,
        mcp_log,
        memo_store: memo_store_out,
        memo_error,
        plan_handle,
        goal_handle,
        cron_handle,
        permission_handle,
        evidence_snapshot,
        lsp_registry,
        provider_slot,
    }
}

const SYSTEM_PROMPT: &str = include_str!("system.md");

/// LMcode — interactive coding agent (Rust rewrite).
#[derive(Debug, Parser)]
#[command(name = "lm", version, about = "LMcode CLI (Rust rewrite)")]
struct Cli {
    /// One-shot prompt text (same as `-p`; quote multi-word prompts).
    #[arg(value_name = "PROMPT")]
    prompt_parts: Vec<String>,

    /// Run a single prompt non-interactively and exit. A bare `-p` still
    /// means prompt mode (validated as an empty prompt, like the legacy CLI).
    #[arg(
        short = 'p',
        long = "prompt",
        value_name = "PROMPT",
        num_args = 0..=1,
        default_missing_value = ""
    )]
    prompt: Option<String>,

    /// Model alias from config.toml (defaults to `default_model`).
    #[arg(short = 'm', long)]
    model: Option<String>,

    /// Path to config.toml (defaults to $LMCODE_HOME/config.toml or ~/.lmcode/config.toml).
    #[arg(long)]
    config: Option<std::path::PathBuf>,

    /// Auto-approve every tool call (non-interactive / automation mode).
    #[arg(short = 'y', long)]
    yolo: bool,

    /// Hidden compatibility alias for `--yolo`.
    #[arg(long = "yes", hide = true)]
    yes: bool,

    /// Hidden compatibility alias for `--yolo`.
    #[arg(long = "auto-approve", hide = true)]
    auto_approve: bool,

    /// Start in auto permission mode: non-sensitive calls are approved
    /// without prompting; calls touching sensitive paths still ask.
    #[arg(long)]
    auto: bool,

    /// Continue the most recent session for this directory.
    #[arg(short = 'C', long = "continue", visible_short_alias = 'c')]
    continue_session: bool,

    /// Resume a session: with an ID, load that session; without one, the
    /// most recent session for this directory.
    #[arg(short = 'S', long = "session", value_name = "ID", num_args = 0..=1, default_missing_value = "")]
    session: Option<String>,

    /// Alias of `-S/--session`.
    #[arg(short = 'r', long = "resume", value_name = "ID", num_args = 0..=1, default_missing_value = "")]
    resume: Option<String>,

    /// Start in plan mode.
    #[arg(long)]
    plan: bool,

    /// Load skills from these directories instead of auto-discovery
    /// (repeatable).
    #[arg(long = "skills-dir", value_name = "DIR")]
    skills_dirs: Vec<std::path::PathBuf>,

    /// Output format for prompt mode (defaults to text).
    #[arg(long = "output-format", value_enum)]
    output_format: Option<OutputFormat>,

    /// Launch the full-screen TUI (requires an interactive terminal).
    #[arg(long)]
    tui: bool,

    /// Sub-commands (session export, …).
    #[command(subcommand)]
    command: Option<CliCommand>,
}

/// Sub-commands mirroring the legacy CLI's commander commands.
///
/// Variant sizes differ a lot (StreamJson carries the whole cc-connect flag
/// set); the enum is built once per process, so the size difference is
/// irrelevant.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, clap::Subcommand)]
enum CliCommand {
    /// 导出会话为 ZIP 压缩包。
    Export {
        /// 要导出的会话 ID。默认使用最近的会话。
        #[arg(value_name = "SESSION_ID")]
        session_id: Option<String>,
        /// 输出 ZIP 路径。
        #[arg(short = 'o', long, value_name = "PATH")]
        output: Option<std::path::PathBuf>,
        /// 跳过历史会话确认。
        #[arg(short = 'y', long)]
        yes: bool,
        /// 不打包全局诊断日志（默认会包含，如存在）。
        #[arg(long = "no-include-global-log")]
        no_include_global_log: bool,
    },

    /// 管理 cc-connect 消息平台通道。
    Channel {
        #[command(subcommand)]
        action: ChannelAction,
    },

    /// 将旧版 lmcode-cli 安装的数据迁移到 lmcode。（已停用）
    Migrate,

    /// Serve the desktop over stdio JSON-RPC.
    AppServer,

    /// Hidden sub-command for the cc-connect / Claude Code stream-json
    /// protocol: reads user messages on stdin, emits NDJSON events.
    #[command(hide = true)]
    StreamJson {
        #[arg(long = "input-format")]
        input_format: Option<String>,
        #[arg(long = "output-format")]
        output_format: Option<String>,
        #[arg(long)]
        resume: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long = "permission-mode")]
        permission_mode: Option<String>,
        #[arg(long = "permission-prompt-tool")]
        permission_prompt_tool: Option<String>,
        #[arg(long = "replay-user-messages")]
        replay_user_messages: bool,
        #[arg(long)]
        verbose: bool,
        #[arg(long = "system-prompt")]
        system_prompt: Option<String>,
        #[arg(long = "append-system-prompt")]
        append_system_prompt: Option<String>,
        #[arg(long = "append-system-prompt-file")]
        append_system_prompt_file: Option<std::path::PathBuf>,
        #[arg(long = "allowedTools")]
        allowed_tools: Option<String>,
        #[arg(long = "disallowedTools")]
        disallowed_tools: Option<String>,
        #[arg(long)]
        effort: Option<String>,
        #[arg(long = "max-context-tokens")]
        max_context_tokens: Option<u64>,
        #[arg(long = "skills-dir")]
        skills_dirs: Vec<std::path::PathBuf>,
    },
}

/// `lm channel <action>`.
#[derive(Debug, clap::Subcommand)]
enum ChannelAction {
    /// 配置 cc-connect 并选择要连接的平台。
    Setup,
}

/// Prompt-mode output format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum OutputFormat {
    /// Plain text (default).
    Text,
    /// One JSON event per line (Claude Code stream-json compatible).
    StreamJson,
}

impl Cli {
    /// The effective one-shot prompt: `-p/--prompt`, or the positional parts.
    fn effective_prompt(&self) -> Option<String> {
        // Mirrors the legacy behaviour: a bare `-p` (empty value) still
        // counts as prompt mode, and a trailing positional fills the prompt —
        // including the regression case `-p --output-format stream-json
        // "explain this repo"` where `-p` swallows nothing and the positional
        // becomes the prompt.
        match &self.prompt {
            Some(prompt) if !prompt.is_empty() => Some(prompt.clone()),
            Some(_) if !self.prompt_parts.is_empty() => Some(self.prompt_parts.join(" ")),
            Some(_) => Some(String::new()),
            None if !self.prompt_parts.is_empty() => Some(self.prompt_parts.join(" ")),
            None => None,
        }
    }

    /// Effective session request: `--session` wins over its `--resume` alias.
    /// `Some("")` means "no ID given" (pick the most recent session).
    fn session_request(&self) -> Option<&str> {
        self.session.as_deref().or(self.resume.as_deref())
    }

    /// Whether `--yolo` (or a hidden compatibility alias) was given.
    fn yolo_requested(&self) -> bool {
        self.yolo || self.yes || self.auto_approve
    }
}

/// Option-conflict validation, ported from the legacy CLI's
/// `validateOptions` (same messages, same cases).
fn validate_options(cli: &Cli) -> Result<(), String> {
    let prompt = cli.effective_prompt();
    let prompt_mode = prompt.is_some();
    if let Some(prompt) = &prompt
        && prompt.trim().is_empty()
    {
        return Err("提示不能为空。".to_string());
    }
    if let Some(model) = &cli.model
        && model.trim().is_empty()
    {
        return Err("模型不能为空。".to_string());
    }
    if !prompt_mode && cli.output_format.is_some() {
        return Err("输出格式仅在提示模式下支持。".to_string());
    }
    // --yolo / --auto are redundant in prompt mode (it always forces auto
    // permission with headless approval), so they pass through as no-ops
    // instead of erroring — habit-compatible with `lm -p "..." -y`.
    if prompt_mode && cli.plan {
        return Err("--prompt 不能与 --plan 同时使用。".to_string());
    }
    if prompt_mode && cli.session.as_deref() == Some("") {
        return Err("在提示模式下不能使用不带 ID 的 --session。".to_string());
    }
    if cli.continue_session && cli.session_request().is_some() {
        return Err("--continue 和 --session 不能同时使用。".to_string());
    }
    if cli.yolo_requested() && cli.auto {
        return Err("--yolo 不能与 --auto 同时使用。".to_string());
    }
    let resuming = cli.continue_session || cli.session_request().is_some();
    if !prompt_mode && resuming && cli.yolo_requested() {
        return Err("--yolo 不能与 --continue 或 --session 同时使用。".to_string());
    }
    if !prompt_mode && resuming && cli.auto {
        return Err("--auto 不能与 --continue 或 --session 同时使用。".to_string());
    }
    if !prompt_mode && resuming && cli.plan {
        return Err("--plan 不能与 --continue 或 --session 同时使用。".to_string());
    }
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => {
            // Match the legacy CLI's exit codes (commander exits 1 for
            // unknown/invalid options; help/version display exits 0).
            use clap::error::ErrorKind;
            let _ = error.print();
            match error.kind() {
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => std::process::exit(0),
                ErrorKind::UnknownArgument | ErrorKind::InvalidValue => std::process::exit(1),
                _ => std::process::exit(2),
            }
        }
    };

    // Sub-commands run before any config/provider setup (they need neither).
    if let Some(command) = cli.command {
        match command {
            CliCommand::Export {
                session_id,
                output,
                yes,
                no_include_global_log,
            } => {
                let code = export::run_export(
                    session_id.as_deref(),
                    output.as_deref(),
                    yes,
                    no_include_global_log,
                );
                std::process::exit(code);
            }
            CliCommand::Channel {
                action: ChannelAction::Setup,
            } => {
                let code = channel::run_channel_setup();
                std::process::exit(code);
            }
            CliCommand::Migrate => {
                // Permanently disabled, kept for backwards compatibility
                // (same notice and exit code as the legacy CLI).
                println!("迁移功能已取消，不再支持从 lmcode-cli 导入数据。");
                std::process::exit(0);
            }
            CliCommand::AppServer => {
                lmcode_app_server::serve_stdio().await?;
                return Ok(());
            }
            CliCommand::StreamJson {
                resume,
                model,
                permission_mode,
                system_prompt,
                append_system_prompt,
                append_system_prompt_file,
                allowed_tools,
                disallowed_tools,
                effort,
                max_context_tokens,
                skills_dirs,
                ..
            } => {
                // `--append-system-prompt-file` content is appended after the
                // inline `--append-system-prompt` text (legacy order).
                let mut append_system_prompt = append_system_prompt;
                if let Some(path) = &append_system_prompt_file {
                    match std::fs::read_to_string(path) {
                        Ok(content) => {
                            append_system_prompt = Some(match append_system_prompt {
                                Some(existing) => format!("{existing}\n{content}"),
                                None => content,
                            });
                        }
                        Err(error) => eprintln!(
                            "[stream-json] warning: cannot read --append-system-prompt-file: {error}"
                        ),
                    }
                }
                stream_json::run_stream_json(stream_json::StreamJsonCommand {
                    config_path: cli.config.clone(),
                    resume,
                    model,
                    system_prompt,
                    append_system_prompt,
                    permission_mode,
                    allowed_tools,
                    disallowed_tools,
                    effort,
                    max_context_tokens,
                    skills_dirs,
                })
                .await?;
                return Ok(());
            }
        }
    }

    if let Err(message) = validate_options(&cli) {
        // Same prefix and exit code as the legacy CLI's OptionConflictError
        // path (`错误：…`, exit 1).
        eprintln!("错误：{message}");
        std::process::exit(1);
    }

    let config = load_config(cli.config.as_deref())?;
    let resolved = resolve_model(&config, cli.model.as_deref())?;
    let wire_model = resolved.model.clone();
    let display_name = resolved.display_name.clone();
    let max_context_size = resolved.max_context_size;
    let max_output_size = resolved.max_output_size;
    let image_in = resolved.image_in;
    let video_in = resolved.video_in;
    let base_url = resolved.base_url.clone();
    let api_key = resolved.api_key.clone();
    let provider = create_provider(resolved.into_provider_config())?;

    let cwd = std::env::current_dir()?;
    let mut ui = TerminalUi::new();

    // Session first: the memory tools need the session id.
    let session_store = SessionStore::new();
    let session = if let Some(id) = cli.session_request() {
        if id.is_empty() {
            match session_store.latest(&cwd)? {
                Some(session) => {
                    ui.info(&format!(
                        "resuming session {} ({} messages)",
                        session.id(),
                        session.messages.len()
                    ));
                    session
                }
                None => {
                    ui.info("no previous session for this directory; starting a new one");
                    session_store.create(&cwd, &display_name)?
                }
            }
        } else {
            match session_store.load(&cwd, id) {
                Ok(session) => {
                    ui.info(&format!(
                        "resuming session {} ({} messages)",
                        session.id(),
                        session.messages.len()
                    ));
                    session
                }
                Err(error) => {
                    eprintln!("error: cannot load session {id}: {error}");
                    std::process::exit(1);
                }
            }
        }
    } else if cli.continue_session {
        match session_store.latest(&cwd)? {
            Some(session) => {
                ui.info(&format!(
                    "resuming session {} ({} messages)",
                    session.id(),
                    session.messages.len()
                ));
                session
            }
            None => {
                ui.info("no previous session for this directory; starting a new one");
                session_store.create(&cwd, &display_name)?
            }
        }
    } else {
        session_store.create(&cwd, &display_name)?
    };
    let session_id = session.id().to_string();

    let assembled = assemble_tools(ToolAssemblyInput {
        cwd: &cwd,
        session_id: &session_id,
        provider: Arc::clone(&provider),
        base_url,
        api_key,
        image_in,
        video_in,
        max_context_size,
        max_output_size,
        skills_dirs: &cli.skills_dirs,
    })
    .await;

    if let Some(error) = &assembled.memo_error {
        ui.error(&format!("memory store unavailable: {error}"));
    }

    // Dream cadence: count this session and suggest /dream when due.
    {
        let mut tracker = lmcode_memory::DreamTracker::load(&lmcode_core::config::lmcode_home());
        tracker.record_session();
        if tracker.should_suggest() {
            ui.info("memory dream is due — run /dream to consolidate the memory store");
        }
        if let Err(error) = tracker.save() {
            ui.error(&format!("failed to save dream tracker: {error}"));
        }
    }

    for (ok, message) in &assembled.mcp_log {
        if *ok {
            ui.info(message);
        } else {
            ui.error(message);
        }
    }
    if !assembled.skills.is_empty() {
        ui.info(&format!("skills: {} loaded", assembled.skills.len()));
    }
    let system_prompt = if assembled.skills.is_empty() {
        SYSTEM_PROMPT.to_string()
    } else {
        format!(
            "{SYSTEM_PROMPT}\n\n{}",
            lmcode_core::skill::render_skill_prompt(&assembled.skills)
        )
    };

    let lsp_registry = assembled.lsp_registry;
    let plan_handle = assembled.plan_handle;
    let mcp_manager = assembled.mcp_manager;
    let skills = assembled.skills;

    let mut agent = Agent::new(provider, assembled.tools, system_prompt, cwd.clone());
    agent.attach_provider_slot(assembled.provider_slot);
    agent.attach_permission_handle(assembled.permission_handle);
    agent.apply_permission_config(&config);
    agent.apply_loop_control_config(&config);
    agent.set_image_in(image_in);
    let resuming_session = cli.continue_session || cli.session_request().is_some();
    if let Some(thinking) = resolve_initial_thinking(
        &config,
        &wire_model,
        resuming_session.then_some(session.state.thinking.as_str()),
        None,
    ) {
        agent.set_thinking_level(Some(thinking));
    }
    if cli.yolo_requested() {
        agent.set_permission_mode(PermissionMode::Yolo);
    } else if cli.auto {
        agent.set_permission_mode(PermissionMode::Auto);
    } else if resuming_session && let Some(saved_perm) = session.state.permission.as_deref() {
        match saved_perm.trim() {
            "manual" => agent.set_permission_mode(PermissionMode::Manual),
            "auto" => agent.set_permission_mode(PermissionMode::Auto),
            "yolo" => agent.set_permission_mode(PermissionMode::Yolo),
            _ => {}
        }
    }
    let resumed_plan = resuming_session && session.state.plan_mode;
    agent.attach_plan(Arc::clone(&plan_handle));
    agent.attach_goal(assembled.goal_handle);
    agent.attach_cron(assembled.cron_handle);
    agent.attach_evidence_snapshot(assembled.evidence_snapshot);
    agent.set_compaction_limits(
        max_context_size.unwrap_or(0),
        max_output_size.unwrap_or(8192),
    );
    agent.attach_session(session);
    if let Some(store) = assembled.memo_store {
        agent.attach_memo_store(store);
    }

    // `--plan` (or a resumed session saved in plan mode): activate plan mode.
    if cli.plan || resumed_plan {
        match plan_handle
            .lock()
            .await
            .enter(&lmcode_core::config::lmcode_home(), cli.plan)
        {
            Ok(path) => ui.info(&format!("plan mode active — plan file: {}", path.display())),
            Err(error) => ui.error(&format!("failed to enter plan mode: {error}")),
        }
    }

    // Non-interactive one-shot mode.
    if let Some(prompt) = cli.effective_prompt() {
        let previous_permission = agent.permission_mode();
        if !cli.yolo_requested() && previous_permission != PermissionMode::Auto {
            agent.set_permission_mode(PermissionMode::Auto);
        }
        let turn_result = match cli.output_format.unwrap_or(OutputFormat::Text) {
            OutputFormat::Text => {
                let outcome = agent.run_turn(&prompt, &mut ui).await;
                ui.finish_turn();
                match outcome {
                    Ok(outcome) => {
                        if outcome.interrupted {
                            ui.info("interrupted (history rolled back)");
                        } else if let Some(id) = agent.session_id() {
                            eprintln!("恢复此会话：lm -r {id}");
                        }
                        Ok(())
                    }
                    Err(error) => Err(error.into()),
                }
            }
            OutputFormat::StreamJson => {
                let allow_headless_approve = cli.yolo_requested()
                    || (!cli.auto
                        && matches!(config.default_permission_mode, Some(PermissionMode::Yolo)));
                let mut stream_ui = stream_json::StreamJsonUi::new(agent.session_id())
                    .with_headless_approval(allow_headless_approve);
                let before = agent.usage();
                let outcome = agent.run_turn(&prompt, &mut stream_ui).await;
                let after = agent.usage();
                let usage = (
                    after
                        .total
                        .input_tokens
                        .saturating_sub(before.total.input_tokens),
                    after
                        .total
                        .output_tokens
                        .saturating_sub(before.total.output_tokens),
                );
                match outcome {
                    Ok(outcome) => {
                        stream_ui.finish_with_usage(outcome.interrupted, Some(usage));
                        if let Some(id) = agent.session_id() {
                            stream_ui.emit_resume_hint(id);
                        }
                        Ok(())
                    }
                    Err(error) => Err(error.into()),
                }
            }
        };
        agent.set_permission_mode(previous_permission);
        agent.extract_memories_on_exit().await;
        lsp_registry.stop_all().await;
        return turn_result;
    }

    // Full-screen TUI (interactive terminals only).
    if cli.tui {
        if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
            let session_id = agent.session_id().map(str::to_string);
            let tui_result = lmcode_tui::run_with_config(
                agent,
                display_name.clone(),
                session_id,
                mcp_manager,
                cli.config.clone(),
            )
            .await;
            lsp_registry.stop_all().await;
            return tui_result;
        }
        ui.error("--tui requires an interactive terminal; falling back to the plain REPL");
    }

    ui.banner(&display_name);
    if let Some(id) = agent.session_id() {
        ui.info(&format!("session {id}"));
    }

    loop {
        ui.prompt();
        let line = tokio::select! {
            result = ui::read_line_async() => match result {
                Ok(Some(line)) => line,
                Ok(None) => break, // EOF (Ctrl+Z / piped input exhausted)
                Err(error) => {
                    ui.error(&format!("failed to read input: {error}"));
                    break;
                }
            },
            () = wait_for_ctrl_c() => {
                println!();
                break;
            }
        };

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let head = parts.next().unwrap_or("");
        let rest = parts.next().unwrap_or("").trim();
        let cmd_lower = head.to_ascii_lowercase();

        match cmd_lower.as_str() {
            "/exit" | "/quit" | "/q" => break,
            "/clear" | "/new" => {
                agent.clear_history();
                ui.info("history cleared");
            }
            "/help" | "/h" | "/?" => ui.help(),
            "/sessions" | "/resume" => match session_store.list(&cwd) {
                Ok(sessions) if sessions.is_empty() => {
                    ui.info("no sessions for this directory");
                }
                Ok(sessions) => {
                    ui.info(&format!(
                        "{} session(s) for this directory:",
                        sessions.len()
                    ));
                    for state in sessions.iter().take(10) {
                        let title = state.title.as_deref().unwrap_or("(untitled)");
                        println!("  {}  {}  {title}", state.id, state.updated_at);
                    }
                }
                Err(error) => ui.error(&format!("{error}")),
            },
            "/plan" => {
                let home = lmcode_core::config::lmcode_home();
                let mut plan = plan_handle.lock().await;
                match rest.to_ascii_lowercase().as_str() {
                    "" => {
                        if plan.is_active() {
                            plan.exit();
                            let _ = agent.persist_plan_mode(false);
                            ui.info("plan mode disabled");
                        } else {
                            match plan.enter(&home, false) {
                                Ok(path) => {
                                    let _ = agent.persist_plan_mode(true);
                                    ui.info(&format!("plan mode active — {}", path.display()));
                                }
                                Err(err) => ui.error(&format!("{err}")),
                            }
                        }
                    }
                    "on" => match plan.enter(&home, false) {
                        Ok(path) => {
                            let _ = agent.persist_plan_mode(true);
                            ui.info(&format!("plan mode active — {}", path.display()));
                        }
                        Err(err) => ui.error(&format!("{err}")),
                    },
                    "off" => {
                        plan.exit();
                        let _ = agent.persist_plan_mode(false);
                        ui.info("plan mode disabled");
                    }
                    "clear" => {
                        if let Some(path) = plan.plan_path().map(Path::to_path_buf) {
                            let _ = std::fs::remove_file(path);
                        }
                        plan.exit();
                        let _ = agent.persist_plan_mode(false);
                        ui.info("plan cleared and plan mode disabled");
                    }
                    other => ui.error(&format!("unknown /plan argument `{other}`")),
                }
            }
            "/compact" => {
                let instr = (!rest.is_empty()).then_some(rest);
                match agent.compact_now(instr).await {
                    Ok(outcome) => ui.info(&format!(
                        "compacted {} message(s): {} → {} estimated tokens",
                        outcome.compacted_count, outcome.tokens_before, outcome.tokens_after
                    )),
                    Err(error) => ui.error(&format!("{error}")),
                }
            }
            "/revoke" | "/undo" => {
                let count = if rest.is_empty() {
                    1usize
                } else {
                    rest.parse::<usize>().unwrap_or(0)
                };
                if count == 0 {
                    ui.error("usage: /revoke [positive integer]");
                } else {
                    let before = agent.history().len();
                    agent.undo(count);
                    let _ = agent.save_session();
                    if agent.history().len() == before {
                        ui.info("nothing to revoke");
                    } else {
                        ui.info(&format!("revoked last {count} turn(s)"));
                    }
                }
            }
            "/permission" | "/auto" | "/yolo" | "/yes" | "/manual" => {
                let target = match cmd_lower.as_str() {
                    "/auto" => "auto",
                    "/yolo" | "/yes" => "yolo",
                    "/manual" => "manual",
                    _ => rest,
                };
                match target.to_ascii_lowercase().as_str() {
                    "" => {
                        let cur = match agent.permission_mode() {
                            PermissionMode::Manual => "manual",
                            PermissionMode::Auto => "auto",
                            PermissionMode::Yolo => "yolo",
                        };
                        ui.info(&format!("current permission mode: {cur}"));
                    }
                    "manual" => {
                        agent.set_permission_mode(PermissionMode::Manual);
                        let _ = agent.persist_permission("manual");
                        ui.info("permission mode set to manual");
                    }
                    "auto" => {
                        agent.set_permission_mode(PermissionMode::Auto);
                        let _ = agent.persist_permission("auto");
                        ui.info("permission mode set to auto");
                    }
                    "yolo" | "yes" => {
                        agent.set_permission_mode(PermissionMode::Yolo);
                        let _ = agent.persist_permission("yolo");
                        ui.info("permission mode set to yolo");
                    }
                    other => ui.error(&format!(
                        "unknown permission mode `{other}` (use manual, auto, or yolo)"
                    )),
                }
            }
            "/rename" | "/title" => match agent.rename_session(rest) {
                Ok(()) => ui.info(&format!("session renamed to \"{}\"", rest.trim())),
                Err(error) => ui.error(&format!("{error}")),
            },
            "/skills" => {
                if skills.is_empty() {
                    ui.info("no skills discovered");
                } else {
                    for s in &skills {
                        println!("  /{} — {}", s.name, s.description);
                    }
                }
            }
            "/dream" => {
                let prompt = "Run the built-in `dream` skill to consolidate and deduplicate cross-session memories using MemoryConsolidatePlan and MemoryConsolidateApply.";
                match agent.run_turn(prompt, &mut ui).await {
                    Ok(outcome) => {
                        ui.finish_turn();
                        if outcome.interrupted {
                            ui.info("interrupted (history rolled back)");
                        }
                    }
                    Err(error) => {
                        ui.finish_turn();
                        ui.error(&format!("{error}"));
                    }
                }
            }
            _ => match agent.run_turn(trimmed, &mut ui).await {
                Ok(outcome) => {
                    ui.finish_turn();
                    if outcome.interrupted {
                        ui.info("interrupted (history rolled back)");
                    } else if outcome.hit_step_limit {
                        ui.info("step limit reached — send another message to continue");
                    }
                }
                Err(error) => {
                    ui.finish_turn();
                    ui.error(&format!("{error}"));
                }
            },
        }
    }

    agent.extract_memories_on_exit().await;
    lsp_registry.stop_all().await;
    Ok(())
}

/// Resolve the initial thinking effort for CLI / TUI / `stream-json` sessions:
/// explicit CLI `--effort` > resumed session `thinking` > `[thinking]` table >
/// `default_thinking` (with DeepSeek Flash calibrated to `"low"`).
pub(crate) fn resolve_initial_thinking(
    config: &lmcode_core::config::RawConfig,
    wire_model: &str,
    resumed_thinking: Option<&str>,
    cli_effort: Option<&str>,
) -> Option<String> {
    if let Some(effort) = cli_effort.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(effort.to_ascii_lowercase());
    }
    if let Some(saved) = resumed_thinking
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("off"))
    {
        return Some(saved.to_ascii_lowercase());
    }
    if let Some(tbl) = config.extra.get("thinking").and_then(|v| v.as_table()) {
        let mode = tbl.get("mode").and_then(|v| v.as_str()).unwrap_or("on");
        if mode.eq_ignore_ascii_case("off") {
            return Some("off".to_string());
        }
        if let Some(effort) = tbl
            .get("effort")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(effort.to_ascii_lowercase());
        }
    }
    if let Some(default_on) = config.default_thinking {
        return Some(if default_on {
            if lmcode_llm::providers::is_deepseek_flash_model(wire_model) {
                "low".to_string()
            } else {
                "high".to_string()
            }
        } else {
            "off".to_string()
        });
    }
    None
}

#[cfg(test)]
mod cli_thinking_tests {
    use super::*;

    #[test]
    fn resolve_initial_thinking_respects_effort_resume_and_deepseek_flash() {
        let mut cfg = lmcode_core::config::RawConfig {
            default_thinking: Some(true),
            ..Default::default()
        };

        // Explicit --effort always wins.
        assert_eq!(
            resolve_initial_thinking(&cfg, "deepseek-v4.1-flash", Some("medium"), Some("Max")),
            Some("max".to_string())
        );
        // Resumed non-off session thinking overrides config default.
        assert_eq!(
            resolve_initial_thinking(&cfg, "claude-sonnet-4-6", Some("medium"), None),
            Some("medium".to_string())
        );
        // Boolean `default_thinking = true` calibrates DeepSeek Flash to `"low"` and others to `"high"`.
        assert_eq!(
            resolve_initial_thinking(&cfg, "deepseek-v4.1-flash", None, None),
            Some("low".to_string())
        );
        assert_eq!(
            resolve_initial_thinking(&cfg, "claude-sonnet-4-6", None, None),
            Some("high".to_string())
        );
        // `default_thinking = false` explicitly emits `"off"`.
        cfg.default_thinking = Some(false);
        assert_eq!(
            resolve_initial_thinking(&cfg, "deepseek-v4.1-flash", None, None),
            Some("off".to_string())
        );
    }
}
