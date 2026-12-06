//! P0-A + P0-B 基础设施演进验收与对抗审查回归测试（对应 docs/architecture/infra-evolution-blueprint.md §3）。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use pony_agent_core::agent::agent_state::{AgentAllowedAction, AgentRuntimeStateKind};
use pony_agent_core::agent::control_plane::HostControlPlane;
use pony_agent_core::agent::orchestration::{
    list_subagent_runs_for_session, register_subagent_run, set_subagent_run_status, SubagentRunStatus,
};
use pony_agent_core::agent::provider::ProviderCooldownEntry;
use pony_agent_core::agent::subagent_runtime::{
    HostTurnEngine, SubagentRunRequest, SubagentTurnEngine,
};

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

    // 2. 子代理并发域隔离 + HostTurnEngine::with_scope 真实接线：
    assert_eq!(plane_a.subagent_scope().set_max_concurrent(Some(1)), 1);
    assert_eq!(plane_b.subagent_scope().set_max_concurrent(Some(2)), 2);

    let guard_a = plane_a
        .subagent_scope()
        .gate_enter("task for plane A")
        .expect("plane A first slot succeeds");
    // HostTurnEngine 绑定 plane_a 的 scope 时，应因 plane_a 已满直接返回 subagent_busy
    let engine_a = HostTurnEngine::new().with_scope(Arc::clone(plane_a.subagent_scope()));
    let busy = engine_a.run_turn_request(&SubagentRunRequest::new("blocked task", 1_000));
    assert_eq!(busy.err().as_deref(), Some("subagent_busy"));

    // plane_b 完全不受 plane_a 饱和影响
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

    // Guard Drop 归还许可后可重新准入，且 oversize 校验生效
    drop(guard_a);
    assert_eq!(plane_a.subagent_scope().inflight(), 0);
    let huge = "x".repeat(200_001);
    assert_eq!(
        plane_a.subagent_scope().gate_enter(&huge).err().as_deref(),
        Some("prompt_too_large")
    );
}

#[test]
fn p0_2_cancel_session_tree_cascades_and_updates_descendant_states() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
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

        // 三个会话都处于活跃 Working 态
        plane
            .agent_state_tracker()
            .mark_working("parent-sess", Some("root".to_string()), 1_000, Some(30_000));
        plane
            .agent_state_tracker()
            .mark_working("subagent-child", Some("child".to_string()), 1_000, Some(30_000));
        plane.agent_state_tracker().mark_working(
            "subagent-grandchild",
            Some("grand".to_string()),
            1_000,
            Some(30_000),
        );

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

        let count = plane.cancel_session_tree("parent-sess");
        assert_eq!(count, 3);
        assert_eq!(cleaned.load(Ordering::SeqCst), 3);

        tokio::time::timeout(std::time::Duration::from_millis(500), async_grand)
            .await
            .expect("descendant async task must abort well within 1s SLA")
            .expect("join ok");

        // 根、子、孙三个会话的权威运行状态全部同步转为 Interrupted
        for sid in ["parent-sess", "subagent-child", "subagent-grandchild"] {
            let snap = plane.get_agent_state(sid);
            assert_eq!(snap.state, AgentRuntimeStateKind::Interrupted, "session={sid}");
            assert!(snap.allowed_actions.contains(&AgentAllowedAction::Resume));
        }

        // 未注册 cancel_tree 的活跃会话被 cancel_session_tree 时，同样无条件标为 Interrupted
        plane
            .agent_state_tracker()
            .mark_working("unregistered-sess", None, 1_000, Some(30_000));
        assert_eq!(plane.cancel_session_tree("unregistered-sess"), 0);
        assert_eq!(
            plane.get_agent_state("unregistered-sess").state,
            AgentRuntimeStateKind::Interrupted
        );
    });
}

