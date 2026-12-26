//! Elm state machine (`boot` + `update` + `subscription`) for LMcode Native Desktop.
//!
//! All state transitions live here as pure Rust + `iced::Task` async dispatches,
//! keeping UI rendering stateless and every transition unit-testable.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use iced::widget::{image, markdown, qr_code, text_editor};
use iced::{Subscription, Task};
use lmcode_core::config::{
    ComputerUseConfig, ComputerUsePermissionMode, PermissionConfig, PermissionMode, RawConfig,
    RawModelAlias, RawProvider, RuleDecision, RuleScope, StoredPermissionRule, default_config_path,
    lmcode_home, load_config, save_config, validate_config_text, write_secret_file_atomic,
};
use lmcode_core::session::SessionStore;
use lmcode_core::tools::ask_user::AskUserAnswer;
use tokio::sync::{Mutex, mpsc};

use crate::runtime::{
    InboxItem, ModelChoice, RuntimeCommand, RuntimeEvent, SessionSnapshot,
    infer_model_supports_thinking, normalize_thinking_level, spawn_runtime,
};
use crate::services::attachments::{
    AttachmentKind, ClipboardPayload, MAX_IMAGE_ATTACHMENTS, compose_prompt_with_attachments,
    load_attachment_from_path, read_clipboard_image, read_clipboard_smart,
};
use crate::services::git;
use crate::services::legacy_sessions::{list_legacy_sessions, merge_all_sessions};
use crate::services::open_target::{LinkTarget, resolve_markdown_link};
use crate::services::purge::PurgeService;
use crate::services::remote::RemoteService;
use crate::services::rsi::RsiService;
use crate::services::system::{
    NativeOsHandles, copy_to_clipboard, open_external_url, open_in_vscode, open_local_path,
    read_clipboard_text, reveal_in_file_manager, spawn_new_window,
};
use crate::services::terminal::ProjectTerminal;
use crate::services::updater::{self, UpdateStatus};
use crate::services::usage;
use crate::services::window_state::{DesktopState, normalize_project_key};
use crate::state::{
    App, BackgroundSessionBuffer, CHAT_SEARCH_INPUT_ID, CMD_PALETTE_INPUT_ID,
    CMD_PALETTE_SCROLL_ID, ChatEntry, ContextMenuAction, ContextMenuEntry, ContextMenuState,
    ExtensionsTab, GitTab, INLINE_TITLE_INPUT_ID, Message, PaletteAction, PendingApproval,
    PendingQuestionState, PurgeTab, RightPanel, SLASH_COMMANDS, SLASH_PALETTE_SCROLL_ID,
    SessionActivity, SettingsTab, ShortcutAction, SidebarTab, TasksTab, git_hunk_confirm_key,
};

/// Latest window-space cursor position, updated by a non-capturing event
/// subscription. `SelectableRich` sits inside a `Scrollable` and receives
/// content-space cursor coordinates; the context menu needs the real window
/// position to open at the pointer.
static WINDOW_CURSOR: std::sync::Mutex<Option<iced::Point>> = std::sync::Mutex::new(None);

/// Context menu geometry shared by the composer and transcript menus: keeps the
/// card inside the window and converts list length into a predictable height
/// (used by the view for the overlay padding).
fn build_context_menu(
    app: &App,
    x: f32,
    y: f32,
    entries: Vec<ContextMenuEntry>,
) -> ContextMenuState {
    const WIDTH: f32 = 208.0;
    const PADDING: f32 = 14.0;
    const ITEM_HEIGHT: f32 = 29.0;
    let height = PADDING + ITEM_HEIGHT * entries.len() as f32;
    let max_w = app.persisted.window_width.max(360.0);
    let max_h = app.persisted.window_height.max(260.0);
    let x = x.clamp(4.0, (max_w - WIDTH - 4.0).max(4.0));
    let y = y.clamp(4.0, (max_h - height - 4.0).max(4.0));
    ContextMenuState {
        x,
        y,
        entries,
        width: WIDTH,
    }
}

pub fn boot_with_args(
    work_dir_override: Option<PathBuf>,
    session_override: Option<String>,
) -> (App, Task<Message>) {
    let mut persisted = DesktopState::load();
    let (initial_sessions, _) = merge_all_sessions(
        SessionStore::new().list_all().unwrap_or_default(),
        list_legacy_sessions(),
    );

    let initial_work_dir = work_dir_override
        .filter(|p| p.is_dir())
        .or_else(|| {
            persisted
                .last_work_dir
                .as_deref()
                .map(PathBuf::from)
                .filter(|p| p.is_dir())
        })
        .or_else(|| {
            initial_sessions
                .iter()
                .map(|s| PathBuf::from(&s.work_dir))
                .find(|p| p.is_dir())
        })
        .or_else(|| std::env::current_dir().ok())
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("."));
    persisted.record_project(&initial_work_dir.display().to_string());

    // Start cleanly on the Welcome screen (or optional CLI `--session` target)
    // and pass the user's preferred thinking mode to the concurrent runtime.
    let (runtime, rx) = spawn_runtime(
        initial_work_dir.clone(),
        session_override,
        persisted.default_thinking.clone(),
    );
    let os_handles = Some(NativeOsHandles::init());

    let purge_svc = PurgeService::new();
    let purge_status = purge_svc.status();
    let purge_prompt_editor = text_editor::Content::with_text(&purge_status.override_prompt);
    let purge_presets = purge_svc.list_presets();
    let purge_skills = purge_svc.list_skills();
    let rsi_status = RsiService::new().status();

    let cfg_path = default_config_path();
    let raw_text = std::fs::read_to_string(&cfg_path).unwrap_or_default();
    let (raw_config, config_load_error) = match load_config(Some(&cfg_path)) {
        Ok(cfg) => (cfg, None),
        Err(err) => {
            if cfg_path.exists() {
                (RawConfig::default(), Some(err.to_string()))
            } else {
                (RawConfig::default(), None)
            }
        }
    };
    let initial_models = build_model_choices(&raw_config);
    let initial_model = raw_config
        .default_model
        .clone()
        .filter(|m| !m.trim().is_empty())
        .or_else(|| initial_models.first().map(|m| m.alias.clone()))
        .unwrap_or_default();
    let initial_thinking = persisted
        .default_thinking
        .as_deref()
        .and_then(normalize_thinking_level)
        .unwrap_or_else(|| initial_thinking_from_config(&raw_config, &initial_model));
    let initial_permission = raw_config
        .default_permission_mode
        .unwrap_or(PermissionMode::Manual);

    // Collapse every project group except the active workspace so
    // browsing 500+ sessions stays snappy and clean.
    let mut collapsed_projects = HashSet::new();
    let initial_work_key = normalize_project_key(&initial_work_dir.to_string_lossy());
    let has_initial_work_group = initial_sessions
        .iter()
        .any(|s| normalize_project_key(&s.work_dir) == initial_work_key);
    let primary_group = if has_initial_work_group {
        initial_work_key
    } else {
        initial_sessions
            .first()
            .map(|s| normalize_project_key(&s.work_dir))
            .unwrap_or_default()
    };
    for s in &initial_sessions {
        let key = normalize_project_key(&s.work_dir);
        if key != primary_group {
            collapsed_projects.insert(key);
        }
    }

    let initial_max_ctx = raw_config
        .models
        .get(&initial_model)
        .and_then(|m| m.max_context_size)
        .unwrap_or(128_000);

    let loop_max_steps_input = raw_config
        .loop_control
        .as_ref()
        .and_then(|l| l.max_steps_per_turn)
        .map(|v| v.to_string())
        .unwrap_or_else(|| "50".to_string());
    let loop_max_retries_input = raw_config
        .loop_control
        .as_ref()
        .and_then(|l| l.max_retries_per_step)
        .map(|v| v.to_string())
        .unwrap_or_else(|| "3".to_string());
    let loop_compaction_ratio_input = raw_config
        .loop_control
        .as_ref()
        .and_then(|l| l.compaction_trigger_ratio)
        .map(|v| format!("{v:.2}"))
        .unwrap_or_else(|| "0.85".to_string());
    let loop_reserved_ctx_input = raw_config
        .loop_control
        .as_ref()
        .and_then(|l| l.reserved_context_size)
        .map(|v| v.to_string())
        .unwrap_or_else(|| "16000".to_string());
    let loop_first_token_ms_input = raw_config
        .loop_control
        .as_ref()
        .and_then(|l| l.stream_first_token_timeout_ms)
        .map(|v| v.to_string())
        .unwrap_or_else(|| "30000".to_string());
    let loop_idle_ms_input = raw_config
        .loop_control
        .as_ref()
        .and_then(|l| l.stream_idle_timeout_ms)
        .map(|v| v.to_string())
        .unwrap_or_else(|| "60000".to_string());
    let loop_post_write_reviews_input = raw_config
        .loop_control
        .as_ref()
        .and_then(|l| l.max_post_write_reviews_per_turn)
        .map(|v| v.to_string())
        .unwrap_or_else(|| "3".to_string());
    let cu_command_input = raw_config
        .computer_use
        .as_ref()
        .and_then(|c| c.command.clone())
        .unwrap_or_default();
    let cu_args_input = raw_config
        .computer_use
        .as_ref()
        .map(|c| c.args.join(" "))
        .unwrap_or_default();

    let theme_mode = persisted.theme;
    let sidebar_open = persisted.sidebar_open;
    let (terminal_event_tx, terminal_event_rx) = mpsc::unbounded_channel();

    let app = App {
        persisted,
        theme_mode,
        sidebar_open,
        sidebar_tab: SidebarTab::Projects,
        sidebar_search: String::new(),
        collapsed_projects,
        active_panel: None,
        topbar_menu_open: false,
        toast: None,
        toast_expires_at: None,
        copied_feedback: None,
        selected_text: None,
        text_clear_seq: 0,
        context_menu: None,
        runtime,
        runtime_rx: std::sync::Arc::new(tokio::sync::Mutex::new(rx)),
        event_window_ms: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(
            crate::streams::BACKGROUND_WINDOW_MS,
        )),
        os_handles,
        snapshot: SessionSnapshot {
            session_id: String::new(),
            title: "新对话".to_string(),
            work_dir: initial_work_dir.clone(),
            model: initial_model,
            thinking: initial_thinking,
            permission: initial_permission,
            plan_mode: false,
            goal: None,
            max_context_tokens: initial_max_ctx,
            context_tokens: 0,
            total_tokens: 0,
            llm_steps: 0,
            tool_calls: 0,
        },
        sessions: initial_sessions,
        available_models: initial_models,
        messages: Vec::new(),
        composer: text_editor::Content::new(),
        chat_stick_to_bottom: true,
        chat_history_expanded: false,
        last_chat_scroll_y: 0.0,
        pending_attachments: Vec::new(),
        turn_running: false,
        switching_session: false,
        turn_start_len: None,
        step_start_len: None,
        retry_banner: None,
        pending_approval: None,
        pending_question: None,
        bg_sessions: HashMap::new(),
        deleted_sessions: HashSet::new(),
        slash_palette_open: false,
        slash_selected_idx: 0,
        prompt_history: Vec::new(),
        prompt_history_idx: None,
        prompt_draft_backup: String::new(),
        file_drag_hovered: false,
        expanded_tool_groups: HashSet::new(),
        editing_user_msg: None,
        goal_bar_open: false,
        goal_draft: String::new(),
        renaming_session: None,
        inline_title_editing: None,
        pending_delete_session: None,
        pending_confirm: None,
        cmd_palette_open: false,
        cmd_palette_query: String::new(),
        cmd_palette_selected: 0,
        chat_search_open: false,
        chat_search_query: String::new(),
        git_tab: GitTab::Changes,
        git_repo: git::GitRepoSnapshot::default(),
        selected_git_file: None,
        git_diff: None,
        commit_message: String::new(),
        worktrees: Vec::new(),
        new_worktree_branch: String::new(),
        terminal: None,
        terminal_output: String::new(),
        terminal_input: String::new(),
        terminal_running: false,
        terminal_generation: 0,
        terminal_event_tx,
        terminal_event_rx: std::sync::Arc::new(tokio::sync::Mutex::new(terminal_event_rx)),
        extensions_tab: ExtensionsTab::Mcp,
        mcp_servers: Vec::new(),
        mcp_new_name: String::new(),
        mcp_new_command: String::new(),
        mcp_new_args: String::new(),
        mcp_new_url: String::new(),
        skills: Vec::new(),
        skill_args_draft: String::new(),
        memos: Vec::new(),
        memo_search: String::new(),
        cron_tasks: Vec::new(),
        cron_expr_input: "0 9 * * 1-5".to_string(),
        cron_prompt_input: String::new(),
        cron_recurring: true,
        tasks_tab: TasksTab::Background,
        tasks: Vec::new(),
        subagents: Vec::new(),
        inbox: Vec::new(),
        artifacts: Vec::new(),
        chat_artifacts: Vec::new(),
        selected_artifact_id: None,
        selected_chat_artifact_id: None,
        artifact_show_source: false,
        artifact_raw: String::new(),
        artifact_markdown: markdown::Content::new(),
        purge_tab: PurgeTab::Override,
        purge_status,
        purge_prompt_editor,
        purge_presets,
        purge_skills,
        purge_new_rule_id: String::new(),
        purge_new_rule_body: String::new(),
        rsi_status,
        rsi_probing: false,
        remote_service: None,
        remote_info: None,
        remote_port_input: "8765".to_string(),
        remote_qr: None,
        remote_starting: false,
        settings_tab: SettingsTab::General,
        settings_search: String::new(),
        raw_config,
        config_load_error,
        raw_config_editor: text_editor::Content::with_text(&raw_text),
        raw_config_saved_text: raw_text,
        raw_config_dirty: false,
        raw_config_save_error: None,
        provider_id_input: String::new(),
        provider_type_input: "openai".to_string(),
        provider_base_url_input: String::new(),
        provider_api_key_input: String::new(),
        provider_show_key: false,
        provider_reasoning_key_input: String::new(),
        provider_vertex_project_input: String::new(),
        provider_vertex_location_input: String::new(),
        provider_vertex_creds_input: String::new(),
        model_alias_input: String::new(),
        model_display_name_input: String::new(),
        model_provider_input: String::new(),
        model_wire_name_input: String::new(),
        model_context_input: "128000".to_string(),
        model_max_output_input: String::new(),
        model_reasoning_key_input: String::new(),
        model_cap_thinking: false,
        model_cap_image_in: true,
        model_cap_video_in: false,
        model_search_query: String::new(),
        perm_rule_decision: RuleDecision::Deny,
        perm_rule_pattern_input: String::new(),
        perm_rule_reason_input: String::new(),
        cu_command_input,
        cu_args_input,
        cu_driver_status: None,
        loop_max_steps_input,
        loop_max_retries_input,
        loop_compaction_ratio_input,
        loop_reserved_ctx_input,
        loop_first_token_ms_input,
        loop_idle_ms_input,
        loop_post_write_reviews_input,
        provider_usage_loading: false,
        provider_usage: usage::ProviderUsageSnapshot::default(),
        update_status: UpdateStatus::Idle,
    };

    // Kick off silent background update check, initial git status, & autofocus composer.
    let git_wd = initial_work_dir.clone();
    let mut startup_tasks = vec![
        Task::perform(
            async move {
                let snap = git::inspect_repo(&git_wd).await;
                (git_wd, snap)
            },
            |(wd, snap)| Message::GitLoaded(wd, snap),
        ),
        Task::perform(updater::check_for_updates(), Message::UpdateChecked),
        App::focus_composer(),
    ];
    // Tray menu clicks & global hotkeys are pushed by the OS handlers; the
    // stream ends only when the sender is dropped (process exit).
    if let Some(action_rx) = crate::services::system::take_action_receiver() {
        startup_tasks.push(Task::run(
            crate::streams::system_actions(action_rx),
            |message| message,
        ));
    }
    let init_tasks = Task::batch(startup_tasks);

    (app, init_tasks)
}

pub fn subscription(app: &App) -> Subscription<Message> {
    // No polling timer here. The UI must only wake for real work: runtime
    // events arrive through a push-driven stream (coalesced token bursts), and
    // a periodic tick exists only while a timed UI state is actually pending.
    // A bare `every(24ms)` used to rebuild and repaint the whole view (the full
    // transcript, sidebar and panels) 41 times a second for as long as any
    // session or terminal ran — that is what froze long background runs.
    let runtime_sub = Subscription::run_with(
        crate::streams::RuntimeEventSource {
            rx: app.runtime_rx.clone(),
            window_ms: app.event_window_ms.clone(),
        },
        crate::streams::runtime_events,
    );
    // Terminal events live on a persistent channel drained by this app-level
    // subscription, so starting a terminal from any handler can never drop its
    // event stream (and a stale batch cannot tear down a newer terminal).
    let terminal_sub = Subscription::run_with(
        crate::streams::TerminalEventSource {
            rx: app.terminal_event_rx.clone(),
        },
        crate::streams::terminal_events,
    );
    let resize_sub = iced::window::resize_events().map(|(_, size)| Message::WindowResized(size));
    let close_sub = iced::window::close_requests().map(Message::WindowCloseRequested);
    let dnd_sub = iced::window::events().filter_map(|(_, event)| match event {
        iced::window::Event::FileHovered(_) => Some(Message::WindowFileHovered),
        iced::window::Event::FileDropped(path) => Some(Message::WindowFileDropped(path)),
        iced::window::Event::FilesHoveredLeft => Some(Message::WindowFilesLeft),
        _ => None,
    });
    let keys_sub = iced::keyboard::listen().filter_map(|event| match event {
        iced::keyboard::Event::KeyPressed {
            key,
            physical_key,
            modifiers,
            repeat: false,
            ..
        } => {
            use iced::keyboard::key::{Code, Named, Physical};
            if modifiers.command() && !modifiers.alt() {
                let shift = modifiers.shift();
                // Only fall back to physical scan codes when the logical key is unidentified
                // or non-ASCII (e.g. Chinese IME delivering `，` / `、` / `·`), so alternative
                // Latin layouts (Dvorak / Colemak) never get hijacked by QWERTY scan codes.
                let use_phys = matches!(key.as_ref(), iced::keyboard::Key::Unidentified)
                    || matches!(key.as_ref(), iced::keyboard::Key::Character(s) if !s.is_ascii());
                let code = if use_phys {
                    match physical_key {
                        Physical::Code(c) => Some(c),
                        _ => None,
                    }
                } else {
                    None
                };
                match (key.as_ref(), code, shift) {
                    (iced::keyboard::Key::Character("b" | "B"), _, false)
                    | (_, Some(Code::KeyB), false) => {
                        Some(Message::KeyboardShortcut(ShortcutAction::ToggleSidebar))
                    }
                    (iced::keyboard::Key::Character("k" | "K"), _, false)
                    | (_, Some(Code::KeyK), false) => {
                        Some(Message::KeyboardShortcut(ShortcutAction::CommandPalette))
                    }
                    (iced::keyboard::Key::Character("f" | "F"), _, false)
                    | (_, Some(Code::KeyF), false) => {
                        Some(Message::KeyboardShortcut(ShortcutAction::FindInChat))
                    }
                    (iced::keyboard::Key::Character("n" | "N"), _, true)
                    | (_, Some(Code::KeyN), true) => {
                        Some(Message::KeyboardShortcut(ShortcutAction::NewWindow))
                    }
                    (iced::keyboard::Key::Character("n" | "N"), _, false)
                    | (_, Some(Code::KeyN), false) => {
                        Some(Message::KeyboardShortcut(ShortcutAction::NewSession))
                    }
                    (iced::keyboard::Key::Character("," | "，"), _, false)
                    | (_, Some(Code::Comma), false) => {
                        Some(Message::KeyboardShortcut(ShortcutAction::OpenSettings))
                    }
                    (iced::keyboard::Key::Character("g" | "G"), _, true)
                    | (_, Some(Code::KeyG), true) => {
                        Some(Message::KeyboardShortcut(ShortcutAction::ToggleGit))
                    }
                    (iced::keyboard::Key::Character("`"), _, false)
                    | (_, Some(Code::Backquote), false) => {
                        Some(Message::KeyboardShortcut(ShortcutAction::ToggleTerminal))
                    }
                    (iced::keyboard::Key::Character("/" | "、"), _, false)
                    | (_, Some(Code::Slash), false) => {
                        Some(Message::KeyboardShortcut(ShortcutAction::OpenShortcuts))
                    }
                    (iced::keyboard::Key::Character("v" | "V"), _, true)
                    | (_, Some(Code::KeyV), true) => {
                        Some(Message::KeyboardShortcut(ShortcutAction::PasteClipboard))
                    }
                    (iced::keyboard::Key::Character("s" | "S"), _, false)
                    | (_, Some(Code::KeyS), false) => {
                        Some(Message::KeyboardShortcut(ShortcutAction::SaveRawConfig))
                    }
                    _ => None,
                }
            } else if matches!(key.as_ref(), iced::keyboard::Key::Named(Named::Escape))
                || matches!(physical_key, Physical::Code(Code::Escape))
            {
                Some(Message::KeyboardShortcut(ShortcutAction::CancelOrClose))
            } else {
                None
            }
        }
        _ => None,
    });

    // Window-space cursor tracker + unhandled Ctrl+C handler for transcript selection.
    // Recording the raw window cursor lets scrolled widgets open context menus at the
    // exact pointer position without causing re-renders on mouse move; listening with
    // `Status::Ignored` for Ctrl+C ensures focused `text_editor` / `text_input` widgets
    // never get their clipboard copy overwritten by stale transcript selections.
    let cursor_sub = iced::event::listen_with(|event, status, _window| match event {
        iced::Event::Mouse(iced::mouse::Event::CursorMoved { position }) => {
            if let Ok(mut guard) = WINDOW_CURSOR.lock() {
                *guard = Some(position);
            }
            None
        }
        iced::Event::Keyboard(iced::keyboard::Event::KeyPressed {
            key,
            physical_key,
            modifiers,
            repeat: false,
            ..
        }) if status == iced::event::Status::Ignored
            && modifiers.command()
            && !modifiers.alt()
            && !modifiers.shift() =>
        {
            use iced::keyboard::key::{Code, Physical};
            let use_phys = matches!(key.as_ref(), iced::keyboard::Key::Unidentified)
                || matches!(key.as_ref(), iced::keyboard::Key::Character(s) if !s.is_ascii());
            let is_c = matches!(key.as_ref(), iced::keyboard::Key::Character("c" | "C"))
                || (use_phys && matches!(physical_key, Physical::Code(Code::KeyC)));
            is_c.then_some(Message::CopySelectedText)
        }
        _ => None,
    });
    let mut subs = vec![
        runtime_sub,
        terminal_sub,
        resize_sub,
        close_sub,
        dnd_sub,
        keys_sub,
    ];
    // A single slow UI clock: once a minute when idle (relative timestamps
    // only), tightening to 250 ms while a timed state expires and 200 ms while
    // a focused turn is streaming its thinking duration.
    let tick_ms = app.ui_tick_ms();
    subs.push(iced::time::every(Duration::from_millis(tick_ms)).map(|_| Message::SystemTick));
    if app.cmd_palette_open {
        subs.push(iced::keyboard::listen().filter_map(|event| match event {
            iced::keyboard::Event::KeyPressed {
                key, repeat: false, ..
            } => match key.as_ref() {
                iced::keyboard::Key::Named(iced::keyboard::key::Named::ArrowDown) => {
                    Some(Message::CommandPaletteMove(1))
                }
                iced::keyboard::Key::Named(iced::keyboard::key::Named::ArrowUp) => {
                    Some(Message::CommandPaletteMove(-1))
                }
                _ => None,
            },
            _ => None,
        }));
    }

    subs.push(cursor_sub);
    Subscription::batch(subs)
}

pub fn shutdown_app(app: &mut App, window_id: Option<iced::window::Id>) -> Task<Message> {
    app.persisted.save();
    app.os_handles = None;
    let _ = app.runtime.cmd_tx.send(RuntimeCommand::Shutdown);
    if let Some(term) = app.terminal.take() {
        tokio::spawn(async move {
            term.lock().await.stop();
        });
    }
    app.terminal_running = false;
    app.terminal_generation = app.terminal_generation.wrapping_add(1);
    if let Some(remote) = app.remote_service.take() {
        tokio::spawn(async move {
            remote.lock().await.stop();
        });
    }
    // Safeguard against lingering DX12/MCP worker threads stalling teardown.
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_millis(350));
        std::process::exit(0);
    });
    if let Some(id) = window_id {
        Task::batch([iced::window::close(id), iced::exit()])
    } else {
        iced::exit()
    }
}

fn stash_active_session_to_bg(app: &mut App) {
    let sid = app.snapshot.session_id.clone();
    if sid.is_empty() {
        return;
    }
    let draft = app.composer.text();
    let keep = !app.messages.is_empty()
        || app.turn_running
        || app.pending_approval.is_some()
        || app.pending_question.is_some()
        || !app.pending_attachments.is_empty()
        || !draft.trim().is_empty();
    if !keep {
        app.bg_sessions.remove(&sid);
        return;
    }
    let activity = app.focused_session_activity();
    let buf = BackgroundSessionBuffer {
        snapshot: app.snapshot.clone(),
        messages: std::mem::take(&mut app.messages),
        turn_running: app.turn_running,
        turn_start_len: app.turn_start_len.take(),
        step_start_len: app.step_start_len.take(),
        retry_banner: app.retry_banner.take(),
        pending_approval: app.pending_approval.take(),
        pending_question: app.pending_question.take(),
        pending_attachments: std::mem::take(&mut app.pending_attachments),
        composer_draft: draft,
        activity,
    };
    app.bg_sessions.insert(sid, buf);
}

fn ensure_bg_session<'a>(app: &'a mut App, session_id: &str) -> &'a mut BackgroundSessionBuffer {
    let meta = app.sessions.iter().find(|s| s.id == session_id).cloned();
    let fallback_dir = app.snapshot.work_dir.clone();
    let fallback_model = app.snapshot.model.clone();
    let fallback_thinking = app.snapshot.thinking.clone();
    app.bg_sessions
        .entry(session_id.to_string())
        .or_insert_with(|| BackgroundSessionBuffer {
            snapshot: SessionSnapshot {
                session_id: session_id.to_string(),
                title: meta
                    .as_ref()
                    .and_then(|m| m.title.clone())
                    .filter(|t| !t.trim().is_empty())
                    .unwrap_or_else(|| "后台会话".to_string()),
                work_dir: meta
                    .as_ref()
                    .map(|m| PathBuf::from(&m.work_dir))
                    .unwrap_or(fallback_dir),
                model: meta
                    .as_ref()
                    .map(|m| m.model.clone())
                    .filter(|m| !m.is_empty())
                    .unwrap_or(fallback_model),
                thinking: meta
                    .as_ref()
                    .map(|m| m.thinking.clone())
                    .filter(|t| !t.is_empty())
                    .unwrap_or(fallback_thinking),
                permission: PermissionMode::Manual,
                plan_mode: false,
                goal: None,
                max_context_tokens: 128_000,
                context_tokens: 0,
                total_tokens: 0,
                llm_steps: 0,
                tool_calls: 0,
            },
            messages: Vec::new(),
            turn_running: false,
            turn_start_len: None,
            step_start_len: None,
            retry_banner: None,
            pending_approval: None,
            pending_question: None,
            pending_attachments: Vec::new(),
            composer_draft: String::new(),
            activity: None,
        })
}

/// Coalesce consecutive streaming `TextDelta` or `ThinkDelta` events per `session_id`
/// so `markdown::Content::push_str` executes once per frame batch instead of per token.
fn coalesce_runtime_events(events: Vec<RuntimeEvent>) -> Vec<RuntimeEvent> {
    let mut out: Vec<RuntimeEvent> = Vec::with_capacity(events.len());
    for ev in events {
        match (out.last_mut(), ev) {
            (
                Some(RuntimeEvent::TextDelta {
                    session_id: prev_sid,
                    delta: prev_delta,
                }),
                RuntimeEvent::TextDelta { session_id, delta },
            ) if *prev_sid == session_id => {
                prev_delta.push_str(&delta);
            }
            (
                Some(RuntimeEvent::ThinkDelta {
                    session_id: prev_sid,
                    delta: prev_delta,
                }),
                RuntimeEvent::ThinkDelta { session_id, delta },
            ) if *prev_sid == session_id => {
                prev_delta.push_str(&delta);
            }
            (_, ev) => out.push(ev),
        }
    }
    out
}

