//! `pony-workflow` HTTP 端点：启动、恢复、查询（含跨重启 fail-closed 租户归属强隔离与原子预占）。

use axum::extract::{Path, Query, State};
use axum::Json;
use pony_workflow::{
    WorkflowEngine, WorkflowRunResult, WorkflowRunStatus, WorkflowSnapshot, WorkflowState,
};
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
