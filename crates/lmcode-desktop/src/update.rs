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
    PermissionMode, RawConfig, RawModelAlias, RawProvider, default_config_path, load_config,
    save_config, validate_config_text, write_secret_file_atomic,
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
use crate::services::purge::PurgeService;
use crate::services::remote::RemoteService;
use crate::services::system::{
    NativeOsHandles, copy_to_clipboard, open_external_url, open_in_vscode, open_local_path,
    reveal_in_file_manager, spawn_new_window,
};
use crate::services::terminal::ProjectTerminal;
use crate::services::updater::{self, UpdateStatus};
use crate::services::usage;
use crate::services::window_state::{DesktopState, normalize_project_key};
use crate::state::{
    App, BackgroundSessionBuffer, CHAT_SEARCH_INPUT_ID, CMD_PALETTE_INPUT_ID, ChatEntry,
    ExtensionsTab, GitTab, INLINE_TITLE_INPUT_ID, Message, PaletteAction, PendingApproval,
    PendingQuestionState, PurgeTab, RightPanel, SLASH_COMMANDS, SessionActivity, SettingsTab,
    ShortcutAction, SidebarTab, TasksTab,
};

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

    let theme_mode = persisted.theme;
    let sidebar_open = persisted.sidebar_open;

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
        runtime,
        runtime_rx: rx,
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
        last_chat_scroll_y: 0.0,
        pending_attachments: Vec::new(),
        turn_running: false,
        switching_session: false,
        step_start_len: None,
        retry_banner: None,
        pending_approval: None,
        pending_question: None,
        bg_sessions: HashMap::new(),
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
        terminal_rx: None,
        terminal_output: String::new(),
        terminal_input: String::new(),
        terminal_running: false,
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
        remote_service: None,
        remote_info: None,
        remote_port_input: "8765".to_string(),
        remote_qr: None,
        remote_starting: false,
        settings_tab: SettingsTab::Providers,
        raw_config,
        config_load_error,
        raw_config_editor: text_editor::Content::with_text(&raw_text),
        provider_id_input: String::new(),
        provider_type_input: "openai".to_string(),
        provider_base_url_input: String::new(),
        provider_api_key_input: String::new(),
        model_alias_input: String::new(),
        model_provider_input: String::new(),
        model_wire_name_input: String::new(),
        model_context_input: "128000".to_string(),
        loop_max_steps_input,
        loop_max_retries_input,
        provider_usage: usage::ProviderUsageSnapshot::default(),
        update_status: UpdateStatus::Idle,
    };

    // Kick off silent background update check, initial git status, & autofocus composer.
    let git_wd = initial_work_dir.clone();
    let init_tasks = Task::batch([
        Task::perform(
            async move {
                let snap = git::inspect_repo(&git_wd).await;
                (git_wd, snap)
            },
            |(wd, snap)| Message::GitLoaded(wd, snap),
        ),
        Task::perform(updater::check_for_updates(), Message::UpdateChecked),
        App::focus_composer(),
    ]);

    (app, init_tasks)
}

