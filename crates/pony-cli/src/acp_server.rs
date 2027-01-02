//! P2-B：双向 ACP Server 入口（`pony acp-server`，JSON-RPC 2.0 over stdio）。
//!
//! 面向外部 IDE / 多语言宿主提供标准双向 JSON-RPC 2.0 协议入口，复刻并打通与 HTTP/SSE 同源的
//! `HostControlPlane` 实例级原语：
//! - `initialize`：协议版本与能力协商
//! - `session/new` / `session/list` / `session/state`：会话创建、枚举与权威 7 态快照
//! - `session/subscribe` / `session/unsubscribe`：订阅按 `EventAttentionTier` 分级过滤的实时 `session/update` 推送
//! - `session/prompt`：有界并发（信号量 + 按会话互斥 + panic 隔离）触发真实回合流
//! - `session/cancel`：支持 Request 与 Notification 双形态，触发结构化级联取消树
//! - `mailbox/deliver` / `mailbox/drain`：幂等双投递信箱（`wake_execute` / `silent_inject`）
//! - `approval/list` / `approval/respond`：会话作用域严格校验的待审批查询与审批/作答回传（阻断跨会话越权）
//!
//! 并发与安全不变量：
//! 1. stdout 仅由唯一串行 writer 任务写入，响应通道与通知通道分离且响应优先，杜绝慢读阻塞 RPC 响应或帧交错；诊断日志强制改道 stderr；
//! 2. 读入单行上限 1 MiB（有界分块读）并严格校验 UTF-8，超限返回 `-32600`、非法 UTF-8 返回 `-32700`；
//! 3. 所有阻塞 `HostControlPlane` 调用通过有界 `spawn_blocking` 信号量卸载，不阻塞 RPC 读写循环；
//! 4. EOF / 停机时注销全局 settlement 监听器、取消全部订阅与在途会话，并有界等待刷盘结束。

use pony_agent_core::agent::control_plane::{
    HostControlPlane, HostControlPlaneBuilder, StartTurnStreamCommand,
};
use pony_agent_core::agent::mailbox::{MailboxDeliverRequest, MailboxDeliveryMode};
use pony_agent_core::agent::runtime::{AgentRuntimeBuilder, TurnInput, TurnStreamEvent};
use pony_agent_core::agent::session::{new_session_id, SessionStore};
use pony_agent_core::agent::sse_adapter::{
    parse_attention_tier, tier_meets_min, SseEventEnvelope, SseSubscription,
};
use pony_agent_core::agent::turn_flow::TurnEventSink;
use pony_protocol::acp_protocol::{method, PROTOCOL_VERSION};
use pony_protocol::attention::EventAttentionTier;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{broadcast, mpsc, watch, Semaphore};

/// 单条 JSON-RPC 2.0 输入行硬上限（1 MiB）。
pub const MAX_RPC_LINE_BYTES: usize = 1_048_576;
/// 默认并发 ACP 回合上限。
pub const DEFAULT_ACP_MAX_CONCURRENT_TURNS: usize = 16;
/// 最大同时活跃订阅会话数。
pub const MAX_ACP_SUBSCRIPTIONS: usize = 256;
/// 默认单次 stdout 写入刷盘超时。
const DEFAULT_ACP_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// 默认并发阻塞任务上限。
const DEFAULT_ACP_MAX_BLOCKING_OPS: usize = 64;
/// 去重事件窗口上限。
const SEEN_EVENT_ID_CAP: usize = 256;

const ERR_PARSE: i64 = -32700;
const ERR_INVALID_REQUEST: i64 = -32600;
const ERR_METHOD_NOT_FOUND: i64 = -32601;
const ERR_INVALID_PARAMS: i64 = -32602;
const ERR_INTERNAL: i64 = -32603;
const ERR_BUSY: i64 = -32001;
const ERR_FORBIDDEN: i64 = -32003;
const ERR_CONFLICT: i64 = -32009;

type SubscriptionMap = Arc<Mutex<HashMap<String, (u64, watch::Sender<bool>)>>>;

struct AcpServerState {
    control_plane: Arc<HostControlPlane>,
    resp_tx: mpsc::Sender<String>,
    notif_tx: mpsc::Sender<String>,
    shutdown_rx: watch::Receiver<bool>,
    turn_semaphore: Arc<Semaphore>,
    blocking_semaphore: Arc<Semaphore>,
    active_turns: Arc<Mutex<HashSet<String>>>,
    created_sessions: Arc<Mutex<VecDeque<String>>>,
    subscriptions: SubscriptionMap,
    next_sub_gen: AtomicU64,
}

struct ParsedRpcRequest {
    id: Option<Value>,
    method: String,
    params: Value,
}

fn rpc_ok(id: &Value, result: &Value) -> String {
    serde_json::to_string(&json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    }))
    .unwrap_or_else(|_| r#"{"jsonrpc":"2.0","id":null,"result":null}"#.to_string())
}

fn rpc_err(id: &Value, code: i64, message: impl Into<String>) -> String {
    serde_json::to_string(&json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        }
    }))
    .unwrap_or_else(|_| {
        r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32603,"message":"encode error"}}"#
            .to_string()
    })
}

fn rpc_notification(method: &str, params: &Value) -> Option<String> {
    serde_json::to_string(&json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": params,
    }))
    .ok()
}

fn is_valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id != "."
        && id != ".."
        && !id
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '/' || c == '\\')
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

async fn run_blocking<F, R>(state: &AcpServerState, f: F) -> Result<R, (i64, String)>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    let Ok(permit) = Arc::clone(&state.blocking_semaphore).try_acquire_owned() else {
        return Err((ERR_BUSY, "server busy: too many concurrent blocking operations".to_string()));
    };
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        f()
    })
        .await
        .map_err(|err| (ERR_INTERNAL, format!("internal worker failed: {err}")))
}

