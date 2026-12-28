use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::Router;
use http::{Request, StatusCode};
use http_body_util::BodyExt;
use pony_http::{
    PonyHttpState, Principal, PrincipalHeaderLayer, StartTurnRequest, StartTurnResponse,
    StaticPrincipalLayer, TurnFuture, TurnHandler, HEADER_SCOPES, HEADER_SUBJECT, HEADER_TENANT_ID,
};
use pony_workflow::{
    FnNode, InMemoryCheckpointStore, NodeOutcome, StaticRoute, WorkflowConfig, WorkflowEngine,
    WorkflowRunStatus,
};
use serde_json::{json, Value};
use tower::ServiceExt;

#[derive(Debug)]
struct EchoTurnHandler;

impl TurnHandler for EchoTurnHandler {
    fn handle_turn<'a>(
        &'a self,
        principal: &'a Principal,
        request: StartTurnRequest,
    ) -> TurnFuture<'a> {
        Box::pin(async move {
            Ok(StartTurnResponse {
                turn_id: request.turn_id.unwrap_or_else(|| "turn_auto".to_string()),
                session_id: request
                    .session_id
                    .unwrap_or_else(|| "sess_auto".to_string()),
                tenant_id: principal.tenant_id.clone(),
                reply: format!("echo:{}:{}", principal.subject, request.message),
                provider_id: request.provider_id,
                model_id: request.model_id,
                metadata: BTreeMap::new(),
            })
        })
    }
}

fn build_approval_workflow() -> Arc<WorkflowEngine> {
    let store = Arc::new(InMemoryCheckpointStore::new());
    let mut engine = WorkflowEngine::new(WorkflowConfig { workflow_id: "approval".to_string(), ..WorkflowConfig::default() }).with_store(store);
    engine
        .register_node(Arc::new(FnNode::new("request_approval", |ctx| Box::pin(async move {
            if let Some(resume) = ctx.resume_payload.clone() {
                return Ok(NodeOutcome::Completed {
                    output: json!({ "approved": resume }),
                });
            }
            Ok(NodeOutcome::Suspended {
                reason: "manager_approval_required".to_string(),
                resume_token: "tok_http_1".to_string(),
                payload: json!({ "amount": ctx.state.data.get("amount").cloned().unwrap_or(Value::Null) }),
            })
        }))))
        .expect("register request_approval");
    engine
        .register_node(Arc::new(FnNode::new("finalize", |ctx| Box::pin(async move {
            Ok(NodeOutcome::Completed {
                output: json!({ "finalized": true, "tenant": ctx.state.metadata.get("_pony_tenant_id") }),
            })
        }))))
        .expect("register finalize");
    engine.register_route(
        "request_approval",
        Arc::new(StaticRoute::to("finalize")),
    );
    Arc::new(engine)
}

async fn read_json(resp: axum::response::Response) -> Value {
    let bytes = resp.into_body().collect().await.expect("collect").to_bytes();
    serde_json::from_slice(&bytes).expect("valid json")
}

#[tokio::test]
async fn mountable_router_enforces_principal_and_backward_compat_turn_body() {
    let state = PonyHttpState::new()
        .with_service_info("host-app", "1.0.0")
        .with_turn_handler(Arc::new(EchoTurnHandler));

    // Mount inside a parent Axum router under `/agent` with PrincipalHeaderLayer
    let app = Router::new()
        .nest("/agent", pony_http::router(state))
        .layer(PrincipalHeaderLayer::new());

    // 1. Health check works without Principal
    let health_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/agent/health")
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("health");
    assert_eq!(health_resp.status(), StatusCode::OK);
    let health_json = read_json(health_resp).await;
    assert_eq!(health_json["status"], "ok");
    assert_eq!(health_json["service"], "host-app");

    // 2. Missing Principal -> 401 Unauthorized
    let unauth_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/agent/v1/turns")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"message":"hello"}"#))
                .expect("req"),
        )
        .await
        .expect("unauth");
    assert_eq!(unauth_resp.status(), StatusCode::UNAUTHORIZED);

    // 3. Backward-compatible StartTurnBody + Principal headers -> 200 OK
    let ok_resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/agent/v1/turns")
                .header("content-type", "application/json")
                .header(HEADER_TENANT_ID, "tenant-alpha")
                .header(HEADER_SUBJECT, "user-42")
                .header(HEADER_SCOPES, "turns:write,workflows:write")
                .body(Body::from(
                    r#"{"message":"hello","turnId":"t1","providerId":"openai","modelId":"gpt-4o","recipe":"headless_service"}"#,
                ))
                .expect("req"),
        )
        .await
        .expect("ok");
    assert_eq!(ok_resp.status(), StatusCode::OK);
    let ok_json = read_json(ok_resp).await;
    assert_eq!(ok_json["turnId"], "t1");
    assert_eq!(ok_json["tenantId"], "tenant-alpha");
    assert_eq!(ok_json["reply"], "echo:user-42:hello");
    assert_eq!(ok_json["providerId"], "openai");
}

