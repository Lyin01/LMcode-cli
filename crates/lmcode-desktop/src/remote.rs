//! LAN remote access: a small HTTP service that serves a mobile chat page,
//! pairs via a token, forwards messages to the agent worker, and streams
//! agent events over SSE (mirrors `apps/lmcode-desktop/src/main/remote`).

use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, Sse};
use axum::response::{Html, IntoResponse};
use axum::routing::{get, post};
use serde::Deserialize;
use tokio::sync::{Mutex, broadcast, mpsc, oneshot, watch};
use tokio_stream::wrappers::ReceiverStream;

use crate::bridge::AgentCommand;

const MAX_AUTH_FAILURES: u32 = 20;
const AUTH_LOCKOUT_WINDOW: Duration = Duration::from_secs(60);

struct AuthLimiter {
    failures: u32,
    window_start: Instant,
}

impl AuthLimiter {
    fn new() -> Self {
        Self {
            failures: 0,
            window_start: Instant::now(),
        }
    }

    fn is_locked(&mut self) -> bool {
        if self.window_start.elapsed() >= AUTH_LOCKOUT_WINDOW {
            self.failures = 0;
            self.window_start = Instant::now();
            return false;
        }
        self.failures >= MAX_AUTH_FAILURES
    }

    fn record_failure(&mut self) {
        if self.window_start.elapsed() >= AUTH_LOCKOUT_WINDOW {
            self.failures = 0;
            self.window_start = Instant::now();
        }
        self.failures = self.failures.saturating_add(1);
    }

    fn record_success(&mut self) {
        self.failures = 0;
    }
}

/// Public state of the remote service (for the connect panel).
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteState {
    pub enabled: bool,
    pub token: String,
    pub port: u16,
    pub lan_urls: Vec<String>,
}

/// Everything the HTTP handlers need.
struct RemoteContext {
    token: String,
    commands: mpsc::UnboundedSender<AgentCommand>,
    approval: Arc<tokio::sync::Mutex<Option<oneshot::Sender<bool>>>>,
    events: broadcast::Sender<String>,
    status: Arc<Mutex<Option<crate::bridge::StatusPayload>>>,
    auth_limiter: std::sync::Mutex<AuthLimiter>,
    shutdown: watch::Receiver<bool>,
}

/// A running remote service.
pub struct RemoteService {
    pub state: RemoteState,
    shutdown: Option<oneshot::Sender<()>>,
    shutdown_watch: watch::Sender<bool>,
    server_task: Option<tokio::task::JoinHandle<()>>,
}

impl RemoteService {
    /// Start serving on a random port; returns the state (with LAN URLs).
    pub async fn start(
        commands: mpsc::UnboundedSender<AgentCommand>,
        approval: Arc<tokio::sync::Mutex<Option<oneshot::Sender<bool>>>>,
        events: broadcast::Sender<String>,
        status: Arc<Mutex<Option<crate::bridge::StatusPayload>>>,
    ) -> Result<Self, String> {
        let token = generate_token();
        let (shutdown_watch_tx, shutdown_watch_rx) = watch::channel(false);
        let context = Arc::new(RemoteContext {
            token: token.clone(),
            commands,
            approval,
            events,
            status,
            auth_limiter: std::sync::Mutex::new(AuthLimiter::new()),
            shutdown: shutdown_watch_rx,
        });

        let app = Router::new()
            .route("/", get(remote_page))
            .route("/api/state", get(api_state))
            .route("/api/events", get(api_events))
            .route("/api/message", post(api_message))
            .route("/api/approve", post(api_approve))
            .with_state(Arc::clone(&context));

        let listener = tokio::net::TcpListener::bind("0.0.0.0:0")
            .await
            .map_err(|error| format!("failed to bind remote service: {error}"))?;
        let port = listener
            .local_addr()
            .map_err(|error| error.to_string())?
            .port();
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let serve = axum::serve(listener, app).with_graceful_shutdown(async {
            let _ = shutdown_rx.await;
        });
        let server_task = tokio::spawn(async move {
            let _ = serve.await;
        });

        let lan_urls = lan_urls(port);
        Ok(Self {
            state: RemoteState {
                enabled: true,
                token,
                port,
                lan_urls,
            },
            shutdown: Some(shutdown_tx),
            shutdown_watch: shutdown_watch_tx,
            server_task: Some(server_task),
        })
    }

