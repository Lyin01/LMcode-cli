//! MCP configuration loading — `~/.lmcode/mcp.json` plus project-local
//! `<cwd>/.lmcode/mcp.json`; project entries override same-named user entries.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::error::McpError;

static TMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Atomically write an MCP config file (temp sibling + fsync + rename) with
/// owner-only `0o600` permissions on Unix so tokens in `env`/`headers` are
/// never world-readable and interrupted writes never corrupt `mcp.json`.
fn write_mcp_file_atomic(path: &Path, content: &str) -> Result<(), McpError> {
    let config_error = |message: String| McpError::Config {
        path: path.display().to_string(),
        message,
    };
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(|error| config_error(error.to_string()))?;

    let stem = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("mcp.json");
    let pid = std::process::id();
    let seq = TMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{stem}.tmp.{pid}.{seq}"));

    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }

    let write_res = (|| -> std::io::Result<()> {
        let mut file = opts.open(&tmp_path)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(config_error(error.to_string()));
    }
    if let Err(error) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(config_error(error.to_string()));
    }
    Ok(())
}

/// Approval override tier for an MCP server or individual MCP tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpToolPolicyMode {
    Allow,
    Ask,
    Blocked,
}

/// Per-server approval policy (`toolPolicy` in `mcp.json`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpToolPolicy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<McpToolPolicyMode>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub tools: HashMap<String, McpToolPolicyMode>,
}

impl McpToolPolicy {
    /// Resolve the effective policy mode for `tool_name` (exact tool override wins over `default`).
    pub fn resolve(&self, tool_name: &str) -> Option<McpToolPolicyMode> {
        self.tools.get(tool_name).copied().or(self.default)
    }

    pub fn is_empty(&self) -> bool {
        self.default.is_none() && self.tools.is_empty()
    }
}

/// One `mcpServers.<name>` entry (stdio or Streamable HTTP transport).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct McpServerConfig {
    /// stdio transport: the executable to spawn.
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    /// HTTP transport: the Streamable HTTP endpoint.
    #[serde(default)]
    pub url: Option<String>,
    /// HTTP transport: extra request headers.
    #[serde(default)]
    pub headers: HashMap<String, String>,
    #[serde(default, rename = "toolTimeoutMs")]
    pub tool_timeout_ms: Option<u64>,
    #[serde(default)]
    pub disabled: Option<bool>,
    /// Per-server / per-tool approval override (`allow` / `ask` / `blocked`).
    #[serde(default, rename = "toolPolicy")]
    pub tool_policy: Option<McpToolPolicy>,
}

#[derive(Debug, Deserialize)]
struct McpFile {
    #[serde(default, rename = "mcpServers")]
    mcp_servers: HashMap<String, McpServerConfig>,
}

/// Resolve the LMcode home directory: `$LMCODE_HOME`, else `~/.lmcode`.
pub fn lmcode_home() -> PathBuf {
    if let Ok(value) = std::env::var("LMCODE_HOME") {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".lmcode")
}

/// Load enabled servers: user-level first, project-local overrides on top.
pub fn load_servers(cwd: &Path) -> Result<HashMap<String, McpServerConfig>, McpError> {
    load_servers_with_home(cwd, &lmcode_home())
}

/// Variant with an explicit home directory (tests avoid env mutation).
pub fn load_servers_with_home(
    cwd: &Path,
    home: &Path,
) -> Result<HashMap<String, McpServerConfig>, McpError> {
    let mut servers = HashMap::new();
    merge_file(&mut servers, &home.join("mcp.json"))?;
    merge_file(&mut servers, &cwd.join(".lmcode").join("mcp.json"))?;
    servers.retain(|_, config| config.disabled != Some(true));
    Ok(servers)
}

fn merge_file(servers: &mut HashMap<String, McpServerConfig>, path: &Path) -> Result<(), McpError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(_) => return Ok(()), // missing file is fine
    };
    let parsed: McpFile = serde_json::from_str(&text).map_err(|error| McpError::Config {
        path: path.display().to_string(),
        message: error.to_string(),
    })?;
    for (name, config) in parsed.mcp_servers {
        servers.insert(name, config);
    }
    Ok(())
}

