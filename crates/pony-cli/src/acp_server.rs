//! P2-B：双向 ACP Server 入口（`ponycli acp-server`，JSON-RPC 2.0 over stdio）。
//!
//! 面向外部 IDE / 多语言宿主提供标准双向 JSON-RPC 2.0 协议入口，复刻并打通与 HTTP/SSE 同源的
//! `HostControlPlane` 实例级原语：
//! - `initialize`：协议版本与能力协商
//! - `session/new` / `session/list` / `session/state`：会话创建、枚举与权威 7 态快照
//! - `session/subscribe` / `session/unsubscribe`：订阅按 `EventAttentionTier` 分级过滤的实时 `session/update` 推送
//! - `session/prompt`：有界并发（信号量 + 按会话互斥 + panic 隔离）触发真实回合流
//! - `session/cancel`：支持 Request 与 Notification 双形态，触发结构化级联取消树
//! - `mailbox/deliver` / `mailbox/drain`：幂等双投递信箱（`wake_execute` / `silent_inject`）
//! - `approval/respond`：会话作用域严格校验的审批/作答回传（阻断跨会话越权）
//!
//! 并发与安全不变量：
//! 1. stdout 仅由唯一串行 writer 任务写入，杜绝并发响应与通知帧交错；诊断日志强制改道 stderr；
//! 2. 读入单行上限 1 MiB（有界分块读），超限返回 `-32600` 而非 OOM；
//! 3. 所有阻塞 `HostControlPlane` 调用通过 `spawn_blocking` 卸载，不阻塞 RPC 读写循环；
//! 4. EOF / 停机时取消全部活跃会话与订阅任务，避免残留后台线程。

use pony_agent_core::agent::control_plane::{HostControlPlane, HostControlPlaneBuilder, StartTurnStreamCommand};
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
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{broadcast, mpsc, watch, Semaphore};

/// 单条 JSON-RPC 2.0 输入行硬上限（1 MiB）。
pub const MAX_RPC_LINE_BYTES: usize = 1_048_576;
/// 默认并发 ACP 回合上限。
pub const DEFAULT_ACP_MAX_CONCURRENT_TURNS: usize = 16;

const ERR_PARSE: i64 = -32700;
const ERR_INVALID_REQUEST: i64 = -32600;
const ERR_METHOD_NOT_FOUND: i64 = -32601;
const ERR_INVALID_PARAMS: i64 = -32602;
const ERR_INTERNAL: i64 = -32603;
const ERR_BUSY: i64 = -32001;
const ERR_FORBIDDEN: i64 = -32003;
const ERR_CONFLICT: i64 = -32009;

struct AcpServerState {
    control_plane: Arc<HostControlPlane>,
    out_tx: mpsc::Sender<String>,
    shutdown_rx: watch::Receiver<bool>,
    turn_semaphore: Arc<Semaphore>,
    active_turns: Arc<Mutex<HashSet<String>>>,
    created_sessions: Arc<Mutex<Vec<String>>>,
    subscriptions: Mutex<HashMap<String, watch::Sender<bool>>>,
}

#[derive(Debug, Deserialize)]
struct RpcIncoming {
    #[serde(default)]
    jsonrpc: Option<String>,
    #[serde(default)]
    id: Option<Value>,
    method: String,
    #[serde(default)]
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
    .unwrap_or_else(|_| r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32603,"message":"encode error"}}"#.to_string())
}

fn rpc_notification(method: &str, params: &Value) -> String {
    serde_json::to_string(&json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": params,
    }))
    .unwrap_or_default()
}

fn is_valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.chars().any(|c| c.is_control() || c == '/' || c == '\\')
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

async fn run_blocking<F, R>(f: F) -> Result<R, (i64, String)>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|err| (ERR_INTERNAL, format!("internal worker failed: {err}")))
}

enum LineReadOutcome {
    Line(String),
    TooLong,
    Eof,
}

/// 有界按行读取：超过 `max_bytes` 立即停止累积并丢弃该行余部，防止单行 OOM。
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
            let text = String::from_utf8_lossy(&buf).into_owned();
            return Ok(LineReadOutcome::Line(text));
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
            let text = String::from_utf8_lossy(&buf).into_owned();
            return Ok(LineReadOutcome::Line(text));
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

