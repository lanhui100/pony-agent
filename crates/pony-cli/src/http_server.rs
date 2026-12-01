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
//! - `POST /v1/sessions/:id/approvals`（`approve` / `reject` / `answer`）
//! - `POST /v1/sessions/:id/turns`（触发受管流式回合，事件自动广播到事件总线）
//! - `GET  /v1/sessions/:id/events`（分级过滤 `?min_tier=detail|milestone|decision` + `Last-Event-ID` 重放 + 心跳保活）
//!
//! 安全硬不变量：
//! 1. 非 loopback 地址若未配置非空 `bearer_token`，启动直接 fail-closed 拒绝绑定；
//! 2. 请求体硬上限（默认 1 MiB），超限流式截断并返回 `413 Payload Too Large`；
//! 3. Bearer Token 采用常量时间字节比较。

use bytes::Bytes;
use http::{header, Method, Request, Response, StatusCode};
use http_body::{Body, Frame};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use pony_agent_core::agent::control_plane::{HostControlPlane, StartTurnStreamCommand};
use pony_agent_core::agent::mailbox::{MailboxDeliverRequest, MailboxDeliveryMode};
use pony_agent_core::agent::runtime::{TurnInput, TurnStreamEvent};
use pony_agent_core::agent::session::new_session_id;
use pony_agent_core::agent::sse_adapter::{parse_attention_tier, tier_meets_min};
use pony_agent_core::agent::turn_flow::TurnEventSink;
use pony_protocol::attention::EventAttentionTier;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashSet, VecDeque};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc, watch};

/// 默认最大 HTTP 请求体（1 MiB）。
pub const DEFAULT_MAX_HTTP_BODY_BYTES: usize = 1_048_576;
/// 默认 SSE 保活心跳间隔（15 秒）。
pub const DEFAULT_SSE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);

/// HTTP/SSE 控制面服务配置。
#[derive(Debug, Clone)]
pub struct HttpServerConfig {
    pub bind_addr: SocketAddr,
    pub bearer_token: Option<String>,
    pub heartbeat_interval: Duration,
    pub max_body_bytes: usize,
}

impl HttpServerConfig {
    #[must_use]
    pub fn loopback(port: u16) -> Self {
        Self {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], port)),
            bearer_token: None,
            heartbeat_interval: DEFAULT_SSE_HEARTBEAT_INTERVAL,
            max_body_bytes: DEFAULT_MAX_HTTP_BODY_BYTES,
        }
    }

    #[must_use]
    pub fn with_bearer_token(mut self, token: Option<String>) -> Self {
        self.bearer_token = token.map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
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

    /// 安全校验：非 loopback 地址必须提供非空 Bearer Token（fail-closed）。
    pub fn validate(&self) -> Result<(), String> {
        let has_token = self
            .bearer_token
            .as_deref()
            .is_some_and(|t| !t.trim().is_empty());
        if !self.bind_addr.ip().is_loopback() && !has_token {
            return Err(format!(
                "refusing to bind non-loopback address {} without bearer token (set --token or PONY_SERVE_TOKEN)",
                self.bind_addr
            ));
        }
        Ok(())
    }
}

/// 运行中的 HTTP/SSE 控制面服务句柄。
#[derive(Debug)]
pub struct HttpServerHandle {
    local_addr: SocketAddr,
    shutdown_tx: watch::Sender<bool>,
    join_handle: tokio::task::JoinHandle<()>,
}

impl HttpServerHandle {
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// 触发优雅停机并等待监听循环退出。
    pub async fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        let _ = self.join_handle.await;
    }
}

/// 统一响应体：静态字节（JSON/错误）或异步通道流（SSE）。
enum ServerBody {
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

struct ServerState {
    control_plane: Arc<HostControlPlane>,
    bearer_token: Option<String>,
    heartbeat_interval: Duration,
    max_body_bytes: usize,
    shutdown_rx: watch::Receiver<bool>,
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
        let listener = TcpListener::bind(config.bind_addr)
            .await
            .map_err(|err| format!("failed to bind {}: {err}", config.bind_addr))?;
        let local_addr = listener
            .local_addr()
            .map_err(|err| format!("failed to read local_addr: {err}"))?;
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let state = Arc::new(ServerState {
            control_plane,
            bearer_token: config.bearer_token,
            heartbeat_interval: config.heartbeat_interval,
            max_body_bytes: config.max_body_bytes,
            shutdown_rx: shutdown_rx.clone(),
        });

