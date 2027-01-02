//! P2-A：生产级 HTTP/SSE 控制面服务端（跨语言标准入口）。
//!
//! 面向 Python / Node / Go 等外部系统暴露统一 REST + SSE 控制面：
//! - `GET  /health`
//! - `GET  /v1/sessions`
//! - `POST /v1/sessions`
//! - `GET  /v1/sessions/:id/state`
//! - `POST /v1/sessions/:id/cancel`
//! - `POST /v1/sessions/:id/mailbox`（`wake_execute` / `silent_inject` + `delivery_id` 幂等）
//! - `GET  /v1/sessions/:id/mailbox`（支持 `?drain=true`）
//! - `GET  /v1/sessions/:id/approvals`
//! - `POST /v1/sessions/:id/approvals`（`approve` / `reject` / `answer`，强制会话归属校验）
//! - `POST /v1/sessions/:id/turns`（有界并发信号量 + 按会话互斥 + panic 隔离）
//! - `GET  /v1/sessions/:id/events`（分级过滤 + `Last-Event-ID` 重放/断档告警 + 心跳保活 + 断连即时回收）

use bytes::Bytes;
use http::{header, Method, Request, Response, StatusCode};
use http_body::{Body, Frame};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use pony_agent_core::agent::control_plane::{HostControlPlane, StartTurnStreamCommand};
use pony_agent_core::agent::mailbox::{MailboxDeliverRequest, MailboxDeliveryMode};
use pony_agent_core::agent::runtime::{TurnInput, TurnStreamEvent};
use pony_agent_core::agent::session::new_session_id;
use pony_agent_core::agent::sse_adapter::{
    parse_attention_tier, tier_meets_min, SseEventEnvelope, SseSubscription,
};
use pony_agent_core::agent::star_node::StarNodeHub;
use pony_agent_core::agent::turn_flow::TurnEventSink;
use pony_protocol::attention::EventAttentionTier;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashSet, VecDeque};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc, watch, Semaphore};

/// 默认最大 HTTP 请求体（1 MiB）。
pub const DEFAULT_MAX_HTTP_BODY_BYTES: usize = 1_048_576;
/// 默认 SSE 保活心跳间隔（15 秒）。
pub const DEFAULT_SSE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
/// 默认并发 HTTP 回合上限（防止无界 `spawn_blocking` 耗尽阻塞线程池）。
pub const DEFAULT_MAX_CONCURRENT_TURNS: usize = 16;
/// 默认最大并发 TCP 连接数（防止文件描述符耗尽）。
pub const DEFAULT_MAX_HTTP_CONNECTIONS: usize = 512;
/// 默认最大并发 SSE 订阅流数量。
pub const DEFAULT_MAX_SSE_CLIENTS: usize = 256;
/// 默认非回合类阻塞操作并发上限（与回合信号量隔离，避免读取/取消被回合打满）。
pub const DEFAULT_MAX_BLOCKING_OPS: usize = 64;
/// 默认 HTTP 请求头读取超时（防 Slowloris）。
pub const DEFAULT_HTTP_HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// 默认 HTTP 请求体读取超时（防慢速流耗尽连接）。
pub const DEFAULT_HTTP_BODY_READ_TIMEOUT: Duration = Duration::from_secs(30);
/// 默认 SSE 单帧发送背压超时（慢消费者超时即断开，防止卡死心跳与停机）。
pub const DEFAULT_SSE_SEND_TIMEOUT: Duration = Duration::from_secs(5);
/// 默认 TLS 握手超时（防慢速客户端占满连接信号量）。
pub const DEFAULT_TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// HTTP/SSE 控制面服务配置。
#[derive(Debug, Clone)]
pub struct HttpServerConfig {
    pub bind_addr: SocketAddr,
    pub bearer_token: Option<String>,
    pub heartbeat_interval: Duration,
    pub max_body_bytes: usize,
    pub max_concurrent_turns: usize,
    pub max_connections: usize,
    pub max_sse_clients: usize,
    pub max_blocking_ops: usize,
    pub header_read_timeout: Duration,
    pub body_read_timeout: Duration,
    pub web_dir: Option<std::path::PathBuf>,
    pub web_embedded: bool,
    pub cors_origins: Vec<String>,
    pub trust_proxy_proto: bool,
    pub is_tls: bool,
    pub tls_cert_path: Option<std::path::PathBuf>,
    pub tls_key_path: Option<std::path::PathBuf>,
    pub auth_rate_limit_max_failures: u32,
    pub auth_rate_limit_window: Duration,
    pub fs_root: Option<std::path::PathBuf>,
}

impl HttpServerConfig {
    #[must_use]
    pub fn loopback(port: u16) -> Self {
        Self {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], port)),
            bearer_token: None,
            heartbeat_interval: DEFAULT_SSE_HEARTBEAT_INTERVAL,
            max_body_bytes: DEFAULT_MAX_HTTP_BODY_BYTES,
            max_concurrent_turns: DEFAULT_MAX_CONCURRENT_TURNS,
            max_connections: DEFAULT_MAX_HTTP_CONNECTIONS,
            max_sse_clients: DEFAULT_MAX_SSE_CLIENTS,
            max_blocking_ops: DEFAULT_MAX_BLOCKING_OPS,
            header_read_timeout: DEFAULT_HTTP_HEADER_READ_TIMEOUT,
            body_read_timeout: DEFAULT_HTTP_BODY_READ_TIMEOUT,
            web_dir: None,
            web_embedded: false,
            cors_origins: Vec::new(),
            trust_proxy_proto: false,
            is_tls: false,
            tls_cert_path: None,
            tls_key_path: None,
            auth_rate_limit_max_failures:
                crate::web_hardening::DEFAULT_AUTH_RATE_LIMIT_MAX_FAILURES,
            auth_rate_limit_window: crate::web_hardening::DEFAULT_AUTH_RATE_LIMIT_WINDOW,
            fs_root: None,
        }
    }

    #[must_use]
    pub fn with_fs_root(mut self, fs_root: Option<std::path::PathBuf>) -> Self {
        self.fs_root = fs_root;
        self
    }

    #[must_use]
    pub fn with_web_dir(mut self, web_dir: Option<std::path::PathBuf>) -> Self {
        self.web_dir = web_dir;
        self
    }

    #[must_use]
    #[expect(
        clippy::fn_params_excessive_bools,
        reason = "explicit boolean builder flag"
    )]
    pub fn with_web_embedded(mut self, enabled: bool) -> Self {
        self.web_embedded = enabled;
        self
    }

    #[must_use]
    pub fn with_cors_origins(mut self, origins: Vec<String>) -> Self {
        self.cors_origins = origins;
        self
    }

    #[must_use]
    #[expect(
        clippy::fn_params_excessive_bools,
        reason = "explicit boolean builder flag"
    )]
    pub fn with_trust_proxy_proto(mut self, trust: bool) -> Self {
        self.trust_proxy_proto = trust;
        self
    }

    #[must_use]
    pub fn with_tls_paths(
        mut self,
        cert_path: Option<std::path::PathBuf>,
        key_path: Option<std::path::PathBuf>,
    ) -> Self {
        self.is_tls = cert_path.is_some() && key_path.is_some();
        self.tls_cert_path = cert_path;
        self.tls_key_path = key_path;
        self
    }

    #[must_use]
    pub fn with_auth_rate_limit(mut self, max_failures: u32, window: Duration) -> Self {
        self.auth_rate_limit_max_failures = max_failures;
        self.auth_rate_limit_window = window;
        self
    }

    #[must_use]
    pub fn with_bearer_token(mut self, token: Option<String>) -> Self {
        self.bearer_token = token
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        self
    }

    #[must_use]
    pub fn with_heartbeat_interval(mut self, interval: Duration) -> Self {
        self.heartbeat_interval = interval;
        self
    }

    #[must_use]
    pub fn with_max_body_bytes(mut self, max_bytes: usize) -> Self {
        self.max_body_bytes = max_bytes.max(1024);
        self
    }

    #[must_use]
    pub fn with_max_concurrent_turns(mut self, limit: usize) -> Self {
        self.max_concurrent_turns = limit.max(1);
        self
    }

    fn normalized_token(&self) -> Option<String> {
        self.bearer_token
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(ToString::to_string)
    }

    /// 安全校验：非 loopback 地址必须提供非空 Bearer Token，且 TLS 证书与私钥必须成对配置（fail-closed）。
    pub fn validate(&self) -> Result<(), String> {
        if !self.bind_addr.ip().is_loopback() && self.normalized_token().is_none() {
            return Err(format!(
                "refusing to bind non-loopback address {} without bearer token (set --token or PONY_SERVE_TOKEN)",
                self.bind_addr
            ));
        }
        if self.tls_cert_path.is_some() != self.tls_key_path.is_some() {
            return Err(
                "TLS configuration requires both tls_cert_path and tls_key_path to be set"
                    .to_string(),
            );
        }
        Ok(())
    }
}

