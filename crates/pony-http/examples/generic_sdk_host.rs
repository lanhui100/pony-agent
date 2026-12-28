//! 领域无关的通用 Rust Agent SDK 宿主参考示例。
//!
//! 展示外部服务如何将 `pony-workflow` + `pony-http` 挂载到自己的 Axum `Router` 中：
//! - 多租户 `PrincipalHeaderLayer` 身份边界；
//! - `FnNode` + `StaticRoute` + 人工审批挂起/恢复（Suspend/Resume）；
//! - `GET /v1/workflows/runs/{run_id}/events` 实时 SSE 事件流与 `Last-Event-ID` 断线续传；
//! - `POST /v1/workflows/runs/{run_id}/cancel` 运行取消与终态收口。
//!
//! 运行方式：
//! `cargo run -p pony-http --example generic_sdk_host`

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::get;
use axum::Router;
use http_body_util::BodyExt;
use pony_http::{
    router, PonyHttpState, PrincipalHeaderLayer, DEFAULT_WORKFLOW_ID, HEADER_SUBJECT,
    HEADER_TENANT_ID,
};
use pony_workflow::{
    FnNode, InMemoryCancellationCoordinator, InMemoryCheckpointStore, NodeOutcome, StaticRoute,
    WorkflowConfig, WorkflowEngine, WorkflowEventBus,
};
use serde_json::{json, Value};
use tower::ServiceExt;

fn build_demo_engine() -> Arc<WorkflowEngine> {
    let store = Arc::new(InMemoryCheckpointStore::new());
    let bus = Arc::new(WorkflowEventBus::new());
    let cancel = Arc::new(InMemoryCancellationCoordinator::new());

    let mut engine = WorkflowEngine::new(WorkflowConfig {
        workflow_id: DEFAULT_WORKFLOW_ID.to_string(),
        ..WorkflowConfig::default()
    })
    .with_store(store)
    .with_event_bus(bus)
    .with_cancellation(cancel);

    engine
        .register_node(Arc::new(FnNode::sync("triage", |ctx| {
            let topic = ctx
                .state
                .data
                .get("topic")
                .and_then(Value::as_str)
                .unwrap_or("general")
                .to_string();
            if let Value::Object(ref mut map) = ctx.state.data {
                map.insert("triagedTopic".to_string(), json!(topic));
            }
            Ok(NodeOutcome::Completed {
                output: json!({ "triaged": true }),
            })
        })))
        .expect("register triage");

    engine
        .register_node(Arc::new(FnNode::sync("review_gate", |ctx| {
            if let Some(decision) = ctx.resume_payload.clone() {
                if let Value::Object(ref mut map) = ctx.state.data {
                    map.insert("reviewDecision".to_string(), decision.clone());
                }
                Ok(NodeOutcome::Completed { output: decision })
            } else {
                Ok(NodeOutcome::Suspended {
                    reason: "awaiting_reviewer_approval".to_string(),
                    resume_token: format!("tok-{}", ctx.run_id),
                    payload: json!({ "prompt": "Approve publication?" }),
                })
            }
        })))
        .expect("register review_gate");

    engine
        .register_node(Arc::new(FnNode::sync("finalize", |ctx| {
            let decision = ctx
                .state
                .data
                .get("reviewDecision")
                .cloned()
                .unwrap_or(Value::Null);
            Ok(NodeOutcome::Completed {
                output: json!({
                    "published": true,
                    "decision": decision,
                }),
            })
        })))
        .expect("register finalize");

    engine.register_route("triage", Arc::new(StaticRoute::to("review_gate")));
    engine.register_route("review_gate", Arc::new(StaticRoute::to("finalize")));
    Arc::new(engine)
}