enum LineReadOutcome {
    Line(String),
    TooLong,
    InvalidUtf8,
    Eof,
}

/// 有界按行读取：超过 `max_bytes` 立即停止累积并丢弃该行余部，防止单行 OOM；同时严格校验 UTF-8。
async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> std::io::Result<LineReadOutcome> {
    let mut buf: Vec<u8> = Vec::new();
    let mut overflow = false;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if overflow {
                return Ok(LineReadOutcome::TooLong);
            }
            if buf.is_empty() {
                return Ok(LineReadOutcome::Eof);
            }
            return Ok(match String::from_utf8(buf) {
                Ok(text) => LineReadOutcome::Line(text),
                Err(_) => LineReadOutcome::InvalidUtf8,
            });
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            if !overflow && buf.len().saturating_add(pos) <= max_bytes {
                buf.extend_from_slice(&available[..pos]);
            } else {
                overflow = true;
            }
            reader.consume(pos + 1);
            if overflow {
                return Ok(LineReadOutcome::TooLong);
            }
            if buf.last() == Some(&b'\r') {
                let _ = buf.pop();
            }
            return Ok(match String::from_utf8(buf) {
                Ok(text) => LineReadOutcome::Line(text),
                Err(_) => LineReadOutcome::InvalidUtf8,
            });
        }
        let len = available.len();
        if !overflow && buf.len().saturating_add(len) <= max_bytes {
            buf.extend_from_slice(available);
        } else {
            overflow = true;
        }
        reader.consume(len);
    }
}

async fn write_line_bounded<W: AsyncWrite + Unpin>(writer: &mut W, line: &str) -> bool {
    let write_fut = async {
        writer.write_all(line.as_bytes()).await?;
        writer.write_all(b"\n").await?;
        writer.flush().await
    };
    matches!(
        tokio::time::timeout(DEFAULT_ACP_WRITE_TIMEOUT, write_fut).await,
        Ok(Ok(()))
    )
}

fn spawn_acp_writer<W: AsyncWrite + Unpin + Send + 'static>(
    mut writer: W,
    mut resp_rx: mpsc::Receiver<String>,
    mut notif_rx: mpsc::Receiver<String>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut resp_open = true;
        let mut notif_open = true;
        while resp_open || notif_open {
            let next_line = if resp_open && notif_open {
                tokio::select! {
                    biased;
                    msg = resp_rx.recv() => {
                        if msg.is_none() {
                            resp_open = false;
                        }
                        msg
                    }
                    msg = notif_rx.recv() => {
                        if msg.is_none() {
                            notif_open = false;
                        }
                        msg
                    }
                }
            } else if resp_open {
                let msg = resp_rx.recv().await;
                if msg.is_none() {
                    resp_open = false;
                }
                msg
            } else {
                let msg = notif_rx.recv().await;
                if msg.is_none() {
                    notif_open = false;
                }
                msg
            };

            if let Some(line) = next_line {
                if !write_line_bounded(&mut writer, &line).await {
                    break;
                }
            }
        }
    })
}

/// 在任意异步输入/输出流上运行双向 JSON-RPC 2.0 ACP Server，直到 EOF 或 `shutdown_rx` 置位。
pub async fn serve_acp_stdio<R, W>(
    control_plane: Arc<HostControlPlane>,
    mut reader: R,
    writer: W,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<(), String>
where
    R: AsyncBufRead + Unpin + Send,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (resp_tx, resp_rx) = mpsc::channel::<String>(256);
    let (notif_tx, notif_rx) = mpsc::channel::<String>(256);
    let writer_handle = spawn_acp_writer(writer, resp_rx, notif_rx);

    let (internal_stop_tx, internal_stop_rx) = watch::channel(false);
    let weak_plane = Arc::downgrade(&control_plane);
    let shutdown_check = internal_stop_rx.clone();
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
    let state = Arc::new(AcpServerState {
        control_plane: Arc::clone(&control_plane),
        resp_tx: resp_tx.clone(),
        notif_tx,
        shutdown_rx: internal_stop_rx,
        turn_semaphore: Arc::new(Semaphore::new(DEFAULT_ACP_MAX_CONCURRENT_TURNS)),
        blocking_semaphore: Arc::new(Semaphore::new(DEFAULT_ACP_MAX_BLOCKING_OPS)),
        active_turns: Arc::new(Mutex::new(HashSet::new())),
        created_sessions: Arc::new(Mutex::new(VecDeque::new())),
        subscriptions: Arc::new(Mutex::new(HashMap::new())),
        next_sub_gen: AtomicU64::new(0),
    });

    loop {
        if *shutdown_rx.borrow() || resp_tx.is_closed() {
            break;
        }
        let outcome = tokio::select! {
            biased;
            () = resp_tx.closed() => break,
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
                continue;
            }
            res = read_bounded_line(&mut reader, MAX_RPC_LINE_BYTES) => {
                match res {
                    Ok(o) => o,
                    Err(err) => {
                        eprintln!("[pony-acp-server] read error: {err}");
                        break;
                    }
                }
            }
        };

        match outcome {
            LineReadOutcome::Eof => break,
            LineReadOutcome::TooLong => {
                let line = rpc_err(
                    &Value::Null,
                    ERR_INVALID_REQUEST,
                    format!("JSON-RPC line exceeds {MAX_RPC_LINE_BYTES} bytes"),
                );
                if !send_rpc_or_stop(&resp_tx, line, &mut shutdown_rx).await {
                    break;
                }
            }
            LineReadOutcome::InvalidUtf8 => {
                let line = rpc_err(
                    &Value::Null,
                    ERR_PARSE,
                    "invalid UTF-8 sequence in JSON-RPC line",
                );
                if !send_rpc_or_stop(&resp_tx, line, &mut shutdown_rx).await {
                    break;
                }
            }
            LineReadOutcome::Line(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if !handle_rpc_line(trimmed, &state, &mut shutdown_rx).await {
                    break;
                }
            }
        }
    }

    shutdown_acp_server(
        settlement_listener_id,
        internal_stop_tx,
        &control_plane,
        resp_tx,
        state,
        writer_handle,
    )
    .await;
    Ok(())
}

