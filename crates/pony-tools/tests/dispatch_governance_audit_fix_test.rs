//! 红相测试：dispatch 治理与规则归约缺陷修复（C13–C18，Test Agent 独立写域）。
//!
//! 契约来源：`.dev-team/contract-matrix-tools-hooks-fix.md`（W2-C / W2-D）。
//! 全部通过 `pony_tools` 公开 API 构造，不触碰业务代码。

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use pony_protocol::budget::CancellationToken;
use pony_tools::app_settings::{
    AppSettings, AppSettingsStore, RuleAction, ToolRule, ToolRuleMatcher,
};
use pony_tools::child_dispatch::{ChildDispatch, ChildDispatchRequest};
use pony_tools::dispatcher::{
    CompositeToolHandler, CompositeToolHandlerRequest, DispatchContext, GovernedDispatcher,
    PermissionVerdict, ToolPolicyEvaluator,
};
use pony_tools::governed_executor::GovernedPolicyEvaluator;
use pony_tools::tool_runtime::{
    FakeClock, InvocationOrigin, PrimitiveToolHandler, PrimitiveToolHandlerRequest,
    ToolDispatchRequest,
};
use pony_tools::tools::{
    ToolDescriptor, ToolDescriptorSource, ToolDisplayMetadata, ToolExposure, ToolExecutionPolicy,
    ToolExecutionStatus, ToolHandlerProvenance, ToolIdentity, ToolKind, ToolOutcome,
    ToolPermissionDeclaration, ToolRegistrySnapshot,
};
use serde_json::{json, Value};

// ---------------------------------------------------------------------------
// 夹具
// ---------------------------------------------------------------------------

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

fn test_descriptor(
    descriptor_id: &str,
    model_name: &str,
    kind: ToolKind,
    exposure: ToolExposure,
    permission: ToolPermissionDeclaration,
) -> ToolDescriptor {
    let source = match descriptor_id.split(':').next().unwrap_or("") {
        "builtin" => ToolDescriptorSource::Builtin,
        "mcp" => ToolDescriptorSource::Mcp,
        "skill" => ToolDescriptorSource::Skill,
        _ => ToolDescriptorSource::Dynamic,
    };
    let source_id = if source == ToolDescriptorSource::Builtin {
        "builtin-tools".to_string()
    } else {
        "test-source".to_string()
    };
    ToolDescriptor {
        identity: ToolIdentity {
            descriptor_id: descriptor_id.to_string(),
            model_name: model_name.to_string(),
            canonical_name: model_name.to_string(),
            primitive_name: model_name.to_lowercase().replace(' ', "_"),
            source,
        },
        aliases: vec![descriptor_id.to_string()],
        description: format!("test descriptor {descriptor_id}"),
        input_schema: json!({ "type": "object", "properties": {} }),
        kind,
        exposure,
        permission_declaration: permission,
        execution_policy: ToolExecutionPolicy::default(),
        display_metadata: ToolDisplayMetadata::default(),
        handler_provenance: ToolHandlerProvenance {
            handler_kind: "test".to_string(),
            source_id,
        },
        source_revision: "test-revision-v1".to_string(),
        composed_descriptor_ids: Vec::new(),
    }
}

fn approval_declaration() -> ToolPermissionDeclaration {
    ToolPermissionDeclaration {
        requires_approval: true,
        ..Default::default()
    }
}

fn dispatcher_for(snapshot: ToolRegistrySnapshot) -> GovernedDispatcher {
    GovernedDispatcher::new(Arc::new(snapshot), Arc::new(FakeClock::new(0)))
}

