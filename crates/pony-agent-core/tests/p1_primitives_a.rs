//! P1-A 基础设施验收测试：
//! 1. 解除 `SUBAGENT_ENGINE` 全局 `OnceLock` 限制：两套 `HostControlPlane` 通过
//!    `HostControlPlaneBuilder::runtime(rt)` 独立装配并经由 `orchestration::subagent` 派发时互不串话；
//! 2. 有界优先级队列：`SubagentRuntimeScope::gate_enter_queued` 优先级插队、背压 `subagent_queue_full`、
//!    `CancelToken` 即刻唤醒退出排队；
//! 3. `GoalStoreScope::update_goal` CAS 更新与 `delete_session` 隔离清理。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use pony_agent_core::agent::control_plane::{
    DeleteSessionCommand, HostControlPlane, HostControlPlaneBuilder,
};
use pony_agent_core::agent::priority_queue::{SubagentPriority, SubagentQueueConfig};
use pony_agent_core::agent::runtime::AgentRuntimeBuilder;
use pony_agent_core::agent::session::SessionStore;
use pony_agent_core::agent::subagent_runtime::{
    active_subagent_engine, enter_active_subagent_scope, SubagentRunOutcome, SubagentTurnEngine,
};
use pony_storage::goal::{
    CreateGoalArgs, GetGoalArgs, GoalStoreScope, UpdateGoalAction, UpdateGoalArgs,
};

struct TaggedStubEngine {
    tag: &'static str,
    calls: Arc<AtomicUsize>,
}

impl SubagentTurnEngine for TaggedStubEngine {
    fn run_turn(&self, prompt: &str, _timeout_ms: u64) -> Result<SubagentRunOutcome, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(SubagentRunOutcome {
            final_text: format!("{}:{prompt}", self.tag),
            session_id: format!("stub-{}", self.tag),
        })
    }
}

#[test]
fn p1_a_two_control_planes_dispatch_isolated_subagent_engines_without_oncelock_crosstalk() {
    let rt_a = AgentRuntimeBuilder::new()
        .session_store(SessionStore::memory_only())
        .build();
    let rt_b = AgentRuntimeBuilder::new()
        .session_store(SessionStore::memory_only())
        .build();
    let plane_a = HostControlPlaneBuilder::new().runtime(rt_a).build();
    let plane_b = HostControlPlaneBuilder::new().runtime(rt_b).build();

    // 即使经由 runtime(rt) 注入，两个控制面也各自拥有独立的默认 scoped engine
    assert!(plane_a.subagent_scope().engine().is_some());
    assert!(plane_b.subagent_scope().engine().is_some());

    // 分别替换为带标签的引擎并验证线程级上下文路由互不串扰
    let calls_a = Arc::new(AtomicUsize::new(0));
    let calls_b = Arc::new(AtomicUsize::new(0));
    plane_a.subagent_scope().set_engine(Arc::new(TaggedStubEngine {
        tag: "plane-a",
        calls: Arc::clone(&calls_a),
    }));
    plane_b.subagent_scope().set_engine(Arc::new(TaggedStubEngine {
        tag: "plane-b",
        calls: Arc::clone(&calls_b),
    }));

    let scope_a = Arc::clone(plane_a.subagent_scope());
    let scope_b = Arc::clone(plane_b.subagent_scope());

    let t_a = std::thread::spawn(move || {
        let _ctx = enter_active_subagent_scope(scope_a);
        let eng = active_subagent_engine().expect("plane A engine");
        eng.run_turn("hello-a", 1_000).expect("run A").final_text
    });
    let t_b = std::thread::spawn(move || {
        let _ctx = enter_active_subagent_scope(scope_b);
        let eng = active_subagent_engine().expect("plane B engine");
        eng.run_turn("hello-b", 1_000).expect("run B").final_text
    });

    assert_eq!(t_a.join().expect("join A"), "plane-a:hello-a");
    assert_eq!(t_b.join().expect("join B"), "plane-b:hello-b");
    assert_eq!(calls_a.load(Ordering::SeqCst), 1);
    assert_eq!(calls_b.load(Ordering::SeqCst), 1);
}

