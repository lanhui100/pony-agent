use std::path::PathBuf;
use std::sync::Arc;

use pony_protocol::acp_protocol::{
    FailClosedPermissionHandler, PermissionHandler, RequestPermissionOutcome,
    RequestPermissionRequest,
};
use pony_protocol::execution_policy::{
    ExecutionPolicy, HostInteraction, PermissionProfile, ToolSpecPattern,
};
use pony_protocol::tool_contract::tool_ids::{
    TOOL_ASK_USER, TOOL_PLAN_CONTROL, TOOL_WORKSPACE_BATCH, TOOL_WORKSPACE_READ_FILE,
    TOOL_WORKSPACE_WRITE_FILE,
};
use pony_tools::app_settings::{RuleAction, ToolRule, ToolRuleMatcher};
use pony_tools::dispatcher::{DispatchContext, PermissionVerdict, ToolPolicyEvaluator};
use pony_tools::governed_executor::{build_governed_executor_with_hooks, GovernedPolicyEvaluator};
use pony_tools::path_permission::AuthorizeStore;
use pony_tools::tool_runtime::{InvocationOrigin, ToolDispatchRequest};
use pony_tools::tools::ToolRegistrySnapshot;
use serde_json::json;

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("pony-{prefix}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn non_interactive_never_returns_approval_or_waiting_host_across_all_47_builtins() {
    let tmp = TempDirGuard::new("w1a-all47");
    let auth_store = Arc::new(AuthorizeStore::default());
    let evaluator = GovernedPolicyEvaluator::new(vec![ToolRule {
        matcher: ToolRuleMatcher::Regex(".*".to_string()),
        action: RuleAction::Ask,
        reason: Some("force ask".to_string()),
    }])
    .with_authorize_store(auth_store);

    let snapshot = ToolRegistrySnapshot::builtin().expect("builtin snapshot");
    assert_eq!(snapshot.descriptors.len(), 47);

    for profile in [
        PermissionProfile::ReadOnly,
        PermissionProfile::WorkspaceWrite,
        PermissionProfile::FullAccess,
    ] {
        let policy = ExecutionPolicy::non_interactive(profile);
        let ctx = DispatchContext {
            session_id: Some("sess-non-interactive".to_string()),
            workspace_root: Some(tmp.path().display().to_string()),
            host_control_available: policy.is_interactive(),
            tool_authorization_mode: Some(profile.tool_authorization_mode().to_string()),
            execution_policy: Some(policy),
            ..Default::default()
        };

        for desc in &snapshot.descriptors {
            let args = if desc.identity.primitive_name == TOOL_WORKSPACE_READ_FILE {
                json!({ "path": "/etc/passwd" })
            } else {
                json!({})
            };
            let decision =
                evaluator.evaluate_with_context(desc, &InvocationOrigin::Model, &args, &ctx);
            assert!(
                !matches!(
                    decision.verdict,
                    PermissionVerdict::ApprovalRequired | PermissionVerdict::WaitingHost
                ),
                "NonInteractive must never return ApprovalRequired/WaitingHost for `{}` (profile={profile:?}), got {decision:?}",
                desc.identity.descriptor_id
            );
        }
    }
}