fn outcome_error_code(outcome: &ToolOutcome) -> Option<String> {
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

fn composite_payload(outcome: ToolOutcome) -> Value {
    let result = outcome
        .result
        .expect("top-level composite outcome must carry a result");
    assert_eq!(
        outcome.execution_status,
        ToolExecutionStatus::Ok,
        "top-level composite must finish Ok, output={}",
        result.output
    );
    serde_json::from_str(&result.output).expect("composite payload must be JSON")
}

struct CountingEchoHandler(Arc<AtomicUsize>);

impl PrimitiveToolHandler for CountingEchoHandler {
    fn execute(&self, request: &PrimitiveToolHandlerRequest) -> Result<Value, String> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(json!({ "echo": request.arguments }))
    }
}

// ---------------------------------------------------------------------------
// C13：pending 之前的已允许兄弟必须返回 not_started
// ---------------------------------------------------------------------------

struct BatchC13Handler;

impl CompositeToolHandler for BatchC13Handler {
    fn execute(
        &self,
        _request: &CompositeToolHandlerRequest,
        children: &ChildDispatch,
    ) -> Result<Value, String> {
        let results = children.dispatch_many(vec![
            ChildDispatchRequest {
                descriptor_id: "builtin:c13_allowed".to_string(),
                call_id: "child-c13-allowed".to_string(),
                arguments: json!({}),
            },
            ChildDispatchRequest {
                descriptor_id: "builtin:c13_approval".to_string(),
                call_id: "child-c13-approval".to_string(),
                arguments: json!({}),
            },
        ])?;
        Ok(json!({
            "started": results.iter().map(|result| result.started).collect::<Vec<_>>(),
            "statuses": results
                .iter()
                .map(|result| result.outcome.execution_status.as_legacy_status())
                .collect::<Vec<_>>(),
            "error_codes": results
                .iter()
                .map(|result| outcome_error_code(&result.outcome))
                .collect::<Vec<_>>(),
        }))
    }
}

#[test]
fn c13_allowed_sibling_before_pending_child_must_be_not_started() {
    let tmp = TempDirGuard::new("c13-ws");
    let allowed_runs = Arc::new(AtomicUsize::new(0));
    let snapshot = ToolRegistrySnapshot::from_descriptors(
        "test-c13-snapshot",
        vec![
            test_descriptor(
                "builtin:c13_batch",
                "c13_batch",
                ToolKind::Composite,
                ToolExposure::ModelVisible,
                ToolPermissionDeclaration::default(),
            ),
            test_descriptor(
                "builtin:c13_allowed",
                "c13_allowed",
                ToolKind::Read,
                ToolExposure::ModelVisible,
                ToolPermissionDeclaration::default(),
            ),
            test_descriptor(
                "builtin:c13_approval",
                "c13_approval",
                ToolKind::Read,
                ToolExposure::ModelVisible,
                approval_declaration(),
            ),
        ],
    )
    .expect("build registry snapshot");

    let dispatcher = dispatcher_for(snapshot);
    dispatcher.register_handler(
        "builtin:c13_allowed",
        Arc::new(CountingEchoHandler(Arc::clone(&allowed_runs))),
    );
    dispatcher.register_composite_handler_with_authority(
        "builtin:c13_batch",
        vec![
            "builtin:c13_allowed".to_string(),
            "builtin:c13_approval".to_string(),
        ],
        Arc::new(BatchC13Handler),
    );

    let context = DispatchContext {
        session_id: Some("sess-c13".to_string()),
        workspace_root: Some(tmp.path().display().to_string()),
        host_control_available: true,
        ..Default::default()
    };
    let outcome = dispatcher.dispatch_governed(
        ToolDispatchRequest {
            origin: InvocationOrigin::Model,
            descriptor_id: "builtin:c13_batch".to_string(),
            call_id: "call-c13".to_string(),
            arguments: json!({}),
        },
        &context,
    );
    let payload = composite_payload(outcome);

    assert_eq!(
        payload["started"],
        json!([false, false]),
        "pending 之前的已允许兄弟也不得启动（started 必须为 false），实际 payload={payload}"
    );
    assert_eq!(
        payload["error_codes"][0],
        json!("not_started"),
        "已允许兄弟必须返回 not_started，实际 payload={payload}"
    );
    assert_eq!(
        allowed_runs.load(Ordering::SeqCst),
        0,
        "已允许兄弟的处理器不得被调用"
    );
    assert_eq!(
        dispatcher.pending_requests().len(),
        1,
        "第二个子调用应进入审批 pending 状态"
    );
}