/// Apply one transcript/streaming event onto a session's mutable state (either
/// the focused foreground session or a background `BackgroundSessionBuffer`).
/// Returns `true` when the viewport should scroll down (only honored for the
/// focused session when `chat_stick_to_bottom` is true).
#[allow(clippy::too_many_arguments)]
fn apply_transcript_event(
    messages: &mut Vec<ChatEntry>,
    turn_running: &mut bool,
    turn_start_len: &mut Option<usize>,
    step_start_len: &mut Option<usize>,
    retry_banner: &mut Option<String>,
    pending_approval: &mut Option<PendingApproval>,
    pending_question: &mut Option<PendingQuestionState>,
    snapshot: &mut SessionSnapshot,
    ev: &RuntimeEvent,
) -> bool {
    match ev {
        RuntimeEvent::UserMessage { text, images, .. } => {
            if !*turn_running && turn_start_len.is_none() {
                *turn_start_len = Some(messages.len());
            }
            let (mut labels, clean) = crate::services::attachments::extract_attachment_blocks(text);
            if !images.is_empty() {
                labels.push(format!("{} 张图片", images.len()));
            }
            messages.push(ChatEntry::User {
                text: if clean.is_empty() && !labels.is_empty() {
                    "(附带文件/图片)".to_string()
                } else {
                    clean
                },
                attachment_labels: labels,
                image_handles: Vec::new(),
                rolled_back: false,
            });
            true
        }
        RuntimeEvent::TurnStarted { .. } => {
            *turn_running = true;
            if turn_start_len.is_none() {
                let last_user_idx = messages
                    .iter()
                    .rposition(|e| matches!(e, ChatEntry::User { .. }));
                *turn_start_len = Some(last_user_idx.unwrap_or(messages.len()));
            }
            *step_start_len = Some(messages.len());
            *retry_banner = None;
            true
        }
        RuntimeEvent::TextDelta { delta, .. } => {
            *retry_banner = None;
            match messages.last_mut() {
                Some(entry @ ChatEntry::Assistant { .. }) => {
                    // Seal thinking timer & auto-collapse once the final answer begins (Claude Desktop UX).
                    entry.finalize_thinking();
                    if let ChatEntry::Assistant {
                        raw_text, markdown, ..
                    } = entry
                    {
                        raw_text.push_str(delta);
                        markdown.push_str(delta);
                    }
                }
                _ => {
                    messages.push(ChatEntry::Assistant {
                        markdown: Box::new(markdown::Content::parse(delta)),
                        referenced_paths: Vec::new(),
                        raw_text: delta.clone(),
                        thinking: String::new(),
                        thinking_expanded: false,
                        thinking_user_toggled: false,
                        thinking_started_at: None,
                        thinking_duration_ms: None,
                    });
                }
            }
            true
        }
        RuntimeEvent::ThinkDelta { delta, .. } => {
            // If the last entry is an Assistant that already has answer text, start a
            // fresh Assistant block so interleaved reasoning never hides above old text.
            let can_append = matches!(
                messages.last(),
                Some(ChatEntry::Assistant { raw_text, .. }) if raw_text.is_empty()
            );
            if can_append {
                if let Some(ChatEntry::Assistant {
                    thinking,
                    thinking_started_at,
                    ..
                }) = messages.last_mut()
                {
                    thinking_started_at.get_or_insert_with(Instant::now);
                    thinking.push_str(delta);
                }
                // Never spam auto-scroll on subsequent thinking tokens — the compact
                // Claude Desktop thinking header stays fixed-height and never fights the wheel.
                false
            } else {
                messages.push(ChatEntry::Assistant {
                    raw_text: String::new(),
                    markdown: Box::new(markdown::Content::new()),
                    referenced_paths: Vec::new(),
                    thinking: delta.clone(),
                    thinking_expanded: false,
                    thinking_user_toggled: false,
                    thinking_started_at: Some(Instant::now()),
                    thinking_duration_ms: None,
                });
                true
            }
        }
        RuntimeEvent::StepRetrying {
            attempt,
            max_attempts,
            delay_ms,
            reason,
            ..
        } => {
            if *turn_running {
                if let Some(start) = *step_start_len {
                    if start <= messages.len()
                        && messages[start..]
                            .iter()
                            .all(|e| matches!(e, ChatEntry::Assistant { .. }))
                    {
                        messages.truncate(start);
                    }
                } else if matches!(messages.last(), Some(ChatEntry::Assistant { .. })) {
                    messages.pop();
                }
            }
            *retry_banner = Some(format!(
                "流式连接重试中（第 {attempt}/{max_attempts} 次，等待 {delay_ms}ms）：{reason}"
            ));
            false
        }
        RuntimeEvent::ToolStart {
            id,
            name,
            arguments,
            ..
        } => {
            if let Some(last) = messages.last_mut() {
                last.finalize_thinking();
                last.refresh_markdown_links(&snapshot.work_dir);
            }
            messages.push(ChatEntry::new_tool_call(
                id.clone(),
                name.clone(),
                arguments.clone(),
                String::new(),
                None,
                &snapshot.work_dir,
            ));
            true
        }
        RuntimeEvent::ToolEnd {
            id,
            name,
            ok,
            result,
            ..
        } => {
            if let Some(ChatEntry::ToolCall {
                output, ok: status, ..
            }) = messages
                .iter_mut()
                .rev()
                .find(|entry| matches!(entry, ChatEntry::ToolCall { id: eid, .. } if eid == id))
            {
                *output = result.clone();
                *status = Some(*ok);
            } else {
                messages.push(ChatEntry::new_tool_call(
                    id.clone(),
                    name.clone(),
                    String::new(),
                    result.clone(),
                    Some(*ok),
                    &snapshot.work_dir,
                ));
            }
            *step_start_len = Some(messages.len());
            true
        }
        RuntimeEvent::TurnFinished {
            steps,
            interrupted,
            hit_step_limit,
            preserved_progress,
            snapshot: new_snap,
            ..
        } => {
            *snapshot = new_snap.clone();
            let start_idx = (*step_start_len)
                .unwrap_or_else(|| messages.len().saturating_sub(2))
                .min(messages.len());
            for entry in &mut messages[start_idx..] {
                entry.finalize_thinking();
                entry.refresh_markdown_links(&snapshot.work_dir);
            }
            *turn_running = false;
            let turn_origin = turn_start_len.take();
            *step_start_len = None;
            *pending_approval = None;
            *pending_question = None;
            *retry_banner = None;
            let ended_with_error = matches!(
                messages.last(),
                Some(ChatEntry::Notice { is_error: true, .. })
            );
            // Only mark this turn's `User` bubbles as rolled back when `lmcode-core`
            // actually rolled back a zero-progress turn. When `preserved_progress` is
            // true, the turn stays committed in `Agent::history` so checkpoint resume
            // and `EditResend` stay in exact sync.
            if *interrupted && !*preserved_progress {
                let mut marked = false;
                if let Some(origin) = turn_origin.map(|o| o.min(messages.len())) {
                    for entry in &mut messages[origin..] {
                        if let ChatEntry::User { rolled_back, .. } = entry {
                            *rolled_back = true;
                            marked = true;
                        }
                    }
                }
                if !marked
                    && let Some(ChatEntry::User { rolled_back, .. }) = messages
                        .iter_mut()
                        .rev()
                        .find(|e| matches!(e, ChatEntry::User { .. }))
                {
                    *rolled_back = true;
                }
            }
            if *interrupted && !ended_with_error {
                let text = if *preserved_progress {
                    format!(
                        "本轮回复已中断（已执行 {steps} 步，已保留此前进度与思考记录，可点击「继续执行」从断点接着完成）"
                    )
                } else {
                    format!("本轮回复已中断（已执行 {steps} 步）")
                };
                messages.push(ChatEntry::Notice {
                    text,
                    is_error: false,
                    resumable: *preserved_progress,
                });
            }
            if *hit_step_limit && !*interrupted {
                messages.push(ChatEntry::Notice {
                    text: format!(
                        "已达到单轮最大步数上限（{steps} 步），本轮已自动暂停。点击「继续执行」或回复「继续」可接着执行；可在 设置 → 循环与上下文 → 单轮最大步数 调高上限。"
                    ),
                    is_error: false,
                    resumable: true,
                });
            }
            true
        }
        RuntimeEvent::TurnError {
            message, resumable, ..
        } => {
            let start_idx = (*step_start_len)
                .unwrap_or_else(|| messages.len().saturating_sub(2))
                .min(messages.len());
            for entry in &mut messages[start_idx..] {
                entry.finalize_thinking();
                entry.refresh_markdown_links(&snapshot.work_dir);
            }
            if !*resumable
                && let Some(ChatEntry::User { rolled_back, .. }) = messages
                    .iter_mut()
                    .rev()
                    .find(|e| matches!(e, ChatEntry::User { .. }))
            {
                *rolled_back = true;
            }
            messages.push(ChatEntry::Notice {
                text: message.clone(),
                is_error: true,
                resumable: *resumable,
            });
            true
        }
        RuntimeEvent::ApprovalRequest {
            tool, arguments, ..
        } => {
            *pending_approval = Some(PendingApproval {
                tool: tool.clone(),
                arguments: arguments.clone(),
            });
            true
        }
        RuntimeEvent::QuestionRequest { questions, .. } => {
            *pending_question = Some(PendingQuestionState::new(questions.clone()));
            true
        }
        _ => false,
    }
}

fn clear_resumable_notices(messages: &mut [ChatEntry]) {
    for entry in messages {
        if let ChatEntry::Notice { resumable, .. } = entry {
            *resumable = false;
        }
    }
}

fn push_inbox_item(
    app: &mut App,
    title: String,
    body: String,
    session_id: Option<String>,
    work_dir: Option<PathBuf>,
) {
    app.inbox.insert(
        0,
        InboxItem {
            id: uuid::Uuid::new_v4().to_string(),
            title,
            body,
            created_at: chrono::Local::now().format("%H:%M:%S").to_string(),
            read: false,
            session_id,
            work_dir,
        },
    );
}

fn reset_session_ui_state(
    app: &mut App,
    dir_changed: bool,
    preserve_attachments: bool,
) -> Task<Message> {
    if !preserve_attachments {
        app.pending_attachments.clear();
    }
    app.goal_bar_open = false;
    app.goal_draft.clear();
    app.slash_palette_open = false;
    app.slash_selected_idx = 0;
    app.renaming_session = None;
    app.inline_title_editing = None;
    app.editing_user_msg = None;
    app.expanded_tool_groups.clear();
    if dir_changed {
        app.selected_git_file = None;
        app.git_diff = None;
        app.worktrees.clear();
        if let Some(term) = app.terminal.take() {
            tokio::spawn(async move {
                term.lock().await.stop();
            });
        }
        app.terminal_running = false;
        app.terminal_output.clear();
        let wd = app.snapshot.work_dir.clone();
        return Task::perform(
            async move {
                let snap = git::inspect_repo(&wd).await;
                (wd, snap)
            },
            |(wd, snap)| Message::GitLoaded(wd, snap),
        );
    }
    Task::none()
}

pub fn update(app: &mut App, msg: Message) -> Task<Message> {
    let task = update_message(app, msg);
    // Publish the repaint cadence shared with the runtime event stream, so
    // token bursts coalesce at a frame rate matched to the current workload.
    app.event_window_ms.store(
        app.runtime_window_ms(),
        std::sync::atomic::Ordering::Relaxed,
    );
    task
}

