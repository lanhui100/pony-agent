//! T3 契约：TUI **只在真实 resume 时**才新起续轮（`submit_ask_answer_json` 的返回值判定）。
//!
//! 事故形态：`graph_resume_ask` 的三条 `Ok` 语义此前被 TUI 一律当成「需要续轮」——
//! 在 `landed = session_injection` / `already_landed` 两种情况下原轮仍在跑，新起一轮只会撞
//! `Graph run ... already has an active turn`。
//!
//! 契约（ADR `2026-12-15-ask-resume-injection-toolname-and-false-resume`）：
//! - `resumed == true`（真实 resume）⇒ 返回 `Some(run_id)`，由事件循环派发续轮；
//! - `resumed == false`（答案由会话级注入落点 / 幂等重放）⇒ 返回 `None`，**不**新起一轮。
//!
//! 本文件驱动的是**真实** `HostControlPlane`（真实 graph store + 真实 ask store + 真实受管
//! dispatcher），不 mock `graph_resume_ask` 的返回值，因此断言钉住的是实现而非夹具。
//!
//! 运行：`cargo test -p pony-tui --lib ask_resume_decision`

use super::runtime_bridge::submit_ask_answer_json;
use super::*;

use pony_agent_core::agent::ask_persistence::{open_in_memory_ask_store, AskPersistenceStore};
use pony_agent_core::agent::control_plane::{
    GraphRunQuery, HostControlPlane, HostControlPlaneBuilder,
};
use pony_agent_core::agent::dispatcher::{DispatchContext, GovernedDispatcher};
use pony_agent_core::agent::governed_executor::LegacyCompatiblePolicyEvaluator;
use pony_agent_core::agent::graph::{
    GraphAskWaitBinding, GraphRun, GraphRunPhase, GraphRunStore, GraphRunner,
};
use pony_agent_core::agent::runtime::AgentRuntimeBuilder;
use pony_agent_core::agent::session::SessionStore;
use pony_agent_core::agent::tool_runtime::{
    FakeClock, InvocationOrigin, RuntimeClock, ToolDispatchRequest,
};
use pony_agent_core::agent::tools::ToolRegistrySnapshot;
use std::sync::Arc;

const ASK_QUESTION: &str = "继续吗？";

/// 隔离进程级数据目录（`Once`：早于任何 control plane 构造，避免写用户 `sessions.db`）。
fn isolate_process_data_dir() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let sandbox = std::env::temp_dir().join(format!(
            "pony-tui-ask-resume-decision-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&sandbox).expect("create isolated data dir");
        std::env::set_var("XDG_DATA_HOME", &sandbox);
        std::env::set_var("HOME", &sandbox);
        std::env::set_var("LOCALAPPDATA", &sandbox);
    });
}

fn governed_dispatcher() -> Arc<GovernedDispatcher> {
    let registry =
        Arc::new(ToolRegistrySnapshot::builtin().expect("builtin tool registry must construct"));
    let clock: Arc<dyn RuntimeClock> = Arc::new(FakeClock::new(1_000));
    let dispatcher = GovernedDispatcher::new(registry, clock);
    dispatcher.register_policy_evaluator(Arc::new(LegacyCompatiblePolicyEvaluator));
    Arc::new(dispatcher)
}

/// 真实控制面：显式 graph store / ask store / dispatcher，会话库为内存实现。
fn plane(
    graph_store: GraphRunStore,
    store: Arc<dyn AskPersistenceStore>,
    dispatcher: Arc<GovernedDispatcher>,
) -> HostControlPlane {
    let runtime = AgentRuntimeBuilder::new()
        .session_store(SessionStore::memory_only())
        .build();
    HostControlPlaneBuilder::new()
        .runtime(runtime)
        .graph_run_store(graph_store)
        .ask_store(store)
        .ask_dispatcher(dispatcher)
        .build()
}

/// 经真实受管派发路径抛出一个 Ask，返回 `(request_id, version)`。
fn dispatch_ask(
    dispatcher: &GovernedDispatcher,
    session_id: &str,
    run_id: Option<&str>,
    call_id: &str,
) -> (String, u64) {
    let outcome = dispatcher.dispatch_governed(
        ToolDispatchRequest {
            origin: InvocationOrigin::Model,
            descriptor_id: "builtin:ask_user".to_string(),
            call_id: call_id.to_string(),
            arguments: serde_json::json!({
                "question": ASK_QUESTION,
                "options": ["是", "否"],
                "description": "ask-resume TUI 判定契约",
            }),
        },
        &DispatchContext {
            session_id: Some(session_id.to_string()),
            run_id: run_id.map(str::to_string),
            turn_id: Some(format!("turn-{call_id}")),
            host_control_available: true,
            ..Default::default()
        },
    );
    let outcome_debug = format!("{outcome:?}");
    let request_id = outcome
        .control_outcome
        .unwrap_or_else(|| {
            panic!("夹具：宿主中介 Ask 必须返回 control outcome（call_id={call_id}，outcome={outcome_debug}）")
        })
        .request_id;
    let version = dispatcher
        .pending_request(&request_id)
        .expect("夹具：派发后 dispatcher 镜像必须可读")
        .version;
    (request_id, version)
}