// ---------------------------------------------------------------------------
// C14：子调用处理器错误必须保留结构化 code（如 non_zero_exit）
// ---------------------------------------------------------------------------

struct StructuredFailureHandler;

impl PrimitiveToolHandler for StructuredFailureHandler {
    fn execute(&self, _request: &PrimitiveToolHandlerRequest) -> Result<Value, String> {
        // 模拟 Run 工具桥接层返回的结构化失败（与真实 non_zero_exit 形状一致）。
        Err(json!({
            "ok": false,
            "error": {
                "code": "non_zero_exit",
                "kind": "non_zero_exit",
                "message": "command exited with status 3"
            },
            "exitCode": 3
        })
        .to_string())
    }
}

struct BatchC14Handler;

impl CompositeToolHandler for BatchC14Handler {
    fn execute(
        &self,
        _request: &CompositeToolHandlerRequest,
        children: &ChildDispatch,
    ) -> Result<Value, String> {
        let results = children.dispatch_many(vec![ChildDispatchRequest {
            descriptor_id: "builtin:c14_run_command".to_string(),
            call_id: "child-c14-run".to_string(),
            arguments: json!({}),
        }])?;
        Ok(json!({
            "started": results.iter().map(|result| result.started).collect::<Vec<_>>(),
            "statuses": results
                .iter()
                .map(|result| result.outcome.execution_status.as_legacy_status())
                .collect::<Vec<_>>(),
            "error_codes": results
                .iter()
                .map(|result| outcome_error_code(&result.outcome))
                .collect::<Vec<_>>(),
            "outputs": results
                .iter()
                .map(|result| result.outcome.result.as_ref().map(|r| r.output.clone()))
                .collect::<Vec<_>>(),
        }))
    }
}

#[test]
fn c14_child_handler_error_preserves_structured_code_non_zero_exit() {
    let tmp = TempDirGuard::new("c14-ws");
    let snapshot = ToolRegistrySnapshot::from_descriptors(
        "test-c14-snapshot",
        vec![
            test_descriptor(
                "builtin:c14_batch",
                "c14_batch",
                ToolKind::Composite,
                ToolExposure::ModelVisible,
                ToolPermissionDeclaration::default(),
            ),
            test_descriptor(
                "builtin:c14_run_command",
                "c14_run",
                ToolKind::Read,
                ToolExposure::ModelVisible,
                ToolPermissionDeclaration::default(),
            ),
        ],
    )
    .expect("build registry snapshot");

    let dispatcher = dispatcher_for(snapshot);
    dispatcher.register_handler("builtin:c14_run_command", Arc::new(StructuredFailureHandler));
    dispatcher.register_composite_handler_with_authority(
        "builtin:c14_batch",
        vec!["builtin:c14_run_command".to_string()],
        Arc::new(BatchC14Handler),
    );

    let context = DispatchContext {
        session_id: Some("sess-c14".to_string()),
        workspace_root: Some(tmp.path().display().to_string()),
        host_control_available: true,
        ..Default::default()
    };
    let outcome = dispatcher.dispatch_governed(
        ToolDispatchRequest {
            origin: InvocationOrigin::Model,
            descriptor_id: "builtin:c14_batch".to_string(),
            call_id: "call-c14".to_string(),
            arguments: json!({}),
        },
        &context,
    );
    let payload = composite_payload(outcome);

    assert_eq!(payload["started"], json!([true]));
    assert_eq!(payload["statuses"], json!(["error"]));
    assert_eq!(
        payload["error_codes"][0],
        json!("non_zero_exit"),
        "子调用处理器错误不得坍缩为 handler_error，必须保留结构化 code（non_zero_exit），实际 payload={payload}"
    );
    let output = payload["outputs"][0].as_str().unwrap_or_default();
    assert!(
        output.contains("\"exitCode\":3"),
        "结构化诊断字段不得被二次编码丢失，实际 output={output}"
    );
}