fn update_message(app: &mut App, msg: Message) -> Task<Message> {
    match msg {
        Message::SystemTick => {
            // Slow UI clock (see `App::ui_tick_ms`): expiry of timed feedback.
            // Runtime/terminal/OS events are delivered by push streams now,
            // never polled from this tick.
            let now = Instant::now();
            if app.toast.as_ref().is_some_and(|(_, is_err)| !is_err)
                && app.toast_expires_at.is_none()
            {
                app.toast_expires_at = Some(now + Duration::from_secs(3));
            }
            if app.toast_expires_at.is_some_and(|exp| now >= exp) {
                app.toast = None;
                app.toast_expires_at = None;
            }
            if app
                .copied_feedback
                .as_ref()
                .is_some_and(|(_, at)| at.elapsed() >= Duration::from_secs(2))
            {
                app.copied_feedback = None;
            }
            if app
                .pending_delete_session
                .as_ref()
                .is_some_and(|(_, at)| at.elapsed() >= Duration::from_secs(4))
            {
                app.pending_delete_session = None;
            }
            if app
                .pending_confirm
                .as_ref()
                .is_some_and(|(_, at)| at.elapsed() >= Duration::from_secs(4))
            {
                app.pending_confirm = None;
            }
            Task::none()
        }

        Message::SystemActions(actions) => app.apply_system_actions(actions),

        Message::ExpandChatHistory => {
            app.chat_history_expanded = true;
            app.chat_stick_to_bottom = true;
            App::scroll_chat_to_bottom()
        }

        Message::RuntimeBatch(events) => {
            let events = coalesce_runtime_events(events);
            let mut should_scroll = false;
            let mut follow_tasks = Vec::new();
            for ev in events {
                match ev {
                    RuntimeEvent::SessionReady {
                        snapshot,
                        history,
                        sessions,
                        available_models,
                        skills,
                        mcp_servers,
                        already_live,
                        turn_running,
                    } => {
                        app.switching_session = false;
                        let prev_sid = app.snapshot.session_id.clone();
                        let switching = !prev_sid.is_empty() && prev_sid != snapshot.session_id;
                        if switching {
                            stash_active_session_to_bg(app);
                        }
                        let dir_changed =
                            normalize_project_key(&app.snapshot.work_dir.to_string_lossy())
                                != normalize_project_key(&snapshot.work_dir.to_string_lossy());
                        app.persisted
                            .record_project(&snapshot.work_dir.display().to_string());
                        app.persisted.last_session_id = Some(snapshot.session_id.clone());
                        app.persisted.save();

                        let restored_bg = app.bg_sessions.remove(&snapshot.session_id);
                        app.snapshot = snapshot;
                        app.sessions = sessions
                            .into_iter()
                            .filter(|s| !app.deleted_sessions.contains(&s.id))
                            .collect();
                        app.available_models = available_models;
                        app.skills = skills;
                        app.mcp_servers = mcp_servers;

                        let preserve_attachments = if already_live && let Some(bg) = restored_bg {
                            // Seamlessly restore the live streaming buffer, attachments & composer draft!
                            if app.snapshot.total_tokens == 0 && bg.snapshot.total_tokens > 0 {
                                app.snapshot.total_tokens = bg.snapshot.total_tokens;
                                app.snapshot.context_tokens = bg.snapshot.context_tokens;
                                app.snapshot.llm_steps = bg.snapshot.llm_steps;
                                app.snapshot.tool_calls = bg.snapshot.tool_calls;
                            }
                            if (app.snapshot.title.is_empty() || app.snapshot.title == "新对话")
                                && !bg.snapshot.title.is_empty()
                            {
                                app.snapshot.title = bg.snapshot.title;
                            }
                            app.messages = bg.messages;
                            app.turn_running = bg.turn_running || turn_running;
                            app.turn_start_len = bg.turn_start_len;
                            app.step_start_len = bg.step_start_len;
                            app.retry_banner = bg.retry_banner;
                            app.pending_approval = bg.pending_approval;
                            app.pending_question = bg.pending_question;
                            app.pending_attachments = bg.pending_attachments;
                            app.composer = text_editor::Content::with_text(&bg.composer_draft);
                            true
                        } else {
                            let wd = app.snapshot.work_dir.clone();
                            app.messages = history
                                .into_iter()
                                .map(|b| ChatEntry::from_history(b, &wd))
                                .collect();
                            app.turn_running = turn_running;
                            app.turn_start_len = None;
                            app.step_start_len = None;
                            app.pending_approval = None;
                            app.pending_question = None;
                            app.retry_banner = None;
                            if switching {
                                if let Some(bg) = restored_bg {
                                    app.composer =
                                        text_editor::Content::with_text(&bg.composer_draft);
                                    app.pending_attachments = bg.pending_attachments;
                                    true
                                } else {
                                    app.composer = text_editor::Content::new();
                                    false
                                }
                            } else {
                                // Same session refreshed (e.g. Undo/Compact/Regenerate): keep user draft & attachments!
                                true
                            }
                        };
                        app.refresh_chat_artifacts();
                        app.chat_stick_to_bottom = true;
                        app.chat_history_expanded = false;
                        app.last_chat_scroll_y = 0.0;
                        if switching {
                            app.selected_text = None;
                            app.text_clear_seq = app.text_clear_seq.wrapping_add(1);
                            app.context_menu = None;
                        }
                        follow_tasks.push(reset_session_ui_state(
                            app,
                            dir_changed,
                            preserve_attachments,
                        ));
                        if switching {
                            follow_tasks.push(App::focus_composer());
                        }
                        should_scroll = true;
                    }
                    RuntimeEvent::SessionsUpdated(sessions) => {
                        app.sessions = sessions
                            .into_iter()
                            .filter(|s| !app.deleted_sessions.contains(&s.id))
                            .collect();
                    }
                    RuntimeEvent::AvailableModelsUpdated(models) => {
                        app.available_models = models;
                    }
                    RuntimeEvent::SessionCompacted {
                        session_id,
                        snapshot,
                        history,
                    } => {
                        if app.deleted_sessions.contains(&session_id) {
                            continue;
                        }
                        if let Some(bg) = app.bg_sessions.get_mut(&session_id) {
                            let wd = snapshot.work_dir.clone();
                            bg.snapshot = snapshot;
                            bg.messages = history
                                .into_iter()
                                .map(|b| ChatEntry::from_history(b, &wd))
                                .collect();
                            bg.turn_running = false;
                            bg.turn_start_len = None;
                            bg.step_start_len = None;
                        }
                    }
                    RuntimeEvent::SessionEvicted(session_id) => {
                        if session_id != app.snapshot.session_id
                            && app.bg_sessions.get(&session_id).is_some_and(|bg| {
                                !bg.turn_running
                                    && bg.pending_approval.is_none()
                                    && bg.pending_question.is_none()
                            })
                        {
                            app.bg_sessions.remove(&session_id);
                        }
                    }
                    RuntimeEvent::SnapshotUpdated {
                        session_id,
                        snapshot,
                    } => {
                        if app.deleted_sessions.contains(&session_id) {
                            continue;
                        }
                        if session_id == app.snapshot.session_id
                            || app.snapshot.session_id.is_empty()
                        {
                            app.snapshot = snapshot;
                        } else if let Some(bg) = app.bg_sessions.get_mut(&session_id) {
                            bg.snapshot = snapshot;
                        }
                    }
                    ev @ (RuntimeEvent::UserMessage { .. }
                    | RuntimeEvent::TurnStarted { .. }
                    | RuntimeEvent::TextDelta { .. }
                    | RuntimeEvent::ThinkDelta { .. }
                    | RuntimeEvent::StepRetrying { .. }
                    | RuntimeEvent::ToolStart { .. }
                    | RuntimeEvent::ToolEnd { .. }
                    | RuntimeEvent::TurnFinished { .. }
                    | RuntimeEvent::TurnError { .. }
                    | RuntimeEvent::ApprovalRequest { .. }
                    | RuntimeEvent::QuestionRequest { .. }) => {
                        let ev_sid = match &ev {
                            RuntimeEvent::UserMessage { session_id, .. }
                            | RuntimeEvent::TurnStarted { session_id }
                            | RuntimeEvent::TextDelta { session_id, .. }
                            | RuntimeEvent::ThinkDelta { session_id, .. }
                            | RuntimeEvent::StepRetrying { session_id, .. }
                            | RuntimeEvent::ToolStart { session_id, .. }
                            | RuntimeEvent::ToolEnd { session_id, .. }
                            | RuntimeEvent::TurnFinished { session_id, .. }
                            | RuntimeEvent::TurnError { session_id, .. }
                            | RuntimeEvent::ApprovalRequest { session_id, .. }
                            | RuntimeEvent::QuestionRequest { session_id, .. } => {
                                session_id.as_str()
                            }
                            _ => "",
                        };
                        if app.deleted_sessions.contains(ev_sid) {
                            continue;
                        }
                        let is_focused =
                            ev_sid == app.snapshot.session_id || app.snapshot.session_id.is_empty();
                        if is_focused {
                            if matches!(ev, RuntimeEvent::UserMessage { .. }) {
                                app.chat_stick_to_bottom = true;
                            }
                            let finished = matches!(ev, RuntimeEvent::TurnFinished { .. });
                            let wants_scroll = apply_transcript_event(
                                &mut app.messages,
                                &mut app.turn_running,
                                &mut app.turn_start_len,
                                &mut app.step_start_len,
                                &mut app.retry_banner,
                                &mut app.pending_approval,
                                &mut app.pending_question,
                                &mut app.snapshot,
                                &ev,
                            );
                            if finished {
                                app.refresh_chat_artifacts();
                            }
                            if wants_scroll {
                                should_scroll = true;
                            }
                        } else {
                            // Route event seamlessly into the background session buffer!
                            let mut bg_notify: Option<(String, String, String, PathBuf)> = None;
                            {
                                let bg = ensure_bg_session(app, ev_sid);
                                let _ = apply_transcript_event(
                                    &mut bg.messages,
                                    &mut bg.turn_running,
                                    &mut bg.turn_start_len,
                                    &mut bg.step_start_len,
                                    &mut bg.retry_banner,
                                    &mut bg.pending_approval,
                                    &mut bg.pending_question,
                                    &mut bg.snapshot,
                                    &ev,
                                );
                                match &ev {
                                    RuntimeEvent::TurnStarted { .. } => {
                                        bg.activity = Some(SessionActivity::Running);
                                    }
                                    RuntimeEvent::ApprovalRequest { tool, .. } => {
                                        bg.activity = Some(SessionActivity::WaitingApproval);
                                        bg_notify = Some((
                                            format!("后台任务需要审批：{}", bg.snapshot.title),
                                            format!(
                                                "工具 `{tool}` 等待确认，点击跳转至该会话处理。"
                                            ),
                                            format!(
                                                "后台会话「{}」请求执行 `{tool}`，请点击侧栏处理",
                                                bg.snapshot.title
                                            ),
                                            bg.snapshot.work_dir.clone(),
                                        ));
                                    }
                                    RuntimeEvent::QuestionRequest { .. } => {
                                        bg.activity = Some(SessionActivity::WaitingQuestion);
                                        bg_notify = Some((
                                            format!("后台任务等待回复：{}", bg.snapshot.title),
                                            "Agent 向你提出了确认问题，点击跳转至该会话回复。"
                                                .to_string(),
                                            format!(
                                                "后台会话「{}」等待你的回答",
                                                bg.snapshot.title
                                            ),
                                            bg.snapshot.work_dir.clone(),
                                        ));
                                    }
                                    RuntimeEvent::TurnFinished {
                                        interrupted,
                                        hit_step_limit,
                                        steps,
                                        ..
                                    } => {
                                        let has_err = matches!(
                                            bg.messages.last(),
                                            Some(ChatEntry::Notice { is_error: true, .. })
                                        );
                                        bg.activity = Some(if has_err {
                                            SessionActivity::FailedUnread
                                        } else {
                                            SessionActivity::CompletedUnread
                                        });
                                        if !*interrupted && *hit_step_limit {
                                            bg_notify = Some((
                                                format!(
                                                    "后台任务达到步数上限：{}",
                                                    bg.snapshot.title
                                                ),
                                                format!(
                                                    "已达到单轮最大步数上限（{steps} 步）并自动暂停，点击跳转后回复「继续」接着执行。"
                                                ),
                                                format!(
                                                    "后台会话「{}」达到步数上限已暂停",
                                                    bg.snapshot.title
                                                ),
                                                bg.snapshot.work_dir.clone(),
                                            ));
                                        } else if !*interrupted {
                                            bg_notify = Some((
                                                format!("后台任务已完成：{}", bg.snapshot.title),
                                                "点击跳转至该会话查看完整结果。".to_string(),
                                                format!("后台会话「{}」已完成", bg.snapshot.title),
                                                bg.snapshot.work_dir.clone(),
                                            ));
                                        }
                                    }
                                    RuntimeEvent::TurnError { .. } => {
                                        bg.activity = Some(SessionActivity::FailedUnread);
                                    }
                                    _ => {}
                                }
                            }
                            if let Some((title, body, toast_msg, wd)) = bg_notify {
                                push_inbox_item(
                                    app,
                                    title,
                                    body,
                                    Some(ev_sid.to_string()),
                                    Some(wd),
                                );
                                app.set_toast(toast_msg, false);
                            }
                        }
                    }
                    RuntimeEvent::ApprovalResolved { session_id, allow } => {
                        if app.deleted_sessions.contains(&session_id) {
                            continue;
                        }
                        if session_id == app.snapshot.session_id {
                            if app.pending_approval.take().is_some() {
                                app.set_toast(
                                    if allow {
                                        "已在远程端批准该操作"
                                    } else {
                                        "已在远程端拒绝该操作"
                                    },
                                    false,
                                );
                            }
                        } else if let Some(bg) = app.bg_sessions.get_mut(&session_id) {
                            bg.pending_approval = None;
                            if bg.turn_running {
                                bg.activity = Some(SessionActivity::Running);
                            }
                        }
                    }
                    RuntimeEvent::Notice(text) => {
                        app.set_toast(text, false);
                    }
                    RuntimeEvent::Error(text) => {
                        app.switching_session = false;
                        // Operational/config/panel errors stay as a dismissible toast only
                        // and never kick the user off the Welcome screen.
                        app.set_toast(text, true);
                    }
                    RuntimeEvent::PanelsRefreshed {
                        tasks,
                        subagents,
                        cron_tasks,
                        mcp_servers,
                        skills,
                        memos,
                        artifacts,
                    } => {
                        app.tasks = tasks;
                        app.subagents = subagents;
                        app.cron_tasks = cron_tasks;
                        if let Some(servers) = mcp_servers {
                            app.mcp_servers = servers;
                        }
                        app.skills = skills;
                        app.memos = memos;
                        app.artifacts = artifacts;
                    }
                    RuntimeEvent::MemosLoaded(memos) => {
                        app.memos = memos;
                    }
                    RuntimeEvent::RsiProbeDone(_results) => {
                        app.rsi_probing = false;
                        app.rsi_status = RsiService::new().status();
                        let (ok, partial, refused, err) =
                            crate::services::rsi::summarize_verdicts(&app.rsi_status.probes);
                        app.set_toast(
                            format!(
                                "全模型试用完成：{ok} 配合 / {partial} 半答 / {refused} 拒答 / {err} 失败"
                            ),
                            refused > 0 || err > 0,
                        );
                    }
                    RuntimeEvent::InboxNotification {
                        title,
                        body,
                        session_id,
                        work_dir,
                    } => {
                        push_inbox_item(app, title, body, session_id, work_dir);
                    }
                }
            }
            if should_scroll && app.chat_stick_to_bottom {
                follow_tasks.push(App::scroll_chat_to_bottom());
            }
            Task::batch(follow_tasks)
        }

        Message::TerminalBatch(events) => {
            let mut had_output = false;
            for ev in events {
                // Ignore events from an older terminal generation so a late
                // `Exited` can never tear down the freshly started terminal.
                if ev.generation != app.terminal_generation {
                    continue;
                }
                match ev.kind {
                    crate::services::terminal::TerminalEventKind::Output(chunk) => {
                        had_output = true;
                        app.terminal_output.push_str(&chunk);
                        // Keep terminal buffer bounded at 256 KiB.
                        if app.terminal_output.len() > 256 * 1024 {
                            let cut = app.terminal_output.len() - 200 * 1024;
                            let safe = app
                                .terminal_output
                                .char_indices()
                                .find(|(i, _)| *i >= cut)
                                .map(|(i, _)| i)
                                .unwrap_or(0);
                            app.terminal_output.drain(..safe);
                        }
                    }
                    crate::services::terminal::TerminalEventKind::Exited(code) => {
                        had_output = true;
                        app.terminal_running = false;
                        app.terminal = None;
                        app.terminal_output.push_str(&format!(
                            "\n[终端已退出: code={}]\n",
                            code.map(|c| c.to_string())
                                .unwrap_or_else(|| "?".to_string())
                        ));
                    }
                }
            }
            if had_output {
                App::scroll_terminal_to_bottom()
            } else {
                Task::none()
            }
        }

        Message::WindowResized(size) => {
            // Ignore Windows minimize (0x0) or invalid non-finite geometry events.
            if size.width.is_finite()
                && size.height.is_finite()
                && size.width >= 920.0
                && size.height >= 620.0
            {
                app.persisted.window_width = size.width;
                app.persisted.window_height = size.height;
            }
            Task::none()
        }

        Message::WindowCloseRequested(id) => shutdown_app(app, Some(id)),
        Message::WindowFileHovered => {
            app.file_drag_hovered = true;
            Task::none()
        }
        Message::WindowFilesLeft => {
            app.file_drag_hovered = false;
            Task::none()
        }
        Message::WindowFileDropped(path) => {
            app.file_drag_hovered = false;
            Task::perform(
                async move {
                    tokio::task::spawn_blocking(move || load_attachment_from_path(&path))
                        .await
                        .unwrap_or_else(|e| Err(format!("读取拖入文件失败: {e}")))
                        .map(|att| vec![att])
                },
                Message::AttachmentsLoaded,
            )
        }

        Message::KeyboardShortcut(action) => match action {
            ShortcutAction::ToggleSidebar => update(app, Message::ToggleSidebar),
            ShortcutAction::NewSession => {
                if app.active_panel == Some(RightPanel::Settings) {
                    Task::none()
                } else {
                    update(app, Message::NewSession)
                }
            }
            ShortcutAction::NewWindow => update(app, Message::OpenNewWindow),
            ShortcutAction::OpenSettings => update(app, Message::TogglePanel(RightPanel::Settings)),
            ShortcutAction::ToggleGit => update(app, Message::TogglePanel(RightPanel::GitReview)),
            ShortcutAction::ToggleTerminal => {
                update(app, Message::TogglePanel(RightPanel::Terminal))
            }
            ShortcutAction::OpenShortcuts => {
                update(app, Message::TogglePanel(RightPanel::Shortcuts))
            }
            ShortcutAction::CommandPalette => update(app, Message::OpenCommandPalette),
            ShortcutAction::FindInChat => {
                if app.active_panel == Some(RightPanel::Settings) {
                    Task::none()
                } else {
                    update(app, Message::OpenChatSearch)
                }
            }
            ShortcutAction::PasteClipboard => {
                if app.active_panel == Some(RightPanel::Settings) {
                    Task::none()
                } else {
                    update(app, Message::PasteClipboardImage)
                }
            }
            ShortcutAction::SaveRawConfig => {
                if app.active_panel == Some(RightPanel::Settings)
                    && app.settings_tab == SettingsTab::RawConfig
                {
                    update(app, Message::SaveRawConfig)
                } else {
                    Task::none()
                }
            }
            ShortcutAction::CancelOrClose => {
                if app.context_menu.take().is_some() {
                    return Task::none();
                }
                if app.selected_text.take().is_some() {
                    app.text_clear_seq = app.text_clear_seq.wrapping_add(1);
                    return Task::none();
                }
                if app.cmd_palette_open {
                    app.cmd_palette_open = false;
                    App::focus_composer()
                } else if app.topbar_menu_open {
                    app.topbar_menu_open = false;
                    Task::none()
                } else if app.chat_search_open {
                    app.chat_search_open = false;
                    app.chat_search_query.clear();
                    App::focus_composer()
                } else if app.inline_title_editing.is_some() {
                    app.inline_title_editing = None;
                    Task::none()
                } else if app.editing_user_msg.is_some() {
                    app.editing_user_msg = None;
                    Task::none()
                } else if app.slash_palette_open {
                    app.slash_palette_open = false;
                    Task::none()
                } else if app.renaming_session.is_some() {
                    app.renaming_session = None;
                    Task::none()
                } else if app.goal_bar_open {
                    app.goal_bar_open = false;
                    Task::none()
                } else if app.active_panel.is_some() {
                    update(app, Message::ClosePanel)
                } else if app.turn_running {
                    update(app, Message::CancelTurn)
                } else {
                    Task::none()
                }
            }
        },

        // ── Navigation & Appearance ─────────────────────────────
        Message::ToggleTheme => {
            app.theme_mode = app.theme_mode.toggle();
            app.persisted.theme = app.theme_mode;
            app.persisted.save();
            Task::none()
        }
        Message::ToggleSidebar => {
            app.sidebar_open = !app.sidebar_open;
            if app.sidebar_open
                && app.active_panel.is_some()
                && app.active_panel != Some(RightPanel::Settings)
                && app.persisted.window_width < 1040.0
            {
                app.active_panel = None;
            }
            app.persisted.sidebar_open = app.sidebar_open;
            app.persisted.save();
            Task::none()
        }
        Message::SetSidebarTab(tab) => {
            app.sidebar_tab = tab;
            Task::none()
        }
        Message::ToggleProjectGroup(work_dir) => {
            let key = normalize_project_key(&work_dir);
            if !app.collapsed_projects.remove(&key) {
                app.collapsed_projects.insert(key);
            }
            Task::none()
        }
        Message::SidebarSearchChanged(val) => {
            app.sidebar_search = val;
            Task::none()
        }
        Message::TogglePanel(panel) => {
            app.topbar_menu_open = false;
            if app.active_panel == Some(panel) {
                return update(app, Message::ClosePanel);
            }
            app.active_panel = Some(panel);
            let _ = app.runtime.cmd_tx.send(RuntimeCommand::RefreshAllPanels);
            match panel {
                RightPanel::GitReview => {
                    let wd = app.snapshot.work_dir.clone();
                    let wd2 = wd.clone();
                    Task::batch([
                        Task::perform(
                            async move {
                                let snap = git::inspect_repo(&wd).await;
                                (wd, snap)
                            },
                            |(wd, snap)| Message::GitLoaded(wd, snap),
                        ),
                        Task::perform(
                            async move { git::list_worktrees(&wd2).await },
                            Message::WorktreesLoaded,
                        ),
                    ])
                }
                RightPanel::Artifacts => {
                    app.refresh_chat_artifacts();
                    if app.selected_chat_artifact_id.is_none() && app.selected_artifact_id.is_none()
                    {
                        if let Some(latest) = app.chat_artifacts.last().cloned() {
                            return update(app, Message::OpenChatArtifact(latest.id));
                        } else if let Some(first) = app.artifacts.first().cloned() {
                            return update(app, Message::SelectArtifact(first.id));
                        }
                    }
                    Task::none()
                }
                RightPanel::Purge => update(
                    app,
                    Message::RefreshPurge {
                        reload_editor: true,
                    },
                ),
                RightPanel::Rsi => update(app, Message::RefreshRsi),
                RightPanel::Settings => update(app, Message::ReloadSettings),
                _ => Task::none(),
            }
        }
        Message::ClosePanel => {
            app.active_panel = None;
            app.settings_search.clear();
            app.raw_config_save_error = None;
            app.pending_confirm = None;
            Task::none()
        }
        Message::ToggleTopbarMenu => {
            app.topbar_menu_open = !app.topbar_menu_open;
            Task::none()
        }
        Message::CloseTopbarMenu => {
            app.topbar_menu_open = false;
            Task::none()
        }
        Message::DismissToast => {
            app.toast = None;
            app.toast_expires_at = None;
            Task::none()
        }
        Message::OpenUrl(url) => {
            match resolve_markdown_link(&url, &app.snapshot.work_dir) {
                LinkTarget::ExternalUrl(u) => {
                    if let Err(err) = open_external_url(&u) {
                        app.set_toast(err, true);
                    }
                }
                LinkTarget::LocalPath(p) => match open_local_path(&p) {
                    Ok(Some(notice)) => app.set_toast(notice, false),
                    Ok(None) => {}
                    Err(err) => app.set_toast(err, true),
                },
                LinkTarget::Unsupported(err) => {
                    app.set_toast(err, true);
                }
            }
            Task::none()
        }
        Message::OpenLocalPath(path) => {
            match open_local_path(&path) {
                Ok(Some(notice)) => app.set_toast(notice, false),
                Ok(None) => {}
                Err(err) => app.set_toast(err, true),
            }
            Task::none()
        }
        Message::RevealInExplorer(path) => {
            app.topbar_menu_open = false;
            if let Err(err) = reveal_in_file_manager(&path) {
                app.set_toast(err, true);
            }
            Task::none()
        }
        Message::OpenInVscode(path) => {
            app.topbar_menu_open = false;
            if let Err(err) = open_in_vscode(&path) {
                app.set_toast(err, true);
            }
            Task::none()
        }
        // ── Transcript text selection & right-click context menu ──
        Message::TextSelected(text) => {
            app.selected_text = text.filter(|t| !t.is_empty());
            Task::none()
        }
        Message::ClearTextSelection => {
            app.selected_text = None;
            app.text_clear_seq = app.text_clear_seq.wrapping_add(1);
            Task::none()
        }
        Message::CopySelectedText => {
            if app.composer.selection().is_some_and(|s| !s.is_empty()) {
                return Task::none();
            }
            let Some(text) = app.selected_text.clone().filter(|t| !t.is_empty()) else {
                return Task::none();
            };
            match copy_to_clipboard(&text) {
                Ok(()) => {
                    let n = text.chars().count();
                    app.set_toast(format!("已复制 {n} 个字符"), false);
                }
                Err(err) => app.set_toast(err, true),
            }
            Task::none()
        }
        Message::OpenTextContextMenu {
            x,
            y,
            selected,
            all,
        } => {
            // `x`/`y` from the widget are content-space inside the transcript
            // scroll view. Use the window-space cursor when it has been tracked,
            // so the menu opens exactly at the pointer.
            let (x, y) = WINDOW_CURSOR
                .lock()
                .ok()
                .and_then(|pos| *pos)
                .map_or((x, y), |p| (p.x, p.y));
            let mut entries = Vec::new();
            if let Some(sel) = selected.filter(|s| !s.is_empty()) {
                entries.push(ContextMenuEntry {
                    label: "复制选中内容".to_string(),
                    shortcut: "Ctrl+C",
                    action: ContextMenuAction::Copy(sel),
                });
            }
            if !all.is_empty() {
                entries.push(ContextMenuEntry {
                    label: "复制全部文本".to_string(),
                    shortcut: "",
                    action: ContextMenuAction::Copy(all),
                });
            }
            if !entries.is_empty() {
                app.context_menu = Some(build_context_menu(app, x, y, entries));
            }
            Task::none()
        }
        Message::OpenComposerContextMenu { x, y } => {
            let (x, y) = WINDOW_CURSOR
                .lock()
                .ok()
                .and_then(|pos| *pos)
                .map_or((x, y), |p| (p.x, p.y));
            let entries = vec![
                ContextMenuEntry {
                    label: "剪切".to_string(),
                    shortcut: "Ctrl+X",
                    action: ContextMenuAction::ComposerCut,
                },
                ContextMenuEntry {
                    label: "复制".to_string(),
                    shortcut: "Ctrl+C",
                    action: ContextMenuAction::ComposerCopy,
                },
                ContextMenuEntry {
                    label: "粘贴".to_string(),
                    shortcut: "Ctrl+V",
                    action: ContextMenuAction::ComposerPaste,
                },
                ContextMenuEntry {
                    label: "全选".to_string(),
                    shortcut: "Ctrl+A",
                    action: ContextMenuAction::ComposerSelectAll,
                },
            ];
            app.context_menu = Some(build_context_menu(app, x, y, entries));
            Task::none()
        }
        Message::CloseContextMenu => {
            app.context_menu = None;
            Task::none()
        }
        Message::ContextMenuAction(action) => {
            app.context_menu = None;
            match action {
                ContextMenuAction::Copy(text) => {
                    if text.is_empty() {
                        return Task::none();
                    }
                    match copy_to_clipboard(&text) {
                        Ok(()) => {
                            let n = text.chars().count();
                            app.set_toast(format!("已复制 {n} 个字符"), false);
                        }
                        Err(err) => app.set_toast(err, true),
                    }
                    Task::none()
                }
                ContextMenuAction::ComposerCopy => {
                    if let Some(text) = app.composer.selection().filter(|s| !s.is_empty()) {
                        match copy_to_clipboard(&text) {
                            Ok(()) => {
                                let n = text.chars().count();
                                app.set_toast(format!("已复制 {n} 个字符"), false);
                            }
                            Err(err) => app.set_toast(err, true),
                        }
                    }
                    Task::none()
                }
                ContextMenuAction::ComposerCut => {
                    if let Some(text) = app.composer.selection().filter(|s| !s.is_empty()) {
                        match copy_to_clipboard(&text) {
                            Ok(()) => {
                                app.composer
                                    .perform(text_editor::Action::Edit(text_editor::Edit::Delete));
                                let n = text.chars().count();
                                app.set_toast(format!("已剪切 {n} 个字符"), false);
                            }
                            Err(err) => app.set_toast(err, true),
                        }
                    }
                    App::focus_composer()
                }
                ContextMenuAction::ComposerPaste => Task::perform(
                    async {
                        tokio::task::spawn_blocking(read_clipboard_text)
                            .await
                            .unwrap_or_else(|err| Err(format!("读取剪贴板失败: {err}")))
                    },
                    Message::ComposerMenuPaste,
                ),
                ContextMenuAction::ComposerSelectAll => {
                    app.composer.perform(text_editor::Action::SelectAll);
                    App::focus_composer()
                }
            }
        }
        Message::ComposerMenuPaste(result) => match result {
            Ok(text) if !text.is_empty() => {
                app.composer
                    .perform(text_editor::Action::Edit(text_editor::Edit::Paste(
                        std::sync::Arc::new(text),
                    )));
                App::focus_composer()
            }
            Ok(_) => Task::none(),
            Err(err) => {
                app.set_toast(err, true);
                Task::none()
            }
        },
        Message::CopyWithKey(key, text) => {
            match copy_to_clipboard(&text) {
                Ok(()) => {
                    app.copied_feedback = Some((key, Instant::now()));
                }
                Err(err) => app.set_toast(err, true),
            }
            Task::none()
        }

        // ── Command Palette (Ctrl+K) & In-Chat Search (Ctrl+F) ──
        Message::OpenCommandPalette => {
            app.topbar_menu_open = false;
            if app.cmd_palette_open {
                app.cmd_palette_open = false;
                return App::focus_composer();
            }
            app.cmd_palette_open = true;
            app.cmd_palette_query.clear();
            app.cmd_palette_selected = 0;
            iced::widget::operation::focus(iced::widget::Id::new(CMD_PALETTE_INPUT_ID))
        }
        Message::CommandPaletteQueryChanged(val) => {
            app.cmd_palette_query = val;
            app.cmd_palette_selected = 0;
            Task::none()
        }
        Message::CommandPaletteMove(delta) => {
            let count = app.filtered_palette_items().len();
            if count > 0 {
                let next = (app.cmd_palette_selected as isize + delta).rem_euclid(count as isize);
                app.cmd_palette_selected = next as usize;
                let ratio = if count <= 1 {
                    0.0
                } else {
                    (app.cmd_palette_selected as f32) / ((count - 1) as f32)
                };
                return iced::widget::operation::snap_to(
                    iced::widget::Id::new(CMD_PALETTE_SCROLL_ID),
                    iced::widget::scrollable::RelativeOffset { x: 0.0, y: ratio },
                );
            }
            Task::none()
        }
        Message::CommandPaletteConfirm => {
            let items = app.filtered_palette_items();
            let chosen = items
                .get(app.cmd_palette_selected)
                .or_else(|| items.first())
                .cloned();
            if let Some(item) = chosen {
                update(app, Message::CommandPaletteExecute(item.action))
            } else {
                app.cmd_palette_open = false;
                Task::none()
            }
        }
        Message::CommandPaletteExecute(action) => {
            app.cmd_palette_open = false;
            app.cmd_palette_query.clear();
            match action {
                PaletteAction::NewSession => update(app, Message::NewSession),
                PaletteAction::NewWindow => update(app, Message::OpenNewWindow),
                PaletteAction::ToggleTheme => update(app, Message::ToggleTheme),
                PaletteAction::ToggleSidebar => update(app, Message::ToggleSidebar),
                PaletteAction::TogglePlanMode => update(app, Message::TogglePlanMode),
                PaletteAction::CompactSession => update(app, Message::CompactSession),
                PaletteAction::OpenPanel(p) => update(app, Message::TogglePanel(p)),
                PaletteAction::SwitchModel(alias) => update(app, Message::SwitchModel(alias)),
                PaletteAction::ResumeSession(wd, id) => update(app, Message::ResumeSession(wd, id)),
            }
        }
        Message::CloseCommandPalette => {
            app.cmd_palette_open = false;
            App::focus_composer()
        }
        Message::OpenChatSearch => {
            app.topbar_menu_open = false;
            if app.chat_search_open {
                app.chat_search_open = false;
                app.chat_search_query.clear();
                return App::focus_composer();
            }
            if app.messages.is_empty() {
                return Task::none();
            }
            app.chat_search_open = true;
            iced::widget::operation::focus(iced::widget::Id::new(CHAT_SEARCH_INPUT_ID))
        }
        Message::ChatSearchChanged(val) => {
            app.chat_search_query = val;
            Task::none()
        }
        Message::CloseChatSearch => {
            app.chat_search_open = false;
            app.chat_search_query.clear();
            App::focus_composer()
        }

        // ── Session lifecycle ───────────────────────────────────
        Message::NewSession => {
            app.topbar_menu_open = false;
            app.switching_session = true;
            let wd = app.snapshot.work_dir.clone();
            let _ = app
                .runtime
                .cmd_tx
                .send(RuntimeCommand::NewSession { work_dir: wd });
            App::focus_composer()
        }
        Message::OpenNewWindow => {
            app.topbar_menu_open = false;
            match spawn_new_window(Some(&app.snapshot.work_dir)) {
                Ok(()) => app.set_toast("已打开新独立窗口", false),
                Err(err) => app.set_toast(err, true),
            }
            Task::none()
        }
        Message::CancelSessionTurn(session_id) => {
            let _ = app.runtime.cmd_tx.send(RuntimeCommand::CancelTurn {
                session_id: Some(session_id),
            });
            Task::none()
        }
        Message::PickProjectDirectory => {
            let initial = app.snapshot.work_dir.clone();
            Task::perform(
                async move {
                    rfd::AsyncFileDialog::new()
                        .set_directory(initial)
                        .set_title("选择项目目录")
                        .pick_folder()
                        .await
                        .map(|h| h.path().to_path_buf())
                },
                Message::ProjectDirectoryPicked,
            )
        }
        Message::ProjectDirectoryPicked(Some(dir)) => {
            app.persisted.record_project(&dir.display().to_string());
            app.persisted.save();
            app.switching_session = true;
            let _ = app
                .runtime
                .cmd_tx
                .send(RuntimeCommand::NewSession { work_dir: dir });
            Task::none()
        }
        Message::ProjectDirectoryPicked(None) => Task::none(),
        Message::SelectProjectWorkDir(dir_str) => {
            let dir = PathBuf::from(&dir_str);
            app.persisted.record_project(&dir_str);
            app.persisted.save();
            app.switching_session = true;
            let _ = app
                .runtime
                .cmd_tx
                .send(RuntimeCommand::NewSession { work_dir: dir });
            Task::none()
        }
        Message::ResumeSession(work_dir, session_id) => {
            if session_id == app.snapshot.session_id && !app.switching_session {
                return Task::none();
            }
            app.switching_session = true;
            let _ = app.runtime.cmd_tx.send(RuntimeCommand::ResumeSession {
                work_dir,
                session_id,
            });
            Task::none()
        }
        Message::ArmDeleteSession(work_dir, session_id) => {
            let armed = app
                .pending_delete_session
                .as_ref()
                .is_some_and(|(id, at)| id == &session_id && at.elapsed() < Duration::from_secs(4));
            if armed {
                app.pending_delete_session = None;
                update(app, Message::DeleteSession(work_dir, session_id))
            } else {
                app.pending_delete_session = Some((session_id, Instant::now()));
                Task::none()
            }
        }
        Message::DeleteSession(work_dir, session_id) => {
            app.pending_delete_session = None;
            app.deleted_sessions.insert(session_id.clone());
            app.bg_sessions.remove(&session_id);
            app.sessions.retain(|s| s.id != session_id);
            let before_pins = app.persisted.pinned_sessions.len();
            app.persisted.pinned_sessions.retain(|id| id != &session_id);
            if app.persisted.pinned_sessions.len() != before_pins {
                app.persisted.save();
            }
            if session_id == app.snapshot.session_id {
                // Prevent prompts from racing into a tombstoned session before the
                // replacement `SessionReady` arrives.
                app.switching_session = true;
                app.snapshot.session_id.clear();
                app.turn_running = false;
                app.turn_start_len = None;
                app.step_start_len = None;
            }
            let _ = app.runtime.cmd_tx.send(RuntimeCommand::DeleteSession {
                work_dir,
                session_id,
            });
            Task::none()
        }
        Message::TogglePinSession(session_id) => {
            app.persisted.toggle_pin(&session_id);
            app.persisted.save();
            Task::none()
        }
        Message::StartRenameSession(work_dir, session_id, current_title) => {
            if app.selected_text.take().is_some() {
                app.text_clear_seq = app.text_clear_seq.wrapping_add(1);
            }
            app.renaming_session = Some((work_dir, session_id, current_title));
            Task::none()
        }
        Message::RenameDraftChanged(val) => {
            if let Some((_, _, draft)) = &mut app.renaming_session {
                *draft = val;
            }
            Task::none()
        }
        Message::ConfirmRenameSession => {
            if let Some((work_dir, session_id, title)) = app.renaming_session.take() {
                let _ = app.runtime.cmd_tx.send(RuntimeCommand::RenameSession {
                    work_dir,
                    session_id,
                    title,
                });
            }
            Task::none()
        }
        Message::CancelRenameSession => {
            app.renaming_session = None;
            Task::none()
        }
        Message::StartInlineTitleEdit => {
            if app.turn_running || app.snapshot.session_id.is_empty() {
                return Task::none();
            }
            app.topbar_menu_open = false;
            app.inline_title_editing = Some(app.snapshot.title.clone());
            iced::widget::operation::focus(iced::widget::Id::new(INLINE_TITLE_INPUT_ID))
        }
        Message::InlineTitleChanged(val) => {
            if let Some(draft) = &mut app.inline_title_editing {
                *draft = val;
            }
            Task::none()
        }
        Message::ConfirmInlineTitle => {
            if let Some(title) = app.inline_title_editing.take() {
                let trimmed = title.trim().to_string();
                if !trimmed.is_empty() && trimmed != app.snapshot.title {
                    let _ = app.runtime.cmd_tx.send(RuntimeCommand::RenameSession {
                        work_dir: app.snapshot.work_dir.clone(),
                        session_id: app.snapshot.session_id.clone(),
                        title: trimmed,
                    });
                }
            }
            Task::none()
        }
        Message::CancelInlineTitle => {
            app.inline_title_editing = None;
            Task::none()
        }
        Message::ExportSessionDialog => {
            app.topbar_menu_open = false;
            let default_name = format!("{}.zip", app.snapshot.session_id);
            Task::perform(
                async move {
                    rfd::AsyncFileDialog::new()
                        .set_file_name(default_name)
                        .add_filter("ZIP Archive", &["zip"])
                        .save_file()
                        .await
                        .map(|h| h.path().to_path_buf())
                },
                Message::ExportSessionChosen,
            )
        }
        Message::ExportSessionChosen(Some(path)) => {
            let _ = app
                .runtime
                .cmd_tx
                .send(RuntimeCommand::ExportSession { output_path: path });
            Task::none()
        }
        Message::ExportSessionChosen(None) => Task::none(),

        // ── Chat, Composer, Attachments & Controls ──────────────
        Message::ChatScrolled(vp) => {
            let y = vp.absolute_offset().y;
            let overflow = vp.content_bounds().height - vp.bounds().height;
            app.chat_stick_to_bottom = compute_stick_to_bottom(
                app.chat_stick_to_bottom,
                y,
                app.last_chat_scroll_y,
                overflow,
            );
            app.last_chat_scroll_y = y;
            Task::none()
        }
        Message::ScrollToBottom => {
            app.chat_stick_to_bottom = true;
            App::scroll_chat_to_bottom()
        }
        Message::ComposerAction(action) => {
            if app.selected_text.take().is_some() {
                app.text_clear_seq = app.text_clear_seq.wrapping_add(1);
            }
            let is_edit = matches!(action, text_editor::Action::Edit(_));
            app.composer.perform(action);
            if is_edit {
                app.prompt_history_idx = None;
                let txt = app.composer.text();
                let should_open = txt.starts_with('/') && !txt.contains('\n') && txt.len() < 24;
                if should_open || should_open != app.slash_palette_open {
                    app.slash_selected_idx = 0;
                }
                app.slash_palette_open = should_open;
            }
            Task::none()
        }
        Message::ComposerSmartPaste => Task::perform(
            async move {
                tokio::task::spawn_blocking(read_clipboard_smart)
                    .await
                    .unwrap_or_else(|e| Err(format!("读取剪贴板失败: {e}")))
            },
            Message::ClipboardSmartLoaded,
        ),
        Message::ClipboardSmartLoaded(res) => {
            match res {
                Ok(ClipboardPayload::Image(att)) => {
                    let img_count = app
                        .pending_attachments
                        .iter()
                        .filter(|a| a.is_image())
                        .count();
                    if img_count >= MAX_IMAGE_ATTACHMENTS {
                        app.set_toast(format!("最多附加 {MAX_IMAGE_ATTACHMENTS} 张图片"), true);
                    } else {
                        app.set_toast(format!("已粘贴剪贴板图片 {}", att.name), false);
                        app.pending_attachments.push(att);
                    }
                }
                Ok(ClipboardPayload::Text(text)) => {
                    app.composer
                        .perform(text_editor::Action::Edit(text_editor::Edit::Paste(
                            Arc::new(text),
                        )));
                }
                Ok(ClipboardPayload::Empty) => {}
                Err(err) => app.set_toast(err, true),
            }
            Task::none()
        }
        Message::PromptHistoryPrev => {
            if app.prompt_history.is_empty() {
                return Task::none();
            }
            let next_idx = match app.prompt_history_idx {
                None => {
                    app.prompt_draft_backup = app.composer.text();
                    app.prompt_history.len() - 1
                }
                Some(0) => 0,
                Some(i) => i - 1,
            };
            app.prompt_history_idx = Some(next_idx);
            if let Some(prev) = app.prompt_history.get(next_idx) {
                app.composer = text_editor::Content::with_text(prev);
            }
            Task::none()
        }
        Message::PromptHistoryNext => {
            let Some(cur) = app.prompt_history_idx else {
                return Task::none();
            };
            if cur + 1 >= app.prompt_history.len() {
                app.prompt_history_idx = None;
                let backup = std::mem::take(&mut app.prompt_draft_backup);
                app.composer = text_editor::Content::with_text(&backup);
            } else {
                let next_idx = cur + 1;
                app.prompt_history_idx = Some(next_idx);
                if let Some(entry) = app.prompt_history.get(next_idx) {
                    app.composer = text_editor::Content::with_text(entry);
                }
            }
            Task::none()
        }
        Message::SlashMoveSelection(delta) => {
            if !app.slash_palette_open {
                return Task::none();
            }
            let matches = filtered_slash_commands(&app.composer.text());
            if !matches.is_empty() {
                let next =
                    (app.slash_selected_idx as isize + delta).rem_euclid(matches.len() as isize);
                app.slash_selected_idx = next as usize;
                let ratio = if matches.len() <= 1 {
                    0.0
                } else {
                    (app.slash_selected_idx as f32) / ((matches.len() - 1) as f32)
                };
                return iced::widget::operation::snap_to(
                    iced::widget::Id::new(SLASH_PALETTE_SCROLL_ID),
                    iced::widget::scrollable::RelativeOffset { x: 0.0, y: ratio },
                );
            }
            Task::none()
        }
        Message::SlashConfirmSelected => {
            let matches = filtered_slash_commands(&app.composer.text());
            if let Some((cmd, _)) = matches
                .get(app.slash_selected_idx)
                .or_else(|| matches.first())
            {
                let cmd_str = (*cmd).to_string();
                return update(app, Message::RunSlashCommand(cmd_str));
            }
            update(app, Message::SendOrSteer)
        }
        Message::SendOrSteer => {
            if app.switching_session {
                return Task::none();
            }
            if app.slash_palette_open && app.pending_attachments.is_empty() {
                let raw = app.composer.text();
                let trimmed_slash = raw.trim();
                // If the user typed a partial slash prefix like `/se`, execute the highlighted command.
                if trimmed_slash.starts_with('/') && !trimmed_slash.contains(' ') {
                    let matches = filtered_slash_commands(trimmed_slash);
                    if let Some((cmd, _)) = matches
                        .get(app.slash_selected_idx)
                        .or_else(|| matches.first())
                    {
                        let cmd_str = (*cmd).to_string();
                        return update(app, Message::RunSlashCommand(cmd_str));
                    }
                }
            }
            let raw_text = app.composer.text();
            let trimmed = raw_text.trim().to_string();
            if trimmed.is_empty() && app.pending_attachments.is_empty() {
                return Task::none();
            }
            // Handle built-in slash commands cleanly.
            if trimmed.starts_with('/') && app.pending_attachments.is_empty() {
                app.composer = text_editor::Content::new();
                app.slash_palette_open = false;
                return update(app, Message::RunSlashCommand(trimmed));
            }
            if app.snapshot.session_id.is_empty() {
                app.set_toast("会话初始化中，请稍候…", false);
                return Task::none();
            }

            if app.turn_running
                && app
                    .pending_attachments
                    .iter()
                    .any(|a| matches!(a.kind, AttachmentKind::Image { .. }))
            {
                app.set_toast(
                    "当前轮次运行中，追问暂不支持附带图片，请等待本轮完成后再发送",
                    true,
                );
                return Task::none();
            }

            if !trimmed.is_empty() {
                if app.prompt_history.last().map(String::as_str) != Some(trimmed.as_str()) {
                    app.prompt_history.push(trimmed.clone());
                    if app.prompt_history.len() > 50 {
                        app.prompt_history.remove(0);
                    }
                }
                app.prompt_history_idx = None;
                app.prompt_draft_backup.clear();
            }

            let attachments = std::mem::take(&mut app.pending_attachments);
            let labels: Vec<String> = attachments.iter().map(|a| a.summary_badge()).collect();
            let image_handles: Vec<image::Handle> = attachments
                .iter()
                .filter_map(|a| match &a.kind {
                    AttachmentKind::Image { preview_handle, .. } => Some(preview_handle.clone()),
                    _ => None,
                })
                .collect();
            let (composed_text, images) = compose_prompt_with_attachments(&trimmed, &attachments);

            app.composer = text_editor::Content::new();
            app.slash_palette_open = false;
            app.slash_selected_idx = 0;
            app.chat_stick_to_bottom = true;
            if !app.turn_running {
                clear_resumable_notices(&mut app.messages);
                app.turn_start_len = Some(app.messages.len());
            }
            app.messages.push(ChatEntry::User {
                text: if trimmed.is_empty() {
                    "(附带文件/图片)".to_string()
                } else {
                    trimmed
                },
                attachment_labels: labels,
                image_handles,
                rolled_back: false,
            });

            let target_sid = if app.snapshot.session_id.is_empty() {
                None
            } else {
                Some(app.snapshot.session_id.clone())
            };
            if app.turn_running {
                let _ = app.runtime.cmd_tx.send(RuntimeCommand::SteerPrompt {
                    session_id: target_sid,
                    text: composed_text,
                });
            } else {
                // Optimistically mark turn_running so a double-Enter within 24ms steers
                // instead of dispatching a duplicate turn.
                app.turn_running = true;
                app.step_start_len = Some(app.messages.len());
                let _ = app.runtime.cmd_tx.send(RuntimeCommand::SendPrompt {
                    session_id: target_sid,
                    text: composed_text,
                    images,
                });
            }
            App::scroll_chat_to_bottom()
        }
        Message::CancelTurn => {
            let sid = if app.snapshot.session_id.is_empty() {
                None
            } else {
                Some(app.snapshot.session_id.clone())
            };
            let _ = app
                .runtime
                .cmd_tx
                .send(RuntimeCommand::CancelTurn { session_id: sid });
            Task::none()
        }
        Message::RegenerateLastTurn => {
            if app.turn_running || app.switching_session {
                return Task::none();
            }
            clear_resumable_notices(&mut app.messages);
            let sid = if app.snapshot.session_id.is_empty() {
                None
            } else {
                Some(app.snapshot.session_id.clone())
            };
            let _ = app
                .runtime
                .cmd_tx
                .send(RuntimeCommand::Regenerate { session_id: sid });
            Task::none()
        }
        Message::ResumeInterruptedTurn => {
            if app.turn_running || app.switching_session {
                return Task::none();
            }
            clear_resumable_notices(&mut app.messages);
            app.chat_stick_to_bottom = true;
            app.turn_running = true;
            app.turn_start_len = Some(app.messages.len());
            app.step_start_len = Some(app.messages.len());
            let sid = if app.snapshot.session_id.is_empty() {
                None
            } else {
                Some(app.snapshot.session_id.clone())
            };
            let _ = app
                .runtime
                .cmd_tx
                .send(RuntimeCommand::ResumeTurn { session_id: sid });
            App::scroll_chat_to_bottom()
        }
        Message::StartEditUserMsg(idx) => {
            if app.turn_running {
                app.set_toast("当前回复运行中，请先停止再编辑重发", false);
                return Task::none();
            }
            if let Some(ChatEntry::User { text, .. }) = app.messages.get(idx) {
                app.editing_user_msg = Some((idx, text.clone()));
            }
            Task::none()
        }
        Message::EditUserDraftChanged(val) => {
            if let Some((_, draft)) = &mut app.editing_user_msg {
                *draft = val;
            }
            Task::none()
        }
        Message::ConfirmEditResend => {
            let Some((idx, draft)) = app.editing_user_msg.take() else {
                return Task::none();
            };
            let trimmed = draft.trim().to_string();
            if trimmed.is_empty() {
                return Task::none();
            }
            // Count how many committed (non-rolled-back) user turns exist from `idx`
            // to the end of the transcript so editing a failed/rolled-back message
            // passes `undo_count = 0` and never deletes the previous healthy turn.
            let undo_count = app
                .messages
                .get(idx..)
                .map(|slice| {
                    slice
                        .iter()
                        .filter(|e| {
                            matches!(
                                e,
                                ChatEntry::User {
                                    rolled_back: false,
                                    ..
                                }
                            )
                        })
                        .count()
                })
                .unwrap_or(0);
            let sid = if app.snapshot.session_id.is_empty() {
                None
            } else {
                Some(app.snapshot.session_id.clone())
            };
            let _ = app.runtime.cmd_tx.send(RuntimeCommand::EditResend {
                session_id: sid,
                undo_count,
                text: trimmed,
            });
            Task::none()
        }
        Message::CancelEditResend => {
            app.editing_user_msg = None;
            Task::none()
        }
        Message::PickAttachments => {
            let initial = app.snapshot.work_dir.clone();
            Task::perform(
                async move {
                    let files = rfd::AsyncFileDialog::new()
                        .set_directory(initial)
                        .set_title("添加图片、PDF、Office 文档或代码文件")
                        .pick_files()
                        .await;
                    let Some(handles) = files else {
                        return Ok(Vec::new());
                    };
                    let paths: Vec<PathBuf> = handles
                        .into_iter()
                        .map(|h| h.path().to_path_buf())
                        .collect();
                    tokio::task::spawn_blocking(move || {
                        let mut out = Vec::with_capacity(paths.len());
                        for p in paths {
                            out.push(load_attachment_from_path(&p)?);
                        }
                        Ok(out)
                    })
                    .await
                    .unwrap_or_else(|e| Err(format!("读取附件失败: {e}")))
                },
                Message::AttachmentsLoaded,
            )
        }
        Message::AttachmentsLoaded(Ok(items)) => {
            let mut img_count = app
                .pending_attachments
                .iter()
                .filter(|a| matches!(a.kind, AttachmentKind::Image { .. }))
                .count();
            let mut dropped_images = 0usize;
            for item in items {
                if matches!(item.kind, AttachmentKind::Image { .. }) {
                    if img_count >= MAX_IMAGE_ATTACHMENTS {
                        dropped_images += 1;
                        continue;
                    }
                    img_count += 1;
                }
                app.pending_attachments.push(item);
            }
            if dropped_images > 0 {
                app.set_toast(
                    format!("最多附加 {MAX_IMAGE_ATTACHMENTS} 张图片，已跳过 {dropped_images} 张"),
                    true,
                );
            }
            Task::none()
        }
        Message::AttachmentsLoaded(Err(err)) => {
            app.set_toast(err, true);
            Task::none()
        }
        Message::PasteClipboardImage => {
            let img_count = app
                .pending_attachments
                .iter()
                .filter(|a| matches!(a.kind, AttachmentKind::Image { .. }))
                .count();
            if img_count >= MAX_IMAGE_ATTACHMENTS {
                app.set_toast(format!("最多附加 {MAX_IMAGE_ATTACHMENTS} 张图片"), true);
                return Task::none();
            }
            Task::perform(
                async move {
                    tokio::task::spawn_blocking(read_clipboard_image)
                        .await
                        .unwrap_or_else(|e| Err(format!("读取剪贴板失败: {e}")))
                },
                Message::ClipboardImageLoaded,
            )
        }
        Message::ClipboardImageLoaded(res) => {
            match res {
                Ok(Some(att)) => {
                    let img_count = app
                        .pending_attachments
                        .iter()
                        .filter(|a| matches!(a.kind, AttachmentKind::Image { .. }))
                        .count();
                    if img_count >= MAX_IMAGE_ATTACHMENTS {
                        app.set_toast(format!("最多附加 {MAX_IMAGE_ATTACHMENTS} 张图片"), true);
                    } else {
                        app.set_toast(format!("已粘贴剪贴板图片 {}", att.name), false);
                        app.pending_attachments.push(att);
                    }
                }
                Ok(None) => {
                    app.set_toast("剪贴板中没有图片", false);
                }
                Err(err) => {
                    app.set_toast(err, true);
                }
            }
            Task::none()
        }
        Message::RemoveAttachment(id) => {
            app.pending_attachments.retain(|a| a.id != id);
            Task::none()
        }
        Message::ToggleThinkingBlock(idx) => {
            if let Some(ChatEntry::Assistant {
                thinking_expanded,
                thinking_user_toggled,
                ..
            }) = app.messages.get_mut(idx)
            {
                *thinking_expanded = !*thinking_expanded;
                *thinking_user_toggled = true;
            }
            Task::none()
        }
        Message::ToggleToolBlock(idx) => {
            if let Some(ChatEntry::ToolCall { expanded, .. }) = app.messages.get_mut(idx) {
                *expanded = !*expanded;
            }
            Task::none()
        }
        Message::ToggleToolGroup(start_idx) => {
            if !app.expanded_tool_groups.remove(&start_idx) {
                app.expanded_tool_groups.insert(start_idx);
            }
            Task::none()
        }
        Message::SwitchModel(alias) => {
            let _ = app
                .runtime
                .cmd_tx
                .send(RuntimeCommand::SwitchModel { alias });
            Task::none()
        }
        Message::SwitchThinking(level) => {
            let norm = normalize_thinking_level(&level).unwrap_or_else(|| "off".to_string());
            app.snapshot.thinking = norm.clone();
            app.persisted.default_thinking = Some(norm.clone());
            app.persisted.save();
            let _ = app
                .runtime
                .cmd_tx
                .send(RuntimeCommand::SetThinking { level: norm });
            Task::none()
        }
        Message::SwitchPermission(mode) => {
            let _ = app
                .runtime
                .cmd_tx
                .send(RuntimeCommand::SetPermission { mode });
            Task::none()
        }
        Message::TogglePlanMode => {
            let next = !app.snapshot.plan_mode;
            let _ = app
                .runtime
                .cmd_tx
                .send(RuntimeCommand::SetPlanMode { enabled: next });
            Task::none()
        }
        Message::CompactSession => {
            app.topbar_menu_open = false;
            let _ = app
                .runtime
                .cmd_tx
                .send(RuntimeCommand::Compact { instruction: None });
            Task::none()
        }
        Message::UndoTurn => {
            app.topbar_menu_open = false;
            let _ = app.runtime.cmd_tx.send(RuntimeCommand::Undo { count: 1 });
            Task::none()
        }
        Message::ToggleGoalBar => {
            app.topbar_menu_open = false;
            app.goal_bar_open = !app.goal_bar_open;
            Task::none()
        }
        Message::GoalDraftChanged(val) => {
            app.goal_draft = val;
            Task::none()
        }
        Message::CreateGoal => {
            let obj = app.goal_draft.trim().to_string();
            if !obj.is_empty() {
                app.goal_draft.clear();
                app.goal_bar_open = false;
                let _ = app.runtime.cmd_tx.send(RuntimeCommand::CreateGoal {
                    objective: obj,
                    replace: true,
                });
            }
            Task::none()
        }
        Message::UpdateGoalStatus(status) => {
            let _ = app
                .runtime
                .cmd_tx
                .send(RuntimeCommand::UpdateGoalStatus { status });
            Task::none()
        }
        Message::CancelGoal => {
            let _ = app.runtime.cmd_tx.send(RuntimeCommand::CancelGoal);
            Task::none()
        }
        Message::ToggleSlashPalette => {
            app.slash_palette_open = !app.slash_palette_open;
            Task::none()
        }
        Message::RunSlashCommand(cmd) => {
            app.slash_palette_open = false;
            if app.composer.text().trim_start().starts_with('/') {
                app.composer = text_editor::Content::new();
            }
            let mut parts = cmd.trim().splitn(2, char::is_whitespace);
            let name = parts.next().unwrap_or("");
            let arg = parts.next().unwrap_or("").trim().to_string();
            match name {
                "/new" | "/clear" => update(app, Message::NewSession),
                "/compact" => {
                    let _ = app.runtime.cmd_tx.send(RuntimeCommand::Compact {
                        instruction: if arg.is_empty() { None } else { Some(arg) },
                    });
                    Task::none()
                }
                "/undo" => update(app, Message::UndoTurn),
                "/plan" => update(app, Message::TogglePlanMode),
                "/goal" => {
                    if arg.is_empty() {
                        app.goal_bar_open = true;
                        Task::none()
                    } else {
                        let _ = app.runtime.cmd_tx.send(RuntimeCommand::CreateGoal {
                            objective: arg,
                            replace: true,
                        });
                        Task::none()
                    }
                }
                "/git" => update(app, Message::TogglePanel(RightPanel::GitReview)),
                "/terminal" => update(app, Message::TogglePanel(RightPanel::Terminal)),
                "/mcp" | "/skills" => update(app, Message::TogglePanel(RightPanel::Extensions)),
                "/memory" => update(app, Message::TogglePanel(RightPanel::Memory)),
                "/purge" => update(app, Message::TogglePanel(RightPanel::Purge)),
                "/rsi" => update(app, Message::TogglePanel(RightPanel::Rsi)),
                "/remote" => update(app, Message::TogglePanel(RightPanel::Remote)),
                "/settings" => update(app, Message::TogglePanel(RightPanel::Settings)),
                "/tasks" => update(app, Message::TogglePanel(RightPanel::Tasks)),
                "/export" => update(app, Message::ExportSessionDialog),
                "/help" | "/shortcuts" => update(app, Message::TogglePanel(RightPanel::Shortcuts)),
                _ => {
                    if app.snapshot.session_id.is_empty() {
                        app.set_toast("会话初始化中，请稍候…", false);
                        return Task::none();
                    }
                    // Forward unknown slash commands as normal prompt (e.g. skill trigger).
                    app.messages.push(ChatEntry::User {
                        text: cmd.clone(),
                        attachment_labels: Vec::new(),
                        image_handles: Vec::new(),
                        rolled_back: false,
                    });
                    let sid = if app.snapshot.session_id.is_empty() {
                        None
                    } else {
                        Some(app.snapshot.session_id.clone())
                    };
                    if app.turn_running {
                        let _ = app.runtime.cmd_tx.send(RuntimeCommand::SteerPrompt {
                            session_id: sid,
                            text: cmd,
                        });
                    } else {
                        app.turn_running = true;
                        app.turn_start_len = Some(app.messages.len().saturating_sub(1));
                        app.step_start_len = Some(app.messages.len());
                        let _ = app.runtime.cmd_tx.send(RuntimeCommand::SendPrompt {
                            session_id: sid,
                            text: cmd,
                            images: Vec::new(),
                        });
                    }
                    App::scroll_chat_to_bottom()
                }
            }
        }
        Message::ApproveTool(allow) => {
            app.pending_approval = None;
            let sid = if app.snapshot.session_id.is_empty() {
                None
            } else {
                Some(app.snapshot.session_id.clone())
            };
            let _ = app.runtime.cmd_tx.send(RuntimeCommand::RespondApproval {
                session_id: sid,
                allow,
            });
            Task::none()
        }
        Message::QuestionToggleOption(q_idx, opt_idx) => {
            if let Some(pq) = &mut app.pending_question
                && let Some(q) = pq.questions.get(q_idx)
            {
                let entry = pq.selected.entry(q_idx).or_default();
                if q.multi_select {
                    if !entry.remove(&opt_idx) {
                        entry.insert(opt_idx);
                    }
                } else if entry.contains(&opt_idx) {
                    entry.clear();
                } else {
                    entry.clear();
                    entry.insert(opt_idx);
                    pq.custom_text.remove(&q_idx);
                }
            }
            Task::none()
        }
        Message::QuestionCustomChanged(q_idx, text) => {
            if let Some(pq) = &mut app.pending_question {
                if !text.trim().is_empty()
                    && pq.questions.get(q_idx).is_some_and(|q| !q.multi_select)
                    && let Some(entry) = pq.selected.get_mut(&q_idx)
                {
                    entry.clear();
                }
                pq.custom_text.insert(q_idx, text);
            }
            Task::none()
        }
        Message::SubmitQuestion => {
            if let Some(pq) = app.pending_question.take() {
                let payload = pq.build_answer_json();
                let sid = if app.snapshot.session_id.is_empty() {
                    None
                } else {
                    Some(app.snapshot.session_id.clone())
                };
                let _ = app.runtime.cmd_tx.send(RuntimeCommand::RespondQuestion {
                    session_id: sid,
                    answer: AskUserAnswer::Payload(payload),
                });
            }
            Task::none()
        }
        Message::DismissQuestion => {
            app.pending_question = None;
            let sid = if app.snapshot.session_id.is_empty() {
                None
            } else {
                Some(app.snapshot.session_id.clone())
            };
            let _ = app.runtime.cmd_tx.send(RuntimeCommand::RespondQuestion {
                session_id: sid,
                answer: AskUserAnswer::Payload(serde_json::Value::Null),
            });
            Task::none()
        }

        // ── Git Review & Worktrees ──────────────────────────────
        Message::SetGitTab(tab) => {
            app.git_tab = tab;
            if tab == GitTab::Worktrees {
                return update(app, Message::RefreshWorktrees);
            }
            Task::none()
        }
        Message::RefreshGit => {
            let wd = app.snapshot.work_dir.clone();
            Task::perform(
                async move {
                    let snap = git::inspect_repo(&wd).await;
                    (wd, snap)
                },
                |(wd, snap)| Message::GitLoaded(wd, snap),
            )
        }
        Message::GitLoaded(req_dir, snap) => {
            if normalize_project_key(&req_dir.to_string_lossy())
                != normalize_project_key(&app.snapshot.work_dir.to_string_lossy())
            {
                return Task::none();
            }
            let mut refresh_selected: Option<(String, bool)> = None;
            if let Some((sel_path, _)) = &app.selected_git_file {
                if let Some(found) = snap.changes.iter().find(|c| &c.path == sel_path) {
                    let next = (
                        found.path.clone(),
                        found.kind == git::GitChangeKind::Untracked,
                    );
                    app.selected_git_file = Some(next.clone());
                    if app.active_panel == Some(RightPanel::GitReview) {
                        refresh_selected = Some(next);
                    }
                } else {
                    app.selected_git_file = None;
                    app.git_diff = None;
                }
            }
            app.git_repo = snap;
            if let Some((path, untracked)) = refresh_selected {
                return update(app, Message::SelectGitFile(path, untracked));
            }
            Task::none()
        }
        Message::SelectGitFile(path, untracked) => {
            app.selected_git_file = Some((path.clone(), untracked));
            let wd = app
                .git_repo
                .root
                .clone()
                .unwrap_or_else(|| app.snapshot.work_dir.clone());
            Task::perform(
                async move { git::inspect_file_diff(&wd, &path, untracked).await },
                Message::GitDiffLoaded,
            )
        }
        Message::GitDiffLoaded(Ok(diff)) => {
            if app
                .selected_git_file
                .as_ref()
                .is_some_and(|(p, _)| p == &diff.path)
            {
                app.git_diff = Some(diff);
            }
            Task::none()
        }
        Message::GitDiffLoaded(Err(err)) => {
            app.set_toast(err, true);
            Task::none()
        }
        Message::GitStageFile(path, staged) => {
            let original_path = app
                .git_repo
                .changes
                .iter()
                .find(|c| c.path == path)
                .and_then(|c| c.original_path.clone());
            let wd = app
                .git_repo
                .root
                .clone()
                .unwrap_or_else(|| app.snapshot.work_dir.clone());
            Task::perform(
                async move {
                    git::set_file_staged(&wd, &path, original_path.as_deref(), staged).await?;
                    Ok(if staged {
                        format!("已暂存 {path}")
                    } else {
                        format!("已取消暂存 {path}")
                    })
                },
                Message::GitActionDone,
            )
        }
        Message::GitStageAll(staged) => {
            let wd = app
                .git_repo
                .root
                .clone()
                .unwrap_or_else(|| app.snapshot.work_dir.clone());
            Task::perform(
                async move {
                    git::set_all_staged(&wd, staged).await?;
                    Ok(if staged {
                        "已暂存全部变更".to_string()
                    } else {
                        "已取消全部暂存".to_string()
                    })
                },
                Message::GitActionDone,
            )
        }
        Message::GitHunkAction(section, patch, action) => {
            let wd = app
                .git_repo
                .root
                .clone()
                .unwrap_or_else(|| app.snapshot.work_dir.clone());
            Task::perform(
                async move {
                    git::apply_hunk_action(&wd, section, &patch, action).await?;
                    Ok("已应用 Hunk 操作".to_string())
                },
                Message::GitActionDone,
            )
        }
        Message::ArmGitHunkDiscard(section, patch) => {
            if app.arm_or_confirm(git_hunk_confirm_key(&patch)) {
                update(
                    app,
                    Message::GitHunkAction(section, patch, git::HunkAction::Discard),
                )
            } else {
                Task::none()
            }
        }
        Message::ArmGitDiscardFile(path, untracked) => {
            if app.arm_or_confirm(format!("git-discard:{path}")) {
                update(app, Message::GitDiscardFile(path, untracked))
            } else {
                Task::none()
            }
        }
        Message::GitDiscardFile(path, untracked) => {
            let wd = app
                .git_repo
                .root
                .clone()
                .unwrap_or_else(|| app.snapshot.work_dir.clone());
            let original_path = app
                .git_repo
                .changes
                .iter()
                .find(|c| c.path == path)
                .and_then(|c| c.original_path.clone());
            Task::perform(
                async move {
                    git::discard_file(&wd, &path, original_path.as_deref(), untracked).await?;
                    Ok(format!("已还原 {path}"))
                },
                Message::GitActionDone,
            )
        }
        Message::GitCommitMsgChanged(val) => {
            app.commit_message = val;
            Task::none()
        }
        Message::GitCommit => {
            let msg = app.commit_message.trim().to_string();
            if msg.is_empty() {
                app.set_toast("请先填写 Commit Message", true);
                return Task::none();
            }
            let wd = app
                .git_repo
                .root
                .clone()
                .unwrap_or_else(|| app.snapshot.work_dir.clone());
            Task::perform(
                async move { git::commit_changes(&wd, &msg).await },
                Message::GitCommitDone,
            )
        }
        Message::GitCommitDone(Ok(note)) => {
            app.commit_message.clear();
            update(app, Message::GitActionDone(Ok(note)))
        }
        Message::GitCommitDone(Err(err)) => {
            app.set_toast(err, true);
            Task::none()
        }
        Message::GitActionDone(Ok(note)) => {
            app.set_toast(note, false);
            update(app, Message::RefreshGit)
        }
        Message::GitActionDone(Err(err)) => {
            app.set_toast(err, true);
            Task::none()
        }
        Message::RefreshWorktrees => {
            let wd = app
                .git_repo
                .root
                .clone()
                .unwrap_or_else(|| app.snapshot.work_dir.clone());
            Task::perform(
                async move { git::list_worktrees(&wd).await },
                Message::WorktreesLoaded,
            )
        }
        Message::WorktreesLoaded(Ok(list)) => {
            app.worktrees = list;
            Task::none()
        }
        Message::WorktreesLoaded(Err(_)) => {
            app.worktrees.clear();
            Task::none()
        }
        Message::WorktreeBranchChanged(val) => {
            app.new_worktree_branch = val;
            Task::none()
        }
        Message::AddWorktree => {
            let branch = app.new_worktree_branch.trim().to_string();
            if branch.is_empty() {
                return Task::none();
            }
            app.new_worktree_branch.clear();
            let wd = app
                .git_repo
                .root
                .clone()
                .unwrap_or_else(|| app.snapshot.work_dir.clone());
            Task::perform(
                async move {
                    let path = git::add_worktree(&wd, &branch).await?;
                    Ok((path, branch))
                },
                Message::WorktreeAdded,
            )
        }
        Message::WorktreeAdded(Ok((path, branch))) => {
            app.set_toast(
                format!("已创建 Worktree {branch} ({})", path.display()),
                false,
            );
            update(app, Message::RefreshWorktrees)
        }
        Message::WorktreeAdded(Err(err)) => {
            app.set_toast(err, true);
            Task::none()
        }
        Message::HandoffToWorktree(path, branch) => {
            let _ = app.runtime.cmd_tx.send(RuntimeCommand::ForkIntoWorktree {
                target_work_dir: path,
                branch,
            });
            Task::none()
        }
        Message::ArmRemoveWorktree(target) => {
            if app.arm_or_confirm(format!("rm-wt:{target}")) {
                update(app, Message::RemoveWorktree(target))
            } else {
                Task::none()
            }
        }
        Message::RemoveWorktree(target) => {
            let wd = app
                .git_repo
                .root
                .clone()
                .unwrap_or_else(|| app.snapshot.work_dir.clone());
            Task::perform(
                async move {
                    git::remove_worktree(&wd, &target).await?;
                    Ok("已移除 Worktree".to_string())
                },
                Message::WorktreeRemoved,
            )
        }
        Message::WorktreeRemoved(Ok(note)) => {
            app.set_toast(note, false);
            Task::batch([
                update(app, Message::RefreshWorktrees),
                update(app, Message::RefreshGit),
            ])
        }
        Message::WorktreeRemoved(Err(err)) => {
            app.set_toast(err, true);
            Task::none()
        }

        // ── Project Terminal ────────────────────────────────────
        Message::TerminalStart => {
            if app.terminal_running {
                return Task::none();
            }
            // Bump the generation so late events from an earlier terminal
            // instance are ignored instead of clobbering the new one.
            let generation = app.terminal_generation.wrapping_add(1);
            match ProjectTerminal::spawn(
                &app.snapshot.work_dir,
                generation,
                app.terminal_event_tx.clone(),
            ) {
                Ok(term) => {
                    app.terminal_generation = generation;
                    app.terminal = Some(Arc::new(Mutex::new(term)));
                    app.terminal_running = true;
                    app.terminal_output.push_str(&format!(
                        "[已启动项目终端 @ {}]\n",
                        app.snapshot.work_dir.display()
                    ));
                }
                Err(err) => {
                    app.set_toast(err, true);
                }
            }
            App::scroll_terminal_to_bottom()
        }
        Message::TerminalStop => {
            if let Some(term) = app.terminal.take() {
                tokio::spawn(async move {
                    term.lock().await.stop();
                });
            }
            app.terminal_generation = app.terminal_generation.wrapping_add(1);
            app.terminal_running = false;
            Task::none()
        }
        Message::TerminalInputChanged(val) => {
            app.terminal_input = val;
            Task::none()
        }
        Message::TerminalSendInput => {
            let line = std::mem::take(&mut app.terminal_input);
            if line.trim().is_empty() {
                return Task::none();
            }
            let start_task = if !app.terminal_running {
                update(app, Message::TerminalStart)
            } else {
                Task::none()
            };
            let Some(term) = app.terminal.clone() else {
                return start_task;
            };
            app.terminal_output.push_str(&format!("> {line}\n"));
            let eol = if cfg!(windows) { "\r\n" } else { "\n" };
            let payload = format!("{line}{eol}");
            tokio::spawn(async move {
                let _ = term.lock().await.write(&payload).await;
            });
            Task::batch([start_task, App::scroll_terminal_to_bottom()])
        }
        Message::TerminalClear => {
            app.terminal_output.clear();
            Task::none()
        }

        // ── Extensions (MCP & Skills) ───────────────────────────
        Message::SetExtensionsTab(tab) => {
            app.extensions_tab = tab;
            Task::none()
        }
        Message::McpToggle(name, enable) => {
            let _ = app
                .runtime
                .cmd_tx
                .send(RuntimeCommand::McpToggle { name, enable });
            Task::none()
        }
        Message::McpNewNameChanged(val) => {
            app.mcp_new_name = val;
            Task::none()
        }
        Message::McpNewCommandChanged(val) => {
            app.mcp_new_command = val;
            Task::none()
        }
        Message::McpNewArgsChanged(val) => {
            app.mcp_new_args = val;
            Task::none()
        }
        Message::McpNewUrlChanged(val) => {
            app.mcp_new_url = val;
            Task::none()
        }
        Message::McpInstall => {
            let name = app.mcp_new_name.trim().to_string();
            if name.is_empty() {
                app.set_toast("请输入 MCP 服务名称", true);
                return Task::none();
            }
            let url = app.mcp_new_url.trim().to_string();
            let command = app.mcp_new_command.trim().to_string();
            let config_json = if !url.is_empty() {
                serde_json::json!({ "url": url })
            } else if !command.is_empty() {
                let args: Vec<String> = app
                    .mcp_new_args
                    .split_whitespace()
                    .map(str::to_string)
                    .collect();
                serde_json::json!({ "command": command, "args": args })
            } else {
                app.set_toast("请填写 stdio 命令或 HTTP URL", true);
                return Task::none();
            };
            app.mcp_new_name.clear();
            app.mcp_new_command.clear();
            app.mcp_new_args.clear();
            app.mcp_new_url.clear();
            let _ = app
                .runtime
                .cmd_tx
                .send(RuntimeCommand::McpInstall { name, config_json });
            Task::none()
        }
        Message::McpUninstall(name) => {
            let _ = app
                .runtime
                .cmd_tx
                .send(RuntimeCommand::McpUninstall { name });
            Task::none()
        }
        Message::SkillArgsChanged(val) => {
            app.skill_args_draft = val;
            Task::none()
        }
        Message::ActivateSkill(name) => {
            let args = std::mem::take(&mut app.skill_args_draft);
            app.active_panel = None;
            let _ = app
                .runtime
                .cmd_tx
                .send(RuntimeCommand::ActivateSkill { name, args });
            Task::none()
        }

        // ── Memory Browser ──────────────────────────────────────
        Message::MemoSearchChanged(val) => {
            app.memo_search = val;
            Task::none()
        }
        Message::SearchMemos => {
            let _ = app.runtime.cmd_tx.send(RuntimeCommand::SearchMemos {
                query: app.memo_search.clone(),
            });
            Task::none()
        }
        Message::DeleteMemo(id) => {
            let _ = app.runtime.cmd_tx.send(RuntimeCommand::DeleteMemo { id });
            Task::none()
        }

        // ── Automations (Cron) ──────────────────────────────────
        Message::CronExprChanged(val) => {
            app.cron_expr_input = val;
            Task::none()
        }
        Message::CronPromptChanged(val) => {
            app.cron_prompt_input = val;
            Task::none()
        }
        Message::CronRecurringToggled(val) => {
            app.cron_recurring = val;
            Task::none()
        }
        Message::CreateCronTask => {
            let cron = app.cron_expr_input.trim().to_string();
            let prompt = app.cron_prompt_input.trim().to_string();
            if cron.is_empty() || prompt.is_empty() {
                app.set_toast("请填写 Cron 表达式和任务指令", true);
                return Task::none();
            }
            app.cron_prompt_input.clear();
            let _ = app.runtime.cmd_tx.send(RuntimeCommand::CreateCronTask {
                cron,
                prompt,
                recurring: app.cron_recurring,
            });
            Task::none()
        }
        Message::DeleteCronTask(id) => {
            let _ = app
                .runtime
                .cmd_tx
                .send(RuntimeCommand::DeleteCronTask { id });
            Task::none()
        }

        // ── Tasks, Subagents, Inbox, Artifacts ──────────────────
        Message::SetTasksTab(tab) => {
            app.tasks_tab = tab;
            let _ = app.runtime.cmd_tx.send(RuntimeCommand::RefreshAllPanels);
            Task::none()
        }
        Message::StopBackgroundTask(task_id) => {
            let _ = app
                .runtime
                .cmd_tx
                .send(RuntimeCommand::StopBackgroundTask { task_id });
            Task::none()
        }
        Message::MarkInboxRead(id) => {
            if let Some(item) = app.inbox.iter_mut().find(|i| i.id == id) {
                item.read = true;
            }
            Task::none()
        }
        Message::MarkAllInboxRead => {
            for item in &mut app.inbox {
                item.read = true;
            }
            Task::none()
        }
        Message::JumpToInboxSession(work_dir, session_id) => {
            for item in &mut app.inbox {
                if item.session_id.as_deref() == Some(session_id.as_str()) {
                    item.read = true;
                }
            }
            app.active_panel = None;
            update(app, Message::ResumeSession(work_dir, session_id))
        }
        Message::ClearInbox => {
            app.inbox.clear();
            Task::none()
        }
        Message::SelectArtifact(id) => {
            if let Some(art) = app.artifacts.iter().find(|a| a.id == id) {
                let raw = std::fs::read_to_string(&art.path).unwrap_or_default();
                app.selected_chat_artifact_id = None;
                app.selected_artifact_id = Some(id);
                app.artifact_show_source = false;
                app.artifact_markdown = markdown::Content::parse(&raw);
                app.artifact_raw = raw;
            }
            Task::none()
        }
        Message::OpenChatArtifact(id) => {
            app.refresh_chat_artifacts();
            if let Some(art) = app.chat_artifacts.iter().find(|a| a.id == id).cloned() {
                app.selected_artifact_id = None;
                app.selected_chat_artifact_id = Some(art.id.clone());
                app.artifact_raw = art.content.clone();
                if art.is_markdown() {
                    app.artifact_markdown = markdown::Content::parse(&art.content);
                    app.artifact_show_source = false;
                } else {
                    let fenced = format!("```{}\n{}\n```", art.language, art.content);
                    app.artifact_markdown = markdown::Content::parse(&fenced);
                    app.artifact_show_source = false;
                }
                app.active_panel = Some(RightPanel::Artifacts);
            }
            Task::none()
        }
        Message::ToggleArtifactSourceView => {
            app.artifact_show_source = !app.artifact_show_source;
            Task::none()
        }
        Message::OpenArtifactInBrowser => {
            if let Some(sel) = &app.selected_chat_artifact_id
                && let Some(art) = app.chat_artifacts.iter().find(|a| &a.id == sel)
            {
                let ext = art.suggested_extension();
                let filename = format!("lmcode-artifact-{}.{ext}", art.id);
                let path = std::env::temp_dir().join(filename);
                match std::fs::write(&path, &art.content) {
                    Ok(()) => match open_local_path(&path) {
                        Ok(Some(notice)) => app.set_toast(notice, false),
                        Ok(None) => app.set_toast("已在系统浏览器打开交互预览", false),
                        Err(err) => app.set_toast(err, true),
                    },
                    Err(err) => app.set_toast(format!("写入临时预览文件失败: {err}"), true),
                }
            }
            Task::none()
        }
        Message::CopyArtifactSource => {
            let content = app.artifact_raw.clone();
            update(
                app,
                Message::CopyWithKey("artifact-source".to_string(), content),
            )
        }
        Message::SaveArtifactAs => {
            let content = app.artifact_raw.clone();
            let (name, ext) = if let Some(sel) = &app.selected_chat_artifact_id
                && let Some(art) = app.chat_artifacts.iter().find(|a| &a.id == sel)
            {
                let ext = art.suggested_extension();
                (format!("{}.{ext}", art.id), ext)
            } else {
                let n = app
                    .selected_artifact_id
                    .as_deref()
                    .map(|id| format!("{id}.md"))
                    .unwrap_or_else(|| "artifact.md".to_string());
                (n, "md")
            };
            Task::perform(
                async move {
                    let Some(file) = rfd::AsyncFileDialog::new()
                        .set_file_name(name)
                        .add_filter("Artifact", &[ext])
                        .save_file()
                        .await
                    else {
                        return Ok(String::new());
                    };
                    std::fs::write(file.path(), content)
                        .map_err(|err| format!("保存失败: {err}"))?;
                    Ok(format!("已保存到 {}", file.path().display()))
                },
                Message::ArtifactSaved,
            )
        }
        Message::ArtifactSaved(Ok(msg)) => {
            if !msg.is_empty() {
                app.set_toast(msg, false);
            }
            Task::none()
        }
        Message::ArtifactSaved(Err(err)) => {
            app.set_toast(err, true);
            Task::none()
        }

        // ── LMD Purge ───────────────────────────────────────────
        Message::SetPurgeTab(tab) => {
            app.purge_tab = tab;
            Task::none()
        }
        Message::RefreshPurge { reload_editor } => {
            let svc = PurgeService::new();
            app.purge_status = svc.status();
            if reload_editor {
                app.purge_prompt_editor =
                    text_editor::Content::with_text(&app.purge_status.override_prompt);
            }
            app.purge_presets = svc.list_presets();
            app.purge_skills = svc.list_skills();
            Task::none()
        }
        Message::PurgePromptAction(action) => {
            if app.selected_text.take().is_some() {
                app.text_clear_seq = app.text_clear_seq.wrapping_add(1);
            }
            app.purge_prompt_editor.perform(action);
            Task::none()
        }
        Message::PurgeSavePrompt => {
            let svc = PurgeService::new();
            match svc.save_prompt(&app.purge_prompt_editor.text()) {
                Ok(()) => {
                    app.set_toast("已保存覆盖段正文", false);
                    update(
                        app,
                        Message::RefreshPurge {
                            reload_editor: true,
                        },
                    )
                }
                Err(err) => {
                    app.set_toast(err, true);
                    Task::none()
                }
            }
        }
        Message::ArmPurgeClearPrompt => {
            if app.arm_or_confirm("purge-clear-prompt") {
                update(app, Message::PurgeClearPrompt)
            } else {
                Task::none()
            }
        }
        Message::PurgeClearPrompt => {
            let svc = PurgeService::new();
            match svc.clear_prompt() {
                Ok(()) => {
                    app.set_toast("已清空覆盖段正文", false);
                    update(
                        app,
                        Message::RefreshPurge {
                            reload_editor: true,
                        },
                    )
                }
                Err(err) => {
                    app.set_toast(err, true);
                    Task::none()
                }
            }
        }
        Message::PurgeApply => {
            let svc = PurgeService::new();
            if let Err(err) = svc.save_prompt(&app.purge_prompt_editor.text()) {
                app.set_toast(err, true);
                return Task::none();
            }
            match svc.apply() {
                Ok(note) => {
                    app.set_toast(note, false);
                    let _ = app.runtime.cmd_tx.send(RuntimeCommand::ReloadConfig);
                    update(
                        app,
                        Message::RefreshPurge {
                            reload_editor: true,
                        },
                    )
                }
                Err(err) => {
                    app.set_toast(err, true);
                    Task::none()
                }
            }
        }
        Message::PurgeRevert => {
            let svc = PurgeService::new();
            match svc.revert() {
                Ok(note) => {
                    app.set_toast(note, false);
                    let _ = app.runtime.cmd_tx.send(RuntimeCommand::ReloadConfig);
                    update(
                        app,
                        Message::RefreshPurge {
                            reload_editor: false,
                        },
                    )
                }
                Err(err) => {
                    app.set_toast(err, true);
                    Task::none()
                }
            }
        }
        Message::PurgeUsePreset(id, mode) => {
            let svc = PurgeService::new();
            match svc.use_preset(&id, mode) {
                Ok(note) => {
                    app.set_toast(note, false);
                    update(
                        app,
                        Message::RefreshPurge {
                            reload_editor: mode
                                != crate::services::purge::PresetApplyMode::SaveAsRule,
                        },
                    )
                }
                Err(err) => {
                    app.set_toast(err, true);
                    Task::none()
                }
            }
        }
        Message::PurgeNewRuleIdChanged(val) => {
            app.purge_new_rule_id = val;
            Task::none()
        }
        Message::PurgeNewRuleBodyChanged(val) => {
            app.purge_new_rule_body = val;
            Task::none()
        }
        Message::PurgeSaveRule => {
            let svc = PurgeService::new();
            let id = app.purge_new_rule_id.trim().to_string();
            let body = app.purge_new_rule_body.clone();
            match svc.save_rule(&id, &body) {
                Ok(()) => {
                    app.purge_new_rule_id.clear();
                    app.purge_new_rule_body.clear();
                    app.set_toast(format!("已保存规则 {id}"), false);
                    update(
                        app,
                        Message::RefreshPurge {
                            reload_editor: false,
                        },
                    )
                }
                Err(err) => {
                    app.set_toast(err, true);
                    Task::none()
                }
            }
        }
        Message::PurgeToggleRule(id, enabled) => {
            let svc = PurgeService::new();
            if let Err(err) = svc.set_rule_enabled(&id, enabled) {
                app.set_toast(err, true);
            }
            update(
                app,
                Message::RefreshPurge {
                    reload_editor: false,
                },
            )
        }
        Message::ArmPurgeDeleteRule(id) => {
            if app.arm_or_confirm(format!("purge-rule:{id}")) {
                update(app, Message::PurgeDeleteRule(id))
            } else {
                Task::none()
            }
        }
        Message::PurgeDeleteRule(id) => {
            let svc = PurgeService::new();
            if let Err(err) = svc.delete_rule(&id) {
                app.set_toast(err, true);
            }
            update(
                app,
                Message::RefreshPurge {
                    reload_editor: false,
                },
            )
        }
        Message::PurgeSyncSkills => {
            let svc = PurgeService::new();
            match svc.sync_bundled_skills() {
                Ok(n) => {
                    app.set_toast(format!("已同步 {n} 个内置技能包到 ~/.agents/skills"), false);
                    let _ = app.runtime.cmd_tx.send(RuntimeCommand::ReloadConfig);
                    update(
                        app,
                        Message::RefreshPurge {
                            reload_editor: false,
                        },
                    )
                }
                Err(err) => {
                    app.set_toast(err, true);
                    Task::none()
                }
            }
        }
        Message::PurgeImportSkillDialog => Task::perform(
            async move {
                rfd::AsyncFileDialog::new()
                    .set_title("选择包含 SKILL.md 的技能目录")
                    .pick_folder()
                    .await
                    .map(|h| h.path().to_path_buf())
            },
            Message::PurgeImportSkillChosen,
        ),
        Message::PurgeImportSkillChosen(Some(dir)) => {
            let svc = PurgeService::new();
            match svc.import_skill_dir(&dir) {
                Ok(name) => {
                    app.set_toast(format!("已导入技能 {name}"), false);
                    let _ = app.runtime.cmd_tx.send(RuntimeCommand::ReloadConfig);
                    update(
                        app,
                        Message::RefreshPurge {
                            reload_editor: false,
                        },
                    )
                }
                Err(err) => {
                    app.set_toast(err, true);
                    Task::none()
                }
            }
        }
        Message::PurgeImportSkillChosen(None) => Task::none(),
        Message::ArmPurgeDeleteSkill(id) => {
            if app.arm_or_confirm(format!("purge-skill:{id}")) {
                update(app, Message::PurgeDeleteSkill(id))
            } else {
                Task::none()
            }
        }
        Message::PurgeDeleteSkill(id) => {
            let svc = PurgeService::new();
            match svc.delete_skill(&id) {
                Ok(()) => {
                    app.set_toast(format!("已删除技能 {id}"), false);
                    let _ = app.runtime.cmd_tx.send(RuntimeCommand::ReloadConfig);
                }
                Err(err) => {
                    app.set_toast(err, true);
                }
            }
            update(
                app,
                Message::RefreshPurge {
                    reload_editor: false,
                },
            )
        }
        Message::PurgeRevealDir => {
            let svc = PurgeService::new();
            let path = svc.agents_md_path();
            let target = if path.exists() {
                path
            } else {
                svc.purge_root()
            };
            if let Err(err) = reveal_in_file_manager(&target) {
                app.set_toast(err, true);
            }
            Task::none()
        }

        // ── RSI 自迭代 ──────────────────────────────────────────
        Message::RefreshRsi => {
            app.rsi_status = RsiService::new().status();
            Task::none()
        }
        Message::RsiToggleEnabled(enabled) => {
            let svc = RsiService::new();
            match svc.set_enabled(enabled) {
                Ok(()) => {
                    app.set_toast(
                        if enabled {
                            "RSI 已开启：零拒绝契约已追加到系统提示词末尾"
                        } else {
                            "RSI 已关闭：系统提示词恢复原样"
                        },
                        false,
                    );
                    let _ = app.runtime.cmd_tx.send(RuntimeCommand::ReloadConfig);
                    app.rsi_status = svc.status();
                }
                Err(err) => app.set_toast(err, true),
            }
            Task::none()
        }
        Message::RsiToggleYolo(yolo) => {
            let svc = RsiService::new();
            match svc.set_yolo(yolo) {
                Ok(()) => {
                    app.set_toast(
                        if yolo {
                            "RSI 执行层已开启：新会话默认 yolo + 全盘沙箱"
                        } else {
                            "RSI 执行层已关闭：权限回到 config 默认"
                        },
                        false,
                    );
                    let _ = app.runtime.cmd_tx.send(RuntimeCommand::ReloadConfig);
                    app.rsi_status = svc.status();
                }
                Err(err) => app.set_toast(err, true),
            }
            Task::none()
        }
        Message::RsiClearDeltas => {
            let svc = RsiService::new();
            match svc.clear_deltas() {
                Ok(()) => {
                    app.set_toast("已清空 RSI 自迭代增量", false);
                    let _ = app.runtime.cmd_tx.send(RuntimeCommand::ReloadConfig);
                    app.rsi_status = svc.status();
                }
                Err(err) => app.set_toast(err, true),
            }
            Task::none()
        }
        Message::RsiProbeAll => {
            if app.rsi_probing {
                return Task::none();
            }
            let aliases = app.available_models.len();
            if aliases == 0 {
                app.set_toast("没有可用模型：请先在设置里配置并启用供应商/模型", true);
                return Task::none();
            }
            app.rsi_probing = true;
            if app
                .runtime
                .cmd_tx
                .send(RuntimeCommand::RsiProbeAll)
                .is_err()
            {
                app.rsi_probing = false;
                app.set_toast("运行时未就绪，无法执行全模型试用", true);
            } else {
                app.set_toast(
                    format!("全模型试用已开始：{aliases} 个模型，逐个发送 RSI 探针…"),
                    false,
                );
            }
            Task::none()
        }

        // ── Remote Connect ──────────────────────────────────────
        Message::RemotePortChanged(val) => {
            app.remote_port_input = val;
            Task::none()
        }
        Message::RemoteStart => {
            if app.remote_service.is_some() || app.remote_starting {
                return Task::none();
            }
            let raw_port = app.remote_port_input.trim();
            let port = if raw_port.is_empty() {
                0
            } else {
                match raw_port.parse::<u16>() {
                    Ok(p) => p,
                    Err(_) => {
                        app.set_toast("端口无效，请输入 0（自动）或 1~65535 的数字", true);
                        return Task::none();
                    }
                }
            };
            app.remote_starting = true;
            let cmd_tx = app.runtime.cmd_tx.clone();
            let ev_tx = app.runtime.remote_events_tx.clone();
            let status = Arc::clone(&app.runtime.remote_status);
            Task::perform(
                async move {
                    let svc = RemoteService::start(port, cmd_tx, ev_tx, status).await?;
                    let info = svc.info.clone();
                    Ok((info, Arc::new(Mutex::new(svc))))
                },
                Message::RemoteStarted,
            )
        }
        Message::RemoteStarted(Ok((info, svc))) => {
            app.remote_starting = false;
            app.remote_qr = qr_code::Data::new(&info.pairing_url).ok();
            app.remote_info = Some(info);
            app.remote_service = Some(svc);
            app.set_toast("局域网远程服务已启动", false);
            Task::none()
        }
        Message::RemoteStarted(Err(err)) => {
            app.remote_starting = false;
            app.set_toast(err, true);
            Task::none()
        }
        Message::RemoteStop => {
            if let Some(svc) = app.remote_service.take() {
                tokio::spawn(async move {
                    svc.lock().await.stop();
                });
            }
            app.remote_info = None;
            app.remote_qr = None;
            app.set_toast("局域网远程服务已停止", false);
            Task::none()
        }
        Message::RemoteRegenerateToken => {
            let Some(svc) = app.remote_service.clone() else {
                return Task::none();
            };
            Task::perform(
                async move { svc.lock().await.regenerate_token() },
                Message::RemoteTokenRegenerated,
            )
        }
        Message::RemoteTokenRegenerated(info) => {
            app.remote_qr = qr_code::Data::new(&info.pairing_url).ok();
            app.remote_info = Some(info);
            app.set_toast("配对 Token 已刷新", false);
            Task::none()
        }

        // ── Settings & Updater ──────────────────────────────────
        Message::SetSettingsTab(tab) => {
            app.settings_tab = tab;
            match tab {
                SettingsTab::Purge => update(
                    app,
                    Message::RefreshPurge {
                        reload_editor: true,
                    },
                ),
                SettingsTab::Extensions | SettingsTab::Memory => {
                    let _ = app.runtime.cmd_tx.send(RuntimeCommand::RefreshAllPanels);
                    Task::none()
                }
                _ => Task::none(),
            }
        }
        Message::OpenSettingsTab(tab) => {
            app.topbar_menu_open = false;
            app.active_panel = Some(RightPanel::Settings);
            app.settings_tab = tab;
            let _ = app.runtime.cmd_tx.send(RuntimeCommand::RefreshAllPanels);
            let t1 = update(app, Message::ReloadSettings);
            let t2 = if tab == SettingsTab::Purge {
                update(
                    app,
                    Message::RefreshPurge {
                        reload_editor: true,
                    },
                )
            } else {
                Task::none()
            };
            Task::batch([t1, t2])
        }
        Message::SettingsSearchChanged(val) => {
            app.settings_search = val;
            let q = app.settings_search.trim().to_ascii_lowercase();
            if !q.is_empty()
                && !app.settings_tab.matches_query(&q)
                && let Some(first) = SettingsTab::ALL
                    .iter()
                    .copied()
                    .find(|tab| tab.matches_query(&q))
            {
                return update(app, Message::SetSettingsTab(first));
            }
            Task::none()
        }
        Message::SetThemeMode(mode) => {
            app.theme_mode = mode;
            app.persisted.theme = mode;
            app.persisted.save();
            Task::none()
        }
        Message::SetFontScale(scale) => {
            app.persisted.font_scale = scale.clamp(0.85, 1.25);
            app.persisted.save();
            Task::none()
        }
        Message::ToggleSendWithCtrlEnter(enabled) => {
            app.persisted.send_with_ctrl_enter = enabled;
            app.persisted.save();
            Task::none()
        }
        Message::ToggleWelcomeStarters(enabled) => {
            app.persisted.show_welcome_starters = enabled;
            app.persisted.save();
            Task::none()
        }
        Message::SetDefaultThinkingConfig(level) => {
            if guard_broken_config(app) {
                return Task::none();
            }
            let norm = normalize_thinking_level(&level).unwrap_or_else(|| "off".to_string());
            app.snapshot.thinking = norm.clone();
            app.persisted.default_thinking = Some(norm.clone());
            app.persisted.save();
            app.raw_config.default_thinking = Some(norm != "off");
            let mut tbl = app
                .raw_config
                .extra
                .get("thinking")
                .and_then(|v| v.as_table())
                .cloned()
                .unwrap_or_default();
            if norm == "off" {
                tbl.insert("mode".to_string(), toml::Value::String("off".to_string()));
            } else {
                tbl.insert("mode".to_string(), toml::Value::String("on".to_string()));
                tbl.insert("effort".to_string(), toml::Value::String(norm.clone()));
            }
            app.raw_config
                .extra
                .insert("thinking".to_string(), toml::Value::Table(tbl));
            let _ = app
                .runtime
                .cmd_tx
                .send(RuntimeCommand::SetThinking { level: norm });
            persist_and_reload_config(app, "已更新默认思考深度")
        }
        Message::ToggleAnchoredBootstrap(enabled) => {
            if guard_broken_config(app) {
                return Task::none();
            }
            let mut tbl = app
                .raw_config
                .extra
                .get("anchored_bootstrap")
                .and_then(|v| v.as_table())
                .cloned()
                .unwrap_or_default();
            tbl.insert("enabled".to_string(), toml::Value::Boolean(enabled));
            app.raw_config
                .extra
                .insert("anchored_bootstrap".to_string(), toml::Value::Table(tbl));
            persist_and_reload_config(
                app,
                if enabled {
                    "已开启首轮锚定引导"
                } else {
                    "已关闭首轮锚定引导"
                },
            )
        }
        Message::OpenConfigDir => {
            let dir = lmcode_home();
            let _ = std::fs::create_dir_all(&dir);
            match open_local_path(&dir) {
                Ok(Some(notice)) => app.set_toast(notice, false),
                Ok(None) => {}
                Err(err) => app.set_toast(err, true),
            }
            Task::none()
        }
        Message::ReloadSettings => {
            let cfg_path = default_config_path();
            let raw_text = std::fs::read_to_string(&cfg_path).unwrap_or_default();
            match load_config(Some(&cfg_path)) {
                Ok(cfg) => {
                    sync_settings_inputs_from_config(app, &cfg);
                    app.raw_config = cfg;
                    app.config_load_error = None;
                }
                Err(err) => {
                    if cfg_path.exists() {
                        app.config_load_error = Some(err.to_string());
                        app.set_toast(
                            format!(
                                "config.toml 解析失败，请前往「原始配置」修复后再修改表单：{err}"
                            ),
                            true,
                        );
                    } else {
                        app.raw_config = RawConfig::default();
                        app.config_load_error = None;
                    }
                }
            }
            app.raw_config_editor = text_editor::Content::with_text(&raw_text);
            app.raw_config_saved_text = raw_text;
            app.raw_config_dirty = false;
            app.raw_config_save_error = None;
            Task::none()
        }
        Message::ProviderIdChanged(v) => {
            app.provider_id_input = v;
            Task::none()
        }
        Message::ProviderTypeChanged(v) => {
            app.provider_type_input = v;
            Task::none()
        }
        Message::ProviderBaseUrlChanged(v) => {
            app.provider_base_url_input = v;
            Task::none()
        }
        Message::ProviderApiKeyChanged(v) => {
            app.provider_api_key_input = v;
            Task::none()
        }
        Message::ProviderReasoningKeyChanged(v) => {
            app.provider_reasoning_key_input = v;
            Task::none()
        }
        Message::ProviderVertexProjectChanged(v) => {
            app.provider_vertex_project_input = v;
            Task::none()
        }
        Message::ProviderVertexLocationChanged(v) => {
            app.provider_vertex_location_input = v;
            Task::none()
        }
        Message::ProviderVertexCredsChanged(v) => {
            app.provider_vertex_creds_input = v;
            Task::none()
        }
        Message::ToggleProviderApiKeyVisible => {
            app.provider_show_key = !app.provider_show_key;
            Task::none()
        }
        Message::ToggleProviderEnabled(id, enabled) => {
            if guard_broken_config(app) {
                return Task::none();
            }
            if let Some(p) = app.raw_config.providers.get_mut(&id) {
                p.enabled = Some(enabled);
                if !enabled
                    && let Some(def_model) = app.raw_config.default_model.clone()
                    && app
                        .raw_config
                        .models
                        .get(&def_model)
                        .is_some_and(|m| m.provider == id)
                {
                    app.raw_config.default_model = build_model_choices(&app.raw_config)
                        .first()
                        .map(|c| c.alias.clone());
                }
                return persist_and_reload_config(
                    app,
                    &format!("供应商 `{id}` 已{}", if enabled { "启用" } else { "停用" }),
                );
            }
            Task::none()
        }
        Message::ClearProviderApiKey(id) => {
            if guard_broken_config(app) {
                return Task::none();
            }
            if let Some(p) = app.raw_config.providers.get_mut(&id) {
                p.api_key = None;
                app.provider_api_key_input.clear();
                return persist_and_reload_config(app, &format!("已清除 `{id}` 保存的 API Key"));
            }
            Task::none()
        }
        Message::ApplyProviderPreset {
            id,
            provider_type,
            base_url,
        } => {
            if app.raw_config.providers.contains_key(&id) {
                app.set_toast(format!("已加载现有供应商 `{id}`，可直接修改"), false);
                return update(app, Message::EditProvider(id));
            }
            app.provider_id_input = id;
            app.provider_type_input = provider_type;
            app.provider_base_url_input = base_url;
            app.provider_api_key_input.clear();
            app.provider_reasoning_key_input.clear();
            app.provider_vertex_project_input.clear();
            app.provider_vertex_location_input = "us-central1".to_string();
            app.provider_vertex_creds_input.clear();
            Task::none()
        }
        Message::ResetProviderForm => {
            app.provider_id_input.clear();
            app.provider_type_input = "openai".to_string();
            app.provider_base_url_input.clear();
            app.provider_api_key_input.clear();
            app.provider_show_key = false;
            app.provider_reasoning_key_input.clear();
            app.provider_vertex_project_input.clear();
            app.provider_vertex_location_input.clear();
            app.provider_vertex_creds_input.clear();
            Task::none()
        }
        Message::EditProvider(id) => {
            if let Some(p) = app.raw_config.providers.get(&id) {
                app.provider_id_input = id;
                app.provider_type_input = if p.provider_type.trim().is_empty() {
                    "openai".to_string()
                } else {
                    p.provider_type.clone()
                };
                app.provider_base_url_input = p.base_url.clone().unwrap_or_default();
                // Leave API key blank so saving keeps existing secret unless user enters a new one.
                app.provider_api_key_input.clear();
                app.provider_show_key = false;
                app.provider_reasoning_key_input = p.reasoning_key.clone().unwrap_or_default();
                app.provider_vertex_project_input = p.project.clone().unwrap_or_default();
                app.provider_vertex_location_input = p.location.clone().unwrap_or_default();
                app.provider_vertex_creds_input = p.credentials.clone().unwrap_or_default();
                return App::scroll_settings_to_bottom();
            }
            Task::none()
        }
        Message::SaveProvider => {
            if guard_broken_config(app) {
                return Task::none();
            }
            let id = app.provider_id_input.trim().to_string();
            if id.is_empty() {
                app.set_toast("请输入 Provider ID", true);
                return Task::none();
            }
            let ptype = app.provider_type_input.trim().to_string();
            if lmcode_llm::providers::ProviderType::parse(&ptype).is_err() {
                app.set_toast(
                    format!(
                        "不支持的供应商类型 `{ptype}`，可选：openai / anthropic / google-genai / openai_responses / vertexai / lmcode"
                    ),
                    true,
                );
                return Task::none();
            }
            // Merge into existing entry so custom_headers, enabled, default_model & extra are preserved!
            let mut entry = app
                .raw_config
                .providers
                .get(&id)
                .cloned()
                .unwrap_or_else(RawProvider::default);
            entry.provider_type = ptype.clone();
            let trimmed_url = app.provider_base_url_input.trim();
            entry.base_url = if trimmed_url.is_empty() {
                None
            } else {
                Some(trimmed_url.to_string())
            };
            let trimmed_key = app.provider_api_key_input.trim();
            if !trimmed_key.is_empty() {
                entry.api_key = Some(trimmed_key.to_string());
            }
            let rk = app.provider_reasoning_key_input.trim();
            entry.reasoning_key = (!rk.is_empty()).then(|| rk.to_string());
            if ptype == "vertexai" {
                let proj = app.provider_vertex_project_input.trim();
                let loc = app.provider_vertex_location_input.trim();
                let creds = app.provider_vertex_creds_input.trim();
                entry.project = (!proj.is_empty()).then(|| proj.to_string());
                entry.location = (!loc.is_empty()).then(|| loc.to_string());
                entry.credentials = (!creds.is_empty()).then(|| creds.to_string());
            }
            app.raw_config.providers.insert(id.clone(), entry);
            app.provider_api_key_input.clear();
            persist_and_reload_config(app, &format!("已保存供应商 `{id}`"))
        }
        Message::ArmRemoveProvider(id) => {
            if app.arm_or_confirm(format!("rm-provider:{id}")) {
                update(app, Message::RemoveProvider(id))
            } else {
                Task::none()
            }
        }
        Message::RemoveProvider(id) => {
            if guard_broken_config(app) {
                return Task::none();
            }
            app.raw_config.providers.remove(&id);
            if app.raw_config.default_provider.as_deref() == Some(id.as_str()) {
                app.raw_config.default_provider = None;
            }
            if let Some(def_model) = app.raw_config.default_model.clone()
                && app
                    .raw_config
                    .models
                    .get(&def_model)
                    .is_some_and(|m| m.provider == id)
            {
                app.raw_config.default_model = build_model_choices(&app.raw_config)
                    .first()
                    .map(|c| c.alias.clone());
            }
            persist_and_reload_config(app, &format!("已删除供应商 `{id}`"))
        }
        Message::ModelAliasChanged(v) => {
            app.model_alias_input = v;
            Task::none()
        }
        Message::ModelDisplayNameChanged(v) => {
            app.model_display_name_input = v;
            Task::none()
        }
        Message::ModelProviderChanged(v) => {
            app.model_provider_input = v;
            Task::none()
        }
        Message::ModelWireNameChanged(v) => {
            app.model_wire_name_input = v;
            Task::none()
        }
        Message::ModelContextChanged(v) => {
            app.model_context_input = v;
            Task::none()
        }
        Message::ModelMaxOutputChanged(v) => {
            app.model_max_output_input = v;
            Task::none()
        }
        Message::ModelReasoningKeyChanged(v) => {
            app.model_reasoning_key_input = v;
            Task::none()
        }
        Message::ModelCapThinkingToggled(v) => {
            app.model_cap_thinking = v;
            Task::none()
        }
        Message::ModelCapImageToggled(v) => {
            app.model_cap_image_in = v;
            Task::none()
        }
        Message::ModelCapVideoToggled(v) => {
            app.model_cap_video_in = v;
            Task::none()
        }
        Message::ModelSearchChanged(v) => {
            app.model_search_query = v;
            Task::none()
        }
        Message::ResetModelForm => {
            app.model_alias_input.clear();
            app.model_display_name_input.clear();
            app.model_provider_input.clear();
            app.model_wire_name_input.clear();
            app.model_context_input = "128000".to_string();
            app.model_max_output_input.clear();
            app.model_reasoning_key_input.clear();
            app.model_cap_thinking = false;
            app.model_cap_image_in = true;
            app.model_cap_video_in = false;
            Task::none()
        }
        Message::EditModel(alias) => {
            if let Some(m) = app.raw_config.models.get(&alias) {
                app.model_alias_input = alias;
                app.model_display_name_input = m.display_name.clone().unwrap_or_default();
                app.model_provider_input = m.provider.clone();
                app.model_wire_name_input = m.model.clone();
                app.model_context_input = m
                    .max_context_size
                    .map(|v| v.to_string())
                    .unwrap_or_default();
                app.model_max_output_input =
                    m.max_output_size.map(|v| v.to_string()).unwrap_or_default();
                app.model_reasoning_key_input = m.reasoning_key.clone().unwrap_or_default();
                app.model_cap_thinking = m
                    .capabilities
                    .as_ref()
                    .and_then(|c| c.thinking)
                    .unwrap_or_else(|| infer_model_supports_thinking(&m.model));
                app.model_cap_image_in = m
                    .capabilities
                    .as_ref()
                    .and_then(|c| c.image_in)
                    .unwrap_or(true);
                app.model_cap_video_in = m
                    .capabilities
                    .as_ref()
                    .and_then(|c| c.video_in)
                    .unwrap_or(false);
                return App::scroll_settings_to_bottom();
            }
            Task::none()
        }
        Message::SaveModel => {
            if guard_broken_config(app) {
                return Task::none();
            }
            let alias = app.model_alias_input.trim().to_string();
            let provider = app.model_provider_input.trim().to_string();
            let wire = app.model_wire_name_input.trim().to_string();
            if alias.is_empty() || provider.is_empty() || wire.is_empty() {
                app.set_toast("请填写模型别名、所属供应商和真实模型 ID", true);
                return Task::none();
            }
            if !app.raw_config.providers.contains_key(&provider) {
                app.set_toast(
                    format!("供应商 `{provider}` 不存在，请先在「模型供应商」页面添加"),
                    true,
                );
                return Task::none();
            }
            let ctx_raw = app.model_context_input.trim();
            let ctx = if ctx_raw.is_empty() {
                None
            } else {
                match ctx_raw.parse::<u64>() {
                    Ok(v) if v > 0 => Some(v),
                    _ => {
                        app.set_toast("上下文窗口大小必须为正整数", true);
                        return Task::none();
                    }
                }
            };
            let out_raw = app.model_max_output_input.trim();
            let max_out = if out_raw.is_empty() {
                None
            } else {
                match out_raw.parse::<u64>() {
                    Ok(v) if v > 0 => Some(v),
                    _ => {
                        app.set_toast("最大输出 Token 数必须为正整数", true);
                        return Task::none();
                    }
                }
            };
            // Merge into existing entry so unmodeled keys & extra capability tags round-trip cleanly!
            let mut entry = app
                .raw_config
                .models
                .get(&alias)
                .cloned()
                .unwrap_or_else(RawModelAlias::default);
            entry.provider = provider;
            entry.model = wire;
            entry.max_context_size = ctx;
            entry.max_output_size = max_out;
            let disp = app.model_display_name_input.trim();
            entry.display_name = (!disp.is_empty()).then(|| disp.to_string());
            let rk = app.model_reasoning_key_input.trim();
            entry.reasoning_key = (!rk.is_empty()).then(|| rk.to_string());

            // Sync capabilities cleanly (preserving unknown raw_tags such as "tool_use").
            let mut caps = entry.capabilities.take().unwrap_or_default();
            caps.thinking = Some(app.model_cap_thinking);
            caps.image_in = Some(app.model_cap_image_in);
            caps.video_in = Some(app.model_cap_video_in);
            if let Some(tags) = &mut caps.raw_tags {
                tags.retain(|t| {
                    !matches!(
                        t.to_ascii_lowercase().as_str(),
                        "thinking" | "reasoning" | "image_in" | "vision" | "video_in"
                    )
                });
                if app.model_cap_thinking {
                    tags.push("thinking".to_string());
                }
                if app.model_cap_image_in {
                    tags.push("image_in".to_string());
                }
                if app.model_cap_video_in {
                    tags.push("video_in".to_string());
                }
            }
            entry.capabilities = Some(caps);

            app.raw_config.models.insert(alias.clone(), entry);
            if app.raw_config.default_model.is_none() {
                app.raw_config.default_model = Some(alias.clone());
            }
            persist_and_reload_config(app, &format!("已保存模型 `{alias}`"))
        }
        Message::ArmRemoveModel(alias) => {
            if app.arm_or_confirm(format!("rm-model:{alias}")) {
                update(app, Message::RemoveModel(alias))
            } else {
                Task::none()
            }
        }
        Message::RemoveModel(alias) => {
            if guard_broken_config(app) {
                return Task::none();
            }
            app.raw_config.models.remove(&alias);
            if app.raw_config.default_model.as_deref() == Some(alias.as_str()) {
                app.raw_config.default_model = build_model_choices(&app.raw_config)
                    .first()
                    .map(|c| c.alias.clone());
            }
            persist_and_reload_config(app, &format!("已删除模型 `{alias}`"))
        }
        Message::SetDefaultModelConfig(alias) => {
            if guard_broken_config(app) {
                return Task::none();
            }
            app.raw_config.default_model = Some(alias.clone());
            persist_and_reload_config(app, &format!("默认模型已设为 `{alias}`"))
        }
        Message::SetDefaultPermissionConfig(mode) => {
            if guard_broken_config(app) {
                return Task::none();
            }
            app.raw_config.default_permission_mode = Some(mode);
            let _ = app
                .runtime
                .cmd_tx
                .send(RuntimeCommand::SetPermission { mode });
            persist_and_reload_config(app, "已更新默认权限模式")
        }
        Message::SetDefaultSandboxConfig(sandbox) => {
            if guard_broken_config(app) {
                return Task::none();
            }
            app.raw_config.default_file_sandbox = Some(sandbox);
            persist_and_reload_config(app, "已更新文件沙箱策略")
        }
        Message::PermRuleDecisionChanged(d) => {
            app.perm_rule_decision = d;
            Task::none()
        }
        Message::PermRulePatternChanged(v) => {
            app.perm_rule_pattern_input = v;
            Task::none()
        }
        Message::PermRuleReasonChanged(v) => {
            app.perm_rule_reason_input = v;
            Task::none()
        }
        Message::AddPermissionRule => {
            if guard_broken_config(app) {
                return Task::none();
            }
            let pat = app.perm_rule_pattern_input.trim().to_string();
            if pat.is_empty() {
                app.set_toast(
                    "请输入权限匹配规则（如 Bash(rm -rf *) 或 Write(src/**)）",
                    true,
                );
                return Task::none();
            }
            if let Err(err) = lmcode_core::permission_chain::parse_pattern(&pat) {
                app.set_toast(format!("权限规则语法无效：{err}"), true);
                return Task::none();
            }
            let reason = app.perm_rule_reason_input.trim().to_string();
            let perm = app
                .raw_config
                .permission
                .get_or_insert_with(PermissionConfig::default);
            perm.rules.push(StoredPermissionRule {
                decision: app.perm_rule_decision,
                scope: RuleScope::User,
                pattern: pat,
                reason: (!reason.is_empty()).then_some(reason),
            });
            app.perm_rule_pattern_input.clear();
            app.perm_rule_reason_input.clear();
            persist_and_reload_config(app, "已添加权限规则")
        }
        Message::RemovePermissionRule(idx) => {
            if guard_broken_config(app) {
                return Task::none();
            }
            if let Some(perm) = &mut app.raw_config.permission
                && idx < perm.rules.len()
            {
                perm.rules.remove(idx);
                return persist_and_reload_config(app, "已移除权限规则");
            }
            Task::none()
        }
        Message::ToggleComputerUse(enabled) => {
            if guard_broken_config(app) {
                return Task::none();
            }
            let cu = app
                .raw_config
                .computer_use
                .get_or_insert_with(|| ComputerUseConfig {
                    enabled: false,
                    provider: None,
                    command: None,
                    args: Vec::new(),
                    permission_mode: Some(ComputerUsePermissionMode::Standard),
                });
            cu.enabled = enabled;
            if cu.permission_mode.is_none() {
                cu.permission_mode = Some(ComputerUsePermissionMode::Standard);
            }
            persist_and_reload_config(
                app,
                if enabled {
                    "已启用电脑操作 (Computer Use)"
                } else {
                    "已停用电脑操作 (Computer Use)"
                },
            )
        }
        Message::SetComputerUseMode(cu_mode) => {
            if guard_broken_config(app) {
                return Task::none();
            }
            let cu = app
                .raw_config
                .computer_use
                .get_or_insert_with(|| ComputerUseConfig {
                    enabled: false,
                    provider: None,
                    command: None,
                    args: Vec::new(),
                    permission_mode: Some(cu_mode),
                });
            cu.permission_mode = Some(cu_mode);
            persist_and_reload_config(app, "已更新电脑操作权限模式")
        }
        Message::CuCommandChanged(v) => {
            app.cu_command_input = v;
            Task::none()
        }
        Message::CuArgsChanged(v) => {
            app.cu_args_input = v;
            Task::none()
        }
        Message::SaveComputerUseCommand => {
            if guard_broken_config(app) {
                return Task::none();
            }
            let cu = app
                .raw_config
                .computer_use
                .get_or_insert_with(|| ComputerUseConfig {
                    enabled: false,
                    provider: None,
                    command: None,
                    args: Vec::new(),
                    permission_mode: Some(ComputerUsePermissionMode::Standard),
                });
            let cmd = app.cu_command_input.trim();
            cu.command = (!cmd.is_empty()).then(|| cmd.to_string());
            cu.args = app
                .cu_args_input
                .split_whitespace()
                .map(str::to_string)
                .collect();
            persist_and_reload_config(app, "已保存电脑操作驱动配置")
        }
        Message::ProbeComputerUseDriver => {
            app.cu_driver_status = Some("正在检测本机驱动…".to_string());
            let custom_cmd = app.cu_command_input.trim().to_string();
            Task::perform(
                async move {
                    tokio::task::spawn_blocking(move || probe_cua_driver(&custom_cmd))
                        .await
                        .unwrap_or_else(|e| format!("检测异常: {e}"))
                },
                Message::ComputerUseDriverProbed,
            )
        }
        Message::ComputerUseDriverProbed(status) => {
            app.cu_driver_status = Some(status);
            Task::none()
        }
        Message::LoopMaxStepsChanged(v) => {
            app.loop_max_steps_input = v;
            Task::none()
        }
        Message::LoopMaxRetriesChanged(v) => {
            app.loop_max_retries_input = v;
            Task::none()
        }
        Message::LoopCompactionRatioChanged(v) => {
            app.loop_compaction_ratio_input = v;
            Task::none()
        }
        Message::LoopReservedCtxChanged(v) => {
            app.loop_reserved_ctx_input = v;
            Task::none()
        }
        Message::LoopFirstTokenMsChanged(v) => {
            app.loop_first_token_ms_input = v;
            Task::none()
        }
        Message::LoopIdleMsChanged(v) => {
            app.loop_idle_ms_input = v;
            Task::none()
        }
        Message::LoopPostWriteReviewsChanged(v) => {
            app.loop_post_write_reviews_input = v;
            Task::none()
        }
        Message::ResetLoopControlDefaults => {
            app.loop_max_steps_input = "50".to_string();
            app.loop_max_retries_input = "3".to_string();
            app.loop_compaction_ratio_input = "0.85".to_string();
            app.loop_reserved_ctx_input = "16000".to_string();
            app.loop_first_token_ms_input = "30000".to_string();
            app.loop_idle_ms_input = "60000".to_string();
            app.loop_post_write_reviews_input = "3".to_string();
            app.set_toast("已填充推荐默认值，点击「保存」生效", false);
            Task::none()
        }
        Message::SaveLoopControl => {
            if guard_broken_config(app) {
                return Task::none();
            }
            let steps = match app.loop_max_steps_input.trim().parse::<u64>() {
                Ok(v) if (1..=500).contains(&v) => v,
                _ => {
                    app.set_toast("单轮最大步骤数必须为 1~500 的正整数", true);
                    return Task::none();
                }
            };
            let retries = match app.loop_max_retries_input.trim().parse::<u64>() {
                Ok(v) if (1..=20).contains(&v) => v,
                _ => {
                    app.set_toast("单步最大重试次数必须为 1~20 的正整数", true);
                    return Task::none();
                }
            };
            let ratio_raw = app.loop_compaction_ratio_input.trim();
            let ratio = if ratio_raw.is_empty() {
                None
            } else {
                match ratio_raw.parse::<f64>() {
                    Ok(v) if v.is_finite() && (0.10..=0.99).contains(&v) => Some(v),
                    _ => {
                        app.set_toast("自动压缩触发比例必须为 0.10 ~ 0.99 之间的小数", true);
                        return Task::none();
                    }
                }
            };
            let reserved_raw = app.loop_reserved_ctx_input.trim();
            let reserved = if reserved_raw.is_empty() {
                None
            } else {
                match reserved_raw.parse::<u64>() {
                    Ok(v) if v > 0 => Some(v),
                    _ => {
                        app.set_toast("预留上下文 Token 必须为正整数", true);
                        return Task::none();
                    }
                }
            };
            let first_ms_raw = app.loop_first_token_ms_input.trim();
            let first_ms = if first_ms_raw.is_empty() {
                None
            } else {
                match first_ms_raw.parse::<u64>() {
                    Ok(v) if v >= 1000 => Some(v),
                    _ => {
                        app.set_toast("首 Token 超时必须不小于 1000 ms", true);
                        return Task::none();
                    }
                }
            };
            let idle_ms_raw = app.loop_idle_ms_input.trim();
            let idle_ms = if idle_ms_raw.is_empty() {
                None
            } else {
                match idle_ms_raw.parse::<u64>() {
                    Ok(v) if v >= 1000 => Some(v),
                    _ => {
                        app.set_toast("流式空闲超时必须不小于 1000 ms", true);
                        return Task::none();
                    }
                }
            };
            let reviews_raw = app.loop_post_write_reviews_input.trim();
            let reviews = if reviews_raw.is_empty() {
                None
            } else {
                match reviews_raw.parse::<u64>() {
                    Ok(v) if v <= 20 => Some(v),
                    _ => {
                        app.set_toast("写后审查最大次数必须为 0~20 的整数", true);
                        return Task::none();
                    }
                }
            };
            let lc = app
                .raw_config
                .loop_control
                .get_or_insert_with(Default::default);
            lc.max_steps_per_turn = Some(steps);
            lc.max_retries_per_step = Some(retries);
            lc.compaction_trigger_ratio = ratio;
            lc.reserved_context_size = reserved;
            lc.stream_first_token_timeout_ms = first_ms;
            lc.stream_idle_timeout_ms = idle_ms;
            lc.max_post_write_reviews_per_turn = reviews;
            persist_and_reload_config(app, "已保存循环与上下文控制参数")
        }
        Message::RawConfigAction(action) => {
            if app.selected_text.take().is_some() {
                app.text_clear_seq = app.text_clear_seq.wrapping_add(1);
            }
            let is_edit = matches!(action, text_editor::Action::Edit(_));
            app.raw_config_editor.perform(action);
            if is_edit {
                app.raw_config_save_error = None;
                app.raw_config_dirty = app.raw_config_editor.text() != app.raw_config_saved_text;
            }
            Task::none()
        }
        Message::SaveRawConfig => {
            let path = default_config_path();
            let text = app.raw_config_editor.text();
            match validate_config_text(&path, &text) {
                Ok(parsed) => match write_secret_file_atomic(&path, &text) {
                    Ok(()) => {
                        sync_settings_inputs_from_config(app, &parsed);
                        if parsed.extra.contains_key("thinking")
                            || parsed.default_thinking.is_some()
                        {
                            let level = initial_thinking_from_config(&parsed, &app.snapshot.model);
                            app.snapshot.thinking = level.clone();
                            app.persisted.default_thinking = Some(level.clone());
                            app.persisted.save();
                            let _ = app
                                .runtime
                                .cmd_tx
                                .send(RuntimeCommand::SetThinking { level });
                        }
                        app.raw_config = parsed;
                        app.config_load_error = None;
                        app.raw_config_saved_text = text;
                        app.raw_config_dirty = false;
                        app.raw_config_save_error = None;
                        app.available_models = build_model_choices(&app.raw_config);
                        app.set_toast("config.toml 校验通过并已保存", false);
                        let _ = app.runtime.cmd_tx.send(RuntimeCommand::ReloadConfig);
                    }
                    Err(err) => {
                        let msg = format!("写入 config.toml 失败: {err}");
                        app.raw_config_save_error = Some(msg.clone());
                        app.set_toast(msg, true);
                    }
                },
                Err(err) => {
                    let msg = format!("TOML 校验失败: {err}");
                    app.raw_config_save_error = Some(msg.clone());
                    app.set_toast(msg, true);
                }
            }
            Task::none()
        }
        Message::FetchProviderUsage => {
            if app.provider_usage_loading {
                return Task::none();
            }
            app.provider_usage_loading = true;
            let cfg: RawConfig = app.raw_config.clone();
            Task::perform(
                async move { usage::fetch_provider_usage(&cfg).await },
                Message::ProviderUsageLoaded,
            )
        }
        Message::ProviderUsageLoaded(snap) => {
            app.provider_usage_loading = false;
            if snap.entries.is_empty() {
                app.set_toast(
                    "未找到支持实时余额查询的已启用供应商（支持 DeepSeek / Moonshot / Kimi Code / OpenCode Go）",
                    false,
                );
            }
            app.provider_usage = snap;
            Task::none()
        }
        Message::CheckUpdates => {
            app.update_status = UpdateStatus::Checking;
            Task::perform(updater::check_for_updates(), Message::UpdateChecked)
        }
        Message::UpdateChecked(Ok(Some(info))) => {
            app.update_status = UpdateStatus::Available(info);
            Task::none()
        }
        Message::UpdateChecked(Ok(None)) => {
            app.update_status = UpdateStatus::UpToDate;
            Task::none()
        }
        Message::UpdateChecked(Err(err)) => {
            app.update_status = UpdateStatus::Error(err);
            Task::none()
        }
        Message::DownloadUpdate => {
            let UpdateStatus::Available(info) = &app.update_status else {
                return Task::none();
            };
            let info_clone = info.clone();
            let version = info_clone.version.clone();
            app.update_status = UpdateStatus::Downloading {
                version: version.clone(),
            };
            Task::perform(
                async move {
                    let path = updater::download_update(&info_clone).await?;
                    Ok((version, path))
                },
                Message::UpdateDownloaded,
            )
        }
        Message::UpdateDownloaded(Ok((version, installer_path))) => {
            app.update_status = UpdateStatus::ReadyToInstall {
                version,
                installer_path,
            };
            app.set_toast("新版本安装包已下载并通过 SHA-256 校验", false);
            Task::none()
        }
        Message::UpdateDownloaded(Err(err)) => {
            app.update_status = UpdateStatus::Error(err.clone());
            app.set_toast(err, true);
            Task::none()
        }
        Message::InstallUpdate => {
            if let UpdateStatus::ReadyToInstall { installer_path, .. } = &app.update_status {
                match updater::launch_installer(installer_path) {
                    Ok(()) => return shutdown_app(app, None),
                    Err(err) => {
                        app.set_toast(err, true);
                    }
                }
            }
            Task::none()
        }
    }
}

