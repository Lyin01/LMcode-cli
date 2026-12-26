//! `Bash` tool — run a shell command and capture its combined output.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;

use super::Tool;

const MIN_TIMEOUT_MS: u64 = 100;
const DEFAULT_TIMEOUT_MS: u64 = 120_000;
const MAX_TIMEOUT_MS: u64 = 600_000;
const MAX_OUTPUT_LINES: usize = 400;
const MAX_OUTPUT_BYTES: usize = 128 * 1024;

pub struct BashTool {
    background: Option<std::sync::Arc<crate::background::BackgroundTaskManager>>,
}

impl BashTool {
    pub fn new() -> Self {
        Self { background: None }
    }

    /// Variant wired to the background task manager (`run_in_background`).
    pub fn with_background(
        manager: std::sync::Arc<crate::background::BackgroundTaskManager>,
    ) -> Self {
        Self {
            background: Some(manager),
        }
    }
}

impl Default for BashTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for BashTool {
    fn name(&self) -> &str {
        "Bash"
    }

    fn description(&self) -> &str {
        "Run a shell command in the working directory and return its combined output. \
         Windows: runs through Git Bash (`bash -c`). Unix: `sh -c`. Set \
         `run_in_background` for long-running commands (dev servers, watches); \
         read them back with the TaskOutput tool."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "Shell command to execute"
                },
                "timeout_ms": {
                    "type": "integer",
                    "description": "Timeout in milliseconds (default 120000, max 600000)"
                },
                "run_in_background": {
                    "type": "boolean",
                    "description": "Start the command detached and return immediately with a task id."
                }
            },
            "required": ["command"]
        })
    }

    fn unrestricted(&self) -> bool {
        true
    }

    fn supports_arg_rule(&self) -> bool {
        true
    }

    fn matches_rule(&self, arguments: &serde_json::Value, pattern: &str) -> bool {
        self.matches_rule_for_decision(arguments, pattern, true)
    }

    fn matches_rule_for_decision(
        &self,
        arguments: &serde_json::Value,
        pattern: &str,
        is_allow: bool,
    ) -> bool {
        let Some(command) = arguments["command"].as_str() else {
            return false;
        };
        super::matches_bash_rule(pattern, command.trim(), is_allow)
    }

    async fn execute(&self, arguments: &serde_json::Value, cwd: &Path) -> Result<String, String> {
        let command = arguments["command"]
            .as_str()
            .ok_or("missing `command` argument")?;
        if arguments["run_in_background"].as_bool() == Some(true) {
            let manager = self
                .background
                .as_ref()
                .ok_or("background tasks are not available in this configuration")?;
            let info = manager.spawn(command, cwd)?;
            return Ok(format!(
                "background task started: {}\noutput log: {}\nUse the TaskOutput tool to read its status and output.",
                info.id, info.output_path
            ));
        }
        let timeout_ms = resolve_timeout_ms(arguments["timeout_ms"].as_u64());

        let mut shell = shell_command();
        shell
            .arg(command)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        {
            // Place the shell in its own process group so a timeout kills the
            // entire subtree rather than stranding grandchildren.
            unsafe {
                shell.pre_exec(|| {
                    if libc_setpgid(0, 0) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }

        let mut child = shell
            .spawn()
            .map_err(|error| format!("failed to spawn shell: {error}"))?;
        let pid = child.id();
        // On Windows, attach the shell to a kill-on-close Job Object so every
        // descendant (including detached headless browsers whose shell parent
        // already exited) is atomically terminated when this command returns,
        // times out, or is cancelled.
        #[cfg(windows)]
        let job_guard = pid.and_then(crate::win_job::WinJobGuard::assign);
        #[cfg(windows)]
        let has_job_guard = job_guard.is_some();
        #[cfg(not(windows))]
        let has_job_guard = false;

        // Ensure future cancellation (Ctrl+C / abort) or surviving POSIX
        // process-group grandchildren are cleaned up reliably.
        struct ProcessTreeGuard {
            pid: Option<u32>,
        }
        impl ProcessTreeGuard {
            fn disarm(&mut self) {
                self.pid = None;
            }
        }
        impl Drop for ProcessTreeGuard {
            fn drop(&mut self) {
                if let Some(pid) = self.pid {
                    // Never block Tokio worker threads with synchronous `taskkill`
                    // during future cancellation.
                    if let Ok(handle) = tokio::runtime::Handle::try_current() {
                        handle.spawn_blocking(move || {
                            crate::background::kill_process_tree(pid);
                        });
                    } else {
                        let _ = std::thread::spawn(move || {
                            crate::background::kill_process_tree(pid);
                        });
                    }
                }
            }
        }
        let mut tree_guard = ProcessTreeGuard {
            pid: if has_job_guard { None } else { pid },
        };

        struct AbortOnDrop(Option<tokio::task::JoinHandle<Vec<u8>>>);
        impl AbortOnDrop {
            fn take(&mut self) -> Option<tokio::task::JoinHandle<Vec<u8>>> {
                self.0.take()
            }
        }
        impl Drop for AbortOnDrop {
            fn drop(&mut self) {
                if let Some(handle) = self.0.take() {
                    handle.abort();
                }
            }
        }

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let mut out_guard = AbortOnDrop(Some(tokio::spawn(read_bounded_stream(
            stdout,
            MAX_OUTPUT_BYTES * 4,
        ))));
        let mut err_guard = AbortOnDrop(Some(tokio::spawn(read_bounded_stream(
            stderr,
            MAX_OUTPUT_BYTES * 4,
        ))));

        let status =
            match tokio::time::timeout(Duration::from_millis(timeout_ms), child.wait()).await {
                Ok(Ok(status)) => {
                    // Immediately terminate any backgrounded grandchildren holding
                    // inherited stdout/stderr pipes so reader tasks hit EOF promptly
                    // instead of stalling until `timeout_ms`.
                    tree_guard.disarm();
                    #[cfg(unix)]
                    if let Some(pid) = pid {
                        unsafe {
                            libc_kill(-(pid as i32), 9);
                        }
                    }
                    #[cfg(windows)]
                    drop(job_guard);
                    status
                }
                Ok(Err(error)) => {
                    tree_guard.disarm();
                    #[cfg(windows)]
                    drop(job_guard);
                    return Err(format!("failed to run command: {error}"));
                }
                Err(_) => {
                    tree_guard.disarm();
                    #[cfg(windows)]
                    drop(job_guard);
                    if !has_job_guard && let Some(pid) = pid {
                        let _ = tokio::task::spawn_blocking(move || {
                            crate::background::kill_process_tree(pid);
                        })
                        .await;
                    }
                    return Err(format!("command timed out after {timeout_ms} ms"));
                }
            };

        const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
        let out_bytes = match out_guard.take() {
            Some(mut handle) => match tokio::time::timeout(DRAIN_TIMEOUT, &mut handle).await {
                Ok(Ok(bytes)) => bytes,
                Ok(Err(_)) => Vec::new(),
                Err(_) => {
                    handle.abort();
                    Vec::new()
                }
            },
            None => Vec::new(),
        };
        let err_bytes = match err_guard.take() {
            Some(mut handle) => match tokio::time::timeout(DRAIN_TIMEOUT, &mut handle).await {
                Ok(Ok(bytes)) => bytes,
                Ok(Err(_)) => Vec::new(),
                Err(_) => {
                    handle.abort();
                    Vec::new()
                }
            },
            None => Vec::new(),
        };

        let mut combined = String::new();
        let stdout = String::from_utf8_lossy(&out_bytes);
        let stderr = String::from_utf8_lossy(&err_bytes);
        if !stdout.is_empty() {
            combined.push_str(&stdout);
        }
        if !stderr.is_empty() {
            if !combined.is_empty() && !combined.ends_with('\n') {
                combined.push('\n');
            }
            combined.push_str(&stderr);
        }
        if !status.success() {
            let code = status
                .code()
                .map(|code| code.to_string())
                .unwrap_or_else(|| "terminated by signal".to_string());
            if !combined.is_empty() && !combined.ends_with('\n') {
                combined.push('\n');
            }
            combined.push_str(&format!("[exit code: {code}]"));
        }
        if combined.trim().is_empty() {
            combined.push_str("(no output)");
        }
        Ok(truncate_output(
            &combined,
            MAX_OUTPUT_LINES,
            MAX_OUTPUT_BYTES,
        ))
    }
}

/// Drain a child pipe into a bounded head+tail byte buffer while still draining
/// EOF so noisy commands cannot stall on a full pipe or cause OOM.
async fn read_bounded_stream<R>(stream: Option<R>, max_bytes: usize) -> Vec<u8>
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;
    let Some(mut reader) = stream else {
        return Vec::new();
    };
    let head_cap = max_bytes / 2;
    let tail_cap = max_bytes - head_cap;
    let mut head: Vec<u8> = Vec::new();
    let mut tail: std::collections::VecDeque<u8> = std::collections::VecDeque::new();
    let mut overflowed = false;
    let mut skipped: usize = 0;
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let mut slice = &chunk[..n];
                if !overflowed && head.len() < head_cap {
                    let take = (head_cap - head.len()).min(slice.len());
                    head.extend_from_slice(&slice[..take]);
                    slice = &slice[take..];
                }
                if !slice.is_empty() {
                    if !overflowed && head.len() >= head_cap {
                        overflowed = true;
                    }
                    for &byte in slice {
                        if tail.len() == tail_cap {
                            tail.pop_front();
                            skipped += 1;
                        }
                        tail.push_back(byte);
                    }
                }
            }
        }
    }
    if skipped > 0 {
        let notice = format!("\n... ({skipped} bytes omitted during streaming) ...\n");
        head.extend_from_slice(notice.as_bytes());
    }
    head.extend(tail);
    head
}