#[test]
fn non_interactive_denies_exit_plan_mode_and_folds_ask_and_out_of_scope_read() {
    let tmp = TempDirGuard::new("w1a-gates");
    let auth_store = Arc::new(AuthorizeStore::default());
    let evaluator = GovernedPolicyEvaluator::new(vec![]).with_authorize_store(auth_store);
    let snapshot = ToolRegistrySnapshot::builtin().expect("builtin snapshot");

    let policy = ExecutionPolicy::non_interactive(PermissionProfile::ReadOnly);
    let ctx = DispatchContext {
        session_id: Some("sess-ni-gates".to_string()),
        workspace_root: Some(tmp.path().display().to_string()),
        host_control_available: policy.is_interactive(),
        tool_authorization_mode: Some("read_only".to_string()),
        execution_policy: Some(policy),
        ..Default::default()
    };

    // 1. ExitPlanMode explicitly denied even under WorkspaceWrite + NonInteractive (not executed in Allow branch)
    let plan_desc = snapshot
        .descriptors
        .iter()
        .find(|d| d.identity.primitive_name == TOOL_PLAN_CONTROL)
        .expect("plan_control descriptor");
    let ws_write_ni = ExecutionPolicy::non_interactive(PermissionProfile::WorkspaceWrite);
    let ws_write_ctx = DispatchContext {
        session_id: Some("sess-ni-ws-write".to_string()),
        workspace_root: Some(tmp.path().display().to_string()),
        host_control_available: ws_write_ni.is_interactive(),
        tool_authorization_mode: Some("workspace_write".to_string()),
        execution_policy: Some(ws_write_ni),
        ..Default::default()
    };
    let plan_decision =
        evaluator.evaluate_with_context(plan_desc, &InvocationOrigin::Model, &json!({}), &ws_write_ctx);
    assert_eq!(plan_decision.verdict, PermissionVerdict::Deny);
    assert_eq!(
        plan_decision.decision_source,
        "non_interactive_plan_control_denied"
    );

    // 2. AskUser folded to Deny
    let ask_desc = snapshot
        .descriptors
        .iter()
        .find(|d| d.identity.primitive_name == TOOL_ASK_USER)
        .expect("ask_user descriptor");
    let ask_decision =
        evaluator.evaluate_with_context(ask_desc, &InvocationOrigin::Model, &json!({}), &ctx);
    assert_eq!(ask_decision.verdict, PermissionVerdict::Deny);
    assert_eq!(ask_decision.decision_source, "non_interactive_policy_fold");

    // 3. Out-of-scope read folded to Deny under ReadOnly, allowed under FullAccess
    let outside_dir = TempDirGuard::new("w1a-outside");
    let outside_file = outside_dir.path().join("secret.txt");
    std::fs::write(&outside_file, "outside").expect("write outside");

    let read_desc = snapshot
        .descriptors
        .iter()
        .find(|d| d.identity.primitive_name == TOOL_WORKSPACE_READ_FILE)
        .expect("read descriptor");
    let read_args = json!({ "path": outside_file.display().to_string() });
    let read_decision =
        evaluator.evaluate_with_context(read_desc, &InvocationOrigin::Model, &read_args, &ctx);
    assert_eq!(read_decision.verdict, PermissionVerdict::Deny);
    assert_eq!(read_decision.decision_source, "non_interactive_policy_fold");

    let full_policy = ExecutionPolicy::non_interactive(PermissionProfile::FullAccess);
    let full_ctx = DispatchContext {
        session_id: Some("sess-ni-full".to_string()),
        workspace_root: Some(tmp.path().display().to_string()),
        host_control_available: full_policy.is_interactive(),
        tool_authorization_mode: Some("full_access".to_string()),
        execution_policy: Some(full_policy),
        ..Default::default()
    };
    let full_read_decision =
        evaluator.evaluate_with_context(read_desc, &InvocationOrigin::Model, &read_args, &full_ctx);
    assert_eq!(full_read_decision.verdict, PermissionVerdict::Allow);
}

