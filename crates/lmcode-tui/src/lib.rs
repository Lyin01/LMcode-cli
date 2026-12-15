//! LMcode terminal UI — a ratatui front end for the agent loop.
//!
//! The agent runs in its own tokio task ([`bridge::spawn_agent_worker`]); this
//! crate owns the terminal: event loop, rendering, and key handling.

pub mod app;
pub mod bridge;
pub mod commands;
pub mod diff;
pub mod markdown;
pub mod mentions;
pub mod picker;
pub mod render;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind,
};
use futures_util::StreamExt;
use lmcode_core::agent::{Agent, SteerSlot};
use lmcode_core::config::PermissionMode;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use tokio::sync::{Notify, mpsc};

use app::{App, MCP_RECOMMENDATIONS, McpRow, Status};
use bridge::{AgentCommand, AgentEvent, spawn_agent_worker_with_config};
use commands::SlashCommand;
use picker::{Picker, PickerItem, PickerKind};

/// Run the full-screen TUI until the user quits (default config path).
pub async fn run(
    agent: Agent,
    model: String,
    session_id: Option<String>,
    mcp: lmcode_core::mcp_manager::McpManager,
) -> Result<()> {
    run_with_config(agent, model, session_id, mcp, None).await
}

/// Run the full-screen TUI with an optional explicit `--config` path.
///
/// The terminal (including bracketed paste and mouse capture) is restored on
/// every exit path.
pub async fn run_with_config(
    mut agent: Agent,
    model: String,
    session_id: Option<String>,
    mcp: lmcode_core::mcp_manager::McpManager,
    config_path: Option<PathBuf>,
) -> Result<()> {
    let cancel = Arc::new(Notify::new());
    agent.set_cancel_signal(Arc::clone(&cancel));

    let mut terminal = ratatui::init();
    let _ = crossterm::execute!(std::io::stdout(), EnableBracketedPaste, EnableMouseCapture);
    struct TerminalExtrasGuard;
    impl Drop for TerminalExtrasGuard {
        fn drop(&mut self) {
            let _ = crossterm::execute!(
                std::io::stdout(),
                DisableMouseCapture,
                DisableBracketedPaste
            );
        }
    }
    let _extras_guard = TerminalExtrasGuard;

    let result = run_loop(
        &mut terminal,
        agent,
        model,
        session_id,
        cancel,
        mcp,
        config_path,
    )
    .await;
    drop(_extras_guard);
    ratatui::restore();
    result
}

async fn run_loop(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    agent: Agent,
    model: String,
    session_id: Option<String>,
    cancel: Arc<Notify>,
    mcp: lmcode_core::mcp_manager::McpManager,
    config_path: Option<PathBuf>,
) -> Result<()> {
    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<AgentEvent>();
    let (command_tx, command_rx) = mpsc::unbounded_channel::<AgentCommand>();
    let cwd = agent.cwd().to_path_buf();
    let steer = agent.steer_slot();
    let initial_transcript = app::replay_messages(agent.history());
    let initial_permission = agent.permission_mode();
    let initial_plan = agent.plan_handle().lock().await.is_active();
    let initial_tokens = agent.current_context_tokens();
    let mcp_servers: Vec<app::McpServerInfo> = mcp
        .statuses()
        .iter()
        .map(app::McpServerInfo::from_status)
        .collect();
    let worker = spawn_agent_worker_with_config(
        agent,
        command_rx,
        event_tx,
        model.clone(),
        mcp,
        config_path.clone(),
    );

    let mut app = App::new(model, session_id);
    app.cwd = cwd;
    app.mcp_servers = mcp_servers;
    app.transcript = initial_transcript;
    app.permission_mode = initial_permission;
    app.plan_active = initial_plan;
    app.context_tokens = initial_tokens;
    app.config_path = config_path;
    let mut terminal_events = crossterm::event::EventStream::new();
    // Cron scheduler tick: check for due fires every 30 seconds.
    let mut cron_tick = tokio::time::interval(std::time::Duration::from_secs(30));
    cron_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        terminal.draw(|frame| render::render(frame, &app))?;
        if app.should_quit {
            break;
        }

        tokio::select! {
            maybe_event = terminal_events.next() => match maybe_event {
                Some(Ok(event)) => handle_terminal_event(event, &mut app, &command_tx, &cancel, &steer),
                Some(Err(_)) => {}
                None => break,
            },
            maybe_agent_event = event_rx.recv() => match maybe_agent_event {
                Some(event) => app.apply_agent_event(event),
                None => break,
            },
            _ = cron_tick.tick() => {
                let _ = command_tx.send(AgentCommand::CronTick);
            },
        }
    }
    if let Some(approval) = app.pending_approval.take() {
        let _ = approval.respond.send(false);
    }
    if let Some(question) = app.pending_question.take() {
        question.dismiss();
    }
    cancel.notify_waiters();
    drop(command_tx);
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), worker).await;
    Ok(())
}

