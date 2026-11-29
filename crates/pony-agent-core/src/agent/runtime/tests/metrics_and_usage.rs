use super::super::*;
use super::*;

/// wave-35/C2: bounded-wait primitive -- a stuck mock thread must be reported as
/// "not finished" within the budget instead of blocking the caller (and the process-wide gate).
#[test]
fn wait_for_mock_thread_reports_timeout_within_budget() {
    let stuck = thread::spawn(|| thread::sleep(std::time::Duration::from_secs(30)));
    let started = std::time::Instant::now();
    let finished = wait_for_mock_thread(&stuck, std::time::Duration::from_millis(50));
    assert!(!finished, "stuck thread must be reported as not finished");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "bounded wait must return without blocking: {:?}",
        started.elapsed()
    );
}

#[test]
fn runtime_hook_dispatch_returns_trace_records_in_priority_order() {
    let mut runtime =
        build_runtime_for_test(test_provider_selection("http://localhost".to_string()));
    runtime
        .register_hook_descriptor(observe_hook_descriptor(
            "observe.second",
            20,
            TurnHookPoint::ModelCallStart,
        ))
        .expect("register second hook");
    runtime
        .register_hook_descriptor(observe_hook_descriptor(
            "observe.first",
            10,
            TurnHookPoint::ModelCallStart,
        ))
        .expect("register first hook");

    let traces = runtime
        .dispatch_hook_trace_records(TurnHookPoint::ModelCallStart)
        .trace_records;

    assert_eq!(traces.len(), 2);
    assert_eq!(traces[0].hook_name, "observe.first");
    assert_eq!(traces[0].hook_order, 1);
    assert_eq!(traces[1].hook_name, "observe.second");
    assert_eq!(traces[1].hook_order, 2);
    assert!(traces
        .iter()
        .all(|trace| trace.hook_point == TurnHookPoint::ModelCallStart));
}

#[test]
fn run_turn_records_planner_trace_records_in_terminal_trace() {
    let server = MockHttpServer::start(vec![json_completion("planner trace answer")]);
    let runtime = build_runtime_for_test(test_provider_selection(server.base_url.clone()));

    let result = runtime.run_turn(TurnInput {
        message: "请总结当前状态".to_string(),
        display_message: None,
        provider_id: None,
        model_id: None,
        reasoning_effort: None,
        workspace_mode: None,
        tool_authorization_mode: None,
        session_id: Some("planner-trace-session".to_string()),
        node_id: None,
        history: Vec::new(),
        images: Vec::new(),
        workspace_id: None,
        plan_execution_approval: None,
    });

    let _ = server.finish();

    assert!(result
        .hook_trace_records
        .iter()
        .any(|record| record.hook_point == TurnHookPoint::PlannerTurnPreflight));
    assert!(result
        .hook_trace_records
        .iter()
        .any(|record| record.hook_point == TurnHookPoint::PlannerToolSelection));

    let snapshot = runtime.load_session_snapshot(Some("planner-trace-session"));
    let trace = snapshot
        .turn_trace_history
        .last()
        .expect("planner trace should persist");
    assert!(trace
        .hook_trace_records
        .iter()
        .any(|record| record.hook_name == "planner.preflight.observe"));
    assert!(trace
        .hook_trace_records
        .iter()
        .any(|record| record.hook_name == "planner.tool_selection.observe"));
}

#[test]
fn run_turn_records_capability_mediation_trace_for_forced_tool_planner() {
    let _rt_guard = crate::agent::runtime_helper::TestRuntimeGuard::new();
    let selection = test_chat_provider_selection("http://localhost".to_string());
    let runtime = AgentRuntime::with_dependencies(
        SessionStore::memory_only(),
        Box::new(StaticResolver { selection }),
        Box::new(StubToolExecutor),
        Box::new(ForcedToolPlanner {
            tool_name: "workspace_list_files".to_string(),
            arguments: json!({}),
        }),
        Box::new(DefaultTurnContextBuilder),
        Box::new(DefaultTurnTelemetryBuilder),
    );

    let result = runtime.run_turn(TurnInput {
        message: "列出当前目录".to_string(),
        display_message: None,
        provider_id: None,
        model_id: None,
        reasoning_effort: None,
        workspace_mode: None,
        tool_authorization_mode: None,
        session_id: Some("capability-trace-session".to_string()),
        node_id: None,
        history: Vec::new(),
        images: Vec::new(),
        workspace_id: None,
        plan_execution_approval: None,
    });

    assert!(result
        .hook_trace_records
        .iter()
        .any(|record| record.hook_point == TurnHookPoint::CapabilityResolve));

    let capability_trace = result
        .hook_trace_records
        .iter()
        .find(|record| record.hook_point == TurnHookPoint::CapabilityResolve)
        .expect("capability resolve trace should exist");
    assert!(capability_trace
        .summary
        .contains("capability mediation resolved"));

    let snapshot = runtime.load_session_snapshot(Some("capability-trace-session"));
    let trace = snapshot
        .turn_trace_history
        .last()
        .expect("capability trace should persist");
    assert!(trace
        .hook_trace_records
        .iter()
        .any(|record| record.hook_name == "capability.resolve.observe"));
}

