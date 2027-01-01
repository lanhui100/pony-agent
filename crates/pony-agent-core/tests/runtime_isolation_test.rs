//! 单进程多实例并发隔离集成测试（Stage 1 / 缺口 3 验收）。
//!
//! 验证不同 `RuntimeIsolationScope` 实例在并发线程中使用相同 `session_id` / `turn_id` 时：
//! - 事件持久化、冲刷通道与事件序号（`TurnFlowRegistry`）零串扰；
//! - 结算推送监听器、团队状态与子代理事件观察者（`TeamRegistry` / `settlement`）零串扰；
//! - 限额覆写（`RuntimeLimitsOverride`）互不影响且 panic 安全/嵌套安全自动恢复；
//! - `AgentRuntimeBuilder::isolation_scope` 与 `team_registry` 任意调用顺序均保持指针一致。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};

use pony_agent_core::agent::orchestration::{
    record_subagent_settlement, register_settlement_signal_listener, SubagentSettlementNotice,
};
use pony_agent_core::agent::orchestration_registry::TeamRegistry;
use pony_agent_core::agent::runtime::{
    max_tool_followups_per_turn, AgentRuntimeBuilder, RuntimeLimitsOverride,
};
use pony_agent_core::agent::runtime_isolation::{active_isolation_scope, RuntimeIsolationScope};
use pony_agent_core::agent::subagent_runtime::{
    forward_subagent_event_to_observer, set_subagent_event_observer,
};
use pony_agent_core::agent::turn_flow::TurnEventSink;
use pony_agent_core::agent::turn_flow_registry::{
    active_turn_flow_registry, dispatch_event_persist, flush_session_buffered_events,
    register_event_flush, register_event_persist,
};
use pony_protocol::turn_event::TurnEvent;

fn sample_stream_event(turn_id: &str) -> pony_agent_core::agent::runtime::TurnStreamEvent {
    serde_json::from_value(serde_json::json!({
        "turnId": turn_id,
        "kind": "delta"
    }))
    .expect("valid TurnStreamEvent")
}

struct CountingSink(Arc<AtomicUsize>);