/// 在任意异步输入/输出流上运行双向 JSON-RPC 2.0 ACP Server，直到 EOF 或 `shutdown_rx` 置位。
pub async fn serve_acp_stdio<R, W>(
    control_plane: Arc<HostControlPlane>,
    mut reader: R,
    mut writer: W,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<(), String>
where
    R: AsyncBufRead + Unpin + Send,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (out_tx, mut out_rx) = mpsc::channel::<String>(256);
    let writer_handle = tokio::spawn(async move {
        while let Some(line) = out_rx.recv().await {
            if writer.write_all(line.as_bytes()).await.is_err()
                || writer.write_all(b"\n").await.is_err()
                || writer.flush().await.is_err()
            {
                break;
            }
        }
    });

    let (internal_stop_tx, internal_stop_rx) = watch::channel(false);
    let state = Arc::new(AcpServerState {
        control_plane: Arc::clone(&control_plane),
        out_tx: out_tx.clone(),
        shutdown_rx: internal_stop_rx,
        turn_semaphore: Arc::new(Semaphore::new(DEFAULT_ACP_MAX_CONCURRENT_TURNS)),
        active_turns: Arc::new(Mutex::new(HashSet::new())),
        created_sessions: Arc::new(Mutex::new(Vec::new())),
        subscriptions: Mutex::new(HashMap::new()),
    });

    loop {
        let outcome = tokio::select! {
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
                let _ = out_tx
                    .send(rpc_err(
                        &Value::Null,
                        ERR_INVALID_REQUEST,
                        format!("JSON-RPC line exceeds {MAX_RPC_LINE_BYTES} bytes"),
                    ))
                    .await;
            }
            LineReadOutcome::Line(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    continue;
                }
                handle_rpc_line(trimmed, &state).await;
            }
        }
    }

    // 优雅收口：取消全部订阅、取消在途会话、关闭 writer 通道并等待刷盘结束。
    let _ = internal_stop_tx.send(true);
    let subs: Vec<watch::Sender<bool>> = {
        let mut guard = state
            .subscriptions
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.drain().map(|(_, tx)| tx).collect()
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
    for sid in active {
        let _ = control_plane.cancel_session_tree(&sid);
    }
    drop(out_tx);
    drop(state);
    let _ = writer_handle.await;
    Ok(())
}

async fn handle_rpc_line(raw: &str, state: &Arc<AcpServerState>) {
    let req: RpcIncoming = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(err) => {
            let _ = state
                .out_tx
                .send(rpc_err(&Value::Null, ERR_PARSE, format!("parse error: {err}")))
                .await;
            return;
        }
    };
    if req.jsonrpc.as_deref() != Some("2.0") {
        if let Some(id) = req.id {
            let _ = state
                .out_tx
                .send(rpc_err(&id, ERR_INVALID_REQUEST, "jsonrpc must be \"2.0\""))
                .await;
        }
        return;
    }

    let outcome = dispatch_method(&req.method, req.params, state).await;
    if let Some(id) = req.id {
        let line = match outcome {
            Ok(result) => rpc_ok(&id, &result),
            Err((code, msg)) => rpc_err(&id, code, msg),
        };
        let _ = state.out_tx.send(line).await;
    }
}