#[cfg(unix)]
unsafe extern "C" {
    #[link_name = "setpgid"]
    fn libc_setpgid(pid: i32, pgid: i32) -> i32;
    #[link_name = "kill"]
    fn libc_kill(pid: i32, sig: i32) -> i32;
}

fn is_wsl_bash_launcher(path: &Path) -> bool {
    let lower = path.to_string_lossy().to_ascii_lowercase();
    lower.ends_with(r"\system32\bash.exe") || lower.contains(r"\windowsapps\bash.exe")
}

pub(crate) fn shell_command() -> tokio::process::Command {
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        for path in [
            r"C:\Program Files\Git\bin\bash.exe",
            r"C:\Program Files (x86)\Git\bin\bash.exe",
        ] {
            if std::path::Path::new(path).exists() {
                let mut command = tokio::process::Command::new(path);
                command.arg("-c").creation_flags(CREATE_NO_WINDOW);
                return command;
            }
        }
        if let Ok(path_var) = std::env::var("PATH") {
            for entry in std::env::split_paths(&path_var) {
                let bash = entry.join("bash.exe");
                if bash.is_file() && !is_wsl_bash_launcher(&bash) {
                    let mut command = tokio::process::Command::new(bash);
                    command.arg("-c").creation_flags(CREATE_NO_WINDOW);
                    return command;
                }
            }
        }
        let mut command = tokio::process::Command::new("powershell");
        command
            .args(["-NoProfile", "-Command"])
            .creation_flags(CREATE_NO_WINDOW);
        command
    }
    #[cfg(not(windows))]
    {
        let mut command = tokio::process::Command::new("sh");
        command.arg("-c");
        command
    }
}