/// 运行中的 HTTP/SSE 控制面服务句柄。
pub struct HttpServerHandle {
    local_addr: SocketAddr,
    shutdown_tx: watch::Sender<bool>,
    pub(crate) control_plane: Arc<HostControlPlane>,
    star_hub: Arc<StarNodeHub>,
    active_turns: Arc<Mutex<HashSet<String>>>,
    settlement_listener_id: u64,
    join_handle: tokio::task::JoinHandle<()>,
}

impl std::fmt::Debug for HttpServerHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpServerHandle")
            .field("local_addr", &self.local_addr)
            .finish_non_exhaustive()
    }
}

impl HttpServerHandle {
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    #[must_use]
    pub fn star_hub(&self) -> Arc<StarNodeHub> {
        Arc::clone(&self.star_hub)
    }

    /// 触发优雅停机：注销结算监听器、取消在途 HTTP 回合、通知连接与 SSE 流退出并有界等待收尾。
    pub async fn shutdown(self) {
        self.control_plane.with_team_registry(|| {
            pony_agent_core::agent::orchestration::unregister_settlement_signal_listener(
                self.settlement_listener_id,
            );
        });
        let _ = self.shutdown_tx.send(true);
        let active: Vec<String> = {
            let guard = self
                .active_turns
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            guard.iter().cloned().collect()
        };
        if !active.is_empty() {
            let plane = Arc::clone(&self.control_plane);
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                tokio::task::spawn_blocking(move || {
                    for sid in active {
                        let _ = plane.cancel_session_tree(&sid);
                    }
                }),
            )
            .await;
        }
        let _ = tokio::time::timeout(Duration::from_secs(6), self.join_handle).await;
        // 有界等待在途回合释放守卫，避免停机瞬间截断 SQLite 持久化。
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            let remaining = self
                .active_turns
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .len();
            if remaining == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

pub(crate) enum ServerBody {
    Static(Option<Bytes>),
    Stream(mpsc::Receiver<Bytes>),
}

impl Body for ServerBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match &mut *self {
            Self::Static(slot) => Poll::Ready(slot.take().map(|b| Ok(Frame::data(b)))),
            Self::Stream(rx) => match rx.poll_recv(cx) {
                Poll::Ready(Some(chunk)) => Poll::Ready(Some(Ok(Frame::data(chunk)))),
                Poll::Ready(None) => Poll::Ready(None),
                Poll::Pending => Poll::Pending,
            },
        }
    }

    fn size_hint(&self) -> http_body::SizeHint {
        match self {
            Self::Static(Some(b)) => {
                http_body::SizeHint::with_exact(u64::try_from(b.len()).unwrap_or(u64::MAX))
            }
            Self::Static(None) => http_body::SizeHint::with_exact(0),
            Self::Stream(_) => http_body::SizeHint::default(),
        }
    }
}

pub(crate) struct ServerState {
    pub(crate) control_plane: Arc<HostControlPlane>,
    star_hub: Arc<StarNodeHub>,
    bearer_token: Option<String>,
    pub(crate) heartbeat_interval: Duration,
    pub(crate) max_body_bytes: usize,
    header_read_timeout: Duration,
    pub(crate) body_read_timeout: Duration,
    pub(crate) shutdown_rx: watch::Receiver<bool>,
    connection_semaphore: Arc<Semaphore>,
    sse_semaphore: Arc<Semaphore>,
    pub(crate) ws_semaphore: Arc<Semaphore>,
    blocking_semaphore: Arc<Semaphore>,
    turn_semaphore: Arc<Semaphore>,
    active_turns: Arc<Mutex<HashSet<String>>>,
    created_sessions: Arc<Mutex<VecDeque<String>>>,
    web_static: Option<Arc<crate::web_static::WebStaticRoot>>,
    pub(crate) web_auth: Arc<crate::web_auth::WebAuthState>,
    auth_rate_limiter: Arc<crate::web_hardening::AuthRateLimiter>,
    tls_acceptor: Option<tokio_rustls::TlsAcceptor>,
    pub(crate) fs_root: Option<std::path::PathBuf>,
}

/// 生产级 HTTP/SSE 控制面服务入口。
#[derive(Debug)]
pub struct HttpControlPlaneServer;

impl HttpControlPlaneServer {
    /// 绑定监听端口并启动后台 accept 循环。
    pub async fn bind(
        control_plane: Arc<HostControlPlane>,
        config: HttpServerConfig,
    ) -> Result<HttpServerHandle, String> {
        config.validate()?;
        let web_static = if let Some(dir) = config.web_dir.as_deref() {
            Some(Arc::new(crate::web_static::WebStaticRoot::resolve(dir)?))
        } else if config.web_embedded {
            Some(Arc::new(crate::web_static::WebStaticRoot::embedded()?))
        } else {
            None
        };
        let tls_acceptor = match (&config.tls_cert_path, &config.tls_key_path) {
            (Some(cert), Some(key)) => Some(crate::web_hardening::load_tls_acceptor(cert, key)?),
            _ => None,
        };
        let effective_is_tls = config.is_tls || tls_acceptor.is_some();
        let web_auth = Arc::new(crate::web_auth::WebAuthState::new(
            config.cors_origins.clone(),
            config.trust_proxy_proto,
            effective_is_tls,
        ));
        let auth_rate_limiter = Arc::new(crate::web_hardening::AuthRateLimiter::new(
            config.auth_rate_limit_max_failures,
            config.auth_rate_limit_window,
        ));
        let normalized_token = config.normalized_token();
        let listener = TcpListener::bind(config.bind_addr)
            .await
            .map_err(|err| format!("failed to bind {}: {err}", config.bind_addr))?;
        let local_addr = listener
            .local_addr()
            .map_err(|err| format!("failed to read local_addr: {err}"))?;
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let active_turns = Arc::new(Mutex::new(HashSet::new()));
        let star_hub = Arc::new(StarNodeHub::default());

        let weak_plane = Arc::downgrade(&control_plane);
        let shutdown_check = shutdown_rx.clone();
        let settlement_listener_id = control_plane.with_team_registry(|| {
            pony_agent_core::agent::orchestration::register_settlement_signal_listener(Arc::new(
                move |session_id| {
                    if *shutdown_check.borrow() {
                        return false;
                    }
                    let Some(plane) = weak_plane.upgrade() else {
                        return false;
                    };
                    let evt_id = plane
                        .event_bus()
                        .next_event_id(&format!("settlement:{session_id}"));
                    plane.event_bus().publish_control_event(
                        session_id,
                        "session:settlement_ready",
                        &evt_id,
                        EventAttentionTier::Milestone,
                        &json!({
                            "sessionId": session_id,
                        }),
                    );
                    true
                },
            ))
        });

        let state = Arc::new(ServerState {
            control_plane: Arc::clone(&control_plane),
            star_hub: Arc::clone(&star_hub),
            bearer_token: normalized_token,
            heartbeat_interval: config.heartbeat_interval,
            max_body_bytes: config.max_body_bytes,
            header_read_timeout: config.header_read_timeout,
            body_read_timeout: config.body_read_timeout,
            shutdown_rx: shutdown_rx.clone(),
            connection_semaphore: Arc::new(Semaphore::new(config.max_connections.max(1))),
            sse_semaphore: Arc::new(Semaphore::new(config.max_sse_clients.max(1))),
            ws_semaphore: Arc::new(Semaphore::new(crate::web_ws::DEFAULT_MAX_WS_CLIENTS)),
            blocking_semaphore: Arc::new(Semaphore::new(config.max_blocking_ops.max(1))),
            turn_semaphore: Arc::new(Semaphore::new(config.max_concurrent_turns.max(1))),
            active_turns: Arc::clone(&active_turns),
            created_sessions: Arc::new(Mutex::new(VecDeque::new())),
            web_static,
            web_auth,
            auth_rate_limiter,
            tls_acceptor,
            fs_root: config.fs_root.clone(),
        });

        let join_handle = tokio::spawn(run_accept_loop(listener, state, shutdown_rx));

        Ok(HttpServerHandle {
            local_addr,
            shutdown_tx,
            control_plane,
            star_hub,
            active_turns,
            settlement_listener_id,
            join_handle,
        })
    }
}