// ---------------------------------------------------------------------------
// C15：turn 取消令牌已 cancel 时，子调用返回 Cancelled 且不固化 pending
// ---------------------------------------------------------------------------

#[derive(Default)]
struct CancelObserved {
    entries: Mutex<Vec<(ToolExecutionStatus, bool, Option<String>)>>,
}

struct CancelTurnThenBatch {
    turn_token: Arc<CancellationToken>,
    observed: Arc<CancelObserved>,
}

impl CompositeToolHandler for CancelTurnThenBatch {
    fn execute(
        &self,
        _request: &CompositeToolHandlerRequest,
        children: &ChildDispatch,
    ) -> Result<Value, String> {
        // 模拟 Stop 发生在顶层 Allow 判定之后、子批执行之前。
        self.turn_token.cancel();
        let results = children.dispatch_many(vec![
            ChildDispatchRequest {
                descriptor_id: "builtin:c15_allowed".to_string(),
                call_id: "child-c15-allowed".to_string(),
                arguments: json!({}),
            },
            ChildDispatchRequest {
                descriptor_id: "builtin:c15_approval".to_string(),
                call_id: "child-c15-approval".to_string(),
                arguments: json!({}),
            },
        ])?;
        let mut entries = self
            .observed
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for result in &results {
            entries.push((
                result.outcome.execution_status.clone(),
                result.outcome.control_outcome.is_some(),
                outcome_error_code(&result.outcome),
            ));
        }
        Ok(json!({ "dispatched": results.len() }))
    }
}

#[test]
fn c15_cancelled_turn_token_makes_children_cancelled_without_persisting_pending() {
    let tmp = TempDirGuard::new("c15-ws");
    let allowed_runs = Arc::new(AtomicUsize::new(0));
    let turn_token = Arc::new(CancellationToken::new());
    let observed = Arc::new(CancelObserved::default());

    let snapshot = ToolRegistrySnapshot::from_descriptors(
        "test-c15-snapshot",
        vec![
            test_descriptor(
                "builtin:c15_batch",
                "c15_batch",
                ToolKind::Composite,
                ToolExposure::ModelVisible,
                ToolPermissionDeclaration::default(),
            ),
            test_descriptor(
                "builtin:c15_allowed",
                "c15_allowed",
                ToolKind::Read,
                ToolExposure::ModelVisible,
                ToolPermissionDeclaration::default(),
            ),
            test_descriptor(
                "builtin:c15_approval",
                "c15_approval",
                ToolKind::Read,
                ToolExposure::ModelVisible,
                approval_declaration(),
            ),
        ],
    )
    .expect("build registry snapshot");

    let dispatcher = dispatcher_for(snapshot);
    dispatcher.register_handler(
        "builtin:c15_allowed",
        Arc::new(CountingEchoHandler(Arc::clone(&allowed_runs))),
    );
    dispatcher.register_composite_handler_with_authority(
        "builtin:c15_batch",
        vec![
            "builtin:c15_allowed".to_string(),
            "builtin:c15_approval".to_string(),
        ],
        Arc::new(CancelTurnThenBatch {
            turn_token: Arc::clone(&turn_token),
            observed: Arc::clone(&observed),
        }),
    );

    let context = DispatchContext {
        session_id: Some("sess-c15".to_string()),
        workspace_root: Some(tmp.path().display().to_string()),
        host_control_available: true,
        turn_cancellation: Some(Arc::clone(&turn_token)),
        ..Default::default()
    };
    // 顶层收口在 turn 已取消时本身可为 Cancelled；子调用的返回必须由观测槽单独核实。
    let _ = dispatcher.dispatch_governed(
        ToolDispatchRequest {
            origin: InvocationOrigin::Model,
            descriptor_id: "builtin:c15_batch".to_string(),
            call_id: "call-c15".to_string(),
            arguments: json!({}),
        },
        &context,
    );
    let entries = observed
        .entries
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();

    assert_eq!(entries.len(), 2, "两个子调用都必须返回结果，实际 {entries:?}");
    assert!(
        entries
            .iter()
            .all(|(status, _, _)| *status == ToolExecutionStatus::Cancelled),
        "turn 令牌取消后所有子调用必须返回 Cancelled，实际 {entries:?}"
    );
    assert!(
        entries.iter().all(|(_, has_control, _)| !has_control),
        "已取消的子调用不得产出 pending control outcome，实际 {entries:?}"
    );
    assert!(
        dispatcher.pending_requests().is_empty(),
        "turn 已取消时子调用不得固化 pending，实际 {} 条",
        dispatcher.pending_requests().len()
    );
    assert_eq!(
        allowed_runs.load(Ordering::SeqCst),
        0,
        "turn 已取消时子调用处理器不得执行"
    );
}