async fn shutdown_acp_server(
    settlement_listener_id: u64,
    internal_stop_tx: watch::Sender<bool>,
    control_plane: &Arc<HostControlPlane>,
    resp_tx: mpsc::Sender<String>,
    state: Arc<AcpServerState>,
    mut writer_handle: tokio::task::JoinHandle<()>,
) {
    control_plane.with_team_registry(|| {
        pony_agent_core::agent::orchestration::unregister_settlement_signal_listener(
            settlement_listener_id,
        );
    });
    let _ = internal_stop_tx.send(true);
    let subs: Vec<watch::Sender<bool>> = {
        let mut guard = state
            .subscriptions
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.drain().map(|(_, (_, tx))| tx).collect()
    };
    for tx in subs {
        let _ = tx.send(true);
    }
    let active: Vec<String> = {
        let guard = state
            .active_turns
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.iter().cloned().collect()
    };
    if !active.is_empty() {
        let cancel_plane = Arc::clone(control_plane);
        let cancel_task = tokio::task::spawn_blocking(move || {
            for sid in active {
                let _ = cancel_plane.cancel_session_tree(&sid);
            }
        });
        let _ = tokio::time::timeout(Duration::from_secs(2), cancel_task).await;

        let drain_deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while tokio::time::Instant::now() < drain_deadline {
            let remaining = state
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
    drop(resp_tx);
    drop(state);
    if tokio::time::timeout(Duration::from_secs(2), &mut writer_handle)
        .await
        .is_err()
    {
        writer_handle.abort();
    }
}

async fn send_rpc_or_stop(
    resp_tx: &mpsc::Sender<String>,
    line: String,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    tokio::select! {
        biased;
        changed = shutdown_rx.changed() => {
            !(changed.is_err() || *shutdown_rx.borrow())
        }
        res = resp_tx.send(line) => res.is_ok(),
    }
}

fn parse_rpc_request(raw: &str) -> Result<ParsedRpcRequest, (Value, i64, String)> {
    let val: Value = serde_json::from_str(raw)
        .map_err(|err| (Value::Null, ERR_PARSE, format!("parse error: {err}")))?;
    let Some(mut obj) = val.as_object().cloned() else {
        return Err((
            Value::Null,
            ERR_INVALID_REQUEST,
            "JSON-RPC request must be a JSON object".to_string(),
        ));
    };

    let id = match obj.remove("id") {
        None => None,
        Some(v @ (Value::String(_) | Value::Number(_) | Value::Null)) => Some(v),
        Some(_) => {
            return Err((
                Value::Null,
                ERR_INVALID_REQUEST,
                "`id` must be a string, number, or null".to_string(),
            ));
        }
    };
    let err_id = id.clone().unwrap_or(Value::Null);

    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err((
            err_id,
            ERR_INVALID_REQUEST,
            "jsonrpc must be \"2.0\"".to_string(),
        ));
    }

    let Some(method_name) = obj.get("method").and_then(Value::as_str).map(ToString::to_string) else {
        return Err((
            err_id,
            ERR_INVALID_REQUEST,
            "`method` must be a non-empty string".to_string(),
        ));
    };
    if method_name.is_empty() {
        return Err((
            err_id,
            ERR_INVALID_REQUEST,
            "`method` must be a non-empty string".to_string(),
        ));
    }

    let params = match obj.remove("params") {
        None | Some(Value::Null) => Value::Null,
        Some(v @ (Value::Object(_) | Value::Array(_))) => v,
        Some(_) => {
            return Err((
                err_id,
                ERR_INVALID_REQUEST,
                "`params` must be an object, array, or null".to_string(),
            ));
        }
    };

    Ok(ParsedRpcRequest {
        id,
        method: method_name,
        params,
    })
}

async fn handle_rpc_line(
    raw: &str,
    state: &Arc<AcpServerState>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    let req = match parse_rpc_request(raw) {
        Ok(parsed) => parsed,
        Err((err_id, code, msg)) => {
            let line = rpc_err(&err_id, code, msg);
            return send_rpc_or_stop(&state.resp_tx, line, shutdown_rx).await;
        }
    };

    let outcome = dispatch_method(&req.method, req.params, state).await;
    if let Some(id) = req.id {
        let line = match outcome {
            Ok(result) => rpc_ok(&id, &result),
            Err((code, msg)) => rpc_err(&id, code, msg),
        };
        return send_rpc_or_stop(&state.resp_tx, line, shutdown_rx).await;
    }
    true
}

fn handle_initialize(params: &Value) -> Result<Value, (i64, String)> {
    if let Some(pv) = params.get("protocolVersion") {
        let Some(ver) = pv.as_u64() else {
            return Err((
                ERR_INVALID_PARAMS,
                format!("`protocolVersion` must be integer {PROTOCOL_VERSION}"),
            ));
        };
        if ver != u64::from(PROTOCOL_VERSION) {
            return Err((
                ERR_INVALID_PARAMS,
                format!("unsupported `protocolVersion` {ver}; expected {PROTOCOL_VERSION}"),
            ));
        }
    }
    Ok(json!({
        "protocolVersion": PROTOCOL_VERSION,
        "agentInfo": {
            "name": "pony-agent",
            "version": env!("CARGO_PKG_VERSION"),
        },
        "agentCapabilities": {
            "sessions": true,
            "tieredUpdates": true,
            "mailbox": true,
            "approvals": true,
        }
    }))
}

async fn dispatch_method(
    method: &str,
    params: Value,
    state: &Arc<AcpServerState>,
) -> Result<Value, (i64, String)> {
    match method {
        method::INITIALIZE => handle_initialize(&params),
        method::SESSION_NEW => handle_session_new(&params, state).await,
        method::SESSION_LIST => handle_session_list(state).await,
        "session/state" => handle_session_state(&params, state).await,
        "session/subscribe" => handle_session_subscribe(&params, state),
        "session/unsubscribe" => handle_session_unsubscribe(&params, state),
        method::SESSION_PROMPT => handle_session_prompt(&params, state),
        method::SESSION_CANCEL => handle_session_cancel(&params, state).await,
        "mailbox/deliver" => handle_mailbox_deliver(params, state).await,
        "mailbox/drain" => handle_mailbox_drain(&params, state).await,
        "approval/list" => handle_approval_list(&params, state).await,
        "approval/respond" => handle_approval_respond(params, state).await,
        other => Err((ERR_METHOD_NOT_FOUND, format!("unknown method `{other}`"))),
    }
}

fn require_session_id(params: &Value) -> Result<String, (i64, String)> {
    let raw = params
        .get("sessionId")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    if !is_valid_id(raw) {
        return Err((
            ERR_INVALID_PARAMS,
            "missing or invalid `sessionId`".to_string(),
        ));
    }
    Ok(raw.to_string())
}

async fn handle_session_new(
    params: &Value,
    state: &Arc<AcpServerState>,
) -> Result<Value, (i64, String)> {
    let sid = match params.get("sessionId").and_then(Value::as_str) {
        Some(raw) if !raw.trim().is_empty() => {
            let trimmed = raw.trim().to_string();
            if !is_valid_id(&trimmed) {
                return Err((ERR_INVALID_PARAMS, "invalid `sessionId`".to_string()));
            }
            trimmed
        }
        _ => new_session_id(),
    };
    let plane = Arc::clone(&state.control_plane);
    let sid_clone = sid.clone();
    let snapshot = run_blocking(state, move || {
        plane.ensure_session_registered(&sid_clone);
        plane.get_agent_state(&sid_clone)
    })
    .await?;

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
    Ok(json!({ "sessionId": sid, "state": snapshot }))
}

async fn handle_session_list(state: &Arc<AcpServerState>) -> Result<Value, (i64, String)> {
    let plane = Arc::clone(&state.control_plane);
    let sessions = run_blocking(state, move || plane.list_sessions()).await?;
    let mut items: Vec<Value> = sessions
        .into_iter()
        .filter_map(|s| serde_json::to_value(s).ok())
        .collect();
    let existing: HashSet<String> = items
        .iter()
        .filter_map(|v| v.get("conversationId").and_then(Value::as_str))
        .map(ToString::to_string)
        .collect();
    let created: Vec<String> = state
        .created_sessions
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .cloned()
        .collect();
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
    Ok(json!({ "sessions": items }))
}

async fn handle_session_state(
    params: &Value,
    state: &Arc<AcpServerState>,
) -> Result<Value, (i64, String)> {
    let sid = require_session_id(params)?;
    let plane = Arc::clone(&state.control_plane);
    let snapshot = run_blocking(state, move || plane.get_agent_state(&sid)).await?;
    Ok(serde_json::to_value(snapshot).unwrap_or(Value::Null))
}

struct SubscriptionCleanupGuard {
    subscriptions: SubscriptionMap,
    session_id: String,
    generation: u64,
}

impl Drop for SubscriptionCleanupGuard {
    fn drop(&mut self) {
        let mut guard = self
            .subscriptions
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if guard
            .get(&self.session_id)
            .is_some_and(|(gen_id, _)| *gen_id == self.generation)
        {
            guard.remove(&self.session_id);
        }
    }
}

fn handle_session_subscribe(
    params: &Value,
    state: &Arc<AcpServerState>,
) -> Result<Value, (i64, String)> {
    let sid = require_session_id(params)?;
    let min_tier = match params.get("minTier").and_then(Value::as_str) {
        Some(raw) => parse_attention_tier(raw).ok_or_else(|| {
            (
                ERR_INVALID_PARAMS,
                format!("invalid minTier `{raw}`; expected detail|milestone|decision"),
            )
        })?,
        None => EventAttentionTier::Detail,
    };
    let last_event_id = params
        .get("lastEventId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let (cancel_tx, cancel_rx) = watch::channel(false);
    let generation = state.next_sub_gen.fetch_add(1, Ordering::Relaxed) + 1;
    let subscription = {
        let mut guard = state
            .subscriptions
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !guard.contains_key(&sid) && guard.len() >= MAX_ACP_SUBSCRIPTIONS {
            return Err((
                ERR_BUSY,
                format!("exceeded max active subscriptions ({MAX_ACP_SUBSCRIPTIONS})"),
            ));
        }
        let sub = state
            .control_plane
            .event_bus()
            .subscribe(&sid, min_tier, last_event_id);
        if let Some((_, prev)) = guard.insert(sid.clone(), (generation, cancel_tx)) {
            let _ = prev.send(true);
        }
        sub
    };

    let cleanup = SubscriptionCleanupGuard {
        subscriptions: Arc::clone(&state.subscriptions),
        session_id: sid.clone(),
        generation,
    };
    tokio::spawn(run_acp_subscription(
        subscription,
        state.notif_tx.clone(),
        sid.clone(),
        min_tier,
        cancel_rx,
        state.shutdown_rx.clone(),
        cleanup,
    ));

    Ok(json!({
        "sessionId": sid,
        "subscribed": true,
        "minTier": min_tier,
    }))
}

fn handle_session_unsubscribe(
    params: &Value,
    state: &Arc<AcpServerState>,
) -> Result<Value, (i64, String)> {
    let sid = require_session_id(params)?;
    let removed = {
        let mut guard = state
            .subscriptions
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.remove(&sid)
    };
    if let Some((_, tx)) = removed {
        let _ = tx.send(true);
    }
    Ok(json!({ "sessionId": sid, "unsubscribed": true }))
}

fn extract_prompt_text(params: &Value) -> Result<String, (i64, String)> {
    if let Some(s) = params.get("prompt").and_then(Value::as_str) {
        if !s.trim().is_empty() {
            return Ok(s.to_string());
        }
    }
    if let Some(arr) = params.get("prompt").and_then(Value::as_array) {
        let parts: Vec<&str> = arr
            .iter()
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .collect();
        let joined = parts.join("\n");
        if !joined.trim().is_empty() {
            return Ok(joined);
        }
    }
    if let Some(s) = params.get("message").and_then(Value::as_str) {
        if !s.trim().is_empty() {
            return Ok(s.to_string());
        }
    }
    Err((
        ERR_INVALID_PARAMS,
        "prompt/message cannot be empty".to_string(),
    ))
}

struct NoopTurnEventSink;

impl TurnEventSink for NoopTurnEventSink {
    fn emit(&self, _name: &str, _payload: TurnStreamEvent) {}
}

struct AcpActiveTurnGuard {
    active_turns: Arc<Mutex<HashSet<String>>>,
    session_id: String,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

impl Drop for AcpActiveTurnGuard {
    fn drop(&mut self) {
        let mut guard = self
            .active_turns
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.remove(&self.session_id);
    }
}

fn handle_session_prompt(
    params: &Value,
    state: &Arc<AcpServerState>,
) -> Result<Value, (i64, String)> {
    if *state.shutdown_rx.borrow() {
        return Err((ERR_BUSY, "server is shutting down".to_string()));
    }
    let sid = require_session_id(params)?;
    let message = extract_prompt_text(params)?;
    let turn_id = match params.get("turnId").and_then(Value::as_str) {
        Some(raw) if !raw.trim().is_empty() => {
            let trimmed = raw.trim().to_string();
            if !is_valid_id(&trimmed) {
                return Err((ERR_INVALID_PARAMS, "invalid `turnId`".to_string()));
            }
            trimmed
        }
        _ => format!("turn-{}", uuid::Uuid::now_v7()),
    };

    {
        let active = state
            .active_turns
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if active.contains(&sid) {
            return Err((ERR_BUSY, format!("session `{sid}` already has an active turn")));
        }
    }
    let Ok(permit) = Arc::clone(&state.turn_semaphore).try_acquire_owned() else {
        return Err((
            ERR_BUSY,
            "server reached maximum concurrent ACP turns".to_string(),
        ));
    };
    {
        let mut active = state
            .active_turns
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !active.insert(sid.clone()) {
            return Err((ERR_BUSY, format!("session `{sid}` already has an active turn")));
        }
    }

    let guard = AcpActiveTurnGuard {
        active_turns: Arc::clone(&state.active_turns),
        session_id: sid.clone(),
        _permit: permit,
    };
    let cmd = StartTurnStreamCommand {
        turn_id: turn_id.clone(),
        input: TurnInput {
            message,
            display_message: None,
            provider_id: params
                .get("providerId")
                .and_then(Value::as_str)
                .map(ToString::to_string),
            model_id: params
                .get("modelId")
                .and_then(Value::as_str)
                .map(ToString::to_string),
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some(sid.clone()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            harness_mode: None,
        },
    };
    let plane = Arc::clone(&state.control_plane);
    let sid_worker = sid.clone();
    let tid_worker = turn_id.clone();
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            plane.start_turn_stream(&NoopTurnEventSink, cmd);
        }));
        if run.is_err() {
            let evt_id = plane
                .event_bus()
                .next_event_id(&format!("panic:{tid_worker}"));
            plane.event_bus().publish_control_event(
                &sid_worker,
                "turn:failed",
                &evt_id,
                EventAttentionTier::Decision,
                &json!({
                    "sessionId": sid_worker,
                    "turnId": tid_worker,
                    "error": "turn worker panicked",
                    "attentionTier": EventAttentionTier::Decision,
                }),
            );
        }
    });

    Ok(json!({ "sessionId": sid, "turnId": turn_id, "accepted": true }))
}