fn state_with_pending(session_id: &str, request_id: &str, version: u64, run_id: &str) -> TuiState {

    TuiState {
        session_id: session_id.to_string(),
        pending_request: Some(PendingUiRequest {
        request_id: request_id.to_string(),
        version,
        run_id: Some(run_id.to_string()),
        expires_at_ms: None,
        is_approval: false,
    }),
        mode: InteractionMode::AskUserQuestion,
        ..Default::default()
    }
}

/// 建一个 `Running` 态的 run（真实 resume 需要它作为落点）。
fn graph_store_with_running_run(session_id: &str, run_id: &str) -> GraphRunStore {
    let mut graph_store = GraphRunStore::new();
    GraphRunner::new().start_run(
        &mut graph_store,
        GraphRun {
            id: run_id.to_string(),
            goal: "T3 ask resume 判定".to_string(),
            session_id: Some(session_id.to_string()),
            phase: GraphRunPhase::Running,
            steps: Vec::new(),
            active_turn_id: Some("turn-t3".to_string()),
            last_completed_turn_id: None,
            stop_reason: None,
            last_handoff: None,
            resume_count: 0,
            last_decision: None,
            control_boundary_evidence: Vec::new(),
            created_at_ms: 1_000,
            updated_at_ms: 1_000,
        },
    );
    graph_store
}

/// T3-A：无 ask-wait 绑定 ⇒ 答案由**会话级注入**落点（`resumed=false`）⇒ 返回 `None`。
///
/// 这是事故现场：原轮仍在跑，TUI 若返回 `Some` 就会新起一轮并撞
/// `Graph run ... already has an active turn`。
#[test]
fn session_injection_landing_does_not_request_a_new_turn() {
    isolate_process_data_dir();
    let session_id = "session-t3a";
    let run_id = "run-t3a";
    let store: Arc<dyn AskPersistenceStore> =
        Arc::from(open_in_memory_ask_store().expect("in-memory ask store must open"));
    let dispatcher = governed_dispatcher();
    // 真实 run 存在（原轮仍在跑），但**没有** ask-wait 绑定：答案落会话注入队列。
    let control_plane = plane(
        graph_store_with_running_run(session_id, run_id),
        Arc::clone(&store),
        Arc::clone(&dispatcher),
    );
    let (request_id, version) = dispatch_ask(&dispatcher, session_id, Some(run_id), "call-t3a");

    let mut state = state_with_pending(session_id, &request_id, version, run_id);
    let (tx, _rx) = std::sync::mpsc::channel();

    // Act
    let resume_target = submit_ask_answer_json(
        &mut state,
        &control_plane,
        &tx,
        serde_json::json!("继续"),
        vec![(ASK_QUESTION.to_string(), vec!["是".to_string()])],
    );

    // Assert ①：判定为「不续轮」。
    assert_eq!(
        resume_target, None,
        "T3-A：答案由会话级注入落点（resumed=false）⇒ 必须返回 None（新起一轮会撞 already has an active turn）"
    );
    // Assert ②：作答本身确实成功（证明 None 不是「作答失败」的副作用）。
    assert!(
        state.pending_request.is_none(),
        "T3-A：作答成功后必须清掉待决句柄"
    );
    // Assert ③：run 状态未被推进 —— 原轮仍归自己所有，宿主不得代它续轮。
    let run = control_plane
        .load_graph_run(GraphRunQuery {
            run_id: Some(run_id.to_string()),
        })
        .expect("T3-A：run 必须仍可读");
    assert_eq!(
        run.resume_count, 0,
        "T3-A：无绑定时不得推进 run（resume_count 必须保持 0）"
    );
    assert_eq!(
        run.phase,
        GraphRunPhase::Running,
        "T3-A：无绑定作答不得改变 run 阶段（原轮仍在跑）"
    );
    assert_eq!(
        state.status_notice.as_ref().map(|(msg, _)| msg.as_str()),
        Some("已收到你的回答，将在当前步骤完成后生效")
    );
}

