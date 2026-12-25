//! Bridge between the agent worker task and the TUI event loop.
//!
//! The agent runs in its own tokio task; the TUI communicates with it through
//! two channels: commands in, events out. Approval requests travel with a
//! oneshot responder so the event loop can answer them from a key press.

use std::sync::Arc;

use async_trait::async_trait;
use lmcode_core::agent::{Agent, TurnUi};
use tokio::sync::{mpsc, oneshot};

/// Events flowing from the agent worker to the TUI.
#[derive(Debug)]
pub enum AgentEvent {
    TextDelta(String),
    ThinkDelta(String),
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
    StepRetrying {
        next_attempt: u32,
        max_attempts: u32,
        reason: String,
    },
    Notice(String),
    Error(String),
    ApprovalRequest {
        name: String,
        arguments: String,
        respond: oneshot::Sender<bool>,
    },
    QuestionRequest {
        questions: Vec<lmcode_core::tools::ask_user::UserQuestion>,
        respond: oneshot::Sender<lmcode_core::tools::ask_user::AskUserAnswer>,
    },
    /// A turn started (including background cron-triggered turns).
    TurnStarted,
    TurnFinished {
        interrupted: bool,
        hit_step_limit: bool,
    },
    /// Model/session changed (startup or a switch command).
    SessionReady {
        model: String,
        session: String,
    },
    /// Session or history was replaced (session resume, `/revoke`, `/compact`).
    SessionReplaced {
        model: String,
        session: String,
        entries: Vec<crate::app::TranscriptEntry>,
        permission: lmcode_core::config::PermissionMode,
        plan_active: bool,
        context_tokens: u64,
    },
    /// Live status bar posture update.
    StatusUpdated {
        permission: lmcode_core::config::PermissionMode,
        plan_active: bool,
        context_tokens: u64,
    },
    /// MCP server states changed (toggle, policy update, or reconnect).
    McpUpdated {
        servers: Vec<crate::app::McpServerInfo>,
    },
}

/// Commands flowing from the TUI to the agent worker.
#[derive(Debug)]
pub enum AgentCommand {
    /// Run one user turn.
    Turn(String),
    /// Drop the conversation history.
    Clear,
    /// Switch to another model alias from config.toml.
    SwitchModel(String),
    /// Resume another session by id.
    SwitchSession(String),
    /// Toggle or inspect plan mode (`""`, `"on"`, `"off"`, `"clear"`, `"status"`).
    Plan(String),
    /// Compact earlier conversation turns with optional instruction.
    Compact(String),
    /// Undo the last `N` user turns and rebuild the transcript.
    Revoke(usize),
    /// Update permission mode (`manual`, `auto`, `yolo`).
    SetPermission(lmcode_core::config::PermissionMode),
    /// Rename the current session.
    Rename(String),
    /// List discovered skills.
    ListSkills,
    /// Enable/disable an MCP server from the `/mcp` panel.
    McpToggle(String),
    /// Cycle an MCP server's default `toolPolicy` (`inherit → allow → ask → blocked`).
    McpCyclePolicy(String),
    /// Report the session usage snapshot.
    Usage,
    /// Remove a server definition from its config file.
    McpUninstall(String),
    /// Install a recommended server into the user config.
    McpInstall(String),
    /// Scheduler tick: deliver due cron fires (may auto-start a turn).
    CronTick,
}

/// `TurnUi` implementation that forwards everything to the TUI channel.
pub struct TuiBridge {
    tx: mpsc::UnboundedSender<AgentEvent>,
}

impl TuiBridge {
    pub fn new(tx: mpsc::UnboundedSender<AgentEvent>) -> Self {
        Self { tx }
    }
}

#[async_trait]
impl TurnUi for TuiBridge {
    async fn text_delta(&mut self, text: &str) {
        let _ = self.tx.send(AgentEvent::TextDelta(text.to_string()));
    }

    async fn think_delta(&mut self, text: &str) {
        let _ = self.tx.send(AgentEvent::ThinkDelta(text.to_string()));
    }

    async fn tool_start(&mut self, id: &str, name: &str, arguments: &str) {
        let _ = self.tx.send(AgentEvent::ToolStart {
            id: id.to_string(),
            name: name.to_string(),
            arguments: arguments.to_string(),
        });
    }

