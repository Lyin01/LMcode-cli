//! Interactive project terminal process with safe process-tree cleanup on
//! stop or drop (never leaks child shells or headless browsers).

use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Mutex, mpsc};

#[derive(Debug, Clone)]
pub enum TerminalEvent {
    Output(String),
    Exited(Option<i32>),
}

/// Incremental UTF-8 decoder that carries incomplete trailing multi-byte
/// sequences across 4096-byte pipe reads so CJK output never garbles into ``.
#[derive(Default)]
struct Utf8CarryDecoder {
    pending: Vec<u8>,
}

impl Utf8CarryDecoder {
    fn push(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        let mut out = String::new();
        loop {
            match std::str::from_utf8(&self.pending) {
                Ok(valid) => {
                    out.push_str(valid);
                    self.pending.clear();
                    break;
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0 {
                        if let Ok(valid) = std::str::from_utf8(&self.pending[..valid_up_to]) {
                            out.push_str(valid);
                        }
                        self.pending.drain(..valid_up_to);
                    }
                    if let Some(error_len) = err.error_len() {
                        out.push('\u{FFFD}');
                        self.pending.drain(..error_len);
                    } else {
                        // Incomplete trailing UTF-8 sequence — wait for next chunk.
                        break;
                    }
                }
            }
        }
        out
    }

    fn finish(&mut self) -> String {
        if self.pending.is_empty() {
            return String::new();
        }
        let s = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        s
    }
}

pub struct ProjectTerminal {
    stdin: Arc<Mutex<tokio::process::ChildStdin>>,
    pid: Arc<std::sync::Mutex<Option<u32>>>,
    #[cfg(windows)]
    job: Option<lmcode_core::win_job::WinJobGuard>,
    _waiter: tokio::task::JoinHandle<()>,
}

impl ProjectTerminal {
    pub fn spawn(cwd: &Path, tx: mpsc::UnboundedSender<TerminalEvent>) -> Result<Self, String> {
        let mut cmd = build_shell_command(cwd);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("NO_COLOR", "1")
            .env("TERM", "dumb");

        let mut child = cmd
            .spawn()
            .map_err(|err| format!("启动项目终端失败: {err}"))?;
        let raw_pid = child.id();
        #[cfg(windows)]
        let job = raw_pid.and_then(lmcode_core::win_job::WinJobGuard::assign);
        let pid = Arc::new(std::sync::Mutex::new(raw_pid));
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "无法打开终端标准输入".to_string())?;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let out_handle = stdout.map(|mut out| {
            let tx_out = tx.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let mut decoder = Utf8CarryDecoder::default();
                while let Ok(n) = out.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let chunk = decoder.push(&buf[..n]);
                    if !chunk.is_empty() {
                        let _ = tx_out.send(TerminalEvent::Output(chunk));
                    }
                }
                let tail = decoder.finish();
                if !tail.is_empty() {
                    let _ = tx_out.send(TerminalEvent::Output(tail));
                }
            })
        });
        let err_handle = stderr.map(|mut err| {
            let tx_err = tx.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let mut decoder = Utf8CarryDecoder::default();
                while let Ok(n) = err.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let chunk = decoder.push(&buf[..n]);
                    if !chunk.is_empty() {
                        let _ = tx_err.send(TerminalEvent::Output(chunk));
                    }
                }
                let tail = decoder.finish();
                if !tail.is_empty() {
                    let _ = tx_err.send(TerminalEvent::Output(tail));
                }
            })
        });

        let pid_for_waiter = Arc::clone(&pid);
        let waiter = tokio::spawn(async move {
            let code = child.wait().await.ok().and_then(|s| s.code());
            // Clear PID immediately once the shell exits so stop()/Drop can never
            // target an OS-recycled PID later.
            if let Ok(mut guard) = pid_for_waiter.lock() {
                *guard = None;
            }
            // Drain both stdout and stderr tasks before signaling Exited so final lines never drop.
            if let Some(h) = out_handle {
                let _ = h.await;
            }
            if let Some(h) = err_handle {
                let _ = h.await;
            }
            let _ = tx.send(TerminalEvent::Exited(code));
        });

        Ok(Self {
            stdin: Arc::new(Mutex::new(stdin)),
            pid,
            #[cfg(windows)]
            job,
            _waiter: waiter,
        })
    }

    pub async fn write(&self, input: &str) -> Result<(), String> {
        let mut guard = self.stdin.lock().await;
        guard
            .write_all(input.as_bytes())
            .await
            .map_err(|err| format!("写入终端失败: {err}"))?;
        guard
            .flush()
            .await
            .map_err(|err| format!("刷新终端输入失败: {err}"))
    }

    pub fn stop(&mut self) {
        let pid = self.pid.lock().ok().and_then(|mut g| g.take());
        #[cfg(windows)]
        let had_job = self.job.take().is_some();
        #[cfg(not(windows))]
        let had_job = false;
        if !had_job {
            kill_tree(pid);
        }
    }
}

impl Drop for ProjectTerminal {
    fn drop(&mut self) {
        self.stop();
    }
}

fn build_shell_command(cwd: &Path) -> tokio::process::Command {
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        // Invoke powershell.exe directly (avoiding cmd.exe quoting corruption) and force
        // UTF-8 Console & pipe encodings so Chinese paths/output never garble on GBK locales.
        let mut cmd = tokio::process::Command::new("powershell.exe");
        cmd.args([
            "-NoLogo",
            "-NoProfile",
            "-NoExit",
            "-Command",
            "[Console]::InputEncoding=[Console]::OutputEncoding=[System.Text.UTF8Encoding]::new($false); $OutputEncoding=[Console]::OutputEncoding",
        ])
        .current_dir(cwd)
        .creation_flags(CREATE_NO_WINDOW);
        cmd
    }
    #[cfg(not(windows))]
    {
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
        let mut cmd = tokio::process::Command::new(shell);
        cmd.current_dir(cwd).process_group(0);
        cmd
    }
}

pub fn kill_tree(pid: Option<u32>) {
    let Some(pid) = pid else {
        return;
    };
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("kill")
            .args(["-KILL", &format!("-{pid}")])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_carry_decoder_reassembles_split_multibyte_chars() {
        let bytes = "你好世界".as_bytes();
        let mut dec = Utf8CarryDecoder::default();
        // Split right in the middle of the first 3-byte Chinese char.
        let part1 = dec.push(&bytes[..2]);
        let part2 = dec.push(&bytes[2..5]);
        let part3 = dec.push(&bytes[5..]);
        assert_eq!(format!("{part1}{part2}{part3}"), "你好世界");
    }
}
