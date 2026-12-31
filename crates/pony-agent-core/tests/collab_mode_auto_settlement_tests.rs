//! 2027-01-01 协作模式 / 审批 follow-up 验收测试（C3 / K4-core）。
//!
//! 契约：`.tmp/dev-team/contract-collab-followups.md` 的 **C3**：
//! `HostControlPlane::collaboration_mode_set(session, CollaborationMode::Auto)` 必须
//! 结算本会话 pending 的 `Approval` 控制请求，并在返回投影里报告 `settledApprovals`。
//!
//! 红相纪律：夹具只走**既有 pub API**（真实 `GovernedDispatcher` + 注入时钟 + 真实
//! `HostControlPlane`），因此失败只可能是断言/缺字段，而非缺符号或编译错误。

use pony_agent_core::agent::ask_persistence::{AskLifecycleState, PersistedAsk};
use pony_agent_core::agent::control_plane::{HostControlPlane, HostControlPlaneBuilder};
use pony_agent_core::agent::dispatcher::GovernedDispatcher;
use pony_agent_core::agent::runtime::AgentRuntimeBuilder;
use pony_agent_core::agent::session::SessionStore;
use pony_agent_core::agent::tool_runtime::{
    FakeClock, PendingControlRequestKind, PendingControlRequestState, RuntimeClock,
};
use pony_agent_core::agent::tools::ToolRegistrySnapshot;
use pony_agent_core::CollaborationMode;
use serde_json::Value;
use std::sync::Arc;

// ─────────────────────────────────────────────────────────────────────────────
// 夹具
// ─────────────────────────────────────────────────────────────────────────────

struct ApprovalHarness {
    control_plane: HostControlPlane,
    dispatcher: Arc<GovernedDispatcher>,
}

fn approval_harness() -> ApprovalHarness {
    let registry =
        Arc::new(ToolRegistrySnapshot::builtin().expect("builtin tool registry must construct"));
    let clock: Arc<dyn RuntimeClock> = Arc::new(FakeClock::new(1_000));
    let dispatcher = Arc::new(GovernedDispatcher::new(registry, clock));
    let runtime = AgentRuntimeBuilder::new()
        .session_store(SessionStore::memory_only())
        .build();
    let control_plane = HostControlPlaneBuilder::new()
        .runtime(runtime)
        .ask_dispatcher(Arc::clone(&dispatcher))
        .build();
    ApprovalHarness {
        control_plane,
        dispatcher,
    }
}

/// 在 dispatcher 进程内 CAS store 里植入一条真实的 Pending `Approval` 控制请求
/// （走既有 `hydrate_persisted_ask` 公共面，保留真实 nonce/version CAS 事实）。
fn hydrate_pending_approval(
    harness: &ApprovalHarness,
    session_id: &str,
    request_id: &str,
    call_id: &str,
    run_id: &str,
    version: u64,
    nonce: &str,
) -> u64 {
    let record = PersistedAsk {
        request_id: request_id.to_string(),
        version,
        nonce: nonce.to_string(),
        session_id: session_id.to_string(),
        run_id: Some(run_id.to_string()),
        turn_id: format!("turn-{call_id}"),
        call_id: call_id.to_string(),
        kind: PendingControlRequestKind::Approval,
        prompt: "允许读取工作区外文件？".to_string(),
        options: vec![
            "允许一次".to_string(),
            "本会话允许".to_string(),
            "拒绝执行".to_string(),
        ],
        multi_select: false,
        intent: None,
        state: AskLifecycleState::Pending,
        created_at_ms: 1_000,
        answered_at_ms: None,
    };
    let pending = harness
        .dispatcher
        .hydrate_persisted_ask(&record, PendingControlRequestState::Pending);
    pending.version
}

fn pending_approval_count(control_plane: &HostControlPlane, session_id: &str) -> usize {
    match control_plane.list_pending_approvals(session_id) {
        Value::Array(items) => items.len(),
        other => panic!(
            "list_pending_approvals 必须返回 JSON 数组，实际 = {other}"
        ),
    }
}

