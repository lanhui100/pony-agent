//! `pony web` 流式回合执行、`Ask` 生命周期与协作模式 RPC 分发模块。
//!
//! 将 `src-tauri/src/commands/turn.rs` 与 `src-tauri/src/tauri_adapter.rs` 的核心链路
//! 桥接到 `HostControlPlane::event_bus()`，使 SSE (`/v1/sessions/:id/events`) 与
//! WebSocket (`/v1/ws`) 接收与桌面端完全一致的事件名与 JSON 载荷。

use crate::http_server::{error_response, ServerBody, ServerState};
use crate::web_rpc::{blocking_json, opt_str, req_str, req_typed};
use http::{Response, StatusCode};
use pony_agent_core::agent::control_plane::{
    ContinueGraphRunStreamCommand, GraphRunSubmissionPlanQuery, HostControlPlane,
    PreparedGraphRunStream, ResumeGraphRunStreamCommand, StartGraphRunStreamCommand,
};
use pony_agent_core::agent::retry::{install_retry_observer, RetryNotice, RetryObserverGuard};
use pony_agent_core::agent::runtime::{TurnInput, TurnStreamEvent};
use pony_agent_core::agent::turn_flow::TurnEventSink;
use pony_protocol::attention::EventAttentionTier;
use serde::Serialize;
use serde_json::{Map, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// 上游重试进度的事件名（与 `src-tauri/src/tauri_adapter.rs` 逐字对齐）。
pub const TURN_RETRY_EVENT: &str = "turn:retry";

/// `turn:retry` 线缆负载（camelCase，与前端 `TurnRetryEvent` 一一对应）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnRetryPayload {
    pub turn_id: String,
    pub session_id: String,
    pub attempt: u32,
    pub max_attempts: u32,
    pub delay_ms: u64,
    pub error_class: String,
}

/// 将 `TurnEventSink` 事件发布到 `HostControlPlane::event_bus()`。
pub struct WebTurnEventSink {
    plane: Arc<HostControlPlane>,
    session_id: String,
    retry_seq: AtomicU64,
}

impl std::fmt::Debug for WebTurnEventSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebTurnEventSink")
            .field("session_id", &self.session_id)
            .field("retry_seq", &self.retry_seq.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl WebTurnEventSink {
    #[must_use]
    pub fn new(plane: Arc<HostControlPlane>, session_id: String) -> Self {
        Self {
            plane,
            session_id,
            retry_seq: AtomicU64::new(1),
        }
    }

    pub fn emit_retry(&self, payload: &TurnRetryPayload) {
        let seq = self.retry_seq.fetch_add(1, Ordering::Relaxed);
        let event_id = format!("{}:retry-{seq}", payload.turn_id);
        let value = match serde_json::to_value(payload) {
            Ok(v) => v,
            Err(err) => {
                eprintln!("[pony-web][stream] failed to serialize turn:retry payload: {err}");
                return;
            }
        };
        self.plane.event_bus().publish_control_event(
            &self.session_id,
            TURN_RETRY_EVENT,
            &event_id,
            EventAttentionTier::Detail,
            &value,
        );
    }
}

impl TurnEventSink for WebTurnEventSink {
    fn emit(&self, name: &str, payload: TurnStreamEvent) {
        let target_session = payload
            .session_id
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&self.session_id);
        self.plane
            .event_bus()
            .publish_turn_event(target_session, name, &payload);
    }
}

fn install_turn_retry_observer(
    sink: Arc<WebTurnEventSink>,
    turn_id: String,
    session_id: String,
) -> RetryObserverGuard {
    install_retry_observer(Box::new(move |notice: &RetryNotice| {
        sink.emit_retry(&TurnRetryPayload {
            turn_id: turn_id.clone(),
            session_id: session_id.clone(),
            attempt: notice.attempt,
            max_attempts: notice.max_attempts,
            delay_ms: notice.delay_ms,
            error_class: notice.error_class.clone(),
        });
    }))
}

