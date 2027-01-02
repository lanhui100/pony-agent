use super::*;
use pony_protocol::budget::DispatchBudgetConfig;
use crate::child_dispatch::ChildDispatchRequest;
use crate::tool_runtime::FakeClock;
use crate::tools::{
    ToolDescriptorSource, ToolDisplayMetadata, ToolExecutionPolicy, ToolHandlerProvenance,
    ToolIdentity, ToolPermissionDeclaration, ToolPermissionScope, ToolProvider,
    ToolProviderError,
};
use serde_json::json;

// ── helpers ──────────────────────────────────────────────────────────────────────────────

fn descriptor(
    id: &str,
    kind: ToolKind,
    exposure: ToolExposure,
) -> ToolDescriptor {
    descriptor_with_declaration(id, kind, exposure, ToolPermissionDeclaration::default())
}

fn descriptor_with_declaration(
    id: &str,
    kind: ToolKind,
    exposure: ToolExposure,
    declaration: ToolPermissionDeclaration,
) -> ToolDescriptor {
    ToolDescriptor {
        identity: ToolIdentity {
            descriptor_id: id.to_string(),
            model_name: id.to_string(),
            canonical_name: id.to_string(),
            primitive_name: id.to_string(),
            source: ToolDescriptorSource::Builtin,
        },
        aliases: vec![id.to_string(), format!("alias:{id}")],
        description: String::new(),
        input_schema: json!({
            "type": "object",
            "properties": { "text": { "type": "string" } },
            "required": ["text"],
            "additionalProperties": false,
        }),
        kind,
        exposure,
        permission_declaration: declaration,
        execution_policy: ToolExecutionPolicy::default(),
        display_metadata: ToolDisplayMetadata::default(),
        handler_provenance: ToolHandlerProvenance {
            handler_kind: "test".to_string(),
            source_id: "builtin-tools".to_string(),
        },
        source_revision: "test-v1".to_string(),
        composed_descriptor_ids: Vec::new(),
    }
}

fn registry(descriptors: Vec<ToolDescriptor>) -> Arc<ToolRegistrySnapshot> {
    Arc::new(
        ToolRegistrySnapshot::from_descriptors("test-snapshot-1", descriptors)
            .expect("test registry must build"),
    )
}

fn dispatcher_for(registry: Arc<ToolRegistrySnapshot>) -> GovernedDispatcher {
    GovernedDispatcher::new(registry, Arc::new(FakeClock::new(1_000)))
}

fn echo_handler() -> Arc<dyn PrimitiveToolHandler> {
    #[derive(Clone)]
    struct Echo;
    impl PrimitiveToolHandler for Echo {
        fn execute(&self, request: &PrimitiveToolHandlerRequest) -> Result<Value, String> {
            Ok(request.arguments.clone())
        }
    }
    Arc::new(Echo)
}

fn dispatch(
    dispatcher: &GovernedDispatcher,
    origin: InvocationOrigin,
    descriptor_id: &str,
    call_id: &str,
    arguments: Value,
) -> ToolOutcome {
    dispatcher.dispatch(ToolDispatchRequest {
        origin,
        descriptor_id: descriptor_id.to_string(),
        call_id: call_id.to_string(),
        arguments,
    })
}

