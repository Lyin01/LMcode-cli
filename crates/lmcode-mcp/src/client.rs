//! Stdio MCP client: spawns a server process and speaks newline-delimited
//! JSON-RPC 2.0 over its stdin/stdout.

use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

use crate::config::McpServerConfig;
use crate::error::McpError;

pub const DEFAULT_TOOL_TIMEOUT_MS: u64 = 60_000;
const MAX_STDIO_LINE_BYTES: usize = 16 * 1024 * 1024;
const PROTOCOL_VERSION: &str = "2024-11-05";
const CLIENT_NAME: &str = "lmcode";
const CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// One tool advertised by an MCP server.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct McpToolDefinition {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default, rename = "inputSchema")]
    pub input_schema: Option<Value>,
}

/// A live connection to an MCP server over stdio.
pub struct StdioMcpClient {
    #[allow(dead_code)] // kept alive for `kill_on_drop`
    child: Child,
    #[cfg(windows)]
    #[allow(dead_code)]
    // kept alive to kill grandchild trees (e.g. cmd.exe -> node.exe) on drop
    job_guard: Option<WinJobGuard>,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    /// Persistent cancel-safe line assembly buffer so a timeout mid-frame never
    /// discards partial bytes and desynchronizes the JSON-RPC stream.
    read_buf: Vec<u8>,
    next_id: u64,
    tool_timeout: Duration,
    server_name: String,
}

impl StdioMcpClient {
    /// Spawn the server process and wire up its stdio pipes.
    pub async fn spawn(name: &str, config: &McpServerConfig) -> Result<Self, McpError> {
        let Some(executable) = config
            .command
            .as_deref()
            .map(str::trim)
            .filter(|command| !command.is_empty())
        else {
            return Err(McpError::Spawn {
                server: name.to_string(),
                message: "stdio transport requires a `command`".to_string(),
            });
        };
        let mut command = {
            #[cfg(windows)]
            {
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                let lower = executable.to_ascii_lowercase();
                let file_stem = std::path::Path::new(executable)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_ascii_lowercase)
                    .unwrap_or_else(|| lower.clone());
                let needs_cmd = lower.ends_with(".cmd")
                    || lower.ends_with(".bat")
                    || matches!(file_stem.as_str(), "npx" | "npm" | "pnpm" | "yarn" | "bunx");
                let mut cmd = if needs_cmd {
                    let mut c = Command::new("cmd");
                    c.arg("/C").arg(executable).args(&config.args);
                    c
                } else {
                    let mut c = Command::new(executable);
                    c.args(&config.args);
                    c
                };
                cmd.creation_flags(CREATE_NO_WINDOW);
                cmd
            }
            #[cfg(not(windows))]
            {
                let mut cmd = Command::new(executable);
                cmd.args(&config.args);
                cmd
            }
        };
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        for (key, value) in &config.env {
            command.env(key, value);
        }

        let mut child = command.spawn().map_err(|error| McpError::Spawn {
            server: name.to_string(),
            message: error.to_string(),
        })?;
        #[cfg(windows)]
        let job_guard = child.id().and_then(WinJobGuard::assign);
        let stdin = child.stdin.take().ok_or_else(|| McpError::Spawn {
            server: name.to_string(),
            message: "no stdin pipe".to_string(),
        })?;
        let stdout = child.stdout.take().ok_or_else(|| McpError::Spawn {
            server: name.to_string(),
            message: "no stdout pipe".to_string(),
        })?;