        let join_handle = tokio::spawn(run_accept_loop(listener, state, shutdown_rx));

        Ok(HttpServerHandle {
            local_addr,
            shutdown_tx,
            join_handle,
        })
    }
}


async fn run_accept_loop(
    listener: TcpListener,
    state: Arc<ServerState>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            accept_res = listener.accept() => {
                match accept_res {
                    Ok((stream, _peer)) => spawn_http_connection(stream, Arc::clone(&state)),
                    Err(err) => eprintln!("[pony-serve] accept error: {err}"),
                }
            }
        }
    }
}

fn spawn_http_connection(stream: tokio::net::TcpStream, state: Arc<ServerState>) {
    tokio::spawn(async move {
        let io = TokioIo::new(stream);
        let svc = service_fn(move |req| {
            let req_state = Arc::clone(&state);
            async move { Ok::<_, Infallible>(handle_request(req, req_state).await) }
        });
        let _ = http1::Builder::new().serve_connection(io, svc).await;
    });
}

fn json_response(status: StatusCode, body: &Value) -> Response<ServerBody> {
    let encoded = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .body(ServerBody::Static(Some(Bytes::from(encoded))))
        .unwrap_or_else(|_| Response::new(ServerBody::Static(None)))
}

fn error_response(status: StatusCode, code: &str, message: impl Into<String>) -> Response<ServerBody> {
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

fn check_auth(req: &Request<Incoming>, expected_token: Option<&str>) -> bool {
    let Some(expected) = expected_token else {
        return true;
    };
    let Some(raw) = req.headers().get(header::AUTHORIZATION) else {
        return false;
    };
    let Ok(header_str) = raw.to_str() else {
        return false;
    };
    let Some(provided) = header_str.strip_prefix("Bearer ") else {
        return false;
    };
    constant_time_eq(provided.as_bytes(), expected.as_bytes())
}

async fn read_json_body<T: for<'de> Deserialize<'de>>(
    req: Request<Incoming>,
    max_bytes: usize,
) -> Result<T, Response<ServerBody>> {
    let mut body = req.into_body();
    let mut buf = Vec::new();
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

fn query_param<'a>(query: Option<&'a str>, key: &str) -> Option<&'a str> {
    let q = query?;
    for pair in q.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == key {
                return Some(v);
            }
        }
    }
    None
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn is_valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.chars().any(|c| c.is_control() || c == '/' || c == '\\')
}

