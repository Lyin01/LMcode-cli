//! MCP tool adapter — exposes remote MCP tools as local agent tools.

use std::path::Path;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use lmcode_llm::message::{ContentPart, ImageUrl};
use lmcode_mcp::{McpClient, McpToolDefinition, McpToolPolicy, McpToolPolicyMode};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use super::{Tool, ToolResult};

/// Wraps one MCP tool behind a shared server connection.
pub struct McpToolAdapter {
    client: Arc<Mutex<McpClient>>,
    server_name: String,
    qualified_name: String,
    tool: McpToolDefinition,
    policy: Arc<RwLock<Option<McpToolPolicy>>>,
}

impl McpToolAdapter {
    pub fn new(
        client: Arc<Mutex<McpClient>>,
        server_name: String,
        qualified_name: String,
        tool: McpToolDefinition,
    ) -> Self {
        Self {
            client,
            server_name,
            qualified_name,
            tool,
            policy: Arc::new(RwLock::new(None)),
        }
    }

    /// Attach a live-updatable per-server `toolPolicy`.
    pub fn with_policy(mut self, policy: Arc<RwLock<Option<McpToolPolicy>>>) -> Self {
        self.policy = policy;
        self
    }
}

#[async_trait]
impl Tool for McpToolAdapter {
    fn name(&self) -> &str {
        &self.qualified_name
    }

    fn description(&self) -> &str {
        self.tool
            .description
            .as_deref()
            .unwrap_or("MCP tool (no description provided by the server)")
    }

    fn parameters_schema(&self) -> serde_json::Value {
        self.tool
            .input_schema
            .clone()
            .unwrap_or_else(|| json!({"type": "object"}))
    }

    // MCP tools keep the default approval requirement and are treated as
    // unrestricted: a remote server can perform arbitrary side effects outside
    // the workspace sandbox and plan mode.
    fn unrestricted(&self) -> bool {
        true
    }

    fn mcp_tool_policy(&self) -> Option<McpToolPolicyMode> {
        self.policy
            .read()
            .ok()
            .and_then(|guard| guard.as_ref().and_then(|p| p.resolve(&self.tool.name)))
    }

    async fn execute(&self, arguments: &serde_json::Value, _cwd: &Path) -> Result<String, String> {
        let mut client = self.client.lock().await;
        client
            .call_tool(&self.tool.name, arguments.clone())
            .await
            .map_err(|error| format!("[{0}] {error}", self.server_name))
    }

    async fn execute_rich(
        &self,
        arguments: &serde_json::Value,
        _cwd: &Path,
    ) -> Result<ToolResult, String> {
        let raw = {
            let mut client = self.client.lock().await;
            client
                .call_tool_raw(&self.tool.name, arguments.clone())
                .await
                .map_err(|error| format!("[{0}] {error}", self.server_name))?
        };
        Ok(mcp_value_to_tool_result(&raw))
    }
}

fn mcp_value_to_tool_result(result: &Value) -> ToolResult {
    let is_error = result.get("isError").and_then(Value::as_bool) == Some(true);
    let mut parts: Vec<ContentPart> = Vec::new();
    let mut text_segments: Vec<String> = Vec::new();

    if let Some(content) = result.get("content").and_then(Value::as_array) {
        for item in content {
            match item.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(text) = item.get("text").and_then(Value::as_str) {
                        text_segments.push(text.to_string());
                        parts.push(ContentPart::Text {
                            text: text.to_string(),
                        });
                    }
                }
                Some("image") => {
                    if let Some(data) = item.get("data").and_then(Value::as_str)
                        && !data.is_empty()
                    {
                        let mime = item
                            .get("mimeType")
                            .and_then(Value::as_str)
                            .filter(|m| !m.is_empty())
                            .unwrap_or("image/png");
                        parts.push(ContentPart::ImageUrl {
                            image_url: ImageUrl {
                                url: format!("data:{mime};base64,{data}"),
                                id: None,
                            },
                        });
                    } else {
                        text_segments.push("[image content]".to_string());
                        parts.push(ContentPart::Text {
                            text: "[image content]".to_string(),
                        });
                    }
                }
                Some(other) => {
                    let placeholder = format!("[{other} content]");
                    text_segments.push(placeholder.clone());
                    parts.push(ContentPart::Text { text: placeholder });
                }
                None => {}
            }
        }
    }

    let has_media = parts
        .iter()
        .any(|part| !matches!(part, ContentPart::Text { .. }));
    if is_error {
        let mut text = text_segments.join("\n");
        if text.is_empty() {
            text = "tool reported an error".to_string();
        }
        return ToolResult::failure(format!("error: {text}"));
    }
    if has_media {
        if text_segments.is_empty() {
            parts.insert(
                0,
                ContentPart::Text {
                    text: "[image content]".to_string(),
                },
            );
        }
        return ToolResult::parts(parts, true);
    }
    let text = text_segments.join("\n");
    if text.is_empty() {
        ToolResult::success("(no output)")
    } else {
        ToolResult::success(text)
    }
}