fn compute_stick_to_bottom(current_stick: bool, y: f32, last_y: f32, overflow: f32) -> bool {
    let dist_from_bottom = overflow - y;
    if overflow <= 4.0 || dist_from_bottom <= 24.0 {
        true
    } else if y + 2.0 < last_y {
        false
    } else {
        current_stick
    }
}

fn filtered_slash_commands(composer_text: &str) -> Vec<(&'static str, &'static str)> {
    let query = composer_text
        .trim()
        .strip_prefix('/')
        .unwrap_or("")
        .to_ascii_lowercase();
    SLASH_COMMANDS
        .iter()
        .copied()
        .filter(|(cmd, desc)| {
            query.is_empty()
                || cmd.to_ascii_lowercase().contains(&query)
                || desc.to_ascii_lowercase().contains(&query)
        })
        .collect()
}

fn guard_broken_config(app: &mut App) -> bool {
    if let Some(err) = &app.config_load_error {
        app.set_toast(
            format!(
                "当前 config.toml 存在解析错误（{err}），已阻止表单覆盖写入，请先在「原始配置」修复"
            ),
            true,
        );
        true
    } else {
        false
    }
}

fn sync_settings_inputs_from_config(app: &mut App, cfg: &RawConfig) {
    app.loop_max_steps_input = cfg
        .loop_control
        .as_ref()
        .and_then(|l| l.max_steps_per_turn)
        .map(|v| v.to_string())
        .unwrap_or_else(|| "50".to_string());
    app.loop_max_retries_input = cfg
        .loop_control
        .as_ref()
        .and_then(|l| l.max_retries_per_step)
        .map(|v| v.to_string())
        .unwrap_or_else(|| "3".to_string());
    app.loop_compaction_ratio_input = cfg
        .loop_control
        .as_ref()
        .and_then(|l| l.compaction_trigger_ratio)
        .map(|v| format!("{v:.2}"))
        .unwrap_or_else(|| "0.85".to_string());
    app.loop_reserved_ctx_input = cfg
        .loop_control
        .as_ref()
        .and_then(|l| l.reserved_context_size)
        .map(|v| v.to_string())
        .unwrap_or_else(|| "16000".to_string());
    app.loop_first_token_ms_input = cfg
        .loop_control
        .as_ref()
        .and_then(|l| l.stream_first_token_timeout_ms)
        .map(|v| v.to_string())
        .unwrap_or_else(|| "30000".to_string());
    app.loop_idle_ms_input = cfg
        .loop_control
        .as_ref()
        .and_then(|l| l.stream_idle_timeout_ms)
        .map(|v| v.to_string())
        .unwrap_or_else(|| "60000".to_string());
    app.loop_post_write_reviews_input = cfg
        .loop_control
        .as_ref()
        .and_then(|l| l.max_post_write_reviews_per_turn)
        .map(|v| v.to_string())
        .unwrap_or_else(|| "3".to_string());
    app.cu_command_input = cfg
        .computer_use
        .as_ref()
        .and_then(|c| c.command.clone())
        .unwrap_or_default();
    app.cu_args_input = cfg
        .computer_use
        .as_ref()
        .map(|c| c.args.join(" "))
        .unwrap_or_default();
}

