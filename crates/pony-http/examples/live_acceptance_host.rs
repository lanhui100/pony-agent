//! 本机真实可运行业务宿主服务示例（Step 4 端到端验收用）。
//!
//! 演示外部业务系统如何用 `axum::Router::nest("/api/agent", pony_http::router(state))`
//! 挂载 `pony-http`，并接入 `SessionLogCheckpointStore` 持久化与 `BeforeNode` Hook 门禁。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use axum::routing::get;
use axum::{Json, Router};
use pony_http::{
    PonyHttpState, Principal, PrincipalHeaderLayer, StartTurnRequest, StartTurnResponse,
    TurnFuture, TurnHandler,
};
use pony_protocol::unified_hooks::{
    HookDecision, HookError, HookEvent, HookExecutor, HookFuture, HookPoint, HookTransport,
};
use pony_workflow::{
    FnNode, NodeOutcome, SessionLogCheckpointStore, StaticRoute, WorkflowConfig, WorkflowEngine,
};
use serde_json::{json, Value};

#[derive(Debug)]
struct LiveDemoTurnHandler;

impl TurnHandler for LiveDemoTurnHandler {
    fn handle_turn<'a>(
        &'a self,
        principal: &'a Principal,
        request: StartTurnRequest,
    ) -> TurnFuture<'a> {
        Box::pin(async move {
            let mut meta = BTreeMap::new();
            meta.insert(
                "recipe".to_string(),
                json!(request.recipe.as_deref().unwrap_or("headless_service")),
            );
            meta.insert(
                "hasImmutableSystemPrompt".to_string(),
                json!(request.system_prompt.is_some()),
            );
            Ok(StartTurnResponse {
                turn_id: request
                    .turn_id
                    .unwrap_or_else(|| "turn_live_001".to_string()),
                session_id: request
                    .session_id
                    .unwrap_or_else(|| "sess_live_001".to_string()),
                tenant_id: principal.tenant_id.clone(),
                reply: format!("[{}] {}", principal.subject, request.message),
                provider_id: request.provider_id,
                model_id: request.model_id,
                metadata: meta,
            })
        })
    }
}

#[derive(Debug)]
struct AmountLimitGateHook {
    transport: HookTransport,
}

impl AmountLimitGateHook {
    fn new() -> Self {
        Self {
            transport: HookTransport::InProcess,
        }
    }
}

impl HookExecutor for AmountLimitGateHook {
    fn id(&self) -> &str {
        "amount_limit_gate"
    }

    fn transport(&self) -> &HookTransport {
        &self.transport
    }

    fn supported_points(&self) -> &[HookPoint] {
        &[HookPoint::BeforeNode]
    }

    fn invoke<'a>(&'a self, event: &'a HookEvent) -> HookFuture<'a, Result<HookDecision, HookError>> {
        Box::pin(async move {
            let amount = event
                .payload
                .pointer("/state/data/amount")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            if amount > 10_000 {
                return Ok(HookDecision::Deny {
                    code: Some("amount_limit_exceeded".to_string()),
                    reason: format!("amount {amount} exceeds gate limit 10000"),
                });
            }
            Ok(HookDecision::Allow)
        })
    }
}

fn build_live_workflow(checkpoint_dir: PathBuf) -> Arc<WorkflowEngine> {
    let store = Arc::new(SessionLogCheckpointStore::new(
        checkpoint_dir,
        "live-acceptance",
    ));
    let mut engine = WorkflowEngine::new(WorkflowConfig {
        workflow_id: "live-approval".to_string(),
        ..WorkflowConfig::default()
    })
    .with_store(store);

    engine.register_hook(Arc::new(AmountLimitGateHook::new()));

    let _ = engine.register_node(Arc::new(FnNode::new("draft", |ctx| {
        Box::pin(async move {
            let amount = ctx
                .state
                .data
                .get("amount")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            Ok(NodeOutcome::Completed {
                output: json!({ "drafted": true, "amount": amount }),
            })
        })
    })));

    let _ = engine.register_node(Arc::new(FnNode::new("approve", |ctx| {
        Box::pin(async move {
            if let Some(resume) = ctx.resume_payload.clone() {
                return Ok(NodeOutcome::Completed {
                    output: json!({ "decision": resume }),
                });
            }
            Ok(NodeOutcome::Suspended {
                reason: "human_approval_required".to_string(),
                resume_token: "tok_live_approval".to_string(),
                payload: json!({ "stage": "approve" }),
            })
        })
    })));

    let _ = engine.register_node(Arc::new(FnNode::new("execute", |ctx| {
        Box::pin(async move {
            Ok(NodeOutcome::Completed {
                output: json!({
                    "executed": true,
                    "tenant": ctx.state.metadata.get("_pony_tenant_id"),
                }),
            })
        })
    })));

    engine.register_route("draft", Arc::new(StaticRoute::to("approve")));
    engine.register_route("approve", Arc::new(StaticRoute::to("execute")));
    Arc::new(engine)
}

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let mut bind_addr = "127.0.0.1:18923".to_string();
    let mut checkpoint_dir = std::env::temp_dir().join("pony_http_live_acceptance");

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--bind" => {
                if let Some(v) = args.next() {
                    bind_addr = v;
                }
            }
            "--checkpoint-dir" => {
                if let Some(v) = args.next() {
                    checkpoint_dir = PathBuf::from(v);
                }
            }
            _ => {}
        }
    }

    let engine = build_live_workflow(checkpoint_dir);
    let state = PonyHttpState::new()
        .with_service_info("live-business-host", "1.0.0")
        .with_turn_handler(Arc::new(LiveDemoTurnHandler))
        .with_workflow_engine("default", engine);

    let app = Router::new()
        .route(
            "/host/ping",
            get(|| async { Json(json!({ "host": "ok", "mounted": "/api/agent" })) }),
        )
        .nest("/api/agent", pony_http::router(state))
        .layer(PrincipalHeaderLayer::new());

    let listener = tokio::net::TcpListener::bind(&bind_addr)
        .await
        .expect("bind live acceptance host");
    println!("READY {bind_addr}");
    axum::serve(listener, app).await.expect("serve");
}