async fn run_accept_loop(
    listener: TcpListener,
    state: Arc<ServerState>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut conn_tasks: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();
    loop {
        while conn_tasks.try_join_next().is_some() {}
        if *shutdown_rx.borrow() {
            break;
        }
        tokio::select! {
            biased;
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            accept_res = listener.accept() => {
                match accept_res {
                    Ok((stream, peer)) => {
                        if let Ok(permit) = Arc::clone(&state.connection_semaphore).try_acquire_owned() {
                            spawn_http_connection(&mut conn_tasks, stream, peer, Arc::clone(&state), permit);
                        } else {
                            drop(stream);
                        }
                    }
                    Err(err) => eprintln!("[pony-serve] accept error: {err}"),
                }
            }
        }
    }
    let drain_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < drain_deadline {
        let remaining = drain_deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, conn_tasks.join_next()).await {
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => break,
        }
    }
    conn_tasks.abort_all();
}

fn spawn_http_connection(
    conn_tasks: &mut tokio::task::JoinSet<()>,
    stream: tokio::net::TcpStream,
    peer_addr: SocketAddr,
    state: Arc<ServerState>,
    conn_permit: tokio::sync::OwnedSemaphorePermit,
) {
    let _ = stream.set_nodelay(true);
    let mut shutdown_rx = state.shutdown_rx.clone();
    conn_tasks.spawn(async move {
        let _permit = conn_permit;
        if *shutdown_rx.borrow() {
            return;
        }
        if let Some(acceptor) = state.tls_acceptor.clone() {
            let handshake = tokio::select! {
                biased;
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        return;
                    }
                    return;
                }
                res = tokio::time::timeout(DEFAULT_TLS_HANDSHAKE_TIMEOUT, acceptor.accept(stream)) => res,
            };
            if let Ok(Ok(tls_stream)) = handshake {
                serve_http1_stream(TokioIo::new(tls_stream), peer_addr, state, shutdown_rx).await;
            }
        } else {
            serve_http1_stream(TokioIo::new(stream), peer_addr, state, shutdown_rx).await;
        }
    });
}

async fn serve_http1_stream<I>(
    io: TokioIo<I>,
    peer_addr: SocketAddr,
    state: Arc<ServerState>,
    mut shutdown_rx: watch::Receiver<bool>,
) where
    I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let header_timeout = state.header_read_timeout;
    let svc = service_fn(move |req| {
        let req_state = Arc::clone(&state);
        async move { Ok::<_, Infallible>(handle_request(req, req_state, peer_addr).await) }
    });
    let mut builder = http1::Builder::new();
    builder
        .timer(TokioTimer::new())
        .header_read_timeout(header_timeout)
        .keep_alive(true);
    let conn = builder.serve_connection(io, svc).with_upgrades();
    tokio::pin!(conn);
    tokio::select! {
        biased;
        changed = shutdown_rx.changed() => {
            if changed.is_err() || *shutdown_rx.borrow() {
                conn.as_mut().graceful_shutdown();
                let _ = tokio::time::timeout(Duration::from_secs(5), &mut conn).await;
            }
        }
        _ = &mut conn => {}
    }
}

pub(crate) fn internal_error_fallback() -> Response<ServerBody> {
    let mut resp = Response::new(ServerBody::Static(Some(Bytes::from_static(
        br#"{"error":{"code":"internal_error","message":"failed to encode HTTP response"}}"#,
    ))));
    *resp.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        http::HeaderValue::from_static("application/json; charset=utf-8"),
    );
    resp.headers_mut().insert(
        header::HeaderName::from_static("x-content-type-options"),
        http::HeaderValue::from_static("nosniff"),
    );
    resp
}

pub(crate) fn json_response(status: StatusCode, body: &Value) -> Response<ServerBody> {
    let Ok(encoded) = serde_json::to_vec(body) else {
        eprintln!("[pony-serve] failed to serialize JSON response body");
        return internal_error_fallback();
    };
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .header("x-content-type-options", "nosniff")
        .header("x-frame-options", "DENY")
        .header("referrer-policy", "no-referrer")
        .body(ServerBody::Static(Some(Bytes::from(encoded))))
        .unwrap_or_else(|_| internal_error_fallback())
}

pub(crate) fn error_response(
    status: StatusCode,
    code: &str,
    message: impl Into<String>,
) -> Response<ServerBody> {
    json_response(
        status,
        &json!({
            "error": {
                "code": code,
                "message": message.into(),
            }
        }),
    )
}

pub(crate) fn method_not_allowed_response(allow: &'static str) -> Response<ServerBody> {
    let mut resp = error_response(
        StatusCode::METHOD_NOT_ALLOWED,
        "method_not_allowed",
        format!("method not allowed; allowed: {allow}"),
    );
    if let Ok(val) = http::HeaderValue::from_str(allow) {
        resp.headers_mut().insert(header::ALLOW, val);
    }
    resp
}

pub(crate) fn constant_time_eq(provided: &[u8], expected: &[u8]) -> bool {
    let mut diff = usize::from(provided.len() != expected.len());
    for (i, &e) in expected.iter().enumerate() {
        let p = provided.get(i).copied().unwrap_or(0);
        diff |= usize::from(p ^ e);
    }
    std::hint::black_box(diff) == 0
}