struct SinkCleanupGuard {
    plane: Arc<HostControlPlane>,
    turn_id: String,
}

impl Drop for SinkCleanupGuard {
    fn drop(&mut self) {
        self.plane.unregister_turn_event_sink(&self.turn_id);
    }
}

/// 在 `prepare_*` 之后、`spawn` 之前同步注册 sink，消除"turn 已可 stop 但无 sink"的窗口。
fn register_and_spawn_stream(plane: &Arc<HostControlPlane>, prepared: PreparedGraphRunStream) {
    let turn_id = prepared.turn_id.clone();
    let session_id = prepared
        .input
        .session_id
        .clone()
        .unwrap_or_else(|| prepared.run_id.clone());
    let sink = Arc::new(WebTurnEventSink::new(
        Arc::clone(plane),
        session_id.clone(),
    ));
    plane.register_turn_event_sink(&turn_id, Arc::clone(&sink));

    let plane_for_task = Arc::clone(plane);
    let turn_for_task = turn_id.clone();
    let session_for_task = session_id;
    tokio::spawn(async move {
        let _cleanup = SinkCleanupGuard {
            plane: Arc::clone(&plane_for_task),
            turn_id: turn_for_task.clone(),
        };
        let sink_for_blocking = Arc::clone(&sink);
        let plane_for_blocking = Arc::clone(&plane_for_task);
        let res = tokio::task::spawn_blocking(move || {
            let _retry_guard = install_turn_retry_observer(
                Arc::clone(&sink_for_blocking),
                turn_for_task,
                session_for_task,
            );
            plane_for_blocking
                .execute_graph_run_stream(sink_for_blocking.as_ref(), prepared)
                .map(|_| ())
        })
        .await;
        match res {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                eprintln!("[pony-web][stream] graph run turn={turn_id} failed: {err}");
            }
            Err(err) => {
                eprintln!("[pony-web][stream] graph run turn={turn_id} join failed: {err}");
            }
        }
    });
}

/// 分发流式回合、Ask 生命周期与协作模式相关 RPC。
pub(crate) async fn dispatch_stream_and_ask_rpc(
    command: &str,
    args: &Map<String, Value>,
    state: &Arc<ServerState>,
) -> Option<Response<ServerBody>> {
    let plane = Arc::clone(&state.control_plane);
    match command {
        "resolve_graph_run_submission_plan" => {
            let query = GraphRunSubmissionPlanQuery {
                session_id: opt_str(args, "sessionId", "session_id"),
                node_id: opt_str(args, "nodeId", "node_id"),
                run_id: opt_str(args, "runId", "run_id"),
            };
            Some(
                blocking_json(state, move || {
                    Ok(plane.resolve_graph_run_submission_plan(query))
                })
                .await,
            )
        }
        "start_graph_run_stream" => Some(handle_start_stream(args, state, plane).await),
        "continue_graph_run_stream" => Some(handle_continue_stream(args, state, plane).await),
        "resume_graph_run_stream" => Some(handle_resume_stream(args, state, plane).await),
        "graph_resume_ask" => Some(handle_graph_resume_ask(args, state, plane).await),
        "ask_lifecycle_state" => Some(handle_ask_lifecycle_state(args, state, plane).await),
        "collaboration_mode_get" => {
            let scope = opt_str(args, "sessionId", "session_id")
                .unwrap_or_else(|| "default".to_string());
            Some(blocking_json(state, move || Ok(plane.collaboration_mode_get(&scope))).await)
        }
        "collaboration_mode_set" => Some(handle_collaboration_mode_set(args, state, plane).await),
        _ => None,
    }
}

async fn handle_collaboration_mode_set(
    args: &Map<String, Value>,
    state: &Arc<ServerState>,
    plane: Arc<HostControlPlane>,
) -> Response<ServerBody> {
    let scope = opt_str(args, "sessionId", "session_id").unwrap_or_else(|| "default".to_string());
    let mode = match req_str(args, "mode", "mode") {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let Some(collab) = pony_agent_core::CollaborationMode::from_mode_or_legacy(&mode) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_collaboration_mode",
            format!("invalid_collaboration_mode: `{mode}` (expected standard | auto | plan)"),
        );
    };
    blocking_json(state, move || plane.collaboration_mode_set(&scope, collab)).await
}

