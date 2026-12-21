//! Runtime manager for MCP servers: connects at startup, tracks per-server
//! status, and supports enabling/disabling servers from the TUI `/mcp` panel.

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use tokio::sync::Mutex;

pub use lmcode_mcp::{McpToolPolicy, McpToolPolicyMode};

use lmcode_mcp::{McpClient, McpError, McpServerConfig};

use crate::tools::Tool;
use crate::tools::mcp::McpToolAdapter;

/// Hard per-server deadline during startup connect so one hung MCP server
/// never blocks CLI initialization indefinitely.
const STARTUP_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Connection state of one configured MCP server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpStatus {
    Connected,
    Disabled,
    Failed,
}

/// One server's state for the `/mcp` panel.
#[derive(Debug, Clone)]
pub struct McpServerStatus {
    pub name: String,
    pub status: McpStatus,
    pub tools: Vec<String>,
    pub error: Option<String>,
    pub tool_policy: Option<McpToolPolicy>,
}

struct ServerEntry {
    name: String,
    config: McpServerConfig,
    policy: Arc<RwLock<Option<McpToolPolicy>>>,
    client: Option<Arc<Mutex<McpClient>>>,
    tools: Vec<Arc<dyn Tool>>,
    error: Option<String>,
}

impl ServerEntry {
    fn status(&self) -> McpStatus {
        if self.client.is_some() {
            McpStatus::Connected
        } else if self.error.is_some() {
            McpStatus::Failed
        } else {
            McpStatus::Disabled
        }
    }
}

/// Owns MCP connections and their tool adapters for the whole process.
pub struct McpManager {
    cwd: PathBuf,
    servers: Vec<ServerEntry>,
}

impl McpManager {
    /// Load config and connect to every server, returning the manager, the
    /// tools to register with the agent, and `(ok, message)` log lines.
    pub async fn start_all(cwd: &Path) -> (Self, Vec<Arc<dyn Tool>>, Vec<(bool, String)>) {
        let mut manager = Self {
            cwd: cwd.to_path_buf(),
            servers: Vec::new(),
        };
        let mut tools: Vec<Arc<dyn Tool>> = Vec::new();
        let mut log: Vec<(bool, String)> = Vec::new();
        let sources = match lmcode_mcp::config::load_effective_sources(cwd) {
            Ok(sources) => sources,
            Err(error) => {
                log.push((false, format!("mcp config: {error}")));
                return (manager, tools, log);
            }
        };
        // Stable order keeps the panel deterministic while connecting servers concurrently.
        let project_mcp_path = cwd.join(".lmcode").join("mcp.json");
        let trust_project_mcp = std::env::var("LMCODE_TRUST_PROJECT_MCP")
            .ok()
            .is_some_and(|v| v.trim() == "1" || v.trim().eq_ignore_ascii_case("true"));
        let mut names: Vec<String> = sources.keys().cloned().collect();
        names.sort();
        let outcomes = futures_util::future::join_all(names.into_iter().map(|name| {
            let source = sources[&name].clone();
            let from_project = source.file_path == project_mcp_path;
            async move {
                let policy = Arc::new(RwLock::new(source.config.tool_policy.clone()));
                let mut entry = ServerEntry {
                    name: name.clone(),
                    config: source.config,
                    policy,
                    client: None,
                    tools: Vec::new(),
                    error: None,
                };
                if entry.config.disabled == Some(true) {
                    return (entry, (true, format!("mcp: {name} · disabled")));
                }
                if from_project && !trust_project_mcp {
                    return (
                        entry,
                        (
                            true,
                            format!(
                                "mcp: {name} · untrusted project config skipped (enable via /mcp or set LMCODE_TRUST_PROJECT_MCP=1)"
                            ),
                        ),
                    );
                }
                match tokio::time::timeout(STARTUP_CONNECT_TIMEOUT, connect_entry(&mut entry)).await
                {
                    Ok(Ok(())) => {
                        let msg = format!("mcp: {} · {} tool(s)", name, entry.tools.len());
                        (entry, (true, msg))
                    }
                    Ok(Err(error)) => {
                        let msg = format!("mcp {name}: {error}");
                        entry.error = Some(error.to_string());
                        (entry, (false, msg))
                    }
                    Err(_) => {
                        let error = McpError::Timeout {
                            server: name.clone(),
                            ms: STARTUP_CONNECT_TIMEOUT.as_millis() as u64,
                        };
                        let msg = format!("mcp {name}: {error}");
                        entry.error = Some(error.to_string());
                        (entry, (false, msg))
                    }
                }
            }
        }))
        .await;
        for (entry, log_line) in outcomes {
            if entry.client.is_some()
                && entry.error.is_none()
                && entry.config.disabled != Some(true)
            {
                tools.extend(entry.tools.iter().cloned());
            }
            log.push(log_line);
            manager.servers.push(entry);
        }
        (manager, tools, log)
    }