/// 无认证本机模式下校验 `Host` 头为回环主机，阻断浏览器 DNS Rebinding 攻击。
fn is_loopback_host_header(req: &Request<Incoming>) -> bool {
    let Some(raw) = req.headers().get(header::HOST) else {
        return false;
    };
    let Ok(host_val) = raw.to_str() else {
        return false;
    };
    let trimmed = host_val.trim();
    if trimmed.is_empty() {
        return false;
    }
    let host_only = if let Some(rest) = trimmed.strip_prefix('[') {
        let Some((ip_part, after)) = rest.split_once(']') else {
            return false;
        };
        if !after.is_empty() && !after.starts_with(':') {
            return false;
        }
        ip_part
    } else {
        trimmed.split_once(':').map_or(trimmed, |(h, _)| h)
    };
    if host_only.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host_only
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

fn is_json_content_type(req: &Request<Incoming>) -> bool {
    let Some(raw) = req.headers().get(header::CONTENT_TYPE) else {
        return false;
    };
    let Ok(val) = raw.to_str() else {
        return false;
    };
    let media_type = val.split(';').next().unwrap_or("").trim();
    media_type.eq_ignore_ascii_case("application/json")
}

pub(crate) async fn read_json_body<T: for<'de> Deserialize<'de>>(
    req: Request<Incoming>,
    max_bytes: usize,
) -> Result<T, Response<ServerBody>> {
    read_json_body_with_timeout(req, max_bytes, DEFAULT_HTTP_BODY_READ_TIMEOUT).await
}

pub(crate) async fn read_json_body_with_timeout<T: for<'de> Deserialize<'de>>(
    req: Request<Incoming>,
    max_bytes: usize,
    timeout: Duration,
) -> Result<T, Response<ServerBody>> {
    let has_content_type = req.headers().contains_key(header::CONTENT_TYPE);
    let content_type_is_json = is_json_content_type(&req);
    let mut body = req.into_body();
    let mut buf = Vec::new();
    let read_fut = async {
        while let Some(frame_res) = body.frame().await {
            let frame = frame_res.map_err(|err| {
                error_response(
                    StatusCode::BAD_REQUEST,
                    "body_read_failed",
                    format!("failed to read request body: {err}"),
                )
            })?;
            if let Ok(chunk) = frame.into_data() {
                if buf.len().saturating_add(chunk.len()) > max_bytes {
                    return Err(error_response(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "payload_too_large",
                        format!("request body exceeds limit of {max_bytes} bytes"),
                    ));
                }
                buf.extend_from_slice(&chunk);
            }
        }
        Ok(())
    };
    match tokio::time::timeout(timeout, read_fut).await {
        Ok(Ok(())) => {}
        Ok(Err(resp)) => return Err(resp),
        Err(_) => {
            return Err(error_response(
                StatusCode::REQUEST_TIMEOUT,
                "body_read_timeout",
                "timed out while reading request body",
            ));
        }
    }
    if !buf.is_empty() && (!has_content_type || !content_type_is_json) {
        return Err(error_response(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
            "Content-Type must be application/json",
        ));
    }
    if buf.is_empty() {
        buf.extend_from_slice(b"{}");
    }
    serde_json::from_slice(&buf).map_err(|err| {
        error_response(
            StatusCode::BAD_REQUEST,
            "invalid_json",
            format!("invalid JSON body: {err}"),
        )
    })
}

pub(crate) async fn run_blocking<F, R>(state: &ServerState, f: F) -> Result<R, Response<ServerBody>>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    let Ok(permit) = Arc::clone(&state.blocking_semaphore).try_acquire_owned() else {
        return Err(error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_busy",
            "server reached maximum concurrent blocking operations",
        ));
    };
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        f()
    })
    .await
    .map_err(|err| {
        error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "blocking_task_failed",
            format!("internal worker failed: {err}"),
        )
    })
}

pub(crate) fn percent_decode_segment(raw: &str) -> Result<String, ()> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(());
            }
            let hi = char::from(bytes[i + 1]).to_digit(16).ok_or(())?;
            let lo = char::from(bytes[i + 2]).to_digit(16).ok_or(())?;
            let decoded = u8::try_from((hi << 4) | lo).map_err(|_| ())?;
            out.push(decoded);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| ())
}

pub(crate) fn query_param(query: Option<&str>, key: &str) -> Option<String> {
    let q = query?;
    for (k, v) in url::form_urlencoded::parse(q.as_bytes()) {
        if k == key {
            return Some(v.into_owned());
        }
    }
    None
}

pub(crate) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

pub(crate) fn is_valid_identifier(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id != "."
        && id != ".."
        && !id
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '/' || c == '\\')
}

async fn handle_request(
    req: Request<Incoming>,
    state: Arc<ServerState>,
    peer_addr: SocketAddr,
) -> Response<ServerBody> {
    let request_id = crate::web_hardening::resolve_request_id(req.headers());
    let req_method = req.method().clone();
    let accept_encoding = req
        .headers()
        .get(header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);
    let req_origin = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);
    let is_https = state.web_auth.is_https_request(req.headers(), peer_addr);
    let mut resp = dispatch_request(req, &state, peer_addr, is_https).await;
    state
        .web_auth
        .attach_cors_headers(req_origin.as_deref(), is_https, &mut resp);
    let mut resp = crate::web_hardening::maybe_compress_response(
        accept_encoding.as_deref(),
        &req_method,
        resp,
    );
    crate::web_hardening::attach_request_id(&mut resp, &request_id);
    resp
}

fn handle_probe_response(
    method: &Method,
    status: StatusCode,
    body: &Value,
) -> Response<ServerBody> {
    match *method {
        Method::GET => json_response(status, body),
        Method::HEAD => Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
            .header(header::CACHE_CONTROL, "no-store")
            .header("x-content-type-options", "nosniff")
            .header("x-frame-options", "DENY")
            .header("referrer-policy", "no-referrer")
            .body(ServerBody::Static(None))
            .unwrap_or_else(|_| internal_error_fallback()),
        _ => method_not_allowed_response("GET, HEAD"),
    }
}