#[test]
fn run_turn_persists_terminal_hook_traces_on_completed_sync_turn() {
    let server = MockHttpServer::start(vec![json_response(json!({
        "choices": [
            {
                "message": {
                    "role": "assistant",
                    "content": "同步完成答案。"
                }
            }
        ],
        "usage": {
            "prompt_tokens": 16,
            "completion_tokens": 5,
            "total_tokens": 21
        }
    }))]);
    let mut runtime = build_runtime_for_test(test_provider_selection(server.base_url.clone()));
    runtime
        .register_hook_descriptor(observe_hook_descriptor(
            "observe.sync-checkpoint",
            10,
            TurnHookPoint::CheckpointPersistEnd,
        ))
        .expect("register sync checkpoint hook");
    runtime
        .register_hook_descriptor(observe_hook_descriptor(
            "observe.sync-finalize",
            20,
            TurnHookPoint::TurnFinalizeEnd,
        ))
        .expect("register sync finalize hook");

    let result = runtime.run_turn(TurnInput {
        message: "请直接同步回答。".to_string(),
        display_message: None,
        provider_id: None,
        model_id: None,
        reasoning_effort: None,
        workspace_mode: None,
        tool_authorization_mode: None,
        session_id: Some("sync-hook-trace-terminal".to_string()),
        node_id: None,
        history: Vec::new(),
        images: Vec::new(),
        workspace_id: None,
        plan_execution_approval: None,
    });

    let request_bodies = server.finish();
    assert_eq!(request_bodies.len(), 1);
    assert_eq!(result.phase, "ready");
    assert!(result
        .event_id
        .as_deref()
        .is_some_and(|value| value.starts_with("sync:sync-hook-trace-terminal:")));
    assert_eq!(result.event_type.as_deref(), Some("turn.completed"));
    assert_eq!(result.event_version.as_deref(), Some("turn-event-v1"));
    // PA-095：同步入口事件化后终态信封取自真实发射（turn:started=seq1、
    // 终态=seq2），不再单独分配。
    assert_eq!(result.sequence, Some(2));
    assert!(result.emitted_at_ms.is_some());
    assert!(result
        .hook_trace_records
        .iter()
        .any(|record| record.hook_name == "observe.sync-checkpoint"
            && record.hook_point == TurnHookPoint::CheckpointPersistEnd));
    assert!(result
        .hook_trace_records
        .iter()
        .any(|record| record.hook_name == "observe.sync-finalize"
            && record.hook_point == TurnHookPoint::TurnFinalizeEnd));

    let snapshot = runtime.load_session_snapshot(Some("sync-hook-trace-terminal"));
    let trace = snapshot
        .turn_trace_history
        .last()
        .expect("persisted sync trace");
    assert_eq!(trace.phase, "completed");
    assert!(trace
        .event_id
        .as_deref()
        .is_some_and(|value| value.starts_with("sync:sync-hook-trace-terminal:")));
    assert_eq!(trace.event_type.as_deref(), Some("turn.completed"));
    assert_eq!(trace.event_version.as_deref(), Some("turn-event-v1"));
    // PA-095：trace 信封与事件流同源（终态=seq2）。
    assert_eq!(trace.sequence, Some(2));
    assert!(trace.emitted_at_ms.is_some());
    assert!(trace
        .hook_trace_records
        .iter()
        .any(|record| record.hook_name == "observe.sync-checkpoint"
            && record.hook_point == TurnHookPoint::CheckpointPersistEnd));
    assert!(trace
        .hook_trace_records
        .iter()
        .any(|record| record.hook_name == "observe.sync-finalize"
            && record.hook_point == TurnHookPoint::TurnFinalizeEnd));
}

