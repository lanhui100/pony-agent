//! Layer 3（TUI Timed Ask 超时优雅降级 + Alt+A / `/ask` 唤回）单测。

use std::sync::Arc;

use pony_agent_core::agent::ask_persistence::{AskPersistenceStore, open_in_memory_ask_store};
use pony_agent_core::agent::control_plane::{HostControlPlane, HostControlPlaneBuilder};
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

use super::*;

fn graph_store_with_running_run(session_id: &str, run_id: &str) -> GraphRunStore {
    let mut graph_store = GraphRunStore::new();
    GraphRunner::new().start_run(
        &mut graph_store,
        GraphRun {
            id: run_id.to_string(),
            goal: "Layer 3 timed ask degrade test".to_string(),
            session_id: Some(session_id.to_string()),
            phase: GraphRunPhase::Running,
            steps: Vec::new(),
            active_turn_id: Some("turn-l3".to_string()),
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

fn build_control_plane_with_pending_ask(
    session_id: &str,
    call_id: &str,
) -> (HostControlPlane, PendingUiRequest) {
    let registry =
        Arc::new(ToolRegistrySnapshot::builtin().expect("builtin tool registry must construct"));
    let clock: Arc<dyn RuntimeClock> = Arc::new(FakeClock::new(1_000));
    let dispatcher = GovernedDispatcher::new(registry, clock);
    dispatcher.register_policy_evaluator(Arc::new(LegacyCompatiblePolicyEvaluator));
    let dispatcher = Arc::new(dispatcher);
    let ask_store: Arc<dyn AskPersistenceStore> =
        Arc::from(open_in_memory_ask_store().expect("in-memory ask store"));
    let runtime = AgentRuntimeBuilder::new()
        .session_store(SessionStore::memory_only())
        .build();
    let cp = HostControlPlaneBuilder::new()
        .runtime(runtime)
        .graph_run_store(graph_store_with_running_run(session_id, "run-timed-1"))
        .ask_store(ask_store)
        .ask_dispatcher(Arc::clone(&dispatcher))
        .build();
    let outcome = dispatcher.dispatch_governed(
        ToolDispatchRequest {
            origin: InvocationOrigin::Model,
            descriptor_id: "builtin:ask_user".to_string(),
            call_id: call_id.to_string(),
            arguments: serde_json::json!({
                "question": "是否继续部署到生产环境？",
                "options": ["继续", "暂缓"],
                "description": "layer-3 timed ask degrade test",
            }),
        },
        &DispatchContext {
            session_id: Some(session_id.to_string()),
            run_id: Some("run-timed-1".to_string()),
            turn_id: Some(format!("turn-{call_id}")),
            host_control_available: true,
            ..Default::default()
        },
    );
    let request_id = outcome
        .control_outcome
        .expect("ask must produce control outcome")
        .request_id;
    let version = dispatcher
        .pending_request(&request_id)
        .expect("pending ask must be readable")
        .version;
    let handle = PendingUiRequest {
        request_id,
        version,
        run_id: Some("run-timed-1".to_string()),
        expires_at_ms: None,
        is_approval: false,
    };
    (cp, handle)
}

fn open_ask_state(session_id: &str, handle: &PendingUiRequest) -> TuiState {
    let mut ask = AskUserState::new(
        handle.request_id.clone(),
        vec![AskUserQuestion {
            id: "q-1".to_string(),
            question: "是否继续部署到生产环境？".to_string(),
            header: None,
            options: vec![
                QuestionOption {
                    label: "继续".to_string(),
                    description: None,
                },
                QuestionOption {
                    label: "暂缓".to_string(),
                    description: None,
                },
            ],
            multi_select: false,
            plan_review: None,
        }],
    )
    .with_timed_timeout(Some(120));
    ask.custom_input = "先灰度 10%".to_string();
    let mut state = TuiState {
        session_id: session_id.to_string(),
        pending_request: Some(handle.clone()),
        ask_user_state: Some(ask),
        ..TuiState::default()
    };
    state.begin_overlay(InteractionMode::AskUserQuestion);
    state
}

#[test]
fn ask_user_tool_result_label_matches_expected_variants() {
    assert!(is_ask_user_tool_result_label("提问"));
    assert!(is_ask_user_tool_result_label("提问 · 选择方案"));
    assert!(is_ask_user_tool_result_label("ask_user"));
    assert!(is_ask_user_tool_result_label("ask_user · waited 120s"));
    assert!(is_ask_user_tool_result_label("builtin:ask_user"));
    assert!(is_ask_user_tool_result_label("BUILTIN:ASK_USER · pending"));
    assert!(!is_ask_user_tool_result_label("Read src/lib.rs"));
    assert!(!is_ask_user_tool_result_label("bash · cargo test"));
    assert!(!is_ask_user_tool_result_label("提问记录查询"));
}

#[test]
fn timed_ask_degrades_to_non_blocking_badge_and_survives_polling() {
    let (cp, handle) = build_control_plane_with_pending_ask("sess-l3-1", "call-l3-1");
    let mut state = open_ask_state("sess-l3-1", &handle);
    state.is_streaming = true;

    let degraded = maybe_degrade_timed_ask_on_turn_progress(&mut state, &cp);
    assert!(degraded, "timed ask 仍 Pending 时应降级为非阻塞待答条");
    assert_eq!(state.mode, InteractionMode::Normal, "应退出模态释放输入框");
    assert!(state.pending_request.is_some(), "宿主句柄必须保留");
    assert!(
        state
            .ask_user_state
            .as_ref()
            .is_some_and(AskUserState::is_minimized),
        "ask_user_state 应标记为 minimized"
    );
    assert_eq!(
        state
            .status_notice
            .as_ref()
            .map(|(text, _)| text.as_str()),
        Some(ASK_TIMED_DEGRADED_NOTICE)
    );
    assert_eq!(
        status_bar::minimized_pending_ask_badge(&state).as_deref(),
        Some("待答提问 · Alt+A / /ask 唤回")
    );

    // 500ms 轮询同步时不得重新弹出模态框打断用户输入
    let changed = sync_pending_control_request(&mut state, &cp);
    assert!(!changed, "轮询不应重新强弹已降级的待答提问");
    assert_eq!(state.mode, InteractionMode::Normal);

    // 流式期状态栏应展示待答徽标（status_notice 在流式期让位给持续徽标）
    let line = status_bar::status_line(&state, 120);
    let rendered: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
    assert!(
        rendered.contains("待答提问"),
        "流式期状态栏应可见待答徽标，实际：{rendered}"
    );

    // 同时存在排队消息时，待答徽标应合并展示排队计数而非隐藏队列
    assert!(push_queued_message(&mut state.queued_user_messages, "排队测试消息"));
    assert_eq!(
        status_bar::minimized_pending_ask_badge(&state).as_deref(),
        Some("待答提问 · 排队 1 条 · Alt+A / /ask 唤回")
    );
}

#[test]
fn hard_wait_suspended_ask_is_never_degraded_by_turn_progress() {
    let (cp, handle) = build_control_plane_with_pending_ask("sess-l3-hw", "call-hw");
    cp.graph_bind_ask_wait(
        "run-timed-1",
        GraphAskWaitBinding {
            request_id: handle.request_id.clone(),
            expected_version: handle.version,
            run_id: "run-timed-1".to_string(),
            turn_id: "turn-call-hw".to_string(),
            session_id: Some("sess-l3-hw".to_string()),
            call_id: "call-hw".to_string(),
            tool_name: "Ask".to_string(),
            assistant_transcript: serde_json::json!({ "assistantMessage": {} }),
            created_at_ms: 1_000,
        },
    )
    .expect("bind ask wait");

    assert!(cp.is_ask_hard_waiting(
        "sess-l3-hw",
        &handle.request_id,
        handle.run_id.as_deref()
    ));
    let mut state = open_ask_state("sess-l3-hw", &handle);
    let degraded = maybe_degrade_timed_ask_on_turn_progress(&mut state, &cp);
    assert!(!degraded, "HardWait 挂起中的提问绝不得被误降级");
    assert_eq!(state.mode, InteractionMode::AskUserQuestion);
    assert!(
        state
            .ask_user_state
            .as_ref()
            .is_some_and(|ask| !ask.is_minimized())
    );
}

#[test]
fn recall_restores_overlay_preserving_draft_and_handles_settled_or_empty() {
    let (cp, handle) = build_control_plane_with_pending_ask("sess-l3-2", "call-l3-2");
    let mut state = open_ask_state("sess-l3-2", &handle);
    assert!(degrade_active_ask_to_pending_banner(
        &mut state,
        ASK_TIMED_DEGRADED_NOTICE
    ));
    assert_eq!(state.mode, InteractionMode::Normal);

    // 处于其它模态（如 PermissionApproval）时不得叠压 AskUserQuestion
    state.begin_overlay(InteractionMode::PermissionApproval);
    assert!(!recall_pending_ask_overlay(&mut state, &cp));
    assert_eq!(state.mode, InteractionMode::PermissionApproval);
    state.end_overlay();

    // 唤回：应恢复 AskUserQuestion 覆盖层并保留用户输入草稿
    assert!(recall_pending_ask_overlay(&mut state, &cp));
    assert_eq!(state.mode, InteractionMode::AskUserQuestion);
    assert!(
        state
            .ask_user_state
            .as_ref()
            .is_some_and(|ask| !ask.is_minimized() && ask.custom_input == "先灰度 10%")
    );
    assert_eq!(status_bar::minimized_pending_ask_badge(&state), None);

    // 再次降级后在宿主侧取消，唤回/同步都必须彻底清理无幽灵徽标
    assert!(degrade_active_ask_to_pending_banner(
        &mut state,
        ASK_TIMED_DEGRADED_NOTICE
    ));
    cp.cancel_ask_in_session("sess-l3-2", &handle.request_id, handle.version)
        .expect("cancel on host");
    assert!(recall_pending_ask_overlay(&mut state, &cp));
    assert_eq!(state.mode, InteractionMode::Normal);
    assert!(state.pending_request.is_none());
    assert!(state.ask_user_state.is_none());
    assert_eq!(status_bar::minimized_pending_ask_badge(&state), None);

    // 无待答提问时唤回给出明确提示
    assert!(!recall_pending_ask_overlay(&mut state, &cp));
    assert_eq!(
        state
            .status_notice
            .as_ref()
            .map(|(text, _)| text.as_str()),
        Some(ASK_NO_PENDING_NOTICE)
    );
}

#[test]
fn close_pending_request_overlay_and_session_switch_clear_minimized_ask() {
    let (cp, handle) = build_control_plane_with_pending_ask("sess-l3-3", "call-l3-3");
    let mut state = open_ask_state("sess-l3-3", &handle);
    assert!(degrade_active_ask_to_pending_banner(
        &mut state,
        ASK_TIMED_DEGRADED_NOTICE
    ));
    // 用户在后台有待答提问时打开了设置覆盖层
    state.begin_overlay(InteractionMode::Settings);
    state.pending_request = None;
    close_pending_request_overlay(&mut state);
    assert!(state.ask_user_state.is_none(), "已降级的 ask_user_state 必须被清理");
    assert_eq!(
        state.mode,
        InteractionMode::Settings,
        "不得误弹非 Ask 覆盖层栈"
    );

    // 切换会话后：Session B 不得残留 Session A 的 minimized ask，队列派发应恢复空闲
    let mut state_b = open_ask_state("sess-l3-3", &handle);
    assert!(degrade_active_ask_to_pending_banner(
        &mut state_b,
        ASK_TIMED_DEGRADED_NOTICE
    ));
    let cancel = GoalRoundCancelToken::new();
    switch_session_scope(&mut state_b, &cp, "sess-l3-other", &cancel);
    assert!(state_b.pending_request.is_none());
    assert!(state_b.ask_user_state.is_none());
    assert!(
        is_ui_idle_for_dispatch(&state_b),
        "切换会话后不得因残留 ask_user_state 永久卡死队列派发"
    );
}
