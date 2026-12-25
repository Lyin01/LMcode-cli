//! LAN Remote Companion HTTP + SSE server.
//!
//! Lets a phone or tablet on the same Wi-Fi scan the native GPU QR code in the
//! Remote Connect panel to view streaming responses, send prompts, and approve
//! tool calls. Protected by a 256-bit CSPRNG token and brute-force lockout.

use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse};
use axum::routing::{get, post};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, oneshot, watch};
use tokio_stream::wrappers::ReceiverStream;

use crate::runtime::RuntimeCommand;

const MAX_AUTH_FAILURES: u32 = 20;
const AUTH_LOCKOUT_WINDOW: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteInfo {
    pub enabled: bool,
    pub port: u16,
    pub token: String,
    pub lan_urls: Vec<String>,
    pub pairing_url: String,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteStatusSnapshot {
    pub model: String,
    pub session_id: String,
    pub work_dir: String,
}

struct IpFailureBucket {
    failures: u32,
    window_start: Instant,
}

const MAX_TRACKED_AUTH_IPS: usize = 256;

struct AuthLimiter {
    by_ip: std::collections::HashMap<std::net::IpAddr, IpFailureBucket>,
}

impl AuthLimiter {
    fn new() -> Self {
        Self {
            by_ip: std::collections::HashMap::new(),
        }
    }

    fn is_locked(&mut self, ip: std::net::IpAddr) -> bool {
        let Some(bucket) = self.by_ip.get_mut(&ip) else {
            return false;
        };
        if bucket.window_start.elapsed() >= AUTH_LOCKOUT_WINDOW {
            self.by_ip.remove(&ip);
            return false;
        }
        bucket.failures >= MAX_AUTH_FAILURES
    }

    fn record_failure(&mut self, ip: std::net::IpAddr) {
        if self.by_ip.len() >= MAX_TRACKED_AUTH_IPS && !self.by_ip.contains_key(&ip) {
            self.by_ip
                .retain(|_, b| b.window_start.elapsed() < AUTH_LOCKOUT_WINDOW);
            if self.by_ip.len() >= MAX_TRACKED_AUTH_IPS
                && let Some(oldest_key) = self
                    .by_ip
                    .iter()
                    .min_by_key(|(_, b)| b.window_start)
                    .map(|(k, _)| *k)
            {
                self.by_ip.remove(&oldest_key);
            }
        }
        let bucket = self.by_ip.entry(ip).or_insert_with(|| IpFailureBucket {
            failures: 0,
            window_start: Instant::now(),
        });
        if bucket.window_start.elapsed() >= AUTH_LOCKOUT_WINDOW {
            bucket.failures = 0;
            bucket.window_start = Instant::now();
        }
        bucket.failures = bucket.failures.saturating_add(1);
    }

    fn record_success(&mut self, ip: std::net::IpAddr) {
        self.by_ip.remove(&ip);
    }

    fn reset(&mut self) {
        self.by_ip.clear();
    }
}

struct RemoteContext {
    token: std::sync::RwLock<String>,
    commands: tokio::sync::mpsc::UnboundedSender<RuntimeCommand>,
    events: broadcast::Sender<String>,
    status: Arc<std::sync::RwLock<RemoteStatusSnapshot>>,
    auth_limiter: std::sync::Mutex<AuthLimiter>,
    shutdown: watch::Receiver<bool>,
    token_gen: watch::Receiver<u64>,
}

pub struct RemoteService {
    pub info: RemoteInfo,
    context: Arc<RemoteContext>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    shutdown_watch: watch::Sender<bool>,
    token_gen_watch: watch::Sender<u64>,
    server_task: Option<tokio::task::JoinHandle<()>>,
}

impl std::fmt::Debug for RemoteService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteService")
            .field("port", &self.info.port)
            .field("enabled", &self.info.enabled)
            .finish()
    }
}