        Ok(Self {
            child,
            #[cfg(windows)]
            job_guard,
            stdin,
            stdout: BufReader::new(stdout),
            read_buf: Vec::new(),
            next_id: 1,
            tool_timeout: Duration::from_millis(
                config.tool_timeout_ms.unwrap_or(DEFAULT_TOOL_TIMEOUT_MS),
            ),
            server_name: name.to_string(),
        })
    }

    pub fn server_name(&self) -> &str {
        &self.server_name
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
        Ok(render_tool_result(&result))
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value, McpError> {
        let id = self.next_id;
        self.next_id += 1;
        self.send_line(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .await?;

        // Enforce an absolute deadline covering all incoming notifications so a
        // chatty server cannot keep resetting the timeout indefinitely.
        let deadline = tokio::time::Instant::now() + self.tool_timeout;
        loop {
            let line = self.read_line_until(deadline).await?;
            if line.trim().is_empty() {
                continue;
            }
            let value: Value = serde_json::from_str(&line).map_err(|error| {
                McpError::Protocol(format!("invalid JSON from server: {error}"))
            })?;
            // Server-initiated JSON-RPC request (carries both `id` and `method`,
            // e.g. `ping` or `roots/list`): respond immediately so the server
            // does not deadlock waiting for a client reply.
            if let (Some(req_id), Some(req_method)) =
                (value.get("id"), value.get("method").and_then(Value::as_str))
            {
                let reply = match req_method {
                    "ping" => json!({ "jsonrpc": "2.0", "id": req_id, "result": {} }),
                    "roots/list" => {
                        json!({ "jsonrpc": "2.0", "id": req_id, "result": { "roots": [] } })
                    }
                    _ => json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "error": { "code": -32601, "message": format!("Method not found: {req_method}") }
                    }),
                };
                self.send_line(&reply).await?;
                continue;
            }
            if value.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            return extract_result(value, &self.server_name);
        }
    }

    async fn notify(&mut self, method: &str, params: Value) -> Result<(), McpError> {
        self.send_line(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }))
        .await
    }

    async fn send_line(&mut self, message: &Value) -> Result<(), McpError> {
        let mut line = serde_json::to_string(message)
            .map_err(|error| McpError::Protocol(format!("failed to serialize request: {error}")))?;
        line.push('\n');
        let write_fut = async {
            self.stdin.write_all(line.as_bytes()).await?;
            self.stdin.flush().await
        };
        match tokio::time::timeout(self.tool_timeout, write_fut).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(McpError::Io(error.to_string())),
            Err(_) => Err(McpError::Timeout {
                server: self.server_name.clone(),
                ms: self.tool_timeout.as_millis() as u64,
            }),
        }
    }

    async fn read_line_until(
        &mut self,
        deadline: tokio::time::Instant,
    ) -> Result<String, McpError> {
        loop {
            if let Some(nl) = self.read_buf.iter().position(|&b| b == b'\n') {
                let line_bytes: Vec<u8> = self.read_buf.drain(..=nl).collect();
                return Ok(String::from_utf8_lossy(&line_bytes).into_owned());
            }
            if self.read_buf.len() > MAX_STDIO_LINE_BYTES {
                self.read_buf.clear();
                return Err(McpError::Protocol(format!(
                    "stdio frame from `{}` exceeded {MAX_STDIO_LINE_BYTES} bytes limit",
                    self.server_name
                )));
            }
            let consumed = match tokio::time::timeout_at(deadline, self.stdout.fill_buf()).await {
                Ok(Ok(buf)) => {
                    if buf.is_empty() {
                        if !self.read_buf.is_empty() {
                            let tail = std::mem::take(&mut self.read_buf);
                            return Ok(String::from_utf8_lossy(&tail).into_owned());
                        }
                        return Err(McpError::Disconnected(self.server_name.clone()));
                    }
                    let take = buf
                        .iter()
                        .position(|&b| b == b'\n')
                        .map(|p| p + 1)
                        .unwrap_or(buf.len());
                    if self.read_buf.len().saturating_add(take) > MAX_STDIO_LINE_BYTES {
                        let saw_newline = buf[..take].ends_with(b"\n");
                        self.stdout.consume(take);
                        self.read_buf.clear();
                        // Discard the rest of this oversized frame through the next `\n`
                        // so subsequent JSON-RPC responses stay synchronized.
                        if !saw_newline {
                            loop {
                                match tokio::time::timeout_at(deadline, self.stdout.fill_buf())
                                    .await
                                {
                                    Ok(Ok(rest)) if !rest.is_empty() => {
                                        if let Some(nl) = rest.iter().position(|&b| b == b'\n') {
                                            self.stdout.consume(nl + 1);
                                            break;
                                        }
                                        let len = rest.len();
                                        self.stdout.consume(len);
                                    }
                                    _ => break,
                                }
                            }
                        }
                        return Err(McpError::Protocol(format!(
                            "stdio frame from `{}` exceeded {MAX_STDIO_LINE_BYTES} bytes limit",
                            self.server_name
                        )));
                    }
                    self.read_buf.extend_from_slice(&buf[..take]);
                    take
                }
                Ok(Err(error)) => return Err(McpError::Io(error.to_string())),
                Err(_) => {
                    return Err(McpError::Timeout {
                        server: self.server_name.clone(),
                        ms: self.tool_timeout.as_millis() as u64,
                    });
                }
            };
            self.stdout.consume(consumed);
        }
    }
}

/// Extract `result` from a JSON-RPC response, mapping `error` to `McpError`.
pub(crate) fn extract_result(value: Value, server_name: &str) -> Result<Value, McpError> {
    if let Some(error) = value.get("error") {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        return Err(McpError::Server {
            server: server_name.to_string(),
            message: message.to_string(),
        });
    }
    Ok(value.get("result").cloned().unwrap_or(Value::Null))
}

/// Render an MCP tool result payload into plain text.
pub(crate) fn render_tool_result(result: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(content) = result.get("content").and_then(Value::as_array) {
        for item in content {
            match item.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(text) = item.get("text").and_then(Value::as_str) {
                        parts.push(text.to_string());
                    }
                }
                Some(other) => parts.push(format!("[{other} content]")),
                None => {}
            }
        }
    }
    let mut text = parts.join("\n");
    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        if text.is_empty() {
            text = "tool reported an error".to_string();
        }
        text = format!("error: {text}");
    }
    if text.is_empty() {
        text = "(no output)".to_string();
    }
    text
}