async fn handle_session_cancel(
    params: &Value,
    state: &Arc<AcpServerState>,
) -> Result<Value, (i64, String)> {
    let sid = require_session_id(params)?;
    let plane = Arc::clone(&state.control_plane);
    let sid_clone = sid.clone();
    let (cancelled_nodes, snapshot) = run_blocking(state, move || {
        let cancelled_nodes = plane.cancel_session_tree(&sid_clone);
        let snapshot = plane.get_agent_state(&sid_clone);
        let evt_id = plane
            .event_bus()
            .next_event_id(&format!("cancel:{sid_clone}"));
        plane.event_bus().publish_control_event(
            &sid_clone,
            "session:cancelled",
            &evt_id,
            EventAttentionTier::Decision,
            &json!({
                "sessionId": sid_clone,
                "cancelledNodes": cancelled_nodes,
                "attentionTier": EventAttentionTier::Decision,
            }),
        );
        (cancelled_nodes, snapshot)
    })
    .await?;
    Ok(json!({
        "sessionId": sid,
        "cancelledNodes": cancelled_nodes,
        "state": snapshot,
    }))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AcpMailboxDeliverParams {
    session_id: String,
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
    params: Value,
    state: &Arc<AcpServerState>,
) -> Result<Value, (i64, String)> {
    let parsed: AcpMailboxDeliverParams = serde_json::from_value(params)
        .map_err(|err| (ERR_INVALID_PARAMS, format!("invalid mailbox params: {err}")))?;
    let sid = parsed.session_id.trim().to_string();
    if !is_valid_id(&sid) {
        return Err((ERR_INVALID_PARAMS, "invalid `sessionId`".to_string()));
    }
    if parsed.content.trim().is_empty() {
        return Err((
            ERR_INVALID_PARAMS,
            "mailbox content cannot be empty".to_string(),
        ));
    }
    let req = MailboxDeliverRequest {
        target: sid.clone(),
        content: parsed.content,
        sender: parsed.sender,
        delivery_id: parsed.delivery_id,
        mode: parsed.mode,
        steer: parsed.steer,
    };
    let plane = Arc::clone(&state.control_plane);
    let sid_worker = sid.clone();
    let outcome = run_blocking(state, move || {
        let res = plane.mailbox().deliver(req, now_unix_ms());
        if let Ok(ref out) = res {
            if !out.deduplicated {
                let tier = match out.mode {
                    MailboxDeliveryMode::WakeExecute => EventAttentionTier::Milestone,
                    MailboxDeliveryMode::SilentInject => EventAttentionTier::Detail,
                };
                plane.event_bus().publish_control_event(
                    &sid_worker,
                    "mailbox:delivered",
                    &out.message_id,
                    tier,
                    &json!({
                        "sessionId": sid_worker,
                        "messageId": out.message_id,
                        "mode": out.mode,
                        "shouldWake": out.should_wake,
                        "pendingInboxLen": out.pending_inbox_len,
                        "attentionTier": tier,
                    }),
                );
            }
        }
        res
    })
    .await?;

    match outcome {
        Ok(out) => Ok(serde_json::to_value(out).unwrap_or(Value::Null)),
        Err(err) if err.contains("mailbox_full") => Err((ERR_BUSY, err)),
        Err(err) => Err((ERR_CONFLICT, err)),
    }
}

async fn handle_mailbox_drain(
    params: &Value,
    state: &Arc<AcpServerState>,
) -> Result<Value, (i64, String)> {
    let sid = require_session_id(params)?;
    let should_drain = match params.get("drain") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return Err((ERR_INVALID_PARAMS, "`drain` must be a boolean".to_string()));
        }
    };
    let plane = Arc::clone(&state.control_plane);
    let sid_worker = sid.clone();
    if should_drain {
        let messages = run_blocking(state, move || plane.mailbox().drain(&sid_worker)).await?;
        Ok(json!({ "sessionId": sid, "drained": true, "messages": messages }))
    } else {
        let pending = run_blocking(state, move || plane.mailbox().pending_len(&sid_worker)).await?;
        Ok(json!({ "sessionId": sid, "drained": false, "pendingCount": pending }))
    }
}