fn error_code(outcome: &ToolOutcome) -> Option<String> {
    outcome
        .result
        .as_ref()
        .and_then(|result| serde_json::from_str::<Value>(&result.output).ok())
        .and_then(|value| {
            value
                .get("error")
                .and_then(|error| error.get("code"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
}

fn approval_required_declaration() -> ToolPermissionDeclaration {

    ToolPermissionDeclaration {
        requires_approval: true,
        ..Default::default()
    }
}

// ── origin authorization + exposure ──────────────────────────────────────────────────────

#[test]
fn model_origin_cannot_call_internal_descriptor() {
    let registry = registry(vec![descriptor(
        "builtin:secret",
        ToolKind::Read,
        ToolExposure::Internal,
    )]);
    let dispatcher = dispatcher_for(registry);
    let outcome = dispatch(
        &dispatcher,
        InvocationOrigin::Model,
        "builtin:secret",
        "call-1",
        json!({ "text": "x" }),
    );
    assert_eq!(
        outcome.execution_status,
        ToolExecutionStatus::Error
    );
    assert_eq!(error_code(&outcome).as_deref(), Some("origin_not_authorized"));
}

#[test]
fn model_origin_cannot_call_deferred_descriptor_without_elevation() {
    let registry = registry(vec![descriptor(
        "builtin:deferred_tool",
        ToolKind::Read,
        ToolExposure::Deferred,
    )]);
    let dispatcher = dispatcher_for(registry);
    let outcome = dispatch(
        &dispatcher,
        InvocationOrigin::Model,
        "builtin:deferred_tool",
        "call-1",
        json!({ "text": "x" }),
    );
    assert_eq!(error_code(&outcome).as_deref(), Some("origin_not_authorized"));
}

#[test]
fn host_origin_can_reach_internal_descriptor() {
    let registry = registry(vec![descriptor(
        "builtin:secret",
        ToolKind::Read,
        ToolExposure::Internal,
    )]);
    let dispatcher = dispatcher_for(registry);
    dispatcher.register_handler("builtin:secret", echo_handler());
    let outcome = dispatch(
        &dispatcher,
        InvocationOrigin::Host,
        "builtin:secret",
        "call-1",
        json!({ "text": "x" }),
    );
    assert_eq!(outcome.execution_status, ToolExecutionStatus::Ok);
}

#[test]
fn bare_child_origin_is_rejected_without_a_child_dispatch_context() {
    let registry = registry(vec![descriptor(
        "builtin:read",
        ToolKind::Read,
        ToolExposure::ModelVisible,
    )]);
    let dispatcher = dispatcher_for(registry);
    let outcome = dispatch(
        &dispatcher,
        InvocationOrigin::Child,
        "builtin:read",
        "call-1",
        json!({ "text": "x" }),
    );
    assert_eq!(error_code(&outcome).as_deref(), Some("origin_not_authorized"));
}

#[test]
fn descriptor_resolves_by_alias_and_by_canonical_descriptor_id() {
    let registry = registry(vec![descriptor(
        "builtin:echo",
        ToolKind::Read,
        ToolExposure::ModelVisible,
    )]);
    let dispatcher = dispatcher_for(registry);
    dispatcher.register_handler("builtin:echo", echo_handler());

    // Alias resolution.
    let by_alias = dispatch(
        &dispatcher,
        InvocationOrigin::Model,
        "alias:builtin:echo",
        "call-1",
        json!({ "text": "x" }),
    );
    assert_eq!(by_alias.execution_status, ToolExecutionStatus::Ok);

    // Canonical descriptor-id resolution (registry aliases do not contain `builtin:`).
    let by_id = dispatch(
        &dispatcher,
        InvocationOrigin::Model,
        "builtin:echo",
        "call-2",
        json!({ "text": "x" }),
    );
    assert_eq!(by_id.execution_status, ToolExecutionStatus::Ok);
}

// ── validation + hooks ───────────────────────────────────────────────────────────────────

#[test]
fn schema_validation_rejects_missing_required_argument() {
    let registry = registry(vec![descriptor(
        "builtin:echo",
        ToolKind::Read,
        ToolExposure::ModelVisible,
    )]);
    let dispatcher = dispatcher_for(registry);
    dispatcher.register_handler("builtin:echo", echo_handler());
    let outcome = dispatch(
        &dispatcher,
        InvocationOrigin::Model,
        "builtin:echo",
        "call-1",
        json!({}),
    );
    assert_eq!(error_code(&outcome).as_deref(), Some("invalid_arguments"));
}

#[test]
fn pre_dispatch_hook_rewrites_arguments_before_the_handler() {
    struct UpperHook;
    impl PreDispatchHook for UpperHook {
        fn rewrite(
            &self,
            _descriptor_id: &str,
            _origin: &InvocationOrigin,
            _call_id: &str,
            mut arguments: Value,
        ) -> Result<Value, String> {
            if let Some(text) = arguments
                .get_mut("text")
                .and_then(|value| value.as_str())
            {
                arguments["text"] = Value::String(text.to_uppercase());
            }
            Ok(arguments)
        }
    }

    let registry = registry(vec![descriptor(
        "builtin:echo",
        ToolKind::Read,
        ToolExposure::ModelVisible,
    )]);
    let dispatcher = dispatcher_for(registry);
    dispatcher.register_handler("builtin:echo", echo_handler());
    dispatcher.register_pre_dispatch_hook(Arc::new(UpperHook));
    let outcome = dispatch(
        &dispatcher,
        InvocationOrigin::Model,
        "builtin:echo",
        "call-1",
        json!({ "text": "hello" }),
    );
    assert_eq!(outcome.execution_status, ToolExecutionStatus::Ok);
    assert!(
        outcome
            .result
            .as_ref()
            .map(|result| result.output.contains("HELLO"))
            .unwrap_or(false),
        "handler must receive the rewritten (uppercased) arguments"
    );
}

#[test]
fn pre_dispatch_hook_producing_invalid_arguments_is_revalidated() {
    struct StripTextHook;
    impl PreDispatchHook for StripTextHook {
        fn rewrite(
            &self,
            _descriptor_id: &str,
            _origin: &InvocationOrigin,
            _call_id: &str,
            mut arguments: Value,
        ) -> Result<Value, String> {
            if let Some(object) = arguments.as_object_mut() {
                object.remove("text");
            }
            Ok(arguments)
        }
    }

    let registry = registry(vec![descriptor(
        "builtin:echo",
        ToolKind::Read,
        ToolExposure::ModelVisible,
    )]);
    let dispatcher = dispatcher_for(registry);
    dispatcher.register_handler("builtin:echo", echo_handler());
    dispatcher.register_pre_dispatch_hook(Arc::new(StripTextHook));
    let outcome = dispatch(
        &dispatcher,
        InvocationOrigin::Model,
        "builtin:echo",
        "call-1",
        json!({ "text": "hello" }),
    );
    assert_eq!(error_code(&outcome).as_deref(), Some("invalid_arguments"));
}

// ── permission decisions ────────────────────────────────────────────────────────────────

#[test]
fn custom_policy_evaluator_can_deny_an_invocation() {
    struct DenyAll;
    impl ToolPolicyEvaluator for DenyAll {
        fn evaluate(
            &self,
            _descriptor: &ToolDescriptor,
            _origin: &InvocationOrigin,
            _final_arguments: &Value,
        ) -> PermissionDecision {
            PermissionDecision {
                verdict: PermissionVerdict::Deny,
                decision_source: "test-denier".to_string(),
                reason: Some("policy says no".to_string()),
            }
        }
    }

    let registry = registry(vec![descriptor(
        "builtin:echo",
        ToolKind::Read,
        ToolExposure::ModelVisible,
    )]);
    let dispatcher = dispatcher_for(registry);
    dispatcher.register_handler("builtin:echo", echo_handler());
    dispatcher.register_policy_evaluator(Arc::new(DenyAll));
    let outcome = dispatch(
        &dispatcher,
        InvocationOrigin::Model,
        "builtin:echo",
        "call-1",
        json!({ "text": "x" }),
    );
    assert_eq!(error_code(&outcome).as_deref(), Some("permission_denied"));
}

#[test]
fn approval_required_persists_a_pending_request_bound_to_invocation_facts() {
    let registry = registry(vec![descriptor_with_declaration(
        "builtin:approve_me",
        ToolKind::Write,
        ToolExposure::ModelVisible,
        approval_required_declaration(),
    )]);
    let dispatcher = dispatcher_for(registry);
    let context = DispatchContext {
        session_id: Some("session-1".to_string()),
        run_id: Some("run-1".to_string()),
        turn_id: Some("turn-1".to_string()),
        ..Default::default()
    };
    let outcome = dispatcher.dispatch_governed(
        ToolDispatchRequest {
            origin: InvocationOrigin::Model,
            descriptor_id: "builtin:approve_me".to_string(),
            call_id: "call-1".to_string(),
            arguments: json!({ "text": "x" }),
        },
        &context,
    );
    assert_eq!(outcome.execution_status, ToolExecutionStatus::Ok);
    let control = outcome
        .control_outcome
        .expect("approval-required dispatch returns a control outcome");
    assert_eq!(control.kind, ToolControlKind::ApprovalRequired);

    let requests = dispatcher.pending_requests();
    assert_eq!(requests.len(), 1);
    let pending = &requests[0];
    assert_eq!(pending.request_id, control.request_id);
    assert_eq!(pending.session_id.as_deref(), Some("session-1"));
    assert_eq!(pending.turn_id, "turn-1");
    assert_eq!(pending.call_id, "call-1");
    assert_eq!(pending.descriptor_snapshot_id, "test-snapshot-1");
    assert_eq!(pending.descriptor_id, "builtin:approve_me");
    assert!(!pending.final_args_digest.is_empty());
    assert!(!pending.policy_digest.is_empty());
    assert_eq!(pending.version, 1);
    assert_eq!(pending.state, PendingControlRequestState::Pending);
}

#[test]
fn host_mediated_descriptor_maps_to_waiting_host_control_outcome() {
    let declaration = ToolPermissionDeclaration {
        host_mediated: true,
        ..Default::default()
    };
    let registry = registry(vec![descriptor_with_declaration(
        "builtin:host_mediated",
        ToolKind::Interactive,
        ToolExposure::ModelVisible,
        declaration,
    )]);
    let dispatcher = dispatcher_for(registry);
    let outcome = dispatch(
        &dispatcher,
        InvocationOrigin::Model,
        "builtin:host_mediated",
        "call-1",
        json!({ "text": "x" }),
    );
    let control = outcome
        .control_outcome
        .expect("host-mediated dispatch returns a control outcome");
    assert_eq!(control.kind, ToolControlKind::WaitingHost);
}

#[test]
fn no_interactive_host_fails_closed_without_persisting() {
    let registry = registry(vec![descriptor_with_declaration(
        "builtin:approve_me",
        ToolKind::Write,
        ToolExposure::ModelVisible,
        approval_required_declaration(),
    )]);
    let dispatcher = dispatcher_for(registry);
    let context = DispatchContext {
        session_id: Some("session-1".to_string()),
        host_control_available: false,
        ..Default::default()
    };
    let outcome = dispatcher.dispatch_governed(
        ToolDispatchRequest {
            origin: InvocationOrigin::Model,
            descriptor_id: "builtin:approve_me".to_string(),
            call_id: "call-1".to_string(),
            arguments: json!({ "text": "x" }),
        },
        &context,
    );
    assert_eq!(error_code(&outcome).as_deref(), Some("interaction_unavailable"));
    assert!(dispatcher.pending_requests().is_empty());
}

// ── control-request consumption (CAS) ────────────────────────────────────────────────────

fn approval_request(dispatcher: &GovernedDispatcher) -> (String, PendingControlRequest) {
    let context = DispatchContext {
        session_id: Some("session-1".to_string()),
        ..Default::default()
    };
    let outcome = dispatcher.dispatch_governed(
        ToolDispatchRequest {
            origin: InvocationOrigin::Model,
            descriptor_id: "builtin:approve_me".to_string(),
            call_id: "call-1".to_string(),
            arguments: json!({ "text": "x" }),
        },
        &context,
    );
    let request_id = outcome
        .control_outcome
        .expect("approval outcome")
        .request_id;
    let pending = dispatcher
        .pending_request(&request_id)
        .expect("persisted pending request");
    (request_id, pending)
}

fn valid_authorization(pending: &PendingControlRequest) -> ControlRequestAuthorization {
    ControlRequestAuthorization {
        session_id: pending.session_id.clone(),
        expected_version: pending.version,
        nonce: pending.nonce.clone(),
        expected_descriptor_snapshot_id: Some(pending.descriptor_snapshot_id.clone()),
        expected_descriptor_id: Some(pending.descriptor_id.clone()),
        expected_final_args_digest: Some(pending.final_args_digest.clone()),
        expected_policy_digest: Some(pending.policy_digest.clone()),
        answer: None,
    }
}

#[test]
fn approval_consumes_once_and_rejects_replay() {
    let registry = registry(vec![descriptor_with_declaration(
        "builtin:approve_me",
        ToolKind::Write,
        ToolExposure::ModelVisible,
        approval_required_declaration(),
    )]);
    let dispatcher = dispatcher_for(registry);
    let (request_id, pending) = approval_request(&dispatcher);
    let authorization = valid_authorization(&pending);

    let consumed = dispatcher
        .approve_control_request(&request_id, &authorization)
        .expect("first approval consumes the request");
    assert_eq!(consumed.request.state, PendingControlRequestState::Consumed);
    assert_eq!(
        dispatcher.pending_request(&request_id).expect("stored").state,
        PendingControlRequestState::Consumed
    );

    assert!(
        dispatcher
            .approve_control_request(&request_id, &authorization)
            .is_err(),
        "replaying the same authorization must be rejected"
    );
}

#[test]
fn control_request_rejects_wrong_session_version_and_nonce_but_ignores_legacy_expiry() {
    let registry = registry(vec![descriptor_with_declaration(
        "builtin:approve_me",
        ToolKind::Write,
        ToolExposure::ModelVisible,
        approval_required_declaration(),
    )]);
    let clock = Arc::new(FakeClock::new(1_000));
    let dispatcher = GovernedDispatcher::new(registry, Arc::clone(&clock) as Arc<dyn RuntimeClock>);
    let (request_id, pending) = approval_request(&dispatcher);

    let wrong_session = {
        let mut authorization = valid_authorization(&pending);
        authorization.session_id = Some("session-2".to_string());
        authorization
    };
    assert!(dispatcher.approve_control_request(&request_id, &wrong_session).is_err());

    let wrong_version = {
        let mut authorization = valid_authorization(&pending);
        authorization.expected_version = pending.version + 1;
        authorization
    };
    assert!(dispatcher.approve_control_request(&request_id, &wrong_version).is_err());

    let wrong_nonce = {
        let mut authorization = valid_authorization(&pending);
        authorization.nonce = "wrong-nonce".to_string();
        authorization
    };
    assert!(dispatcher.approve_control_request(&request_id, &wrong_nonce).is_err());

    // Legacy wall clock is retired: advancing the clock past `expires_at_ms` neither expires
    // the request nor blocks a valid approval — it is still Pending and consumable.
    clock.set_now_ms(pending.expires_at_ms + 1);
    assert_eq!(
        dispatcher.expire_control_requests(pending.expires_at_ms + 1),
        0,
        "expire_control_requests must never reclaim a pending approval by wall clock"
    );
    assert_eq!(
        dispatcher.pending_request(&request_id).expect("stored").state,
        PendingControlRequestState::Pending
    );
    let consumed = dispatcher
        .approve_control_request(&request_id, &valid_authorization(&pending))
        .expect("an approval must stay consumable past its legacy deadline");
    assert_eq!(consumed.request.state, PendingControlRequestState::Consumed);
}

#[test]
fn interaction_answer_on_approval_request_is_kind_rejected() {
    let registry = registry(vec![descriptor_with_declaration(
        "builtin:approve_me",
        ToolKind::Write,
        ToolExposure::ModelVisible,
        approval_required_declaration(),
    )]);
    let dispatcher = dispatcher_for(registry);
    let (request_id, pending) = approval_request(&dispatcher);
    let authorization = valid_authorization(&pending);
    assert!(
        dispatcher
            .answer_control_request(&request_id, &authorization)
            .is_err(),
        "answering (Interaction kind) must be rejected for an Approval request"
    );
}

#[test]
fn cancel_control_request_transitions_state_and_cannot_be_replayed() {
    let registry = registry(vec![descriptor_with_declaration(
        "builtin:approve_me",
        ToolKind::Write,
        ToolExposure::ModelVisible,
        approval_required_declaration(),
    )]);
    let dispatcher = dispatcher_for(registry);
    let (request_id, pending) = approval_request(&dispatcher);
    let authorization = valid_authorization(&pending);
    let consumed = dispatcher
        .cancel_control_request(&request_id, &authorization)
        .expect("cancel consumes the request");
    assert_eq!(consumed.request.state, PendingControlRequestState::Cancelled);
    assert!(dispatcher.cancel_control_request(&request_id, &authorization).is_err());
}

#[test]
fn control_request_rejects_final_args_digest_mismatch() {
    let registry = registry(vec![descriptor_with_declaration(
        "builtin:approve_me",
        ToolKind::Write,
        ToolExposure::ModelVisible,
        approval_required_declaration(),
    )]);
    let dispatcher = dispatcher_for(registry);
    let (request_id, pending) = approval_request(&dispatcher);
    let mut authorization = valid_authorization(&pending);
    authorization.expected_final_args_digest = Some("different-digest".to_string());
    assert!(
        dispatcher.approve_control_request(&request_id, &authorization).is_err(),
        "a resumed call whose arguments no longer match the approved digest must fail closed"
    );

    let mut policy_mismatch = valid_authorization(&pending);
    policy_mismatch.expected_policy_digest = Some("different-policy".to_string());
    assert!(
        dispatcher.approve_control_request(&request_id, &policy_mismatch).is_err(),
        "policy digest mismatch must fail closed"
    );
}

// ── lifecycle observability ──────────────────────────────────────────────────────────────

#[test]
fn lifecycle_observer_receives_exactly_one_record_per_top_level_dispatch() {
    struct RecordingObserver(Mutex<Vec<DispatchLifecycleRecord>>);
    impl DispatchLifecycleObserver for RecordingObserver {
        fn record(&self, event: &DispatchLifecycleRecord) {
            self.0.lock().expect("observer lock poisoned").push(event.clone());
        }
    }

    let registry = registry(vec![descriptor(
        "builtin:echo",
        ToolKind::Read,
        ToolExposure::ModelVisible,
    )]);
    let dispatcher = dispatcher_for(registry);
    dispatcher.register_handler("builtin:echo", echo_handler());
    let observer = Arc::new(RecordingObserver(Mutex::new(Vec::new())));
    dispatcher.register_lifecycle_observer(Arc::clone(&observer) as Arc<dyn DispatchLifecycleObserver>);

    let outcome = dispatch(
        &dispatcher,
        InvocationOrigin::Model,
        "builtin:echo",
        "call-1",
        json!({ "text": "x" }),
    );
    assert_eq!(outcome.execution_status, ToolExecutionStatus::Ok);

    let records = observer.0.lock().expect("observer lock poisoned");
    assert_eq!(records.len(), 1, "exactly one lifecycle record per top-level dispatch");
    assert_eq!(records[0].descriptor_id, "builtin:echo");
    assert_eq!(records[0].call_id, "call-1");
    assert_eq!(records[0].depth, 0);
    assert_eq!(records[0].phase, DispatchLifecyclePhase::Completed);
    assert_eq!(records[0].decision_source.as_deref(), Some("descriptor_declaration"));
}

// ── composite / child dispatch ───────────────────────────────────────────────────────────

struct DelegatingComposite {
    child: String,
}

impl CompositeToolHandler for DelegatingComposite {
    fn execute(
        &self,
        _request: &CompositeToolHandlerRequest,
        children: &ChildDispatch,
    ) -> Result<Value, String> {
        let outcome = children.dispatch(ChildDispatchRequest {
            descriptor_id: self.child.clone(),
            call_id: "child-1".to_string(),
            arguments: json!({ "text": "child" }),
        })?;
        Ok(json!({
            "status": outcome.execution_status.as_legacy_status(),
            "code": outcome
                .result
                .as_ref()
                .and_then(|result| serde_json::from_str::<Value>(&result.output).ok())
                .and_then(|value| {
                    value
                        .get("error")
                        .and_then(|error| error.get("code"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                }),
        }))
    }
}

#[test]
fn composite_child_rejects_self_recursion() {
    let registry = registry(vec![descriptor(
        "builtin:composite",
        ToolKind::Composite,
        ToolExposure::ModelVisible,
    )]);
    let dispatcher = dispatcher_for(registry);
    dispatcher.register_composite_handler_with_authority(
        "builtin:composite",
        vec!["builtin:composite".to_string()],
        Arc::new(DelegatingComposite {
            child: "builtin:composite".to_string(),
        }),
    );
    let outcome = dispatch(
        &dispatcher,
        InvocationOrigin::Model,
        "builtin:composite",
        "call-1",
        json!({ "text": "x" }),
    );
    assert_eq!(outcome.execution_status, ToolExecutionStatus::Ok);
    let payload: Value = outcome
        .result
        .and_then(|result| serde_json::from_str(&result.output).ok())
        .expect("composite result json");
    assert_eq!(payload["status"], "error");
    // The parent composite is always present in its own dispatch lineage, so self-recursion
    // is folded into the lineage cycle check before the dedicated self-recursion branch.
    assert_eq!(payload["code"], "child_cycle");
}

#[test]
fn composite_child_within_allowed_authority_executes() {
    let registry = registry(vec![
        descriptor("builtin:composite", ToolKind::Composite, ToolExposure::ModelVisible),
        descriptor("builtin:leaf", ToolKind::Read, ToolExposure::Internal),
    ]);
    let dispatcher = dispatcher_for(registry);
    // Authority allows only `builtin:leaf`; the handler dispatches `builtin:leaf`.
    dispatcher.register_composite_handler_with_authority(
        "builtin:composite",
        vec!["builtin:leaf".to_string()],
        Arc::new(DelegatingComposite {
            child: "builtin:leaf".to_string(),
        }),
    );
    dispatcher.register_handler("builtin:leaf", echo_handler());
    let outcome = dispatch(
        &dispatcher,
        InvocationOrigin::Model,
        "builtin:composite",
        "call-1",
        json!({ "text": "x" }),
    );
    assert_eq!(outcome.execution_status, ToolExecutionStatus::Ok);
    let payload: Value = outcome
        .result
        .and_then(|result| serde_json::from_str(&result.output).ok())
        .expect("composite result json");
    assert_eq!(payload["status"], "ok");
    assert_eq!(payload["code"], Value::Null);
}

#[test]
fn composite_child_rejects_descriptor_outside_allowed_authority() {
    let registry = registry(vec![
        descriptor("builtin:composite", ToolKind::Composite, ToolExposure::ModelVisible),
        descriptor("builtin:leaf", ToolKind::Read, ToolExposure::Internal),
        descriptor("builtin:other", ToolKind::Read, ToolExposure::Internal),
    ]);
    let dispatcher = dispatcher_for(registry);
    // Authority allows only `builtin:leaf`, but the handler dispatches `builtin:other`.
    dispatcher.register_composite_handler_with_authority(
        "builtin:composite",
        vec!["builtin:leaf".to_string()],
        Arc::new(DelegatingComposite {
            child: "builtin:other".to_string(),
        }),
    );
    dispatcher.register_handler("builtin:other", echo_handler());
    let outcome = dispatch(
        &dispatcher,
        InvocationOrigin::Model,
        "builtin:composite",
        "call-1",
        json!({ "text": "x" }),
    );
    assert_eq!(outcome.execution_status, ToolExecutionStatus::Ok);
    let payload: Value = outcome
        .result
        .and_then(|result| serde_json::from_str(&result.output).ok())
        .expect("composite result json");
    assert_eq!(payload["status"], "error");
    assert_eq!(payload["code"], "child_not_allowed");
}

#[test]
fn child_dispatch_enforces_max_depth() {
    let registry = registry(vec![
        descriptor("builtin:composite", ToolKind::Composite, ToolExposure::ModelVisible),
        descriptor("builtin:leaf", ToolKind::Read, ToolExposure::Internal),
    ]);
    let dispatcher = dispatcher_for(registry);
    dispatcher.set_budget_config(DispatchBudgetConfig {
        max_composite_depth: 0,
        ..Default::default()
    });
    dispatcher.register_composite_handler_with_authority(
        "builtin:composite",
        vec!["builtin:leaf".to_string()],
        Arc::new(DelegatingComposite {
            child: "builtin:leaf".to_string(),
        }),
    );
    dispatcher.register_handler("builtin:leaf", echo_handler());
    let outcome = dispatch(
        &dispatcher,
        InvocationOrigin::Model,
        "builtin:composite",
        "call-1",
        json!({ "text": "x" }),
    );
    let payload: Value = outcome
        .result
        .and_then(|result| serde_json::from_str(&result.output).ok())
        .expect("composite result json");
    assert_eq!(payload["status"], "error");
    assert_eq!(payload["code"], "child_depth_exceeded");
}

#[test]
fn child_dispatch_cycle_is_rejected_across_two_composites() {
    struct DispatchOther {
        child: String,
    }
    impl CompositeToolHandler for DispatchOther {
        fn execute(
            &self,
            _request: &CompositeToolHandlerRequest,
            children: &ChildDispatch,
        ) -> Result<Value, String> {
            children
                .dispatch(ChildDispatchRequest {
                    descriptor_id: self.child.clone(),
                    call_id: "child-1".to_string(),
                    arguments: json!({}),
                })
                .map(|outcome| {
                    json!({ "status": outcome.execution_status.as_legacy_status() })
                })
        }
    }

    let registry = registry(vec![
        descriptor("builtin:a", ToolKind::Composite, ToolExposure::ModelVisible),
        descriptor("builtin:b", ToolKind::Composite, ToolExposure::ModelVisible),
    ]);
    let dispatcher = dispatcher_for(registry);
    dispatcher.register_composite_handler_with_authority(
        "builtin:a",
        vec!["builtin:b".to_string()],
        Arc::new(DispatchOther { child: "builtin:b".to_string() }),
    );
    dispatcher.register_composite_handler_with_authority(
        "builtin:b",
        vec!["builtin:a".to_string()],
        Arc::new(DispatchOther { child: "builtin:a".to_string() }),
    );
    let outcome = dispatch(
        &dispatcher,
        InvocationOrigin::Model,
        "builtin:a",
        "call-1",
        json!({ "text": "x" }),
    );
    // A -> B -> A is a lineage cycle; the final A child fails closed.
    let payload: Value = outcome
        .result
        .and_then(|result| serde_json::from_str(&result.output).ok())
        .expect("composite result json");
    assert_eq!(payload["status"], "error");
}

#[test]
fn child_budget_exhaustion_fails_closed() {
    struct ManyChildren {
        count: u64,
    }
    impl CompositeToolHandler for ManyChildren {
        fn execute(
            &self,
            _request: &CompositeToolHandlerRequest,
            children: &ChildDispatch,
        ) -> Result<Value, String> {
            let mut results = Vec::new();
            for index in 0..self.count {
                let outcome = children.dispatch(ChildDispatchRequest {
                    descriptor_id: "builtin:leaf".to_string(),
                    call_id: format!("child-{index}"),
                    arguments: json!({ "text": "child" }),
                })?;
                results.push(outcome.execution_status.as_legacy_status().to_string());
            }
            Ok(json!({ "results": results }))
        }
    }

    let registry = registry(vec![
        descriptor("builtin:composite", ToolKind::Composite, ToolExposure::ModelVisible),
        descriptor("builtin:leaf", ToolKind::Read, ToolExposure::Internal),
    ]);
    let dispatcher = dispatcher_for(registry);
    dispatcher.set_budget_config(DispatchBudgetConfig {
        max_composite_calls: 1,
        ..Default::default()
    });
    dispatcher.register_composite_handler_with_authority(
        "builtin:composite",
        vec!["builtin:leaf".to_string()],
        Arc::new(ManyChildren { count: 2 }),
    );
    dispatcher.register_handler("builtin:leaf", echo_handler());
    let outcome = dispatch(
        &dispatcher,
        InvocationOrigin::Model,
        "builtin:composite",
        "call-1",
        json!({ "text": "x" }),
    );
    let payload: Value = outcome
        .result
        .and_then(|result| serde_json::from_str(&result.output).ok())
        .expect("composite result json");
    let results = payload["results"].as_array().expect("results array");
    assert_eq!(results[0], "ok");
    assert_eq!(results[1], "error");
}

#[test]
fn child_cancellation_fails_closed_as_cancelled() {
    struct CancelThenDispatch;
    impl CompositeToolHandler for CancelThenDispatch {
        fn execute(
            &self,
            _request: &CompositeToolHandlerRequest,
            children: &ChildDispatch,
        ) -> Result<Value, String> {
            children.cancel();
            let outcome = children.dispatch(ChildDispatchRequest {
                descriptor_id: "builtin:leaf".to_string(),
                call_id: "child-1".to_string(),
                arguments: json!({ "text": "child" }),
            })?;
            Ok(json!({
                "status": outcome.execution_status.as_legacy_status(),
            }))
        }
    }

    let registry = registry(vec![
        descriptor("builtin:composite", ToolKind::Composite, ToolExposure::ModelVisible),
        descriptor("builtin:leaf", ToolKind::Read, ToolExposure::Internal),
    ]);
    let dispatcher = dispatcher_for(registry);
    dispatcher.register_composite_handler_with_authority(
        "builtin:composite",
        vec!["builtin:leaf".to_string()],
        Arc::new(CancelThenDispatch),
    );
    dispatcher.register_handler("builtin:leaf", echo_handler());
    let outcome = dispatch(
        &dispatcher,
        InvocationOrigin::Model,
        "builtin:composite",
        "call-1",
        json!({ "text": "x" }),
    );
    let payload: Value = outcome
        .result
        .and_then(|result| serde_json::from_str(&result.output).ok())
        .expect("composite result json");
    assert_eq!(payload["status"], "aborted");
}

#[test]
fn dispatch_many_stops_unstarted_siblings_after_a_pending_control_child() {
    struct BatchWithApproval;
    impl CompositeToolHandler for BatchWithApproval {
        fn execute(
            &self,
            _request: &CompositeToolHandlerRequest,
            children: &ChildDispatch,
        ) -> Result<Value, String> {
            let results = children.dispatch_many(vec![
                ChildDispatchRequest {
                    descriptor_id: "builtin:approve_me".to_string(),
                    call_id: "child-0".to_string(),
                    arguments: json!({ "text": "approve" }),
                },
                ChildDispatchRequest {
                    descriptor_id: "builtin:leaf".to_string(),
                    call_id: "child-1".to_string(),
                    arguments: json!({ "text": "leaf" }),
                },
            ])?;
            Ok(json!({
                "started": results.iter().map(|result| result.started).collect::<Vec<_>>(),
                "statuses": results.iter().map(|result| result.outcome.execution_status.as_legacy_status()).collect::<Vec<_>>(),
            }))
        }
    }

    let approval = ToolPermissionDeclaration {
        requires_approval: true,
        ..Default::default()
    };
    let registry = registry(vec![
        descriptor_with_declaration(
            "builtin:approve_me",
            ToolKind::Write,
            ToolExposure::ModelVisible,
            approval,
        ),
        descriptor("builtin:composite", ToolKind::Composite, ToolExposure::ModelVisible),
        descriptor("builtin:leaf", ToolKind::Read, ToolExposure::Internal),
    ]);
    let dispatcher = dispatcher_for(registry);
    dispatcher.register_composite_handler_with_authority(
        "builtin:composite",
        vec!["builtin:approve_me".to_string(), "builtin:leaf".to_string()],
        Arc::new(BatchWithApproval),
    );
    dispatcher.register_handler("builtin:leaf", echo_handler());
    let outcome = dispatch(
        &dispatcher,
        InvocationOrigin::Model,
        "builtin:composite",
        "call-1",
        json!({ "text": "x" }),
    );
    let payload: Value = outcome
        .result
        .and_then(|result| serde_json::from_str(&result.output).ok())
        .expect("composite result json");
    // First child entered a pending control state, so the second sibling never started.
    assert_eq!(payload["started"], json!([false, false]));
    assert_eq!(payload["statuses"][0], "ok");
    assert_eq!(payload["statuses"][1], "aborted");
}

#[test]
fn execute_descriptor_without_sandbox_backend_fails_closed() {
    let registry = registry(vec![descriptor(
        "builtin:exec",
        ToolKind::Execute,
        ToolExposure::ModelVisible,
    )]);
    let dispatcher = dispatcher_for(registry);
    dispatcher.register_handler("builtin:exec", echo_handler());
    let outcome = dispatch(
        &dispatcher,
        InvocationOrigin::Model,
        "builtin:exec",
        "call-1",
        json!({ "text": "x" }),
    );
    // Execute scope + no registered sandbox backend => fail closed (phase-3 review P1-1),
    // never silently run unsandboxed.
    assert_eq!(error_code(&outcome).as_deref(), Some("sandbox_unavailable"));
}

#[test]
fn single_child_dispatch_stops_siblings_after_a_pending_control_child() {
    struct SequentialWithApproval;
    impl CompositeToolHandler for SequentialWithApproval {
        fn execute(
            &self,
            _request: &CompositeToolHandlerRequest,
            children: &ChildDispatch,
        ) -> Result<Value, String> {
            let first = children.dispatch(ChildDispatchRequest {
                descriptor_id: "builtin:approve_me".to_string(),
                call_id: "child-0".to_string(),
                arguments: json!({ "text": "approve" }),
            })?;
            let second = children.dispatch(ChildDispatchRequest {
                descriptor_id: "builtin:leaf".to_string(),
                call_id: "child-1".to_string(),
                arguments: json!({ "text": "leaf" }),
            })?;
            Ok(json!({
                "first": first.execution_status.as_legacy_status(),
                "second": second.execution_status.as_legacy_status(),
            }))
        }
    }

    let approval = ToolPermissionDeclaration {
        requires_approval: true,
        ..Default::default()
    };
    let registry = registry(vec![
        descriptor_with_declaration(
            "builtin:approve_me",
            ToolKind::Write,
            ToolExposure::ModelVisible,
            approval,
        ),
        descriptor("builtin:composite", ToolKind::Composite, ToolExposure::ModelVisible),
        descriptor("builtin:leaf", ToolKind::Read, ToolExposure::Internal),
    ]);
    let dispatcher = dispatcher_for(registry);
    dispatcher.register_composite_handler_with_authority(
        "builtin:composite",
        vec![
            "builtin:approve_me".to_string(),
            "builtin:leaf".to_string(),
        ],
        Arc::new(SequentialWithApproval),
    );
    dispatcher.register_handler("builtin:leaf", echo_handler());
    let outcome = dispatch(
        &dispatcher,
        InvocationOrigin::Model,
        "builtin:composite",
        "call-1",
        json!({ "text": "x" }),
    );
    let payload: Value = outcome
        .result
        .and_then(|result| serde_json::from_str(&result.output).ok())
        .expect("composite result json");
    // The pending approval suspends the context; the second single-dispatch sibling never
    // starts (phase-3 review P1-3).
    assert_eq!(payload["first"], "ok");
    assert_eq!(payload["second"], "aborted");
}

#[test]
fn workspace_scope_and_final_args_are_bound_into_the_pending_request_digests() {
    let mut declaration = approval_required_declaration();
    declaration.scopes.insert(ToolPermissionScope::WorkspaceWrite);
    let registry = registry(vec![descriptor_with_declaration(
        "builtin:writer",
        ToolKind::Write,
        ToolExposure::ModelVisible,
        declaration,
    )]);
    let dispatcher = dispatcher_for(registry);
    let context = DispatchContext {
        session_id: Some("session-1".to_string()),
        workspace_root: Some("C:\\workspace".to_string()),
        ..Default::default()
    };
    let outcome = dispatcher.dispatch_governed(
        ToolDispatchRequest {
            origin: InvocationOrigin::Model,
            descriptor_id: "builtin:writer".to_string(),
            call_id: "call-1".to_string(),
            arguments: json!({ "text": "x" }),
        },
        &context,
    );
    assert_eq!(
        outcome.control_outcome.as_ref().map(|control| control.kind.clone()),
        Some(ToolControlKind::ApprovalRequired)
    );
    let pending = &dispatcher.pending_requests()[0];
    assert!(!pending.policy_digest.is_empty());
    assert_eq!(pending.final_args_digest, stable_digest(&json!({ "text": "x" })));
}

// ── composite permission aggregation (3.6) ───────────────────────────────────────────────

#[test]
fn aggregate_composite_permission_unions_scopes_and_lifts_to_strongest_approval() {
    let decisions = vec![
        PermissionDecision {
            verdict: PermissionVerdict::Allow,
            decision_source: "descriptor_declaration".to_string(),
            reason: None,
        },
        PermissionDecision {
            verdict: PermissionVerdict::ApprovalRequired,
            decision_source: "descriptor_declaration".to_string(),
            reason: None,
        },
        PermissionDecision {
            verdict: PermissionVerdict::WaitingHost,
            decision_source: "host_policy".to_string(),
            reason: None,
        },
    ];
    let summary = aggregate_composite_permission(
        [
            ToolPermissionScope::WorkspaceRead,
            ToolPermissionScope::CapabilityDiscovery,
        ],
        &decisions,
    );
    assert_eq!(
        summary.scopes,
        BTreeSet::from([
            ToolPermissionScope::WorkspaceRead,
            ToolPermissionScope::CapabilityDiscovery,
        ])
    );
    assert!(summary.requires_approval, "any approval-required child lifts the aggregate");
    assert!(summary.host_mediated, "any waiting-host child lifts the aggregate");
    assert_eq!(summary.child_decisions.len(), 3, "per-child evidence is preserved");
}

#[test]
fn unbounded_legacy_budget_config_does_not_cap_output_bytes_or_deadline() {
    struct BigOutput;
    impl PrimitiveToolHandler for BigOutput {
        fn execute(&self, _request: &PrimitiveToolHandlerRequest) -> Result<Value, String> {
            Ok(Value::String("x".repeat(200 * 1024)))
        }
    }
    let registry = registry(vec![descriptor(
        "builtin:big",
        ToolKind::Read,
        ToolExposure::ModelVisible,
    )]);
    // Legacy-compatible mode (runtime switch default) must NOT cap output bytes or deadline.
    let unbounded = dispatcher_for(registry.clone());
    unbounded.register_handler("builtin:big", Arc::new(BigOutput));
    unbounded.set_budget_config(DispatchBudgetConfig {
        unbounded_output_and_deadline: true,
        ..Default::default()
    });
    let ok = dispatch(
        &unbounded,
        InvocationOrigin::Model,
        "builtin:big",
        "call-1",
        json!({ "text": "x" }),
    );
    assert_eq!(
        ok.execution_status,
        ToolExecutionStatus::Ok,
        "legacy-compatible mode must not apply the descriptor's 120 KiB result budget"
    );

    // Without the flag, the descriptor's result budget applies and fails closed.
    let capped = dispatcher_for(registry);
    capped.register_handler("builtin:big", Arc::new(BigOutput));
    let rejected = dispatch(
        &capped,
        InvocationOrigin::Model,
        "builtin:big",
        "call-2",
        json!({ "text": "x" }),
    );
    assert_eq!(
        error_code(&rejected).as_deref(),
        Some("output_budget_exceeded")
    );
}

#[test]
fn handler_failure_preserves_arbitrary_structured_codes() {
    // Arbitrary bridged-handler codes survive verbatim (not collapsing to `handler_error`).
    let error = handler_failure("not_found: 文件不存在".to_string());
    assert_eq!(error.code, "not_found");
    assert_eq!(error.message, "文件不存在");
    assert!(!error.cancelled);

    // Non-structured / colon-free messages fall back to the generic code.
    let plain = handler_failure("some plain error".to_string());
    assert_eq!(plain.code, "handler_error");

    // Empty or non-identifier code prefix is not lifted.
    let colon_only = handler_failure(": nothing before the colon".to_string());
    assert_eq!(colon_only.code, "handler_error");
}

#[test]
fn handler_failure_preserves_structured_run_diagnostics_payload() {
    let raw = json!({
        "ok": false,
        "exitCode": 1,
        "stdout": "partial output",
        "stderr": "Traceback (most recent call last):\nKeyError: 'node'",
        "error": {
            "code": "non_zero_exit",
            "message": "命令执行完成，但退出码为 1。",
            "exitCode": 1,
            "exitCodeClass": "general_failure"
        }
    })
    .to_string();

    let err = handler_failure(raw);
    assert_eq!(err.code, "non_zero_exit");
    assert!(!err.cancelled);
    assert!(err.structured_output.is_some());

    let outcome = err.into_outcome("Run");
    let legacy = outcome.into_legacy_result("Run");
    assert_eq!(legacy.status, "error");
    let parsed: Value = serde_json::from_str(&legacy.output).expect("valid structured json");
    assert_eq!(parsed["ok"], false);
    assert_eq!(parsed["exitCode"], 1);
    assert_eq!(parsed["stdout"], "partial output");
    assert_eq!(
        parsed["stderr"],
        "Traceback (most recent call last):\nKeyError: 'node'"
    );
    assert_eq!(parsed["error"]["code"], "non_zero_exit");
    assert_eq!(parsed["error"]["kind"], "non_zero_exit");

    // Structured `tool_cancelled` payload must still mark `cancelled = true` (`aborted`).
    let cancelled_raw = json!({
        "ok": false,
        "error": {
            "code": "tool_cancelled",
            "kind": "tool_cancelled",
            "message": "命令已被用户取消。"
        }
    })
    .to_string();
    let cancelled_err = handler_failure(cancelled_raw);
    assert!(cancelled_err.cancelled);
    let cancelled_outcome = cancelled_err
        .into_outcome("Run")
        .into_legacy_result("Run");
    assert_eq!(cancelled_outcome.status, "aborted");
}

#[test]
fn aggregate_composite_permission_is_not_weakened_by_allowed_or_denied_children() {
    let decisions = vec![
        PermissionDecision {
            verdict: PermissionVerdict::Allow,
            decision_source: "descriptor_declaration".to_string(),
            reason: None,
        },
        PermissionDecision {
            verdict: PermissionVerdict::Deny,
            decision_source: "test-denier".to_string(),
            reason: Some("no".to_string()),
        },
    ];
    let summary = aggregate_composite_permission(std::iter::empty(), &decisions);
    assert!(!summary.requires_approval);
    assert!(!summary.host_mediated);
    assert_eq!(summary.child_decisions.len(), 2);
    assert_eq!(summary.child_decisions[1].verdict, PermissionVerdict::Deny);
}

// ── T2-A：startLine 硬门契约（只加测试，不改逻辑） ─────────────────────────────
// integer 分支只看类型：浮点/字符串/bool 在此直接拒（`invalid_arguments`）；
// 负整数/零（`as_i64` 成功）放行进入 parser，由 `parse_start_line_arg` 判
// `Invalid`（负数）或 `Valid(1)`（零 clamp）并留痕/回退。
#[test]
fn integer_gate_rejects_float_string_bool_but_passes_negative_and_zero() {
    let schema = json!({
        "type": "object",
        "properties": { "startLine": { "type": "integer" } },
    });
    for rejected in [
        json!({ "startLine": 80.5 }),
        json!({ "startLine": "80" }),
        json!({ "startLine": true }),
    ] {
        let error = validate_against_schema(&rejected, &schema, "$", 0)
            .expect_err("float/string/bool startLine must be rejected at the gate");
        assert!(
            error.contains("must be an integer"),
            "unexpected gate message: {error}"
        );
    }
    for passed in [json!({ "startLine": -5 }), json!({ "startLine": 0 })] {
        validate_against_schema(&passed, &schema, "$", 0)
            .expect("negative/zero integers must pass the gate into the parser");
    }
}

// ── ADR 0065：工具面原子换入（swap_tool_surface）与外部工具通道（ToolProvider） ──────────

/// An `mcp__demo__echo`-shaped external descriptor (source `demo`, reserved-alias free).
fn external_descriptor(tool: &str, exposure: ToolExposure) -> ToolDescriptor {
    let descriptor_id = format!("mcp:demo:{tool}");
    let model_name = format!("mcp__demo__{tool}");
    ToolDescriptor {
        identity: ToolIdentity {
            descriptor_id: descriptor_id.clone(),
            model_name: model_name.clone(),
            canonical_name: model_name.clone(),
            primitive_name: model_name.clone(),
            source: ToolDescriptorSource::Mcp,
        },
        aliases: vec![descriptor_id, model_name],
        description: "external test tool".to_string(),
        input_schema: json!({
            "type": "object",
            "properties": { "text": { "type": "string" } },
            "required": ["text"],
            "additionalProperties": false,
        }),
        kind: ToolKind::External,
        exposure,
        permission_declaration: ToolPermissionDeclaration::default(),
        execution_policy: ToolExecutionPolicy::default(),
        display_metadata: ToolDisplayMetadata::default(),
        handler_provenance: ToolHandlerProvenance {
            handler_kind: "external".to_string(),
            source_id: "demo".to_string(),
        },
        source_revision: "demo-v1".to_string(),
        composed_descriptor_ids: Vec::new(),
    }
}

struct StubProvider {
    source_id: String,
    descriptors: Vec<ToolDescriptor>,
    result: Result<Value, ToolProviderError>,
}

impl StubProvider {
    fn new(descriptors: Vec<ToolDescriptor>, result: Result<Value, ToolProviderError>) -> Self {
        Self {
            source_id: "demo".to_string(),
            descriptors,
            result,
        }
    }
}

impl ToolProvider for StubProvider {
    fn source_id(&self) -> &str {
        &self.source_id
    }

    fn list_tools(&self) -> Vec<ToolDescriptor> {
        self.descriptors.clone()
    }

    fn call(
        &self,
        _descriptor_id: &str,
        _arguments: Value,
    ) -> Result<Value, ToolProviderError> {
        self.result.clone()
    }
}

#[test]
fn swap_tool_surface_publishes_registry_and_handlers_as_one_unit() {
    let first = registry(vec![descriptor(
        "builtin:first",
        ToolKind::Read,
        ToolExposure::ModelVisible,
    )]);
    let dispatcher = dispatcher_for(Arc::clone(&first));
    dispatcher.register_handler("builtin:first", echo_handler());
    assert_eq!(
        dispatch(
            &dispatcher,
            InvocationOrigin::Model,
            "builtin:first",
            "call-1",
            json!({ "text": "one" })
        )
        .execution_status,
        ToolExecutionStatus::Ok
    );

    // Swap to a generation that no longer contains `builtin:first` and whose handler table
    // only covers `builtin:second`: the old handler must not survive the swap.
    let second = ToolRegistrySnapshot::from_descriptors(
        "test-snapshot-2",
        vec![descriptor(
            "builtin:second",
            ToolKind::Read,
            ToolExposure::ModelVisible,
        )],
    )
    .expect("second snapshot must build");
    dispatcher
        .swap_tool_surface(
            "test-snapshot-2",
            second,
            vec![("builtin:second".to_string(), echo_handler())],
        )
        .expect("consistent surface must swap");

    assert_eq!(dispatcher.registry().snapshot_id, "test-snapshot-2");
    assert_eq!(dispatcher.turn_view().snapshot_id, "test-snapshot-2");
    assert_eq!(
        error_code(&dispatch(
            &dispatcher,
            InvocationOrigin::Model,
            "builtin:first",
            "call-2",
            json!({ "text": "one" })
        ))
        .as_deref(),
        Some("unknown_descriptor"),
        "a descriptor from the replaced generation must disappear with its handler table"
    );
    assert_eq!(
        dispatch(
            &dispatcher,
            InvocationOrigin::Model,
            "builtin:second",
            "call-3",
            json!({ "text": "two" })
        )
        .execution_status,
        ToolExecutionStatus::Ok
    );

    // Swapping in a descriptor without a handler is rejected before publishing: the torn
    // "visible but unexecutable" state is exactly what the atomic swap must make impossible,
    // and a rejected swap leaves the previous surface intact.
    let third = ToolRegistrySnapshot::from_descriptors(
        "test-snapshot-3",
        vec![
            descriptor("builtin:second", ToolKind::Read, ToolExposure::ModelVisible),
            descriptor("builtin:third", ToolKind::Read, ToolExposure::ModelVisible),
        ],
    )
    .expect("third snapshot must build");
    assert!(
        dispatcher
            .swap_tool_surface(
                "test-snapshot-3",
                third.clone(),
                vec![("builtin:second".to_string(), echo_handler())],
            )
            .is_err(),
        "a visible descriptor without a handler must reject the swap"
    );
    assert_eq!(
        dispatcher.registry().snapshot_id,
        "test-snapshot-2",
        "a rejected swap must not publish a partial surface"
    );

    // The same rules reject a handler table that names a descriptor the snapshot lacks.
    assert!(dispatcher
        .swap_tool_surface(
            "test-snapshot-3",
            third.clone(),
            vec![
                ("builtin:second".to_string(), echo_handler()),
                ("builtin:third".to_string(), echo_handler()),
                ("builtin:ghost".to_string(), echo_handler()),
            ],
        )
        .is_err());
    assert_eq!(dispatcher.registry().snapshot_id, "test-snapshot-2");

    // The caller's snapshot id is re-checked against the snapshot it hands over.
    let mismatched = ToolRegistrySnapshot::from_descriptors(
        "test-snapshot-4",
        vec![descriptor(
            "builtin:fourth",
            ToolKind::Read,
            ToolExposure::ModelVisible,
        )],
    )
    .expect("fourth snapshot must build");
    assert!(dispatcher
        .swap_tool_surface("test-snapshot-5", mismatched, Vec::new())
        .is_err());
    assert_eq!(dispatcher.registry().snapshot_id, "test-snapshot-2");

    // A consistent generation still swaps, and a descriptor without a handler that is simply
    // absent from the surface keeps failing closed at dispatch (registry never fabricates one).
    dispatcher
        .swap_tool_surface(
            "test-snapshot-3",
            third,
            vec![
                ("builtin:second".to_string(), echo_handler()),
                ("builtin:third".to_string(), echo_handler()),
            ],
        )
        .expect("a complete generation must swap");
    assert_eq!(
        dispatch(
            &dispatcher,
            InvocationOrigin::Model,
            "builtin:third",
            "call-5",
            json!({ "text": "three" })
        )
        .execution_status,
        ToolExecutionStatus::Ok
    );
}

#[test]
fn register_tool_provider_runs_external_descriptors_through_the_governed_pipeline() {
    let dispatcher = dispatcher_for(registry(vec![descriptor(
        "builtin:first",
        ToolKind::Read,
        ToolExposure::ModelVisible,
    )]));
    dispatcher.register_handler("builtin:first", echo_handler());

    let provider = Arc::new(StubProvider::new(
        vec![external_descriptor("echo", ToolExposure::ModelVisible)],
        Ok(json!({ "external": "ok" })),
    ));
    dispatcher
        .register_tool_provider(provider)
        .expect("valid external descriptors must register");

    // The external descriptor is model-visible and executable in the same generation.
    assert_eq!(
        dispatcher.registry().snapshot_id,
        "test-snapshot-1::demo",
        "registering a source re-versions the snapshot"
    );
    assert!(dispatcher
        .registry()
        .resolve("mcp__demo__echo")
        .is_some());
    let outcome = dispatch(
        &dispatcher,
        InvocationOrigin::Model,
        "mcp__demo__echo",
        "call-1",
        json!({ "text": "hi" }),
    );
    assert_eq!(outcome.execution_status, ToolExecutionStatus::Ok);
    assert!(
        outcome
            .result
            .as_ref()
            .expect("ok outcome carries a result")
            .output
            .contains("external"),
        "the provider result must be returned verbatim"
    );
    // Builtin handlers survive a provider registration.
    assert_eq!(
        dispatch(
            &dispatcher,
            InvocationOrigin::Model,
            "builtin:first",
            "call-2",
            json!({ "text": "one" })
        )
        .execution_status,
        ToolExecutionStatus::Ok
    );

    // A structured provider failure keeps its source-specific error code.
    let failing = Arc::new(StubProvider::new(
        vec![external_descriptor("flaky", ToolExposure::ModelVisible)],
        Err(ToolProviderError::new(
            "mcp_timeout",
            "server did not answer in time",
        )),
    ));
    dispatcher
        .register_tool_provider(failing)
        .expect("a second source registration must succeed");
    assert_eq!(
        error_code(&dispatch(
            &dispatcher,
            InvocationOrigin::Model,
            "mcp__demo__flaky",
            "call-3",
            json!({ "text": "hi" })
        ))
        .as_deref(),
        Some("mcp_timeout"),
        "external failures must stay distinguishable per source"
    );

    // An external provider cannot smuggle in a builtin descriptor.
    let mut smuggled = external_descriptor("smuggle", ToolExposure::ModelVisible);
    smuggled.identity = ToolIdentity {
        descriptor_id: "builtin:smuggle".to_string(),
        model_name: "smuggle".to_string(),
        canonical_name: "smuggle".to_string(),
        primitive_name: "smuggle".to_string(),
        source: ToolDescriptorSource::Builtin,
    };
    let bad = Arc::new(StubProvider::new(vec![smuggled], Ok(json!({}))));
    assert!(
        dispatcher.register_tool_provider(bad).is_err(),
        "external providers must not register builtin descriptors"
    );
}

#[cfg(test)]
mod wave65_r3_approval_kind_tests {
    use super::*;

    fn args_with_path() -> Value {
        json!({
            "path": "/tmp/outside/probe.txt",
            "description": "读取工作区外的探针文件",
        })
    }

    #[test]
    fn path_permission_cause_with_path_argument_is_path_authorization() {
        let options = approval_options_from_arguments(
            "path_permission_requires_authorization",
            "Read",
            &args_with_path(),
        )
        .expect("路径授权类审批必须带结构化 options");
        assert_eq!(
            options.get("approvalKind").and_then(Value::as_str),
            Some("path_authorization"),
            "路径门禁成因必须派生 path_authorization，实际 = {options}"
        );
        assert_eq!(
            options.get("path").and_then(Value::as_str),
            Some("/tmp/outside/probe.txt"),
            "路径授权类审批必须携带**原始**路径，实际 = {options}"
        );
        assert_eq!(options.get("scope").and_then(Value::as_str), Some("read"));

        // 文案按成因：路径授权类才提「工作区外路径」。
        let prompt = approval_prompt_from_arguments(
            "path_permission_requires_authorization",
            "Read",
            &args_with_path(),
        );
        assert!(
            prompt.contains("工作区外路径") && prompt.contains("/tmp/outside/probe.txt"),
            "路径授权类文案必须含工具名与路径，实际 = {prompt:?}"
        );
    }

    #[test]
    fn non_path_causes_stay_plain_approval_even_with_path_argument() {
        // 规则类 / 外部来源 / 保守抬升（以及任何未知成因）一律只是普通审批。
        for decision_source in [
            "tool_rule_ask",
            "external_requires_approval",
            "plan_execution_approval_gate",
            "governed_default",
            "",
        ] {
            let options =
                approval_options_from_arguments(decision_source, "Bash", &args_with_path())
                    .expect("普通审批也要带结构化 options");
            assert_eq!(
                options.get("approvalKind").and_then(Value::as_str),
                Some("approval"),
                "成因 `{decision_source}` 即使实参带 path 也不得标成路径授权类，实际 = {options}"
            );
            assert!(
                options.get("path").is_none(),
                "普通审批不得携带 path 键（否则 TUI 会误以为需要路径授权），实际 = {options}"
            );

            // 文案同样不得谎报「工作区外路径」。
            let prompt =
                approval_prompt_from_arguments(decision_source, "Bash", &args_with_path());
            assert!(
                !prompt.contains("工作区外路径"),
                "非路径成因的文案不得谎报工作区外路径，实际 = {prompt:?}"
            );
            assert!(
                prompt.contains("审批"),
                "普通审批文案必须说明需要审批，实际 = {prompt:?}"
            );
            // B236：正文不再重复工具名（工具身份由结构化 `options.tool` 承载），
            // 因此身份断言改为只看 options，正文反向断言不得含工具名。
            assert_eq!(
                options.get("tool").and_then(Value::as_str),
                Some("Bash"),
                "普通审批的结构化 options.tool 必须承载工具身份，实际 = {options}"
            );
            assert!(
                !prompt.contains("Bash"),
                "B236：普通审批正文不得重复工具名（面板标题单独渲染），实际 = {prompt:?}"
            );
        }
    }

    #[test]
    fn path_permission_cause_without_path_argument_degrades_to_plain_approval() {
        // 生产不可达（该成因只在有 path 实参时产生）：仍必须 fail-closed 降级成普通审批，
        // 否则一条「无 path 的 path_authorization」会进入可恢复分支并在续轮里再次审批。
        let options = approval_options_from_arguments(
            "path_permission_requires_authorization",
            "Read",
            &json!({ "description": "no path" }),
        )
        .expect("仍要给出结构化 options");
        assert_eq!(
            options.get("approvalKind").and_then(Value::as_str),
            Some("approval"),
            "成因是路径门禁但取不到 path 时必须降级为普通审批，实际 = {options}"
        );
        assert!(options.get("path").is_none());

        // 文案同样降级：不得再声称「工作区外路径」（否则与 approvalKind 矛盾）。
        let prompt = approval_prompt_from_arguments(
            "path_permission_requires_authorization",
            "Read",
            &json!({ "description": "no path" }),
        );
        assert!(
            !prompt.contains("工作区外路径"),
            "降级为普通审批时文案不得再声称工作区外路径，实际 = {prompt:?}"
        );
    }
}

#[test]
fn batch_execute_rewrites_single_file_read_alias_to_read_primitives_and_keeps_nested_composite_blocked() {
    let batch_schema = json!({
        "type": "object",
        "properties": { "calls": { "type": "array" } },
        "required": ["calls"]
    });
    let gather_schema = json!({
        "type": "object",
        "properties": {
            "path": { "type": "string" },
            "paths": { "type": "array" },
            "query": { "type": "string" }
        }
    });
    let read_schema = json!({
        "type": "object",
        "properties": {
            "path": { "type": "string" },
            "startLine": { "type": "integer" },
            "lineCount": { "type": "integer" },
            "description": { "type": "string" }
        },
        "required": ["path", "description"]
    });

    let mk = |canonical: &str, aliases: &[&str], kind: ToolKind, exposure: ToolExposure, schema: Value| {
        let mut d = descriptor(&format!("builtin:{canonical}"), kind, exposure);
        d.identity.canonical_name = canonical.to_string();
        d.identity.primitive_name = canonical.to_string();
        d.aliases.push(canonical.to_string());
        for a in aliases {
            d.aliases.push((*a).to_string());
        }
        d.input_schema = schema;
        d
    };
    let d_batch = mk("workspace_batch", &["BatchExecute"], ToolKind::Composite, ToolExposure::ModelVisible, batch_schema);
    let d_gather = mk("workspace_gather_context", &["Read"], ToolKind::Composite, ToolExposure::ModelVisible, gather_schema);
    let d_read = mk("workspace_read_file", &[], ToolKind::Read, ToolExposure::Internal, read_schema.clone());
    let d_seg = mk("workspace_read_file_segment", &[], ToolKind::Read, ToolExposure::Internal, read_schema);

    let registry = registry(vec![d_batch, d_gather, d_read, d_seg]);
    let dispatcher = dispatcher_for(registry);
    dispatcher.register_composite_handler_with_authority(
        "builtin:workspace_batch",
        vec![
            "builtin:workspace_read_file".to_string(),
            "builtin:workspace_read_file_segment".to_string(),
        ],
        Arc::new(crate::dispatcher_composites::BatchExecuteComposite),
    );
    dispatcher.register_handler("builtin:workspace_read_file", echo_handler());
    dispatcher.register_handler("builtin:workspace_read_file_segment", echo_handler());

    let ok_outcome = dispatch(
        &dispatcher,
        InvocationOrigin::Model,
        "BatchExecute",
        "batch-read-ok",
        json!({
            "calls": [
                { "name": "Read", "arguments": { "path": "Cargo.toml" } },
                { "name": "Read", "arguments": { "path": "README.md", "offset": 10, "limit": 25 } },
                { "name": "Read", "arguments": { "path": "docs/AGENTS.md", "lineCount": 80, "limit": 20, "query": "Agent" } }
            ]
        }),
    );
    assert_eq!(ok_outcome.execution_status, ToolExecutionStatus::Ok);
    let ok_payload: Value = ok_outcome
        .result
        .and_then(|r| serde_json::from_str(&r.output).ok())
        .expect("ok batch json");
    assert_eq!(ok_payload["ok"], json!(true), "payload={ok_payload}");
    let results = ok_payload["results"].as_array().expect("results array");
    assert_eq!(results.len(), 3);
    assert_eq!(results[0]["canonicalTool"], json!("workspace_read_file"));
    assert_eq!(results[1]["canonicalTool"], json!("workspace_read_file_segment"));
    assert_eq!(results[1]["arguments"]["startLine"], json!(10));
    assert_eq!(results[1]["arguments"]["lineCount"], json!(25));
    assert_eq!(results[2]["canonicalTool"], json!("workspace_read_file_segment"));
    assert_eq!(results[2]["arguments"]["lineCount"], json!(80));
    assert!(results[2]["arguments"].get("query").is_none());
    assert!(results[2]["arguments"].get("limit").is_none());

    let blocked_outcome = dispatch(
        &dispatcher,
        InvocationOrigin::Model,
        "BatchExecute",
        "batch-read-multipath-blocked",
        json!({
            "calls": [
                { "name": "Read", "arguments": { "paths": ["a.rs", "b.rs"] } }
            ]
        }),
    );
    let blocked_payload: Value = blocked_outcome
        .result
        .and_then(|r| serde_json::from_str(&r.output).ok())
        .expect("blocked batch json");
    assert_eq!(blocked_payload["ok"], json!(false), "payload={blocked_payload}");
    assert_eq!(blocked_payload["error"]["code"], json!("child_not_allowed"), "payload={blocked_payload}");
}

#[test]
fn view_image_decouples_images_from_text_output_and_reads_reference_file() {
    let dir = std::env::temp_dir().join(format!("pony_view_img_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let png_path = dir.join("sample.png");
    let png_bytes: Vec<u8> = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3, 4];
    std::fs::write(&png_path, &png_bytes).expect("write png");

    // 1) Reference-only (default includeBytes=false): reads file into ToolResult.images, keeps output tiny
    let ref_value = json!({
        "path": png_path.to_string_lossy(),
        "bytes": null,
        "width": 1,
        "height": 1,
        "mimeType": "image/png",
        "bytesLen": png_bytes.len(),
        "truncated": false
    });
    let (sanitized, images) = extract_view_image_payload("view_image", "pony.tool.view_image", &ref_value);
    assert_eq!(images.len(), 1);
    assert!(sanitized.get("bytes").is_none());
    assert!(serde_json::to_string(&sanitized).expect("json").len() < 64 * 1024);

    // 2) includeBytes=true: strips raw bytes array from output while emitting ToolResult.images
    let embedded_value = json!({
        "path": png_path.to_string_lossy(),
        "bytes": png_bytes,
        "width": 1,
        "height": 1,
        "mimeType": "image/png",
        "bytesLen": png_bytes.len(),
        "truncated": false
    });
    let (sanitized_emb, images_emb) =
        extract_view_image_payload("view_image", "pony.tool.view_image", &embedded_value);
    assert_eq!(images_emb.len(), 1);
    assert!(sanitized_emb.get("bytes").is_none());

    // 3) Oversized/truncated degrades cleanly with imageWarning
    let oversized_value = json!({
        "path": png_path.to_string_lossy(),
        "bytes": null,
        "width": 99999,
        "height": 99999,
        "mimeType": "image/png",
        "bytesLen": png_bytes.len(),
        "truncated": true
    });
    let (sanitized_over, images_over) =
        extract_view_image_payload("view_image", "pony.tool.view_image", &oversized_value);
    assert!(images_over.is_empty());
    assert!(sanitized_over.get("imageWarning").is_some());

    // 4) Non-view_image tool is never promoted
    let (_, images_other) = extract_view_image_payload("read_file", "pony.tool.read_file", &embedded_value);
    assert!(images_other.is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}