async fn try_handle_public_or_static(
    req: &Request<Incoming>,
    method: &Method,
    path: &str,
    state: &Arc<ServerState>,
    peer_addr: SocketAddr,
) -> Option<Response<ServerBody>> {
    if state.bearer_token.is_none() && !is_loopback_host_header(req) {
        return Some(error_response(
            StatusCode::FORBIDDEN,
            "invalid_host",
            "Host header must be a loopback address when server runs without bearer token",
        ));
    }

    if path == "/health" {
        return Some(handle_probe_response(
            method,
            StatusCode::OK,
            &json!({ "status": "ok", "version": env!("CARGO_PKG_VERSION") }),
        ));
    }

    if path == "/livez" {
        return Some(handle_probe_response(
            method,
            StatusCode::OK,
            &json!({ "status": "ok" }),
        ));
    }

    if path == "/readyz" {
        let shutting_down = *state.shutdown_rx.borrow();
        let (status, label) = if shutting_down {
            (StatusCode::SERVICE_UNAVAILABLE, "shutting_down")
        } else {
            (StatusCode::OK, "ready")
        };
        return Some(handle_probe_response(
            method,
            status,
            &json!({ "status": label }),
        ));
    }

    if let Some(preflight) = state.web_auth.handle_preflight(req, peer_addr) {
        return Some(preflight);
    }

    let is_api_path = path == "/v1" || path.starts_with("/v1/");
    if !is_api_path {
        if let Some(static_root) = state.web_static.clone() {
            let inm = crate::web_static::extract_if_none_match(req);
            let m = method.clone();
            let p = path.to_string();
            return Some(
                run_blocking(state, move || {
                    static_root.serve_blocking(&m, inm.as_deref(), &p)
                })
                .await
                .unwrap_or_else(|resp| resp),
            );
        }
    }
    None
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "explicit transport scheme flag"
)]
async fn try_handle_pre_auth_routes(
    req: Request<Incoming>,
    method: &Method,
    path: &str,
    query: Option<&str>,
    state: &Arc<ServerState>,
    peer_addr: SocketAddr,
    is_https: bool,
) -> Result<Response<ServerBody>, Request<Incoming>> {
    let peer_ip = peer_addr.ip();
    if path == "/v1/auth/exchange" {
        return Ok(match *method {
            Method::POST => {
                if let Err(retry_after) = state.auth_rate_limiter.check_allowed(peer_ip) {
                    return Ok(crate::web_hardening::rate_limited_response(retry_after));
                }
                let resp = crate::web_auth::handle_exchange(
                    req,
                    state.bearer_token.as_deref(),
                    &state.web_auth,
                    state.body_read_timeout,
                    peer_addr,
                )
                .await;
                if resp.status() == StatusCode::UNAUTHORIZED {
                    state.auth_rate_limiter.record_failure(peer_ip);
                }
                resp
            }
            _ => method_not_allowed_response("POST"),
        });
    }
    if path == "/v1/auth/connect" {
        return Ok(match *method {
            Method::POST => {
                if let Err(retry_after) = state.auth_rate_limiter.check_allowed(peer_ip) {
                    return Ok(crate::web_hardening::rate_limited_response(retry_after));
                }
                let resp = crate::web_auth::handle_connect(
                    req,
                    state.bearer_token.as_deref(),
                    &state.web_auth,
                    state.body_read_timeout,
                )
                .await;
                if resp.status() == StatusCode::UNAUTHORIZED {
                    state.auth_rate_limiter.record_failure(peer_ip);
                }
                resp
            }
            _ => method_not_allowed_response("POST"),
        });
    }

    let raw_segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if *method == Method::GET
        && raw_segments.len() == 4
        && raw_segments[0] == "v1"
        && raw_segments[1] == "sessions"
        && raw_segments[3] == "events"
        && query_param(query, "ticket").is_some()
    {
        if let Err(retry_after) = state.auth_rate_limiter.check_allowed(peer_ip) {
            return Ok(crate::web_hardening::rate_limited_response(retry_after));
        }
        let Ok(decoded_sid) = percent_decode_segment(raw_segments[2]) else {
            return Ok(error_response(
                StatusCode::BAD_REQUEST,
                "invalid_path_encoding",
                "path contains malformed percent-encoding",
            ));
        };
        let ticket = query_param(query, "ticket").unwrap_or_default();
        if !is_valid_identifier(&decoded_sid)
            || !state.web_auth.consume_sse_ticket(&ticket, &decoded_sid)
        {
            state.auth_rate_limiter.record_failure(peer_ip);
            return Ok(error_response(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "invalid or expired SSE ticket",
            ));
        }
        return Ok(handle_sse_events(&req, &decoded_sid, query, state));
    }

    if *method == Method::GET
        && raw_segments.as_slice() == ["v1", "ws"]
        && query_param(query, "ticket").is_some()
    {
        if let Err(retry_after) = state.auth_rate_limiter.check_allowed(peer_ip) {
            return Ok(crate::web_hardening::rate_limited_response(retry_after));
        }
        if req.version() != hyper::Version::HTTP_11 {
            return Ok(error_response(
                StatusCode::BAD_REQUEST,
                "invalid_ws_upgrade",
                "WebSocket upgrade requires HTTP/1.1",
            ));
        }
        if let Err(resp) = crate::web_ws::validate_upgrade_headers(req.headers()) {
            return Ok(resp);
        }
        if let Err(resp) = crate::web_hardening::check_cswsh_for_ticket_ws(
            req.headers(),
            is_https,
            &state.web_auth,
        ) {
            return Ok(resp);
        }
        let ticket = query_param(query, "ticket").unwrap_or_default();
        let Some(principal) = state.web_auth.consume_ws_ticket(&ticket) else {
            state.auth_rate_limiter.record_failure(peer_ip);
            return Ok(error_response(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "invalid or expired WS ticket",
            ));
        };
        return Ok(crate::web_ws::handle_ws_upgrade(req, principal, state));
    }

    Err(req)
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "explicit transport scheme flag"
)]
async fn dispatch_request(
    req: Request<Incoming>,
    state: &Arc<ServerState>,
    peer_addr: SocketAddr,
    is_https: bool,
) -> Response<ServerBody> {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let query = req.uri().query().map(ToString::to_string);

    if let Some(resp) = try_handle_public_or_static(&req, &method, &path, state, peer_addr).await {
        return resp;
    }

    let peer_ip = peer_addr.ip();
    let req = match try_handle_pre_auth_routes(
        req,
        &method,
        &path,
        query.as_deref(),
        state,
        peer_addr,
        is_https,
    )
    .await
    {
        Ok(resp) => return resp,
        Err(req) => req,
    };
    let raw_segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();

    if state.bearer_token.is_some() {
        if let Err(retry_after) = state.auth_rate_limiter.check_allowed(peer_ip) {
            return crate::web_hardening::rate_limited_response(retry_after);
        }
    }
    let Some((principal, auth_source)) = state.web_auth.authenticate_request_with_source(
        &req,
        state.bearer_token.as_deref(),
        peer_addr,
    ) else {
        state.auth_rate_limiter.record_failure(peer_ip);
        let mut resp = error_response(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "missing or invalid Bearer token",
        );
        resp.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            http::HeaderValue::from_static("Bearer"),
        );
        return resp;
    };

    if auth_source == crate::web_auth::AuthSource::Cookie {
        if let Err(resp) = crate::web_hardening::check_csrf_for_cookie_request(
            req.headers(),
            &method,
            is_https,
            &state.web_auth,
        ) {
            return resp;
        }
    }

    let mut decoded_segments = Vec::with_capacity(raw_segments.len());
    for seg in &raw_segments {
        match percent_decode_segment(seg) {
            Ok(decoded) => decoded_segments.push(decoded),
            Err(()) => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_path_encoding",
                    "path contains malformed percent-encoding",
                );
            }
        }
    }
    let seg_refs: Vec<&str> = decoded_segments.iter().map(String::as_str).collect();

    if seg_refs.first() == Some(&"v1") && seg_refs.get(1) == Some(&"nodes") {
        return crate::node_hub_http::handle_node_request(
            &principal,
            method,
            &seg_refs,
            query.as_deref(),
            req,
            &state.star_hub,
            state.max_body_bytes,
        )
        .await;
    }
    match (method, seg_refs.as_slice()) {
        (Method::POST, ["v1", "rpc", command]) => {
            crate::web_rpc::handle_rpc(&principal, req, command, state).await
        }
        (Method::GET, ["v1", "fs", "list"]) => {
            crate::web_fs::handle_fs_list(&principal, query.as_deref(), state).await
        }
        (Method::POST, ["v1", "auth", "logout"]) => {
            crate::web_auth::handle_logout(&principal, is_https, &state.web_auth)
        }
        (Method::POST, ["v1", "auth", "sse-ticket"]) => {
            crate::web_auth::handle_sse_ticket(req, &state.web_auth, state.body_read_timeout).await
        }
        (Method::POST, ["v1", "auth", "ws-ticket"]) => {
            crate::web_auth::handle_ws_ticket(&principal, &state.web_auth)
        }
        (Method::GET, ["v1", "ws"]) => {
            if auth_source == crate::web_auth::AuthSource::Cookie {
                if let Err(resp) = crate::web_hardening::check_cswsh_for_cookie_ws(
                    req.headers(),
                    is_https,
                    &state.web_auth,
                ) {
                    return resp;
                }
            }
            crate::web_ws::handle_ws_upgrade(req, principal, state)
        }
        (Method::GET, ["v1", "auth", "devices"]) => {
            crate::web_auth::handle_list_devices(&principal, &state.web_auth)
        }
        (Method::DELETE, ["v1", "auth", "devices", did]) => {
            crate::web_auth::handle_revoke_device(&principal, did, &state.web_auth)
        }
        (_, ["v1", "rpc", _] | ["v1", "auth", "logout" | "sse-ticket" | "ws-ticket"]) => {
            method_not_allowed_response("POST")
        }
        (_, ["v1", "fs", "list"] | ["v1", "ws"] | ["v1", "auth", "devices"]) => {
            method_not_allowed_response("GET")
        }
        (_, ["v1", "auth", "devices", _]) => method_not_allowed_response("DELETE"),
        (Method::GET, ["v1", "sessions"]) => handle_list_sessions(state).await,
        (Method::POST, ["v1", "sessions"]) => handle_create_session(req, state).await,
        (Method::GET, ["v1", "sessions", sid, "state"]) => handle_get_state(sid, state).await,
        (Method::POST, ["v1", "sessions", sid, "cancel"]) => {
            handle_cancel_session(sid, state).await
        }
        (Method::POST, ["v1", "sessions", sid, "mailbox"]) => {
            handle_mailbox_deliver(req, sid, state).await
        }
        (Method::GET, ["v1", "sessions", sid, "mailbox"]) => {
            handle_mailbox_read(sid, query.as_deref(), state)
        }
        (Method::GET, ["v1", "sessions", sid, "approvals"]) => {
            handle_list_approvals(sid, state).await
        }
        (Method::POST, ["v1", "sessions", sid, "approvals"]) => {
            handle_approval_decision(req, sid, state).await
        }
        (Method::POST, ["v1", "sessions", sid, "turns"]) => {
            handle_start_turn(req, sid, state).await
        }
        (Method::GET, ["v1", "sessions", sid, "events"]) => {
            handle_sse_events(&req, sid, query.as_deref(), state)
        }
        (_, ["v1", "sessions"] | ["v1", "sessions", _, "mailbox" | "approvals"]) => {
            method_not_allowed_response("GET, POST")
        }
        (_, ["v1", "sessions", _, "state" | "events"]) => method_not_allowed_response("GET"),
        (_, ["v1", "sessions", _, "cancel" | "turns"]) => method_not_allowed_response("POST"),
        _ => error_response(StatusCode::NOT_FOUND, "not_found", "route not found"),
    }
}