/// T3-B：有 ask-wait 绑定 ⇒ 真实 resume（`resumed=true`）⇒ 返回 `Some(run_id)` 且 run 被推进。
#[test]
fn real_resume_requests_a_new_turn_with_the_run_identity() {
    isolate_process_data_dir();
    let session_id = "session-t3b";
    let run_id = "run-t3b";
    let store: Arc<dyn AskPersistenceStore> =
        Arc::from(open_in_memory_ask_store().expect("in-memory ask store must open"));
    let dispatcher = governed_dispatcher();
    let control_plane = plane(
        graph_store_with_running_run(session_id, run_id),
        Arc::clone(&store),
        Arc::clone(&dispatcher),
    );
    let (request_id, version) = dispatch_ask(&dispatcher, session_id, Some(run_id), "call-t3b");
    // 夹具：把 ask-wait 绑到真实 run 上（生产里由 graph 执行器在等待用户时建立）。
    let binding = GraphAskWaitBinding {
        request_id: request_id.clone(),
        expected_version: version,
        run_id: run_id.to_string(),
        turn_id: "turn-t3b".to_string(),
        session_id: Some(session_id.to_string()),
        call_id: "call-t3b".to_string(),
        tool_name: "Ask".to_string(),
        assistant_transcript: serde_json::json!({ "assistantMessage": {} }),
        created_at_ms: 1_000,
    };
    control_plane
        .graph_bind_ask_wait(run_id, binding)
        .unwrap_or_else(|error| panic!("T3-B 夹具：绑定 ask-wait 必须成功，实际 Err: {error}"));

    let mut state = state_with_pending(session_id, &request_id, version, run_id);
    let (tx, _rx) = std::sync::mpsc::channel();

    // Act
    let resume_target = submit_ask_answer_json(
        &mut state,
        &control_plane,
        &tx,
        serde_json::json!("继续"),
        vec![(ASK_QUESTION.to_string(), vec!["是".to_string()])],
    );

    // Assert ①：真实 resume ⇒ 返回 run 身份（由事件循环派发续轮）。
    assert_eq!(
        resume_target.as_deref(),
        Some(run_id),
        "T3-B：resumed=true ⇒ 必须返回 Some(run_id) 以派发续轮，实际 = {resume_target:?}"
    );
    // Assert ②：状态突变 —— run 被推回 Ready、resume_count 递增、ask-wait 已被消费。
    let run = control_plane
        .load_graph_run(GraphRunQuery {
            run_id: Some(run_id.to_string()),
        })
        .expect("T3-B：run 必须仍可读");
    assert_eq!(
        run.phase,
        GraphRunPhase::Ready,
        "T3-B：真实 resume 必须把 run 推回 Ready"
    );
    assert_eq!(
        run.resume_count, 1,
        "T3-B：真实 resume 必须把 resume_count 从 0 递增到 1"
    );
    let waits = control_plane.graph_list_ask_waits(run_id);
    assert_eq!(
        waits.as_array().map(Vec::len),
        Some(0),
        "T3-B：resume 后不得残留 ask-wait，实际 = {waits}"
    );
}

/// 建一个已终态（Completed、无 active_turn_id）的 run，模拟 timed ask 超时后原轮已结束的 Idle 现场。
fn graph_store_with_completed_run(session_id: &str, run_id: &str) -> GraphRunStore {
    let mut graph_store = GraphRunStore::new();
    GraphRunner::new().start_run(
        &mut graph_store,
        GraphRun {
            id: run_id.to_string(),
            goal: "T3-C idle ask injection 判定".to_string(),
            session_id: Some(session_id.to_string()),
            phase: GraphRunPhase::Completed,
            steps: Vec::new(),
            active_turn_id: None,
            last_completed_turn_id: Some("turn-t3c-done".to_string()),
            stop_reason: None,
            last_handoff: None,
            resume_count: 0,
            last_decision: None,
            control_boundary_evidence: Vec::new(),
            created_at_ms: 1_000,
            updated_at_ms: 2_000,
        },
    );
    graph_store
}