fn handle_terminal_event(
    event: Event,
    app: &mut App,
    commands: &mpsc::UnboundedSender<AgentCommand>,
    cancel: &Arc<Notify>,
    steer: &Arc<SteerSlot>,
) {
    match event {
        Event::Paste(text) => {
            if let Some(pq) = app.pending_question.as_mut()
                && pq.editing_custom
            {
                let clean: String = text
                    .replace("\r\n", " ")
                    .replace(['\r', '\n'], " ")
                    .chars()
                    .filter(|ch| !ch.is_control())
                    .collect();
                pq.custom_input.push_str(&clean);
                return;
            }
            if app.pending_approval.is_none()
                && app.pending_question.is_none()
                && app.picker.is_none()
                && !app.mcp_panel
            {
                app.input.insert_str(&text);
                app.refresh_mentions();
            }
            return;
        }
        Event::Mouse(mouse) => {
            let max_scroll = app.last_max_scroll.get();
            match mouse.kind {
                MouseEventKind::ScrollUp => {
                    app.scroll = app.scroll.saturating_add(3).min(max_scroll);
                }
                MouseEventKind::ScrollDown => {
                    app.scroll = app.scroll.saturating_sub(3);
                }
                _ => {}
            }
            return;
        }
        Event::Key(_) => {}
        _ => return,
    }

    let Event::Key(KeyEvent {
        code,
        modifiers,
        kind,
        ..
    }) = event
    else {
        return;
    };
    if kind != KeyEventKind::Press {
        return;
    }

    // Ctrl+C always interrupts or quits, even while an approval/question modal or popup is open.
    if code == KeyCode::Char('c') && modifiers.contains(KeyModifiers::CONTROL) {
        if let Some(approval) = app.pending_approval.take() {
            let _ = approval.respond.send(false);
        }
        if let Some(question) = app.pending_question.take() {
            question.dismiss();
        }
        app.picker = None;
        app.mcp_panel = false;
        app.mention = None;
        if app.status == Status::Generating {
            cancel.notify_waiters();
        } else {
            app.should_quit = true;
        }
        return;
    }

    // The approval prompt swallows every remaining key until answered.
    if let Some(approval) = app.pending_approval.take() {
        match code {
            KeyCode::Char('y') | KeyCode::Char('Y') => {
                let _ = approval.respond.send(true);
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                let _ = approval.respond.send(false);
            }
            _ => {
                app.pending_approval = Some(approval);
            }
        }
        return;
    }

    // The interactive `AskUserQuestion` modal swallows keys until answered or dismissed.
    if let Some(mut pq) = app.pending_question.take() {
        if pq.editing_custom {
            match code {
                KeyCode::Esc => {
                    pq.editing_custom = false;
                    app.pending_question = Some(pq);
                }
                KeyCode::Backspace => {
                    pq.custom_input.pop();
                    app.pending_question = Some(pq);
                }
                KeyCode::Enter => {
                    let answer = pq.custom_input.trim().to_string();
                    if answer.is_empty() {
                        pq.editing_custom = false;
                        app.pending_question = Some(pq);
                    } else if pq.commit_current_answer(answer) {
                        pq.send_answers();
                    } else {
                        app.pending_question = Some(pq);
                    }
                }
                KeyCode::Char(ch) if !modifiers.contains(KeyModifiers::CONTROL) => {
                    pq.custom_input.push(ch);
                    app.pending_question = Some(pq);
                }
                _ => {
                    app.pending_question = Some(pq);
                }
            }
            return;
        }
        let multi = pq
            .current_question()
            .map(|q| q.multi_select)
            .unwrap_or(false);
        match code {
            KeyCode::Esc => {
                pq.dismiss();
            }
            KeyCode::Up => {
                pq.move_selection(-1);
                app.pending_question = Some(pq);
            }
            KeyCode::Down => {
                pq.move_selection(1);
                app.pending_question = Some(pq);
            }
            KeyCode::Char(' ') if multi && !pq.is_other_selected() => {
                pq.toggle_multi();
                app.pending_question = Some(pq);
            }
            KeyCode::Enter => {
                if pq.is_other_selected() {
                    pq.editing_custom = true;
                    app.pending_question = Some(pq);
                } else if multi {
                    let selected_labels: Vec<String> = pq
                        .current_question()
                        .map(|q| {
                            q.options
                                .iter()
                                .enumerate()
                                .filter(|(i, _)| {
                                    pq.multi_selected.get(*i).copied().unwrap_or(false)
                                })
                                .map(|(_, opt)| opt.label.clone())
                                .collect()
                        })
                        .unwrap_or_default();
                    let answer = if selected_labels.is_empty() {
                        pq.current_question()
                            .and_then(|q| q.options.get(pq.selected_option))
                            .map(|opt| opt.label.clone())
                            .unwrap_or_default()
                    } else {
                        selected_labels.join(", ")
                    };
                    if pq.commit_current_answer(answer) {
                        pq.send_answers();
                    } else {
                        app.pending_question = Some(pq);
                    }
                } else {
                    let answer = pq
                        .current_question()
                        .and_then(|q| q.options.get(pq.selected_option))
                        .map(|opt| opt.label.clone())
                        .unwrap_or_default();
                    if pq.commit_current_answer(answer) {
                        pq.send_answers();
                    } else {
                        app.pending_question = Some(pq);
                    }
                }
            }
            _ => {
                app.pending_question = Some(pq);
            }
        }
        return;
    }

    // The selector popup swallows navigation keys while open.
    if app.picker.is_some() {
        let outcome = {
            let picker = app.picker.as_mut().expect("picker checked above");
            match code {
                KeyCode::Up => {
                    picker.move_up();
                    PickerOutcome::None
                }
                KeyCode::Down => {
                    picker.move_down();
                    PickerOutcome::None
                }
                KeyCode::Esc => PickerOutcome::Close,
                KeyCode::Enter => picker
                    .selected_item()
                    .cloned()
                    .map(|item| PickerOutcome::Choose(picker.kind, item))
                    .unwrap_or(PickerOutcome::None),
                _ => PickerOutcome::None,
            }
        };
        match outcome {
            PickerOutcome::None => {}
            PickerOutcome::Close => app.picker = None,
            PickerOutcome::Choose(kind, item) => {
                app.picker = None;
                let command = match kind {
                    PickerKind::Model => AgentCommand::SwitchModel(item.id.clone()),
                    PickerKind::Sessions => AgentCommand::SwitchSession(item.id.clone()),
                };
                let _ = commands.send(command);
                app.push_notice(&format!("switching to {}…", item.label));
            }
        }
        return;
    }

    // The `/mcp` panel: navigate, Enter toggles/installs, p cycles policy, d uninstalls.
    if app.mcp_panel {
        match code {
            KeyCode::Up => {
                app.mcp_confirm = None;
                app.move_mcp_selection(-1);
            }
            KeyCode::Down => {
                app.mcp_confirm = None;
                app.move_mcp_selection(1);
            }
            KeyCode::Enter => {
                app.mcp_confirm = None;
                match app.selected_mcp_row() {
                    Some(McpRow::Server(index)) => {
                        if let Some(server) = app.mcp_servers.get(index) {
                            let _ = commands.send(AgentCommand::McpToggle(server.name.clone()));
                        }
                    }
                    Some(McpRow::Recommended(index)) => {
                        if let Some(recommendation) = MCP_RECOMMENDATIONS.get(index) {
                            let _ = commands
                                .send(AgentCommand::McpInstall(recommendation.name.to_string()));
                        }
                    }
                    None => {}
                }
            }
            KeyCode::Char('p') | KeyCode::Char('P') => {
                app.mcp_confirm = None;
                if let Some(McpRow::Server(index)) = app.selected_mcp_row()
                    && let Some(server) = app.mcp_servers.get(index)
                {
                    let _ = commands.send(AgentCommand::McpCyclePolicy(server.name.clone()));
                }
            }
            KeyCode::Char('d') => match app.selected_mcp_row() {
                Some(McpRow::Server(index)) => {
                    if let Some(server) = app.mcp_servers.get(index) {
                        if app.mcp_confirm.as_deref() == Some(server.name.as_str()) {
                            let _ = commands.send(AgentCommand::McpUninstall(server.name.clone()));
                            app.mcp_confirm = None;
                        } else {
                            app.mcp_confirm = Some(server.name.clone());
                        }
                    }
                }
                _ => app.mcp_confirm = None,
            },
            KeyCode::Esc => {
                app.mcp_confirm = None;
                app.mcp_panel = false;
            }
            _ => {}
        }
        return;
    }

    // The mention popup swallows completion keys while open.
    if app.mention.is_some() {
        match code {
            KeyCode::Up => app.move_mention(-1),
            KeyCode::Down => app.move_mention(1),
            KeyCode::Tab | KeyCode::Enter => {
                app.accept_mention();
            }
            KeyCode::Esc => app.mention = None,
            _ => {}
        }
        if matches!(
            code,
            KeyCode::Up | KeyCode::Down | KeyCode::Tab | KeyCode::Enter | KeyCode::Esc
        ) {
            return;
        }
    }

    let generating = app.status == Status::Generating;
    let max_scroll = app.last_max_scroll.get();

    match code {
        KeyCode::Esc => {
            if generating {
                cancel.notify_waiters();
            } else {
                app.input.clear();
                app.mention = None;
            }
        }
        KeyCode::Enter => {
            app.mention = None;
            let input = app.input.take();
            let trimmed = input.trim().to_string();
            if trimmed.is_empty() {
                return;
            }
            if generating {
                if steer.submit(&trimmed) {
                    app.push_user_message(format!("(steered) {trimmed}"));
                } else {
                    app.push_user_message(trimmed.clone());
                    app.status = Status::Generating;
                    let _ = commands.send(AgentCommand::Turn(trimmed));
                }
                return;
            }
            if let Some(command) = SlashCommand::parse(&trimmed) {
                match command {
                    SlashCommand::Help => app.push_notice(commands::HELP_TEXT),
                    SlashCommand::Clear => {
                        app.transcript.clear();
                        let _ = commands.send(AgentCommand::Clear);
                    }
                    SlashCommand::Exit => app.should_quit = true,
                    SlashCommand::Model => open_model_picker(app),
                    SlashCommand::Sessions => open_sessions_picker(app),
                    SlashCommand::Usage => {
                        let _ = commands.send(AgentCommand::Usage);
                    }
                    SlashCommand::Mcp => {
                        app.mcp_panel = true;
                    }
                    SlashCommand::Plan(args) => {
                        let _ = commands.send(AgentCommand::Plan(args));
                    }
                    SlashCommand::Compact(instruction) => {
                        let _ = commands.send(AgentCommand::Compact(instruction));
                    }
                    SlashCommand::Revoke(count) => {
                        let _ = commands.send(AgentCommand::Revoke(count));
                    }
                    SlashCommand::Permission(args) => {
                        match args.trim().to_ascii_lowercase().as_str() {
                            "" => {
                                let mode = match app.permission_mode {
                                    PermissionMode::Manual => "manual",
                                    PermissionMode::Auto => "auto",
                                    PermissionMode::Yolo => "yolo",
                                };
                                app.push_notice(&format!(
                                    "current permission mode: {mode} (use /permission manual|auto|yolo)"
                                ));
                            }
                            "manual" => {
                                let _ = commands
                                    .send(AgentCommand::SetPermission(PermissionMode::Manual));
                            }
                            "auto" => {
                                let _ = commands
                                    .send(AgentCommand::SetPermission(PermissionMode::Auto));
                            }
                            "yolo" | "yes" => {
                                let _ = commands
                                    .send(AgentCommand::SetPermission(PermissionMode::Yolo));
                            }
                            other => {
                                app.push_notice(&format!(
                                    "unknown permission mode `{other}` (use manual, auto, or yolo)"
                                ));
                            }
                        }
                    }
                    SlashCommand::Rename(title) => {
                        if title.trim().is_empty() {
                            app.push_notice("usage: /rename <new session title>");
                        } else {
                            let _ = commands.send(AgentCommand::Rename(title));
                        }
                    }
                    SlashCommand::Skills => {
                        let _ = commands.send(AgentCommand::ListSkills);
                    }
                    SlashCommand::Dream => {
                        let prompt = "Run the built-in `dream` skill to consolidate and deduplicate cross-session memories using MemoryConsolidatePlan and MemoryConsolidateApply.".to_string();
                        app.push_user_message("/dream".to_string());
                        app.status = Status::Generating;
                        let _ = commands.send(AgentCommand::Turn(prompt));
                    }
                }
            } else if SlashCommand::is_unknown_command(&trimmed) {
                app.push_notice(&format!("unknown command: {trimmed} (run /help)"));
            } else {
                app.push_user_message(trimmed.clone());
                app.status = Status::Generating;
                let _ = commands.send(AgentCommand::Turn(trimmed));
            }
        }
        KeyCode::Char(character) => {
            if !modifiers.contains(KeyModifiers::CONTROL) {
                app.input.insert(character);
            }
        }
        KeyCode::Backspace => {
            app.input.backspace();
        }
        KeyCode::Delete => {
            app.input.delete();
        }
        KeyCode::Left => {
            app.input.move_left();
        }
        KeyCode::Right => {
            app.input.move_right();
        }
        KeyCode::Home => {
            if generating && app.input.buffer().is_empty() {
                app.scroll = max_scroll;
            } else {
                app.input.move_home();
            }
        }
        KeyCode::End => {
            if generating && app.input.buffer().is_empty() {
                app.scroll = 0;
            } else {
                app.input.move_end();
            }
        }
        KeyCode::Up => {
            if generating && app.input.buffer().is_empty() {
                app.scroll = app.scroll.saturating_add(1).min(max_scroll);
            } else {
                app.input.history_prev();
            }
        }
        KeyCode::Down => {
            if generating && app.input.buffer().is_empty() {
                app.scroll = app.scroll.saturating_sub(1);
            } else {
                app.input.history_next();
            }
        }
        KeyCode::PageUp => {
            app.scroll = app.scroll.saturating_add(10).min(max_scroll);
        }
        KeyCode::PageDown => {
            app.scroll = app.scroll.saturating_sub(10);
        }
        _ => {}
    }
    app.refresh_mentions();
}