    async fn tool_end(&mut self, id: &str, name: &str, ok: bool, result: &str) {
        let _ = self.tx.send(AgentEvent::ToolEnd {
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
        _delay_ms: u64,
        reason: &str,
    ) {
        let _ = self.tx.send(AgentEvent::StepRetrying {
            next_attempt,
            max_attempts,
            reason: reason.to_string(),
        });
    }

    async fn approve(&mut self, name: &str, arguments: &str) -> bool {
        let (respond, response) = oneshot::channel();
        let sent = self.tx.send(AgentEvent::ApprovalRequest {
            name: name.to_string(),
            arguments: arguments.to_string(),
            respond,
        });
        if sent.is_err() {
            return false;
        }
        // Deny when the UI goes away before answering.
        response.await.unwrap_or(false)
    }

    async fn ask_user(
        &mut self,
        questions: &[lmcode_core::tools::ask_user::UserQuestion],
    ) -> lmcode_core::tools::ask_user::AskUserAnswer {
        let (respond, response) = oneshot::channel();
        let sent = self.tx.send(AgentEvent::QuestionRequest {
            questions: questions.to_vec(),
            respond,
        });
        if sent.is_err() {
            return lmcode_core::tools::ask_user::AskUserAnswer::Unsupported;
        }
        response
            .await
            .unwrap_or(lmcode_core::tools::ask_user::AskUserAnswer::Payload(
                serde_json::Value::Null,
            ))
    }

    async fn notice(&mut self, message: &str) {
        let _ = self.tx.send(AgentEvent::Notice(message.to_string()));
    }
}

/// Spawn the agent worker task (default config path).
pub fn spawn_agent_worker(
    agent: Agent,
    commands: mpsc::UnboundedReceiver<AgentCommand>,
    events: mpsc::UnboundedSender<AgentEvent>,
    display_name: String,
    mcp: lmcode_core::mcp_manager::McpManager,
) -> tokio::task::JoinHandle<()> {
    spawn_agent_worker_with_config(agent, commands, events, display_name, mcp, None)
}

/// Spawn the agent worker task and return its join handle so the TUI can await
/// clean shutdown (including exit memory extraction).
pub fn spawn_agent_worker_with_config(
    mut agent: Agent,
    mut commands: mpsc::UnboundedReceiver<AgentCommand>,
    events: mpsc::UnboundedSender<AgentEvent>,
    display_name: String,
    mut mcp: lmcode_core::mcp_manager::McpManager,
    config_path: Option<std::path::PathBuf>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut bridge = TuiBridge::new(events.clone());
        let cwd = agent.cwd().to_path_buf();
        let session_store = lmcode_core::session::SessionStore::new();
        let mut current_model = display_name;
        while let Some(command) = commands.recv().await {
            match command {
                AgentCommand::Turn(input) => {
                    let _ = events.send(AgentEvent::TurnStarted);
                    let result = agent.run_turn(&input, &mut bridge).await;
                    let (interrupted, hit_step_limit) = match &result {
                        Ok(outcome) => (outcome.interrupted, outcome.hit_step_limit),
                        Err(_) => (false, false),
                    };
                    if let Err(error) = result {
                        let _ = events.send(AgentEvent::Error(error.to_string()));
                    }
                    let _ = events.send(AgentEvent::TurnFinished {
                        interrupted,
                        hit_step_limit,
                    });
                    emit_status(&events, &agent).await;
                }
                AgentCommand::Clear => {
                    agent.clear_history();
                    let _ = events.send(AgentEvent::Notice("history cleared".to_string()));
                    emit_status(&events, &agent).await;
                }
                AgentCommand::SwitchModel(alias) => {
                    match switch_model(&alias, config_path.as_deref()) {
                        Ok(switch) => {
                            agent.set_provider(switch.provider);
                            agent.set_image_in(switch.image_in);
                            agent.set_compaction_limits(
                                switch.max_context_size.unwrap_or(0),
                                switch.max_output_size.unwrap_or(8192),
                            );
                            let _ = agent.persist_model(&alias);
                            current_model = switch.display_name.clone();
                            let _ = events.send(AgentEvent::Notice(format!(
                                "model switched to {}",
                                switch.display_name
                            )));
                            let _ = events.send(AgentEvent::SessionReady {
                                model: switch.display_name,
                                session: agent.session_id().unwrap_or_default().to_string(),
                            });
                            emit_status(&events, &agent).await;
                        }
                        Err(error) => {
                            let _ = events.send(AgentEvent::Error(error.to_string()));
                        }
                    }
                }
                AgentCommand::SwitchSession(id) => match session_store.load(&cwd, &id) {
                    Ok(session) => {
                        let saved_thinking = session.state.thinking.trim().to_string();
                        let saved_permission = session.state.permission.clone();
                        let saved_plan_mode = session.state.plan_mode;
                        agent.attach_session(session);
                        if !saved_thinking.is_empty() && !saved_thinking.eq_ignore_ascii_case("off")
                        {
                            agent.set_thinking_level(Some(saved_thinking.to_ascii_lowercase()));
                        }
                        if let Some(mode) = saved_permission.as_deref().map(str::trim) {
                            match mode {
                                "manual" => agent.set_permission_mode(
                                    lmcode_core::config::PermissionMode::Manual,
                                ),
                                "auto" => agent
                                    .set_permission_mode(lmcode_core::config::PermissionMode::Auto),
                                "yolo" => agent
                                    .set_permission_mode(lmcode_core::config::PermissionMode::Yolo),
                                _ => {}
                            }
                        }
                        let plan_active = {
                            let plan_handle = agent.plan_handle();
                            let mut plan = plan_handle.lock().await;
                            if saved_plan_mode && !plan.is_active() {
                                let _ = plan.enter(&lmcode_core::config::lmcode_home(), false);
                            } else if !saved_plan_mode && plan.is_active() {
                                plan.exit();
                            }
                            plan.is_active()
                        };
                        let entries = crate::app::replay_messages(agent.history());
                        let _ = events.send(AgentEvent::SessionReplaced {
                            model: current_model.clone(),
                            session: id.clone(),
                            entries,
                            permission: agent.permission_mode(),
                            plan_active,
                            context_tokens: agent.current_context_tokens(),
                        });
                        let _ = events.send(AgentEvent::Notice(format!("resumed session {id}")));
                    }
                    Err(error) => {
                        let _ = events.send(AgentEvent::Error(error.to_string()));
                    }
                },
                AgentCommand::Plan(args) => {
                    let arg = args.trim().to_ascii_lowercase();
                    let home = lmcode_core::config::lmcode_home();
                    let plan_handle = agent.plan_handle();
                    let mut plan = plan_handle.lock().await;
                    let msg = match arg.as_str() {
                        "" => {
                            if plan.is_active() {
                                plan.exit();
                                let _ = agent.persist_plan_mode(false);
                                Ok("plan mode disabled".to_string())
                            } else {
                                plan.enter(&home, false)
                                    .map(|path| {
                                        let _ = agent.persist_plan_mode(true);
                                        format!("plan mode active — {}", path.display())
                                    })
                                    .map_err(|e| e.to_string())
                            }
                        }
                        "on" => plan
                            .enter(&home, false)
                            .map(|path| {
                                let _ = agent.persist_plan_mode(true);
                                format!("plan mode active — {}", path.display())
                            })
                            .map_err(|e| e.to_string()),
                        "off" => {
                            plan.exit();
                            let _ = agent.persist_plan_mode(false);
                            Ok("plan mode disabled".to_string())
                        }
                        "clear" => {
                            if let Some(path) = plan.plan_path().map(std::path::Path::to_path_buf) {
                                let _ = std::fs::remove_file(path);
                            }
                            plan.exit();
                            let _ = agent.persist_plan_mode(false);
                            Ok("plan cleared and plan mode disabled".to_string())
                        }
                        "status" => {
                            if plan.is_active() {
                                Ok(format!(
                                    "plan mode: active ({})",
                                    plan.plan_path()
                                        .map(|p| p.display().to_string())
                                        .unwrap_or_default()
                                ))
                            } else {
                                Ok("plan mode: inactive".to_string())
                            }
                        }
                        other => Err(format!(
                            "unknown /plan argument `{other}` (use on | off | clear | status)"
                        )),
                    };
                    drop(plan);
                    match msg {
                        Ok(text) => {
                            let _ = events.send(AgentEvent::Notice(text));
                        }
                        Err(err) => {
                            let _ = events.send(AgentEvent::Error(err));
                        }
                    }
                    emit_status(&events, &agent).await;
                }
                AgentCommand::Compact(instruction) => {
                    let instr = instruction.trim();
                    let opt = (!instr.is_empty()).then_some(instr);
                    match agent.compact_now(opt).await {
                        Ok(outcome) => {
                            let entries = crate::app::replay_messages(agent.history());
                            let plan_active = agent.plan_handle().lock().await.is_active();
                            let _ = events.send(AgentEvent::SessionReplaced {
                                model: current_model.clone(),
                                session: agent.session_id().unwrap_or_default().to_string(),
                                entries,
                                permission: agent.permission_mode(),
                                plan_active,
                                context_tokens: agent.current_context_tokens(),
                            });
                            let _ = events.send(AgentEvent::Notice(format!(
                                "compacted {} message(s): {} → {} estimated tokens",
                                outcome.compacted_count,
                                outcome.tokens_before,
                                outcome.tokens_after
                            )));
                        }
                        Err(error) => {
                            let _ = events.send(AgentEvent::Error(error.to_string()));
                        }
                    }
                }
                AgentCommand::Revoke(count) => {
                    let before = agent.history().len();
                    agent.undo(count);
                    let after = agent.history().len();
                    let _ = agent.save_session();
                    if before == after {
                        let _ = events.send(AgentEvent::Notice("nothing to revoke".to_string()));
                    } else {
                        let entries = crate::app::replay_messages(agent.history());
                        let plan_active = agent.plan_handle().lock().await.is_active();
                        let _ = events.send(AgentEvent::SessionReplaced {
                            model: current_model.clone(),
                            session: agent.session_id().unwrap_or_default().to_string(),
                            entries,
                            permission: agent.permission_mode(),
                            plan_active,
                            context_tokens: agent.current_context_tokens(),
                        });
                        let _ = events
                            .send(AgentEvent::Notice(format!("revoked last {count} turn(s)")));
                    }
                }
                AgentCommand::SetPermission(mode) => {
                    agent.set_permission_mode(mode);
                    let mode_name = match mode {
                        lmcode_core::config::PermissionMode::Manual => "manual",
                        lmcode_core::config::PermissionMode::Auto => "auto",
                        lmcode_core::config::PermissionMode::Yolo => "yolo",
                    };
                    let _ = agent.persist_permission(mode_name);
                    let _ = events.send(AgentEvent::Notice(format!(
                        "permission mode set to {mode_name}"
                    )));
                    emit_status(&events, &agent).await;
                }
                AgentCommand::Rename(title) => match agent.rename_session(&title) {
                    Ok(()) => {
                        let _ = events.send(AgentEvent::Notice(format!(
                            "session renamed to \"{}\"",
                            title.trim()
                        )));
                    }
                    Err(error) => {
                        let _ = events.send(AgentEvent::Error(error.to_string()));
                    }
                },
                AgentCommand::ListSkills => {
                    let skills = lmcode_core::skill::discover_skills(&cwd);
                    if skills.is_empty() {
                        let _ = events.send(AgentEvent::Notice("no skills discovered".to_string()));
                    } else {
                        let summary = skills
                            .iter()
                            .map(|s| format!("  /{} — {}", s.name, s.description))
                            .collect::<Vec<_>>()
                            .join("\n");
                        let _ = events.send(AgentEvent::Notice(format!(
                            "available skills ({}):\n{summary}",
                            skills.len()
                        )));
                    }
                }
                AgentCommand::McpCyclePolicy(name) => {
                    use lmcode_core::mcp_manager::{McpToolPolicy, McpToolPolicyMode};
                    let current = mcp
                        .statuses()
                        .into_iter()
                        .find(|s| s.name == name)
                        .and_then(|s| s.tool_policy);
                    let next_default = match current.as_ref().and_then(|p| p.default) {
                        None => Some(McpToolPolicyMode::Allow),
                        Some(McpToolPolicyMode::Allow) => Some(McpToolPolicyMode::Ask),
                        Some(McpToolPolicyMode::Ask) => Some(McpToolPolicyMode::Blocked),
                        Some(McpToolPolicyMode::Blocked) => None,
                    };
                    let tools = current.map(|p| p.tools).unwrap_or_default();
                    let next_policy = if next_default.is_none() && tools.is_empty() {
                        None
                    } else {
                        Some(McpToolPolicy {
                            default: next_default,
                            tools,
                        })
                    };
                    let label = match next_default {
                        Some(McpToolPolicyMode::Allow) => "allow",
                        Some(McpToolPolicyMode::Ask) => "ask",
                        Some(McpToolPolicyMode::Blocked) => "blocked",
                        None => "inherit",
                    };
                    match mcp.set_tool_policy(&name, next_policy) {
                        Ok(Some(path)) => {
                            let _ = events.send(AgentEvent::Notice(format!(
                                "{name} toolPolicy → {label} (saved to {})",
                                path.display()
                            )));
                        }
                        Ok(None) => {
                            let _ = events.send(AgentEvent::Notice(format!(
                                "{name} toolPolicy → {label} (runtime only)"
                            )));
                        }
                        Err(error) => {
                            let _ = events.send(AgentEvent::Error(error.to_string()));
                        }
                    }
                    emit_mcp_status(&events, &mcp);
                }
                AgentCommand::McpToggle(name) => {
                    let connected = mcp.statuses().iter().any(|s| {
                        s.name == name && s.status == lmcode_core::mcp_manager::McpStatus::Connected
                    });
                    let outcome = if connected {
                        let registered_names: Vec<String> = mcp
                            .tools_for(&name)
                            .into_iter()
                            .map(|tool| tool.name().to_string())
                            .collect();
                        match mcp.disable(&name).await {
                            Ok(()) => {
                                agent.remove_tools_by_names(&registered_names);
                                Ok(format!("{name} disabled"))
                            }
                            Err(error) => Err(error.to_string()),
                        }
                    } else {
                        match mcp.enable(&name).await {
                            Ok(tools) => {
                                let count = tools.len();
                                let new_names: Vec<String> =
                                    tools.iter().map(|t| t.name().to_string()).collect();
                                agent.remove_tools_by_names(&new_names);
                                agent.extend_tools(tools);
                                Ok(format!("{name} enabled · {count} tool(s)"))
                            }
                            Err(error) => Err(error.to_string()),
                        }
                    };
                    match outcome {
                        Ok(message) => {
                            let _ = events.send(AgentEvent::Notice(message));
                        }
                        Err(message) => {
                            let _ = events.send(AgentEvent::Error(message));
                        }
                    }
                    let servers = mcp
                        .statuses()
                        .iter()
                        .map(crate::app::McpServerInfo::from_status)
                        .collect();
                    let _ = events.send(AgentEvent::McpUpdated { servers });
                }
                AgentCommand::McpUninstall(name) => {
                    let registered_names: Vec<String> = mcp
                        .tools_for(&name)
                        .into_iter()
                        .map(|tool| tool.name().to_string())
                        .collect();
                    match mcp.uninstall(&name).await {
                        Ok(path) => {
                            agent.remove_tools_by_names(&registered_names);
                            let _ = events.send(AgentEvent::Notice(format!(
                                "uninstalled {name} from {}",
                                path.display()
                            )));
                        }
                        Err(error) => {
                            let _ = events.send(AgentEvent::Error(error.to_string()));
                        }
                    }
                    emit_mcp_status(&events, &mcp);
                }
                AgentCommand::McpInstall(name) => {
                    match crate::app::MCP_RECOMMENDATIONS
                        .iter()
                        .find(|recommendation| recommendation.name == name)
                    {
                        Some(recommendation) => {
                            let config = serde_json::json!({
                                "command": recommendation.command,
                                "args": recommendation.args,
                            });
                            match mcp.install(&name, &config).await {
                                Ok(()) => {
                                    let tools = mcp.tools_for(&name);
                                    let count = tools.len();
                                    agent.extend_tools(tools);
                                    let _ = events.send(AgentEvent::Notice(format!(
                                        "installed {name} · {count} tool(s)"
                                    )));
                                }
                                Err(error) => {
                                    let _ = events.send(AgentEvent::Error(error.to_string()));
                                }
                            }
                        }
                        None => {
                            let _ = events.send(AgentEvent::Error(format!(
                                "unknown MCP recommendation `{name}`"
                            )));
                        }
                    }
                    emit_mcp_status(&events, &mcp);
                }
                AgentCommand::Usage => {
                    let snapshot = agent.usage();
                    let mut message = format!(
                        "usage: {} in · {} out tokens",
                        snapshot.total.input_tokens, snapshot.total.output_tokens
                    );
                    if let Some(cache_read) = snapshot.total.cache_read_tokens {
                        message.push_str(&format!(" · {cache_read} cached"));
                    }
                    message.push_str(&format!(
                        " · {} LLM steps · {} tool calls · {} compactions",
                        snapshot.llm_steps, snapshot.tool_calls, snapshot.compactions
                    ));
                    if let Some(top) = snapshot.top_tools.first() {
                        message.push_str(&format!(" · top tool: {} ×{}", top.name, top.calls));
                    }
                    let _ = events.send(AgentEvent::Notice(message));
                }
                AgentCommand::CronTick => {
                    let now_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|duration| duration.as_millis() as u64)
                        .unwrap_or(0);
                    let fires = agent.cron_handle().lock().await.due_fires(now_ms);
                    if !fires.is_empty() {
                        for fire in &fires {
                            agent.queue_injection(lmcode_core::cron::render_cron_fire_xml(fire));
                            let _ = events
                                .send(AgentEvent::Notice(format!("cron fired: {}", fire.prompt)));
                        }
                        // The worker is serial, so it is idle here: start the
                        // turn so the fired prompt gets handled.
                        let _ = events.send(AgentEvent::TurnStarted);
                        let result = agent
                            .run_turn("A scheduled task has fired — handle it.", &mut bridge)
                            .await;
                        let (interrupted, hit_step_limit) = match &result {
                            Ok(outcome) => (outcome.interrupted, outcome.hit_step_limit),
                            Err(_) => (false, false),
                        };
                        if let Err(error) = result {
                            let _ = events.send(AgentEvent::Error(error.to_string()));
                        }
                        let _ = events.send(AgentEvent::TurnFinished {
                            interrupted,
                            hit_step_limit,
                        });
                        emit_status(&events, &agent).await;
                    }
                }
            }
        }
        agent.extract_memories_on_exit().await;
    })
}