/// T3-C（Layer 2）：无 ask-wait 绑定（`session_injection` 落点）且原轮已结束（Idle）⇒
/// 必须返回 `Some(run_id)` 自动触发新轮消费会话注入，并立即回显状态提示。
#[test]
fn session_injection_landing_when_idle_triggers_new_turn() {
    isolate_process_data_dir();
    let session_id = "session-t3c-idle";
    let run_id = "run-t3c-idle";
    let store: Arc<dyn AskPersistenceStore> =
        Arc::from(open_in_memory_ask_store().expect("in-memory ask store must open"));
    let dispatcher = governed_dispatcher();
    let control_plane = plane(
        graph_store_with_completed_run(session_id, run_id),
        Arc::clone(&store),
        Arc::clone(&dispatcher),
    );
    let (request_id, version) = dispatch_ask(&dispatcher, session_id, Some(run_id), "call-t3c");

    let mut state = state_with_pending(session_id, &request_id, version, run_id);
    state.is_streaming = false;
    let (tx, _rx) = std::sync::mpsc::channel();

    let resume_target = submit_ask_answer_json(
        &mut state,
        &control_plane,
        &tx,
        serde_json::json!("方案A"),
        vec![(ASK_QUESTION.to_string(), vec!["方案A".to_string()])],
    );

    assert_eq!(
        resume_target.as_deref(),
        Some(run_id),
        "T3-C：session_injection 且 Agent 处于 Idle ⇒ 必须返回 Some(run_id) 自动起新轮"
    );
    assert_eq!(
        state.status_notice.as_ref().map(|(msg, _)| msg.as_str()),
        Some("已收到你的回答，正在继续执行…")
    );
}

/// T3-D（Layer 2）：即使原 run 已 Completed，只要 TUI 当前仍在 `is_streaming == true`（活跃轮次中），
/// `session_injection` 仍绝不并发起新轮，只回显「将在当前步骤完成后生效」。
#[test]
fn session_injection_landing_while_tui_streaming_does_not_trigger_new_turn() {
    isolate_process_data_dir();
    let session_id = "session-t3d-streaming";
    let run_id = "run-t3d-streaming";
    let store: Arc<dyn AskPersistenceStore> =
        Arc::from(open_in_memory_ask_store().expect("in-memory ask store must open"));
    let dispatcher = governed_dispatcher();
    let control_plane = plane(
        graph_store_with_completed_run(session_id, run_id),
        Arc::clone(&store),
        Arc::clone(&dispatcher),
    );
    let (request_id, version) = dispatch_ask(&dispatcher, session_id, Some(run_id), "call-t3d");

    let mut state = state_with_pending(session_id, &request_id, version, run_id);
    state.is_streaming = true;
    let (tx, _rx) = std::sync::mpsc::channel();

    let resume_target = submit_ask_answer_json(
        &mut state,
        &control_plane,
        &tx,
        serde_json::json!("方案B"),
        vec![(ASK_QUESTION.to_string(), vec!["方案B".to_string()])],
    );

    assert_eq!(
        resume_target, None,
        "T3-D：TUI 活跃流式态不得并发起新轮"
    );
    assert_eq!(
        state.status_notice.as_ref().map(|(msg, _)| msg.as_str()),
        Some("已收到你的回答，将在当前步骤完成后生效")
    );
}

/// T3-E（Layer 2）：`run_id == None` 但答案已经 `queue` 落会话注入队列时，不得误报
/// `ASK_RESUME_UNAVAILABLE_NOTICE`；Idle 态返回 `Some("")` 触发通用 ask-aware 续轮。
#[test]
fn session_injection_without_run_id_triggers_idle_resume_instead_of_unavailable_error() {
    isolate_process_data_dir();
    let session_id = "session-t3e-no-run";
    let store: Arc<dyn AskPersistenceStore> =
        Arc::from(open_in_memory_ask_store().expect("in-memory ask store must open"));
    let dispatcher = governed_dispatcher();
    let control_plane = plane(
        GraphRunStore::new(),
        Arc::clone(&store),
        Arc::clone(&dispatcher),
    );
    let (request_id, version) = dispatch_ask(&dispatcher, session_id, None, "call-t3e");

    let mut state = TuiState {
        session_id: session_id.to_string(),
        is_streaming: false,
        pending_request: Some(PendingUiRequest {
        request_id: request_id.clone(),
        version,
        run_id: None,
        expires_at_ms: None,
        is_approval: false,
    }),
        mode: InteractionMode::AskUserQuestion,
        ..Default::default()
    };
    let (tx, _rx) = std::sync::mpsc::channel();

    let resume_target = submit_ask_answer_json(
        &mut state,
        &control_plane,
        &tx,
        serde_json::json!("确认"),
        vec![(ASK_QUESTION.to_string(), vec!["确认".to_string()])],
    );

    assert_eq!(
        resume_target.as_deref(),
        Some(""),
        "T3-E：run_id=None 且 landed=queue 且 Idle ⇒ 返回 Some(空串) 以触发通用续轮"
    );
    assert_eq!(
        state.status_notice.as_ref().map(|(msg, _)| msg.as_str()),
        Some("已收到你的回答，正在继续执行…")
    );
    assert!(
        state.messages.is_empty(),
        "T3-E：不得误推送 ASK_RESUME_UNAVAILABLE_NOTICE 系统报错"
    );
}