async fn handle_list_sessions(state: &ServerState) -> Response<ServerBody> {
    let plane = Arc::clone(&state.control_plane);
    match run_blocking(state, move || plane.list_sessions()).await {
        Ok(sessions) => {
            let mut items: Vec<Value> = sessions
                .into_iter()
                .filter_map(|s| serde_json::to_value(s).ok())
                .collect();
            let existing: HashSet<String> = items
                .iter()
                .filter_map(|v| v.get("conversationId").and_then(Value::as_str))
                .map(ToString::to_string)
                .collect();
            let created = state
                .created_sessions
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            for sid in created {
                if !existing.contains(&sid) {
                    items.push(json!({
                        "conversationId": sid,
                        "title": "",
                        "turnCount": 0,
                        "archived": false,
                    }));
                }
            }
            json_response(StatusCode::OK, &json!({ "sessions": items }))
        }
        Err(resp) => resp,
    }
}

async fn handle_get_state(sid: &str, state: &ServerState) -> Response<ServerBody> {
    if !is_valid_identifier(sid) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_session_id",
            "invalid session id",
        );
    }
    let plane = Arc::clone(&state.control_plane);
    let sid_owned = sid.to_string();
    match run_blocking(state, move || plane.get_agent_state(&sid_owned)).await {
        Ok(snapshot) => json_response(
            StatusCode::OK,
            &serde_json::to_value(snapshot).unwrap_or(Value::Null),
        ),
        Err(resp) => resp,
    }
}

async fn handle_cancel_session(sid: &str, state: &ServerState) -> Response<ServerBody> {
    if !is_valid_identifier(sid) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_session_id",
            "invalid session id",
        );
    }
    let plane = Arc::clone(&state.control_plane);
    let sid_owned = sid.to_string();
    match run_blocking(state, move || {
        let cancelled_nodes = plane.cancel_session_tree(&sid_owned);
        let snapshot = plane.get_agent_state(&sid_owned);
        let evt_id = plane
            .event_bus()
            .next_event_id(&format!("cancel:{sid_owned}"));
        plane.event_bus().publish_control_event(
            &sid_owned,
            "session:cancelled",
            &evt_id,
            EventAttentionTier::Decision,
            &json!({
                "sessionId": sid_owned,
                "cancelledNodes": cancelled_nodes,
                "attentionTier": EventAttentionTier::Decision,
            }),
        );
        (cancelled_nodes, snapshot)
    })
    .await
    {
        Ok((cancelled_nodes, snapshot)) => json_response(
            StatusCode::OK,
            &json!({
                "sessionId": sid,
                "cancelledNodes": cancelled_nodes,
                "state": snapshot,
            }),
        ),
        Err(resp) => resp,
    }
}

fn handle_mailbox_read(
    sid: &str,
    query: Option<&str>,
    state: &ServerState,
) -> Response<ServerBody> {
    if !is_valid_identifier(sid) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_session_id",
            "invalid session id",
        );
    }
    let drain =
        query_param(query, "drain").is_some_and(|v| v.eq_ignore_ascii_case("true") || v == "1");
    if drain {
        let messages = state.control_plane.mailbox().drain(sid);
        json_response(
            StatusCode::OK,
            &json!({ "sessionId": sid, "drained": true, "messages": messages }),
        )
    } else {
        let pending = state.control_plane.mailbox().pending_len(sid);
        json_response(
            StatusCode::OK,
            &json!({ "sessionId": sid, "drained": false, "pendingCount": pending }),
        )
    }
}