#[test]
fn p0_3_unified_agent_state_lease_cooldown_heartbeat_and_subagent_waiting_approval() {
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
    assert!(plane
        .agent_state_tracker()
        .heartbeat(
            "sess-42",
            Some("calling_model".to_string()),
            35_000,
            Some(30_000),
        )
        .is_some());
    assert_eq!(
        plane.get_agent_state_at("sess-42", 50_000).state,
        AgentRuntimeStateKind::Working
    );

    // 租约过期（65_000）后自动转为 Interrupted，且迟到心跳无法复活
    let stale = plane.get_agent_state_at("sess-42", 65_000);
    assert_eq!(stale.state, AgentRuntimeStateKind::Interrupted);
    assert_eq!(stale.updated_at_ms, 65_000);
    assert!(plane
        .agent_state_tracker()
        .heartbeat("sess-42", None, 66_000, Some(30_000))
        .is_none());

    // Cooldown 到期后自动恢复 Idle
    plane.agent_state_tracker().mark_cooldown(
        "sess-cd",
        Some("rate_limited".to_string()),
        Some(20_000),
        10_000,
    );
    assert_eq!(
        plane.get_agent_state_at("sess-cd", 15_000).state,
        AgentRuntimeStateKind::Cooldown
    );
    assert_eq!(
        plane.get_agent_state_at("sess-cd", 20_000).state,
        AgentRuntimeStateKind::Idle
    );

    // 子代理状态通过显式写入口切入 WaitingApproval，且同时满足 is_running + needs_attention
    register_subagent_run("subagent-p0-wait", "发帖审批任务", Some("parent-p0"));
    set_subagent_run_status(
        "subagent-p0-wait",
        SubagentRunStatus::WaitingApproval,
        None,
    );
    let listed = list_subagent_runs_for_session("parent-p0");
    let run = listed
        .iter()
        .find(|r| r.session_id == "subagent-p0-wait")
        .expect("registered subagent run exists");
    assert_eq!(run.status, SubagentRunStatus::WaitingApproval);
    assert!(run.status.is_running());
    assert!(run.status.needs_attention());
}


#[test]
fn p0_b_pending_ask_yields_waiting_approval_unless_overridden_by_newer_terminal_state() {
    use pony_agent_core::agent::ask_persistence::{
        AskLifecycleState, AskPersistenceStore, PersistedAsk,
    };
    use pony_protocol::control_types::PendingControlRequestKind;
    use std::sync::Mutex;

    struct InMemAskStore(Mutex<Vec<PersistedAsk>>);
    impl AskPersistenceStore for InMemAskStore {
        fn load_pending(&self, session_id: &str) -> Result<Vec<PersistedAsk>, String> {
            Ok(self
                .0
                .lock()
                .unwrap()
                .iter()
                .filter(|a| a.session_id == session_id && a.state == AskLifecycleState::Pending)
                .cloned()
                .collect())
        }
        fn upsert(&self, ask: &PersistedAsk) -> Result<(), String> {
            self.0.lock().unwrap().push(ask.clone());
            Ok(())
        }
        fn supersede_pending_on_user_message(&self, _session_id: &str, _now_ms: u64) -> Result<usize, String> {
            Ok(0)
        }
        fn gc_orphans(&self, _live_sessions: &[String], _now_ms: u64) -> Result<usize, String> {
            Ok(0)
        }
    }

    let ask = PersistedAsk {
        request_id: "ask-1".to_string(),
        version: 1,
        nonce: "nonce-1".to_string(),
        session_id: "sess-ask".to_string(),
        run_id: None,
        turn_id: "turn-1".to_string(),
        call_id: "call-1".to_string(),
        kind: PendingControlRequestKind::Approval,
        prompt: "Approve publish?".to_string(),
        options: vec![],
        multi_select: false,
        intent: None,
        state: AskLifecycleState::Pending,
        created_at_ms: 10_000,
        answered_at_ms: None,
    };
    let store = Arc::new(InMemAskStore(Mutex::new(vec![ask])));
    let plane = pony_agent_core::agent::control_plane::HostControlPlaneBuilder::new().ask_store(store).build();

    // 反向边界 1：早于审批单的旧 Interrupted（9_000 < 10_000）不得掩盖新 pending_ask
    plane
        .agent_state_tracker()
        .mark_interrupted("sess-ask", Some("older_stop".to_string()), 9_000);
    let waiting = plane.get_agent_state_at("sess-ask", 11_000);
    assert_eq!(waiting.state, AgentRuntimeStateKind::WaitingApproval);
    assert_eq!(waiting.pending_ask_id.as_deref(), Some("ask-1"));

    // 反向边界 2：非终态 Working（即便 updated_at_ms > ask.created_at_ms）不得覆盖 WaitingApproval
    plane
        .agent_state_tracker()
        .mark_working("sess-ask", None, 11_500, Some(30_000));
    assert_eq!(
        plane.get_agent_state_at("sess-ask", 11_600).state,
        AgentRuntimeStateKind::WaitingApproval
    );

    // 当用户取消会话产生更晚的 Interrupted（12_000 >= 10_000）时，终态优先，不被陈旧待决单掩盖
    plane
        .agent_state_tracker()
        .mark_interrupted("sess-ask", Some("user_cancelled".to_string()), 12_000);
    assert_eq!(
        plane.get_agent_state_at("sess-ask", 12_500).state,
        AgentRuntimeStateKind::Interrupted
    );

    // 较晚的 Failed 终态（13_000 >= 10_000）同样优先于陈旧待决单
    plane
        .agent_state_tracker()
        .mark_failed("sess-ask", Some("fatal".to_string()), 13_000);
    assert_eq!(
        plane.get_agent_state_at("sess-ask", 13_500).state,
        AgentRuntimeStateKind::Failed
    );
}

