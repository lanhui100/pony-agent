use std::sync::{Arc, Mutex};

use pony_tools::dispatcher::{
    DispatchContext, GovernedDispatcher, PermissionDecision, PermissionVerdict,
    ToolPolicyEvaluator,
};
use pony_tools::tool_runtime::{
    InvocationOrigin, PrimitiveToolHandler, PrimitiveToolHandlerRequest, SandboxAvailability,
    SandboxBackend, SandboxRequest, SystemClock, ToolDispatchRequest, ToolDispatcher,
};
use pony_tools::tools::{
    ToolCall, ToolDescriptor, ToolExecutionContext, ToolRegistrySnapshot,
    ToolRouter,
};
use serde_json::{json, Value};

#[derive(Clone, Default)]
struct RecordingSandboxBackend {
    recorded: Arc<Mutex<Vec<SandboxRequest>>>,
}

impl RecordingSandboxBackend {
    fn captured(&self) -> Vec<SandboxRequest> {
        self.recorded.lock().expect("lock recorded").clone()
    }
}

impl SandboxBackend for RecordingSandboxBackend {
    fn availability(&self) -> SandboxAvailability {
        SandboxAvailability::HostApprovedUnsandboxed
    }

    fn validate(&self, request: &SandboxRequest) -> Result<(), String> {
        self.recorded
            .lock()
            .expect("lock recorded")
            .push(request.clone());
        Ok(())
    }
}

struct NoopHandler;

impl PrimitiveToolHandler for NoopHandler {
    fn execute(
        &self,
        _request: &PrimitiveToolHandlerRequest,
    ) -> Result<Value, String> {
        Ok(json!({ "ok": true }))
    }
}

struct AllowAllPolicy;

impl ToolPolicyEvaluator for AllowAllPolicy {
    fn evaluate(
        &self,
        _descriptor: &ToolDescriptor,
        _origin: &InvocationOrigin,
        _arguments: &Value,
    ) -> PermissionDecision {
        PermissionDecision {
            verdict: PermissionVerdict::Allow,
            decision_source: "test_allow_all".to_string(),
            reason: None,
        }
    }
}

fn temp_workspace(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pony-sandbox-net-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create temp workspace");
    dir
}

#[test]
fn tool_router_run_propagates_sandbox_allow_network_flag() {
    let ws = temp_workspace("router-run");

    // allow_network = true
    let backend_allow = RecordingSandboxBackend::default();
    let router_allow = ToolRouter::with_workspace_root(ws.clone())
        .with_sandbox_backend(backend_allow.clone())
        .with_sandbox_allow_network(true);
    assert!(router_allow.sandbox_allow_network());

    let call = ToolCall {
        call_id: Some("call-allow".to_string()),
        name: "workspace_run_command".to_string(),
        arguments: json!({ "command": "echo ok" }),
        plan: None,
    };
    let result = router_allow.execute_with_context(&call, &ToolExecutionContext::default());
    assert_eq!(
        result.status,
        "ok",
        "expected ok result: {:?}",
        result.output
    );
    let captured_allow = backend_allow.captured();
    assert_eq!(captured_allow.len(), 1);
    assert!(
        captured_allow[0].allow_network,
        "ToolRouter::with_sandbox_allow_network(true) must propagate allow_network=true"
    );

    // allow_network = false
    let backend_deny = RecordingSandboxBackend::default();
    let router_deny = ToolRouter::with_workspace_root(ws.clone())
        .with_sandbox_backend(backend_deny.clone())
        .with_sandbox_allow_network(false);
    assert!(!router_deny.sandbox_allow_network());

    let result_deny = router_deny.execute_with_context(&call, &ToolExecutionContext::default());
    assert_eq!(
        result_deny.status,
        "ok",
        "expected ok result: {:?}",
        result_deny.output
    );
    let captured_deny = backend_deny.captured();
    assert_eq!(captured_deny.len(), 1);
    assert!(
        !captured_deny[0].allow_network,
        "ToolRouter::with_sandbox_allow_network(false) must propagate allow_network=false"
    );

    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn governed_dispatcher_preflight_propagates_sandbox_allow_network_flag() {
    let ws = temp_workspace("dispatcher-preflight");
    let registry = Arc::new(ToolRegistrySnapshot::builtin().expect("builtin registry"));
    let run_descriptor_id = registry
        .descriptors
        .iter()
        .find(|d| d.identity.primitive_name == "workspace_run_command")
        .expect("workspace_run_command descriptor")
        .identity
        .descriptor_id
        .clone();
    let dispatcher = GovernedDispatcher::new(registry, Arc::new(SystemClock));
    dispatcher.register_handler(run_descriptor_id.clone(), Arc::new(NoopHandler));
    dispatcher.register_policy_evaluator(Arc::new(AllowAllPolicy));
    let backend = Arc::new(RecordingSandboxBackend::default());
    dispatcher.register_sandbox_backend(backend.clone());
    dispatcher.set_default_context(DispatchContext {
        workspace_root: Some(ws.display().to_string()),
        ..Default::default()
    });

    let make_req = |id: &str| ToolDispatchRequest {
        call_id: id.to_string(),
        descriptor_id: run_descriptor_id.clone(),
        arguments: json!({ "command": "echo hi", "description": "test sandbox" }),
        origin: InvocationOrigin::Host,
    };

    // Default is true
    let _ = dispatcher.dispatch(make_req("call-1"));
    let first = backend.captured();
    assert_eq!(first.len(), 1);
    assert!(first[0].allow_network);

    // Explicitly set false
    dispatcher.set_sandbox_allow_network(false);
    let _ = dispatcher.dispatch(make_req("call-2"));
    let second = backend.captured();
    assert_eq!(second.len(), 2);
    assert!(!second[1].allow_network);

    let _ = std::fs::remove_dir_all(&ws);
}
