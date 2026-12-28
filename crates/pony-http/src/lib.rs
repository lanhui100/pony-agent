//! `pony-http` — 可挂载式 Axum HTTP 路由器（Step 3）。
//!
//! 严格定位为库 crate：只暴露 [`router`] 返回 `axum::Router`，**绝不绑定 TCP 端口**。
//! 业务宿主应用可通过 `.nest("/agent", pony_http::router(state))` 或 `.merge(...)`
//! 挂载到自己的 Axum 服务中，并通过前置认证中间件向请求 `Extensions` 注入 [`Principal`]。

pub mod error;
pub mod handlers;
pub mod principal;
pub mod state;

use axum::routing::{get, post};
use axum::Router;

pub use error::HttpError;
pub use handlers::health::HealthResponse;
pub use handlers::workflows::{
    CancelWorkflowRequest, CancelWorkflowResponse, ResumeWorkflowRequest, StartWorkflowRequest,
    WorkflowEventsQuery, WorkflowQuery, WorkflowRunResponse,
};
pub use principal::{
    AuthenticatedPrincipal, Principal, PrincipalHeaderLayer, PrincipalHeaderService,
    StaticPrincipalLayer, StaticPrincipalService, HEADER_SCOPES, HEADER_SUBJECT, HEADER_TENANT_ID,
};
pub use state::{
    PonyHttpState, StartTurnRequest, StartTurnResponse, TurnFuture, TurnHandler,
    DEFAULT_WORKFLOW_ID, META_SUBJECT, META_TENANT_ID,
};

/// 构造可挂载的 Axum `Router`（不绑定任何端口，所有受保护端点从 `Extensions` 提取 [`Principal`]）。
pub fn router(state: PonyHttpState) -> Router {
    Router::new()
        .route("/health", get(handlers::health::get_health))
        .route("/v1/turns", post(handlers::turns::post_turn))
        .route(
            "/v1/workflows/runs",
            post(handlers::workflows::start_workflow_run),
        )
        .route(
            "/v1/workflows/runs/{run_id}",
            get(handlers::workflows::get_workflow_run),
        )
        .route(
            "/v1/workflows/runs/{run_id}/resume",
            post(handlers::workflows::resume_workflow_run),
        )
        .route(
            "/v1/workflows/runs/{run_id}/cancel",
            post(handlers::workflows::cancel_workflow_run),
        )
        .route(
            "/v1/workflows/runs/{run_id}/events",
            get(handlers::workflows::stream_workflow_events),
        )
        .with_state(state)
}