#[test]
fn stage1_monotonic_intersection_prevents_allow_rule_bypassing_readonly_or_disallowed() {
    let evaluator = GovernedPolicyEvaluator::new(vec![ToolRule {
        matcher: ToolRuleMatcher::Regex(".*".to_string()),
        action: RuleAction::Allow,
        reason: Some("broad allow".to_string()),
    }]);
    let snapshot = ToolRegistrySnapshot::builtin().expect("builtin snapshot");
    let write_desc = snapshot
        .descriptors
        .iter()
        .find(|d| d.identity.primitive_name == TOOL_WORKSPACE_WRITE_FILE)
        .expect("write descriptor");

    // ReadOnly must still deny even with broad ToolRule::Allow
    let ro_policy = ExecutionPolicy {
        interaction: HostInteraction::Interactive,
        profile: PermissionProfile::ReadOnly,
        ..Default::default()
    };
    let ro_ctx = DispatchContext {
        execution_policy: Some(ro_policy),
        ..Default::default()
    };
    let ro_decision =
        evaluator.evaluate_with_context(write_desc, &InvocationOrigin::Model, &json!({}), &ro_ctx);
    assert_eq!(ro_decision.verdict, PermissionVerdict::Deny);

    // disallowed_tools must still deny even with FullAccess + ToolRule::Allow
    let dis_policy = ExecutionPolicy {
        interaction: HostInteraction::Interactive,
        profile: PermissionProfile::FullAccess,
        disallowed_tools: vec![ToolSpecPattern::tool_name("Write")],
        ..Default::default()
    };
    let dis_ctx = DispatchContext {
        execution_policy: Some(dis_policy),
        ..Default::default()
    };
    let dis_decision =
        evaluator.evaluate_with_context(write_desc, &InvocationOrigin::Model, &json!({}), &dis_ctx);
    assert_eq!(dis_decision.verdict, PermissionVerdict::Deny);
    assert_eq!(dis_decision.decision_source, "execution_policy_disallowed_tool");
}

#[test]
fn workspace_batch_mixed_valid_and_out_of_scope_read_never_suspends_in_non_interactive() {
    let ws = TempDirGuard::new("w1a-batch-ws");
    let inside = ws.path().join("inside.txt");
    std::fs::write(&inside, "hello-inside").expect("write inside");

    let outside_dir = TempDirGuard::new("w1a-batch-out");
    let outside = outside_dir.path().join("outside.txt");
    std::fs::write(&outside, "secret-outside").expect("write outside");

    let auth_store = Arc::new(AuthorizeStore::default());
    let executor = build_governed_executor_with_hooks(
        Some(ws.path().to_path_buf()),
        Some(auth_store),
        None,
        None,
        Default::default(),
    );
    let dispatcher = executor.dispatcher();

    let policy = ExecutionPolicy::non_interactive(PermissionProfile::ReadOnly);
    let ctx = DispatchContext {
        session_id: Some("sess-batch-ni".to_string()),
        workspace_root: Some(ws.path().display().to_string()),
        host_control_available: policy.is_interactive(),
        tool_authorization_mode: Some("read_only".to_string()),
        execution_policy: Some(policy),
        ..Default::default()
    };

    let outcome = dispatcher.dispatch_governed(
        ToolDispatchRequest {
            origin: InvocationOrigin::Model,
            descriptor_id: format!("builtin:{TOOL_WORKSPACE_BATCH}"),
            call_id: "call-batch-ni-1".to_string(),
            arguments: json!({
                "description": "mixed read batch",
                "calls": [
                    { "name": "workspace_read_file", "arguments": { "path": "inside.txt" } },
                    { "name": "workspace_read_file", "arguments": { "path": outside.display().to_string() } }
                ]
            }),
        },
        &ctx,
    );

    assert!(
        outcome.control_outcome.is_none(),
        "workspace_batch in NonInteractive must never produce control_outcome/suspend: {:?}",
        outcome.control_outcome
    );
    assert!(
        dispatcher.pending_requests().is_empty(),
        "PendingControlRequest count must be strictly 0"
    );
    let output = outcome
        .result
        .as_ref()
        .map(|r| r.output.as_str())
        .unwrap_or_default();
    assert!(
        output.contains("hello-inside"),
        "valid read-only sibling in workspace_batch must succeed: {output}"
    );
    assert!(
        !output.contains("secret-outside"),
        "out-of-scope sibling must be denied: {output}"
    );
}

#[test]
fn fail_closed_permission_handler_immediately_cancels() {
    let handler = FailClosedPermissionHandler;
    let req: RequestPermissionRequest = serde_json::from_value(json!({
        "sessionId": "s1",
        "toolCall": { "toolCallId": "tc1", "title": "run" },
        "options": [{ "optionId": "allow", "name": "Allow", "kind": "allow_once" }]
    }))
    .expect("valid request");
    let resp = handler.decide(&req);
    assert_eq!(resp.outcome, RequestPermissionOutcome::Cancelled);
}