// ---------------------------------------------------------------------------
// C16：ToolRule 归约按 Deny > Ask > Allow，与书写顺序无关
// ---------------------------------------------------------------------------

#[test]
fn c16_tool_rule_reduction_is_deny_over_ask_over_allow_regardless_of_order() {
    let snapshot = ToolRegistrySnapshot::builtin().expect("builtin snapshot");
    let run_desc = snapshot
        .descriptors
        .iter()
        .find(|descriptor| descriptor.identity.primitive_name == "workspace_run_command")
        .expect("builtin Run descriptor");
    let context = DispatchContext {
        session_id: Some("sess-c16".to_string()),
        workspace_root: Some(std::env::temp_dir().display().to_string()),
        host_control_available: true,
        tool_authorization_mode: Some("workspace_write".to_string()),
        ..Default::default()
    };
    let args = json!({ "command": "echo hi" });

    let allow_rule = ToolRule {
        matcher: ToolRuleMatcher::Exact("Run".to_string()),
        action: RuleAction::Allow,
        reason: Some("allow first".to_string()),
    };
    let ask_rule = ToolRule {
        matcher: ToolRuleMatcher::Exact("Run".to_string()),
        action: RuleAction::Ask,
        reason: Some("ask first".to_string()),
    };
    let deny_rule = ToolRule {
        matcher: ToolRuleMatcher::Exact("Run".to_string()),
        action: RuleAction::Deny,
        reason: Some("deny must win".to_string()),
    };

    // [Allow, Deny]：Deny 必须胜出，不得被前序 Allow 短路遮蔽。
    let allow_then_deny = GovernedPolicyEvaluator::new(vec![allow_rule.clone(), deny_rule.clone()]);
    let decision = allow_then_deny.evaluate_with_context(
        run_desc,
        &InvocationOrigin::Model,
        &args,
        &context,
    );
    assert_eq!(
        decision.verdict,
        PermissionVerdict::Deny,
        "[Allow, Deny] 必须判 Deny（Deny > Ask > Allow），实际 decision={decision:?}"
    );
    assert_eq!(decision.decision_source, "tool_rule_deny");

    // [Ask, Deny]：Deny 必须胜出，不得停在前序 Ask。
    let ask_then_deny = GovernedPolicyEvaluator::new(vec![ask_rule.clone(), deny_rule.clone()]);
    let decision = ask_then_deny.evaluate_with_context(
        run_desc,
        &InvocationOrigin::Model,
        &args,
        &context,
    );
    assert_eq!(
        decision.verdict,
        PermissionVerdict::Deny,
        "[Ask, Deny] 必须判 Deny（Deny > Ask > Allow），实际 decision={decision:?}"
    );
    assert_eq!(decision.decision_source, "tool_rule_deny");

    // 反向顺序守卫：[Deny, Allow] 同样判 Deny。
    let deny_then_allow = GovernedPolicyEvaluator::new(vec![deny_rule, allow_rule]);
    let decision = deny_then_allow.evaluate_with_context(
        run_desc,
        &InvocationOrigin::Model,
        &args,
        &context,
    );
    assert_eq!(
        decision.verdict,
        PermissionVerdict::Deny,
        "[Deny, Allow] 必须判 Deny，实际 decision={decision:?}"
    );
}