async fn handle_list_approvals(sid: &str, state: &ServerState) -> Response<ServerBody> {
    if !is_valid_identifier(sid) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_session_id",
            "invalid session id",
        );
    }
    let plane = Arc::clone(&state.control_plane);
    let sid_owned = sid.to_string();
    match run_blocking(state, move || {
        let approvals = plane.list_pending_approvals(&sid_owned);
        let asks = plane.list_pending_asks(Some(&sid_owned));
        (approvals, asks)
    })
    .await
    {
        Ok((approvals, asks)) => json_response(
            StatusCode::OK,
            &json!({ "sessionId": sid, "approvals": approvals, "asks": asks }),
        ),
        Err(resp) => resp,
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateSessionBody {
    #[serde(default)]
    session_id: Option<String>,
}

async fn handle_create_session(
    req: Request<Incoming>,
    state: &ServerState,
) -> Response<ServerBody> {
    let body: CreateSessionBody =
        match read_json_body_with_timeout(req, state.max_body_bytes, state.body_read_timeout).await
        {
            Ok(v) => v,
            Err(resp) => return resp,
        };
    let sid = match body.session_id {
        Some(explicit) if !explicit.is_empty() => {
            if !is_valid_identifier(&explicit) {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_session_id",
                    "sessionId contains invalid characters",
                );
            }
            explicit
        }
        _ => new_session_id(),
    };
    let plane = Arc::clone(&state.control_plane);
    let sid_clone = sid.clone();
    match run_blocking(state, move || {
        plane.ensure_session_registered(&sid_clone);
        plane.get_agent_state(&sid_clone)
    })
    .await
    {
        Ok(snapshot) => {
            let mut created = state
                .created_sessions
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !created.iter().any(|s| s == &sid) {
                if created.len() >= 1024 {
                    let _ = created.pop_front();
                }
                created.push_back(sid.clone());
            }
            drop(created);
            json_response(
                StatusCode::CREATED,
                &json!({ "sessionId": sid, "state": snapshot }),
            )
        }
        Err(resp) => resp,
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MailboxDeliverBody {
    content: String,
    #[serde(default)]
    sender: Option<String>,
    #[serde(default)]
    delivery_id: Option<String>,
    #[serde(default)]
    mode: MailboxDeliveryMode,
    #[serde(default)]
    steer: bool,
}

async fn handle_mailbox_deliver(
    req: Request<Incoming>,
    sid: &str,
    state: &ServerState,
) -> Response<ServerBody> {
    if !is_valid_identifier(sid) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_session_id",
            "invalid session id",
        );
    }
    let body: MailboxDeliverBody =
        match read_json_body_with_timeout(req, state.max_body_bytes, state.body_read_timeout).await
        {
            Ok(v) => v,
            Err(resp) => return resp,
        };
    if body.content.trim().is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "empty_content",
            "mailbox message content cannot be empty",
        );
    }
    let deliver_req = MailboxDeliverRequest {
        target: sid.to_string(),
        content: body.content,
        sender: body.sender,
        delivery_id: body.delivery_id,
        mode: body.mode,
        steer: body.steer,
    };
    match state
        .control_plane
        .mailbox()
        .deliver(deliver_req, now_unix_ms())
    {
        Ok(outcome) => {
            if !outcome.deduplicated {
                let tier = match outcome.mode {
                    MailboxDeliveryMode::WakeExecute => EventAttentionTier::Milestone,
                    MailboxDeliveryMode::SilentInject => EventAttentionTier::Detail,
                };
                state.control_plane.event_bus().publish_control_event(
                    sid,
                    "mailbox:delivered",
                    &outcome.message_id,
                    tier,
                    &json!({
                        "sessionId": sid,
                        "messageId": outcome.message_id,
                        "mode": outcome.mode,
                        "shouldWake": outcome.should_wake,
                        "pendingInboxLen": outcome.pending_inbox_len,
                        "attentionTier": tier,
                    }),
                );
            }
            json_response(
                StatusCode::OK,
                &serde_json::to_value(&outcome).unwrap_or(Value::Null),
            )
        }
        Err(err) if err.contains("mailbox_full") => {
            error_response(StatusCode::TOO_MANY_REQUESTS, "mailbox_full", err)
        }
        Err(err) => error_response(StatusCode::BAD_REQUEST, "mailbox_error", err),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApprovalDecisionBody {
    request_id: String,
    decision: String,
    #[serde(default = "default_expected_version")]
    expected_version: u64,
    #[serde(default)]
    answer: Option<Value>,
}

const fn default_expected_version() -> u64 {
    1
}

async fn handle_approval_decision(
    req: Request<Incoming>,
    sid: &str,
    state: &ServerState,
) -> Response<ServerBody> {
    if !is_valid_identifier(sid) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_session_id",
            "invalid session id",
        );
    }
    let body: ApprovalDecisionBody =
        match read_json_body_with_timeout(req, state.max_body_bytes, state.body_read_timeout).await
        {
            Ok(v) => v,
            Err(resp) => return resp,
        };
    let req_id = body.request_id;
    if !is_valid_identifier(&req_id) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request_id",
            "requestId contains invalid characters",
        );
    }
    let decision = body.decision.trim().to_ascii_lowercase();
    if !matches!(decision.as_str(), "approve" | "reject" | "answer") {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_decision",
            format!("unsupported decision `{decision}`; expected approve|reject|answer"),
        );
    }

    let plane = Arc::clone(&state.control_plane);
    let sid_owned = sid.to_string();
    let req_id_worker = req_id.clone();
    let decision_clone = decision.clone();
    let expected_version = body.expected_version;
    let answer_val = body.answer.unwrap_or(Value::Null);

    let outcome = match run_blocking(state, move || match decision_clone.as_str() {
        "approve" => {
            plane.approve_control_request_in_session(&sid_owned, &req_id_worker, expected_version)
        }
        "reject" => {
            plane.cancel_approval_request_in_session(&sid_owned, &req_id_worker, expected_version)
        }
        _ => plane.answer_ask_in_session(&sid_owned, &req_id_worker, expected_version, answer_val),
    })
    .await
    {
        Ok(res) => res,
        Err(resp) => return resp,
    };

    match outcome {
        Ok(payload) => {
            let evt_id = state
                .control_plane
                .event_bus()
                .next_event_id(&format!("approval:{req_id}"));
            state.control_plane.event_bus().publish_control_event(
                sid,
                "approval:resolved",
                &evt_id,
                EventAttentionTier::Decision,
                &json!({
                    "sessionId": sid,
                    "requestId": req_id,
                    "decision": decision,
                    "attentionTier": EventAttentionTier::Decision,
                }),
            );
            json_response(
                StatusCode::OK,
                &json!({
                    "sessionId": sid,
                    "requestId": req_id,
                    "decision": decision,
                    "result": payload,
                }),
            )
        }
        Err(err) if err.contains("approval_session_mismatch") => {
            error_response(StatusCode::FORBIDDEN, "approval_session_mismatch", err)
        }
        Err(err) => error_response(StatusCode::CONFLICT, "approval_failed", err),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StartTurnBody {
    message: String,
    #[serde(default)]
    turn_id: Option<String>,
    #[serde(default)]
    provider_id: Option<String>,
    #[serde(default)]
    model_id: Option<String>,
}

struct NoopTurnEventSink;

impl TurnEventSink for NoopTurnEventSink {
    fn emit(&self, _name: &str, _payload: TurnStreamEvent) {}
}

struct ActiveTurnGuard {
    active_turns: Arc<Mutex<HashSet<String>>>,
    session_id: String,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

impl Drop for ActiveTurnGuard {
    fn drop(&mut self) {
        let mut guard = self
            .active_turns
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.remove(&self.session_id);
    }
}

async fn handle_start_turn(
    req: Request<Incoming>,
    sid: &str,
    state: &ServerState,
) -> Response<ServerBody> {
    if *state.shutdown_rx.borrow() {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_shutting_down",
            "server is shutting down",
        );
    }
    if !is_valid_identifier(sid) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_session_id",
            "invalid session id",
        );
    }
    let body: StartTurnBody =
        match read_json_body_with_timeout(req, state.max_body_bytes, state.body_read_timeout).await
        {
            Ok(v) => v,
            Err(resp) => return resp,
        };
    if body.message.trim().is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "empty_message",
            "turn message cannot be empty",
        );
    }
    let turn_id = match body.turn_id {
        Some(raw) if !raw.is_empty() => {
            if !is_valid_identifier(&raw) {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_turn_id",
                    "turnId contains invalid characters",
                );
            }
            raw
        }
        _ => format!("turn-{}", uuid::Uuid::now_v7()),
    };

    if *state.shutdown_rx.borrow() {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_shutting_down",
            "server is shutting down",
        );
    }
    {
        let mut active = state
            .active_turns
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !active.insert(sid.to_string()) {
            return error_response(
                StatusCode::CONFLICT,
                "session_turn_in_progress",
                format!("session `{sid}` already has an active turn"),
            );
        }
    }
    let Ok(permit) = Arc::clone(&state.turn_semaphore).try_acquire_owned() else {
        let mut active = state
            .active_turns
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        active.remove(sid);
        return error_response(
            StatusCode::TOO_MANY_REQUESTS,
            "turn_concurrency_limit",
            "server reached maximum concurrent HTTP turns",
        );
    };

    let turn_guard = ActiveTurnGuard {
        active_turns: Arc::clone(&state.active_turns),
        session_id: sid.to_string(),
        _permit: permit,
    };
    let cmd = StartTurnStreamCommand {
        turn_id: turn_id.clone(),
        input: TurnInput {
            message: body.message,
            display_message: None,
            provider_id: body.provider_id,
            model_id: body.model_id,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some(sid.to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            harness_mode: None,
        },
    };
    let plane = Arc::clone(&state.control_plane);
    let sid_owned = sid.to_string();
    let turn_id_for_worker = turn_id.clone();
    tokio::task::spawn_blocking(move || {
        let _guard = turn_guard;
        let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            plane.start_turn_stream(&NoopTurnEventSink, cmd);
        }));
        if run.is_err() {
            let evt_id = plane
                .event_bus()
                .next_event_id(&format!("panic:{turn_id_for_worker}"));
            plane.event_bus().publish_control_event(
                &sid_owned,
                "turn:failed",
                &evt_id,
                EventAttentionTier::Decision,
                &json!({
                    "sessionId": sid_owned,
                    "turnId": turn_id_for_worker,
                    "error": "turn worker panicked",
                    "attentionTier": EventAttentionTier::Decision,
                }),
            );
        }
    });

    json_response(
        StatusCode::ACCEPTED,
        &json!({ "sessionId": sid, "turnId": turn_id, "accepted": true }),
    )
}