/// Where a server definition came from (file + parsed config).
#[derive(Debug, Clone)]
pub struct McpServerSource {
    pub file_path: PathBuf,
    pub config: McpServerConfig,
}

/// Load every configured server with its source file (project overrides user,
/// `disabled` entries are kept so the `/mcp` panel can show and remove them).
pub fn load_effective_sources(cwd: &Path) -> Result<HashMap<String, McpServerSource>, McpError> {
    load_effective_sources_with_home(cwd, &lmcode_home())
}

/// Variant with an explicit home directory (tests avoid env mutation).
pub fn load_effective_sources_with_home(
    cwd: &Path,
    home: &Path,
) -> Result<HashMap<String, McpServerSource>, McpError> {
    let mut servers = HashMap::new();
    merge_file_sources(&mut servers, &home.join("mcp.json"))?;
    merge_file_sources(&mut servers, &cwd.join(".lmcode").join("mcp.json"))?;
    Ok(servers)
}

fn merge_file_sources(
    servers: &mut HashMap<String, McpServerSource>,
    path: &Path,
) -> Result<(), McpError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(_) => return Ok(()),
    };
    let parsed: McpFile = serde_json::from_str(&text).map_err(|error| McpError::Config {
        path: path.display().to_string(),
        message: error.to_string(),
    })?;
    for (name, config) in parsed.mcp_servers {
        servers.insert(
            name,
            McpServerSource {
                file_path: path.to_path_buf(),
                config,
            },
        );
    }
    Ok(())
}

/// Remove `name` from the file that defines it. Returns the file path when a
/// definition was actually removed (mirrors `removeEffectiveMcpServer`).
pub fn remove_server(cwd: &Path, name: &str) -> Result<Option<PathBuf>, McpError> {
    remove_server_with_home(cwd, &lmcode_home(), name)
}

/// Variant with an explicit home directory (tests avoid env mutation).
pub fn remove_server_with_home(
    cwd: &Path,
    home: &Path,
    name: &str,
) -> Result<Option<PathBuf>, McpError> {
    let sources = load_effective_sources_with_home(cwd, home)?;
    let Some(source) = sources.get(name) else {
        return Ok(None);
    };
    let path = source.file_path.clone();
    let text = std::fs::read_to_string(&path).map_err(|error| McpError::Config {
        path: path.display().to_string(),
        message: error.to_string(),
    })?;
    let mut document: serde_json::Value =
        serde_json::from_str(&text).map_err(|error| McpError::Config {
            path: path.display().to_string(),
            message: error.to_string(),
        })?;
    let removed = document
        .get_mut("mcpServers")
        .and_then(|value| value.as_object_mut())
        .and_then(|servers| servers.remove(name));
    if removed.is_none() {
        return Ok(None);
    }
    let serialized = serde_json::to_string_pretty(&document).map_err(|error| McpError::Config {
        path: path.display().to_string(),
        message: error.to_string(),
    })?;
    write_mcp_file_atomic(&path, &format!("{serialized}\n"))?;
    Ok(Some(path))
}

/// Insert or replace a server definition in the user-level `mcp.json`
/// (mirrors `upsertUserMcpServer`). A file that exists but is not valid JSON
/// aborts the write instead of being clobbered. Returns the written path.
pub fn upsert_user_server(
    home: &Path,
    name: &str,
    config: &serde_json::Value,
) -> Result<PathBuf, McpError> {
    let path = home.join("mcp.json");
    let config_error = |message: String| McpError::Config {
        path: path.display().to_string(),
        message,
    };
    if name.trim().is_empty() {
        return Err(config_error("MCP server name cannot be empty".to_string()));
    }
    let parsed: McpServerConfig = serde_json::from_value(config.clone()).map_err(|error| {
        config_error(format!("invalid MCP server config for `{name}`: {error}"))
    })?;
    let has_command = parsed
        .command
        .as_deref()
        .is_some_and(|c| !c.trim().is_empty());
    let has_url = parsed.url.as_deref().is_some_and(|u| !u.trim().is_empty());
    if !has_command && !has_url {
        return Err(config_error(format!(
            "invalid MCP server config for `{name}`: must specify non-empty `command` or `url`"
        )));
    }
    let mut document: serde_json::Value = match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).map_err(|error| {
            config_error(format!(
                "existing mcp.json is not valid JSON (refusing to overwrite): {error}"
            ))
        })?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
        Err(error) => return Err(config_error(error.to_string())),
    };
    let object = document
        .as_object_mut()
        .ok_or_else(|| config_error("top level must be a JSON object".to_string()))?;
    let servers = object
        .entry("mcpServers")
        .or_insert_with(|| serde_json::json!({}));
    let servers = servers
        .as_object_mut()
        .ok_or_else(|| config_error("`mcpServers` must be a JSON object".to_string()))?;
    servers.insert(name.to_string(), config.clone());
    let serialized =
        serde_json::to_string_pretty(&document).map_err(|error| config_error(error.to_string()))?;
    write_mcp_file_atomic(&path, &format!("{serialized}\n"))?;
    Ok(path)
}

