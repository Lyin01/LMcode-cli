//! Streamable HTTP transport for MCP.
//!
//! POSTs single JSON-RPC messages to the server URL; responses are either
//! `application/json` (single response) or `text/event-stream` (SSE carrying
//! the response). Session continuity uses the `Mcp-Session-Id` header issued
//! during `initialize`, mirroring the TS client's transport behavior.

use std::collections::HashMap;
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{Value, json};

use crate::client::{McpToolDefinition, extract_result};
use crate::config::McpServerConfig;
use crate::error::McpError;

pub const DEFAULT_TIMEOUT_MS: u64 = 60_000;
const MIN_TIMEOUT_MS: u64 = 1_000;
const MAX_TIMEOUT_MS: u64 = 600_000;
const MAX_HTTP_JSON_BYTES: usize = 16 * 1024 * 1024;
const MAX_HTTP_ERROR_BYTES: usize = 64 * 1024;
const MAX_SSE_BYTES: usize = 16 * 1024 * 1024;
const PROTOCOL_VERSION: &str = "2024-11-05";
const CLIENT_NAME: &str = "lmcode";
const CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const SESSION_HEADER: &str = "mcp-session-id";

/// HTTP connection state for one MCP server.
pub struct HttpMcpClient {
    server_name: String,
    url: String,
    headers: HashMap<String, String>,
    client: reqwest::Client,
    session_id: Option<String>,
    next_id: u64,
    timeout: Duration,
}