/// Unified client over both transports.
pub enum McpClient {
    Stdio(Box<StdioMcpClient>),
    Http(crate::http::HttpMcpClient),
}

impl McpClient {
    /// Build the right transport from config: `url` → HTTP, else stdio.
    pub async fn connect(name: &str, config: &McpServerConfig) -> Result<Self, McpError> {
        let has_url = config
            .url
            .as_deref()
            .map(|url| !url.trim().is_empty())
            .unwrap_or(false);
        if has_url {
            Ok(Self::Http(crate::http::HttpMcpClient::new(name, config)?))
        } else {
            Ok(Self::Stdio(Box::new(
                StdioMcpClient::spawn(name, config).await?,
            )))
        }
    }

    pub fn server_name(&self) -> &str {
        match self {
            Self::Stdio(client) => client.server_name(),
            Self::Http(client) => client.server_name(),
        }
    }

    pub async fn initialize(&mut self) -> Result<Value, McpError> {
        match self {
            Self::Stdio(client) => client.initialize().await,
            Self::Http(client) => client.initialize().await,
        }
    }

    pub async fn list_tools(&mut self) -> Result<Vec<McpToolDefinition>, McpError> {
        match self {
            Self::Stdio(client) => client.list_tools().await,
            Self::Http(client) => client.list_tools().await,
        }
    }

    pub async fn call_tool_raw(&mut self, name: &str, arguments: Value) -> Result<Value, McpError> {
        match self {
            Self::Stdio(client) => client.call_tool_raw(name, arguments).await,
            Self::Http(client) => client.call_tool_raw(name, arguments).await,
        }
    }

    pub async fn call_tool(&mut self, name: &str, arguments: Value) -> Result<String, McpError> {
        match self {
            Self::Stdio(client) => client.call_tool(name, arguments).await,
            Self::Http(client) => client.call_tool(name, arguments).await,
        }
    }
}

#[cfg(windows)]
mod win_job {
    use std::ffi::c_void;
    use std::mem::{size_of, zeroed};
    use std::ptr::null_mut;

    type Handle = *mut c_void;
    type Bool = i32;

    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    const PROCESS_SET_QUOTA: u32 = 0x0100;
    const PROCESS_TERMINATE: u32 = 0x0001;

    #[repr(C)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(job_attributes: *mut c_void, name: *const u16) -> Handle;
        fn SetInformationJobObject(
            job: Handle,
            info_class: u32,
            info: *const c_void,
            info_len: u32,
        ) -> Bool;
        fn OpenProcess(desired_access: u32, inherit_handle: Bool, process_id: u32) -> Handle;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> Bool;
        fn CloseHandle(object: Handle) -> Bool;
    }

    pub(crate) struct WinJobGuard {
        handle: isize,
    }

    impl WinJobGuard {
        pub(crate) fn assign(pid: u32) -> Option<Self> {
            if pid == 0 {
                return None;
            }
            unsafe {
                let job = CreateJobObjectW(null_mut(), std::ptr::null());
                if job.is_null() {
                    return None;
                }
                let guard = Self {
                    handle: job as isize,
                };
                let mut info: JobObjectExtendedLimitInformation = zeroed();
                info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                if SetInformationJobObject(
                    job,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                    (&raw const info).cast::<c_void>(),
                    size_of::<JobObjectExtendedLimitInformation>() as u32,
                ) == 0
                {
                    return None;
                }
                let proc_handle = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
                if proc_handle.is_null() {
                    return None;
                }
                let assigned = AssignProcessToJobObject(job, proc_handle);
                CloseHandle(proc_handle);
                if assigned == 0 {
                    return None;
                }
                Some(guard)
            }
        }
    }

    impl Drop for WinJobGuard {
        fn drop(&mut self) {
            if self.handle != 0 {
                unsafe {
                    CloseHandle(self.handle as Handle);
                }
                self.handle = 0;
            }
        }
    }
}

#[cfg(windows)]
use win_job::WinJobGuard;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_text_content_and_error_flag() {
        let ok = json!({"content": [{"type": "text", "text": "hello"}, {"type": "text", "text": "world"}]});
        assert_eq!(render_tool_result(&ok), "hello\nworld");

        let error = json!({"content": [{"type": "text", "text": "boom"}], "isError": true});
        assert_eq!(render_tool_result(&error), "error: boom");

        let image = json!({"content": [{"type": "image", "data": "..."}]});
        assert_eq!(render_tool_result(&image), "[image content]");

        let empty = json!({"content": []});
        assert_eq!(render_tool_result(&empty), "(no output)");
    }
}
