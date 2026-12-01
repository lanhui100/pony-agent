//! P0 基础设施演进验收测试（对应 docs/architecture/infra-evolution-blueprint.md §3 P0-1/P0-2/P0-3）。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use pony_agent_core::agent::agent_state::{AgentAllowedAction, AgentRuntimeStateKind};
use pony_agent_core::agent::control_plane::HostControlPlane;
use pony_agent_core::agent::orchestration::SubagentRunStatus;
use pony_agent_core::agent::provider::ProviderCooldownEntry;

#[test]
fn p0_1_two_control_planes_have_isolated_cooldown_and_subagent_scopes() {
    let plane_a = HostControlPlane::new();
    let plane_b = HostControlPlane::new();

    // 1. Provider 冷却隔离：A 冷却某个 provider，B 不受影响。
    plane_a.cooldown_registry().enter(
        "openai::gpt-5",
        ProviderCooldownEntry {
            until_unix_ms: u64::MAX / 2,
            class: "rate_limited",
            retry_after_s: Some(60),
        },
    );
    assert!(plane_a.cooldown_registry().remaining("openai::gpt-5").is_some());
    assert!(plane_b.cooldown_registry().remaining("openai::gpt-5").is_none());

    // 2. 子代理并发域隔离：A 设上限 1 并占满，B 仍可正常获取许可。
    assert_eq!(plane_a.subagent_scope().set_max_concurrent(Some(1)), 1);
    assert_eq!(plane_b.subagent_scope().set_max_concurrent(Some(2)), 2);

    let _guard_a = plane_a
        .subagent_scope()
        .gate_enter("task for plane A")
        .expect("plane A first slot succeeds");
    assert_eq!(
        plane_a.subagent_scope().gate_enter("second task for A").err().as_deref(),
        Some("subagent_busy")
    );

    let _guard_b1 = plane_b
        .subagent_scope()
        .gate_enter("task 1 for plane B")
        .expect("plane B unaffected by plane A saturation");
    let _guard_b2 = plane_b
        .subagent_scope()
        .gate_enter("task 2 for plane B")
        .expect("plane B second slot succeeds");
    assert_eq!(plane_a.subagent_scope().inflight(), 1);
    assert_eq!(plane_b.subagent_scope().inflight(), 2);
}

#[test]
fn p0_2_cancel_session_tree_cascades_to_descendants_within_budget() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    rt.block_on(async {
        let plane = HostControlPlane::new();
        let root_tok = plane.cancel_tree().ensure_session_token("parent-sess");
        let child_tok = plane
            .cancel_tree()
            .attach_child_session("parent-sess", "subagent-child");
        let grand_tok = plane
            .cancel_tree()
            .attach_child_session("subagent-child", "subagent-grandchild");

        let cleaned = Arc::new(AtomicUsize::new(0));
        for tok in [&root_tok, &child_tok, &grand_tok] {
            let c = Arc::clone(&cleaned);
            tok.on_cancel(move || {
                c.fetch_add(1, Ordering::SeqCst);
            });
        }

        let async_grand = tokio::spawn(async move {
            grand_tok.cancelled().await;
        });

        tokio::task::yield_now().await;
        let count = plane.cancel_session_tree("parent-sess");
        assert_eq!(count, 3);
        assert_eq!(cleaned.load(Ordering::SeqCst), 3);

        tokio::time::timeout(std::time::Duration::from_millis(500), async_grand)
            .await
            .expect("descendant async task must abort well within 1s SLA")
            .expect("join ok");

        // 取消后权威运行状态同步转为 Interrupted
        let snap = plane.get_agent_state("parent-sess");
        assert_eq!(snap.state, AgentRuntimeStateKind::Interrupted);
        assert!(snap.allowed_actions.contains(&AgentAllowedAction::Resume));
    });
}

#[test]
fn p0_3_unified_agent_state_lease_expiry_and_subagent_waiting_approval() {
    let plane = HostControlPlane::new();

    // 默认空闲
    let idle = plane.get_agent_state_at("sess-42", 10_000);
    assert_eq!(idle.state, AgentRuntimeStateKind::Idle);

    // 标记 Working（租约 30s）
    plane.agent_state_tracker().mark_working(
        "sess-42",
        Some("executing_tool:publish".to_string()),
        10_000,
        Some(30_000),
    );
    let working = plane.get_agent_state_at("sess-42", 25_000);
    assert_eq!(working.state, AgentRuntimeStateKind::Working);
    assert_eq!(
        working.phase_detail.as_deref(),
        Some("executing_tool:publish")
    );

    // 心跳续期后仍为 Working
    plane.agent_state_tracker().heartbeat(
        "sess-42",
        Some("calling_model".to_string()),
        35_000,
        Some(30_000),
    );
    assert_eq!(
        plane.get_agent_state_at("sess-42", 50_000).state,
        AgentRuntimeStateKind::Working
    );

    // 租约过期（65_000）后自动转为 Interrupted，杜绝僵尸 Working
    let stale = plane.get_agent_state_at("sess-42", 65_000);
    assert_eq!(stale.state, AgentRuntimeStateKind::Interrupted);
    assert_eq!(
        stale.blocking_reason.as_deref(),
        Some("heartbeat_lease_expired")
    );

    // 子代理状态支持 WaitingApproval 且触发人工关注
    assert!(SubagentRunStatus::WaitingApproval.is_running());
    assert!(SubagentRunStatus::WaitingApproval.needs_attention());
}