async fn handle_start_stream(
    args: &Map<String, Value>,
    state: &Arc<ServerState>,
    plane: Arc<HostControlPlane>,
) -> Response<ServerBody> {
    let turn_id = match req_str(args, "turnId", "turn_id") {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let goal = match req_str(args, "goal", "goal") {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let input: TurnInput = match req_typed(args, "input", "input") {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let run_id = opt_str(args, "runId", "run_id");
    blocking_json(state, move || {
        let (response, prepared) = plane.prepare_start_graph_run_stream(
            StartGraphRunStreamCommand {
                turn_id,
                run_id,
                goal,
                input,
            },
        )?;
        register_and_spawn_stream(&plane, prepared);
        Ok(response)
    })
    .await
}

async fn handle_continue_stream(
    args: &Map<String, Value>,
    state: &Arc<ServerState>,
    plane: Arc<HostControlPlane>,
) -> Response<ServerBody> {
    let turn_id = match req_str(args, "turnId", "turn_id") {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let run_id = match req_str(args, "runId", "run_id") {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let input: TurnInput = match req_typed(args, "input", "input") {
        Ok(v) => v,
        Err(r) => return *r,
    };
    blocking_json(state, move || {
        let (response, prepared) = plane.prepare_continue_graph_run_stream(
            ContinueGraphRunStreamCommand {
                turn_id,
                run_id,
                input,
            },
        )?;
        register_and_spawn_stream(&plane, prepared);
        Ok(response)
    })
    .await
}

async fn handle_resume_stream(
    args: &Map<String, Value>,
    state: &Arc<ServerState>,
    plane: Arc<HostControlPlane>,
) -> Response<ServerBody> {
    let turn_id = match req_str(args, "turnId", "turn_id") {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let run_id = match req_str(args, "runId", "run_id") {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let input: TurnInput = match req_typed(args, "input", "input") {
        Ok(v) => v,
        Err(r) => return *r,
    };
    blocking_json(state, move || {
        let (response, prepared) = plane.prepare_resume_graph_run_stream(
            ResumeGraphRunStreamCommand {
                turn_id,
                run_id,
                input,
            },
        )?;
        register_and_spawn_stream(&plane, prepared);
        Ok(response)
    })
    .await
}

async fn handle_graph_resume_ask(
    args: &Map<String, Value>,
    state: &Arc<ServerState>,
    plane: Arc<HostControlPlane>,
) -> Response<ServerBody> {
    let run_id = match req_str(args, "runId", "run_id") {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let request_id = match req_str(args, "requestId", "request_id") {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let Some(version) = crate::web_rpc::opt_u64(args, "version", "expectedVersion")
        .or_else(|| crate::web_rpc::opt_u64(args, "expected_version", "version"))
    else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "missing_arg",
            "missing required integer argument 'version'",
        );
    };
    let answer = crate::web_rpc::arg_opt(args, "answer", "answer")
        .cloned()
        .unwrap_or(Value::Null);
    blocking_json(state, move || {
        plane.graph_resume_ask(&run_id, &request_id, version, answer)
    })
    .await
}

async fn handle_ask_lifecycle_state(
    args: &Map<String, Value>,
    state: &Arc<ServerState>,
    plane: Arc<HostControlPlane>,
) -> Response<ServerBody> {
    let request_id = match req_str(args, "requestId", "request_id") {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let Some(scope) = opt_str(args, "sessionId", "session_id") else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "ask_scope_required",
            "ask_scope_required: the calling UI must pass the session scope it is looking at",
        );
    };
    blocking_json(state, move || {
        plane.get_ask_lifecycle_state(&scope, &request_id)
    })
    .await
}