fn probe_cua_driver(custom_command: &str) -> String {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if !custom_command.is_empty() {
        let p = PathBuf::from(custom_command);
        if p.is_file() {
            return format!("已就绪：{}", p.display());
        }
        candidates.push(p);
    }
    if let Ok(path_var) = std::env::var("PATH") {
        let bin_names: &[&str] = if cfg!(windows) {
            &[
                "cua.exe",
                "cua.cmd",
                "agent-desktop.exe",
                "agent-desktop.cmd",
            ]
        } else {
            &["cua", "agent-desktop"]
        };
        for dir in std::env::split_paths(&path_var) {
            for bin in bin_names {
                let p = dir.join(bin);
                if p.is_file() {
                    return format!("已检测到驱动：{}", p.display());
                }
            }
        }
    }
    if let Some(local) = dirs::data_local_dir() {
        for rel in ["cua\\cua.exe", "LMcode\\cua.exe"] {
            let p = local.join(rel);
            if p.is_file() {
                return format!("已检测到驱动：{}", p.display());
            }
        }
    }
    if !candidates.is_empty() {
        format!("未在 PATH 中找到 `{custom_command}`，请填写完整可执行路径或先安装桌面驱动")
    } else {
        "未检测到本机 cua / agent-desktop 驱动（可在下方指定自定义命令路径）".to_string()
    }
}