fn handle_sse_events(
    req: &Request<Incoming>,
    sid: &str,
    query: Option<&str>,
    state: &ServerState,
) -> Response<ServerBody> {
    if !is_valid_identifier(sid) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_session_id",
            "invalid session id",
        );
    }
    let min_tier = match query_param(query, "min_tier") {
        Some(raw) => match parse_attention_tier(&raw) {
            Some(t) => t,
            None => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_min_tier",
                    format!("invalid min_tier `{raw}`; expected detail|milestone|decision"),
                );
            }
        },
        None => EventAttentionTier::Detail,
    };
    let Ok(sse_permit) = Arc::clone(&state.sse_semaphore).try_acquire_owned() else {
        return error_response(
            StatusCode::TOO_MANY_REQUESTS,
            "sse_client_limit",
            "server reached maximum concurrent SSE clients",
        );
    };
    let last_event_id = req
        .headers()
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let subscription = state
        .control_plane
        .event_bus()
        .subscribe(sid, min_tier, last_event_id);
    let (tx, body_rx) = mpsc::channel::<Bytes>(64);
    let target_session = sid.to_string();
    let heartbeat_interval = state.heartbeat_interval;
    let shutdown_rx = state.shutdown_rx.clone();

    tokio::spawn(run_sse_stream(
        subscription,
        tx,
        target_session,
        min_tier,
        heartbeat_interval,
        shutdown_rx,
        sse_permit,
    ));

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header("x-accel-buffering", "no")
        .body(ServerBody::Stream(body_rx))
        .unwrap_or_else(|_| internal_error_fallback())
}

fn record_seen_id(seen_ids: &mut HashSet<String>, seen_order: &mut VecDeque<String>, id: String) {
    if seen_ids.contains(&id) {
        return;
    }
    if seen_order.len() >= 256 {
        if let Some(old) = seen_order.pop_front() {
            seen_ids.remove(&old);
        }
    }
    seen_ids.insert(id.clone());
    seen_order.push_back(id);
}

async fn send_sse_chunk(
    tx: &mpsc::Sender<Bytes>,
    shutdown_rx: &mut watch::Receiver<bool>,
    chunk: Bytes,
) -> bool {
    if *shutdown_rx.borrow() {
        return false;
    }
    tokio::select! {
        biased;
        changed = shutdown_rx.changed() => {
            let _ = changed;
            false
        }
        res = tokio::time::timeout(DEFAULT_SSE_SEND_TIMEOUT, tx.send(chunk)) => {
            matches!(res, Ok(Ok(())))
        }
    }
}

async fn send_sse_shutdown_frame(tx: &mpsc::Sender<Bytes>) {
    let frame =
        Bytes::from_static(b"event: stream:shutdown\ndata: {\"reason\":\"server_shutdown\"}\n\n");
    let _ = tokio::time::timeout(Duration::from_secs(1), tx.send(frame)).await;
}

async fn run_sse_stream(
    mut subscription: SseSubscription,
    tx: mpsc::Sender<Bytes>,
    target_session: String,
    min_tier: EventAttentionTier,
    heartbeat_interval: Duration,
    mut shutdown_rx: watch::Receiver<bool>,
    _sse_permit: tokio::sync::OwnedSemaphorePermit,
) {
    if *shutdown_rx.borrow() {
        send_sse_shutdown_frame(&tx).await;
        return;
    }
    if !send_sse_chunk(
        &tx,
        &mut shutdown_rx,
        Bytes::from_static(b"retry: 3000\n\n"),
    )
    .await
    {
        if *shutdown_rx.borrow() {
            send_sse_shutdown_frame(&tx).await;
        }
        return;
    }
    if subscription.replay_gap {
        let gap = Bytes::from_static(
            b"event: stream:gap\ndata: {\"reason\":\"last_event_id_evicted\"}\n\n",
        );
        if !send_sse_chunk(&tx, &mut shutdown_rx, gap).await {
            if *shutdown_rx.borrow() {
                send_sse_shutdown_frame(&tx).await;
            }
            return;
        }
    }

    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut seen_order: VecDeque<String> = VecDeque::new();
    for env in subscription.replay {
        record_seen_id(&mut seen_ids, &mut seen_order, env.event_id);
        if !send_sse_chunk(&tx, &mut shutdown_rx, Bytes::from(env.frame)).await {
            if *shutdown_rx.borrow() {
                send_sse_shutdown_frame(&tx).await;
            }
            return;
        }
    }
    if !send_sse_chunk(
        &tx,
        &mut shutdown_rx,
        Bytes::from_static(b": connected\n\n"),
    )
    .await
    {
        if *shutdown_rx.borrow() {
            send_sse_shutdown_frame(&tx).await;
        }
        return;
    }

    let mut hb = tokio::time::interval(heartbeat_interval);
    hb.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let _ = hb.tick().await;

    loop {
        tokio::select! {
            biased;
            () = tx.closed() => break,
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    send_sse_shutdown_frame(&tx).await;
                    break;
                }
            }
            _ = hb.tick() => {
                if !send_sse_chunk(&tx, &mut shutdown_rx, Bytes::from_static(b": heartbeat\n\n")).await {
                    break;
                }
            }
            recv = subscription.rx.recv() => {
                if !forward_sse_recv(recv, &tx, &mut shutdown_rx, &target_session, min_tier, &mut seen_ids, &mut seen_order).await {
                    break;
                }
            }
        }
    }
}

async fn forward_sse_recv(
    recv: Result<SseEventEnvelope, broadcast::error::RecvError>,
    tx: &mpsc::Sender<Bytes>,
    shutdown_rx: &mut watch::Receiver<bool>,
    target_session: &str,
    min_tier: EventAttentionTier,
    seen_ids: &mut HashSet<String>,
    seen_order: &mut VecDeque<String>,
) -> bool {
    match recv {
        Ok(env) => {
            if env.session_id != target_session
                || !tier_meets_min(env.attention_tier, min_tier)
                || seen_ids.contains(&env.event_id)
            {
                return true;
            }
            record_seen_id(seen_ids, seen_order, env.event_id);
            send_sse_chunk(tx, shutdown_rx, Bytes::from(env.frame)).await
        }
        Err(broadcast::error::RecvError::Lagged(skipped)) => {
            let frame = format!("event: stream:lagged\ndata: {{\"skipped\":{skipped}}}\n\n");
            send_sse_chunk(tx, shutdown_rx, Bytes::from(frame)).await
        }
        Err(broadcast::error::RecvError::Closed) => false,
    }
}
