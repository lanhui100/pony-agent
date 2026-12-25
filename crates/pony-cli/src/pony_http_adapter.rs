//! `pony-cli` 到可挂载 [`pony_http`] 路由器的薄适配层（Step 3）。
//!
//! 将 `HostControlPlane` 适配为 [`pony_http::TurnHandler`]，供宿主服务复用
//! `pony_http::router(...)` 而无需改动既有 `http_server.rs` 兼容路径。

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex};

use pony_agent_core::agent::control_plane::{HostControlPlane, StartTurnStreamCommand};
use pony_agent_core::agent::runtime::{TurnInput, TurnStreamEvent};
use pony_agent_core::agent::turn_flow::TurnEventSink;
use pony_http::{
    HttpError, PonyHttpState, Principal, StartTurnRequest, StartTurnResponse, TurnFuture,
    TurnHandler,
};
use pony_workflow::WorkflowEngine;
use uuid::Uuid;

#[derive(Default)]
struct CollectingSink {
    chunks: Mutex<String>,
    last_error: Mutex<Option<String>>,
    provider_name: Mutex<Option<String>>,
    provider_model: Mutex<Option<String>>,
}

impl TurnEventSink for CollectingSink {
    fn emit(&self, _name: &str, payload: TurnStreamEvent) {
        if let Some(err) = payload.error {
            if let Ok(mut guard) = self.last_error.lock() {
                *guard = Some(err);
            }
        }
        if let Some(p) = payload.provider_name {
            if let Ok(mut guard) = self.provider_name.lock() {
                *guard = Some(p);
            }
        }
        if let Some(m) = payload.provider_model {
            if let Ok(mut guard) = self.provider_model.lock() {
                *guard = Some(m);
            }
        }
        if let Some(text) = payload.text {
            if payload.kind == "delta" || payload.kind == "done" {
                if let Ok(mut guard) = self.chunks.lock() {
                    if payload.kind == "done" && guard.is_empty() {
                        guard.push_str(&text);
                    } else if payload.kind == "delta" {
                        guard.push_str(&text);
                    }
                }
            }
        }
    }
}

/// 将 [`HostControlPlane`] 适配为 [`pony_http::TurnHandler`]。
pub struct ControlPlaneTurnHandler {
    control_plane: Arc<HostControlPlane>,
}

impl fmt::Debug for ControlPlaneTurnHandler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ControlPlaneTurnHandler")
            .finish_non_exhaustive()
    }
}

impl ControlPlaneTurnHandler {
    #[must_use]
    pub fn new(control_plane: Arc<HostControlPlane>) -> Self {
        Self { control_plane }
    }
}

impl TurnHandler for ControlPlaneTurnHandler {
    fn handle_turn<'a>(
        &'a self,
        principal: &'a Principal,
        request: StartTurnRequest,
    ) -> TurnFuture<'a> {
        let plane = Arc::clone(&self.control_plane);
        let tenant_id = principal.tenant_id.clone();
        Box::pin(async move {
            let turn_id = request
                .turn_id
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| format!("turn-{}", Uuid::now_v7()));
            let session_id = request
                .session_id
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| format!("sess-{}", Uuid::now_v7()));

            let cmd = StartTurnStreamCommand {
                turn_id: turn_id.clone(),
                input: TurnInput {
                    message: request.message,
                    display_message: None,
                    provider_id: request.provider_id.clone(),
                    model_id: request.model_id.clone(),
                    reasoning_effort: request.reasoning_effort.as_deref().and_then(|s| serde_json::from_value(serde_json::Value::String(s.to_string())).ok()),
                    workspace_mode: None,
                    tool_authorization_mode: None,
                    session_id: Some(session_id.clone()),
                    node_id: None,
                    history: Vec::new(),
                    images: Vec::new(),
                    workspace_id: None,
                    harness_mode: None,
                },
            };

            let sink = Arc::new(CollectingSink::default());
            let sink_for_worker = Arc::clone(&sink);
            tokio::task::spawn_blocking(move || {
                plane.start_turn_stream(sink_for_worker.as_ref(), cmd);
            })
            .await
            .map_err(|err| HttpError::Internal(format!("turn worker join error: {err}")))?;

            if let Ok(guard) = sink.last_error.lock() {
                if let Some(err) = guard.as_ref() {
                    return Err(HttpError::Internal(err.clone()));
                }
            }
            let reply = sink
                .chunks
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default();
            let provider_id = sink
                .provider_name
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .or(request.provider_id);
            let model_id = sink
                .provider_model
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .or(request.model_id);

            Ok(StartTurnResponse {
                turn_id,
                session_id,
                tenant_id,
                reply,
                provider_id,
                model_id,
                metadata: BTreeMap::new(),
            })
        })
    }
}

/// 构造挂载了 `HostControlPlane` 与可选 `WorkflowEngine` 的 [`PonyHttpState`]。
#[must_use]
pub fn build_http_state(
    control_plane: Arc<HostControlPlane>,
    default_workflow: Option<Arc<WorkflowEngine>>,
) -> PonyHttpState {
    let state = PonyHttpState::new()
        .with_service_info("pony-cli", env!("CARGO_PKG_VERSION"))
        .with_turn_handler(Arc::new(ControlPlaneTurnHandler::new(control_plane)));
    match default_workflow {
        Some(engine) => state.with_workflow_engine(pony_http::DEFAULT_WORKFLOW_ID, engine),
        None => state,
    }
}