impl RemoteService {
    pub async fn start(
        preferred_port: u16,
        commands: tokio::sync::mpsc::UnboundedSender<RuntimeCommand>,
        events: broadcast::Sender<String>,
        status: Arc<std::sync::RwLock<RemoteStatusSnapshot>>,
    ) -> Result<Self, String> {
        let token = generate_token();
        let (watch_tx, watch_rx) = watch::channel(false);
        let (token_gen_tx, token_gen_rx) = watch::channel(1u64);
        let context = Arc::new(RemoteContext {
            token: std::sync::RwLock::new(token.clone()),
            commands,
            events,
            status,
            auth_limiter: std::sync::Mutex::new(AuthLimiter::new()),
            shutdown: watch_rx,
            token_gen: token_gen_rx,
        });

        let app = Router::new()
            .route("/", get(remote_page))
            .route("/api/state", get(api_state))
            .route("/api/events", get(api_events))
            .route("/api/message", post(api_message))
            .route("/api/approve", post(api_approve))
            .with_state(Arc::clone(&context));

        let bind_addr = format!("0.0.0.0:{preferred_port}");
        let listener = tokio::net::TcpListener::bind(&bind_addr)
            .await
            .map_err(|err| format!("远程服务端口 {preferred_port} 绑定失败: {err}"))?;
        let port = listener.local_addr().map_err(|err| err.to_string())?.port();

        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .with_graceful_shutdown(async {
                let _ = shutdown_rx.await;
            })
            .await;
        });

        let lan_urls = discover_lan_urls(port);
        let base_url = lan_urls
            .first()
            .cloned()
            .unwrap_or_else(|| format!("http://127.0.0.1:{port}"));
        let pairing_url = format!("{base_url}/?token={token}");

        Ok(Self {
            info: RemoteInfo {
                enabled: true,
                port,
                token,
                lan_urls,
                pairing_url,
            },
            context,
            shutdown_tx: Some(shutdown_tx),
            shutdown_watch: watch_tx,
            token_gen_watch: token_gen_tx,
            server_task: Some(server_task),
        })
    }

    pub fn regenerate_token(&mut self) -> RemoteInfo {
        let next = generate_token();
        if let Ok(mut guard) = self.context.token.write() {
            *guard = next.clone();
        }
        if let Ok(mut limiter) = self.context.auth_limiter.lock() {
            limiter.reset();
        }
        // Disconnect all existing SSE streams signed in with the previous token.
        let next_gen = self.token_gen_watch.borrow().wrapping_add(1);
        let _ = self.token_gen_watch.send(next_gen);

        self.info.token = next.clone();
        let base_url = self
            .info
            .lan_urls
            .first()
            .cloned()
            .unwrap_or_else(|| format!("http://127.0.0.1:{}", self.info.port));
        self.info.pairing_url = format!("{base_url}/?token={next}");
        self.info.clone()
    }

    pub fn stop(&mut self) {
        let _ = self.shutdown_watch.send(true);
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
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

fn generate_token() -> String {
    let mut bytes = [0u8; 32];
    if getrandom::getrandom(&mut bytes).is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        for (i, slot) in bytes.iter_mut().enumerate() {
            *slot = ((nanos >> ((i % 16) * 8)) as u8) ^ (i as u8).wrapping_mul(37);
        }
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn check_auth(
    ctx: &RemoteContext,
    peer_ip: std::net::IpAddr,
    headers: &HeaderMap,
    query_token: Option<&str>,
) -> Result<(), StatusCode> {
    {
        let mut limiter = ctx.auth_limiter.lock().unwrap_or_else(|e| e.into_inner());
        if limiter.is_locked(peer_ip) {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
    }
    let header_token = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    let provided = header_token.or(query_token).unwrap_or_default();
    let expected = ctx.token.read().map(|g| g.clone()).unwrap_or_default();
    if !expected.is_empty() && constant_time_eq(provided, &expected) {
        if let Ok(mut limiter) = ctx.auth_limiter.lock() {
            limiter.record_success(peer_ip);
        }
        Ok(())
    } else {
        if let Ok(mut limiter) = ctx.auth_limiter.lock() {
            limiter.record_failure(peer_ip);
        }
        Err(StatusCode::UNAUTHORIZED)
    }
}

#[derive(Deserialize)]
struct TokenQuery {
    token: Option<String>,
}

#[derive(Deserialize)]
struct MessageBody {
    text: String,
}

#[derive(Deserialize)]
struct ApproveBody {
    allow: bool,
    #[serde(default)]
    session_id: Option<String>,
}

async fn remote_page() -> Html<&'static str> {
    Html(MOBILE_COMPANION_HTML)
}

async fn api_state(
    State(ctx): State<Arc<RemoteContext>>,
    axum::extract::ConnectInfo(addr): axum::extract::ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> impl IntoResponse {
    if let Err(code) = check_auth(&ctx, addr.ip(), &headers, q.token.as_deref()) {
        return (code, "unauthorized").into_response();
    }
    let snap = ctx.status.read().map(|g| g.clone()).unwrap_or_default();
    axum::Json(snap).into_response()
}

async fn api_events(
    State(ctx): State<Arc<RemoteContext>>,
    axum::extract::ConnectInfo(addr): axum::extract::ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> impl IntoResponse {
    if let Err(code) = check_auth(&ctx, addr.ip(), &headers, q.token.as_deref()) {
        return (code, "unauthorized").into_response();
    }
    let mut rx = ctx.events.subscribe();
    let mut shutdown = ctx.shutdown.clone();
    let mut token_gen = ctx.token_gen.clone();
    let (tx, stream_rx) = tokio::sync::mpsc::channel(64);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown.changed() => break,
                _ = token_gen.changed() => break,
                msg = rx.recv() => match msg {
                    Ok(payload) => {
                        if tx.send(Ok::<Event, std::convert::Infallible>(Event::default().data(payload))).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    });
    Sse::new(ReceiverStream::new(stream_rx))
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(20))
                .text("ping"),
        )
        .into_response()
}

async fn api_message(
    State(ctx): State<Arc<RemoteContext>>,
    axum::extract::ConnectInfo(addr): axum::extract::ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    axum::Json(body): axum::Json<MessageBody>,
) -> StatusCode {
    if let Err(code) = check_auth(&ctx, addr.ip(), &headers, q.token.as_deref()) {
        return code;
    }
    let text = body.text.trim().to_string();
    if text.is_empty() {
        return StatusCode::BAD_REQUEST;
    }
    let _ = ctx.commands.send(RuntimeCommand::RemotePrompt { text });
    StatusCode::ACCEPTED
}

async fn api_approve(
    State(ctx): State<Arc<RemoteContext>>,
    axum::extract::ConnectInfo(addr): axum::extract::ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    axum::Json(body): axum::Json<ApproveBody>,
) -> StatusCode {
    if let Err(code) = check_auth(&ctx, addr.ip(), &headers, q.token.as_deref()) {
        return code;
    }
    let sid = body.session_id.or_else(|| {
        ctx.status
            .read()
            .ok()
            .map(|s| s.session_id.clone())
            .filter(|s| !s.is_empty())
    });
    let _ = ctx.commands.send(RuntimeCommand::RespondApproval {
        session_id: sid,
        allow: body.allow,
    });
    StatusCode::OK
}

fn is_rfc1918(ip: std::net::Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 10 || (o[0] == 172 && (16..=31).contains(&o[1])) || (o[0] == 192 && o[1] == 168)
}

fn is_tun_benchmark(ip: std::net::Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 198 && (o[1] == 18 || o[1] == 19)
}

fn discover_lan_urls(port: u16) -> Vec<String> {
    let mut lan = Vec::new();
    let mut fallback = Vec::new();
    // Probe RFC1918 gateways first so proxy TUN adapters (198.18.0.x) don't mask real Wi-Fi IPs.
    for probe in [
        "192.168.1.1:80",
        "10.0.0.1:80",
        "172.16.0.1:80",
        "8.8.8.8:80",
    ] {
        if let Ok(socket) = std::net::UdpSocket::bind("0.0.0.0:0")
            && socket.connect(probe).is_ok()
            && let Ok(local) = socket.local_addr()
            && let IpAddr::V4(v4) = local.ip()
            && !v4.is_loopback()
            && !v4.is_link_local()
        {
            let url = format!("http://{v4}:{port}");
            if is_rfc1918(v4) {
                if !lan.contains(&url) {
                    lan.push(url);
                }
            } else if !is_tun_benchmark(v4) && !fallback.contains(&url) {
                fallback.push(url);
            }
        }
    }
    lan.extend(fallback);
    lan.push(format!("http://127.0.0.1:{port}"));
    lan
}

const MOBILE_COMPANION_HTML: &str = r#"<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width,initial-scale=1" />
<title>LMCODE 远程控制台</title>
<style>
  body { margin:0; font-family:-apple-system,BlinkMacSystemFont,"Segoe UI",sans-serif; background:#1e1e20; color:#efefed; display:flex; flex-direction:column; height:100dvh; }
  header { padding:12px 16px; background:#252526; border-bottom:1px solid #38383c; display:flex; justify-content:space-between; align-items:center; font-size:14px; }
  main { flex:1; overflow:auto; padding:14px; display:flex; flex-direction:column; gap:10px; }
  .msg { padding:10px 12px; border-radius:8px; background:#28282a; white-space:pre-wrap; font-size:14px; line-height:1.5; word-break:break-word; }
  .msg.sys { background:#212123; color:#a5a5a4; font-size:12px; }
  .msg.err { background:#331f1e; color:#f2a69c; border:1px solid #e97b6a; }
  .bar { padding:10px; background:#252526; border-top:1px solid #38383c; display:flex; gap:8px; }
  input { flex:1; padding:10px; border-radius:8px; border:1px solid #444; background:#1e1e20; color:#efefed; font-size:14px; }
  button { padding:10px 14px; border-radius:8px; border:none; background:#deddd8; color:#232322; font-weight:600; }
  #approve { display:none; padding:10px 14px; background:#312a1c; border-top:1px solid #e0a94f; gap:8px; align-items:center; }
</style>
</head>
<body>
<header><strong>LMCODE 远程</strong><span id="meta">连接中…</span></header>
<main id="log"></main>
<div id="approve"><span id="approve-text" style="flex:1"></span><button onclick="act(true)">允许</button><button onclick="act(false)" style="background:#e97b6a;color:#fff">拒绝</button></div>
<form class="bar" onsubmit="send(event)"><input id="inp" placeholder="输入消息发送到桌面端…" autocomplete="off" /><button type="submit">发送</button></form>
<script>
const token = new URLSearchParams(location.search).get('token') || '';
const authHeaders = { 'Authorization': 'Bearer ' + token };
const log = document.getElementById('log');
let cur = null;
let pendingApprovalSid = null;
function add(text, cls='msg'){ const d=document.createElement('div'); d.className=cls; d.textContent=text; log.appendChild(d); log.scrollTop=log.scrollHeight; return d; }
function loadState(){ fetch('/api/state', { headers: authHeaders }).then(r=>{ if(r.status===401||r.status===429){ es.close(); } return r.ok?r.json():Promise.reject(r.status); }).then(s=>{ document.getElementById('meta').textContent=(s.model||'')+' · '+(s.sessionId||''); }).catch(()=>{ document.getElementById('meta').textContent='未认证（请重新扫码访问）'; }); }
const es = new EventSource('/api/events?token='+encodeURIComponent(token));
loadState();
es.onopen = ()=>{ loadState(); };
es.onerror = ()=>{ document.getElementById('meta').textContent='连接已断开（请检查网络或重新扫码）'; fetch('/api/state', { headers: authHeaders }).then(r=>{ if(r.status===401||r.status===429){ es.close(); document.getElementById('meta').textContent='配对口令已失效，请重新扫码连接'; } }).catch(()=>{}); };
es.onmessage = (e)=>{
  try {
    const ev = JSON.parse(e.data);
    if (ev.type === 'text_delta') { if (!cur) cur = add(''); cur.textContent += ev.delta; log.scrollTop=log.scrollHeight; }
    else if (ev.type === 'turn_done') { cur = null; }
    else if (ev.type === 'approval') { pendingApprovalSid = ev.session_id || null; document.getElementById('approve').style.display='flex'; document.getElementById('approve-text').textContent='请求批准工具: '+ev.tool; }
    else if (ev.type === 'approval_resolved') { pendingApprovalSid = null; document.getElementById('approve').style.display='none'; }
    else if (ev.type === 'tool_start') { cur = null; add('⚙ '+ev.tool+': '+ev.summary, 'msg sys'); }
    else if (ev.type === 'error') { cur = null; add(ev.message || '执行失败', 'msg err'); }
  } catch {}
};
function send(e){ e.preventDefault(); const v=document.getElementById('inp').value.trim(); if(!v) return; document.getElementById('inp').value=''; add('你: '+v); cur=null; fetch('/api/message',{method:'POST',headers:{...authHeaders,'Content-Type':'application/json'},body:JSON.stringify({text:v})}).then(r=>{ if(!r.ok) add('消息发送失败 ('+r.status+')，请确认连接与认证状态','msg err'); }).catch(()=>{ add('消息发送失败：无法连接到桌面端','msg err'); }); }
function act(allow){ const sid = pendingApprovalSid; pendingApprovalSid = null; document.getElementById('approve').style.display='none'; fetch('/api/approve',{method:'POST',headers:{...authHeaders,'Content-Type':'application/json'},body:JSON.stringify({allow, session_id: sid})}).then(r=>{ if(!r.ok) add('审批响应失败 ('+r.status+')','msg err'); }).catch(()=>{ add('审批响应失败：网络已断开','msg err'); }); }
</script>
</body>
</html>"#;