impl HttpMcpClient {
    pub fn new(name: &str, config: &McpServerConfig) -> Result<Self, McpError> {
        let Some(raw_url) = config.url.clone().filter(|url| !url.trim().is_empty()) else {
            return Err(McpError::Config {
                path: name.to_string(),
                message: "http transport requires a `url`".to_string(),
            });
        };
        let parsed = reqwest::Url::parse(raw_url.trim()).map_err(|error| McpError::Config {
            path: name.to_string(),
            message: format!("invalid http transport URL: {error}"),
        })?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(McpError::Config {
                path: name.to_string(),
                message: format!(
                    "unsupported URL scheme `{}` (expected http or https)",
                    parsed.scheme()
                ),
            });
        }
        let timeout_ms = config
            .tool_timeout_ms
            .unwrap_or(DEFAULT_TIMEOUT_MS)
            .clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS);
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| McpError::Io(format!("failed to build HTTP client: {error}")))?;
        Ok(Self {
            server_name: name.to_string(),
            url: parsed.to_string(),
            headers: config.headers.clone(),
            client,
            session_id: None,
            next_id: 1,
            timeout: Duration::from_millis(timeout_ms),
        })
    }

    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    /// Perform the MCP handshake.
    pub async fn initialize(&mut self) -> Result<Value, McpError> {
        let result = self
            .request(
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": { "name": CLIENT_NAME, "version": CLIENT_VERSION }
                }),
            )
            .await?;
        self.notify("notifications/initialized", json!({})).await?;
        Ok(result)
    }

    /// Fetch the server's tool list (paginating across `nextCursor`, capped at 50 pages).
    pub async fn list_tools(&mut self) -> Result<Vec<McpToolDefinition>, McpError> {
        const MAX_PAGES: usize = 50;
        let mut all_tools: Vec<McpToolDefinition> = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let params = match &cursor {
                Some(token) => json!({ "cursor": token }),
                None => json!({}),
            };
            let result = self.request("tools/list", params).await?;
            let tools = result
                .get("tools")
                .cloned()
                .unwrap_or_else(|| Value::Array(vec![]));
            let page: Vec<McpToolDefinition> = serde_json::from_value(tools)
                .map_err(|error| McpError::Protocol(format!("invalid tools list: {error}")))?;
            all_tools.extend(page);
            cursor = result
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        Ok(all_tools)
    }

    /// Invoke a tool and return the raw MCP `tools/call` result JSON.
    pub async fn call_tool_raw(&mut self, name: &str, arguments: Value) -> Result<Value, McpError> {
        self.request(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        )
        .await
    }

    /// Invoke a tool and render its result to plain text.
    pub async fn call_tool(&mut self, name: &str, arguments: Value) -> Result<String, McpError> {
        let result = self.call_tool_raw(name, arguments).await?;
        Ok(crate::client::render_tool_result(&result))
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value, McpError> {
        let id = self.next_id;
        self.next_id += 1;
        let body = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let deadline = tokio::time::Instant::now()
            .checked_add(self.timeout)
            .unwrap_or_else(|| tokio::time::Instant::now() + Duration::from_millis(MAX_TIMEOUT_MS));
        let response = self.post_until(&body, deadline).await?;

        if let Some(session) = response
            .headers()
            .get(SESSION_HEADER)
            .and_then(|value| value.to_str().ok())
            .filter(|value| !value.is_empty())
        {
            self.session_id = Some(session.to_string());
        }

        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_string();

        if content_type.contains("text/event-stream") {
            match tokio::time::timeout_at(
                deadline,
                parse_sse_response(response, id, &self.server_name),
            )
            .await
            {
                Ok(res) => res,
                Err(_) => Err(McpError::Timeout {
                    server: self.server_name.clone(),
                    ms: self.timeout.as_millis() as u64,
                }),
            }
        } else {
            let bytes = match read_response_bytes_bounded(
                response,
                deadline,
                MAX_HTTP_JSON_BYTES,
                &self.server_name,
                self.timeout,
            )
            .await
            {
                Ok(bytes) => bytes,
                Err(error) => return Err(error),
            };
            let value: Value = serde_json::from_slice(&bytes)
                .map_err(|error| McpError::Protocol(format!("invalid JSON response: {error}")))?;
            extract_result(value, &self.server_name)
        }
    }

    async fn notify(&mut self, method: &str, params: Value) -> Result<(), McpError> {
        let body = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        // Notifications get 202 Accepted with no body; errors here are fatal
        // for the handshake, so surface them.
        let deadline = tokio::time::Instant::now()
            .checked_add(self.timeout)
            .unwrap_or_else(|| tokio::time::Instant::now() + Duration::from_millis(MAX_TIMEOUT_MS));
        let _ = self.post_until(&body, deadline).await?;
        Ok(())
    }

    async fn post_until(
        &self,
        body: &Value,
        deadline: tokio::time::Instant,
    ) -> Result<reqwest::Response, McpError> {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            reqwest::header::HeaderValue::from_static("application/json"),
        );
        headers.insert(
            reqwest::header::ACCEPT,
            reqwest::header::HeaderValue::from_static("application/json, text/event-stream"),
        );
        if let Some(session) = &self.session_id
            && let Ok(val) = reqwest::header::HeaderValue::from_str(session)
        {
            headers.insert(
                reqwest::header::HeaderName::from_static(SESSION_HEADER),
                val,
            );
        }
        for (name, value) in &self.headers {
            if let (Ok(header_name), Ok(header_value)) = (
                reqwest::header::HeaderName::from_bytes(name.as_bytes()),
                reqwest::header::HeaderValue::from_str(value),
            ) {
                headers.insert(header_name, header_value);
            }
        }
        let request = self.client.post(&self.url).headers(headers).json(body);

        let response = match tokio::time::timeout_at(deadline, request.send()).await {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => return Err(McpError::Io(error.to_string())),
            Err(_) => {
                return Err(McpError::Timeout {
                    server: self.server_name.clone(),
                    ms: self.timeout.as_millis() as u64,
                });
            }
        };

        let status = response.status();
        if !status.is_success() {
            let body = read_error_body_bounded(response, deadline, MAX_HTTP_ERROR_BYTES).await;
            return Err(McpError::Server {
                server: self.server_name.clone(),
                message: format!("HTTP {}: {}", status.as_u16(), body.trim()),
            });
        }
        Ok(response)
    }
}