/// Result of handling a key while the picker is open.
enum PickerOutcome {
    None,
    Close,
    Choose(PickerKind, PickerItem),
}

/// Open the model picker listing aliases from config.toml.
fn open_model_picker(app: &mut App) {
    let config = match lmcode_core::config::load_config(app.config_path.as_deref()) {
        Ok(config) => config,
        Err(error) => {
            app.push_notice(&format!("failed to load config: {error}"));
            return;
        }
    };
    let mut items: Vec<PickerItem> = config
        .models
        .iter()
        .map(|(alias, model)| PickerItem {
            id: alias.clone(),
            label: model
                .display_name
                .clone()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| alias.clone()),
            detail: alias.clone(),
        })
        .collect();
    items.sort_by(|a, b| a.label.cmp(&b.label));
    if items.is_empty() {
        app.push_notice("no models configured in config.toml");
        return;
    }
    app.picker = Some(Picker::new(PickerKind::Model, "select model", items));
}

/// Open the session picker for the current directory.
fn open_sessions_picker(app: &mut App) {
    let store = lmcode_core::session::SessionStore::new();
    let sessions = match store.list(&app.cwd) {
        Ok(sessions) => sessions,
        Err(error) => {
            app.push_notice(&format!("failed to list sessions: {error}"));
            return;
        }
    };
    let items: Vec<PickerItem> = sessions
        .iter()
        .map(|state| PickerItem {
            id: state.id.clone(),
            label: state
                .title
                .clone()
                .filter(|title| !title.trim().is_empty())
                .unwrap_or_else(|| state.id.clone()),
            detail: format!("{} · {}", state.updated_at, short_id(&state.id)),
        })
        .collect();
    if items.is_empty() {
        app.push_notice("no sessions for this directory");
        return;
    }
    app.picker = Some(Picker::new(PickerKind::Sessions, "select session", items));
}

fn short_id(id: &str) -> String {
    id.chars()
        .rev()
        .take(8)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect()
}