    /// Stop the service and immediately sever all active SSE streams.
    pub fn stop(&mut self) {
        let _ = self.shutdown_watch.send(true);
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(task) = self.server_task.take() {
            task.abort();
        }
    }
}

impl Drop for RemoteService {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 32-hex pairing token generated from the OS CSPRNG (128 bits of entropy).
pub fn generate_token() -> String {
    let mut buf = [0u8; 16];
    getrandom::getrandom(&mut buf).expect("OS CSPRNG unavailable for remote pairing token");
    let mut out = String::with_capacity(32);
    for byte in buf {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Constant-time byte comparison to prevent timing side channels on pairing tokens.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Reject cross-origin browser requests to mutating endpoints when an `Origin`
/// header is present and does not match the request's `Host` header.
fn same_origin_allowed(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get("origin").and_then(|v| v.to_str().ok()) else {
        return true;
    };
    let Some(host) = headers.get("host").and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let origin_host = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
        .map(|rest| rest.split('/').next().unwrap_or(""))
        .unwrap_or("");
    origin_host.eq_ignore_ascii_case(host)
}

/// LAN URLs for the pairing panel (best-effort; falls back to localhost).
fn lan_urls(port: u16) -> Vec<String> {
    let mut urls = Vec::new();
    if let Ok(ip) = local_ip() {
        urls.push(format!("http://{ip}:{port}"));
    }
    urls.push(format!("http://127.0.0.1:{port}"));
    urls
}

/// Discover the LAN address via a UDP connect trick (no traffic is sent).
fn local_ip() -> Result<IpAddr, String> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").map_err(|error| error.to_string())?;
    socket
        .connect("8.8.8.8:80")
        .map_err(|error| error.to_string())?;
    socket
        .local_addr()
        .map(|addr| addr.ip())
        .map_err(|error| error.to_string())
}

#[derive(Deserialize)]
struct TokenQuery {
    token: Option<String>,
}

enum AuthCheck {
    Ok,
    Unauthorized,
    LockedOut,
}

fn check_auth(context: &RemoteContext, token: Option<&str>) -> AuthCheck {
    let mut limiter = context.auth_limiter.lock().expect("auth limiter lock");
    if limiter.is_locked() {
        return AuthCheck::LockedOut;
    }
    let ok = token
        .map(str::trim)
        .is_some_and(|candidate| constant_time_eq(candidate.as_bytes(), context.token.as_bytes()));
    if ok {
        limiter.record_success();
        AuthCheck::Ok
    } else {
        limiter.record_failure();
        AuthCheck::Unauthorized
    }
}

fn auth_rejection(check: AuthCheck) -> Option<axum::response::Response> {
    match check {
        AuthCheck::Ok => None,
        AuthCheck::Unauthorized => Some((StatusCode::UNAUTHORIZED, "unauthorized").into_response()),
        AuthCheck::LockedOut => Some(
            (
                StatusCode::TOO_MANY_REQUESTS,
                "too many authentication failures",
            )
                .into_response(),
        ),
    }
}

async fn remote_page() -> Html<&'static str> {
    Html(REMOTE_PAGE)
}

async fn api_state(
    State(context): State<Arc<RemoteContext>>,
    Query(query): Query<TokenQuery>,
) -> impl IntoResponse {
    if let Some(resp) = auth_rejection(check_auth(&context, query.token.as_deref())) {
        return resp;
    }
    let status = context.status.lock().await.clone();
    let payload = serde_json::json!({
        "model": status.as_ref().map(|s| s.model.clone()).unwrap_or_default(),
        "session": status.as_ref().map(|s| s.session.clone()).unwrap_or_default(),
    });
    (StatusCode::OK, axum::Json(payload)).into_response()
}

async fn api_events(
    State(context): State<Arc<RemoteContext>>,
    Query(query): Query<TokenQuery>,
) -> impl IntoResponse {
    if let Some(resp) = auth_rejection(check_auth(&context, query.token.as_deref())) {
        return resp;
    }
    if *context.shutdown.borrow() {
        return (StatusCode::SERVICE_UNAVAILABLE, "remote service stopped").into_response();
    }
    let mut receiver = context.events.subscribe();
    let mut shutdown = context.shutdown.clone();
    let (tx, rx) = mpsc::channel::<Result<Event, std::convert::Infallible>>(64);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
                message = receiver.recv() => match message {
                    Ok(data) => {
                        if tx.send(Ok(Event::default().data(data))).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    });
    Sse::new(ReceiverStream::new(rx)).into_response()
}

#[derive(Deserialize)]
struct MessageBody {
    token: String,
    text: String,
}

async fn api_message(
    State(context): State<Arc<RemoteContext>>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<MessageBody>,
) -> impl IntoResponse {
    if !same_origin_allowed(&headers) {
        return (StatusCode::FORBIDDEN, "cross-origin request rejected").into_response();
    }
    if let Some(resp) = auth_rejection(check_auth(&context, Some(&body.token))) {
        return resp;
    }
    if body.text.trim().is_empty() {
        return (StatusCode::BAD_REQUEST, "empty message").into_response();
    }
    if context
        .commands
        .send(AgentCommand::Turn {
            text: body.text,
            images: Vec::new(),
        })
        .is_err()
    {
        return (StatusCode::SERVICE_UNAVAILABLE, "agent unavailable").into_response();
    }
    (StatusCode::OK, "ok").into_response()
}

#[derive(Deserialize)]
struct ApproveBody {
    token: String,
    approved: bool,
}

async fn api_approve(
    State(context): State<Arc<RemoteContext>>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<ApproveBody>,
) -> impl IntoResponse {
    if !same_origin_allowed(&headers) {
        return (StatusCode::FORBIDDEN, "cross-origin request rejected").into_response();
    }
    if let Some(resp) = auth_rejection(check_auth(&context, Some(&body.token))) {
        return resp;
    }
    let mut slot = context.approval.lock().await;
    if let Some(respond) = slot.take() {
        let _ = respond.send(body.approved);
    }
    (StatusCode::OK, "ok").into_response()
}

/// The self-contained mobile chat page (token arrives via `#token=`).
const REMOTE_PAGE: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width, initial-scale=1" />
<title>LMcode Remote</title>
<style>
  body { margin: 0; height: 100vh; display: flex; flex-direction: column; background: #0b0e13; color: #e6e9ef; font-family: system-ui, sans-serif; }
  #log { flex: 1; overflow-y: auto; padding: 12px; }
  .msg { margin: 6px 0; white-space: pre-wrap; font-size: 14px; }
  .user { color: #7bd88f; }
  .assistant { color: #4cc2ff; }
  .notice { color: #9aa4b2; font-size: 12px; }
  #approval { display: none; flex-direction: column; gap: 6px; padding: 10px 12px; border-top: 1px solid #232833; background: #111620; }
  #approval-head { display: flex; gap: 8px; align-items: center; }
  #approval-args { margin: 0; padding: 6px 8px; max-height: 120px; overflow: auto; border-radius: 6px; background: #0b0e13; color: #c7d0dd; font-size: 12px; white-space: pre-wrap; word-break: break-all; }
  #approval button { padding: 8px 14px; border-radius: 8px; border: 1px solid #232833; background: #1a2233; color: #e6e9ef; }
  #bar { display: flex; gap: 8px; padding: 10px 12px; border-top: 1px solid #232833; }
  #input { flex: 1; padding: 10px; border-radius: 8px; border: 1px solid #232833; background: #0d1015; color: #e6e9ef; }
  #send { padding: 10px 14px; border-radius: 8px; border: 1px solid #232833; background: #1a2233; color: #e6e9ef; }
</style>
</head>
<body>
<div id="log"></div>
<div id="approval"><div id="approval-head"><span id="approval-name" class="notice"></span><button id="approve">Approve</button><button id="deny">Deny</button></div><pre id="approval-args"></pre></div>
<div id="bar"><input id="input" placeholder="Message…" autocomplete="off" /><button id="send">Send</button></div>
<script>
  const token = new URLSearchParams(location.hash.slice(1)).get("token") || "";
  history.replaceState(null, "", location.pathname);
  const log = document.getElementById("log");
  const approvalBar = document.getElementById("approval");
  let lastAssistant = null;

  function add(cls, text) {
    const div = document.createElement("div");
    div.className = "msg " + cls;
    div.textContent = text;
    log.appendChild(div);
    log.scrollTop = log.scrollHeight;
  }

  const events = new EventSource("/api/events?token=" + encodeURIComponent(token));
  events.onmessage = (event) => {
    const payload = JSON.parse(event.data);
    switch (payload.type) {
      case "textDelta":
        if (!lastAssistant) {
          lastAssistant = document.createElement("div");
          lastAssistant.className = "msg assistant";
          log.appendChild(lastAssistant);
        }
        lastAssistant.textContent += payload.text;
        log.scrollTop = log.scrollHeight;
        break;
      case "turnFinished":
        lastAssistant = null;
        approvalBar.style.display = "none";
        break;
      case "notice":
        add("notice", payload.message);
        break;
      case "error":
        add("notice", "error: " + payload.message);
        break;
      case "toolStart":
        add("notice", "⚙ " + payload.name);
        break;
      case "approvalRequest":
        document.getElementById("approval-name").textContent = "Approve " + payload.name + "?";
        document.getElementById("approval-args").textContent = payload.arguments || "";
        approvalBar.style.display = "flex";
        break;
    }
  };

  async function approve(approved) {
    approvalBar.style.display = "none";
    await fetch("/api/approve", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ token, approved }),
    });
  }
  document.getElementById("approve").addEventListener("click", () => approve(true));
  document.getElementById("deny").addEventListener("click", () => approve(false));

  async function send() {
    const input = document.getElementById("input");
    const text = input.value.trim();
    if (!text) return;
    input.value = "";
    add("user", text);
    await fetch("/api/message", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ token, text }),
    });
  }
  document.getElementById("send").addEventListener("click", send);
  document.getElementById("input").addEventListener("keydown", (event) => {
    if (event.key === "Enter") send();
  });