/// Update (or clear) `toolPolicy` on `name`'s effective MCP config file.
/// Returns the modified file path, or `Ok(None)` when `name` is not defined in any config file.
pub fn set_server_tool_policy(
    cwd: &Path,
    name: &str,
    policy: Option<&McpToolPolicy>,
) -> Result<Option<PathBuf>, McpError> {
    set_server_tool_policy_with_home(cwd, &lmcode_home(), name, policy)
}

/// Variant with an explicit home directory (tests avoid env mutation).
pub fn set_server_tool_policy_with_home(
    cwd: &Path,
    home: &Path,
    name: &str,
    policy: Option<&McpToolPolicy>,
) -> Result<Option<PathBuf>, McpError> {
    let sources = load_effective_sources_with_home(cwd, home)?;
    let Some(source) = sources.get(name) else {
        return Ok(None);
    };
    let path = source.file_path.clone();
    let config_error = |message: String| McpError::Config {
        path: path.display().to_string(),
        message,
    };
    let text = std::fs::read_to_string(&path).map_err(|error| config_error(error.to_string()))?;
    let mut document: serde_json::Value =
        serde_json::from_str(&text).map_err(|error| config_error(error.to_string()))?;
    let Some(server_obj) = document
        .get_mut("mcpServers")
        .and_then(|value| value.as_object_mut())
        .and_then(|servers| servers.get_mut(name))
        .and_then(|entry| entry.as_object_mut())
    else {
        return Ok(None);
    };
    match policy.filter(|p| !p.is_empty()) {
        Some(policy) => {
            let value =
                serde_json::to_value(policy).map_err(|error| config_error(error.to_string()))?;
            server_obj.insert("toolPolicy".to_string(), value);
        }
        None => {
            server_obj.remove("toolPolicy");
        }
    }
    let serialized =
        serde_json::to_string_pretty(&document).map_err(|error| config_error(error.to_string()))?;
    write_mcp_file_atomic(&path, &format!("{serialized}\n"))?;
    Ok(Some(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_user_and_project_with_project_override() {
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".lmcode")).unwrap();
        std::fs::create_dir_all(project.path().join(".lmcode")).unwrap();
        std::fs::write(
            home.path().join(".lmcode/mcp.json"),
            r#"{"mcpServers":{"a":{"command":"echo","args":["hi"]},"b":{"command":"npx","disabled":true}}}"#,
        )
        .unwrap();
        std::fs::write(
            project.path().join(".lmcode/mcp.json"),
            r#"{"mcpServers":{"a":{"command":"override"}}}"#,
        )
        .unwrap();

        // No env mutation: the explicit-home variant keeps this test
        // suite-safe under parallel execution.
        let servers = load_servers_with_home(project.path(), &home.path().join(".lmcode")).unwrap();

        assert_eq!(servers.len(), 1, "disabled server filtered out");
        assert_eq!(
            servers["a"].command.as_deref(),
            Some("override"),
            "project overrides user"
        );
    }

    #[test]
    fn removes_the_effective_server_from_its_source_file() {
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".lmcode")).unwrap();
        std::fs::create_dir_all(project.path().join(".lmcode")).unwrap();
        std::fs::write(
            home.path().join(".lmcode/mcp.json"),
            r#"{"mcpServers":{"keep":{"command":"echo"},"gone":{"command":"npx"}},"other":1}"#,
        )
        .unwrap();
        std::fs::write(
            project.path().join(".lmcode/mcp.json"),
            r#"{"mcpServers":{"gone":{"command":"override"}}}"#,
        )
        .unwrap();

        // The project file wins, so removal targets it.
        let removed = remove_server_with_home(project.path(), &home.path().join(".lmcode"), "gone")
            .unwrap()
            .expect("server should be removed");
        assert_eq!(removed, project.path().join(".lmcode/mcp.json"));
        let project_text =
            std::fs::read_to_string(project.path().join(".lmcode/mcp.json")).unwrap();
        assert!(!project_text.contains("gone"), "{project_text}");
        // The user file is untouched (still defines `gone`).
        let user_text = std::fs::read_to_string(home.path().join(".lmcode/mcp.json")).unwrap();
        assert!(user_text.contains("gone"), "{user_text}");

        // Removing again now targets the user file; unrelated keys survive.
        let removed = remove_server_with_home(project.path(), &home.path().join(".lmcode"), "gone")
            .unwrap()
            .expect("server should be removed from the user file");
        assert_eq!(removed, home.path().join(".lmcode/mcp.json"));
        let user_text = std::fs::read_to_string(home.path().join(".lmcode/mcp.json")).unwrap();
        assert!(!user_text.contains("gone"), "{user_text}");
        assert!(user_text.contains("\"other\": 1"), "{user_text}");

        // Unknown servers are a no-op.
        assert!(
            remove_server_with_home(project.path(), &home.path().join(".lmcode"), "nope")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn upsert_user_server_creates_and_updates() {
        let home = tempfile::tempdir().unwrap();
        let target = home.path().join(".lmcode");
        let config = serde_json::json!({"command": "npx", "args": ["-y", "x"]});
        let path = upsert_user_server(&target, "alpha", &config).unwrap();
        assert_eq!(path, target.join("mcp.json"));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"alpha\""), "{text}");

        // Updating keeps other entries.
        let beta = serde_json::json!({"command": "beta"});
        upsert_user_server(&target, "beta", &beta).unwrap();
        let updated = serde_json::json!({"command": "npx2"});
        upsert_user_server(&target, "alpha", &updated).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("npx2"), "{text}");
        assert!(text.contains("\"beta\""), "{text}");
        // Atomic writes must leave no stray `.tmp.*` siblings behind.
        let leftover_tmps: Vec<_> = std::fs::read_dir(&target)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(
            leftover_tmps.is_empty(),
            "stray temp files: {leftover_tmps:?}"
        );
    }

    #[test]
    fn upsert_refuses_to_clobber_malformed_config() {
        let home = tempfile::tempdir().unwrap();
        let target = home.path().join(".lmcode");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("mcp.json"), "{not json").unwrap();
        let error =
            upsert_user_server(&target, "alpha", &serde_json::json!({"command": "x"})).unwrap_err();
        assert!(
            error.to_string().contains("refusing to overwrite"),
            "{error}"
        );
        // The malformed file is untouched.
        assert_eq!(
            std::fs::read_to_string(target.join("mcp.json")).unwrap(),
            "{not json"
        );
    }

    #[test]
    fn upsert_rejects_malformed_server_config_without_modifying_file() {
        let home = tempfile::tempdir().unwrap();
        let target = home.path().join(".lmcode");
        let valid = serde_json::json!({"command": "demo"});
        upsert_user_server(&target, "ok", &valid).unwrap();
        let before = std::fs::read_to_string(target.join("mcp.json")).unwrap();

        assert!(upsert_user_server(&target, "", &valid).is_err());
        assert!(upsert_user_server(&target, "bad", &serde_json::json!({"command": 123})).is_err());
        assert!(upsert_user_server(&target, "empty", &serde_json::json!({})).is_err());
        assert_eq!(
            std::fs::read_to_string(target.join("mcp.json")).unwrap(),
            before
        );
    }
}