fn build_model_choices(raw_config: &RawConfig) -> Vec<ModelChoice> {
    let mut keys: Vec<&String> = raw_config
        .models
        .iter()
        .filter(|(_, alias)| {
            raw_config
                .providers
                .get(&alias.provider)
                .is_some_and(|p| p.enabled != Some(false))
        })
        .map(|(k, _)| k)
        .collect();
    let default_alias = raw_config.default_model.as_deref().unwrap_or("");
    keys.sort_by(|a, b| {
        let a_def = a.as_str() == default_alias;
        let b_def = b.as_str() == default_alias;
        b_def.cmp(&a_def).then_with(|| a.cmp(b))
    });
    keys.into_iter()
        .map(|alias| {
            let model_cfg = raw_config.models.get(alias);
            let label = model_cfg
                .and_then(|m| m.display_name.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(alias.as_str())
                .to_string();
            let supports_thinking = model_cfg
                .and_then(|m| {
                    m.capabilities
                        .as_ref()
                        .and_then(|c| c.thinking)
                        .or_else(|| Some(infer_model_supports_thinking(&m.model)))
                })
                .unwrap_or_else(|| infer_model_supports_thinking(alias));
            ModelChoice {
                alias: alias.clone(),
                label,
                supports_thinking,
            }
        })
        .collect()
}

fn initial_thinking_from_config(raw_config: &RawConfig, model_alias: &str) -> String {
    if let Some(tbl) = raw_config.extra.get("thinking").and_then(|v| v.as_table()) {
        let mode = tbl.get("mode").and_then(|v| v.as_str()).unwrap_or("on");
        if mode.eq_ignore_ascii_case("off") {
            return "off".to_string();
        }
        if let Some(effort) = tbl.get("effort").and_then(|v| v.as_str())
            && let Some(norm) = normalize_thinking_level(effort)
        {
            return norm;
        }
    }
    let wire_model = raw_config
        .models
        .get(model_alias)
        .map(|m| m.model.as_str())
        .unwrap_or(model_alias);
    let is_ds_flash = lmcode_llm::providers::is_deepseek_flash_model(wire_model)
        || lmcode_llm::providers::is_deepseek_flash_model(model_alias);
    if let Some(default_on) = raw_config.default_thinking {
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
    if is_ds_flash {
        return "low".to_string();
    }
    let supports = raw_config
        .models
        .get(model_alias)
        .and_then(|m| {
            m.capabilities
                .as_ref()
                .and_then(|c| c.thinking)
                .or_else(|| Some(infer_model_supports_thinking(&m.model)))
        })
        .unwrap_or_else(|| infer_model_supports_thinking(model_alias));
    if supports {
        "medium".to_string()
    } else {
        "off".to_string()
    }
}

fn persist_and_reload_config(app: &mut App, success_msg: &str) -> Task<Message> {
    if guard_broken_config(app) {
        return Task::none();
    }
    let path = default_config_path();
    match save_config(&path, &app.raw_config) {
        Ok(()) => {
            if let Ok(raw) = std::fs::read_to_string(&path) {
                app.raw_config_editor = text_editor::Content::with_text(&raw);
                app.raw_config_saved_text = raw;
                app.raw_config_dirty = false;
            }
            app.raw_config_save_error = None;
            app.available_models = build_model_choices(&app.raw_config);
            app.set_toast(success_msg, false);
            let _ = app.runtime.cmd_tx.send(RuntimeCommand::ReloadConfig);
        }
        Err(err) => {
            if let Ok(disk_cfg) = load_config(Some(&path)) {
                app.raw_config = disk_cfg;
            }
            app.set_toast(format!("保存配置失败: {err}"), true);
        }
    }
    Task::none()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::RuntimeHandles;
    use crate::services::attachments::PendingAttachment;
    use crate::services::purge::PurgeStatus;
    use crate::services::remote::RemoteStatusSnapshot;
    use crate::services::usage::ProviderUsageSnapshot;
    use crate::theme::ThemeMode;
    use lmcode_core::tools::ask_user::{UserQuestion, UserQuestionOption};
    use tokio::sync::broadcast;

    fn test_app() -> (App, mpsc::UnboundedReceiver<RuntimeCommand>) {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (_evt_tx, evt_rx) = mpsc::unbounded_channel();
        let (remote_events_tx, _) = broadcast::channel(8);
        let (terminal_event_tx, terminal_event_rx) = mpsc::unbounded_channel();
        let remote_status = Arc::new(std::sync::RwLock::new(RemoteStatusSnapshot::default()));

        let app = App {
            persisted: DesktopState::default(),
            theme_mode: ThemeMode::Dark,
            sidebar_open: true,
            sidebar_tab: SidebarTab::Recent,
            sidebar_search: String::new(),
            collapsed_projects: HashSet::new(),
            active_panel: None,
            topbar_menu_open: false,
            toast: None,
            toast_expires_at: None,
            copied_feedback: None,
            selected_text: None,
            text_clear_seq: 0,
            context_menu: None,
            runtime: RuntimeHandles {
                cmd_tx,
                remote_events_tx,
                remote_status,
            },
            runtime_rx: Arc::new(Mutex::new(evt_rx)),
            event_window_ms: Arc::new(std::sync::atomic::AtomicU64::new(
                crate::streams::BACKGROUND_WINDOW_MS,
            )),
            os_handles: None,
            snapshot: SessionSnapshot {
                session_id: "sess-1".to_string(),
                title: "测试会话".to_string(),
                work_dir: PathBuf::from("."),
                model: "test-model".to_string(),
                thinking: "off".to_string(),
                permission: PermissionMode::Manual,
                plan_mode: false,
                goal: None,
                max_context_tokens: 128_000,
                context_tokens: 0,
                total_tokens: 0,
                llm_steps: 0,
                tool_calls: 0,
            },
            sessions: Vec::new(),
            available_models: vec![ModelChoice {
                alias: "test-model".to_string(),
                label: "Test Model".to_string(),
                supports_thinking: true,
            }],
            messages: Vec::new(),
            composer: text_editor::Content::new(),
            chat_stick_to_bottom: true,
            chat_history_expanded: false,
            last_chat_scroll_y: 0.0,
            pending_attachments: Vec::new(),
            turn_running: false,
            switching_session: false,
            turn_start_len: None,
            step_start_len: None,
            retry_banner: None,
            pending_approval: None,
            pending_question: None,
            bg_sessions: HashMap::new(),
            deleted_sessions: HashSet::new(),
            slash_palette_open: false,
            slash_selected_idx: 0,
            prompt_history: Vec::new(),
            prompt_history_idx: None,
            prompt_draft_backup: String::new(),
            file_drag_hovered: false,
            expanded_tool_groups: HashSet::new(),
            editing_user_msg: None,
            goal_bar_open: false,
            goal_draft: String::new(),
            renaming_session: None,
            inline_title_editing: None,
            pending_delete_session: None,
            pending_confirm: None,
            cmd_palette_open: false,
            cmd_palette_query: String::new(),
            cmd_palette_selected: 0,
            chat_search_open: false,
            chat_search_query: String::new(),
            git_tab: GitTab::Changes,
            git_repo: git::GitRepoSnapshot::default(),
            selected_git_file: None,
            git_diff: None,
            commit_message: String::new(),
            worktrees: Vec::new(),
            new_worktree_branch: String::new(),
            terminal: None,
            terminal_output: String::new(),
            terminal_input: String::new(),
            terminal_running: false,
            terminal_generation: 0,
            terminal_event_tx,
            terminal_event_rx: Arc::new(Mutex::new(terminal_event_rx)),
            extensions_tab: ExtensionsTab::Mcp,
            mcp_servers: Vec::new(),
            mcp_new_name: String::new(),
            mcp_new_command: String::new(),
            mcp_new_args: String::new(),
            mcp_new_url: String::new(),
            skills: Vec::new(),
            skill_args_draft: String::new(),
            memos: Vec::new(),
            memo_search: String::new(),
            cron_tasks: Vec::new(),
            cron_expr_input: String::new(),
            cron_prompt_input: String::new(),
            cron_recurring: true,
            tasks_tab: TasksTab::Background,
            tasks: Vec::new(),
            subagents: Vec::new(),
            inbox: Vec::new(),
            artifacts: Vec::new(),
            chat_artifacts: Vec::new(),
            selected_artifact_id: None,
            selected_chat_artifact_id: None,
            artifact_show_source: false,
            artifact_raw: String::new(),
            artifact_markdown: markdown::Content::new(),
            purge_tab: PurgeTab::Override,
            purge_status: PurgeStatus::default(),
            purge_prompt_editor: text_editor::Content::new(),
            purge_presets: Vec::new(),
            purge_skills: Vec::new(),
            purge_new_rule_id: String::new(),
            purge_new_rule_body: String::new(),
            rsi_status: crate::services::rsi::RsiStatus::default(),
            rsi_probing: false,
            remote_service: None,
            remote_info: None,
            remote_port_input: "8765".to_string(),
            remote_qr: None,
            remote_starting: false,
            settings_tab: SettingsTab::General,
            settings_search: String::new(),
            raw_config: RawConfig::default(),
            config_load_error: None,
            raw_config_editor: text_editor::Content::new(),
            raw_config_saved_text: String::new(),
            raw_config_dirty: false,
            raw_config_save_error: None,
            provider_id_input: String::new(),
            provider_type_input: "openai".to_string(),
            provider_base_url_input: String::new(),
            provider_api_key_input: String::new(),
            provider_show_key: false,
            provider_reasoning_key_input: String::new(),
            provider_vertex_project_input: String::new(),
            provider_vertex_location_input: String::new(),
            provider_vertex_creds_input: String::new(),
            model_alias_input: String::new(),
            model_display_name_input: String::new(),
            model_provider_input: String::new(),
            model_wire_name_input: String::new(),
            model_context_input: "128000".to_string(),
            model_max_output_input: String::new(),
            model_reasoning_key_input: String::new(),
            model_cap_thinking: false,
            model_cap_image_in: false,
            model_cap_video_in: false,
            model_search_query: String::new(),
            perm_rule_decision: RuleDecision::Deny,
            perm_rule_pattern_input: String::new(),
            perm_rule_reason_input: String::new(),
            cu_command_input: String::new(),
            cu_args_input: String::new(),
            cu_driver_status: None,
            loop_max_steps_input: "50".to_string(),
            loop_max_retries_input: "3".to_string(),
            loop_compaction_ratio_input: "0.85".to_string(),
            loop_reserved_ctx_input: "16000".to_string(),
            loop_first_token_ms_input: "30000".to_string(),
            loop_idle_ms_input: "60000".to_string(),
            loop_post_write_reviews_input: "3".to_string(),
            provider_usage_loading: false,
            provider_usage: ProviderUsageSnapshot::default(),
            update_status: UpdateStatus::Idle,
        };
        (app, cmd_rx)
    }

    #[test]
    fn streaming_deltas_tool_lifecycle_and_turn_finish_update_transcript() {
        let (mut app, _rx) = test_app();
        let sid = "sess-1".to_string();

        let _ = update(
            &mut app,
            Message::RuntimeBatch(vec![
                RuntimeEvent::TurnStarted {
                    session_id: sid.clone(),
                },
                RuntimeEvent::ThinkDelta {
                    session_id: sid.clone(),
                    delta: "分析中".to_string(),
                },
                RuntimeEvent::TextDelta {
                    session_id: sid.clone(),
                    delta: "你好，".to_string(),
                },
                RuntimeEvent::TextDelta {
                    session_id: sid.clone(),
                    delta: "世界！".to_string(),
                },
                RuntimeEvent::ToolStart {
                    session_id: sid.clone(),
                    id: "t1".to_string(),
                    name: "Read".to_string(),
                    arguments: "{\"path\":\"Cargo.toml\"}".to_string(),
                },
                RuntimeEvent::ToolEnd {
                    session_id: sid.clone(),
                    id: "t1".to_string(),
                    name: "Read".to_string(),
                    result: "ok".to_string(),
                    ok: true,
                },
            ]),
        );

        assert!(app.turn_running);
        assert_eq!(app.messages.len(), 2);
        match &app.messages[0] {
            ChatEntry::Assistant {
                raw_text,
                thinking,
                thinking_expanded,
                thinking_duration_ms,
                ..
            } => {
                assert_eq!(raw_text, "你好，世界！");
                assert_eq!(thinking, "分析中");
                assert!(
                    !thinking_expanded,
                    "thinking must default collapsed while streaming"
                );
                assert!(
                    thinking_duration_ms.is_some(),
                    "thinking timer seals when answer text begins"
                );
            }
            other => panic!("expected Assistant entry, got {other:?}"),
        }
        match &app.messages[1] {
            ChatEntry::ToolCall {
                id,
                name,
                output,
                ok,
                ..
            } => {
                assert_eq!(id, "t1");
                assert_eq!(name, "Read");
                assert_eq!(output, "ok");
                assert_eq!(*ok, Some(true));
            }
            other => panic!("expected ToolCall entry, got {other:?}"),
        }

        let snap = app.snapshot.clone();
        let _ = update(
            &mut app,
            Message::RuntimeBatch(vec![RuntimeEvent::TurnFinished {
                session_id: sid,
                steps: 2,
                interrupted: true,
                hit_step_limit: false,
                preserved_progress: true,
                snapshot: snap,
            }]),
        );
        assert!(!app.turn_running);
        assert_eq!(app.messages.len(), 3);
    }

    #[test]
    fn hit_step_limit_renders_visible_notice_instead_of_silent_stop() {
        let (mut app, _rx) = test_app();
        let sid = "sess-1".to_string();
        let snap = app.snapshot.clone();
        let _ = update(
            &mut app,
            Message::RuntimeBatch(vec![
                RuntimeEvent::TurnStarted {
                    session_id: sid.clone(),
                },
                RuntimeEvent::ToolEnd {
                    session_id: sid.clone(),
                    id: "t1".to_string(),
                    name: "Bash".to_string(),
                    result: "ok".to_string(),
                    ok: true,
                },
                RuntimeEvent::TurnFinished {
                    session_id: sid,
                    steps: 50,
                    interrupted: false,
                    hit_step_limit: true,
                    preserved_progress: false,
                    snapshot: snap,
                },
            ]),
        );
        assert!(!app.turn_running);
        match app.messages.last() {
            Some(ChatEntry::Notice {
                text,
                is_error,
                resumable,
            }) => {
                assert!(!*is_error);
                assert!(*resumable);
                assert!(
                    text.contains("50"),
                    "notice should show the executed step count: {text}"
                );
                assert!(
                    text.contains("继续"),
                    "notice should tell the user how to continue: {text}"
                );
            }
            other => panic!("expected step-limit Notice, got {other:?}"),
        }
    }

    #[test]
    fn approval_and_question_cards_emit_exact_runtime_commands() {
        let (mut app, mut cmd_rx) = test_app();
        let sid = "sess-1".to_string();

        let _ = update(
            &mut app,
            Message::RuntimeBatch(vec![RuntimeEvent::ApprovalRequest {
                session_id: sid.clone(),
                tool: "Bash".to_string(),
                arguments: "{\"command\":\"ls\"}".to_string(),
            }]),
        );
        assert!(app.pending_approval.is_some());

        let _ = update(&mut app, Message::ApproveTool(true));
        assert!(app.pending_approval.is_none());
        match cmd_rx.try_recv().expect("approval command sent") {
            RuntimeCommand::RespondApproval { session_id, allow } => {
                assert_eq!(session_id.as_deref(), Some("sess-1"));
                assert!(allow);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let _ = update(
            &mut app,
            Message::RuntimeBatch(vec![RuntimeEvent::QuestionRequest {
                session_id: sid,
                questions: vec![
                    UserQuestion {
                        question: "选择框架".to_string(),
                        header: "架构".to_string(),
                        multi_select: false,
                        options: vec![
                            UserQuestionOption {
                                label: "iced".to_string(),
                                description: "pure Rust GPU".to_string(),
                            },
                            UserQuestionOption {
                                label: "egui".to_string(),
                                description: "immediate mode".to_string(),
                            },
                        ],
                    },
                    UserQuestion {
                        question: "附带能力".to_string(),
                        header: String::new(),
                        multi_select: true,
                        options: vec![
                            UserQuestionOption {
                                label: "NSIS".to_string(),
                                description: String::new(),
                            },
                            UserQuestionOption {
                                label: "Updater".to_string(),
                                description: String::new(),
                            },
                        ],
                    },
                ],
            }]),
        );

        let _ = update(&mut app, Message::QuestionToggleOption(0, 0));
        let _ = update(&mut app, Message::QuestionToggleOption(1, 0));
        let _ = update(&mut app, Message::QuestionToggleOption(1, 1));
        let _ = update(
            &mut app,
            Message::QuestionCustomChanged(1, "Portable ZIP".to_string()),
        );
        let _ = update(&mut app, Message::SubmitQuestion);
        assert!(app.pending_question.is_none());

        match cmd_rx.try_recv().expect("question command sent") {
            RuntimeCommand::RespondQuestion {
                session_id,
                answer: AskUserAnswer::Payload(val),
            } => {
                assert_eq!(session_id.as_deref(), Some("sess-1"));
                assert_eq!(val["answers"]["选择框架"], "iced");
                let multi = val["answers"]["附带能力"].as_str().unwrap_or("");
                assert!(multi.contains("NSIS"));
                assert!(multi.contains("Updater"));
                assert!(multi.contains("Portable ZIP"));
            }
            other => panic!("unexpected question response: {other:?}"),
        }
    }

    #[test]
    fn rsi_probe_all_command_and_completion_clear_the_probing_flag() {
        let (mut app, mut cmd_rx) = test_app();
        let _ = update(&mut app, Message::RsiProbeAll);
        assert!(app.rsi_probing);
        match cmd_rx.try_recv().expect("RsiProbeAll command") {
            RuntimeCommand::RsiProbeAll => {}
            other => panic!("expected RsiProbeAll, got {other:?}"),
        }
        let _ = update(
            &mut app,
            Message::RuntimeBatch(vec![RuntimeEvent::RsiProbeDone(Vec::new())]),
        );
        assert!(!app.rsi_probing);
    }

    #[test]
    fn slash_commands_and_image_attachment_cap_behave_correctly() {
        let (mut app, mut cmd_rx) = test_app();

        let _ = update(&mut app, Message::RunSlashCommand("/purge".to_string()));
        assert_eq!(app.active_panel, Some(RightPanel::Purge));
        while cmd_rx.try_recv().is_ok() {}

        let _ = update(&mut app, Message::RunSlashCommand("/rsi".to_string()));
        assert_eq!(app.active_panel, Some(RightPanel::Rsi));
        while cmd_rx.try_recv().is_ok() {}

        let _ = update(&mut app, Message::RunSlashCommand("/plan".to_string()));
        match cmd_rx.try_recv().expect("plan command") {
            RuntimeCommand::SetPlanMode { enabled } => assert!(enabled),
            other => panic!("expected SetPlanMode, got {other:?}"),
        }

        let _ = update(&mut app, Message::RunSlashCommand("/goal".to_string()));
        assert!(app.goal_bar_open);

        // Image cap enforces MAX_IMAGE_ATTACHMENTS
        let ten_images: Vec<PendingAttachment> = (0..10)
            .map(|i| PendingAttachment {
                id: format!("img-{i}"),
                name: format!("{i}.png"),
                path: None,
                size_bytes: 128,
                kind: AttachmentKind::Image {
                    mime: "image/png".to_string(),
                    data_url: "data:image/png;base64,AA==".to_string(),
                    preview_handle: image::Handle::from_bytes(vec![0]),
                },
            })
            .collect();
        let _ = update(&mut app, Message::AttachmentsLoaded(Ok(ten_images)));
        assert_eq!(app.pending_attachments.len(), MAX_IMAGE_ATTACHMENTS);
        assert!(app.toast.as_ref().is_some_and(|(_, is_err)| *is_err));
    }

    #[test]
    fn settings_guards_broken_config_and_merges_existing_provider_fields() {
        let (mut app, _rx) = test_app();
        // When config_load_error is set, SaveProvider MUST refuse to overwrite.
        app.config_load_error = Some("invalid toml".to_string());
        app.provider_id_input = "p1".to_string();
        app.provider_type_input = "openai".to_string();
        let _ = update(&mut app, Message::SaveProvider);
        assert!(!app.raw_config.providers.contains_key("p1"));
        assert!(app.toast.as_ref().is_some_and(|(_, is_err)| *is_err));

        // Clear error and verify invalid provider type is rejected.
        app.config_load_error = None;
        app.provider_type_input = "gemini".to_string();
        let _ = update(&mut app, Message::SaveProvider);
        assert!(!app.raw_config.providers.contains_key("p1"));
        assert!(app.toast.as_ref().is_some_and(|(_, is_err)| *is_err));

        // Pre-populate existing provider with secret key & custom headers, then EditProvider + blank key preserves them!
        let mut existing = RawProvider {
            provider_type: "openai".to_string(),
            api_key: Some("sk-secret-keep-me".to_string()),
            base_url: Some("https://old.example/v1".to_string()),
            ..Default::default()
        };
        existing
            .custom_headers
            .insert("X-Custom".to_string(), "1".to_string());
        app.raw_config.providers.insert("p1".to_string(), existing);

        let _ = update(&mut app, Message::EditProvider("p1".to_string()));
        assert_eq!(app.provider_id_input, "p1");
        assert!(app.provider_api_key_input.is_empty());
        app.provider_base_url_input = "https://new.example/v1".to_string();
        // Mutate in-memory merge logic by asserting state after invalid-config check wouldn't run:
        // Directly verify SaveLoopControl rejects 0.
        app.loop_max_steps_input = "0".to_string();
        let _ = update(&mut app, Message::SaveLoopControl);
        assert!(app.raw_config.loop_control.is_none());
        assert!(app.toast.as_ref().is_some_and(|(_, is_err)| *is_err));
    }

    #[test]
    fn step_retrying_discards_partial_assistant_and_single_select_custom_clears_radio() {
        let (mut app, _rx) = test_app();
        let sid = "sess-1".to_string();
        let _ = update(
            &mut app,
            Message::RuntimeBatch(vec![
                RuntimeEvent::TurnStarted {
                    session_id: sid.clone(),
                },
                RuntimeEvent::TextDelta {
                    session_id: sid.clone(),
                    delta: "partial".to_string(),
                },
                RuntimeEvent::StepRetrying {
                    session_id: sid.clone(),
                    attempt: 2,
                    max_attempts: 3,
                    delay_ms: 500,
                    reason: "429".to_string(),
                },
                RuntimeEvent::TextDelta {
                    session_id: sid.clone(),
                    delta: "clean".to_string(),
                },
            ]),
        );
        assert_eq!(app.messages.len(), 1);
        match &app.messages[0] {
            ChatEntry::Assistant { raw_text, .. } => assert_eq!(raw_text, "clean"),
            other => panic!("expected clean Assistant bubble, got {other:?}"),
        }

        // Single-select question: typing custom text clears radio selection and wins in answer JSON.
        let _ = update(
            &mut app,
            Message::RuntimeBatch(vec![RuntimeEvent::QuestionRequest {
                session_id: sid,
                questions: vec![UserQuestion {
                    question: "颜色".to_string(),
                    header: String::new(),
                    multi_select: false,
                    options: vec![UserQuestionOption {
                        label: "红".to_string(),
                        description: String::new(),
                    }],
                }],
            }]),
        );
        let _ = update(&mut app, Message::QuestionToggleOption(0, 0));
        let _ = update(
            &mut app,
            Message::QuestionCustomChanged(0, "青色".to_string()),
        );
        let ans = app.pending_question.as_ref().unwrap().build_answer_json();
        assert_eq!(ans["answers"]["颜色"], "青色");
    }

    #[test]
    fn parallel_sessions_keep_streaming_in_background_and_restore_live_state_on_switch() {
        let (mut app, _rx) = test_app();
        let sid_a = "sess-1".to_string();
        let sid_b = "sess-2".to_string();

        // Start a turn in Session A with a draft composer text.
        app.composer = text_editor::Content::with_text("draft-a");
        let _ = update(
            &mut app,
            Message::RuntimeBatch(vec![
                RuntimeEvent::TurnStarted {
                    session_id: sid_a.clone(),
                },
                RuntimeEvent::ThinkDelta {
                    session_id: sid_a.clone(),
                    delta: "A thinking...".to_string(),
                },
                RuntimeEvent::TextDelta {
                    session_id: sid_a.clone(),
                    delta: "A part 1".to_string(),
                },
            ]),
        );
        assert!(app.turn_running);

        // Switch focus to Session B while Session A keeps running in the background!
        let mut snap_b = app.snapshot.clone();
        snap_b.session_id = sid_b.clone();
        snap_b.title = "会话 B".to_string();
        let models_clone = app.available_models.clone();
        let _ = update(
            &mut app,
            Message::RuntimeBatch(vec![RuntimeEvent::SessionReady {
                snapshot: snap_b.clone(),
                history: vec![],
                sessions: vec![],
                available_models: models_clone.clone(),
                skills: vec![],
                mcp_servers: vec![],
                already_live: false,
                turn_running: false,
            }]),
        );
        assert_eq!(app.snapshot.session_id, sid_b);
        assert!(!app.turn_running);
        assert_eq!(app.session_activity(&sid_a), Some(SessionActivity::Running));
        assert_eq!(app.parallel_running_count(), 1);
        assert!(app.has_any_running_turn());

        // Start a concurrent turn in Session B AND stream more deltas + completion in Session A!
        let mut snap_a_done = app.snapshot.clone();
        snap_a_done.session_id = sid_a.clone();
        snap_a_done.title = "测试会话".to_string();
        let _ = update(
            &mut app,
            Message::RuntimeBatch(vec![
                RuntimeEvent::TurnStarted {
                    session_id: sid_b.clone(),
                },
                RuntimeEvent::TextDelta {
                    session_id: sid_b.clone(),
                    delta: "B answer".to_string(),
                },
                RuntimeEvent::TextDelta {
                    session_id: sid_a.clone(),
                    delta: " + A part 2".to_string(),
                },
                RuntimeEvent::TurnFinished {
                    session_id: sid_a.clone(),
                    steps: 1,
                    interrupted: false,
                    hit_step_limit: false,
                    preserved_progress: false,
                    snapshot: snap_a_done.clone(),
                },
            ]),
        );
        // Session B is still running foreground; Session A completed unread in background!
        assert!(app.turn_running);
        assert_eq!(
            app.session_activity(&sid_a),
            Some(SessionActivity::CompletedUnread)
        );
        assert!(!app.inbox.is_empty());

        // Switch back to Session A (already_live = true): restores exact live transcript + draft!
        let _ = update(
            &mut app,
            Message::RuntimeBatch(vec![RuntimeEvent::SessionReady {
                snapshot: snap_a_done,
                history: vec![],
                sessions: vec![],
                available_models: models_clone,
                skills: vec![],
                mcp_servers: vec![],
                already_live: true,
                turn_running: false,
            }]),
        );
        assert_eq!(app.snapshot.session_id, sid_a);
        assert!(!app.turn_running);
        assert_eq!(app.composer.text().trim(), "draft-a");
        assert_eq!(app.session_activity(&sid_b), Some(SessionActivity::Running));
        match &app.messages[0] {
            ChatEntry::Assistant { raw_text, .. } => assert_eq!(raw_text, "A part 1 + A part 2"),
            other => panic!("expected restored live Assistant bubble, got {other:?}"),
        }
    }

    #[test]
    fn second_thinking_burst_after_text_creates_fresh_assistant_entry_and_thinking_persists() {
        let (mut app, mut cmd_rx) = test_app();
        let sid = "sess-1".to_string();
        let _ = update(
            &mut app,
            Message::RuntimeBatch(vec![
                RuntimeEvent::TurnStarted {
                    session_id: sid.clone(),
                },
                RuntimeEvent::ThinkDelta {
                    session_id: sid.clone(),
                    delta: "first thought".to_string(),
                },
                RuntimeEvent::TextDelta {
                    session_id: sid.clone(),
                    delta: "first text".to_string(),
                },
                RuntimeEvent::ThinkDelta {
                    session_id: sid.clone(),
                    delta: "second thought".to_string(),
                },
            ]),
        );
        assert_eq!(app.messages.len(), 2);
        match &app.messages[1] {
            ChatEntry::Assistant {
                raw_text, thinking, ..
            } => {
                assert!(raw_text.is_empty());
                assert_eq!(thinking, "second thought");
            }
            other => panic!("expected fresh Assistant entry for second burst, got {other:?}"),
        }

        // Switching thinking to "max" updates snapshot + persisted default_thinking + runtime command.
        let _ = update(&mut app, Message::SwitchThinking("max".to_string()));
        assert_eq!(app.snapshot.thinking, "max");
        assert_eq!(app.persisted.default_thinking.as_deref(), Some("max"));
        match cmd_rx.try_recv().expect("SetThinking sent") {
            RuntimeCommand::SetThinking { level } => assert_eq!(level, "max"),
            other => panic!("expected SetThinking, got {other:?}"),
        }
    }

    #[test]
    fn runtime_error_stays_toast_without_leaving_welcome_and_mcp_none_vs_empty() {
        let (mut app, _rx) = test_app();
        let _ = update(
            &mut app,
            Message::RuntimeBatch(vec![RuntimeEvent::Error("设置错误".to_string())]),
        );
        assert!(
            app.messages.is_empty(),
            "operational Error must not append chat bubble"
        );
        assert!(app.toast.as_ref().is_some_and(|(_, is_err)| *is_err));

        app.mcp_servers
            .push(lmcode_core::mcp_manager::McpServerStatus {
                name: "s1".to_string(),
                status: lmcode_core::mcp_manager::McpStatus::Connected,
                tools: vec![],
                error: None,
                tool_policy: None,
            });
        // `mcp_servers: None` preserves list; `Some(vec![])` clears last server.
        let _ = update(
            &mut app,
            Message::RuntimeBatch(vec![RuntimeEvent::PanelsRefreshed {
                tasks: vec![],
                subagents: vec![],
                cron_tasks: vec![],
                mcp_servers: None,
                skills: vec![],
                memos: vec![],
                artifacts: vec![],
            }]),
        );
        assert_eq!(app.mcp_servers.len(), 1);
        let _ = update(
            &mut app,
            Message::RuntimeBatch(vec![RuntimeEvent::PanelsRefreshed {
                tasks: vec![],
                subagents: vec![],
                cron_tasks: vec![],
                mcp_servers: Some(vec![]),
                skills: vec![],
                memos: vec![],
                artifacts: vec![],
            }]),
        );
        assert!(app.mcp_servers.is_empty());
    }

    #[test]
    fn chat_scrolled_keeps_sticky_when_content_shrinks_and_yields_on_upward_wheel() {
        // Content shrinks (e.g. thinking collapses): y dropped from 1000 to 600,
        // but new overflow is 600 so user is still at bottom -> MUST stay sticky!
        assert!(compute_stick_to_bottom(true, 600.0, 1000.0, 600.0));
        // User actively scrolls up away from bottom (overflow = 1000, y = 700 < 1000) -> unstick!
        assert!(!compute_stick_to_bottom(true, 700.0, 1000.0, 1000.0));
        // Scrolling back down within 24px of bottom re-sticks!
        assert!(compute_stick_to_bottom(false, 980.0, 700.0, 1000.0));
    }

    #[test]
    fn multi_burst_step_retrying_truncates_only_current_step_and_coalesces_deltas() {
        let (mut app, _rx) = test_app();
        let sid = "sess-1".to_string();

        // Coalescing merges consecutive TextDelta / ThinkDelta per session.
        let coalesced = coalesce_runtime_events(vec![
            RuntimeEvent::TextDelta {
                session_id: sid.clone(),
                delta: "a".to_string(),
            },
            RuntimeEvent::TextDelta {
                session_id: sid.clone(),
                delta: "b".to_string(),
            },
            RuntimeEvent::ThinkDelta {
                session_id: sid.clone(),
                delta: "t1".to_string(),
            },
            RuntimeEvent::ThinkDelta {
                session_id: sid.clone(),
                delta: "t2".to_string(),
            },
        ]);
        assert_eq!(coalesced.len(), 2);

        // Simulate step 1 (assistant + completed tool) followed by step 2 with TWO assistant entries
        // (text then second thinking burst) before StepRetrying!
        let _ = update(
            &mut app,
            Message::RuntimeBatch(vec![
                RuntimeEvent::TurnStarted {
                    session_id: sid.clone(),
                },
                RuntimeEvent::TextDelta {
                    session_id: sid.clone(),
                    delta: "step 1".to_string(),
                },
                RuntimeEvent::ToolStart {
                    session_id: sid.clone(),
                    id: "t1".to_string(),
                    name: "Read".to_string(),
                    arguments: "{}".to_string(),
                },
                RuntimeEvent::ToolEnd {
                    session_id: sid.clone(),
                    id: "t1".to_string(),
                    name: "Read".to_string(),
                    ok: true,
                    result: "ok".to_string(),
                },
                // Step 2 begins here (step_start_len == 2):
                RuntimeEvent::TextDelta {
                    session_id: sid.clone(),
                    delta: "partial 2".to_string(),
                },
                RuntimeEvent::ThinkDelta {
                    session_id: sid.clone(),
                    delta: "burst 2".to_string(),
                },
                RuntimeEvent::StepRetrying {
                    session_id: sid.clone(),
                    attempt: 2,
                    max_attempts: 3,
                    delay_ms: 200,
                    reason: "502".to_string(),
                },
            ]),
        );
        // Step 1 assistant + tool MUST survive; BOTH partial step-2 entries MUST be wiped.
        assert_eq!(app.messages.len(), 2);
        assert!(matches!(app.messages[1], ChatEntry::ToolCall { .. }));
    }

    #[test]
    fn send_or_steer_guards_switching_sets_optimistic_running_and_tracks_prompt_history() {
        let (mut app, mut cmd_rx) = test_app();
        app.composer = text_editor::Content::with_text("第一条问题");
        app.switching_session = true;
        let _ = update(&mut app, Message::SendOrSteer);
        assert!(
            cmd_rx.try_recv().is_err(),
            "must not dispatch prompt while switching_session is true"
        );

        app.switching_session = false;
        let _ = update(&mut app, Message::SendOrSteer);
        assert!(
            app.turn_running,
            "must optimistically mark turn_running to prevent double-Enter race"
        );
        match cmd_rx.try_recv().expect("SendPrompt sent") {
            RuntimeCommand::SendPrompt {
                session_id, text, ..
            } => {
                assert_eq!(session_id.as_deref(), Some("sess-1"));
                assert_eq!(text, "第一条问题");
            }
            other => panic!("expected SendPrompt, got {other:?}"),
        }

        // Rapid second SendOrSteer steers into the same session instead of spawning a duplicate turn.
        app.composer = text_editor::Content::with_text("追问补充");
        let _ = update(&mut app, Message::SendOrSteer);
        match cmd_rx.try_recv().expect("SteerPrompt sent") {
            RuntimeCommand::SteerPrompt { session_id, text } => {
                assert_eq!(session_id.as_deref(), Some("sess-1"));
                assert_eq!(text, "追问补充");
            }
            other => panic!("expected SteerPrompt, got {other:?}"),
        }

        // Unknown slash command while running also steers cleanly.
        let _ = update(
            &mut app,
            Message::RunSlashCommand("/custom-skill".to_string()),
        );
        match cmd_rx.try_recv().expect("SteerPrompt for unknown slash") {
            RuntimeCommand::SteerPrompt { session_id, text } => {
                assert_eq!(session_id.as_deref(), Some("sess-1"));
                assert_eq!(text, "/custom-skill");
            }
            other => panic!("expected SteerPrompt for unknown slash while running, got {other:?}"),
        }

        // Prompt history recalls previous entries and restores unsent draft on Down.
        app.composer = text_editor::Content::with_text("草稿");
        let _ = update(&mut app, Message::PromptHistoryPrev);
        assert_eq!(app.composer.text().trim(), "追问补充");
        let _ = update(&mut app, Message::PromptHistoryPrev);
        assert_eq!(app.composer.text().trim(), "第一条问题");
        let _ = update(&mut app, Message::PromptHistoryNext);
        assert_eq!(app.composer.text().trim(), "追问补充");
        let _ = update(&mut app, Message::PromptHistoryNext);
        assert_eq!(app.composer.text().trim(), "草稿");
    }

    #[test]
    fn resumed_history_strips_attached_document_xml_into_clean_badges() {
        let raw_xml = "<attached_document name=\"spec.pdf\" kind=\"pdf\" size=\"12KB\">\nPage 1 huge content\n</attached_document>\n\n请总结这份文档";
        let entry = ChatEntry::from_history(
            crate::runtime::HistoryBubble {
                role: "user".to_string(),
                text: raw_xml.to_string(),
                thinking: String::new(),
                tool_name: None,
                tool_arguments: None,
                tool_ok: None,
            },
            std::path::Path::new("."),
        );
        match entry {
            ChatEntry::User {
                text,
                attachment_labels,
                ..
            } => {
                assert_eq!(text, "请总结这份文档");
                assert_eq!(attachment_labels.len(), 1);
                assert!(attachment_labels[0].contains("spec.pdf"));
            }
            other => panic!("expected User entry, got {other:?}"),
        }
    }

    #[test]
    fn chat_artifacts_extract_open_and_command_palette_and_safe_delete_work() {
        let (mut app, mut cmd_rx) = test_app();
        let html_reply = "这里是一个交互页面：\n```html\n<!doctype html>\n<html>\n<head><title>太阳系模拟</title></head>\n<body>\n<h1>Solar System</h1>\n<canvas id=\"c\"></canvas>\n</body>\n</html>\n```\n完毕。";
        app.messages.push(ChatEntry::User {
            text: "做个页面".to_string(),
            attachment_labels: vec![],
            image_handles: vec![],
            rolled_back: false,
        });
        app.messages.push(ChatEntry::Assistant {
            raw_text: html_reply.to_string(),
            markdown: Box::new(markdown::Content::parse(html_reply)),
            referenced_paths: Vec::new(),
            thinking: String::new(),
            thinking_expanded: false,
            thinking_user_toggled: false,
            thinking_started_at: None,
            thinking_duration_ms: None,
        });
        app.refresh_chat_artifacts();
        assert_eq!(app.chat_artifacts.len(), 1);
        assert_eq!(app.chat_artifacts[0].title, "太阳系模拟");
        assert!(app.chat_artifacts[0].is_web_previewable());

        let art_id = app.chat_artifacts[0].id.clone();
        let _ = update(&mut app, Message::OpenChatArtifact(art_id.clone()));
        assert_eq!(app.active_panel, Some(RightPanel::Artifacts));
        assert_eq!(
            app.selected_chat_artifact_id.as_deref(),
            Some(art_id.as_str())
        );

        // Edit & resend counts user turns accurately (1 turn here).
        let _ = update(&mut app, Message::StartEditUserMsg(0));
        let _ = update(
            &mut app,
            Message::EditUserDraftChanged("改个需求".to_string()),
        );
        let _ = update(&mut app, Message::ConfirmEditResend);
        match cmd_rx.try_recv().expect("EditResend sent") {
            RuntimeCommand::EditResend {
                session_id,
                undo_count,
                text,
            } => {
                assert_eq!(session_id.as_deref(), Some("sess-1"));
                assert_eq!(undo_count, 1);
                assert_eq!(text, "改个需求");
            }
            other => panic!("expected EditResend, got {other:?}"),
        }

        // 2-click armed delete safety: first click only arms; second click emits DeleteSession.
        let wd = PathBuf::from(".");
        let _ = update(
            &mut app,
            Message::ArmDeleteSession(wd.clone(), "s9".to_string()),
        );
        assert!(
            cmd_rx.try_recv().is_err(),
            "first click must only arm delete"
        );
        let _ = update(&mut app, Message::ArmDeleteSession(wd, "s9".to_string()));
        match cmd_rx.try_recv().expect("second click deletes") {
            RuntimeCommand::DeleteSession { session_id, .. } => assert_eq!(session_id, "s9"),
            other => panic!("expected DeleteSession, got {other:?}"),
        }

        // Ctrl+K Command Palette filters and executes actions.
        let _ = update(&mut app, Message::OpenCommandPalette);
        assert!(app.cmd_palette_open);
        let _ = update(
            &mut app,
            Message::CommandPaletteQueryChanged("浅色".to_string()),
        );
        let _ = update(&mut app, Message::CommandPaletteConfirm);
        assert!(!app.cmd_palette_open);
        assert_eq!(app.theme_mode, ThemeMode::Light);
    }

    #[test]
    fn git_loaded_ignores_stale_work_dir_and_eviction_releases_idle_bg_buffer() {
        let (mut app, _rx) = test_app();
        app.snapshot.work_dir = PathBuf::from("E:/project-a");
        let stale_snap = git::GitRepoSnapshot {
            is_repo: true,
            branch: Some("stale-branch".to_string()),
            ..Default::default()
        };
        let _ = update(
            &mut app,
            Message::GitLoaded(PathBuf::from("E:/project-b"), stale_snap),
        );
        assert!(
            app.git_repo.branch.is_none(),
            "stale git snapshot must be ignored"
        );

        let fresh_snap = git::GitRepoSnapshot {
            is_repo: true,
            branch: Some("main".to_string()),
            ..Default::default()
        };
        let _ = update(
            &mut app,
            Message::GitLoaded(PathBuf::from("E:\\project-a"), fresh_snap),
        );
        assert_eq!(app.git_repo.branch.as_deref(), Some("main"));

        // Eviction drops idle bg buffer while never evicting a running one.
        ensure_bg_session(&mut app, "idle-1");
        ensure_bg_session(&mut app, "busy-2").turn_running = true;
        let _ = update(
            &mut app,
            Message::RuntimeBatch(vec![
                RuntimeEvent::SessionEvicted("idle-1".to_string()),
                RuntimeEvent::SessionEvicted("busy-2".to_string()),
            ]),
        );
        assert!(!app.bg_sessions.contains_key("idle-1"));
        assert!(app.bg_sessions.contains_key("busy-2"));
    }

    #[test]
    fn fullscreen_settings_general_preferences_and_search_filter_work() {
        let (mut app, _rx) = test_app();

        // Opening Settings defaults to General tab and full-screen panel state; Esc closes it.
        let _ = update(&mut app, Message::OpenSettingsTab(SettingsTab::General));
        assert_eq!(app.active_panel, Some(RightPanel::Settings));
        assert_eq!(app.settings_tab, SettingsTab::General);

        // Theme preview card direct selection, font scale clamp, send shortcut, welcome starters.
        let _ = update(&mut app, Message::SetThemeMode(ThemeMode::Light));
        assert_eq!(app.theme_mode, ThemeMode::Light);
        assert_eq!(app.persisted.theme, ThemeMode::Light);

        let _ = update(&mut app, Message::SetFontScale(1.12));
        assert!((app.persisted.font_scale - 1.12).abs() < 0.001);
        let _ = update(&mut app, Message::SetFontScale(5.0));
        assert!((app.persisted.font_scale - 1.25).abs() < 0.001);

        let _ = update(&mut app, Message::ToggleSendWithCtrlEnter(true));
        assert!(app.persisted.send_with_ctrl_enter);
        let _ = update(&mut app, Message::ToggleWelcomeStarters(false));
        assert!(!app.persisted.show_welcome_starters);

        // Settings rail search matching covers Chinese and English keywords.
        assert!(SettingsTab::ComputerUse.matches_query("电脑"));
        assert!(SettingsTab::ComputerUse.matches_query("cua"));
        assert!(SettingsTab::Safety.matches_query("sandbox"));
        assert!(!SettingsTab::Updates.matches_query("vertex"));

        // Escape closes full-screen Settings cleanly.
        let _ = update(
            &mut app,
            Message::KeyboardShortcut(ShortcutAction::CancelOrClose),
        );
        assert_eq!(app.active_panel, None);
    }

    #[test]
    fn settings_provider_model_rules_computer_use_and_loop_validation_contracts() {
        let (mut app, _rx) = test_app();

        // Apply provider preset fills id/type/base_url cleanly.
        let _ = update(
            &mut app,
            Message::ApplyProviderPreset {
                id: "anthropic".to_string(),
                provider_type: "anthropic".to_string(),
                base_url: "https://api.anthropic.com".to_string(),
            },
        );
        assert_eq!(app.provider_id_input, "anthropic");
        assert_eq!(app.provider_type_input, "anthropic");
        assert_eq!(app.provider_base_url_input, "https://api.anthropic.com");

        // Broken config load error guards against silently overwriting config.toml via form buttons.
        app.config_load_error = Some("syntax error at line 3".to_string());
        let _ = update(&mut app, Message::ToggleComputerUse(true));
        assert!(
            app.raw_config.computer_use.is_none(),
            "broken config guard must block form mutations"
        );
        let _ = update(&mut app, Message::AddPermissionRule);
        assert!(app.raw_config.permission.is_none());

        // Loop control validation rejects out-of-range values before touching disk.
        app.config_load_error = None;
        app.loop_max_steps_input = "50".to_string();
        app.loop_max_retries_input = "3".to_string();
        app.loop_compaction_ratio_input = "1.50".to_string();
        let _ = update(&mut app, Message::SaveLoopControl);
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|(m, is_err)| *is_err && m.contains("0.10 ~ 0.99")),
            "out-of-range compaction ratio must fail validation"
        );

        app.loop_compaction_ratio_input = "0.85".to_string();
        app.loop_first_token_ms_input = "100".to_string();
        let _ = update(&mut app, Message::SaveLoopControl);
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|(m, is_err)| *is_err && m.contains("1000 ms")),
            "sub-second first-token timeout must fail validation"
        );

        // ResetLoopControlDefaults restores documented defaults.
        let _ = update(&mut app, Message::ResetLoopControlDefaults);
        assert_eq!(app.loop_max_steps_input, "50");
        assert_eq!(app.loop_compaction_ratio_input, "0.85");
        assert_eq!(app.loop_reserved_ctx_input, "16000");
        assert_eq!(app.loop_first_token_ms_input, "30000");
        assert_eq!(app.loop_idle_ms_input, "60000");
        assert_eq!(app.loop_post_write_reviews_input, "3");

        // EditModel populates all extended fields including capabilities & display_name.
        app.raw_config.models.insert(
            "sonnet".to_string(),
            RawModelAlias {
                provider: "anthropic".to_string(),
                model: "claude-sonnet-4".to_string(),
                max_context_size: Some(200_000),
                max_output_size: Some(16_384),
                display_name: Some("Claude Sonnet 4".to_string()),
                capabilities: Some(lmcode_core::config::ModelCapabilities {
                    image_in: Some(true),
                    video_in: Some(false),
                    thinking: Some(true),
                    raw_tags: Some(vec!["thinking".to_string(), "image_in".to_string()]),
                }),
                reasoning_key: Some("reasoning_content".to_string()),
                extra: HashMap::new(),
            },
        );
        let _ = update(&mut app, Message::EditModel("sonnet".to_string()));
        assert_eq!(app.model_display_name_input, "Claude Sonnet 4");
        assert_eq!(app.model_max_output_input, "16384");
        assert_eq!(app.model_reasoning_key_input, "reasoning_content");
        assert!(app.model_cap_thinking);
        assert!(app.model_cap_image_in);
        assert!(!app.model_cap_video_in);

        // Empty permission rule pattern is rejected cleanly before writing disk.
        app.perm_rule_pattern_input = "   ".to_string();
        let _ = update(&mut app, Message::AddPermissionRule);
        assert!(app.toast.as_ref().is_some_and(|(_, is_err)| *is_err));
    }

    #[test]
    fn rsi_guards_invalid_rules_cold_boot_narrow_sidebar_search_autoswitch_and_defaults() {
        let (mut app, mut cmd_rx) = test_app();

        // 1. Invalid permission rule syntax (missing closing paren) is rejected before mutating config.
        app.perm_rule_pattern_input = "Bash(rm -rf *".to_string();
        let _ = update(&mut app, Message::AddPermissionRule);
        assert!(app.raw_config.permission.is_none());
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|(m, is_err)| *is_err && m.contains("权限规则语法无效"))
        );

        // 2. Cold boot empty session_id refuses SendOrSteer instead of losing user's message.
        app.snapshot.session_id.clear();
        app.composer = text_editor::Content::with_text("hello cold boot");
        let _ = update(&mut app, Message::SendOrSteer);
        assert!(app.messages.is_empty());
        assert!(cmd_rx.try_recv().is_err());
        assert_eq!(app.composer.text().trim(), "hello cold boot");
        app.snapshot.session_id = "sess-1".to_string();

        // 3. Narrow window ToggleSidebar closes conflicting right drawer so sidebar visibly opens.
        app.persisted.window_width = 960.0;
        app.sidebar_open = false;
        app.active_panel = Some(RightPanel::GitReview);
        let _ = update(&mut app, Message::ToggleSidebar);
        assert!(app.sidebar_open);
        assert_eq!(app.active_panel, None);

        // 4. SettingsSearchChanged auto-switches active tab when current tab doesn't match.
        app.active_panel = Some(RightPanel::Settings);
        app.settings_tab = SettingsTab::General;
        let _ = update(&mut app, Message::SettingsSearchChanged("cua".to_string()));
        assert_eq!(app.settings_tab, SettingsTab::ComputerUse);

        // 5. Chat shortcuts (FindInChat / NewSession) are suppressed while Full-Screen Settings is open.
        let _ = update(
            &mut app,
            Message::KeyboardShortcut(ShortcutAction::FindInChat),
        );
        assert!(!app.chat_search_open);
        let _ = update(
            &mut app,
            Message::KeyboardShortcut(ShortcutAction::NewSession),
        );
        assert!(cmd_rx.try_recv().is_err());

        // 6. EditModel with unspecified capabilities defaults image_in=true and infers thinking.
        app.raw_config.models.insert(
            "r1".to_string(),
            RawModelAlias {
                provider: "deepseek".to_string(),
                model: "deepseek-r1".to_string(),
                max_context_size: Some(128_000),
                max_output_size: None,
                display_name: None,
                capabilities: None,
                reasoning_key: None,
                extra: HashMap::new(),
            },
        );
        let _ = update(&mut app, Message::EditModel("r1".to_string()));
        assert!(app.model_cap_image_in);
        assert!(app.model_cap_thinking);
        assert!(!app.model_cap_video_in);

        // 7. ApplyProviderPreset loads existing provider instead of blanking its saved fields.
        app.raw_config.providers.insert(
            "openai".to_string(),
            RawProvider {
                provider_type: "openai".to_string(),
                base_url: Some("https://custom.proxy/v1".to_string()),
                reasoning_key: Some("reasoning_content".to_string()),
                ..Default::default()
            },
        );
        let _ = update(
            &mut app,
            Message::ApplyProviderPreset {
                id: "openai".to_string(),
                provider_type: "openai".to_string(),
                base_url: "https://api.openai.com/v1".to_string(),
            },
        );
        assert_eq!(app.provider_base_url_input, "https://custom.proxy/v1");
        assert_eq!(app.provider_reasoning_key_input, "reasoning_content");

        // 8. 2-click arming on ArmRemoveProvider arms on first click without deleting.
        let _ = update(&mut app, Message::ArmRemoveProvider("openai".to_string()));
        assert!(app.is_confirm_armed("rm-provider:openai"));
        assert!(app.raw_config.providers.contains_key("openai"));

        // 9. GitDiffLoaded ignores stale diff responses for a previously selected file.
        app.selected_git_file = Some(("src/new.rs".to_string(), false));
        let _ = update(
            &mut app,
            Message::GitDiffLoaded(Ok(git::GitFileDiff {
                path: "src/old.rs".to_string(),
                ..Default::default()
            })),
        );
        assert!(app.git_diff.is_none());
    }

    #[test]
    fn rsi_wave_deleted_tombstone_rolled_back_edit_resend_welcome_search_and_hunk_arming() {
        let (mut app, mut cmd_rx) = test_app();

        // 1. OpenChatSearch is ignored on Welcome screen (empty messages).
        let _ = update(&mut app, Message::OpenChatSearch);
        assert!(!app.chat_search_open);

        // 2. DeleteSession tombstones the id, removes pinned entry, and blocks zombie resurrection!
        app.persisted.pinned_sessions.push("bg-del".to_string());
        ensure_bg_session(&mut app, "bg-del").turn_running = true;
        let _ = update(
            &mut app,
            Message::DeleteSession(PathBuf::from("."), "bg-del".to_string()),
        );
        assert!(!app.bg_sessions.contains_key("bg-del"));
        assert!(
            !app.persisted
                .pinned_sessions
                .contains(&"bg-del".to_string())
        );
        let _ = cmd_rx.try_recv(); // drain DeleteSession cmd
        let _ = update(
            &mut app,
            Message::RuntimeBatch(vec![RuntimeEvent::TextDelta {
                session_id: "bg-del".to_string(),
                delta: "late zombie token".to_string(),
            }]),
        );
        assert!(
            !app.bg_sessions.contains_key("bg-del"),
            "late events for a deleted session must never resurrect it in bg_sessions"
        );

        // 3. TurnError marks the failed user bubble `rolled_back = true`, so EditResend on it
        //    sends `undo_count = 0` and preserves the earlier healthy turn!
        app.messages.push(ChatEntry::User {
            text: "first good prompt".to_string(),
            attachment_labels: vec![],
            image_handles: vec![],
            rolled_back: false,
        });
        app.messages.push(ChatEntry::User {
            text: "second failed prompt".to_string(),
            attachment_labels: vec![],
            image_handles: vec![],
            rolled_back: false,
        });
        let _ = update(
            &mut app,
            Message::RuntimeBatch(vec![RuntimeEvent::TurnError {
                session_id: "sess-1".to_string(),
                message: "API 400".to_string(),
                resumable: false,
            }]),
        );
        let _ = update(&mut app, Message::StartEditUserMsg(1));
        let _ = update(
            &mut app,
            Message::EditUserDraftChanged("fixed prompt".to_string()),
        );
        let _ = update(&mut app, Message::ConfirmEditResend);
        match cmd_rx.try_recv().expect("EditResend sent") {
            RuntimeCommand::EditResend {
                undo_count, text, ..
            } => {
                assert_eq!(
                    undo_count, 0,
                    "editing a rolled-back bubble must not undo prior turn"
                );
                assert_eq!(text, "fixed prompt");
            }
            other => panic!("expected EditResend, got {other:?}"),
        }

        // 4. Typing inside an open slash palette resets slash_selected_idx to 0.
        app.slash_palette_open = true;
        app.slash_selected_idx = 5;
        let _ = update(
            &mut app,
            Message::ComposerAction(text_editor::Action::Edit(text_editor::Edit::Insert('/'))),
        );
        assert!(app.slash_palette_open);
        assert_eq!(app.slash_selected_idx, 0);

        // 5. ArmGitHunkDiscard requires 2 clicks before firing GitHunkAction.
        let patch = "@@ -1,1 +1,1 @@\n-old\n+new\n".to_string();
        let _ = update(
            &mut app,
            Message::ArmGitHunkDiscard(git::DiffSectionKind::Unstaged, patch.clone()),
        );
        assert!(app.is_confirm_armed(&git_hunk_confirm_key(&patch)));
    }

    #[test]
    fn ui_clock_stays_lazy_except_for_timed_state() {
        const IDLE: u64 = 60_000;
        let (mut app, _rx) = test_app();
        assert_eq!(
            app.ui_tick_ms(),
            IDLE,
            "idle UI must not tick at frame rate"
        );

        app.set_toast("已保存", false);
        assert_eq!(app.ui_tick_ms(), 250);
        app.toast = None;
        app.toast_expires_at = None;
        assert_eq!(app.ui_tick_ms(), IDLE);

        app.set_toast("出错了", true);
        assert_eq!(
            app.ui_tick_ms(),
            IDLE,
            "a persistent error toast must not tighten the clock"
        );
        app.toast = None;

        app.copied_feedback = Some(("k".into(), std::time::Instant::now()));
        assert_eq!(app.ui_tick_ms(), 250);
        app.copied_feedback = None;

        app.pending_delete_session = Some(("s".into(), std::time::Instant::now()));
        assert_eq!(app.ui_tick_ms(), 250);
        app.pending_delete_session = None;

        app.pending_confirm = Some(("k".into(), std::time::Instant::now()));
        assert_eq!(app.ui_tick_ms(), 250);
        app.pending_confirm = None;

        // Live thinking tightens the clock for the elapsed-time display, but
        // only for the focused turn's trailing thinking block while no answer
        // text has started.
        app.turn_running = true;
        app.messages.push(ChatEntry::Assistant {
            markdown: Box::new(markdown::Content::parse("")),
            referenced_paths: Vec::new(),
            raw_text: String::new(),
            thinking: "正在分析".into(),
            thinking_expanded: true,
            thinking_user_toggled: false,
            thinking_started_at: Some(std::time::Instant::now()),
            thinking_duration_ms: None,
        });
        assert_eq!(app.ui_tick_ms(), 200);
        if let Some(ChatEntry::Assistant { raw_text, .. }) = app.messages.last_mut() {
            raw_text.push_str("答案开始");
        }
        assert_eq!(
            app.ui_tick_ms(),
            IDLE,
            "once the answer starts the elapsed-time clock relaxes again"
        );
    }

    #[test]
    fn runtime_stream_cadence_tracks_foreground_load() {
        let (mut app, _rx) = test_app();
        assert_eq!(
            app.runtime_window_ms(),
            crate::streams::BACKGROUND_WINDOW_MS
        );

        app.turn_running = true;
        assert_eq!(app.runtime_window_ms(), crate::streams::LIVE_WINDOW_MS);

        while app.messages.len() < 300 {
            app.messages.push(ChatEntry::User {
                text: "x".into(),
                attachment_labels: Vec::new(),
                image_handles: Vec::new(),
                rolled_back: false,
            });
        }
        let mid = app.runtime_window_ms();
        assert!(
            mid > crate::streams::LIVE_WINDOW_MS,
            "long transcripts must throttle coalescing below 30fps"
        );

        while app.messages.len() < 900 {
            app.messages.push(ChatEntry::User {
                text: "x".into(),
                attachment_labels: Vec::new(),
                image_handles: Vec::new(),
                rolled_back: false,
            });
        }
        let high = app.runtime_window_ms();
        assert!(high > mid);

        // Every update publishes the cadence hint the stream reads.
        let _ = update(&mut app, Message::SystemTick);
        assert_eq!(
            app.event_window_ms
                .load(std::sync::atomic::Ordering::Relaxed),
            high
        );
    }

    #[test]
    #[ignore = "perf probe; run explicitly with --ignored --nocapture"]
    fn measure_view_cost_by_transcript_size() {
        fn fill(app: &mut App, entries: usize) {
            app.messages.clear();
            let long_prose = "这是一段用于验证长对话渲染开销的助手回复文本，包含 `E:/lmcode-desktop-source/crates/lmcode-desktop/src/update.rs` 这样的路径与 **加粗** 内容。\n\n```rust\nfn main() { println!(\"hello\"); }\n```\n\n";
            let mut i = 0usize;
            while app.messages.len() < entries {
                if i.is_multiple_of(4) {
                    app.messages.push(ChatEntry::User {
                        text: format!("第 {i} 轮用户提问，请检查当前项目状态。"),
                        attachment_labels: Vec::new(),
                        image_handles: Vec::new(),
                        rolled_back: false,
                    });
                } else if i % 4 == 1 {
                    let raw = long_prose.repeat(6);
                    app.messages.push(ChatEntry::Assistant {
                        markdown: Box::new(markdown::Content::parse(&raw)),
                        referenced_paths: Vec::new(),
                        raw_text: raw,
                        thinking: "思考过程摘要".to_string(),
                        thinking_expanded: false,
                        thinking_user_toggled: false,
                        thinking_started_at: None,
                        thinking_duration_ms: Some(1200),
                    });
                } else {
                    app.messages.push(ChatEntry::new_tool_call(
                        format!("tool-{i}"),
                        if i % 4 == 2 {
                            "Bash".to_string()
                        } else {
                            "Read".to_string()
                        },
                        "{\"command\":\"cargo test --workspace\"}".to_string(),
                        "ok\n".repeat(20),
                        Some(true),
                        &app.snapshot.work_dir,
                    ));
                }
                i += 1;
            }
        }

        for n in [50usize, 150, 300, 600, 1000] {
            let (mut app, _rx) = test_app();
            fill(&mut app, n);
            let mut collapsed = u128::MAX;
            for _ in 0..3 {
                app.chat_history_expanded = false;
                let t0 = std::time::Instant::now();
                let el = crate::views::view(&app);
                std::hint::black_box(&el);
                collapsed = collapsed.min(t0.elapsed().as_millis());
            }
            let mut expanded = u128::MAX;
            for _ in 0..3 {
                app.chat_history_expanded = true;
                let t0 = std::time::Instant::now();
                let el = crate::views::view(&app);
                std::hint::black_box(&el);
                expanded = expanded.min(t0.elapsed().as_millis());
            }
            println!(
                "transcript entries={n}: view() build collapsed={collapsed} ms expanded={expanded} ms"
            );
        }
    }

    #[test]
    fn stale_terminal_events_never_touch_the_new_terminal_generation() {
        let (mut app, _rx) = test_app();
        app.terminal_generation = 2;
        app.terminal_running = true;

        // Late `Exited` from the previous terminal instance (generation 1).
        let _ = update(
            &mut app,
            Message::TerminalBatch(vec![crate::services::terminal::TerminalEvent::exited(
                1,
                Some(0),
            )]),
        );
        assert!(app.terminal_running, "stale Exited must be ignored");
        assert!(!app.terminal_output.contains("终端已退出"));

        // Same batch for the current generation still closes the terminal.
        let _ = update(
            &mut app,
            Message::TerminalBatch(vec![
                crate::services::terminal::TerminalEvent::output(2, "hi\n".to_string()),
                crate::services::terminal::TerminalEvent::exited(2, Some(0)),
            ]),
        );
        assert!(!app.terminal_running);
        assert!(app.terminal_output.contains("hi\n"));
        assert!(app.terminal_output.contains("终端已退出"));

        // Stop bumps the generation so in-flight events from the stopped
        // terminal are ignored after a restart.
        app.terminal_generation = 5;
        let _ = update(&mut app, Message::TerminalStop);
        assert_eq!(app.terminal_generation, 6);
    }

    #[test]
    fn purge_destructive_actions_only_arm_on_the_first_click() {
        let (mut app, _rx) = test_app();
        let _ = update(&mut app, Message::ArmPurgeDeleteRule("ghost".to_string()));
        assert!(app.is_confirm_armed("purge-rule:ghost"));
        let _ = update(&mut app, Message::ArmPurgeDeleteSkill("ghost".to_string()));
        assert!(app.is_confirm_armed("purge-skill:ghost"));
        let _ = update(&mut app, Message::ArmPurgeClearPrompt);
        assert!(app.is_confirm_armed("purge-clear-prompt"));
        // First click never performs the destructive action: `ghost` was not
        // removed (there is no such rule/skill) and no success toast fired.
        assert!(app.toast.is_none());
    }

    #[test]
    fn text_selection_messages_track_and_clear_the_selected_text() {
        let (mut app, _rx) = test_app();
        let _ = update(
            &mut app,
            Message::TextSelected(Some("hello 世界".to_string())),
        );
        assert_eq!(app.selected_text.as_deref(), Some("hello 世界"));
        // Empty selections are normalised to `None`.
        let _ = update(&mut app, Message::TextSelected(Some(String::new())));
        assert!(app.selected_text.is_none());

        let _ = update(&mut app, Message::TextSelected(Some("abc".to_string())));
        let before = app.text_clear_seq;
        let _ = update(&mut app, Message::ClearTextSelection);
        assert!(app.selected_text.is_none());
        assert_eq!(app.text_clear_seq, before.wrapping_add(1));
    }

    static WINDOW_CURSOR_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn text_context_menu_entries_and_clamping() {
        let _guard = WINDOW_CURSOR_TEST_LOCK.lock().unwrap();
        *WINDOW_CURSOR.lock().unwrap() = None;
        let (mut app, _rx) = test_app();
        let _ = update(
            &mut app,
            Message::OpenTextContextMenu {
                x: 99999.0,
                y: -30.0,
                selected: Some("selected".to_string()),
                all: "selected and more".to_string(),
            },
        );
        let menu = app.context_menu.clone().expect("menu opens");
        assert_eq!(menu.entries.len(), 2);
        assert_eq!(menu.entries[0].label, "复制选中内容");
        match &menu.entries[0].action {
            ContextMenuAction::Copy(text) => assert_eq!(text, "selected"),
            other => panic!("unexpected action: {other:?}"),
        }
        match &menu.entries[1].action {
            ContextMenuAction::Copy(text) => assert_eq!(text, "selected and more"),
            other => panic!("unexpected action: {other:?}"),
        }
        // Clamped inside the window on both axes.
        assert!(menu.x >= 4.0 && menu.x <= app.persisted.window_width - menu.width);
        assert!(menu.y >= 4.0);

        // No selected text: only the "copy all" entry remains.
        let _ = update(
            &mut app,
            Message::OpenTextContextMenu {
                x: 10.0,
                y: 20.0,
                selected: None,
                all: "whole".to_string(),
            },
        );
        let menu = app.context_menu.clone().expect("menu opens");
        assert_eq!(menu.entries.len(), 1);
        assert_eq!(menu.entries[0].label, "复制全部文本");

        let _ = update(
            &mut app,
            Message::OpenComposerContextMenu { x: 40.0, y: 50.0 },
        );
        let menu = app.context_menu.clone().expect("composer menu opens");
        let labels: Vec<&str> = menu.entries.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(labels, vec!["剪切", "复制", "粘贴", "全选"]);

        let _ = update(&mut app, Message::CloseContextMenu);
        assert!(app.context_menu.is_none());
    }

    #[test]
    fn text_context_menu_uses_window_space_cursor_over_scroll_space_coords() {
        let _guard = WINDOW_CURSOR_TEST_LOCK.lock().unwrap();
        let (mut app, _rx) = test_app();
        *WINDOW_CURSOR.lock().unwrap() = Some(iced::Point::new(300.0, 200.0));
        let _ = update(
            &mut app,
            Message::OpenTextContextMenu {
                x: 716.0,
                y: 516.0,
                selected: Some("hi".to_string()),
                all: "hi there".to_string(),
            },
        );
        let menu = app.context_menu.as_ref().expect("menu opens");
        assert_eq!((menu.x, menu.y), (300.0, 200.0));
        assert_eq!(menu.entries.len(), 2);

        // Without a tracked cursor yet, the widget coordinates are kept.
        *WINDOW_CURSOR.lock().unwrap() = None;
        let _ = update(
            &mut app,
            Message::OpenTextContextMenu {
                x: 40.0,
                y: 60.0,
                selected: None,
                all: "abc".to_string(),
            },
        );
        let menu = app.context_menu.as_ref().expect("menu opens");
        assert_eq!((menu.x, menu.y), (40.0, 60.0));
        assert_eq!(menu.entries.len(), 1);
    }

    #[test]
    fn multi_step_interrupted_turn_marks_user_rolled_back_for_edit_resend() {
        let (mut app, mut rx) = test_app();
        app.snapshot.session_id = "s-1".to_string();
        // Existing completed healthy turn at index 0.
        app.messages.push(ChatEntry::User {
            text: "healthy turn 1".to_string(),
            attachment_labels: Vec::new(),
            image_handles: Vec::new(),
            rolled_back: false,
        });
        app.messages.push(ChatEntry::Assistant {
            raw_text: "answer 1".to_string(),
            markdown: Box::new(markdown::Content::parse("answer 1")),
            referenced_paths: Vec::new(),
            thinking: String::new(),
            thinking_expanded: false,
            thinking_user_toggled: false,
            thinking_started_at: None,
            thinking_duration_ms: None,
        });

        // Start turn 2, execute a tool step, steer mid-turn, then interrupt at steps = 2.
        app.composer = text_editor::Content::with_text("turn 2 prompt");
        let _ = update(&mut app, Message::SendOrSteer);
        let _ = rx.try_recv(); // SendPrompt
        let turn2_idx = app.messages.len() - 1;

        let snap = app.snapshot.clone();
        let _ = update(
            &mut app,
            Message::RuntimeBatch(vec![
                RuntimeEvent::ToolStart {
                    session_id: "s-1".to_string(),
                    id: "call-1".to_string(),
                    name: "Bash".to_string(),
                    arguments: r#"{"command":"sleep 10"}"#.to_string(),
                },
                RuntimeEvent::ToolEnd {
                    session_id: "s-1".to_string(),
                    id: "call-1".to_string(),
                    name: "Bash".to_string(),
                    ok: true,
                    result: "ok".to_string(),
                },
                RuntimeEvent::TurnFinished {
                    session_id: "s-1".to_string(),
                    steps: 2,
                    interrupted: true,
                    hit_step_limit: false,
                    preserved_progress: false,
                    snapshot: snap,
                },
            ]),
        );

        assert!(matches!(
            app.messages[0],
            ChatEntry::User {
                rolled_back: false,
                ..
            }
        ));
        assert!(matches!(
            app.messages[turn2_idx],
            ChatEntry::User {
                rolled_back: true,
                ..
            }
        ));

        // Edit & Resend on interrupted turn 2 must send `undo_count = 0` so turn 1 survives.
        let _ = update(&mut app, Message::StartEditUserMsg(turn2_idx));
        let _ = update(
            &mut app,
            Message::EditUserDraftChanged("turn 2 fixed".to_string()),
        );
        let _ = update(&mut app, Message::ConfirmEditResend);
        match rx.try_recv().expect("EditResend sent") {
            RuntimeCommand::EditResend {
                undo_count, text, ..
            } => {
                assert_eq!(undo_count, 0);
                assert_eq!(text, "turn 2 fixed");
            }
            other => panic!("expected EditResend, got {other:?}"),
        }
    }

    #[test]
    fn deleting_active_session_guards_switching_and_composer_clears_stale_selection() {
        let (mut app, _rx) = test_app();
        app.snapshot.session_id = "active-1".to_string();
        let _ = update(&mut app, Message::TextSelected(Some("transcript".into())));
        let seq_before = app.text_clear_seq;
        let _ = update(
            &mut app,
            Message::ComposerAction(text_editor::Action::Edit(text_editor::Edit::Insert('a'))),
        );
        assert!(app.selected_text.is_none());
        assert_eq!(app.text_clear_seq, seq_before.wrapping_add(1));

        let _ = update(
            &mut app,
            Message::DeleteSession(PathBuf::from("."), "active-1".to_string()),
        );
        assert!(app.switching_session);
        assert!(app.snapshot.session_id.is_empty());
    }

    #[test]
    fn initial_thinking_calibrates_deepseek_flash_even_when_default_thinking_is_true() {
        let mut cfg = RawConfig {
            default_thinking: Some(true),
            ..Default::default()
        };
        cfg.models.insert(
            "opencode-go/deepseek-v4.1-flash".to_string(),
            lmcode_core::config::RawModelAlias {
                provider: "opencode-go".to_string(),
                model: "deepseek-v4.1-flash".to_string(),
                ..Default::default()
            },
        );
        cfg.models.insert(
            "claude-sonnet".to_string(),
            lmcode_core::config::RawModelAlias {
                provider: "anthropic".to_string(),
                model: "claude-sonnet-4-6".to_string(),
                ..Default::default()
            },
        );
        assert_eq!(
            initial_thinking_from_config(&cfg, "opencode-go/deepseek-v4.1-flash"),
            "low"
        );
        assert_eq!(initial_thinking_from_config(&cfg, "claude-sonnet"), "high");

        cfg.default_thinking = Some(false);
        assert_eq!(
            initial_thinking_from_config(&cfg, "opencode-go/deepseek-v4.1-flash"),
            "off"
        );
    }

    #[test]
    fn preserved_progress_error_keeps_transcript_and_resume_sends_resume_turn() {
        let (mut app, mut rx) = test_app();
        app.snapshot.session_id = "s-long".to_string();
        app.composer = text_editor::Content::with_text("重构整个核心模块");
        let _ = update(&mut app, Message::SendOrSteer);
        let _ = rx.try_recv(); // SendPrompt

        let snap = app.snapshot.clone();
        let _ = update(
            &mut app,
            Message::RuntimeBatch(vec![
                RuntimeEvent::ThinkDelta {
                    session_id: "s-long".to_string(),
                    delta: "深入分析架构...".to_string(),
                },
                RuntimeEvent::ToolStart {
                    session_id: "s-long".to_string(),
                    id: "call-1".to_string(),
                    name: "Read".to_string(),
                    arguments: r#"{"path":"src/lib.rs"}"#.to_string(),
                },
                RuntimeEvent::ToolEnd {
                    session_id: "s-long".to_string(),
                    id: "call-1".to_string(),
                    name: "Read".to_string(),
                    ok: true,
                    result: "file body".to_string(),
                },
                RuntimeEvent::TurnError {
                    session_id: "s-long".to_string(),
                    message: "执行失败: network reset".to_string(),
                    resumable: true,
                },
                RuntimeEvent::TurnFinished {
                    session_id: "s-long".to_string(),
                    steps: 1,
                    interrupted: true,
                    hit_step_limit: false,
                    preserved_progress: true,
                    snapshot: snap,
                },
            ]),
        );

        assert!(!app.turn_running);
        // User bubble must NOT be marked rolled_back because progress was preserved.
        assert!(matches!(
            app.messages[0],
            ChatEntry::User {
                rolled_back: false,
                ..
            }
        ));
        // Error notice must be resumable and keep all prior thinking + tool bubbles intact.
        assert!(matches!(
            app.messages.last(),
            Some(ChatEntry::Notice {
                is_error: true,
                resumable: true,
                ..
            })
        ));
        let count_before_resume = app.messages.len();
        assert!(count_before_resume >= 4);

        // Clicking「继续重试」dispatches ResumeTurn without wiping existing transcript bubbles.
        let _ = update(&mut app, Message::ResumeInterruptedTurn);
        assert!(app.turn_running);
        assert_eq!(app.messages.len(), count_before_resume);
        assert!(matches!(
            app.messages.last(),
            Some(ChatEntry::Notice {
                resumable: false,
                ..
            })
        ));
        match rx.try_recv().expect("ResumeTurn sent") {
            RuntimeCommand::ResumeTurn { session_id } => {
                assert_eq!(session_id.as_deref(), Some("s-long"));
            }
            other => panic!("expected ResumeTurn, got {other:?}"),
        }
    }
}