fn truncate_output(text: &str, max_lines: usize, max_bytes: usize) -> String {
    let line_capped = truncate_lines(text, max_lines);
    if line_capped.len() <= max_bytes {
        return line_capped;
    }
    let head_budget = max_bytes / 2;
    let tail_budget = max_bytes - head_budget;
    let mut head_end = head_budget.min(line_capped.len());
    while head_end > 0 && !line_capped.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = line_capped.len().saturating_sub(tail_budget);
    while tail_start < line_capped.len() && !line_capped.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    let omitted = tail_start.saturating_sub(head_end);
    format!(
        "{}\n... ({omitted} bytes omitted)\n{}",
        &line_capped[..head_end],
        &line_capped[tail_start..]
    )
}

fn resolve_timeout_ms(raw: Option<u64>) -> u64 {
    raw.filter(|&ms| ms > 0)
        .unwrap_or(DEFAULT_TIMEOUT_MS)
        .clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS)
}

fn truncate_lines(text: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() <= max_lines {
        return text.to_string();
    }
    let head = max_lines / 2;
    let tail = max_lines - head;
    let mut output = String::new();
    for line in &lines[..head] {
        output.push_str(line);
        output.push('\n');
    }
    output.push_str(&format!(
        "... ({} lines omitted)\n",
        lines.len() - max_lines
    ));
    for line in &lines[lines.len() - tail..] {
        output.push_str(line);
        output.push('\n');
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncates_keeping_head_and_tail() {
        let text: String = (1..=100).map(|n| format!("line {n}\n")).collect();
        let truncated = truncate_lines(&text, 10);
        assert!(truncated.contains("line 1\n"));
        assert!(truncated.contains("line 5\n"));
        assert!(truncated.contains("... (90 lines omitted)"));
        assert!(truncated.contains("line 100\n"));
        assert!(!truncated.contains("line 50\n"));
    }

    #[test]
    fn keeps_short_output_intact() {
        assert_eq!(truncate_lines("a\nb", 10), "a\nb");
    }

    #[test]
    fn timeout_zero_falls_back_to_default_and_clamps_bounds() {
        assert_eq!(resolve_timeout_ms(None), DEFAULT_TIMEOUT_MS);
        assert_eq!(resolve_timeout_ms(Some(0)), DEFAULT_TIMEOUT_MS);
        assert_eq!(resolve_timeout_ms(Some(1)), MIN_TIMEOUT_MS);
        assert_eq!(resolve_timeout_ms(Some(5_000)), 5_000);
        assert_eq!(resolve_timeout_ms(Some(MAX_TIMEOUT_MS + 1)), MAX_TIMEOUT_MS);
    }
}