async fn handle_approval_list(
    params: &Value,
    state: &Arc<AcpServerState>,
) -> Result<Value, (i64, String)> {
    let sid = require_session_id(params)?;
    let plane = Arc::clone(&state.control_plane);
    let sid_worker = sid.clone();
    let (approvals, asks) = run_blocking(state, move || {
        let approvals = plane.list_pending_approvals(&sid_worker);
        let asks = plane.list_pending_asks(Some(&sid_worker));
        (approvals, asks)
    })
    .await?;
    Ok(json!({
        "sessionId": sid,
        "pendingApprovals": approvals,
        "pendingAsks": asks,
    }))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AcpApprovalRespondParams {
    session_id: String,
    request_id: String,
    decision: String,
    #[serde(default = "default_version")]
    expected_version: u64,
    #[serde(default)]
    answer: Option<Value>,
}

const fn default_version() -> u64 {
    1
}

async fn handle_approval_respond(
    params: Value,
    state: &Arc<AcpServerState>,
) -> Result<Value, (i64, String)> {
    let parsed: AcpApprovalRespondParams = serde_json::from_value(params)
        .map_err(|err| (ERR_INVALID_PARAMS, format!("invalid approval params: {err}")))?;
    let sid = parsed.session_id.trim().to_string();
    if !is_valid_id(&sid) {
        return Err((ERR_INVALID_PARAMS, "invalid `sessionId`".to_string()));
    }
    let req_id = parsed.request_id.trim().to_string();
    if !is_valid_id(&req_id) {
        return Err((ERR_INVALID_PARAMS, "invalid `requestId`".to_string()));
    }
    let decision = parsed.decision.trim().to_ascii_lowercase();
    if !matches!(decision.as_str(), "approve" | "reject" | "answer") {
        return Err((
            ERR_INVALID_PARAMS,
            format!("unsupported decision `{decision}`; expected approve|reject|answer"),
        ));
    }

    let plane = Arc::clone(&state.control_plane);
    let sid_worker = sid.clone();
    let req_id_worker = req_id.clone();
    let decision_worker = decision.clone();
    let ver = parsed.expected_version;
    let ans = parsed.answer.unwrap_or(Value::Null);
    let outcome = run_blocking(state, move || match decision_worker.as_str() {
        "approve" => plane.approve_control_request_in_session(&sid_worker, &req_id_worker, ver),
        "reject" => plane.cancel_approval_request_in_session(&sid_worker, &req_id_worker, ver),
        _ => plane.answer_ask_in_session(&sid_worker, &req_id_worker, ver, ans),
    })
    .await?;

    match outcome {
        Ok(payload) => {
            let evt_id = state
                .control_plane
                .event_bus()
                .next_event_id(&format!("approval:{req_id}"));
            state.control_plane.event_bus().publish_control_event(
                &sid,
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
            Ok(json!({
                "sessionId": sid,
                "requestId": req_id,
                "decision": decision,
                "result": payload,
            }))
        }
        Err(err) if err.contains("approval_session_mismatch") => Err((ERR_FORBIDDEN, err)),
        Err(err) => Err((ERR_CONFLICT, err)),
    }
}

fn envelope_to_update_notification(env: &SseEventEnvelope) -> Option<String> {
    let data_line = env
        .frame
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .collect::<Vec<_>>()
        .join("\n");
    let data_val: Value = serde_json::from_str(&data_line).unwrap_or(Value::String(data_line));
    rpc_notification(
        method::SESSION_UPDATE,
        &json!({
            "sessionId": env.session_id,
            "eventName": env.event_name,
            "eventId": env.event_id,
            "attentionTier": env.attention_tier,
            "data": data_val,
        }),
    )
}

fn record_seen_id(
    event_id: &str,
    seen_ids: &mut HashSet<String>,
    seen_order: &mut VecDeque<String>,
) {
    if seen_ids.contains(event_id) {
        return;
    }
    if seen_order.len() >= SEEN_EVENT_ID_CAP {
        if let Some(old) = seen_order.pop_front() {
            seen_ids.remove(&old);
        }
    }
    let owned = event_id.to_string();
    seen_ids.insert(owned.clone());
    seen_order.push_back(owned);
}

fn try_enqueue_notification(
    notif_tx: &mpsc::Sender<String>,
    target_session: &str,
    msg: Option<String>,
    dropped_backpressure: &mut u64,
) -> bool {
    let Some(msg) = msg else {
        return true;
    };
    if *dropped_backpressure > 0 {
        let skipped = *dropped_backpressure;
        if let Some(lag_note) = rpc_notification(
            method::SESSION_UPDATE,
            &json!({
                "sessionId": target_session,
                "eventName": "stream:lagged",
                "attentionTier": EventAttentionTier::Milestone,
                "data": { "skipped": skipped, "reason": "stdout_backpressure" },
            }),
        ) {
            match notif_tx.try_send(lag_note) {
                Ok(()) => *dropped_backpressure = 0,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    *dropped_backpressure = dropped_backpressure.saturating_add(1);
                    return true;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => return false,
            }
        }
    }

    match notif_tx.try_send(msg) {
        Ok(()) => true,
        Err(mpsc::error::TrySendError::Full(_)) => {
            *dropped_backpressure = dropped_backpressure.saturating_add(1);
            true
        }
        Err(mpsc::error::TrySendError::Closed(_)) => false,
    }
}

async fn run_acp_subscription(
    mut subscription: SseSubscription,
    notif_tx: mpsc::Sender<String>,
    target_session: String,
    min_tier: EventAttentionTier,
    mut cancel_rx: watch::Receiver<bool>,
    mut shutdown_rx: watch::Receiver<bool>,
    _cleanup: SubscriptionCleanupGuard,
) {
    if *cancel_rx.borrow() || *shutdown_rx.borrow() || notif_tx.is_closed() {
        return;
    }
    let mut dropped_backpressure: u64 = 0;

    if subscription.replay_gap {
        let gap = rpc_notification(
            method::SESSION_UPDATE,
            &json!({
                "sessionId": target_session,
                "eventName": "stream:gap",
                "attentionTier": EventAttentionTier::Milestone,
                "data": { "reason": "last_event_id_evicted" },
            }),
        );
        if !try_enqueue_notification(&notif_tx, &target_session, gap, &mut dropped_backpressure) {
            return;
        }
    }

    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut seen_order: VecDeque<String> = VecDeque::new();
    for env in subscription.replay {
        record_seen_id(&env.event_id, &mut seen_ids, &mut seen_order);
        let note = envelope_to_update_notification(&env);
        if !try_enqueue_notification(&notif_tx, &target_session, note, &mut dropped_backpressure) {
            return;
        }
    }

    loop {
        let recv = tokio::select! {
            biased;
            () = notif_tx.closed() => break,
            changed = cancel_rx.changed() => {
                if changed.is_err() || *cancel_rx.borrow() {
                    break;
                }
                continue;
            }
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
                continue;
            }
            recv = subscription.rx.recv() => recv,
        };
        match format_acp_recv(
            recv,
            &target_session,
            min_tier,
            &mut seen_ids,
            &mut seen_order,
        ) {
            AcpRecvAction::Send(msg) => {
                if !try_enqueue_notification(
                    &notif_tx,
                    &target_session,
                    msg,
                    &mut dropped_backpressure,
                ) {
                    break;
                }
            }
            AcpRecvAction::Skip => {}
            AcpRecvAction::Close => break,
        }
    }
}

enum AcpRecvAction {
    Send(Option<String>),
    Skip,
    Close,
}

fn format_acp_recv(
    recv: Result<SseEventEnvelope, broadcast::error::RecvError>,
    target_session: &str,
    min_tier: EventAttentionTier,
    seen_ids: &mut HashSet<String>,
    seen_order: &mut VecDeque<String>,
) -> AcpRecvAction {
    match recv {
        Ok(env) => {
            if env.session_id != target_session
                || !tier_meets_min(env.attention_tier, min_tier)
                || seen_ids.contains(&env.event_id)
            {
                return AcpRecvAction::Skip;
            }
            record_seen_id(&env.event_id, seen_ids, seen_order);
            AcpRecvAction::Send(envelope_to_update_notification(&env))
        }
        Err(broadcast::error::RecvError::Lagged(skipped)) => {
            let note = rpc_notification(
                method::SESSION_UPDATE,
                &json!({
                    "sessionId": target_session,
                    "eventName": "stream:lagged",
                    "attentionTier": EventAttentionTier::Milestone,
                    "data": { "skipped": skipped },
                }),
            );
            AcpRecvAction::Send(note)
        }
        Err(broadcast::error::RecvError::Closed) => AcpRecvAction::Close,
    }
}

/// 若首参数为 `acp-server`，接管执行双向 stdio JSON-RPC 2.0 ACP Server 并返回退出码。
///
/// `argv` 为含 `argv[0]` 的完整注入参数（契约 C3：不直读进程 argv）。
#[must_use]
pub fn run_acp_server_subcommand_if_requested(argv: &[String], program_name: &str) -> Option<i32> {
    if argv.get(1).map(String::as_str) != Some("acp-server") {
        return None;
    }
    Some(run_acp_server_cli(&argv[2..], program_name))
}

/// 按 `--data-dir` 以稀疏懒装载打开 SQLite 会话库（仅装载轻量索引 + 同库 `pending_asks` 持久化存储，避免大库全量 OOM）。
#[must_use]
pub fn resolve_session_store(data_dir: Option<&std::path::Path>) -> SessionStore {
    match data_dir {
        Some(dir) => SessionStore::open_lazy_at(&dir.join("acp-sessions.db")),
        None => SessionStore::open_lazy(),
    }
}

fn parse_acp_cli_flag_value<'a>(
    args: &'a [String],
    index: &mut usize,
    flag: &str,
    inline: Option<&'a str>,
) -> Result<&'a str, String> {
    let raw = if let Some(val) = inline {
        *index += 1;
        val
    } else {
        let Some(val) = args.get(*index + 1) else {
            return Err(format!("missing value for {flag}"));
        };
        *index += 2;
        val.as_str()
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return Err(format!("invalid or empty value for {flag}: `{raw}`"));
    }
    Ok(trimmed)
}