#[test]
fn p1_a_bounded_priority_queue_orders_waiters_enforces_backpressure_and_honors_cancel() {
    let plane = HostControlPlane::new();
    let scope = Arc::clone(plane.subagent_scope());
    scope.set_max_concurrent(Some(1));
    scope.set_queue_config(SubagentQueueConfig {
        max_queue_depth: 2,
        default_wait_timeout: Duration::from_secs(5),
    });

    let initial = scope.gate_enter("slot-0").expect("initial permit");
    let (tx, rx) = mpsc::channel::<&'static str>();

    // 第 1 个排队者：Background
    let s1 = Arc::clone(&scope);
    let tx1 = tx.clone();
    let t_bg = std::thread::spawn(move || {
        let _g = s1
            .gate_enter_queued("bg", SubagentPriority::Background, None, None)
            .expect("bg permit");
        let _ = tx1.send("bg");
    });
    while scope.queue_len() < 1 {
        std::thread::sleep(Duration::from_millis(5));
    }

    // 第 2 个排队者：Critical（队列已达 max_queue_depth=2）
    let s2 = Arc::clone(&scope);
    let tx2 = tx;
    let t_crit = std::thread::spawn(move || {
        let _g = s2
            .gate_enter_queued("crit", SubagentPriority::Critical, None, None)
            .expect("crit permit");
        let _ = tx2.send("crit");
    });
    while scope.queue_len() < 2 {
        std::thread::sleep(Duration::from_millis(5));
    }

    // 第 3 个请求触发有界背压 subagent_queue_full
    let full = scope.gate_enter_queued(
        "overflow",
        SubagentPriority::High,
        Some(Duration::from_secs(1)),
        None,
    );
    assert_eq!(full.err().as_deref(), Some("subagent_queue_full"));

    // 释放初始许可，Critical 必须先于 Background 出队
    drop(initial);
    t_crit.join().expect("crit join");
    t_bg.join().expect("bg join");
    assert_eq!(rx.recv().expect("first"), "crit");
    assert_eq!(rx.recv().expect("second"), "bg");

    // 再次占满并验证 CancelToken 立即唤醒排队者
    let _hold = scope.gate_enter("hold").expect("hold");
    let parent_tok = plane.cancel_tree().ensure_session_token("p1-parent");
    let child_tok = plane
        .cancel_tree()
        .attach_child_session("p1-parent", "p1-child");
    let s3 = Arc::clone(&scope);
    let t_cancel = std::thread::spawn(move || {
        s3.gate_enter_queued(
            "wait-cancel",
            SubagentPriority::Normal,
            Some(Duration::from_secs(5)),
            Some(&child_tok),
        )
    });
    while scope.queue_len() < 1 {
        std::thread::sleep(Duration::from_millis(5));
    }
    let started = Instant::now();
    let _ = parent_tok;
    plane.cancel_session_tree("p1-parent");
    let res = t_cancel.join().expect("cancel join");
    assert_eq!(res.err().as_deref(), Some("subagent_cancelled"));
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[test]
fn p1_a_custom_goal_scope_supports_cas_update_and_isolated_session_delete() {
    let scope_a = Arc::new(GoalStoreScope::in_memory());
    let scope_b = Arc::new(GoalStoreScope::in_memory());
    let plane_a = HostControlPlaneBuilder::new()
        .runtime(
            AgentRuntimeBuilder::new()
                .session_store(SessionStore::memory_only())
                .build(),
        )
        .goal_scope(Arc::clone(&scope_a))
        .build();
    let plane_b = HostControlPlaneBuilder::new()
        .runtime(
            AgentRuntimeBuilder::new()
                .session_store(SessionStore::memory_only())
                .build(),
        )
        .goal_scope(Arc::clone(&scope_b))
        .build();

    let sid = "sess-p1-goal";
    let g_a = plane_a
        .goal_scope()
        .create_goal(CreateGoalArgs {
            session_id: Some(sid.to_string()),
            objective: "plane A goal".to_string(),
            max_goal_rounds: Some(5),
        })
        .expect("create A")
        .goal;
    let _g_b = plane_b
        .goal_scope()
        .create_goal(CreateGoalArgs {
            session_id: Some(sid.to_string()),
            objective: "plane B goal".to_string(),
            max_goal_rounds: Some(5),
        })
        .expect("create B")
        .goal;

    let paused = plane_a
        .goal_scope()
        .update_goal(UpdateGoalArgs {
            session_id: Some(sid.to_string()),
            goal_id: g_a.id.clone(),
            revision: g_a.revision,
            action: UpdateGoalAction::Pause,
            objective: None,
            blocked_reason: None,
            max_goal_rounds: None,
        })
        .expect("pause A")
        .goal;
    assert_eq!(paused.phase, "paused");
    assert_eq!(paused.revision, 2);

    // 删除 plane_a 的会话只清 plane_a 的 goal_scope，不影响 plane_b
    plane_a.delete_session(DeleteSessionCommand {
        session_id: sid.to_string(),
    });
    assert!(
        plane_a
            .goal_scope()
            .get_goal(GetGoalArgs {
                session_id: Some(sid.to_string()),
            })
            .expect("get A")
            .goal
            .is_none()
    );
    assert_eq!(
        plane_b
            .goal_scope()
            .get_goal(GetGoalArgs {
                session_id: Some(sid.to_string()),
            })
            .expect("get B")
            .goal
            .expect("plane B goal intact")
            .objective,
        "plane B goal"
    );
}