#[test]
fn run_turn_fail_turn_policy_on_checkpoint_boundary_persists_failed_sync_trace() {
    let server = MockHttpServer::start(vec![json_response(json!({
        "choices": [
            {
                "message": {
                    "role": "assistant",
                    "content": "checkpoint failturn answer"
                }
            }
        ]
    }))]);
    let mut runtime = build_runtime_for_test(test_provider_selection(server.base_url.clone()));
    runtime.set_hook_executor_for_test(Box::new(FailingHookExecutor));
    let mut descriptor = observe_hook_descriptor(
        "observe.sync-checkpoint-failturn",
        10,
        TurnHookPoint::CheckpointPersistEnd,
    );
    descriptor.default_failure_policy = HookFailurePolicy::FailTurn;
    descriptor.allowed_failure_policies =
        vec![HookFailurePolicy::Degrade, HookFailurePolicy::FailTurn];
    runtime
        .register_hook_descriptor(descriptor)
        .expect("register sync checkpoint failturn hook");

    let result = runtime.run_turn(TurnInput {
        message: "请回答一个会在 sync checkpoint failturn 的问题".to_string(),
        display_message: None,
        provider_id: None,
        model_id: None,
        reasoning_effort: None,
        workspace_mode: None,
        tool_authorization_mode: None,
        session_id: Some("sync-checkpoint-failturn".to_string()),
        node_id: None,
        history: Vec::new(),
        images: Vec::new(),
        workspace_id: None,
        plan_execution_approval: None,
    });

    let request_bodies = server.finish();
    assert_eq!(request_bodies.len(), 1);
    assert_eq!(result.phase, "failed");
    assert!(result
        .event_id
        .as_deref()
        .is_some_and(|value| value.starts_with("sync:sync-checkpoint-failturn:")));
    assert_eq!(result.event_type.as_deref(), Some("turn.failed"));
    assert_eq!(result.event_version.as_deref(), Some("turn-event-v1"));
    // PA-095：终态信封取自真实发射（started=seq1、failed=seq2）。
    assert_eq!(result.sequence, Some(2));
    assert!(result.emitted_at_ms.is_some());
    assert!(result.hook_trace_records.iter().any(|record| {
        record.hook_name == "observe.sync-checkpoint-failturn"
            && record.hook_point == TurnHookPoint::CheckpointPersistEnd
            && record.blocked
    }));
    assert!(result
        .assistant_message
        .contains("observe.sync-checkpoint-failturn"));

    let snapshot = runtime.load_session_snapshot(Some("sync-checkpoint-failturn"));
    let trace = snapshot
        .turn_trace_history
        .last()
        .expect("persisted failed sync trace");
    assert_eq!(trace.phase, "failed");
    assert!(trace
        .event_id
        .as_deref()
        .is_some_and(|value| value.starts_with("sync:sync-checkpoint-failturn:")));
    assert_eq!(trace.event_type.as_deref(), Some("turn.failed"));
    assert_eq!(trace.event_version.as_deref(), Some("turn-event-v1"));
    // PA-095：trace 信封与事件流同源（终态=seq2）。
    assert_eq!(trace.sequence, Some(2));
    assert!(trace.emitted_at_ms.is_some());
    assert!(trace.hook_trace_records.iter().any(|record| {
        record.hook_name == "observe.sync-checkpoint-failturn"
            && record.hook_point == TurnHookPoint::CheckpointPersistEnd
            && record.blocked
    }));
    assert!(trace
        .error
        .as_deref()
        .is_some_and(|error| error.contains("observe.sync-checkpoint-failturn")));
}

#[test]
fn run_turn_records_first_token_latency_for_reasoning_decision() {
    let server = MockHttpServer::start(vec![json_response(json!({
        "choices": [
            {
                "message": {
                    "role": "assistant",
                    "content": "最终答案。",
                    "reasoning_content": "先想一下。"
                }
            }
        ]
    }))]);
    let runtime = build_runtime_for_test(test_provider_selection(server.base_url.clone()));

    let result = runtime.run_turn(TurnInput {
        message: "请直接回答。".to_string(),
        display_message: None,
        provider_id: None,
        model_id: None,
        reasoning_effort: None,
        workspace_mode: None,
        tool_authorization_mode: None,
        session_id: Some("sync-reasoning-latency".to_string()),
        node_id: None,
        history: Vec::new(),
        images: Vec::new(),
        workspace_id: None,
        plan_execution_approval: None,
    });

    assert_eq!(result.phase, "ready");
    assert_eq!(result.assistant_message, "最终答案。");
    assert_eq!(result.first_token_latency_ms, None);
    assert!(result
        .provider_call_records
        .iter()
        .any(|record| record.turn_duration_ms.is_some()));

    let _ = server.finish();
}

