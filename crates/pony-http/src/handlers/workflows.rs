//! `pony-workflow` HTTP 端点：启动、恢复、查询（含跨重启 fail-closed 租户归属强隔离与原子预占）。

use std::convert::Infallible;
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::Json;
use pony_workflow::{
    EventQuery, WorkflowEngine, WorkflowEvent, WorkflowRunResult, WorkflowRunStatus,
    WorkflowSnapshot, WorkflowState,
};
use tokio::sync::broadcast::error::RecvError;
use tokio_stream::wrappers::ReceiverStream;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::error::HttpError;
use crate::principal::AuthenticatedPrincipal;
use crate::state::{PonyHttpState, DEFAULT_WORKFLOW_ID, META_SUBJECT, META_TENANT_ID};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartWorkflowRequest {
    #[serde(default)]
    pub workflow_id: Option<String>,
    pub entry_node: String,
    #[serde(default)]
    pub run_id: Option<String>,
    #[serde(default)]
    pub initial_state: Option<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResumeWorkflowRequest {
    #[serde(default)]
    pub workflow_id: Option<String>,
    pub resume_token: String,
    #[serde(default)]
    pub payload: Option<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowQuery {
    #[serde(default)]
    pub workflow_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowRunResponse {
    pub run_id: String,
    pub workflow_id: String,
    pub status: WorkflowRunStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_node: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suspend_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suspend_payload: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<Value>,
    pub step_index: usize,
    pub state: WorkflowState,
}

fn workflow_response_from_result(
    workflow_id: String,
    result: WorkflowRunResult,
) -> WorkflowRunResponse {
    match result {
        WorkflowRunResult::Completed {
            run_id,
            final_node,
            output,
            state,
            steps_executed,
        } => WorkflowRunResponse {
            run_id,
            workflow_id,
            status: WorkflowRunStatus::Completed,
            current_node: Some(final_node),
            resume_token: None,
            suspend_reason: None,
            suspend_payload: None,
            output: Some(output),
            step_index: steps_executed,
            state,
        },
        WorkflowRunResult::Suspended { record } => WorkflowRunResponse {
            run_id: record.run_id,
            workflow_id,
            status: WorkflowRunStatus::Suspended,
            current_node: Some(record.suspended_at_node),
            resume_token: Some(record.resume_token),
            suspend_reason: Some(record.reason),
            suspend_payload: Some(record.payload),
            output: None,
            step_index: record.step_index,
            state: record.state,
        },
    }
}

fn workflow_response_from_snapshot(
    workflow_id: String,
    snapshot: WorkflowSnapshot,
) -> WorkflowRunResponse {
    let (suspend_reason, suspend_payload) = match snapshot.suspend_record {
        Some(ref rec) => (Some(rec.reason.clone()), Some(rec.payload.clone())),
        None => (None, None),
    };
    WorkflowRunResponse {
        run_id: snapshot.run_id,
        workflow_id,
        status: snapshot.status,
        current_node: snapshot.current_node,
        resume_token: snapshot.resume_token,
        suspend_reason,
        suspend_payload,
        output: None,
        step_index: snapshot.step_index,
        state: snapshot.state,
    }
}

fn resolve_engine(
    state: &PonyHttpState,
    workflow_id: Option<&str>,
) -> Result<(String, std::sync::Arc<WorkflowEngine>), HttpError> {
    let id = workflow_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_WORKFLOW_ID)
        .to_string();
    let Some(engine) = state.workflow_engine(&id) else {
        return Err(HttpError::NotFound(format!(
            "workflow engine `{id}` is not registered"
        )));
    };
    Ok((id, engine))
}

fn verify_run_tenant_ownership(
    state: &PonyHttpState,
    workflow_id: &str,
    engine: &WorkflowEngine,
    run_id: &str,
    caller_tenant: &str,
) -> Result<WorkflowSnapshot, HttpError> {
    if let Some(owner) = state.cached_run_owner(workflow_id, run_id) {
        if owner != caller_tenant {
            return Err(HttpError::Forbidden(format!(
                "workflow run `{run_id}` belongs to a different tenant"
            )));
        }
    }
    let snapshot = engine
        .store()
        .load_latest(run_id)
        .map_err(pony_workflow::WorkflowError::Store)?
        .ok_or_else(|| HttpError::NotFound(format!("workflow run `{run_id}` not found")))?;

    // Fail-closed：持久化快照必须明确携带归属租户元数据，缺失或类型非法均拒绝访问。
    let Some(persisted_owner) = snapshot
        .state
        .metadata
        .get(META_TENANT_ID)
        .and_then(Value::as_str)
    else {
        return Err(HttpError::Forbidden(format!(
            "workflow run `{run_id}` has no verified tenant owner"
        )));
    };
    if persisted_owner != caller_tenant {
        return Err(HttpError::Forbidden(format!(
            "workflow run `{run_id}` belongs to a different tenant"
        )));
    }
    Ok(snapshot)
}

/// `POST /v1/workflows/runs`
pub async fn start_workflow_run(
    State(state): State<PonyHttpState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Json(req): Json<StartWorkflowRequest>,
) -> Result<Json<WorkflowRunResponse>, HttpError> {
    if req.entry_node.trim().is_empty() {
        return Err(HttpError::BadRequest(
            "entryNode cannot be empty".to_string(),
        ));
    }
    let (workflow_id, engine) = resolve_engine(&state, req.workflow_id.as_deref())?;
    let run_id = req
        .run_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("wf_{}", Uuid::now_v7().simple()));

    // 1. 先原子预占内存归属权，消除并发 TOCTOU 竞态。
    if let Err(existing_owner) =
        state.try_reserve_run_owner(&workflow_id, &run_id, &principal.tenant_id)
    {
        if existing_owner != principal.tenant_id {
            return Err(HttpError::Forbidden(format!(
                "workflow run `{run_id}` belongs to a different tenant"
            )));
        }
        return Err(HttpError::Conflict(format!(
            "workflow run `{run_id}` already exists"
        )));
    }

    // 2. 再检查持久化存储（错误 fail-closed 并回滚预占，绝不吞掉存储异常）。
    let existing_res = engine
        .store()
        .load_latest(&run_id)
        .map_err(pony_workflow::WorkflowError::Store);
    let existing = match existing_res {
        Ok(opt) => opt,
        Err(err) => {
            state.release_run_owner(&workflow_id, &run_id);
            return Err(err.into());
        }
    };
    if let Some(existing_snap) = existing {
        state.release_run_owner(&workflow_id, &run_id);
        let owner = existing_snap
            .state
            .metadata
            .get(META_TENANT_ID)
            .and_then(Value::as_str);
        if owner != Some(principal.tenant_id.as_str()) {
            return Err(HttpError::Forbidden(format!(
                "workflow run `{run_id}` belongs to a different tenant"
            )));
        }
        return Err(HttpError::Conflict(format!(
            "workflow run `{run_id}` already exists"
        )));
    }

    let mut wf_state = WorkflowState::from_data(
        req.initial_state
            .unwrap_or_else(|| Value::Object(Map::new())),
    );
    wf_state.metadata.insert(
        META_TENANT_ID.to_string(),
        Value::String(principal.tenant_id.clone()),
    );
    wf_state.metadata.insert(
        META_SUBJECT.to_string(),
        Value::String(principal.subject.clone()),
    );

    // 3. 若 engine.start 失败，释放预占，避免幽灵缓存污染。
    let result = match engine.start(run_id.clone(), &req.entry_node, wf_state).await {
        Ok(res) => res,
        Err(err) => {
            state.release_run_owner(&workflow_id, &run_id);
            return Err(err.into());
        }
    };
    Ok(Json(workflow_response_from_result(workflow_id, result)))
}

/// `POST /v1/workflows/runs/{run_id}/resume`
pub async fn resume_workflow_run(
    State(state): State<PonyHttpState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Path(run_id): Path<String>,
    Json(req): Json<ResumeWorkflowRequest>,
) -> Result<Json<WorkflowRunResponse>, HttpError> {
    if req.resume_token.trim().is_empty() {
        return Err(HttpError::BadRequest(
            "resumeToken cannot be empty".to_string(),
        ));
    }
    let (workflow_id, engine) = resolve_engine(&state, req.workflow_id.as_deref())?;
    let _ = verify_run_tenant_ownership(
        &state,
        &workflow_id,
        &engine,
        &run_id,
        &principal.tenant_id,
    )?;

    let payload = req.payload.unwrap_or(Value::Null);
    let result = engine.resume(&run_id, &req.resume_token, payload).await?;
    Ok(Json(workflow_response_from_result(workflow_id, result)))
}

/// `GET /v1/workflows/runs/{run_id}`
pub async fn get_workflow_run(
    State(state): State<PonyHttpState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Path(run_id): Path<String>,
    Query(query): Query<WorkflowQuery>,
) -> Result<Json<WorkflowRunResponse>, HttpError> {
    let (workflow_id, engine) = resolve_engine(&state, query.workflow_id.as_deref())?;
    let snapshot = verify_run_tenant_ownership(
        &state,
        &workflow_id,
        &engine,
        &run_id,
        &principal.tenant_id,
    )?;
    Ok(Json(workflow_response_from_snapshot(workflow_id, snapshot)))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowEventsQuery {
    #[serde(default)]
    pub workflow_id: Option<String>,
    #[serde(default)]
    pub last_event_id: Option<String>,
}

struct BusPruneGuard {
    bus: std::sync::Arc<pony_workflow::WorkflowEventBus>,
    run_id: String,
}

impl Drop for BusPruneGuard {
    fn drop(&mut self) {
        self.bus.prune_if_idle(&self.run_id);
    }
}

/// 解析断线续传游标：优先读取 `Last-Event-ID` 请求头（为空白时回退 `lastEventId` 查询参数），
/// 严格要求单个请求头且值为纯十进制非负整数。
fn parse_last_event_id(
    headers: &HeaderMap,
    query_last_event_id: Option<&str>,
) -> Result<Option<u64>, HttpError> {
    let mut header_values = headers.get_all("last-event-id").iter();
    let first_header = header_values.next();
    if header_values.next().is_some() {
        return Err(HttpError::BadRequest(
            "multiple Last-Event-ID headers are not allowed".to_string(),
        ));
    }
    let header_raw = match first_header {
        Some(val) => {
            let text = val.to_str().map_err(|_| {
                HttpError::BadRequest("Last-Event-ID header must be valid ASCII".to_string())
            })?;
            let trimmed = text.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        }
        None => None,
    };
    let raw = header_raw.or_else(|| {
        query_last_event_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
    });
    match raw {
        None => Ok(None),
        Some(text) => {
            if !text.bytes().all(|b| b.is_ascii_digit()) {
                return Err(HttpError::BadRequest(format!(
                    "invalid Last-Event-ID `{text}`: expected non-negative integer sequence"
                )));
            }
            text.parse::<u64>().map(Some).map_err(|_| {
                HttpError::BadRequest(format!(
                    "invalid Last-Event-ID `{text}`: expected non-negative integer sequence"
                ))
            })
        }
    }
}

fn workflow_event_to_sse(event: &WorkflowEvent) -> Result<Event, axum::Error> {
    Event::default()
        .id(event.seq.to_string())
        .event(event.kind.as_str())
        .json_data(event)
}

async fn emit_deduped_events(
    events: Vec<WorkflowEvent>,
    last_sent_seq: &mut Option<u64>,
    tx: &tokio::sync::mpsc::Sender<Result<Event, Infallible>>,
) -> Result<bool, ()> {
    let mut saw_terminal = false;
    for ev in events {
        if last_sent_seq.is_some_and(|sent| ev.seq <= sent) {
            continue;
        }
        let is_term = ev.is_terminal();
        let Ok(sse_ev) = workflow_event_to_sse(&ev) else {
            return Err(());
        };
        if tx.send(Ok(sse_ev)).await.is_err() {
            return Err(());
        }
        *last_sent_seq = Some(ev.seq);
        if is_term {
            saw_terminal = true;
            break;
        }
    }
    Ok(saw_terminal)
}

async fn verify_run_tenant_ownership_async(
    state: &PonyHttpState,
    workflow_id: &str,
    engine: &std::sync::Arc<WorkflowEngine>,
    run_id: &str,
    caller_tenant: &str,
) -> Result<WorkflowSnapshot, HttpError> {
    let state_bg = state.clone();
    let wf_id_bg = workflow_id.to_string();
    let engine_bg = std::sync::Arc::clone(engine);
    let run_id_bg = run_id.to_string();
    let tenant_bg = caller_tenant.to_string();
    tokio::task::spawn_blocking(move || {
        verify_run_tenant_ownership(&state_bg, &wf_id_bg, &engine_bg, &run_id_bg, &tenant_bg)
    })
    .await
    .map_err(|err| HttpError::Internal(format!("workflow ownership check task failed: {err}")))?
}

async fn load_latest_snapshot_blocking(
    engine: &std::sync::Arc<WorkflowEngine>,
    run_id: &str,
) -> Result<Option<WorkflowSnapshot>, pony_workflow::WorkflowError> {
    let engine_bg = std::sync::Arc::clone(engine);
    let run_id_bg = run_id.to_string();
    tokio::task::spawn_blocking(move || {
        engine_bg
            .store()
            .load_latest(&run_id_bg)
            .map_err(pony_workflow::WorkflowError::Store)
    })
    .await
    .map_err(|err| pony_workflow::WorkflowError::NodeFailed {
        node_id: "store".to_string(),
        message: format!("load_latest task join failed: {err}"),
    })?
}

async fn list_events_blocking(
    engine: &std::sync::Arc<WorkflowEngine>,
    run_id: &str,
    query: EventQuery,
) -> Result<Vec<WorkflowEvent>, pony_workflow::WorkflowError> {
    let engine_bg = std::sync::Arc::clone(engine);
    let run_id_bg = run_id.to_string();
    tokio::task::spawn_blocking(move || engine_bg.list_events(&run_id_bg, query))
        .await
        .map_err(|err| pony_workflow::WorkflowError::NodeFailed {
            node_id: "store".to_string(),
            message: format!("list_events task join failed: {err}"),
        })?
}

/// `GET /v1/workflows/runs/{run_id}/events`
///
/// 领域无关的 SSE 实时事件流端点：
/// - 先校验 [`AuthenticatedPrincipal`] 与租户归属权（失败直接返回 401/403/404 JSON，不建立流）；
/// - 终态运行直接历史回放而不分配实时广播通道；非终态严格「先订阅再回放、按 `seq` 去重」；
/// - 监听 `tx.closed()` 确保客户端提前断开时立即释放后台任务并通过 RAII 守卫回收空闲通道；
/// - 广播 `Lagged` 时从 `WorkflowCheckpointStore` 追平，终态退出前补一次最终追平以保证零丢事件。
pub async fn stream_workflow_events(
    State(state): State<PonyHttpState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Path(run_id): Path<String>,
    Query(query): Query<WorkflowEventsQuery>,
    headers: HeaderMap,
) -> Result<Sse<impl tokio_stream::Stream<Item = Result<Event, Infallible>>>, HttpError> {
    let after_seq = parse_last_event_id(&headers, query.last_event_id.as_deref())?;
    let (workflow_id, engine) = resolve_engine(&state, query.workflow_id.as_deref())?;
    let snapshot = verify_run_tenant_ownership_async(
        &state,
        &workflow_id,
        &engine,
        &run_id,
        &principal.tenant_id,
    )
    .await?;

    let already_terminal = snapshot.status.is_terminal();
    // 先声明 prune_guard、再创建 live_rx（且位于 list_events 之前）：
    // 按 Rust 逆序 Drop 规则，即使 list_events 提前返回 Err，live_rx 也会先释放再由 prune_guard 回收空闲通道。
    let prune_guard = (!already_terminal).then(|| BusPruneGuard {
        bus: std::sync::Arc::clone(engine.event_bus()),
        run_id: run_id.clone(),
    });
    // 终态运行无需分配实时广播通道；非终态严格「先订阅后回放」消除竞态空洞。
    let live_rx = (!already_terminal).then(|| engine.subscribe(&run_id));
    let replay_query = after_seq.map_or(EventQuery::All, EventQuery::AfterSeq);
    let initial_events = list_events_blocking(&engine, &run_id, replay_query).await?;

    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Event, Infallible>>(64);
    let engine_bg = engine;
    let run_id_bg = run_id;

    tokio::spawn(async move {
        // 先绑定 _prune_guard、再绑定 live_rx：保证退出时 live_rx 先释放，随后 _prune_guard 回收空闲通道。
        let _prune_guard = prune_guard;
        let mut live_rx = live_rx;

        let mut last_sent_seq = after_seq;
        let Ok(saw_terminal) = emit_deduped_events(initial_events, &mut last_sent_seq, &tx).await
        else {
            return;
        };

        if already_terminal || saw_terminal {
            return;
        }

        // 消除 load_latest 与 subscribe 之间的终态 TOCTOU（尤其是高 Last-Event-ID 重连场景）：
        // 若回放完毕后运行已进入终态，补做一次最终追平并立即结束流，避免永久挂起等待广播。
        if let Ok(Some(latest)) = load_latest_snapshot_blocking(&engine_bg, &run_id_bg).await {
            if latest.status.is_terminal() {
                let final_q = last_sent_seq.map_or(EventQuery::All, EventQuery::AfterSeq);
                if let Ok(tail) = list_events_blocking(&engine_bg, &run_id_bg, final_q).await {
                    let _ = emit_deduped_events(tail, &mut last_sent_seq, &tx).await;
                }
                return;
            }
        }

        let Some(ref mut rx_bus) = live_rx else {
            return;
        };

        loop {
            let recv = tokio::select! {
                () = tx.closed() => return,
                res = rx_bus.recv() => res,
            };
            match recv {
                Ok(ev) => {
                    let Ok(is_term) = emit_deduped_events(vec![ev], &mut last_sent_seq, &tx).await
                    else {
                        return;
                    };
                    if is_term {
                        return;
                    }
                }
                Err(RecvError::Lagged(_)) => {
                    let catchup_query = last_sent_seq.map_or(EventQuery::All, EventQuery::AfterSeq);
                    let Ok(missed) =
                        list_events_blocking(&engine_bg, &run_id_bg, catchup_query).await
                    else {
                        return;
                    };
                    let Ok(is_term) = emit_deduped_events(missed, &mut last_sent_seq, &tx).await
                    else {
                        return;
                    };
                    if is_term {
                        return;
                    }
                    if let Ok(Some(latest)) =
                        load_latest_snapshot_blocking(&engine_bg, &run_id_bg).await
                    {
                        if latest.status.is_terminal() {
                            // 终态退出前补做一次追平，消除 list_events 与 load_latest 之间的窗口。
                            let final_q =
                                last_sent_seq.map_or(EventQuery::All, EventQuery::AfterSeq);
                            if let Ok(tail) =
                                list_events_blocking(&engine_bg, &run_id_bg, final_q).await
                            {
                                let _ = emit_deduped_events(tail, &mut last_sent_seq, &tx).await;
                            }
                            return;
                        }
                    }
                }
                Err(RecvError::Closed) => return,
            }
        }
    });

    Ok(Sse::new(ReceiverStream::new(rx))
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)).text("keep-alive")))
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelWorkflowRequest {
    #[serde(default)]
    pub workflow_id: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelWorkflowResponse {
    pub run_id: String,
    pub workflow_id: String,
    pub status: WorkflowRunStatus,
    pub reason: String,
}

/// `POST /v1/workflows/runs/{run_id}/cancel`
///
/// 跨实例取消指定工作流运行（先校验租户归属权，拒绝取消已 `completed`/`failed` 的运行）。
pub async fn cancel_workflow_run(
    State(state): State<PonyHttpState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Path(run_id): Path<String>,
    body: Option<Json<CancelWorkflowRequest>>,
) -> Result<Json<CancelWorkflowResponse>, HttpError> {
    let req = body.map(|Json(v)| v).unwrap_or_default();
    let (workflow_id, engine) = resolve_engine(&state, req.workflow_id.as_deref())?;
    let snapshot = verify_run_tenant_ownership_async(
        &state,
        &workflow_id,
        &engine,
        &run_id,
        &principal.tenant_id,
    )
    .await?;
    if matches!(
        snapshot.status,
        WorkflowRunStatus::Completed | WorkflowRunStatus::Failed
    ) {
        return Err(HttpError::Conflict(format!(
            "workflow run `{run_id}` is already in terminal status `{:?}`",
            snapshot.status
        )));
    }
    let requested_reason = req
        .reason
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("cancelled by {}", principal.subject));
    if snapshot.status == WorkflowRunStatus::Cancelled {
        let engine_bg = std::sync::Arc::clone(&engine);
        let run_id_bg = run_id.clone();
        let fallback = requested_reason.clone();
        let existing_reason = tokio::task::spawn_blocking(move || {
            engine_bg
                .cancellation()
                .is_cancelled(&run_id_bg)
                .ok()
                .flatten()
                .unwrap_or(fallback)
        })
        .await
        .map_err(|err| HttpError::Internal(format!("cancel reason lookup task failed: {err}")))?;
        return Ok(Json(CancelWorkflowResponse {
            run_id,
            workflow_id,
            status: WorkflowRunStatus::Cancelled,
            reason: existing_reason,
        }));
    }
    let engine_bg = std::sync::Arc::clone(&engine);
    let run_id_bg = run_id.clone();
    let reason_bg = requested_reason.clone();
    tokio::task::spawn_blocking(move || engine_bg.cancel_run(&run_id_bg, reason_bg))
        .await
        .map_err(|err| HttpError::Internal(format!("cancel workflow task failed: {err}")))??;
    Ok(Json(CancelWorkflowResponse {
        run_id,
        workflow_id,
        status: WorkflowRunStatus::Cancelled,
        reason: requested_reason,
    }))
}