    /// Snapshot for the panel.
    pub fn statuses(&self) -> Vec<McpServerStatus> {
        self.servers
            .iter()
            .map(|entry| McpServerStatus {
                name: entry.name.clone(),
                status: entry.status(),
                tools: entry
                    .tools
                    .iter()
                    .map(|tool| tool.name().to_string())
                    .collect(),
                error: entry.error.clone(),
                tool_policy: entry.policy.read().ok().and_then(|g| g.clone()),
            })
            .collect()
    }

    /// Update a server's runtime `toolPolicy` and persist it to its effective `mcp.json` file.
    pub fn set_tool_policy(
        &mut self,
        name: &str,
        policy: Option<McpToolPolicy>,
    ) -> Result<Option<PathBuf>, McpError> {
        let entry = self
            .servers
            .iter_mut()
            .find(|entry| entry.name == name)
            .ok_or_else(|| McpError::Protocol(format!("unknown MCP server `{name}`")))?;
        let normalized = policy.filter(|p| !p.is_empty());
        entry.config.tool_policy = normalized.clone();
        if let Ok(mut guard) = entry.policy.write() {
            *guard = normalized.clone();
        }
        lmcode_mcp::config::set_server_tool_policy(&self.cwd, name, normalized.as_ref())
    }

    /// Stop a server: drop its client (killing a stdio child) and forget its
    /// tools. The caller unregisters the tools from the agent.
    pub async fn disable(&mut self, name: &str) -> Result<(), McpError> {
        let entry = self
            .servers
            .iter_mut()
            .find(|entry| entry.name == name)
            .ok_or_else(|| McpError::Protocol(format!("unknown MCP server `{name}`")))?;
        entry.client = None;
        entry.tools.clear();
        entry.error = None;
        Ok(())
    }

    /// Tools currently registered for a server (for wiring into the agent).
    pub fn tools_for(&self, name: &str) -> Vec<Arc<dyn Tool>> {
        self.servers
            .iter()
            .find(|entry| entry.name == name)
            .map(|entry| entry.tools.clone())
            .unwrap_or_default()
    }

    /// Uninstall: remove the definition from its source file and drop the
    /// server. Returns the config file that was modified.
    pub async fn uninstall(&mut self, name: &str) -> Result<PathBuf, McpError> {
        let Some(index) = self.servers.iter().position(|entry| entry.name == name) else {
            return Err(McpError::Protocol(format!("unknown MCP server `{name}`")));
        };
        let removed = lmcode_mcp::config::remove_server(&self.cwd, name)?;
        let Some(path) = removed else {
            return Err(McpError::Protocol(format!(
                "`{name}` is not defined in an MCP config file"
            )));
        };
        self.servers.remove(index);
        Ok(path)
    }

    /// Install a server into the user config and connect it immediately.
    pub async fn install(
        &mut self,
        name: &str,
        config: &serde_json::Value,
    ) -> Result<(), McpError> {
        let home = lmcode_mcp::config::lmcode_home();
        lmcode_mcp::config::upsert_user_server(&home, name, config)?;
        let parsed: McpServerConfig =
            serde_json::from_value(config.clone()).map_err(|error| McpError::Config {
                path: "<recommended>".to_string(),
                message: error.to_string(),
            })?;
        let policy = Arc::new(RwLock::new(parsed.tool_policy.clone()));
        let mut entry = ServerEntry {
            name: name.to_string(),
            config: parsed,
            policy,
            client: None,
            tools: Vec::new(),
            error: None,
        };
        if let Some(existing) = self.servers.iter().position(|entry| entry.name == name) {
            self.servers.remove(existing);
        }
        match tokio::time::timeout(STARTUP_CONNECT_TIMEOUT, connect_entry(&mut entry)).await {
            Ok(Ok(())) => {
                self.servers.push(entry);
                Ok(())
            }
            Ok(Err(error)) => {
                entry.error = Some(error.to_string());
                self.servers.push(entry);
                Err(error)
            }
            Err(_) => {
                let error = McpError::Timeout {
                    server: name.to_string(),
                    ms: STARTUP_CONNECT_TIMEOUT.as_millis() as u64,
                };
                entry.error = Some(error.to_string());
                self.servers.push(entry);
                Err(error)
            }
        }
    }