fn run_acp_server_cli(args: &[String], program_name: &str) -> i32 {
    pony_agent_core::agent::otel::log::set_stderr_output(true);
    pony_agent_core::agent::otel::set_client_surface("acp");
    let mut workspace: Option<PathBuf> = None;
    let mut data_dir: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if matches!(arg, "-h" | "--help") {
            eprintln!(
                "Usage: {prog} acp-server [--workspace <dir>] [--data-dir <dir>]",
                prog = crate::program_name::program_label(program_name)
            );
            return 0;
        }
        if arg == "--workspace" || arg.starts_with("--workspace=") {
            let inline = arg.strip_prefix("--workspace=");
            match parse_acp_cli_flag_value(args, &mut i, "--workspace", inline) {
                Ok(val) => workspace = Some(PathBuf::from(val)),
                Err(err) => {
                    eprintln!("[pony-acp-server] {err}");
                    return 2;
                }
            }
            continue;
        }
        if arg == "--data-dir" || arg.starts_with("--data-dir=") {
            let inline = arg.strip_prefix("--data-dir=");
            match parse_acp_cli_flag_value(args, &mut i, "--data-dir", inline) {
                Ok(val) => data_dir = Some(PathBuf::from(val)),
                Err(err) => {
                    eprintln!("[pony-acp-server] {err}");
                    return 2;
                }
            }
            continue;
        }
        eprintln!("[pony-acp-server] unknown flag `{arg}`");
        return 2;
    }

    let _observability = crate::entry::install_host_observability("acp", crate::entry::HostLogTarget::StderrOnly);

    let store = resolve_session_store(data_dir.as_deref());
    let mut builder = match AgentRuntimeBuilder::new()
        .session_store(store)
        .recipe(pony_agent_core::agent::recipes::Recipe::interactive_full())
    {
        Ok(b) => b,
        Err(err) => {
            eprintln!("[pony-acp-server] failed to assemble interactive_full recipe: {err}");
            return 1;
        }
    };
    if let Some(ws) = workspace {
        builder = builder.workspace_root(ws);
    }
    let plane = Arc::new(
        HostControlPlaneBuilder::new()
            .runtime(builder.build())
            .build(),
    );

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("[pony-acp-server] failed to initialize tokio runtime: {err}");
            return 1;
        }
    };

    let code = rt.block_on(async move {
        let (stop_tx, stop_rx) = watch::channel(false);
        tokio::spawn(async move {
            wait_for_acp_shutdown_signal().await;
            let _ = stop_tx.send(true);
        });
        let reader = tokio::io::BufReader::new(tokio::io::stdin());
        let writer = tokio::io::stdout();
        match serve_acp_stdio(plane, reader, writer, stop_rx).await {
            Ok(()) => 0,
            Err(err) => {
                eprintln!("[pony-acp-server] fatal: {err}");
                1
            }
        }
    });
    // 防止阻塞中的 tokio::io::stdin() 线程拖住 Runtime::drop 无限挂起。
    rt.shutdown_timeout(Duration::from_millis(250));
    code
}

async fn wait_for_acp_shutdown_signal() {
    #[cfg(unix)]
    {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sigterm) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = sigterm.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