async fn dispatch_method(
    method: &str,
    params: Value,
    state: &Arc<AcpServerState>,
) -> Result<Value, (i64, String)> {
    match method {
        method::INITIALIZE => Ok(json!({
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
        })),
        method::SESSION_NEW => handle_session_new(&params, state).await,
        method::SESSION_LIST => handle_session_list(state).await,
        "session/state" => handle_session_state(&params, state).await,
        "session/subscribe" => handle_session_subscribe(&params, state),
        "session/unsubscribe" => handle_session_unsubscribe(&params, state),
        method::SESSION_PROMPT => handle_session_prompt(&params, state),
        method::SESSION_CANCEL => handle_session_cancel(&params, state).await,
        "mailbox/deliver" => handle_mailbox_deliver(params, state),
        "mailbox/drain" => handle_mailbox_drain(&params, state),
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
        return Err((ERR_INVALID_PARAMS, "missing or invalid `sessionId`".to_string()));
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
    let snapshot = run_blocking(move || {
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
            let _ = created.remove(0);
        }
        created.push(sid.clone());
    }
    Ok(json!({ "sessionId": sid, "state": snapshot }))
}

async fn handle_session_list(state: &Arc<AcpServerState>) -> Result<Value, (i64, String)> {
    let plane = Arc::clone(&state.control_plane);
    let sessions = run_blocking(move || plane.list_sessions()).await?;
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
    Ok(json!({ "sessions": items }))
}

async fn handle_session_state(
    params: &Value,
    state: &Arc<AcpServerState>,
) -> Result<Value, (i64, String)> {
    let sid = require_session_id(params)?;
    let plane = Arc::clone(&state.control_plane);
    let snapshot = run_blocking(move || plane.get_agent_state(&sid)).await?;
    Ok(serde_json::to_value(snapshot).unwrap_or(Value::Null))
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

    let subscription = state
        .control_plane
        .event_bus()
        .subscribe(&sid, min_tier, last_event_id);
    let (cancel_tx, cancel_rx) = watch::channel(false);
    {
        let mut guard = state
            .subscriptions
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(prev) = guard.insert(sid.clone(), cancel_tx) {
            let _ = prev.send(true);
        }
    }

    tokio::spawn(run_acp_subscription(
        subscription,
        state.out_tx.clone(),
        sid.clone(),
        min_tier,
        cancel_rx,
        state.shutdown_rx.clone(),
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
    if let Some(tx) = removed {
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
    Err((ERR_INVALID_PARAMS, "prompt/message cannot be empty".to_string()))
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

    let Ok(permit) = Arc::clone(&state.turn_semaphore).try_acquire_owned() else {
        return Err((ERR_BUSY, "server reached maximum concurrent ACP turns".to_string()));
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
            plan_execution_approval: None,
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
            let evt_id = plane.event_bus().next_event_id(&format!("panic:{tid_worker}"));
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
    let (cancelled_nodes, snapshot) = run_blocking(move || {
        let cancelled_nodes = plane.cancel_session_tree(&sid_clone);
        let snapshot = plane.get_agent_state(&sid_clone);
        let evt_id = plane.event_bus().next_event_id(&format!("cancel:{sid_clone}"));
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

fn handle_mailbox_deliver(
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
        return Err((ERR_INVALID_PARAMS, "mailbox content cannot be empty".to_string()));
    }
    let req = MailboxDeliverRequest {
        target: sid.clone(),
        content: parsed.content,
        sender: parsed.sender,
        delivery_id: parsed.delivery_id,
        mode: parsed.mode,
        steer: parsed.steer,
    };
    let outcome = state
        .control_plane
        .mailbox()
        .deliver(req, now_unix_ms())
        .map_err(|err| (ERR_CONFLICT, err))?;
    if !outcome.deduplicated {
        let tier = match outcome.mode {
            MailboxDeliveryMode::WakeExecute => EventAttentionTier::Milestone,
            MailboxDeliveryMode::SilentInject => EventAttentionTier::Detail,
        };
        state.control_plane.event_bus().publish_control_event(
            &sid,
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
    Ok(serde_json::to_value(outcome).unwrap_or(Value::Null))
}

fn handle_mailbox_drain(
    params: &Value,
    state: &Arc<AcpServerState>,
) -> Result<Value, (i64, String)> {
    let sid = require_session_id(params)?;
    let messages = state.control_plane.mailbox().drain(&sid);
    Ok(json!({ "sessionId": sid, "messages": messages }))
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
    let decision = parsed.decision.trim().to_ascii_lowercase();
    if !matches!(decision.as_str(), "approve" | "reject" | "answer") {
        return Err((
            ERR_INVALID_PARAMS,
            format!("unsupported decision `{decision}`; expected approve|reject|answer"),
        ));
    }

    let plane = Arc::clone(&state.control_plane);
    let sid_worker = sid.clone();
    let req_id = parsed.request_id.clone();
    let decision_worker = decision.clone();
    let ver = parsed.expected_version;
    let ans = parsed.answer.unwrap_or(Value::Null);
    let outcome = run_blocking(move || match decision_worker.as_str() {
        "approve" => plane.approve_control_request_in_session(&sid_worker, &req_id, ver),
        "reject" => plane.cancel_approval_request_in_session(&sid_worker, &req_id, ver),
        _ => plane.answer_ask_in_session(&sid_worker, &req_id, ver, ans),
    })
    .await?;

    match outcome {
        Ok(payload) => {
            let evt_id = state
                .control_plane
                .event_bus()
                .next_event_id(&format!("approval:{}", parsed.request_id));
            state.control_plane.event_bus().publish_control_event(
                &sid,
                "approval:resolved",
                &evt_id,
                EventAttentionTier::Decision,
                &json!({
                    "sessionId": sid,
                    "requestId": parsed.request_id,
                    "decision": decision,
                    "attentionTier": EventAttentionTier::Decision,
                }),
            );
            Ok(json!({
                "sessionId": sid,
                "requestId": parsed.request_id,
                "decision": decision,
                "result": payload,
            }))
        }
        Err(err) if err.contains("approval_session_mismatch") => Err((ERR_FORBIDDEN, err)),
        Err(err) => Err((ERR_CONFLICT, err)),
    }
}

fn envelope_to_update_notification(env: &SseEventEnvelope) -> String {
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

async fn run_acp_subscription(
    mut subscription: SseSubscription,
    out_tx: mpsc::Sender<String>,
    target_session: String,
    min_tier: EventAttentionTier,
    mut cancel_rx: watch::Receiver<bool>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    if *cancel_rx.borrow() || *shutdown_rx.borrow() {
        return;
    }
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
        if out_tx.send(gap).await.is_err() {
            return;
        }
    }

    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut seen_order: VecDeque<String> = VecDeque::new();
    for env in subscription.replay {
        seen_ids.insert(env.event_id.clone());
        seen_order.push_back(env.event_id.clone());
        if out_tx.send(envelope_to_update_notification(&env)).await.is_err() {
            return;
        }
    }

    loop {
        tokio::select! {
            () = out_tx.closed() => break,
            changed = cancel_rx.changed() => {
                if changed.is_err() || *cancel_rx.borrow() {
                    break;
                }
            }
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            recv = subscription.rx.recv() => {
                if !forward_acp_recv(recv, &out_tx, &target_session, min_tier, &mut seen_ids, &mut seen_order).await {
                    break;
                }
            }
        }
    }
}

async fn forward_acp_recv(
    recv: Result<SseEventEnvelope, broadcast::error::RecvError>,
    out_tx: &mpsc::Sender<String>,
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
            seen_order.push_back(env.event_id.clone());
            out_tx
                .send(envelope_to_update_notification(&env))
                .await
                .is_ok()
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
            out_tx.send(note).await.is_ok()
        }
        Err(broadcast::error::RecvError::Closed) => false,
    }
}

/// 若首参数为 `acp-server`，接管执行双向 stdio JSON-RPC 2.0 ACP Server 并返回退出码。
#[must_use]
pub fn run_acp_server_subcommand_if_requested() -> Option<i32> {
    let argv: Vec<String> = std::env::args().collect();
    if argv.get(1).map(String::as_str) != Some("acp-server") {
        return None;
    }
    Some(run_acp_server_cli(&argv[2..]))
}

fn run_acp_server_cli(args: &[String]) -> i32 {
    pony_agent_core::agent::otel::log::set_stderr_output(true);
    let mut workspace: Option<PathBuf> = None;
    let mut data_dir: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                eprintln!("Usage: ponycli acp-server [--workspace <dir>] [--data-dir <dir>]");
                return 0;
            }
            "--workspace" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("[pony-acp-server] missing value for --workspace");
                    return 2;
                };
                workspace = Some(PathBuf::from(val));
                i += 2;
            }
            "--data-dir" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("[pony-acp-server] missing value for --data-dir");
                    return 2;
                };
                data_dir = Some(PathBuf::from(val));
                i += 2;
            }
            other => {
                eprintln!("[pony-acp-server] unknown flag `{other}`");
                return 2;
            }
        }
    }

    let store = match data_dir.as_ref() {
        Some(dir) => SessionStore::open_sqlite_at(&dir.join("acp-sessions.db")),
        None => SessionStore::new(),
    };
    let mut builder = AgentRuntimeBuilder::new().session_store(store);
    if let Some(ws) = workspace {
        builder = builder.workspace_root(ws);
    }
    let plane = Arc::new(HostControlPlaneBuilder::new().runtime(builder.build()).build());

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

    rt.block_on(async move {
        let (stop_tx, stop_rx) = watch::channel(false);
        tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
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
    })
}