#[test]
fn p0_c_goal_scope_and_provider_manager_cooldown_are_instance_isolated() {
    use pony_agent_core::agent::config::{ProviderRegistryStore, ProviderSelectionResolver};
    use pony_agent_core::agent::provider::{cooldown_key_for, ProviderCooldownEntry, ProviderManager};
    use pony_storage::goal::{CreateGoalArgs, GetGoalArgs, GoalStoreScope};

    let plane_a = HostControlPlane::new();
    let plane_b = HostControlPlane::new();

    // 1. GoalStoreScope 隔离：plane_a 创建的目标不会串入 plane_b 或进程级全局作用域
    let created = plane_a
        .goal_scope()
        .create_goal(CreateGoalArgs {
            session_id: Some("sess-goal-iso".to_string()),
            objective: "verify isolated goal scope".to_string(),
            max_goal_rounds: Some(3),
        })
        .expect("create goal in plane_a");
    assert_eq!(created.goal.objective, "verify isolated goal scope");
    assert!(
        plane_b
            .goal_scope()
            .get_goal(GetGoalArgs {
                session_id: Some("sess-goal-iso".to_string()),
            })
            .expect("query plane_b")
            .goal
            .is_none()
    );
    assert!(
        GoalStoreScope::global()
            .get_goal(GetGoalArgs {
                session_id: Some("sess-goal-iso".to_string()),
            })
            .expect("query global")
            .goal
            .is_none()
    );

    // 2. ProviderManager 实例级冷却隔离：仅写入 plane_a 的冷却表，plane_b 的 ProviderManager 不受影响
    let selection = ProviderRegistryStore::new().resolve_provider_selection(None, None);
    let key = cooldown_key_for(&selection);
    let until_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
        + 60_000;
    plane_a.cooldown_registry().enter(
        &key,
        ProviderCooldownEntry {
            until_unix_ms: until_ms,
            class: "rate_limited",
            retry_after_s: Some(60),
        },
    );

    let pm_a = ProviderManager::new(selection.clone())
        .with_cooldown_registry(Arc::clone(plane_a.cooldown_registry()));
    let pm_b = ProviderManager::new(selection)
        .with_cooldown_registry(Arc::clone(plane_b.cooldown_registry()));
    assert!(pm_a.cooldown_remaining().is_some());
    assert!(pm_b.cooldown_remaining().is_none());
}

#[test]
fn p0_c_host_turn_engine_with_cancel_tree_aborts_precancelled_child_and_marks_interrupted() {
    use pony_agent_core::agent::subagent_runtime::{HostTurnEngine, SubagentRunRequest, SubagentTurnEngine};

    let plane = HostControlPlane::new();
    plane.cancel_tree().ensure_session_token("parent-sess");
    plane.cancel_session_tree("parent-sess");

    let engine = HostTurnEngine::new()
        .with_scope(Arc::clone(plane.subagent_scope()))
        .with_cancel_tree(Arc::clone(plane.cancel_tree()))
        .with_state_tracker(Arc::clone(plane.agent_state_tracker()))
        .with_cooldown_registry(Arc::clone(plane.cooldown_registry()));

    let mut req = SubagentRunRequest::new("hello child", 5_000);
    req.parent_session_id = Some("parent-sess");
    req.session_id = Some("child-sess");

    let err = match engine.run_turn_request(&req) {
        Err(e) => e,
        Ok(_) => panic!("pre-cancelled parent must abort child subagent immediately"),
    };
    assert_eq!(err, "subagent_cancelled");
    assert_eq!(
        plane.get_agent_state("child-sess").state,
        AgentRuntimeStateKind::Interrupted
    );
}