#[tokio::main]
async fn main() {
    let engine = build_demo_engine();
    let http_state = PonyHttpState::new().with_workflow_engine(DEFAULT_WORKFLOW_ID, engine);

    // 宿主应用可将 `pony_http::router` 直接挂载至自身路由树（例如 `/sdk` 前缀或根路径）
    let app = Router::new()
        .route("/host/status", get(|| async { "host-ready" }))
        .merge(router(http_state).layer(PrincipalHeaderLayer::new()));

    // 1. 启动工作流（会在 review_gate 挂起）
    let start_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/workflows/runs")
                .header(HEADER_TENANT_ID, "tenant-demo")
                .header(HEADER_SUBJECT, "operator-1")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "entryNode": "triage",
                        "runId": "demo-run-1",
                        "initialState": { "topic": "architecture-rfc" }
                    }))
                    .expect("serialize start"),
                ))
                .expect("build start request"),
        )
        .await
        .expect("start request");
    assert_eq!(start_resp.status(), StatusCode::OK);
    let start_body: Value = serde_json::from_slice(
        &start_resp
            .into_body()
            .collect()
            .await
            .expect("read start body")
            .to_bytes(),
    )
    .expect("parse start json");
    let resume_token = start_body["resumeToken"]
        .as_str()
        .expect("resumeToken present")
        .to_string();
    println!("[1] Started run `demo-run-1` -> status={}, resumeToken={resume_token}", start_body["status"]);

    // 2. 恢复工作流直至完成
    let resume_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/workflows/runs/demo-run-1/resume")
                .header(HEADER_TENANT_ID, "tenant-demo")
                .header(HEADER_SUBJECT, "operator-1")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "resumeToken": resume_token,
                        "payload": { "approved": true }
                    }))
                    .expect("serialize resume"),
                ))
                .expect("build resume request"),
        )
        .await
        .expect("resume request");
    assert_eq!(resume_resp.status(), StatusCode::OK);
    let resume_body: Value = serde_json::from_slice(
        &resume_resp
            .into_body()
            .collect()
            .await
            .expect("read resume body")
            .to_bytes(),
    )
    .expect("parse resume json");
    println!("[2] Resumed run `demo-run-1` -> status={}, output={}", resume_body["status"], resume_body["output"]);

    // 3. 通过 SSE 端点回放事件流（支持 Last-Event-ID 游标）
    let events_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/workflows/runs/demo-run-1/events")
                .header(HEADER_TENANT_ID, "tenant-demo")
                .header(HEADER_SUBJECT, "operator-1")
                .header("Last-Event-ID", "2")
                .body(Body::empty())
                .expect("build sse request"),
        )
        .await
        .expect("sse request");
    assert_eq!(events_resp.status(), StatusCode::OK);
    let sse_bytes = events_resp
        .into_body()
        .collect()
        .await
        .expect("collect sse")
        .to_bytes();
    let frame_count = std::str::from_utf8(&sse_bytes)
        .expect("utf8 sse")
        .split("\n\n")
        .filter(|chunk| !chunk.trim().is_empty())
        .count();
    println!("[3] Replayed SSE stream for `demo-run-1` (Last-Event-ID: 2) -> {frame_count} frames");

    // 4. 启动第二个挂起运行并演示 POST /cancel 终态收口
    let start_cancel_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/workflows/runs")
                .header(HEADER_TENANT_ID, "tenant-demo")
                .header(HEADER_SUBJECT, "operator-1")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "entryNode": "triage",
                        "runId": "demo-run-cancel"
                    }))
                    .expect("serialize start cancel"),
                ))
                .expect("build start cancel request"),
        )
        .await
        .expect("start cancel request");
    assert_eq!(start_cancel_resp.status(), StatusCode::OK);

    let cancel_resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/workflows/runs/demo-run-cancel/cancel")
                .header(HEADER_TENANT_ID, "tenant-demo")
                .header(HEADER_SUBJECT, "operator-1")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "reason": "operator_aborted_demo" }))
                        .expect("serialize cancel"),
                ))
                .expect("build cancel request"),
        )
        .await
        .expect("cancel request");
    assert_eq!(cancel_resp.status(), StatusCode::OK);
    let cancel_body: Value = serde_json::from_slice(
        &cancel_resp
            .into_body()
            .collect()
            .await
            .expect("read cancel body")
            .to_bytes(),
    )
    .expect("parse cancel json");
    println!("[4] Cancelled run `demo-run-cancel` -> status={}, reason={}", cancel_body["status"], cancel_body["reason"]);
}