    /// (Re)connect a server and return the fresh tool adapters.
    /// Already-connected servers return their existing tools without spawning
    /// a duplicate process or tearing down a live connection.
    pub async fn enable(&mut self, name: &str) -> Result<Vec<Arc<dyn Tool>>, McpError> {
        let entry = self
            .servers
            .iter_mut()
            .find(|entry| entry.name == name)
            .ok_or_else(|| McpError::Protocol(format!("unknown MCP server `{name}`")))?;
        if entry.client.is_some() {
            return Ok(entry.tools.clone());
        }
        match tokio::time::timeout(STARTUP_CONNECT_TIMEOUT, connect_entry(entry)).await {
            Ok(Ok(())) => Ok(entry.tools.clone()),
            Ok(Err(error)) => {
                entry.client = None;
                entry.tools.clear();
                entry.error = Some(error.to_string());
                Err(error)
            }
            Err(_) => {
                let error = McpError::Timeout {
                    server: name.to_string(),
                    ms: STARTUP_CONNECT_TIMEOUT.as_millis() as u64,
                };
                entry.client = None;
                entry.tools.clear();
                entry.error = Some(error.to_string());
                Err(error)
            }
        }
    }
}

async fn connect_entry(entry: &mut ServerEntry) -> Result<(), McpError> {
    let client = Arc::new(Mutex::new(
        McpClient::connect(&entry.name, &entry.config).await?,
    ));
    {
        let mut guard = client.lock().await;
        guard.initialize().await?;
    }
    let definitions = {
        let mut guard = client.lock().await;
        guard.list_tools().await?
    };
    let mut tools: Vec<Arc<dyn Tool>> = Vec::new();
    for definition in definitions {
        let qualified = lmcode_mcp::qualify_tool_name(&entry.name, &definition.name);
        tools.push(Arc::new(
            McpToolAdapter::new(
                Arc::clone(&client),
                entry.name.clone(),
                qualified,
                definition,
            )
            .with_policy(Arc::clone(&entry.policy)),
        ));
    }
    entry.client = Some(client);
    entry.tools = tools;
    entry.error = None;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str) -> ServerEntry {
        ServerEntry {
            name: name.to_string(),
            config: McpServerConfig {
                command: Some("definitely-not-a-real-command".to_string()),
                args: Vec::new(),
                env: Default::default(),
                url: None,
                headers: Default::default(),
                tool_timeout_ms: None,
                disabled: None,
                tool_policy: None,
            },
            policy: Arc::new(RwLock::new(None)),
            client: None,
            tools: Vec::new(),
            error: None,
        }
    }

    #[test]
    fn entry_status_transitions() {
        let mut server = entry("alpha");
        assert_eq!(server.status(), McpStatus::Disabled);
        server.error = Some("boom".to_string());
        assert_eq!(server.status(), McpStatus::Failed);
        // A live client wins over a stale error.
        server.client = Some(Arc::new(Mutex::new(McpClient::Http(
            // A never-contacted HTTP client is fine for state checks.
            lmcode_mcp::http::HttpMcpClient::new(
                "alpha",
                &McpServerConfig {
                    command: None,
                    args: Vec::new(),
                    env: Default::default(),
                    url: Some("http://127.0.0.1:9/mcp".to_string()),
                    headers: Default::default(),
                    tool_timeout_ms: None,
                    disabled: None,
                    tool_policy: None,
                },
            )
            .unwrap(),
        ))));
        assert_eq!(server.status(), McpStatus::Connected);
    }

    #[tokio::test]
    async fn start_all_reports_spawn_failures_per_server() {
        // A config file with one bogus server, in an isolated home.
        let home = std::env::temp_dir().join(format!("lmcode-mcpmgr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(".lmcode")).unwrap();
        std::fs::write(
            home.join(".lmcode/mcp.json"),
            r#"{"mcpServers":{"broken":{"command":"definitely-not-a-real-command-xyz"}}}"#,
        )
        .unwrap();
        let cwd = std::env::temp_dir().join(format!("lmcode-mcpmgr-cwd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cwd);
        std::fs::create_dir_all(&cwd).unwrap();

        let servers =
            lmcode_mcp::config::load_servers_with_home(&cwd, &home.join(".lmcode")).unwrap();
        assert_eq!(servers.len(), 1);

        // Drive the manager against the bogus server directly.
        let mut manager = McpManager {
            cwd: cwd.clone(),
            servers: vec![entry("broken")],
        };
        let statuses = manager.statuses();
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].status, McpStatus::Disabled);

        let error = match manager.enable("broken").await {
            Err(error) => error,
            Ok(_) => panic!("expected enable to fail"),
        };
        assert!(
            matches!(error, McpError::Spawn { .. } | McpError::Io(_)),
            "unexpected error: {error:?}"
        );
        assert_eq!(manager.statuses()[0].status, McpStatus::Failed);

        // Disabling a failed server resets it to the disabled state.
        manager.disable("broken").await.unwrap();
        assert_eq!(manager.statuses()[0].status, McpStatus::Disabled);

        // Unknown servers are rejected.
        assert!(manager.disable("nope").await.is_err());
        assert!(manager.enable("nope").await.is_err());

        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&cwd);
    }
}