#[test]
fn p0_c_global_goal_scope_shares_single_source_with_free_functions() {
    use pony_storage::goal::{clear_goal, create_goal, get_goal, test_support, CreateGoalArgs, GetGoalArgs, GoalStoreScope};

    let _lock = test_support::lock();
    let sid = "sess-global-goal-sync";
    let _ = clear_goal(sid);

    let created = create_goal(CreateGoalArgs {
        session_id: Some(sid.to_string()),
        objective: "single source of truth".to_string(),
        max_goal_rounds: Some(2),
    })
    .expect("free create_goal");
    let from_scope = GoalStoreScope::global()
        .get_goal(GetGoalArgs {
            session_id: Some(sid.to_string()),
        })
        .expect("global scope get_goal")
        .goal
        .expect("goal must be visible in GoalStoreScope::global()");
    assert_eq!(from_scope.id, created.goal.id);

    assert!(
        GoalStoreScope::global()
            .clear_goal(sid)
            .expect("global scope clear_goal")
    );
    assert!(
        get_goal(GetGoalArgs {
            session_id: Some(sid.to_string()),
        })
        .expect("free get_goal after clear")
        .goal
        .is_none()
    );
}


#[test]
fn p1_1_bounded_queue_metrics_and_session_role_preset_enforcement() {
    let plane = pony_agent_core::agent::control_plane::HostControlPlaneBuilder::new()
        .with_default_subagent_queue()
        .build();
    let metrics = plane.subagent_queue_metrics();
    assert_eq!(metrics.inflight, 0);
    assert_eq!(metrics.queue_depth, 0);
    assert_eq!(metrics.max_queue_depth, 32);

    plane.set_session_role_preset(
        "worker-session",
        pony_tools::governed_executor::SessionRolePreset::BackgroundWorker,
    );
    let worker_policy = plane
        .get_session_tool_policy("worker-session")
        .expect("worker policy present");
    assert!(!worker_policy.is_tool_allowed("Ask", "ask_user", "builtin.ask_user"));
    assert!(worker_policy.is_tool_allowed("Read", "workspace_read_file", "builtin.read"));
    assert_eq!(worker_policy.max_tool_followups, Some(16));
    assert_eq!(worker_policy.max_tokens, Some(120_000));

    plane.set_session_role_preset(
        "auditor-session",
        pony_tools::governed_executor::SessionRolePreset::ReadOnlyAuditor,
    );
    let auditor_policy = plane
        .get_session_tool_policy("auditor-session")
        .expect("auditor policy present");
    assert!(!auditor_policy.is_tool_allowed("Write", "workspace_write_file", "builtin.write"));
    assert!(!auditor_policy.is_tool_allowed("Ask", "ask_user", "builtin.ask_user"));
    assert!(auditor_policy.is_tool_allowed("Read", "workspace_read_file", "builtin.read"));
    assert!(plane.get_session_tool_policy("other-session").is_none());

    // 验证经 runtime_builder(...) 装配的控制面（如 TUI 生产入口）同样共享同一 session_policies 并在真实工具面生效
    let rb_plane = pony_agent_core::agent::control_plane::HostControlPlaneBuilder::new()
        .with_default_subagent_queue()
        .runtime_builder(pony_agent_core::agent::runtime::AgentRuntimeBuilder::new())
        .build();
    rb_plane.set_session_role_preset(
        "tui-worker",
        pony_tools::governed_executor::SessionRolePreset::BackgroundWorker,
    );
    let rb_policy = rb_plane
        .get_session_tool_policy("tui-worker")
        .expect("runtime_builder plane policy present");
    assert!(!rb_policy.is_tool_allowed("Ask", "ask_user", "builtin.ask_user"));
    assert_eq!(rb_plane.subagent_queue_metrics().max_queue_depth, 32);
}