impl TurnEventSink for CountingSink {
    fn emit(&self, _name: &str, _payload: pony_agent_core::agent::runtime::TurnStreamEvent) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn concurrent_isolation_scopes_have_zero_cross_talk() {
    let barrier = Arc::new(Barrier::new(2));

    let scope_a = Arc::new(
        RuntimeIsolationScope::new().with_limits(RuntimeLimitsOverride {
            max_tool_followups: Some(3),
            max_tool_hops: Some(7),
            parallel_tools_enabled: Some(true),
            ..RuntimeLimitsOverride::default()
        }),
    );
    let scope_b = Arc::new(
        RuntimeIsolationScope::new().with_limits(RuntimeLimitsOverride {
            max_tool_followups: Some(11),
            max_tool_hops: Some(19),
            parallel_tools_enabled: Some(false),
            ..RuntimeLimitsOverride::default()
        }),
    );

    let persist_a = Arc::new(AtomicUsize::new(0));
    let persist_b = Arc::new(AtomicUsize::new(0));
    let settle_a = Arc::new(AtomicUsize::new(0));
    let settle_b = Arc::new(AtomicUsize::new(0));
    let obs_a = Arc::new(AtomicUsize::new(0));
    let obs_b = Arc::new(AtomicUsize::new(0));

    let b1 = Arc::clone(&barrier);
    let sa = Arc::clone(&scope_a);
    let pa = Arc::clone(&persist_a);
    let sla = Arc::clone(&settle_a);
    let oa = Arc::clone(&obs_a);
    let t1 = std::thread::spawn(move || {
        sa.enter_arc(|| {
            assert!(active_isolation_scope().is_some_and(|cur| Arc::ptr_eq(&cur, &sa)));
            let pa_cb = Arc::clone(&pa);
            register_event_persist(Arc::new(move |_, _, _, _| {
                pa_cb.fetch_add(1, Ordering::SeqCst);
            }));
            register_event_flush(Arc::new(|_| Ok(101)));

            let sla_cb = Arc::clone(&sla);
            let _lid = register_settlement_signal_listener(Arc::new(move |_| {
                sla_cb.fetch_add(1, Ordering::SeqCst);
                true
            }));
            set_subagent_event_observer(Arc::new(CountingSink(Arc::clone(&oa))));

            b1.wait();

            assert_eq!(max_tool_followups_per_turn(), 3);
            assert_eq!(active_turn_flow_registry().next_turn_event_sequence("same-turn"), 1);
            assert_eq!(active_turn_flow_registry().next_turn_event_sequence("same-turn"), 2);
            for i in 0..5 {
                dispatch_event_persist(
                    "shared-session-id",
                    &format!("turn-{i}"),
                    TurnEvent::TurnStart {
                        turn_id: format!("turn-{i}"),
                    },
                    false,
                );
            }
            assert_eq!(flush_session_buffered_events("shared-session-id"), Ok(101));

            record_subagent_settlement(SubagentSettlementNotice {
                parent_session_id: "shared-session-id".to_string(),
                subagent_id: "run-a".to_string(),
                description: "worker-a".to_string(),
                stop_reason: "completed".to_string(),
                output_preview: Some("done-a".to_string()),
                error: None,
                settled_at_ms: 1,
                actor_kind: None,
            });
            forward_subagent_event_to_observer(
                "agent:delta",
                &sample_stream_event("turn-obs"),
            );
            b1.wait();
        });
    });

    let b2 = Arc::clone(&barrier);
    let sb = Arc::clone(&scope_b);
    let pb = Arc::clone(&persist_b);
    let slb = Arc::clone(&settle_b);
    let ob = Arc::clone(&obs_b);
    let t2 = std::thread::spawn(move || {
        sb.enter_arc(|| {
            assert!(active_isolation_scope().is_some_and(|cur| Arc::ptr_eq(&cur, &sb)));
            let pb_cb = Arc::clone(&pb);
            register_event_persist(Arc::new(move |_, _, _, _| {
                pb_cb.fetch_add(1, Ordering::SeqCst);
            }));
            register_event_flush(Arc::new(|_| Ok(202)));

            let slb_cb = Arc::clone(&slb);
            let _lid = register_settlement_signal_listener(Arc::new(move |_| {
                slb_cb.fetch_add(1, Ordering::SeqCst);
                true
            }));
            set_subagent_event_observer(Arc::new(CountingSink(Arc::clone(&ob))));

            b2.wait();

            assert_eq!(max_tool_followups_per_turn(), 11);
            assert_eq!(active_turn_flow_registry().next_turn_event_sequence("same-turn"), 1);
            for i in 0..3 {
                dispatch_event_persist(
                    "shared-session-id",
                    &format!("turn-{i}"),
                    TurnEvent::TurnStart {
                        turn_id: format!("turn-{i}"),
                    },
                    false,
                );
            }
            assert_eq!(flush_session_buffered_events("shared-session-id"), Ok(202));

            record_subagent_settlement(SubagentSettlementNotice {
                parent_session_id: "shared-session-id".to_string(),
                subagent_id: "run-b".to_string(),
                description: "worker-b".to_string(),
                stop_reason: "completed".to_string(),
                output_preview: Some("done-b".to_string()),
                error: None,
                settled_at_ms: 2,
                actor_kind: None,
            });
            forward_subagent_event_to_observer(
                "agent:delta",
                &sample_stream_event("turn-obs"),
            );
            forward_subagent_event_to_observer(
                "agent:delta",
                &sample_stream_event("turn-obs"),
            );
            b2.wait();
        });
    });

    t1.join().expect("thread A joined");
    t2.join().expect("thread B joined");

    assert_eq!(persist_a.load(Ordering::SeqCst), 5);
    assert_eq!(persist_b.load(Ordering::SeqCst), 3);
    assert_eq!(settle_a.load(Ordering::SeqCst), 1);
    assert_eq!(settle_b.load(Ordering::SeqCst), 1);
    assert_eq!(obs_a.load(Ordering::SeqCst), 1);
    assert_eq!(obs_b.load(Ordering::SeqCst), 2);
}

#[test]
fn isolation_scope_restores_previous_binding_after_panic_and_nesting() {
    let outer = Arc::new(
        RuntimeIsolationScope::new().with_limits(RuntimeLimitsOverride {
            max_tool_followups: Some(4),
            ..RuntimeLimitsOverride::default()
        }),
    );
    let inner = Arc::new(
        RuntimeIsolationScope::new().with_limits(RuntimeLimitsOverride {
            max_tool_followups: Some(2),
            ..RuntimeLimitsOverride::default()
        }),
    );
    let baseline = max_tool_followups_per_turn();
    assert!(active_isolation_scope().is_none());

    outer.enter_arc(|| {
        assert_eq!(max_tool_followups_per_turn(), 4);
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            inner.enter_arc(|| {
                assert_eq!(max_tool_followups_per_turn(), 2);
                assert!(active_isolation_scope().is_some_and(|cur| Arc::ptr_eq(&cur, &inner)));
                panic!("simulated panic inside nested isolation scope");
            });
        }));
        assert!(res.is_err());
        assert_eq!(max_tool_followups_per_turn(), 4);
        assert!(active_isolation_scope().is_some_and(|cur| Arc::ptr_eq(&cur, &outer)));
    });

    assert_eq!(max_tool_followups_per_turn(), baseline);
    assert!(active_isolation_scope().is_none());
}

