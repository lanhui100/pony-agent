//! `GET /health` 健康探针端点（无需 Principal，供负载均衡/K8s 探活）。

use axum::extract::State;
use axum::Json;
use serde::Serialize;

use crate::state::PonyHttpState;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthResponse {
    pub status: &'static str,
    pub service: String,
    pub version: String,
    pub workflows: Vec<String>,
}

pub async fn get_health(State(state): State<PonyHttpState>) -> Json<HealthResponse> {
    let workflows = state.workflow_ids();
    Json(HealthResponse {
        status: "ok",
        service: state.service_name().to_string(),
        version: state.version().to_string(),
        workflows,
    })
}