</script>
</body>
</html>
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_unique_and_hex() {
        let first = generate_token();
        let second = generate_token();
        assert_eq!(first.len(), 32);
        assert!(first.chars().all(|ch| ch.is_ascii_hexdigit()));
        assert_ne!(first, second);
        // Full 128-bit CSPRNG entropy: upper 64 bits must not be zeroed out.
        assert_ne!(&first[16..], "0000000000000000");
    }

    #[test]
    fn authorization_requires_an_exact_token() {
        let (_tx, rx) = watch::channel(false);
        let context = RemoteContext {
            token: "abc123".to_string(),
            commands: mpsc::unbounded_channel().0,
            approval: Arc::new(Mutex::new(None)),
            events: broadcast::channel(1).0,
            status: Arc::new(Mutex::new(None)),
            auth_limiter: std::sync::Mutex::new(AuthLimiter::new()),
            shutdown: rx,
        };
        assert!(matches!(
            check_auth(&context, Some("abc123")),
            AuthCheck::Ok
        ));
        assert!(matches!(
            check_auth(&context, Some(" abc123 ")),
            AuthCheck::Ok
        ));
        assert!(matches!(
            check_auth(&context, Some("abc")),
            AuthCheck::Unauthorized
        ));
        assert!(matches!(
            check_auth(&context, None),
            AuthCheck::Unauthorized
        ));
    }
}