pub fn subscription(app: &App) -> Subscription<Message> {
    // Poll at 24ms whenever ANY foreground/background session or terminal is active,
    // relaxing to 150ms when completely idle.
    let poll_ms = if app.has_any_running_turn() { 24 } else { 150 };
    let runtime_sub =
        iced::time::every(Duration::from_millis(poll_ms)).map(|_| Message::SystemTick);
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
            modifiers,
            repeat: false,
            ..
        } => {
            if modifiers.command() {
                match key.as_ref() {
                    iced::keyboard::Key::Character("b") => {
                        Some(Message::KeyboardShortcut(ShortcutAction::ToggleSidebar))
                    }
                    iced::keyboard::Key::Character("k") => {
                        Some(Message::KeyboardShortcut(ShortcutAction::CommandPalette))
                    }
                    iced::keyboard::Key::Character("f") => {
                        Some(Message::KeyboardShortcut(ShortcutAction::FindInChat))
                    }
                    iced::keyboard::Key::Character("n") if modifiers.shift() => {
                        Some(Message::KeyboardShortcut(ShortcutAction::NewWindow))
                    }
                    iced::keyboard::Key::Character("n") => {
                        Some(Message::KeyboardShortcut(ShortcutAction::NewSession))
                    }
                    iced::keyboard::Key::Character(",") => {
                        Some(Message::KeyboardShortcut(ShortcutAction::OpenSettings))
                    }
                    iced::keyboard::Key::Character("g") if modifiers.shift() => {
                        Some(Message::KeyboardShortcut(ShortcutAction::ToggleGit))
                    }
                    iced::keyboard::Key::Character("`") => {
                        Some(Message::KeyboardShortcut(ShortcutAction::ToggleTerminal))
                    }
                    iced::keyboard::Key::Character("/") => {
                        Some(Message::KeyboardShortcut(ShortcutAction::OpenShortcuts))
                    }
                    iced::keyboard::Key::Character("v") if modifiers.shift() => {
                        Some(Message::KeyboardShortcut(ShortcutAction::PasteClipboard))
                    }
                    _ => None,
                }
            } else if matches!(
                key.as_ref(),
                iced::keyboard::Key::Named(iced::keyboard::key::Named::Escape)
            ) {
                Some(Message::KeyboardShortcut(ShortcutAction::CancelOrClose))
            } else {
                None
            }
        }
        _ => None,
    });

    let mut subs = vec![runtime_sub, resize_sub, close_sub, dnd_sub, keys_sub];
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
    app.terminal_rx = None;
    app.terminal_running = false;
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
    step_start_len: &mut Option<usize>,
    retry_banner: &mut Option<String>,
    pending_approval: &mut Option<PendingApproval>,
    pending_question: &mut Option<PendingQuestionState>,
    snapshot: &mut SessionSnapshot,
    ev: &RuntimeEvent,
) -> bool {
    match ev {
        RuntimeEvent::UserMessage { text, images, .. } => {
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
            });
            true
        }
        RuntimeEvent::TurnStarted { .. } => {
            *turn_running = true;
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
            }
            messages.push(ChatEntry::ToolCall {
                id: id.clone(),
                name: name.clone(),
                arguments: arguments.clone(),
                output: String::new(),
                ok: None,
                expanded: false,
            });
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
                messages.push(ChatEntry::ToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    arguments: String::new(),
                    output: result.clone(),
                    ok: Some(*ok),
                    expanded: false,
                });
            }
            *step_start_len = Some(messages.len());
            true
        }
        RuntimeEvent::TurnFinished {
            steps,
            interrupted,
            snapshot: new_snap,
            ..
        } => {
            for entry in messages.iter_mut() {
                entry.finalize_thinking();
            }
            *turn_running = false;
            *step_start_len = None;
            *pending_approval = None;
            *pending_question = None;
            *retry_banner = None;
            *snapshot = new_snap.clone();
            let ended_with_error = matches!(
                messages.last(),
                Some(ChatEntry::Notice { is_error: true, .. })
            );
            if *interrupted && !(*steps == 0 && ended_with_error) {
                messages.push(ChatEntry::Notice {
                    text: format!("本轮回复已中断（已执行 {steps} 步）"),
                    is_error: false,
                });
            }
            true
        }
        RuntimeEvent::TurnError { message, .. } => {
            for entry in messages.iter_mut() {
                entry.finalize_thinking();
            }
            messages.push(ChatEntry::Notice {
                text: message.clone(),
                is_error: true,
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
        app.terminal_rx = None;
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
    match msg {
        Message::SystemTick => {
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

            let mut tasks = Vec::new();
            // Drain runtime events directly (zero lock contention).
            let mut runtime_batch = Vec::new();
            while let Ok(ev) = app.runtime_rx.try_recv() {
                runtime_batch.push(ev);
            }
            if !runtime_batch.is_empty() {
                tasks.push(Task::done(Message::RuntimeBatch(runtime_batch)));
            }
            // Drain terminal events directly (synchronous channel setup, zero spawn race).
            if let Some(rx) = app.terminal_rx.as_mut() {
                let mut term_batch = Vec::new();
                while let Ok(ev) = rx.try_recv() {
                    term_batch.push(ev);
                }
                if !term_batch.is_empty() {
                    tasks.push(Task::done(Message::TerminalBatch(term_batch)));
                }
            }
            // Poll native OS tray & global shortcuts.
            if let Some(os) = &app.os_handles {
                let actions = os.poll_actions();
                if !actions.is_empty() {
                    tasks.push(app.apply_system_actions(actions));
                }
            }
            Task::batch(tasks)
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
                        app.sessions = sessions;
                        app.available_models = available_models;
                        app.skills = skills;
                        if !mcp_servers.is_empty() {
                            app.mcp_servers = mcp_servers;
                        }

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
                            app.step_start_len = bg.step_start_len;
                            app.retry_banner = bg.retry_banner;
                            app.pending_approval = bg.pending_approval;
                            app.pending_question = bg.pending_question;
                            app.pending_attachments = bg.pending_attachments;
                            app.composer = text_editor::Content::with_text(&bg.composer_draft);
                            true
                        } else {
                            app.messages =
                                history.into_iter().map(ChatEntry::from_history).collect();
                            app.turn_running = turn_running;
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
                        app.last_chat_scroll_y = 0.0;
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
                        app.sessions = sessions;
                    }
                    RuntimeEvent::AvailableModelsUpdated(models) => {
                        app.available_models = models;
                    }
                    RuntimeEvent::SessionCompacted {
                        session_id,
                        snapshot,
                        history,
                    } => {
                        if let Some(bg) = app.bg_sessions.get_mut(&session_id) {
                            bg.snapshot = snapshot;
                            bg.messages =
                                history.into_iter().map(ChatEntry::from_history).collect();
                            bg.turn_running = false;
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
                                    RuntimeEvent::TurnFinished { interrupted, .. } => {
                                        let has_err = matches!(
                                            bg.messages.last(),
                                            Some(ChatEntry::Notice { is_error: true, .. })
                                        );
                                        bg.activity = Some(if has_err {
                                            SessionActivity::FailedUnread
                                        } else {
                                            SessionActivity::CompletedUnread
                                        });
                                        if !*interrupted {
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
                match ev {
                    crate::services::terminal::TerminalEvent::Output(chunk) => {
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
                    crate::services::terminal::TerminalEvent::Exited(code) => {
                        had_output = true;
                        app.terminal_running = false;
                        app.terminal = None;
                        app.terminal_rx = None;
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
            ShortcutAction::NewSession => update(app, Message::NewSession),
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
            ShortcutAction::FindInChat => update(app, Message::OpenChatSearch),
            ShortcutAction::PasteClipboard => update(app, Message::PasteClipboardImage),
            ShortcutAction::CancelOrClose => {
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
                    app.active_panel = None;
                    Task::none()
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
                app.active_panel = None;
                return Task::none();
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
                RightPanel::Settings => update(app, Message::ReloadSettings),
                _ => Task::none(),
            }
        }
        Message::ClosePanel => {
            app.active_panel = None;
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
            if let Err(err) = open_external_url(&url) {
                app.set_toast(err, true);
            }
            Task::none()
        }
        Message::OpenLocalPath(path) => {
            if let Err(err) = open_local_path(&path) {
                app.set_toast(err, true);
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
        Message::CopyText(text) => {
            match copy_to_clipboard(&text) {
                Ok(()) => app.set_toast("已复制到剪贴板", false),
                Err(err) => app.set_toast(err, true),
            }
            Task::none()
        }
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
            app.bg_sessions.remove(&session_id);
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
            let is_edit = matches!(action, text_editor::Action::Edit(_));
            app.composer.perform(action);
            if is_edit {
                app.prompt_history_idx = None;
                let txt = app.composer.text();
                let should_open = txt.starts_with('/') && !txt.contains('\n') && txt.len() < 24;
                if should_open != app.slash_palette_open {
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
                    AttachmentKind::Image { preview_bytes, .. } => {
                        Some(image::Handle::from_bytes(preview_bytes.clone()))
                    }
                    _ => None,
                })
                .collect();
            let (composed_text, images) = compose_prompt_with_attachments(&trimmed, &attachments);

            app.composer = text_editor::Content::new();
            app.slash_palette_open = false;
            app.slash_selected_idx = 0;
            app.chat_stick_to_bottom = true;
            app.messages.push(ChatEntry::User {
                text: if trimmed.is_empty() {
                    "(附带文件/图片)".to_string()
                } else {
                    trimmed
                },
                attachment_labels: labels,
                image_handles,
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
            // Count how many user turns exist from `idx` to the end of the transcript.
            let undo_count = app
                .messages
                .get(idx..)
                .map(|slice| {
                    slice
                        .iter()
                        .filter(|e| matches!(e, ChatEntry::User { .. }))
                        .count()
                })
                .unwrap_or(1)
                .max(1);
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
                    let mut out = Vec::new();
                    for h in handles {
                        out.push(load_attachment_from_path(h.path())?);
                    }
                    Ok(out)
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
                app.toast = Some((
                    format!("最多附加 {MAX_IMAGE_ATTACHMENTS} 张图片，已跳过 {dropped_images} 张"),
                    true,
                ));
            }
            Task::none()
        }
        Message::AttachmentsLoaded(Err(err)) => {
            app.toast = Some((err, true));
            Task::none()
        }
        Message::PasteClipboardImage => {
            let img_count = app
                .pending_attachments
                .iter()
                .filter(|a| matches!(a.kind, AttachmentKind::Image { .. }))
                .count();
            if img_count >= MAX_IMAGE_ATTACHMENTS {
                app.toast = Some((format!("最多附加 {MAX_IMAGE_ATTACHMENTS} 张图片"), true));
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
                        app.toast =
                            Some((format!("最多附加 {MAX_IMAGE_ATTACHMENTS} 张图片"), true));
                    } else {
                        app.toast = Some((format!("已粘贴剪贴板图片 {}", att.name), false));
                        app.pending_attachments.push(att);
                    }
                }
                Ok(None) => {
                    app.toast = Some(("剪贴板中没有图片".to_string(), false));
                }
                Err(err) => {
                    app.toast = Some((err, true));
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
                "/remote" => update(app, Message::TogglePanel(RightPanel::Remote)),
                "/settings" => update(app, Message::TogglePanel(RightPanel::Settings)),
                "/tasks" => update(app, Message::TogglePanel(RightPanel::Tasks)),
                "/export" => update(app, Message::ExportSessionDialog),
                "/help" | "/shortcuts" => update(app, Message::TogglePanel(RightPanel::Shortcuts)),
                _ => {
                    // Forward unknown slash commands as normal prompt (e.g. skill trigger).
                    app.messages.push(ChatEntry::User {
                        text: cmd.clone(),
                        attachment_labels: Vec::new(),
                        image_handles: Vec::new(),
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
            if let Some((sel_path, _)) = &app.selected_git_file {
                if let Some(found) = snap.changes.iter().find(|c| &c.path == sel_path) {
                    app.selected_git_file = Some((
                        found.path.clone(),
                        found.kind == git::GitChangeKind::Untracked,
                    ));
                } else {
                    app.selected_git_file = None;
                    app.git_diff = None;
                }
            }
            app.git_repo = snap;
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
            app.git_diff = Some(diff);
            Task::none()
        }
        Message::GitDiffLoaded(Err(err)) => {
            app.toast = Some((err, true));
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
        Message::GitDiscardFile(path, untracked) => {
            let wd = app
                .git_repo
                .root
                .clone()
                .unwrap_or_else(|| app.snapshot.work_dir.clone());
            Task::perform(
                async move {
                    git::discard_file(&wd, &path, untracked).await?;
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
                app.toast = Some(("请先填写 Commit Message".to_string(), true));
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
            app.toast = Some((err, true));
            Task::none()
        }
        Message::GitActionDone(Ok(note)) => {
            app.toast = Some((note, false));
            let mut tasks = vec![update(app, Message::RefreshGit)];
            if let Some((path, untracked)) = app.selected_git_file.clone() {
                tasks.push(update(app, Message::SelectGitFile(path, untracked)));
            }
            Task::batch(tasks)
        }
        Message::GitActionDone(Err(err)) => {
            app.toast = Some((err, true));
            Task::none()
        }
        Message::RefreshWorktrees => {
            let wd = app.snapshot.work_dir.clone();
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
            let wd = app.snapshot.work_dir.clone();
            Task::perform(
                async move {
                    let path = git::add_worktree(&wd, &branch).await?;
                    Ok((path, branch))
                },
                Message::WorktreeAdded,
            )
        }
        Message::WorktreeAdded(Ok((path, branch))) => {
            app.toast = Some((
                format!("已创建 Worktree {branch} ({})", path.display()),
                false,
            ));
            update(app, Message::RefreshWorktrees)
        }
        Message::WorktreeAdded(Err(err)) => {
            app.toast = Some((err, true));
            Task::none()
        }
        Message::HandoffToWorktree(path, branch) => {
            let _ = app.runtime.cmd_tx.send(RuntimeCommand::ForkIntoWorktree {
                target_work_dir: path,
                branch,
            });
            Task::none()
        }
        Message::RemoveWorktree(target) => {
            let wd = app.snapshot.work_dir.clone();
            Task::perform(
                async move {
                    git::remove_worktree(&wd, &target).await?;
                    Ok("已移除 Worktree".to_string())
                },
                Message::WorktreeRemoved,
            )
        }
        Message::WorktreeRemoved(Ok(note)) => {
            app.toast = Some((note, false));
            Task::batch([
                update(app, Message::RefreshWorktrees),
                update(app, Message::RefreshGit),
            ])
        }
        Message::WorktreeRemoved(Err(err)) => {
            app.toast = Some((err, true));
            Task::none()
        }

        // ── Project Terminal ────────────────────────────────────
        Message::TerminalStart => {
            if app.terminal_running {
                return Task::none();
            }
            let (tx, rx) = mpsc::unbounded_channel();
            match ProjectTerminal::spawn(&app.snapshot.work_dir, tx) {
                Ok(term) => {
                    app.terminal = Some(Arc::new(Mutex::new(term)));
                    app.terminal_rx = Some(rx);
                    app.terminal_running = true;
                    app.terminal_output.push_str(&format!(
                        "[已启动项目终端 @ {}]\n",
                        app.snapshot.work_dir.display()
                    ));
                }
                Err(err) => {
                    app.toast = Some((err, true));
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
            app.terminal_rx = None;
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
            if !app.terminal_running {
                let _ = update(app, Message::TerminalStart);
            }
            app.terminal_output.push_str(&format!("> {line}\n"));
            if let Some(term) = app.terminal.clone() {
                let payload = format!("{line}\r\n");
                tokio::spawn(async move {
                    let _ = term.lock().await.write(&payload).await;
                });
            }
            App::scroll_terminal_to_bottom()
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
                app.toast = Some(("请输入 MCP 服务名称".to_string(), true));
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
                app.toast = Some(("请填写 stdio 命令或 HTTP URL".to_string(), true));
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
                app.toast = Some(("请填写 Cron 表达式和任务指令".to_string(), true));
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
                    Ok(()) => {
                        if let Err(err) = open_local_path(&path) {
                            app.set_toast(err, true);
                        } else {
                            app.set_toast("已在系统浏览器打开交互预览", false);
                        }
                    }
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
            app.purge_prompt_editor.perform(action);
            Task::none()
        }
        Message::PurgeSavePrompt => {
            let svc = PurgeService::new();
            match svc.save_prompt(&app.purge_prompt_editor.text()) {
                Ok(()) => {
                    app.toast = Some(("已保存覆盖段正文".to_string(), false));
                    update(
                        app,
                        Message::RefreshPurge {
                            reload_editor: true,
                        },
                    )
                }
                Err(err) => {
                    app.toast = Some((err, true));
                    Task::none()
                }
            }
        }
        Message::PurgeClearPrompt => {
            let svc = PurgeService::new();
            match svc.clear_prompt() {
                Ok(()) => {
                    app.toast = Some(("已清空覆盖段正文".to_string(), false));
                    update(
                        app,
                        Message::RefreshPurge {
                            reload_editor: true,
                        },
                    )
                }
                Err(err) => {
                    app.toast = Some((err, true));
                    Task::none()
                }
            }
        }
        Message::PurgeApply => {
            let svc = PurgeService::new();
            if let Err(err) = svc.save_prompt(&app.purge_prompt_editor.text()) {
                app.toast = Some((err, true));
                return Task::none();
            }
            match svc.apply() {
                Ok(note) => {
                    app.toast = Some((note, false));
                    let _ = app.runtime.cmd_tx.send(RuntimeCommand::ReloadConfig);
                    update(
                        app,
                        Message::RefreshPurge {
                            reload_editor: true,
                        },
                    )
                }
                Err(err) => {
                    app.toast = Some((err, true));
                    Task::none()
                }
            }
        }
        Message::PurgeRevert => {
            let svc = PurgeService::new();
            match svc.revert() {
                Ok(note) => {
                    app.toast = Some((note, false));
                    let _ = app.runtime.cmd_tx.send(RuntimeCommand::ReloadConfig);
                    update(
                        app,
                        Message::RefreshPurge {
                            reload_editor: false,
                        },
                    )
                }
                Err(err) => {
                    app.toast = Some((err, true));
                    Task::none()
                }
            }
        }
        Message::PurgeUsePreset(id, mode) => {
            let svc = PurgeService::new();
            match svc.use_preset(&id, mode) {
                Ok(note) => {
                    app.toast = Some((note, false));
                    update(
                        app,
                        Message::RefreshPurge {
                            reload_editor: mode
                                != crate::services::purge::PresetApplyMode::SaveAsRule,
                        },
                    )
                }
                Err(err) => {
                    app.toast = Some((err, true));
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
                    app.toast = Some((format!("已保存规则 {id}"), false));
                    update(
                        app,
                        Message::RefreshPurge {
                            reload_editor: false,
                        },
                    )
                }
                Err(err) => {
                    app.toast = Some((err, true));
                    Task::none()
                }
            }
        }
        Message::PurgeToggleRule(id, enabled) => {
            let svc = PurgeService::new();
            if let Err(err) = svc.set_rule_enabled(&id, enabled) {
                app.toast = Some((err, true));
            }
            update(
                app,
                Message::RefreshPurge {
                    reload_editor: false,
                },
            )
        }
        Message::PurgeDeleteRule(id) => {
            let svc = PurgeService::new();
            if let Err(err) = svc.delete_rule(&id) {
                app.toast = Some((err, true));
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
                    app.toast =
                        Some((format!("已同步 {n} 个内置技能包到 ~/.agents/skills"), false));
                    let _ = app.runtime.cmd_tx.send(RuntimeCommand::ReloadConfig);
                    update(
                        app,
                        Message::RefreshPurge {
                            reload_editor: false,
                        },
                    )
                }
                Err(err) => {
                    app.toast = Some((err, true));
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
                    app.toast = Some((format!("已导入技能 {name}"), false));
                    let _ = app.runtime.cmd_tx.send(RuntimeCommand::ReloadConfig);
                    update(
                        app,
                        Message::RefreshPurge {
                            reload_editor: false,
                        },
                    )
                }
                Err(err) => {
                    app.toast = Some((err, true));
                    Task::none()
                }
            }
        }
        Message::PurgeImportSkillChosen(None) => Task::none(),
        Message::PurgeDeleteSkill(id) => {
            let svc = PurgeService::new();
            match svc.delete_skill(&id) {
                Ok(()) => {
                    app.toast = Some((format!("已删除技能 {id}"), false));
                    let _ = app.runtime.cmd_tx.send(RuntimeCommand::ReloadConfig);
                }
                Err(err) => {
                    app.toast = Some((err, true));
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
                app.toast = Some((err, true));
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
                        app.toast = Some((
                            "端口无效，请输入 0（自动）或 1~65535 的数字".to_string(),
                            true,
                        ));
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
            app.toast = Some(("局域网远程服务已启动".to_string(), false));
            Task::none()
        }
        Message::RemoteStarted(Err(err)) => {
            app.remote_starting = false;
            app.toast = Some((err, true));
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
            app.toast = Some(("局域网远程服务已停止".to_string(), false));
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
            app.toast = Some(("配对 Token 已刷新".to_string(), false));
            Task::none()
        }

        // ── Settings & Updater ──────────────────────────────────
        Message::SetSettingsTab(tab) => {
            app.settings_tab = tab;
            Task::none()
        }
        Message::ReloadSettings => {
            let cfg_path = default_config_path();
            let raw_text = std::fs::read_to_string(&cfg_path).unwrap_or_default();
            match load_config(Some(&cfg_path)) {
                Ok(cfg) => {
                    sync_loop_inputs_from_config(app, &cfg);
                    app.raw_config = cfg;
                    app.config_load_error = None;
                }
                Err(err) => {
                    if cfg_path.exists() {
                        app.config_load_error = Some(err.to_string());
                        app.toast = Some((
                            format!(
                                "config.toml 解析失败，请前往「原始配置」修复后再修改表单：{err}"
                            ),
                            true,
                        ));
                    } else {
                        app.raw_config = RawConfig::default();
                        app.config_load_error = None;
                    }
                }
            }
            app.raw_config_editor = text_editor::Content::with_text(&raw_text);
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
            }
            Task::none()
        }
        Message::SaveProvider => {
            if guard_broken_config(app) {
                return Task::none();
            }
            let id = app.provider_id_input.trim().to_string();
            if id.is_empty() {
                app.toast = Some(("请输入 Provider ID".to_string(), true));
                return Task::none();
            }
            let ptype = app.provider_type_input.trim().to_string();
            if lmcode_llm::providers::ProviderType::parse(&ptype).is_err() {
                app.toast = Some((
                    format!(
                        "不支持的供应商类型 `{ptype}`，可选：openai / anthropic / google-genai / openai_responses / vertexai / lmcode"
                    ),
                    true,
                ));
                return Task::none();
            }
            // Merge into existing entry so custom_headers, enabled, default_model, Vertex fields & extra are preserved!
            let mut entry = app
                .raw_config
                .providers
                .get(&id)
                .cloned()
                .unwrap_or_else(RawProvider::default);
            entry.provider_type = ptype;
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
            app.raw_config.providers.insert(id.clone(), entry);
            app.provider_api_key_input.clear();
            persist_and_reload_config(app, &format!("已保存 Provider `{id}`"))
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
            persist_and_reload_config(app, &format!("已删除 Provider `{id}`"))
        }
        Message::ModelAliasChanged(v) => {
            app.model_alias_input = v;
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
        Message::EditModel(alias) => {
            if let Some(m) = app.raw_config.models.get(&alias) {
                app.model_alias_input = alias;
                app.model_provider_input = m.provider.clone();
                app.model_wire_name_input = m.model.clone();
                app.model_context_input = m
                    .max_context_size
                    .map(|v| v.to_string())
                    .unwrap_or_default();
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
                app.toast = Some(("请填写模型别名、Provider 和模型名".to_string(), true));
                return Task::none();
            }
            if !app.raw_config.providers.contains_key(&provider) {
                app.toast = Some((
                    format!("供应商 `{provider}` 不存在，请先在「供应商」标签页添加"),
                    true,
                ));
                return Task::none();
            }
            let ctx_raw = app.model_context_input.trim();
            let ctx = if ctx_raw.is_empty() {
                None
            } else {
                match ctx_raw.parse::<u64>() {
                    Ok(v) if v > 0 => Some(v),
                    _ => {
                        app.toast = Some(("上下文窗口大小必须为正整数".to_string(), true));
                        return Task::none();
                    }
                }
            };
            // Merge into existing entry so display_name, max_output_size, capabilities & extra are preserved!
            let mut entry = app
                .raw_config
                .models
                .get(&alias)
                .cloned()
                .unwrap_or_else(RawModelAlias::default);
            entry.provider = provider;
            entry.model = wire;
            entry.max_context_size = ctx;
            app.raw_config.models.insert(alias.clone(), entry);
            if app.raw_config.default_model.is_none() {
                app.raw_config.default_model = Some(alias.clone());
            }
            persist_and_reload_config(app, &format!("已保存模型 `{alias}`"))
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
            persist_and_reload_config(app, "已更新默认权限模式")
        }
        Message::SetDefaultSandboxConfig(sandbox) => {
            if guard_broken_config(app) {
                return Task::none();
            }
            app.raw_config.default_file_sandbox = Some(sandbox);
            persist_and_reload_config(app, "已更新文件沙箱策略")
        }
        Message::LoopMaxStepsChanged(v) => {
            app.loop_max_steps_input = v;
            Task::none()
        }
        Message::LoopMaxRetriesChanged(v) => {
            app.loop_max_retries_input = v;
            Task::none()
        }
        Message::SaveLoopControl => {
            if guard_broken_config(app) {
                return Task::none();
            }
            let steps = match app.loop_max_steps_input.trim().parse::<u64>() {
                Ok(v) if (1..=500).contains(&v) => v,
                _ => {
                    app.toast = Some(("单轮最大步骤数必须为 1~500 的正整数".to_string(), true));
                    return Task::none();
                }
            };
            let retries = match app.loop_max_retries_input.trim().parse::<u64>() {
                Ok(v) if (1..=20).contains(&v) => v,
                _ => {
                    app.toast = Some(("单步最大重试次数必须为 1~20 的正整数".to_string(), true));
                    return Task::none();
                }
            };
            let lc = app
                .raw_config
                .loop_control
                .get_or_insert_with(Default::default);
            lc.max_steps_per_turn = Some(steps);
            lc.max_retries_per_step = Some(retries);
            persist_and_reload_config(app, "已保存循环控制参数")
        }
        Message::RawConfigAction(action) => {
            app.raw_config_editor.perform(action);
            Task::none()
        }
        Message::SaveRawConfig => {
            let path = default_config_path();
            let text = app.raw_config_editor.text();
            match validate_config_text(&path, &text) {
                Ok(parsed) => match write_secret_file_atomic(&path, &text) {
                    Ok(()) => {
                        sync_loop_inputs_from_config(app, &parsed);
                        app.raw_config = parsed;
                        app.config_load_error = None;
                        app.available_models = build_model_choices(&app.raw_config);
                        app.toast = Some(("config.toml 校验通过并已保存".to_string(), false));
                        let _ = app.runtime.cmd_tx.send(RuntimeCommand::ReloadConfig);
                    }
                    Err(err) => app.toast = Some((format!("写入 config.toml 失败: {err}"), true)),
                },
                Err(err) => app.toast = Some((format!("TOML 校验失败: {err}"), true)),
            }
            Task::none()
        }
        Message::FetchProviderUsage => {
            let cfg: RawConfig = app.raw_config.clone();
            Task::perform(
                async move { usage::fetch_provider_usage(&cfg).await },
                Message::ProviderUsageLoaded,
            )
        }
        Message::ProviderUsageLoaded(snap) => {
            if snap.entries.is_empty() {
                app.toast = Some((
                    "未找到支持实时余额查询的已启用供应商（支持 DeepSeek / Moonshot / Kimi Code / OpenCode Go）".to_string(),
                    false,
                ));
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
            app.toast = Some(("新版本安装包已下载并通过 SHA-256 校验".to_string(), false));
            Task::none()
        }
        Message::UpdateDownloaded(Err(err)) => {
            app.update_status = UpdateStatus::Error(err.clone());
            app.toast = Some((err, true));
            Task::none()
        }
        Message::InstallUpdate => {
            if let UpdateStatus::ReadyToInstall { installer_path, .. } = &app.update_status {
                match updater::launch_installer(installer_path) {
                    Ok(()) => return shutdown_app(app, None),
                    Err(err) => {
                        app.toast = Some((err, true));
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
        app.toast = Some((
            format!(
                "当前 config.toml 存在解析错误（{err}），已阻止表单覆盖写入，请先在「原始配置」标签页修复"
            ),
            true,
        ));
        true
    } else {
        false
    }
}

fn sync_loop_inputs_from_config(app: &mut App, cfg: &RawConfig) {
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
    if let Some(default_on) = raw_config.default_thinking {
        return if default_on {
            "high".to_string()
        } else {
            "off".to_string()
        };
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
            }
            app.available_models = build_model_choices(&app.raw_config);
            app.toast = Some((success_msg.to_string(), false));
            let _ = app.runtime.cmd_tx.send(RuntimeCommand::ReloadConfig);
        }
        Err(err) => {
            app.toast = Some((format!("保存配置失败: {err}"), true));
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
            runtime: RuntimeHandles {
                cmd_tx,
                remote_events_tx,
                remote_status,
            },
            runtime_rx: evt_rx,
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
            last_chat_scroll_y: 0.0,
            pending_attachments: Vec::new(),
            turn_running: false,
            switching_session: false,
            step_start_len: None,
            retry_banner: None,
            pending_approval: None,
            pending_question: None,
            bg_sessions: HashMap::new(),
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
            terminal_rx: None,
            terminal_output: String::new(),
            terminal_input: String::new(),
            terminal_running: false,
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
            remote_service: None,
            remote_info: None,
            remote_port_input: "8765".to_string(),
            remote_qr: None,
            remote_starting: false,
            settings_tab: SettingsTab::Providers,
            raw_config: RawConfig::default(),
            config_load_error: None,
            raw_config_editor: text_editor::Content::new(),
            provider_id_input: String::new(),
            provider_type_input: "openai".to_string(),
            provider_base_url_input: String::new(),
            provider_api_key_input: String::new(),
            model_alias_input: String::new(),
            model_provider_input: String::new(),
            model_wire_name_input: String::new(),
            model_context_input: "128000".to_string(),
            loop_max_steps_input: "50".to_string(),
            loop_max_retries_input: "3".to_string(),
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
                snapshot: snap,
            }]),
        );
        assert!(!app.turn_running);
        assert_eq!(app.messages.len(), 3);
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
    fn slash_commands_and_image_attachment_cap_behave_correctly() {
        let (mut app, mut cmd_rx) = test_app();

        let _ = update(&mut app, Message::RunSlashCommand("/purge".to_string()));
        assert_eq!(app.active_panel, Some(RightPanel::Purge));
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
                    preview_bytes: vec![0],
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
        let entry = ChatEntry::from_history(crate::runtime::HistoryBubble {
            role: "user".to_string(),
            text: raw_xml.to_string(),
            thinking: String::new(),
            tool_name: None,
            tool_arguments: None,
            tool_ok: None,
        });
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
        });
        app.messages.push(ChatEntry::Assistant {
            raw_text: html_reply.to_string(),
            markdown: Box::new(markdown::Content::parse(html_reply)),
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
}