fn settled_approvals(projection: &Value) -> Vec<Value> {
    match projection.get("settledApprovals") {
        Some(Value::Array(items)) => items.clone(),
        other => panic!(
            "C3：`collaboration_mode_set` 投影必须携带 `settledApprovals` 数组，实际 = {other:?}（完整投影 = {projection}）"
        ),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// C3（K4-core）：切 Auto 时结算本会话 pending 审批请求
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn auto_mode_settles_pending_approvals_and_reports_them_in_the_projection() {
    let harness = approval_harness();
    let session = "sess-collab-auto-settle-1";
    let version = hydrate_pending_approval(
        &harness,
        session,
        "control-approval-settle-1",
        "call-approval-settle-1",
        "run-approval-settle-1",
        4,
        "nonce-approval-settle-1",
    );
    assert_eq!(
        pending_approval_count(&harness.control_plane, session),
        1,
        "前置：宿主必须能列出该会话的 1 条待决审批"
    );

    let projection = harness
        .control_plane
        .collaboration_mode_set(session, CollaborationMode::Auto)
        .expect("C3：切至自动模式必须成功");

    assert_eq!(
        projection.get("mode").and_then(Value::as_str),
        Some("auto"),
        "C3：投影 mode 必须为 auto，实际投影 = {projection}"
    );
    assert!(
        projection.get("settledAsks").and_then(Value::as_array).is_some(),
        "C3：`settledAsks` 字段语义与格式必须逐字不变（仍为数组），实际投影 = {projection}"
    );

    let settled = settled_approvals(&projection);
    assert_eq!(
        settled.len(),
        1,
        "C3：本会话 1 条 pending Approval 必须被结算并记入 settledApprovals，实际 = {settled:?}"
    );
    let item = &settled[0];
    assert_eq!(
        item.get("requestId").and_then(Value::as_str),
        Some("control-approval-settle-1"),
        "C3：settledApprovals 元素必须携带 requestId，实际 = {item}"
    );
    assert_eq!(
        item.get("runId").and_then(Value::as_str),
        Some("run-approval-settle-1"),
        "C3：settledApprovals 元素必须携带 runId，实际 = {item}"
    );
    assert_eq!(
        item.get("callId").and_then(Value::as_str),
        Some("call-approval-settle-1"),
        "C3：settledApprovals 元素必须携带 callId，实际 = {item}"
    );
    assert_eq!(
        item.get("version").and_then(Value::as_u64),
        Some(version),
        "C3：settledApprovals 元素必须携带结算时的 CAS version，实际 = {item}"
    );
    assert_eq!(
        pending_approval_count(&harness.control_plane, session),
        0,
        "C3：结算后 list_pending_approvals(session) 必须为空"
    );
}

#[test]
fn auto_mode_settles_every_pending_approval_of_the_session() {
    let harness = approval_harness();
    let session = "sess-collab-auto-multi-1";
    hydrate_pending_approval(
        &harness,
        session,
        "control-approval-multi-1",
        "call-approval-multi-1",
        "run-approval-multi-1",
        1,
        "nonce-approval-multi-1",
    );
    hydrate_pending_approval(
        &harness,
        session,
        "control-approval-multi-2",
        "call-approval-multi-2",
        "run-approval-multi-2",
        2,
        "nonce-approval-multi-2",
    );
    assert_eq!(
        pending_approval_count(&harness.control_plane, session),
        2,
        "前置：该会话存在 2 条待决审批"
    );

    let projection = harness
        .control_plane
        .collaboration_mode_set(session, CollaborationMode::Auto)
        .expect("C3：切至自动模式必须成功");
    let settled = settled_approvals(&projection);

    assert_eq!(
        settled.len(),
        2,
        "C3：必须逐条结算本会话全部 pending 审批（不得只结算首条），实际 = {settled:?}"
    );
    let mut ids: Vec<String> = settled
        .iter()
        .map(|item| {
            item.get("requestId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        })
        .collect();
    ids.sort();
    assert_eq!(
        ids,
        vec![
            "control-approval-multi-1".to_string(),
            "control-approval-multi-2".to_string()
        ],
        "C3：settledApprovals 必须包含两条被结算的 requestId，实际 = {settled:?}"
    );
    assert_eq!(
        pending_approval_count(&harness.control_plane, session),
        0,
        "C3：结算后不得残留任何待决审批"
    );
}

#[test]
fn repeated_auto_switch_is_idempotent_and_reports_no_settled_approvals() {
    let harness = approval_harness();
    let session = "sess-collab-auto-idem-1";
    hydrate_pending_approval(
        &harness,
        session,
        "control-approval-idem-1",
        "call-approval-idem-1",
        "run-approval-idem-1",
        3,
        "nonce-approval-idem-1",
    );

    let first = harness
        .control_plane
        .collaboration_mode_set(session, CollaborationMode::Auto)
        .expect("C3：首次切至自动模式必须成功");
    assert_eq!(
        settled_approvals(&first).len(),
        1,
        "前置：首次切换应结算 1 条审批"
    );

    let second = harness
        .control_plane
        .collaboration_mode_set(session, CollaborationMode::Auto)
        .expect("C3：再次切至自动模式必须成功");
    let settled_again = settled_approvals(&second);
    assert!(
        settled_again.is_empty(),
        "C3（幂等）：已结算的审批不得再次出现在 settledApprovals，实际 = {settled_again:?}"
    );
    assert_eq!(
        pending_approval_count(&harness.control_plane, session),
        0,
        "C3（幂等）：重复切换后仍不得有 pending 审批残留"
    );
}

#[test]
fn auto_mode_settlement_is_scoped_and_never_touches_other_sessions() {
    let harness = approval_harness();
    let session_a = "sess-collab-auto-scope-a";
    let session_b = "sess-collab-auto-scope-b";
    hydrate_pending_approval(
        &harness,
        session_a,
        "control-approval-scope-a",
        "call-approval-scope-a",
        "run-approval-scope-a",
        1,
        "nonce-approval-scope-a",
    );
    hydrate_pending_approval(
        &harness,
        session_b,
        "control-approval-scope-b",
        "call-approval-scope-b",
        "run-approval-scope-b",
        1,
        "nonce-approval-scope-b",
    );

    let projection = harness
        .control_plane
        .collaboration_mode_set(session_a, CollaborationMode::Auto)
        .expect("C3：切至自动模式必须成功");
    let settled = settled_approvals(&projection);

    assert_eq!(
        settled.len(),
        1,
        "C3（隔离）：只允许结算本会话审批，实际 = {settled:?}"
    );
    assert_eq!(
        settled[0].get("requestId").and_then(Value::as_str),
        Some("control-approval-scope-a"),
        "C3（隔离）：settledApprovals 只应含本会话请求"
    );
    assert_eq!(
        pending_approval_count(&harness.control_plane, session_a),
        0,
        "C3（隔离）：本会话审批必须已结算"
    );
    assert_eq!(
        pending_approval_count(&harness.control_plane, session_b),
        1,
        "C3（隔离）：其它会话的 pending 审批必须原样保留"
    );
}

#[test]
fn standard_and_plan_branches_report_empty_settled_approvals() {
    let harness = approval_harness();
    let session = "sess-collab-standard-plan-1";
    hydrate_pending_approval(
        &harness,
        session,
        "control-approval-std-1",
        "call-approval-std-1",
        "run-approval-std-1",
        1,
        "nonce-approval-std-1",
    );

    let standard = harness
        .control_plane
        .collaboration_mode_set(session, CollaborationMode::Standard)
        .expect("C3：切至审批模式必须成功");
    let standard_settled = settled_approvals(&standard);
    assert!(
        standard_settled.is_empty(),
        "C3：Standard 分支 settledApprovals 恒为 []，实际 = {standard_settled:?}"
    );
    assert_eq!(
        pending_approval_count(&harness.control_plane, session),
        1,
        "C3：Standard 分支不得结算任何审批"
    );

    let plan = harness
        .control_plane
        .collaboration_mode_set(session, CollaborationMode::Plan)
        .expect("C3：切至规划模式必须成功");
    let plan_settled = settled_approvals(&plan);
    assert!(
        plan_settled.is_empty(),
        "C3：Plan 分支 settledApprovals 恒为 []，实际 = {plan_settled:?}"
    );
    assert_eq!(
        pending_approval_count(&harness.control_plane, session),
        1,
        "C3：Plan 分支不得结算任何审批"
    );
}