async fn handle_request(req: Request<Incoming>, state: Arc<ServerState>) -> Response<ServerBody> {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let query = req.uri().query().map(ToString::to_string);

    if method == Method::GET && path == "/health" {
        return json_response(
            StatusCode::OK,
            &json!({
                "status": "ok",
                "version": env!("CARGO_PKG_VERSION"),
            }),
        );
    }

    if !check_auth(&req, state.bearer_token.as_deref()) {
        return error_response(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "missing or invalid Bearer token",
        );
    }

    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    match (method, segments.as_slice()) {
        (Method::GET, ["v1", "sessions"]) => {
            let sessions = state.control_plane.list_sessions();
            json_response(StatusCode::OK, &json!({ "sessions": sessions }))
        }
        (Method::POST, ["v1", "sessions"]) => handle_create_session(req, &state).await,
        (Method::GET, ["v1", "sessions", sid, "state"]) => {
            if !is_valid_session_id(sid) {
                return error_response(StatusCode::BAD_REQUEST, "invalid_session_id", "invalid session id");
            }
            let snapshot = state.control_plane.get_agent_state(sid);
            json_response(StatusCode::OK, &serde_json::to_value(snapshot).unwrap_or(Value::Null))
        }
        (Method::POST, ["v1", "sessions", sid, "cancel"]) => {
            if !is_valid_session_id(sid) {
                return error_response(StatusCode::BAD_REQUEST, "invalid_session_id", "invalid session id");
            }
            let cancelled_nodes = state.control_plane.cancel_session_tree(sid);
            let snapshot = state.control_plane.get_agent_state(sid);
            let evt_id = format!("cancel:{}:{}", sid, now_unix_ms());
            state.control_plane.event_bus().publish_control_event(
                sid,
                "session:cancelled",
                &evt_id,
                EventAttentionTier::Decision,
                &json!({
                    "sessionId": sid,
                    "cancelledNodes": cancelled_nodes,
                    "attentionTier": EventAttentionTier::Decision,
                }),
            );
            json_response(
                StatusCode::OK,
                &json!({
                    "sessionId": sid,
                    "cancelledNodes": cancelled_nodes,
                    "state": snapshot,
                }),
            )
        }
        (Method::POST, ["v1", "sessions", sid, "mailbox"]) => {
            handle_mailbox_deliver(req, sid, &state).await
        }
        (Method::GET, ["v1", "sessions", sid, "mailbox"]) => {
            if !is_valid_session_id(sid) {
                return error_response(StatusCode::BAD_REQUEST, "invalid_session_id", "invalid session id");
            }
            let drain = query_param(query.as_deref(), "drain")
                .is_some_and(|v| v.eq_ignore_ascii_case("true") || v == "1");
            if drain {
                let messages = state.control_plane.mailbox().drain(sid);
                json_response(
                    StatusCode::OK,
                    &json!({
                        "sessionId": sid,
                        "drained": true,
                        "messages": messages,
                    }),
                )
            } else {
                let pending = state.control_plane.mailbox().pending_len(sid);
                json_response(
                    StatusCode::OK,
                    &json!({
                        "sessionId": sid,
                        "drained": false,
                        "pendingCount": pending,
                    }),
                )
            }
        }
        (Method::GET, ["v1", "sessions", sid, "approvals"]) => {
            if !is_valid_session_id(sid) {
                return error_response(StatusCode::BAD_REQUEST, "invalid_session_id", "invalid session id");
            }
            let approvals = state.control_plane.list_pending_approvals(sid);
            let asks = state.control_plane.list_pending_asks(Some(sid));
            json_response(
                StatusCode::OK,
                &json!({
                    "sessionId": sid,
                    "approvals": approvals,
                    "asks": asks,
                }),
            )
        }
        (Method::POST, ["v1", "sessions", sid, "approvals"]) => {
            handle_approval_decision(req, sid, &state).await
        }
        (Method::POST, ["v1", "sessions", sid, "turns"]) => {
            handle_start_turn(req, sid, &state).await
        }
        (Method::GET, ["v1", "sessions", sid, "events"]) => {
            handle_sse_events(&req, sid, query.as_deref(), &state)
        }
        _ => error_response(StatusCode::NOT_FOUND, "not_found", "route not found"),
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
    let body: CreateSessionBody = match read_json_body(req, state.max_body_bytes).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let sid = match body.session_id {
        Some(explicit) if !explicit.trim().is_empty() => {
            let trimmed = explicit.trim().to_string();
            if !is_valid_session_id(&trimmed) {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_session_id",
                    "sessionId contains invalid characters",
                );
            }
            trimmed
        }
        _ => new_session_id(),
    };
    let _ = state.control_plane.cancel_tree().ensure_session_token(&sid);
    let snapshot = state.control_plane.get_agent_state(&sid);
    json_response(
        StatusCode::CREATED,
        &json!({
            "sessionId": sid,
            "state": snapshot,
        }),
    )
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
    if !is_valid_session_id(sid) {
        return error_response(StatusCode::BAD_REQUEST, "invalid_session_id", "invalid session id");
    }
    let body: MailboxDeliverBody = match read_json_body(req, state.max_body_bytes).await {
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
    if !is_valid_session_id(sid) {
        return error_response(StatusCode::BAD_REQUEST, "invalid_session_id", "invalid session id");
    }
    let body: ApprovalDecisionBody = match read_json_body(req, state.max_body_bytes).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let decision = body.decision.trim().to_ascii_lowercase();
    let result = match decision.as_str() {
        "approve" => state
            .control_plane
            .approve_control_request(&body.request_id, body.expected_version),
        "reject" => state
            .control_plane
            .cancel_approval_request(&body.request_id, body.expected_version),
        "answer" => {
            let answer_val = body.answer.unwrap_or(Value::Null);
            state.control_plane.answer_ask_in_session(
                sid,
                &body.request_id,
                body.expected_version,
                answer_val,
            )
        }
        other => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_decision",
                format!("unsupported decision `{other}`; expected approve|reject|answer"),
            );
        }
    };
    match result {
        Ok(payload) => {
            let evt_id = format!("approval:{}:{}", body.request_id, now_unix_ms());
            state.control_plane.event_bus().publish_control_event(
                sid,
                "approval:resolved",
                &evt_id,
                EventAttentionTier::Decision,
                &json!({
                    "sessionId": sid,
                    "requestId": body.request_id,
                    "decision": decision,
                    "attentionTier": EventAttentionTier::Decision,
                }),
            );
            json_response(
                StatusCode::OK,
                &json!({
                    "sessionId": sid,
                    "requestId": body.request_id,
                    "decision": decision,
                    "result": payload,
                }),
            )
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

async fn handle_start_turn(
    req: Request<Incoming>,
    sid: &str,
    state: &ServerState,
) -> Response<ServerBody> {
    if !is_valid_session_id(sid) {
        return error_response(StatusCode::BAD_REQUEST, "invalid_session_id", "invalid session id");
    }
    let body: StartTurnBody = match read_json_body(req, state.max_body_bytes).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let turn_id = body
        .turn_id
        .filter(|id| !id.trim().is_empty())
        .unwrap_or_else(|| format!("turn-{}", uuid::Uuid::now_v7()));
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
            plan_execution_approval: None,
        },
    };
    let plane = Arc::clone(&state.control_plane);
    tokio::task::spawn_blocking(move || {
        plane.start_turn_stream(&NoopTurnEventSink, cmd);
    });
    json_response(
        StatusCode::ACCEPTED,
        &json!({
            "sessionId": sid,
            "turnId": turn_id,
            "accepted": true,
        }),
    )
}