async fn emit_status(events: &mpsc::UnboundedSender<AgentEvent>, agent: &Agent) {
    let plan_active = agent.plan_handle().lock().await.is_active();
    let _ = events.send(AgentEvent::StatusUpdated {
        permission: agent.permission_mode(),
        plan_active,
        context_tokens: agent.current_context_tokens(),
    });
}

/// Broadcast the current MCP server snapshot to the UI.
fn emit_mcp_status(
    events: &mpsc::UnboundedSender<AgentEvent>,
    mcp: &lmcode_core::mcp_manager::McpManager,
) {
    let servers = mcp
        .statuses()
        .iter()
        .map(crate::app::McpServerInfo::from_status)
        .collect();
    let _ = events.send(AgentEvent::McpUpdated { servers });
}

/// A resolved provider swap for `SwitchModel`.
struct ModelSwitch {
    provider: Arc<dyn lmcode_llm::provider::ChatProvider>,
    display_name: String,
    max_context_size: Option<u64>,
    max_output_size: Option<u64>,
    image_in: bool,
}

/// Resolve and build a provider for `alias` from config.toml.
fn switch_model(alias: &str, config_path: Option<&std::path::Path>) -> anyhow::Result<ModelSwitch> {
    let config = lmcode_core::config::load_config(config_path)?;
    let resolved = lmcode_core::config::resolve_model(&config, Some(alias))?;
    Ok(ModelSwitch {
        provider: lmcode_llm::providers::create_provider(resolved.clone().into_provider_config())?,
        display_name: resolved.display_name.clone(),
        max_context_size: resolved.max_context_size,
        max_output_size: resolved.max_output_size,
        image_in: resolved.image_in,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    fn bridge() -> (TuiBridge, mpsc::UnboundedReceiver<AgentEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (TuiBridge::new(tx), rx)
    }

    #[tokio::test]
    async fn deltas_and_tools_forward_to_the_channel() {
        let (mut bridge, mut rx) = bridge();
        bridge.text_delta("hello").await;
        bridge.think_delta("hmm").await;
        bridge.tool_start("tc1", "Read", "{\"path\":\"a\"}").await;
        bridge.tool_end("tc1", "Read", true, "ok").await;
        bridge.notice("note").await;

        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        assert_eq!(events.len(), 5);
        assert!(matches!(&events[0], AgentEvent::TextDelta(t) if t == "hello"));
        assert!(matches!(&events[1], AgentEvent::ThinkDelta(t) if t == "hmm"));
        match &events[2] {
            AgentEvent::ToolStart {
                id,
                name,
                arguments,
            } => {
                assert_eq!(id, "tc1");
                assert_eq!(name, "Read");
                assert!(arguments.contains("path"));
            }
            other => panic!("expected ToolStart, got {other:?}"),
        }
        match &events[3] {
            AgentEvent::ToolEnd {
                id,
                name,
                ok,
                result,
            } => {
                assert_eq!(id, "tc1");
                assert_eq!(name, "Read");
                assert!(*ok);
                assert_eq!(result, "ok");
            }
            other => panic!("expected ToolEnd, got {other:?}"),
        }
        assert!(matches!(&events[4], AgentEvent::Notice(t) if t == "note"));
    }

    #[tokio::test]
    async fn approve_round_trips_through_the_ui() {
        let (mut bridge, mut rx) = bridge();
        let responder = tokio::spawn(async move {
            match rx.recv().await {
                Some(AgentEvent::ApprovalRequest { name, respond, .. }) => {
                    assert_eq!(name, "Bash");
                    let _ = respond.send(true);
                }
                other => panic!("expected ApprovalRequest, got {other:?}"),
            }
        });
        let approved = bridge.approve("Bash", "{\"command\":\"ls\"}").await;
        assert!(approved);
        responder.await.unwrap();
    }

    #[tokio::test]
    async fn approve_denies_when_the_request_is_dropped_without_an_answer() {
        let (mut bridge, mut rx) = bridge();
        let responder = tokio::spawn(async move {
            if let Some(AgentEvent::ApprovalRequest { .. }) = rx.recv().await {
                // Drop `respond` unanswered — the oneshot closes.
            }
        });
        assert!(!bridge.approve("Bash", "{}").await);
        responder.await.unwrap();
    }

    #[tokio::test]
    async fn approve_denies_when_the_channel_is_gone() {
        let (mut bridge, rx) = bridge();
        drop(rx);
        assert!(!bridge.approve("Bash", "{}").await);
    }

    #[tokio::test]
    async fn ask_user_round_trips_through_question_request() {
        use lmcode_core::tools::ask_user::{AskUserAnswer, UserQuestion, UserQuestionOption};

        let (mut bridge, mut rx) = bridge();
        let questions = vec![UserQuestion {
            question: "Pick a target?".to_string(),
            header: "Target".to_string(),
            options: vec![
                UserQuestionOption {
                    label: "Rust".to_string(),
                    description: "Fast".to_string(),
                },
                UserQuestionOption {
                    label: "TS".to_string(),
                    description: "Familiar".to_string(),
                },
            ],
            multi_select: false,
        }];

        let responder = tokio::spawn(async move {
            match rx.recv().await {
                Some(AgentEvent::QuestionRequest { questions, respond }) => {
                    assert_eq!(questions.len(), 1);
                    assert_eq!(questions[0].header, "Target");
                    let _ = respond.send(AskUserAnswer::Payload(serde_json::json!({
                        "answers": { "Target": "Rust" }
                    })));
                }
                other => panic!("expected QuestionRequest, got {other:?}"),
            }
        });

        let answer = bridge.ask_user(&questions).await;
        assert_eq!(
            answer,
            AskUserAnswer::Payload(serde_json::json!({ "answers": { "Target": "Rust" } }))
        );
        responder.await.unwrap();
    }
}