#[test]
fn p0_2_cancel_session_tree_cascades_execution_control_and_background_jobs_under_1s() {
    let suffix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let parent_sid = format!("p02-parent-{suffix}");
    let child_sid = format!("p02-child-{suffix}");
    let unrelated_sid = format!("p02-unrelated-{suffix}");

    let ec = pony_tools::execution_control::ExecutionControlRegistry::new();
    let plane = pony_agent_core::agent::control_plane::HostControlPlaneBuilder::new()
        .execution_control(ec.clone())
        .build();
    let _ = plane.cancel_tree().ensure_session_token(&parent_sid);
    let _ = plane
        .cancel_tree()
        .attach_child_session(&parent_sid, &child_sid);
    let _ = plane.cancel_tree().ensure_session_token(&unrelated_sid);

    let parent_turn = format!("turn-parent-{suffix}");
    let child_turn = format!("turn-child-{suffix}");
    let unrelated_turn = format!("turn-unrelated-{suffix}");
    ec
        .register_turn(&parent_turn, Some(&parent_sid), None);
    ec
        .register_turn(&child_turn, Some(&child_sid), None);
    ec
        .register_turn(&unrelated_turn, Some(&unrelated_sid), None);

    let parent_tok = ec
        .cancellation_token(&parent_turn)
        .expect("parent token");
    let child_tok = ec
        .cancellation_token(&child_turn)
        .expect("child token");
    let unrelated_tok = ec
        .cancellation_token(&unrelated_turn)
        .expect("unrelated token");

    let (cmd, cmd_args) = if cfg!(windows) {
        ("cmd".to_string(), Some(vec!["/C".to_string(), "ping -n 30 127.0.0.1 >nul".to_string()]))
    } else {
        ("sleep".to_string(), Some(vec!["30".to_string()]))
    };
    let _parent_job = pony_tools::jobs::job_start_scoped(
        pony_tools::jobs::JobStartArgs {
            command: cmd.clone(),
            args: cmd_args.clone(),
            cwd: None,
            timeout_ms: None,
            description: Some("p02-parent-job".to_string()),
        },
        None,
        Some(&parent_sid),
    )
    .expect("start parent job");
    let _child_job = pony_tools::jobs::job_start_scoped(
        pony_tools::jobs::JobStartArgs {
            command: cmd.clone(),
            args: cmd_args.clone(),
            cwd: None,
            timeout_ms: None,
            description: Some("p02-child-job".to_string()),
        },
        None,
        Some(&child_sid),
    )
    .expect("start child job");
    let unrelated_job = pony_tools::jobs::job_start_scoped(
        pony_tools::jobs::JobStartArgs {
            command: cmd,
            args: cmd_args.clone(),
            cwd: None,
            timeout_ms: None,
            description: Some("p02-unrelated-job".to_string()),
        },
        None,
        Some(&unrelated_sid),
    )
    .expect("start unrelated job");

    let started = std::time::Instant::now();
    let cancelled = plane.cancel_session_tree(&parent_sid);
    let elapsed = started.elapsed();

    assert_eq!(cancelled, 2, "父+子共 2 个取消树节点应被级联取消");
    assert!(
        elapsed < std::time::Duration::from_secs(1),
        "级联取消树（含子进程组回收）必须在 1s 内完成，实测 {elapsed:?}"
    );
    assert!(parent_tok.is_cancelled(), "父 turn 取消令牌必须置位");
    assert!(child_tok.is_cancelled(), "子 turn 取消令牌必须级联置位");
    assert!(
        !unrelated_tok.is_cancelled(),
        "无关会话 turn 令牌不得受影响"
    );

    let parent_jobs =
        pony_tools::jobs::job_list_scoped(pony_tools::jobs::JobListArgs {}, Some(&parent_sid))
            .expect("list parent jobs");
    assert!(parent_jobs.jobs.iter().all(|j| j.status != "running"));
    let child_jobs =
        pony_tools::jobs::job_list_scoped(pony_tools::jobs::JobListArgs {}, Some(&child_sid))
            .expect("list child jobs");
    assert!(child_jobs.jobs.iter().all(|j| j.status != "running"));

    let unrelated_jobs =
        pony_tools::jobs::job_list_scoped(pony_tools::jobs::JobListArgs {}, Some(&unrelated_sid))
            .expect("list unrelated jobs");
    assert_eq!(unrelated_jobs.jobs.len(), 1);
    assert_eq!(unrelated_jobs.jobs[0].status, "running");

    let _ = pony_tools::jobs::job_kill_scoped(
        pony_tools::jobs::JobKillArgs {
            job_id: unrelated_job.job_id,
            reason: Some("test_cleanup".to_string()),
        },
        Some(&unrelated_sid),
    );
}