async fn read_response_bytes_bounded(
    response: reqwest::Response,
    deadline: tokio::time::Instant,
    max_bytes: usize,
    server_name: &str,
    timeout: Duration,
) -> Result<Vec<u8>, McpError> {
    if let Some(len) = response.content_length()
        && len as usize > max_bytes
    {
        return Err(McpError::Protocol(format!(
            "HTTP response from `{server_name}` exceeded {max_bytes} bytes limit"
        )));
    }
    let mut stream = response.bytes_stream();
    let mut out = Vec::new();
    while let Some(chunk) = match tokio::time::timeout_at(deadline, stream.next()).await {
        Ok(item) => item,
        Err(_) => {
            return Err(McpError::Timeout {
                server: server_name.to_string(),
                ms: timeout.as_millis() as u64,
            });
        }
    } {
        let bytes = chunk.map_err(|error| McpError::Io(error.to_string()))?;
        if out.len().saturating_add(bytes.len()) > max_bytes {
            return Err(McpError::Protocol(format!(
                "HTTP response from `{server_name}` exceeded {max_bytes} bytes limit"
            )));
        }
        out.extend_from_slice(&bytes);
    }
    Ok(out)
}

async fn read_error_body_bounded(
    response: reqwest::Response,
    deadline: tokio::time::Instant,
    max_bytes: usize,
) -> String {
    let mut stream = response.bytes_stream();
    let mut out = Vec::new();
    while let Ok(Some(Ok(bytes))) = tokio::time::timeout_at(deadline, stream.next()).await {
        let remaining = max_bytes.saturating_sub(out.len());
        if remaining == 0 {
            break;
        }
        out.extend_from_slice(&bytes[..bytes.len().min(remaining)]);
        if out.len() >= max_bytes {
            break;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn drain_valid_utf8(pending: &mut Vec<u8>) -> String {
    let mut out = String::new();
    loop {
        match std::str::from_utf8(pending) {
            Ok(valid) => {
                out.push_str(valid);
                pending.clear();
                break;
            }
            Err(error) => {
                let valid_up_to = error.valid_up_to();
                if valid_up_to > 0 {
                    out.push_str(
                        std::str::from_utf8(&pending[..valid_up_to]).expect("valid utf-8 prefix"),
                    );
                }
                match error.error_len() {
                    Some(invalid_len) => {
                        out.push('\u{FFFD}');
                        pending.drain(..valid_up_to + invalid_len);
                    }
                    None => {
                        pending.drain(..valid_up_to);
                        break;
                    }
                }
            }
        }
    }
    out
}

/// Read an SSE response stream until the JSON-RPC response with `id` arrives.
///
/// Decodes UTF-8 safely across chunk boundaries and assembles multi-line
/// `data:` frames delimited by blank lines.
async fn parse_sse_response(
    response: reqwest::Response,
    id: u64,
    server_name: &str,
) -> Result<Value, McpError> {
    let mut stream = response.bytes_stream();
    let mut pending_utf8: Vec<u8> = Vec::new();
    let mut buffer = String::new();
    let mut data_lines: Vec<String> = Vec::new();
    let mut total_sse_bytes: usize = 0;
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|error| McpError::Io(error.to_string()))?;
        total_sse_bytes = total_sse_bytes.saturating_add(bytes.len());
        if total_sse_bytes > MAX_SSE_BYTES {
            return Err(McpError::Protocol(format!(
                "SSE response from `{server_name}` exceeded {MAX_SSE_BYTES} bytes limit"
            )));
        }
        pending_utf8.extend_from_slice(&bytes);
        buffer.push_str(&drain_valid_utf8(&mut pending_utf8));
        while let Some(newline) = buffer.find('\n') {
            let line = buffer[..newline].trim_end_matches('\r').to_string();
            buffer.drain(..=newline);
            if line.is_empty() {
                if !data_lines.is_empty() {
                    let payload = data_lines.join("\n");
                    data_lines.clear();
                    if let Ok(value) = serde_json::from_str::<Value>(payload.trim())
                        && is_matching_rpc_response(&value, id)
                    {
                        return extract_result(value, server_name);
                    }
                }
                continue;
            }
            if let Some(data) = line.strip_prefix("data:") {
                let data = data.strip_prefix(' ').unwrap_or(data);
                data_lines.push(data.to_string());
                // Also support single-line JSON frames that arrive without a
                // trailing blank line before EOF or next message.
                if data_lines.len() == 1
                    && let Ok(value) = serde_json::from_str::<Value>(data.trim())
                    && is_matching_rpc_response(&value, id)
                {
                    return extract_result(value, server_name);
                }
            }
        }
    }
    if !pending_utf8.is_empty() {
        buffer.push_str(&String::from_utf8_lossy(&pending_utf8));
    }
    if !buffer.trim().is_empty() {
        for raw_line in buffer.lines() {
            let line = raw_line.trim_end_matches('\r');
            if let Some(data) = line.strip_prefix("data:") {
                let data = data.strip_prefix(' ').unwrap_or(data);
                data_lines.push(data.to_string());
            }
        }
    }
    if !data_lines.is_empty() {
        let payload = data_lines.join("\n");
        if let Ok(value) = serde_json::from_str::<Value>(payload.trim())
            && is_matching_rpc_response(&value, id)
        {
            return extract_result(value, server_name);
        }
    }
    Err(McpError::Disconnected(server_name.to_string()))
}

fn is_matching_rpc_response(value: &Value, id: u64) -> bool {
    value.get("id").and_then(Value::as_u64) == Some(id)
        && value.get("method").is_none()
        && (value.get("result").is_some() || value.get("error").is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_config_requires_url() {
        let config = McpServerConfig {
            command: None,
            args: vec![],
            env: Default::default(),
            url: None,
            headers: Default::default(),
            tool_timeout_ms: None,
            disabled: None,
            tool_policy: None,
        };
        assert!(HttpMcpClient::new("no-url", &config).is_err());
    }

    #[test]
    fn http_config_accepts_url_and_headers() {
        let config = McpServerConfig {
            command: None,
            args: vec![],
            env: Default::default(),
            url: Some("https://example.com/mcp".to_string()),
            headers: HashMap::from([("x-api-key".to_string(), "k".to_string())]),
            tool_timeout_ms: Some(5_000),
            disabled: None,
            tool_policy: None,
        };
        let client = HttpMcpClient::new("http-server", &config).unwrap();
        assert_eq!(client.server_name(), "http-server");
        assert_eq!(client.session_id(), None);
        assert_eq!(client.timeout.as_millis(), 5_000);
    }

    #[test]
    fn http_config_rejects_non_http_scheme_and_clamps_timeout() {
        let bad = McpServerConfig {
            command: None,
            args: vec![],
            env: Default::default(),
            url: Some("file:///etc/passwd".to_string()),
            headers: Default::default(),
            tool_timeout_ms: None,
            disabled: None,
            tool_policy: None,
        };
        assert!(HttpMcpClient::new("bad-scheme", &bad).is_err());

        let huge = McpServerConfig {
            command: None,
            args: vec![],
            env: Default::default(),
            url: Some("https://example.com/mcp".to_string()),
            headers: Default::default(),
            tool_timeout_ms: Some(u64::MAX),
            disabled: None,
            tool_policy: None,
        };
        let client = HttpMcpClient::new("clamped", &huge).unwrap();
        assert_eq!(client.timeout.as_millis(), MAX_TIMEOUT_MS as u128);
    }

    #[test]
    fn sse_rpc_matcher_ignores_server_initiated_requests_with_same_id() {
        let server_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "sampling/createMessage",
            "params": {}
        });
        assert!(
            !is_matching_rpc_response(&server_req, 1),
            "server-initiated request sharing id=1 must not match client response"
        );
        let notif = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/progress",
            "params": {}
        });
        assert!(!is_matching_rpc_response(&notif, 1));
        let ok_resp = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": { "tools": [] }
        });
        assert!(is_matching_rpc_response(&ok_resp, 1));
        let err_resp = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "error": { "code": -32601, "message": "not found" }
        });
        assert!(is_matching_rpc_response(&err_resp, 1));
    }
}