// ---------------------------------------------------------------------------
// C17：未挂 authorize_store 时工作区外读取必须 fail-closed
// ---------------------------------------------------------------------------

#[test]
fn c17_missing_authorize_store_fails_closed_for_out_of_workspace_read() {
    let workspace = TempDirGuard::new("c17-ws");
    let outside = TempDirGuard::new("c17-outside");
    let outside_file = outside.path().join("secret.txt");
    std::fs::write(&outside_file, "top secret").expect("write outside file");

    let snapshot = ToolRegistrySnapshot::builtin().expect("builtin snapshot");
    let read_desc = snapshot
        .descriptors
        .iter()
        .find(|descriptor| descriptor.identity.primitive_name == "workspace_read_file")
        .expect("builtin workspace_read_file descriptor");

    // 未挂 authorize_store 的评估器（生产装配巧合之外的 fail-closed 契约）。
    let evaluator = GovernedPolicyEvaluator::new(vec![]);
    let context = DispatchContext {
        session_id: Some("sess-c17".to_string()),
        workspace_root: Some(workspace.path().display().to_string()),
        host_control_available: true,
        tool_authorization_mode: Some("workspace_write".to_string()),
        ..Default::default()
    };
    let decision = evaluator.evaluate_with_context(
        read_desc,
        &InvocationOrigin::Model,
        &json!({ "path": outside_file.display().to_string() }),
        &context,
    );

    assert!(
        !matches!(decision.verdict, PermissionVerdict::Allow),
        "未挂 authorize_store 时工作区外文件读必须 fail-closed（ApprovalRequired/Deny），\
         不得因缺 store 落回 Allow；实际 decision={decision:?}"
    );
    assert!(
        matches!(
            decision.verdict,
            PermissionVerdict::ApprovalRequired | PermissionVerdict::Deny
        ),
        "fail-closed 结果必须是 ApprovalRequired 或 Deny，实际 decision={decision:?}"
    );
}

// ---------------------------------------------------------------------------
// C18：非法 ToolRule 正则必须在加载/构造期报错（不得静默不匹配）
// ---------------------------------------------------------------------------

#[test]
fn c18_invalid_tool_rule_regex_is_rejected_at_load_or_construction() {
    let tmp = TempDirGuard::new("c18-settings");
    let path = tmp.path().join("settings.json");
    let store = AppSettingsStore::with_path(path);

    let invalid_rule = ToolRule {
        matcher: ToolRuleMatcher::Regex("(unclosed".to_string()),
        action: RuleAction::Deny,
        reason: Some("invalid regex".to_string()),
    };

    // 当前 API 尚无 `ToolRuleMatcher` 的可失败构造/校验入口（契约点名“编译非法正则返回 Err”），
    // 因此这里固定当前 API 形态下最接近的可判定边界：设置加载/构造链路必须拒绝非法正则，
    // 而不是静默保存成“永不匹配”的 Deny 规则（那会等价于放行）。
    let result = store.save_view(AppSettings {
        tool_rules: vec![invalid_rule],
        ..Default::default()
    });
    let message = match &result {
        Ok(saved) => panic!(
            "非法 ToolRule 正则必须在加载/构造期报错，实际被静默接受：{saved:?}"
        ),
        Err(message) => message.clone(),
    };
    assert!(
        message.to_ascii_lowercase().contains("regex") || message.contains("正则"),
        "错误信息需指明非法正则，实际：{message}"
    );
}