fn handle_sse_events(
    req: &Request<Incoming>,
    sid: &str,
    query: Option<&str>,
    state: &ServerState,
) -> Response<ServerBody> {
    if !is_valid_session_id(sid) {
        return error_response(StatusCode::BAD_REQUEST, "invalid_session_id", "invalid session id");
    }
    let min_tier = match query_param(query, "min_tier") {
        Some(raw) => match parse_attention_tier(raw) {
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
    let last_event_id = req
        .headers()
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let (replay, rx) = state
        .control_plane
        .event_bus()
        .subscribe(sid, min_tier, last_event_id);
    let (tx, body_rx) = mpsc::channel::<Bytes>(64);
    let target_session = sid.to_string();
    let heartbeat_interval = state.heartbeat_interval;
    let shutdown_rx = state.shutdown_rx.clone();

    tokio::spawn(run_sse_stream(
        replay,
        rx,
        tx,
        target_session,
        min_tier,
        heartbeat_interval,
        shutdown_rx,
    ));

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-cache")
        .header("x-accel-buffering", "no")
        .body(ServerBody::Stream(body_rx))
        .unwrap_or_else(|_| Response::new(ServerBody::Static(None)))
}


async fn run_sse_stream(
    replay: Vec<pony_agent_core::agent::sse_adapter::SseEventEnvelope>,
    mut rx: broadcast::Receiver<pony_agent_core::agent::sse_adapter::SseEventEnvelope>,
    tx: mpsc::Sender<Bytes>,
    target_session: String,
    min_tier: EventAttentionTier,
    heartbeat_interval: Duration,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut seen_order: VecDeque<String> = VecDeque::new();
    for env in replay {
        seen_ids.insert(env.event_id.clone());
        seen_order.push_back(env.event_id);
        if tx.send(Bytes::from(env.frame)).await.is_err() {
            return;
        }
    }
    if tx.send(Bytes::from_static(b": connected\n\n")).await.is_err() {
        return;
    }

    let mut hb = tokio::time::interval(heartbeat_interval);
    hb.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let _ = hb.tick().await;

    loop {
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            _ = hb.tick() => {
                if tx.send(Bytes::from_static(b": heartbeat\n\n")).await.is_err() {
                    break;
                }
            }
            recv = rx.recv() => {
                if !forward_sse_recv(recv, &tx, &target_session, min_tier, &mut seen_ids, &mut seen_order).await {
                    break;
                }
            }
        }
    }
}

async fn forward_sse_recv(
    recv: Result<pony_agent_core::agent::sse_adapter::SseEventEnvelope, broadcast::error::RecvError>,
    tx: &mpsc::Sender<Bytes>,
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
            if seen_order.len() >= 256 {
                if let Some(old) = seen_order.pop_front() {
                    seen_ids.remove(&old);
                }
            }
            seen_ids.insert(env.event_id.clone());
            seen_order.push_back(env.event_id);
            tx.send(Bytes::from(env.frame)).await.is_ok()
        }
        Err(broadcast::error::RecvError::Lagged(skipped)) => {
            let frame = format!("event: stream:lagged\ndata: {{\"skipped\":{skipped}}}\n\n");
            tx.send(Bytes::from(frame)).await.is_ok()
        }
        Err(broadcast::error::RecvError::Closed) => false,
    }
}