#[test]
fn persisted_trace_timeline_uses_canonical_monitor_semantics() {
    let provider_meta = ProviderEventMeta {
        requested_name: "OpenAI".to_string(),
        provider_name: "OpenAI".to_string(),
        protocol: "openai".to_string(),
        model: "gpt-5".to_string(),
        context_window_tokens: None,
    };
    let build_context_observation = BuildContextObservation {
        request_format: "responses".to_string(),
        message_count: 4,
        image_count: 0,
        tool_count: 1,
        temperature: 0.0,
        max_output_tokens: 1024,
        stable_prefix_text: "system: stable".to_string(),
        semi_stable_context_text: "developer: retrieval summary".to_string(),
        volatile_input_text: "user: request".to_string(),
        prefix_mutation_reasons: vec![
            crate::agent::provider::PrefixMutationReason::HistoryBoundaryShifted,
        ],
        context_refresh_reason: None,
        instruction_scope_sources: Vec::new(),
        conversation_carry_mode: None,
        request_messages_text: "system: stable\nuser: request".to_string(),
        tool_definitions_text: "workspace.read_file(path)".to_string(),
    };
    let tool_activities = vec![crate::agent::telemetry::TurnToolActivity {
        id: "tool-read-file".to_string(),
        name: "workspace.read_file".to_string(),
        canonical_tool_name: Some("Read".to_string()),
        display_name_zh: Some("读取".to_string()),
        status: "done".to_string(),
        description: "read file done".to_string(),
        arguments_text: Some("{\"path\":\"src/main.ts\"}".to_string()),
        result_text: Some("{\"content\":\"ok\"}".to_string()),
        duration_seconds: Some(0.2),
        parent_activity_id: None,
        artifacts: None,
        error: None,
        capability_invocation: None,
    }];

    let timeline = build_persisted_trace_timeline(
        "读取文件",
        "completed",
        Some(&provider_meta),
        Some("primary"),
        Some("standard"),
        Some(&build_context_observation),
        &tool_activities,
        &[ModelHopTraceContent {
            text: "inspect before tool".to_string(),
            reasoning_content: Some("need file".to_string()),
        }],
        Some("final answer"),
        Some("summarize result"),
        None,
        None,
        Some(11),
        Some(3),
        Some(0),
        Some(7),
        Some(18),
        Some(99),
        Some(900),
    );

    let kinds = timeline
        .iter()
        .map(|entry| entry.kind.as_str())
        .collect::<Vec<_>>();
    // 持久化 trace timeline 自 aa2a0bf 起不再包含 "input" 首条目（trace 面板清理），
    // 用户输入条目由前端在展示层自行补全。这里断言规范化后的 monitor 语义。
    // PA-095 #3：tool/result → return_result 条目（与事件折叠重建同构）。
    assert_eq!(
        kinds,
        vec![
            "prepare_retrieval",
            "build_context",
            "call_model",
            "call_tool",
            "return_result",
            "call_model",
            "checkpoint_persist",
        ]
    );
    assert_eq!(timeline[0].label, "PREPARE RETRIEVAL");
    assert_eq!(timeline[3].label, "CALL TOOL #1 · workspace.read_file");
    // PA-095 #3：return_result 条目插入 tool 之后，后续条目索引 +1。
    assert_eq!(timeline[4].label, "RETURN RESULT");
    assert_eq!(timeline[5].label, "CALL MODEL #2");
    assert_eq!(timeline[2].text.as_deref(), Some("inspect before tool"));
    assert_eq!(timeline[2].reasoning_content.as_deref(), Some("need file"));
    assert_eq!(timeline[5].text.as_deref(), Some("final answer"));
    assert_eq!(
        timeline[5].reasoning_content.as_deref(),
        Some("summarize result")
    );
}