#[test]
fn runtime_builder_keeps_isolation_scope_and_team_registry_consistent_in_both_orders() {
    let scope = Arc::new(
        RuntimeIsolationScope::new().with_limits(RuntimeLimitsOverride {
            max_tool_followups: Some(6),
            ..RuntimeLimitsOverride::default()
        }),
    );
    let custom_team = Arc::new(TeamRegistry::new());

    // 顺序 1：先 isolation_scope 再 team_registry，后者覆盖且两者保持一致。
    let rt1 = AgentRuntimeBuilder::new()
        .isolation_scope(Arc::clone(&scope))
        .team_registry(Arc::clone(&custom_team))
        .build();
    assert!(Arc::ptr_eq(rt1.team_registry(), &custom_team));
    assert!(Arc::ptr_eq(
        &rt1.isolation_scope().expect("scope set").team_registry,
        &custom_team
    ));
    assert_eq!(rt1.with_isolation_scope(max_tool_followups_per_turn), 6);

    // 顺序 2：先 team_registry 再 isolation_scope，后者生效且两者保持一致。
    let rt2 = AgentRuntimeBuilder::new()
        .team_registry(Arc::clone(&custom_team))
        .isolation_scope(Arc::clone(&scope))
        .build();
    assert!(Arc::ptr_eq(rt2.team_registry(), &scope.team_registry));
    assert!(Arc::ptr_eq(
        &rt2.isolation_scope().expect("scope set").team_registry,
        &scope.team_registry
    ));
}

#[test]
fn host_control_plane_shares_runtime_team_registry_and_isolates_from_default() {
    use pony_agent_core::agent::control_plane::HostControlPlane;
    use pony_agent_core::agent::orchestration::{
        list_agents_for_session, list_subagent_runs_for_session, register_subagent_run,
        spawn_teammate_in_workspace_with_provider_for_host_as, SpawnTeammateArgs, TeamCaller,
    };

    let known_reg = Arc::new(TeamRegistry::new());
    let runtime_a = AgentRuntimeBuilder::new()
        .team_registry(Arc::clone(&known_reg))
        .build();
    let plane_a = HostControlPlane::with_runtime(runtime_a);
    assert!(
        Arc::ptr_eq(plane_a.team_registry(), &known_reg),
        "HostControlPlane must bind directly to its AgentRuntime's TeamRegistry"
    );
    let plane_b = HostControlPlane::builder().build();
    assert!(!Arc::ptr_eq(plane_a.team_registry(), plane_b.team_registry()));

    let host_sid = "host-cp-team-reg-test";
    plane_a.with_team_registry(|| {
        let caller = TeamCaller::from_session(Some(host_sid));
        let spawned = spawn_teammate_in_workspace_with_provider_for_host_as(
            SpawnTeammateArgs {
                name: "linus".to_string(),
                role: Some("审计".to_string()),
                description: "排查多智能体面板可见性".to_string(),
                prompt: String::new(),
                context: Some("fresh".to_string()),
                provider_id: None,
                model_id: None,
                model: None,
                tier: None,
                required_capabilities: None,
                reasoning_effort: None,
                write_scopes: None,
                allowed_tools: None,
                use_worktree: None,
                preset: None,
                timeout: None,
                external_agent: None,
            },
            None,
            None,
            Some(host_sid),
            &caller,
        )
        .expect("spawn_teammate in plane_a must succeed");
        assert_eq!(spawned.member.target, "linus");
        register_subagent_run("subagent-cp-reg-1", "核查桌面端", Some(host_sid));
    });

    // plane_a 经 with_team_registry 可读到自己名下的队友和子智能体
    let (roster_a, runs_a) = plane_a.with_team_registry(|| {
        (
            list_agents_for_session(host_sid).expect("roster A"),
            list_subagent_runs_for_session(host_sid),
        )
    });
    assert!(roster_a.agents.iter().any(|m| m.target == "linus"));
    assert!(runs_a.iter().any(|r| r.session_id == "subagent-cp-reg-1"));

    // plane_b 与全局默认槽位均不可见（彻底隔离，不串话）
    let (roster_b, runs_b) = plane_b.with_team_registry(|| {
        (
            list_agents_for_session(host_sid).expect("roster B"),
            list_subagent_runs_for_session(host_sid),
        )
    });
    assert!(roster_b.agents.is_empty());
    assert!(runs_b.is_empty());
    assert!(list_agents_for_session(host_sid).expect("default roster").agents.is_empty());
    assert!(list_subagent_runs_for_session(host_sid).is_empty());
}