#[tokio::test]
async fn workflow_http_suspend_resume_double_resume_conflict_and_tenant_isolation() {
    let engine = build_approval_workflow();
    let state = PonyHttpState::new().with_workflow_engine("default", engine);
    let app = pony_http::router(state).layer(PrincipalHeaderLayer::new());

    // 1. Tenant A starts workflow -> Suspended
    let start_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/workflows/runs")
                .header("content-type", "application/json")
                .header(HEADER_TENANT_ID, "tenant-a")
                .header(HEADER_SUBJECT, "alice")
                .body(Body::from(
                    r#"{"entryNode":"request_approval","initialState":{"amount":500}}"#,
                ))
                .expect("req"),
        )
        .await
        .expect("start");
    assert_eq!(start_resp.status(), StatusCode::OK);
    let start_json = read_json(start_resp).await;
    let run_id = start_json["runId"].as_str().expect("runId").to_string();
    assert_eq!(start_json["status"], json!(WorkflowRunStatus::Suspended));
    assert_eq!(start_json["resumeToken"], "tok_http_1");

    // 2. Tenant B tries to GET Tenant A's run -> 403 Forbidden
    let cross_get = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/v1/workflows/runs/{run_id}"))
                .header(HEADER_TENANT_ID, "tenant-b")
                .header(HEADER_SUBJECT, "mallory")
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("cross get");
    assert_eq!(cross_get.status(), StatusCode::FORBIDDEN);

    // 3. Tenant B tries to RESUME Tenant A's run -> 403 Forbidden
    let cross_resume = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/workflows/runs/{run_id}/resume"))
                .header("content-type", "application/json")
                .header(HEADER_TENANT_ID, "tenant-b")
                .header(HEADER_SUBJECT, "mallory")
                .body(Body::from(r#"{"resumeToken":"tok_http_1","payload":{"ok":true}}"#))
                .expect("req"),
        )
        .await
        .expect("cross resume");
    assert_eq!(cross_resume.status(), StatusCode::FORBIDDEN);

    // 4. Tenant A resumes with valid token -> Completed
    let resume_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/workflows/runs/{run_id}/resume"))
                .header("content-type", "application/json")
                .header(HEADER_TENANT_ID, "tenant-a")
                .header(HEADER_SUBJECT, "alice")
                .body(Body::from(
                    r#"{"resumeToken":"tok_http_1","payload":{"approvedBy":"boss"}}"#,
                ))
                .expect("req"),
        )
        .await
        .expect("resume");
    assert_eq!(resume_resp.status(), StatusCode::OK);
    let resume_json = read_json(resume_resp).await;
    assert_eq!(resume_json["status"], json!(WorkflowRunStatus::Completed));
    assert_eq!(resume_json["output"]["finalized"], true);

    // 5. Duplicate resume -> 409 Conflict
    let dup_resume = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/workflows/runs/{run_id}/resume"))
                .header("content-type", "application/json")
                .header(HEADER_TENANT_ID, "tenant-a")
                .header(HEADER_SUBJECT, "alice")
                .body(Body::from(
                    r#"{"resumeToken":"tok_http_1","payload":{"approvedBy":"boss"}}"#,
                ))
                .expect("req"),
        )
        .await
        .expect("dup resume");
    assert_eq!(dup_resume.status(), StatusCode::CONFLICT);
}

#[tokio::test]
async fn static_principal_layer_supports_single_tenant_embedding() {
    let state = PonyHttpState::new().with_turn_handler(Arc::new(EchoTurnHandler));
    let app = pony_http::router(state).layer(StaticPrincipalLayer::new(
        Principal::new("local", "cli-user").with_scope("*"),
    ));

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/turns")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"message":"ping"}"#))
                .expect("req"),
        )
        .await
        .expect("resp");
    assert_eq!(resp.status(), StatusCode::OK);
    let body = read_json(resp).await;
    assert_eq!(body["tenantId"], "local");
    assert_eq!(body["reply"], "echo:cli-user:ping");
}

#[tokio::test]
async fn workflow_http_fail_closed_missing_tenant_and_releases_failed_start_reservation() {
    let engine = build_approval_workflow();
    // Seed an unowned run directly via engine (no `_pony_tenant_id` metadata)
    engine
        .start(
            "wf_unowned_1",
            "request_approval",
            pony_workflow::WorkflowState::default(),
        )
        .await
        .expect("seed unowned");

    let state = PonyHttpState::new().with_workflow_engine("default", engine);
    let state_check = state.clone();
    let app = pony_http::router(state).layer(PrincipalHeaderLayer::new());

    // 1. Missing `_pony_tenant_id` metadata must fail-closed with 403
    let unowned_get = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/workflows/runs/wf_unowned_1")
                .header(HEADER_TENANT_ID, "tenant-a")
                .header(HEADER_SUBJECT, "alice")
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("get");
    assert_eq!(unowned_get.status(), StatusCode::FORBIDDEN);

    // 2. Failed start (unknown entryNode) must release run_id reservation
    let bad_start = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/workflows/runs")
                .header("content-type", "application/json")
                .header(HEADER_TENANT_ID, "tenant-a")
                .header(HEADER_SUBJECT, "alice")
                .body(Body::from(
                    r#"{"runId":"wf_retry_1","entryNode":"does_not_exist"}"#,
                ))
                .expect("req"),
        )
        .await
        .expect("bad start");
    assert_eq!(bad_start.status(), StatusCode::NOT_FOUND);

    // 3. In-memory run_owners reservation must be released on engine.start failure
    assert!(
        state_check.cached_run_owner("default", "wf_retry_1").is_none(),
        "failed start must not leave ghost reservation in run_owners"
    );
}
