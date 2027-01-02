use super::super::*;
use super::*;

#[test]
fn start_turn_stream_does_not_dispatch_unstable_prepare_or_context_hooks() {
    let server = MockHttpServer::start(vec![sse_response(&[
        json!({
            "choices": [
                {
                    "delta": {
                        "content": "稳定边界答案。"
                    }
                }
            ]
        }),
        json!({
            "choices": [],
            "usage": {
                "prompt_tokens": 12,
                "completion_tokens": 4,
                "total_tokens": 16
            }
        }),
    ])]);
    let mut runtime = build_runtime_for_test(test_provider_selection(server.base_url.clone()));
    runtime
        .register_hook_descriptor(observe_hook_descriptor(
            "observe.prepare-start",
            10,
            TurnHookPoint::TurnPrepareStart,
        ))
        .expect("register prepare start hook");
    runtime
        .register_hook_descriptor(observe_hook_descriptor(
            "observe.prepare-end",
            20,
            TurnHookPoint::TurnPrepareEnd,
        ))
        .expect("register prepare end hook");
    runtime
        .register_hook_descriptor(observe_hook_descriptor(
            "observe.context-start",
            30,
            TurnHookPoint::ContextBuildStart,
        ))
        .expect("register context start hook");
    runtime
        .register_hook_descriptor(observe_hook_descriptor(
            "observe.context-end",
            40,
            TurnHookPoint::ContextBuildEnd,
        ))
        .expect("register context end hook");
    runtime
        .register_hook_descriptor(observe_hook_descriptor(
            "observe.checkpoint-stable",
            50,
            TurnHookPoint::CheckpointPersistEnd,
        ))
        .expect("register checkpoint stable hook");
    let sink = RecordingTurnEventSink::new();

    runtime.start_turn_stream(
        &sink,
        "turn-unstable-boundary-not-dispatched".to_string(),
        TurnInput {
            message: "请给出稳定边界测试答案。".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("session-unstable-boundary-not-dispatched".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            harness_mode: None,
        },
    );

    let _ = server.finish();

    let unstable_hook_names = [
        "observe.prepare-start",
        "observe.prepare-end",
        "observe.context-start",
        "observe.context-end",
    ];
    let event_hook_names = sink
        .events
        .borrow()
        .iter()
        .flat_map(|(_, payload)| payload.hook_trace_records.clone().unwrap_or_default())
        .map(|record| record.hook_name)
        .collect::<Vec<_>>();

    assert!(event_hook_names
        .iter()
        .any(|name| name == "observe.checkpoint-stable"));
    for unstable_hook_name in unstable_hook_names {
        assert!(
            !event_hook_names
                .iter()
                .any(|name| name == unstable_hook_name),
            "unstable hook `{unstable_hook_name}` should not be dispatched in streamed events"
        );
    }

    let snapshot = runtime.load_session_snapshot(Some("session-unstable-boundary-not-dispatched"));
    let trace = snapshot
        .turn_trace_history
        .last()
        .expect("persisted turn trace");
    assert!(trace
        .hook_trace_records
        .iter()
        .any(|record| record.hook_name == "observe.checkpoint-stable"));
    for unstable_hook_name in [
        "observe.prepare-start",
        "observe.prepare-end",
        "observe.context-start",
        "observe.context-end",
    ] {
        assert!(
            !trace
                .hook_trace_records
                .iter()
                .any(|record| record.hook_name == unstable_hook_name),
            "unstable hook `{unstable_hook_name}` should not leak into persisted traces"
        );
    }
}

#[test]
fn start_turn_stream_fail_turn_policy_emits_failed_terminal_with_hook_evidence() {
    let server = MockHttpServer::start(vec![]);
    let mut runtime = build_runtime_for_test(test_provider_selection(server.base_url.clone()));
    runtime.set_hook_executor_for_test(Box::new(FailingHookExecutor));
    let mut descriptor =
        observe_hook_descriptor("observe.fail-turn", 10, TurnHookPoint::ModelCallStart);
    descriptor.default_failure_policy = HookFailurePolicy::FailTurn;
    descriptor.allowed_failure_policies =
        vec![HookFailurePolicy::Degrade, HookFailurePolicy::FailTurn];
    runtime
        .register_hook_descriptor(descriptor)
        .expect("register fail-turn hook");
    let sink = RecordingTurnEventSink::new();

    runtime.start_turn_stream(
        &sink,
        "turn-hook-failturn".to_string(),
        TurnInput {
            message: "请尝试开始一个会被 hook failturn 阻断的 turn".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("session-hook-failturn".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            harness_mode: None,
        },
    );

    let request_bodies = server.finish();
    assert!(request_bodies.is_empty());

    let events = sink.events.borrow();
    let trace_event = events
        .iter()
        .find_map(|(name, payload)| (name == "turn:trace").then_some(payload.clone()))
        .expect("trace event");
    let failed_event = events
        .iter()
        .find_map(|(name, payload)| (name == "turn:failed").then_some(payload.clone()))
        .expect("failed event");

    assert_eq!(trace_event.phase.as_deref(), Some("calling_model"));
    assert_eq!(failed_event.phase.as_deref(), Some("failed"));
    assert!(failed_event
        .error
        .as_deref()
        .is_some_and(|error| error.contains("observe.fail-turn")));
    assert_eq!(
        trace_event
            .hook_trace_records
            .as_ref()
            .map(|records| records.len()),
        Some(1)
    );
    assert_eq!(
        failed_event
            .hook_trace_records
            .as_ref()
            .map(|records| records.len()),
        Some(1)
    );
    assert!(failed_event
        .hook_trace_records
        .as_ref()
        .and_then(|records| records.first())
        .is_some_and(|record| record.blocked));
    assert_hook_boundary_alignment(
        &failed_event,
        TurnHookPoint::TurnFinalizeEnd,
        "turn.failed",
        "failed",
    );

    let snapshot = runtime.load_session_snapshot(Some("session-hook-failturn"));
    let trace = snapshot
        .turn_trace_history
        .last()
        .expect("persisted failed trace");
    assert_eq!(trace.phase, "failed");
    assert!(trace
        .error
        .as_deref()
        .is_some_and(|error| error.contains("observe.fail-turn")));
    assert_eq!(trace.hook_trace_records.len(), 1);
    assert!(trace.hook_trace_records[0].blocked);
}

#[test]
fn start_turn_stream_fail_turn_policy_on_tool_call_start_stops_before_tool_execution() {
    let server = MockHttpServer::start(vec![
        json_response(decision_tool_call(
            "workspace_list_files",
            json!({"path": ".", "limit": 40}),
        )),
        json_response(decision_tool_call(
            "workspace_list_files",
            json!({"path": ".", "limit": 40}),
        )),
    ]);
    let tool_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut runtime = build_runtime_for_test_with_tool_executor(
        test_provider_selection(server.base_url.clone()),
        Box::new(CountingToolExecutor {
            calls: Arc::clone(&tool_calls),
        }),
    );
    runtime.set_hook_executor_for_test(Box::new(FailingHookExecutor));
    let mut descriptor = observe_hook_descriptor(
        "observe.tool-start-failturn",
        10,
        TurnHookPoint::ToolCallStart,
    );
    descriptor.default_failure_policy = HookFailurePolicy::FailTurn;
    descriptor.allowed_failure_policies =
        vec![HookFailurePolicy::Degrade, HookFailurePolicy::FailTurn];
    runtime
        .register_hook_descriptor(descriptor)
        .expect("register tool-start failturn hook");
    let sink = RecordingTurnEventSink::new();

    runtime.start_turn_stream(
        &sink,
        "turn-tool-start-failturn".to_string(),
        TurnInput {
            message: "请先列出文件。".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("session-tool-start-failturn".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            harness_mode: None,
        },
    );

    let request_bodies = server.finish();
    assert!((1..=2).contains(&request_bodies.len()));
    assert_eq!(tool_calls.load(AtomicOrdering::SeqCst), 0);

    let events = sink.events.borrow();
    let tool_started = events
        .iter()
        .find_map(|(name, payload)| {
            (name == "turn:tool" && payload.event_type.as_deref() == Some("turn.tool_call_started"))
                .then_some(payload.clone())
        })
        .expect("tool started event");
    let failed = events
        .iter()
        .find_map(|(name, payload)| (name == "turn:failed").then_some(payload.clone()))
        .expect("failed event");

    assert_eq!(
        tool_started
            .hook_trace_records
            .as_ref()
            .map(|records| records.len()),
        Some(1)
    );
    assert_eq!(
        failed
            .hook_trace_records
            .as_ref()
            .map(|records| records.len()),
        Some(1)
    );
    assert!(failed
        .error
        .as_deref()
        .is_some_and(|error| error.contains("observe.tool-start-failturn")));

    let snapshot = runtime.load_session_snapshot(Some("session-tool-start-failturn"));
    let trace = snapshot
        .turn_trace_history
        .last()
        .expect("persisted failed trace");
    assert_eq!(trace.phase, "failed");
    assert_eq!(trace.hook_trace_records.len(), 1);
    assert!(trace.hook_trace_records[0].blocked);
}

#[test]
fn start_turn_stream_fail_turn_policy_on_tool_call_end_stops_before_followup_model_call() {
    let server = MockHttpServer::start(vec![
        json_response(decision_tool_call(
            "workspace_list_files",
            json!({"path": ".", "limit": 40}),
        )),
        json_response(decision_tool_call(
            "workspace_list_files",
            json!({"path": ".", "limit": 40}),
        )),
    ]);
    let tool_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut runtime = build_runtime_for_test_with_tool_executor(
        test_provider_selection(server.base_url.clone()),
        Box::new(CountingToolExecutor {
            calls: Arc::clone(&tool_calls),
        }),
    );
    runtime.set_hook_executor_for_test(Box::new(FailingHookExecutor));
    let mut descriptor =
        observe_hook_descriptor("observe.tool-end-failturn", 10, TurnHookPoint::ToolCallEnd);
    descriptor.default_failure_policy = HookFailurePolicy::FailTurn;
    descriptor.allowed_failure_policies =
        vec![HookFailurePolicy::Degrade, HookFailurePolicy::FailTurn];
    runtime
        .register_hook_descriptor(descriptor)
        .expect("register tool-end failturn hook");
    let sink = RecordingTurnEventSink::new();

    runtime.start_turn_stream(
        &sink,
        "turn-tool-end-failturn".to_string(),
        TurnInput {
            message: "请先列出文件。".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("session-tool-end-failturn".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            harness_mode: None,
        },
    );

    let request_bodies = server.finish();
    assert!((1..=2).contains(&request_bodies.len()));
    assert_eq!(tool_calls.load(AtomicOrdering::SeqCst), 1);

    let events = sink.events.borrow();
    let tool_completed = events
        .iter()
        .find_map(|(name, payload)| {
            (name == "turn:tool"
                && payload.event_type.as_deref() == Some("turn.tool_call_completed"))
            .then_some(payload.clone())
        })
        .expect("tool completed event");
    let failed = events
        .iter()
        .find_map(|(name, payload)| (name == "turn:failed").then_some(payload.clone()))
        .expect("failed event");

    assert_eq!(
        tool_completed
            .hook_trace_records
            .as_ref()
            .map(|records| records.len()),
        Some(1)
    );
    assert_eq!(
        failed
            .hook_trace_records
            .as_ref()
            .map(|records| records.len()),
        Some(1)
    );
    assert!(failed
        .error
        .as_deref()
        .is_some_and(|error| error.contains("observe.tool-end-failturn")));

    let snapshot = runtime.load_session_snapshot(Some("session-tool-end-failturn"));
    let trace = snapshot
        .turn_trace_history
        .last()
        .expect("persisted failed trace");
    assert_eq!(trace.phase, "failed");
    assert_eq!(trace.hook_trace_records.len(), 1);
    assert!(trace.hook_trace_records[0].blocked);
}

#[test]
fn start_turn_stream_fail_turn_policy_on_checkpoint_boundary_emits_failed_instead_of_completed() {
    let server = MockHttpServer::start(vec![sse_response(&[
        json!({
            "choices": [
                {
                    "delta": {
                        "content": "checkpoint failturn answer"
                    }
                }
            ]
        }),
        json!({
            "choices": [],
            "usage": {
                "prompt_tokens": 12,
                "completion_tokens": 4,
                "total_tokens": 16
            }
        }),
    ])]);
    let mut runtime = build_runtime_for_test(test_provider_selection(server.base_url.clone()));
    runtime.set_hook_executor_for_test(Box::new(FailingHookExecutor));
    let mut descriptor = observe_hook_descriptor(
        "observe.checkpoint-failturn",
        10,
        TurnHookPoint::CheckpointPersistEnd,
    );
    descriptor.default_failure_policy = HookFailurePolicy::FailTurn;
    descriptor.allowed_failure_policies =
        vec![HookFailurePolicy::Degrade, HookFailurePolicy::FailTurn];
    runtime
        .register_hook_descriptor(descriptor)
        .expect("register checkpoint failturn hook");
    let sink = RecordingTurnEventSink::new();

    runtime.start_turn_stream(
        &sink,
        "turn-checkpoint-failturn".to_string(),
        TurnInput {
            message: "请回答一个会在 checkpoint boundary failturn 的问题".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("session-checkpoint-failturn".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            harness_mode: None,
        },
    );

    let _ = server.finish();
    let events = sink.events.borrow();
    assert!(!events.iter().any(|(name, _)| name == "turn:completed"));
    let checkpoint = events
        .iter()
        .find_map(|(name, payload)| {
            (name == "turn:checkpoint_persisted").then_some(payload.clone())
        })
        .expect("checkpoint persisted event");
    let failed = events
        .iter()
        .find_map(|(name, payload)| (name == "turn:failed").then_some(payload.clone()))
        .expect("failed event");

    assert!(checkpoint
        .hook_trace_records
        .as_ref()
        .is_some_and(|records| {
            records.iter().any(|record| {
                record.hook_name == "observe.checkpoint-failturn"
                    && record.hook_point == TurnHookPoint::CheckpointPersistEnd
                    && record.blocked
            })
        }));
    assert!(failed.hook_trace_records.as_ref().is_some_and(|records| {
        records.iter().any(|record| {
            record.hook_name == "observe.checkpoint-failturn"
                && record.hook_point == TurnHookPoint::CheckpointPersistEnd
                && record.blocked
        })
    }));
    assert!(failed
        .error
        .as_deref()
        .is_some_and(|error| error.contains("observe.checkpoint-failturn")));

    let snapshot = runtime.load_session_snapshot(Some("session-checkpoint-failturn"));
    let trace = snapshot
        .turn_trace_history
        .last()
        .expect("persisted failed trace");
    assert_eq!(trace.phase, "failed");
    assert!(trace.hook_trace_records.iter().any(|record| {
        record.hook_name == "observe.checkpoint-failturn"
            && record.hook_point == TurnHookPoint::CheckpointPersistEnd
            && record.blocked
    }));
}

#[test]
fn start_turn_stream_fail_turn_policy_on_finalize_boundary_emits_failed_with_terminal_hook_evidence(
) {
    // wave-36 PA-139：归属校验——本用例独有的用户消息（provider 请求 volatile 输入必含），
    // 杂散连接（其它用例迟到重试命中本端口）被 503 拒绝而不消费队列。
    let server = MockHttpServer::start_with_predicate(
        vec![sse_response(&[
            json!({
                "choices": [
                    {
                        "delta": {
                            "content": "finalize failturn answer"
                        }
                    }
                ]
            }),
            json!({
                "choices": [],
                "usage": {
                    "prompt_tokens": 12,
                    "completion_tokens": 4,
                    "total_tokens": 16
                }
            }),
        ])],
        std::sync::Arc::new(|body: &str| {
            body.contains("会在 finalize boundary failturn 的问题")
        }),
    );
    let mut runtime = build_runtime_for_test(test_provider_selection(server.base_url.clone()));
    runtime.set_hook_executor_for_test(Box::new(FailingHookExecutor));
    runtime
        .register_hook_descriptor(observe_hook_descriptor(
            "observe.checkpoint-ok",
            10,
            TurnHookPoint::CheckpointPersistEnd,
        ))
        .expect("register checkpoint observe hook");
    let mut descriptor = observe_hook_descriptor(
        "observe.finalize-failturn",
        20,
        TurnHookPoint::TurnFinalizeEnd,
    );
    descriptor.default_failure_policy = HookFailurePolicy::FailTurn;
    descriptor.allowed_failure_policies =
        vec![HookFailurePolicy::Degrade, HookFailurePolicy::FailTurn];
    runtime
        .register_hook_descriptor(descriptor)
        .expect("register finalize failturn hook");
    let sink = RecordingTurnEventSink::new();

    runtime.start_turn_stream(
        &sink,
        "turn-finalize-failturn".to_string(),
        TurnInput {
            message: "请回答一个会在 finalize boundary failturn 的问题".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("session-finalize-failturn".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            harness_mode: None,
        },
    );

    let _ = server.finish();
    let events = sink.events.borrow();
    assert!(!events.iter().any(|(name, _)| name == "turn:completed"));
    let checkpoint = events
        .iter()
        .find_map(|(name, payload)| {
            (name == "turn:checkpoint_persisted").then_some(payload.clone())
        })
        .expect("checkpoint persisted event");
    let failed = events
        .iter()
        .find_map(|(name, payload)| (name == "turn:failed").then_some(payload.clone()))
        .expect("failed event");

    assert!(checkpoint
        .hook_trace_records
        .as_ref()
        .is_some_and(|records| {
            records.iter().any(|record| {
                record.hook_name == "observe.checkpoint-ok"
                    && record.hook_point == TurnHookPoint::CheckpointPersistEnd
            })
        }));
    assert!(failed
        .hook_trace_records
        .as_ref()
        .is_some_and(|records| records
            .iter()
            .any(|record| { record.hook_name == "observe.finalize-failturn" && record.blocked })));

    let snapshot = runtime.load_session_snapshot(Some("session-finalize-failturn"));
    let trace = snapshot
        .turn_trace_history
        .last()
        .expect("persisted failed trace");
    assert_eq!(trace.phase, "failed");
    assert!(trace
        .hook_trace_records
        .iter()
        .any(|record| record.hook_name == "observe.finalize-failturn" && record.blocked));
}

#[test]
fn run_turn_fail_turn_policy_on_tool_call_end_returns_failed_before_followup_model_call() {
    let server = MockHttpServer::start(vec![json_response(decision_tool_call(
        "workspace_list_files",
        json!({"path": ".", "limit": 40}),
    ))]);
    let tool_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut runtime = build_runtime_for_test_with_tool_executor(
        test_provider_selection(server.base_url.clone()),
        Box::new(CountingToolExecutor {
            calls: Arc::clone(&tool_calls),
        }),
    );
    runtime.set_hook_executor_for_test(Box::new(FailingHookExecutor));
    let mut descriptor = observe_hook_descriptor(
        "observe.sync-tool-end-failturn",
        10,
        TurnHookPoint::ToolCallEnd,
    );
    descriptor.default_failure_policy = HookFailurePolicy::FailTurn;
    descriptor.allowed_failure_policies =
        vec![HookFailurePolicy::Degrade, HookFailurePolicy::FailTurn];
    runtime
        .register_hook_descriptor(descriptor)
        .expect("register sync tool-end failturn hook");

    let result = runtime.run_turn(TurnInput {
        message: "请先列出文件。".to_string(),
        display_message: None,
        provider_id: None,
        model_id: None,
        reasoning_effort: None,
        workspace_mode: None,
        tool_authorization_mode: None,
        session_id: Some("sync-tool-end-failturn".to_string()),
        node_id: None,
        history: Vec::new(),
        images: Vec::new(),
        workspace_id: None,
            harness_mode: None,
    });

    let request_bodies = server.finish();
    assert_eq!(request_bodies.len(), 1);
    assert_eq!(tool_calls.load(AtomicOrdering::SeqCst), 1);
    assert_eq!(result.phase, "failed");
    assert!(result
        .assistant_message
        .contains("observe.sync-tool-end-failturn"));
    assert!(result
        .hook_trace_records
        .iter()
        .any(|record| record.hook_name == "observe.sync-tool-end-failturn" && record.blocked));
}

#[test]
fn start_turn_stream_persists_terminal_hook_traces_on_stable_boundaries() {
    let server = MockHttpServer::start(vec![sse_response(&[
        json!({
            "choices": [
                {
                    "delta": {
                        "reasoning_content": "先想一下。"
                    }
                }
            ]
        }),
        json!({
            "choices": [
                {
                    "delta": {
                        "content": "最终答案。"
                    }
                }
            ]
        }),
        json!({
            "choices": [],
            "usage": {
                "prompt_tokens": 20,
                "completion_tokens": 6,
                "total_tokens": 26
            }
        }),
    ])]);
    let mut runtime = build_runtime_for_test(test_provider_selection(server.base_url.clone()));
    runtime
        .register_hook_descriptor(observe_hook_descriptor(
            "observe.checkpoint",
            10,
            TurnHookPoint::CheckpointPersistEnd,
        ))
        .expect("register checkpoint hook");
    runtime
        .register_hook_descriptor(observe_hook_descriptor(
            "observe.finalize",
            20,
            TurnHookPoint::TurnFinalizeEnd,
        ))
        .expect("register finalize hook");
    let sink = RecordingTurnEventSink::new();

    runtime.start_turn_stream(
        &sink,
        "turn-hook-trace-terminal".to_string(),
        TurnInput {
            message: "请直接回答。".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("stream-hook-trace-terminal".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            harness_mode: None,
        },
    );

    let _ = server.finish();
    {
        let events = sink.events.borrow();
        let checkpoint_persisted = events
            .iter()
            .find_map(|(name, payload)| {
                (name == "turn:checkpoint_persisted"
                    && payload.event_type.as_deref() == Some("turn.checkpoint_persisted"))
                .then_some(payload.clone())
            })
            .expect("checkpoint persisted event");
        let completed = events
            .iter()
            .find_map(|(name, payload)| {
                (name == "turn:completed"
                    && payload.event_type.as_deref() == Some("turn.completed"))
                .then_some(payload.clone())
            })
            .expect("completed event");

        let checkpoint_records = checkpoint_persisted
            .hook_trace_records
            .clone()
            .expect("checkpoint hook traces");
        assert_eq!(checkpoint_records.len(), 1);
        assert_eq!(checkpoint_records[0].hook_name, "observe.checkpoint");
        assert_eq!(
            checkpoint_records[0].hook_point,
            TurnHookPoint::CheckpointPersistEnd
        );

        let completed_records = completed
            .hook_trace_records
            .clone()
            .expect("completed hook traces");
        assert!(completed_records
            .iter()
            .any(|record| record.hook_name == "observe.checkpoint"
                && record.hook_point == TurnHookPoint::CheckpointPersistEnd));
        assert!(completed_records
            .iter()
            .any(|record| record.hook_name == "observe.finalize"
                && record.hook_point == TurnHookPoint::TurnFinalizeEnd));
    }

    let snapshot = runtime.load_session_snapshot(Some("stream-hook-trace-terminal"));
    let trace = snapshot
        .turn_trace_history
        .last()
        .expect("persisted turn trace");
    assert!(trace
        .hook_trace_records
        .iter()
        .any(|record| record.hook_name == "observe.checkpoint"
            && record.hook_point == TurnHookPoint::CheckpointPersistEnd));
    assert!(trace
        .hook_trace_records
        .iter()
        .any(|record| record.hook_name == "observe.finalize"
            && record.hook_point == TurnHookPoint::TurnFinalizeEnd));
}

/// B017：失败轮保留已产出正文 —— `fail_stream_turn_with_hook_dispatch` 的 `partial_text` 透传。
///
/// 覆盖两面：
/// 1. `Some(正文)` ⇒ `turn:failed` 事件 text **含**该正文（trace `pa_01a1a134` turn-3 场景：
///    工具反复失败直到熔断，用户不该只看到 "This turn failed."）；
/// 2. `None` ⇒ 事件 text 逐字仍是 `This turn failed.`（历史冻结断言的兼容锁）。
#[test]
fn fail_stream_turn_with_hook_dispatch_forwards_partial_text() {
    let runtime = AgentRuntimeBuilder::desktop().session_store(SessionStore::memory_only()).build();
    let control = crate::agent::execution_control::ExecutionControlRegistry::new();

    // ① Some(正文)
    control.register_turn("turn-b017-with-text", None, None);
    let sink = RecordingTurnEventSink::new();
    runtime.fail_stream_turn_with_hook_dispatch(
        &sink,
        &control,
        None,
        "turn-b017-with-text",
        "user message",
        None,
        None,
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        None,
        None,
        1,
        "provider exploded".to_string(),
        Some("已经产出的一段正文".to_string()),
        // 本用例不构造 hop：失败轮无工具往返可恢复。
        None,
    );
    let events = sink.events.borrow();
    let failed = events
        .iter()
        .find(|(name, _)| name == "turn:failed")
        .unwrap_or_else(|| panic!("必须发出 turn:failed，实际事件={:?}", events.len()));
    let with_text = failed.1.text.clone().unwrap_or_default();
    drop(events);
    eprintln!("[b017] partial_text=Some ⇒ turn:failed text={with_text:?}");
    assert!(
        with_text.contains("已经产出的一段正文"),
        "B017：失败事件正文必须保留已产出内容，实际 text={with_text:?}"
    );
    assert_ne!(
        with_text, "This turn failed.",
        "B017：有正文时不得退化成占位文案"
    );

    // P0 门禁（真实事故 pa_01a1c4d0）：失败轮必须落进历史。
    //
    // 事故形态：上游报错后这一轮「只落 trace、不落历史」，下一条用户消息进来时
    // `prepare_turn` 取到的 carry 里根本没有这一轮 —— 原话与已产出正文全部消失，
    // 模型只能从头再问一遍。这里锁的就是「失败轮次同样成对写入 user + assistant」。
    let snapshot = {
        let mut sessions = runtime
            .sessions
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        sessions.snapshot_at(None, None, &[])
    };
    assert!(
        snapshot
            .history
            .iter()
            .any(|message| message.role == "user" && message.content == "user message"),
        "P0：失败轮的 user 原话必须进历史，实际 history={:?}",
        snapshot
            .history
            .iter()
            .map(|message| (message.role.as_str(), message.content.as_str()))
            .collect::<Vec<_>>()
    );
    let failed_assistant = snapshot
        .history
        .iter()
        .find(|message| message.role == "assistant")
        .map(|message| message.content.clone())
        .unwrap_or_default();
    assert!(
        failed_assistant.contains("已经产出的一段正文"),
        "P0：失败轮的已产出正文必须进历史检查点，实际 assistant={failed_assistant:?}"
    );

    // ② None（兼容锁）
    control.register_turn("turn-b017-no-text", None, None);
    let sink_without = RecordingTurnEventSink::new();
    runtime.fail_stream_turn_with_hook_dispatch(
        &sink_without,
        &control,
        None,
        "turn-b017-no-text",
        "user message",
        None,
        None,
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        None,
        None,
        1,
        "provider exploded".to_string(),
        None,
        // 本用例不构造 hop：失败轮无工具往返可恢复。
        None,
    );
    let events = sink_without.events.borrow();
    let failed = events
        .iter()
        .find(|(name, _)| name == "turn:failed")
        .expect("必须发出 turn:failed");
    let without_text = failed.1.text.clone().unwrap_or_default();
    drop(events);
    eprintln!("[b017] partial_text=None ⇒ turn:failed text={without_text:?}");
    assert_eq!(
        without_text, "This turn failed.",
        "B017：无正文时必须逐字保持既有占位文案（兼容锁）"
    );
}

#[test]
fn start_turn_stream_uses_sink_for_empty_input_failure() {
    let mut runtime = AgentRuntimeBuilder::desktop().session_store(SessionStore::memory_only()).build();
    let sink = RecordingTurnEventSink::new();

    runtime.start_turn_stream(
        &sink,
        "turn-empty".to_string(),
        TurnInput {
            message: "   ".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("test-session".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            harness_mode: None,
        },
    );

    let events = sink.events.borrow();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0, "turn:failed");
    assert_eq!(events[0].1.turn_id, "turn-empty");
    assert_eq!(events[0].1.phase.as_deref(), Some("failed"));
    assert_eq!(events[0].1.error.as_deref(), Some("Message is empty."));
    assert_hook_boundary_alignment(
        &events[0].1,
        TurnHookPoint::TurnFinalizeEnd,
        "turn.failed",
        "failed",
    );
}

#[test]
fn start_turn_stream_can_emit_cancelled_when_stop_requested_before_plan() {
    let selection = test_provider_selection("http://127.0.0.1:1/v1".to_string());
    let runtime = build_runtime_for_test(selection);
    let sink = RecordingTurnEventSink::new();
    let control = ExecutionControlRegistry::new();

    control.register_turn("turn-cancelled", Some("stop-session"), None);
    let response = control.request_stop(
        "turn-cancelled",
        crate::agent::stop_escalation::StopReason::User,
    );
    assert!(response.accepted);

    runtime.start_turn_stream_with_control(
        &sink,
        &control,
        "turn-cancelled".to_string(),
        TurnInput {
            message: "继续读取 tauri.conf.json".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("stop-session".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            harness_mode: None,
        },
    );

    let events = sink.events.borrow();
    assert!(events.iter().any(|(name, payload)| {
        name == "turn:cancelled"
            && payload.turn_id == "turn-cancelled"
            && payload.error.as_deref() == Some("stopped_by_user")
    }));
    let cancelled = events
        .iter()
        .find_map(|(name, payload)| (name == "turn:cancelled").then_some(payload.clone()))
        .expect("cancelled event");
    assert_hook_boundary_alignment(
        &cancelled,
        TurnHookPoint::TurnFinalizeEnd,
        "turn.cancelled",
        "cancelled",
    );

    let snapshot = runtime.load_session_snapshot(Some("stop-session"));
    assert_eq!(snapshot.history.len(), 2);
    assert_eq!(snapshot.history[0].role, "user");
    assert_eq!(snapshot.history[0].content, "继续读取 tauri.conf.json");
    assert_eq!(snapshot.history[1].role, "assistant");
    assert_eq!(snapshot.history[1].content, CANCELLED_TURN_MESSAGE);
}

/// PA-095：同步 run_turn 与 streaming 入口事件序列等价性——completed 主干 +
/// failed 分支逐事件类型对比。assistant/chunk 为 streaming 增量推送独有
/// （同步入口无 delta），剔除后骨架必须一致；悬挂 turn 不变式：凡发射
/// turn/start 的 turn 必有 turn/end 终态配对。事件经测试多播 sink 捕获
/// （生产单槽通道可被并行测试的 HostControlPlane 构建覆盖），按 session_id
/// 隔离其他测试的事件。
#[test]
fn run_turn_and_start_turn_stream_produce_equivalent_event_sequences() {
    let persisted: Arc<Mutex<Vec<(String, String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let persisted_for_channel = Arc::clone(&persisted);
    // 守卫式注册：Drop 仅移除本 sink（并行测试互不清除对方注册）。
    let _sink_guard = crate::agent::turn_flow::register_event_persist_test_sink(Arc::new(
        move |session_id, turn_id, event, _terminal| {
            persisted_for_channel.lock().expect("persisted lock").push((
                session_id.to_string(),
                turn_id.to_string(),
                event.type_name().to_string(),
            ));
        },
    ));

    // 骨架提取：本 session 的事件类型序列，剔除 streaming 独有的 assistant/chunk。
    fn skeleton(records: &[(String, String, String)], session: &str) -> Vec<String> {
        records
            .iter()
            // B214/P1-4：`llm/retry` 与 `llm/retry_started` 的条数依赖传输路径的实时预算
            // （sync aggregate deadline vs stream 读循环），不属于 turn 生命周期骨架；
            // 重试事实由专门的持久化用例覆盖。
            .filter(|(sid, _, event_type)| {
                sid == session
                    && event_type != "assistant/chunk"
                    && event_type != "llm/retry"
                    && event_type != "llm/retry_started"
            })
            .map(|(_, _, event_type)| event_type.clone())
            .collect()
    }

    // ---- completed 主干：同步入口（JSON completion 带 usage）----
    let sync_server = MockHttpServer::start(vec![json_response(json!({
        "choices": [{"message": {"role": "assistant", "content": "同步等价答案。"}}],
        "usage": {"prompt_tokens": 12, "completion_tokens": 4, "total_tokens": 16}
    }))]);
    let sync_runtime =
        build_runtime_for_test(test_provider_selection(sync_server.base_url.clone()));
    let sync_result = sync_runtime.run_turn(TurnInput {
        message: "同步等价问题".to_string(),
        display_message: None,
        provider_id: None,
        model_id: None,
        reasoning_effort: None,
        workspace_mode: None,
        tool_authorization_mode: None,
        session_id: Some("eq-sync-session".to_string()),
        node_id: None,
        history: Vec::new(),
        images: Vec::new(),
        workspace_id: None,
            harness_mode: None,
    });
    // 同步入口成功终态的 TurnResult.phase 惯例为 "ready"（事件流终态仍为
    // turn/end completed——两者语义层不同）。
    assert_eq!(sync_result.phase, "ready", "sync turn must complete");
    let _ = sync_server.finish();

    // ---- completed 主干：streaming 入口（SSE 内容 + usage chunk）----
    let stream_server = MockHttpServer::start(vec![sse_response(&[
        json!({"choices": [{"delta": {"content": "流式等价答案。"}}]}),
        json!({
            "choices": [],
            "usage": {"prompt_tokens": 12, "completion_tokens": 4, "total_tokens": 16}
        }),
    ])]);
    let mut stream_runtime =
        build_runtime_for_test(test_provider_selection(stream_server.base_url.clone()));
    let sink = RecordingTurnEventSink::new();
    stream_runtime.start_turn_stream(
        &sink,
        "eq-stream-turn".to_string(),
        parallel_batch_turn_input(
            "流式等价问题",
            "eq-stream-session",
        ),
    );
    let _ = stream_server.finish();

    // ---- failed 分支：两入口均打不可达端点 ----
    let failed_sync_runtime =
        build_runtime_for_test(test_provider_selection("http://127.0.0.1:1/v1".to_string()));
    let failed_sync_result = failed_sync_runtime.run_turn(TurnInput {
        message: "同步失败分支".to_string(),
        display_message: None,
        provider_id: None,
        model_id: None,
        reasoning_effort: None,
        workspace_mode: None,
        tool_authorization_mode: None,
        session_id: Some("eq-sync-failed-session".to_string()),
        node_id: None,
        history: Vec::new(),
        images: Vec::new(),
        workspace_id: None,
            harness_mode: None,
    });
    assert_eq!(failed_sync_result.phase, "failed", "sync turn must fail");

    let mut failed_stream_runtime =
        build_runtime_for_test(test_provider_selection("http://127.0.0.1:1/v1".to_string()));
    let failed_sink = RecordingTurnEventSink::new();
    failed_stream_runtime.start_turn_stream(
        &failed_sink,
        "eq-stream-failed-turn".to_string(),
        parallel_batch_turn_input(
            "流式失败分支",
            "eq-stream-failed-session",
        ),
    );

    let records = persisted.lock().expect("persisted lock").clone();
    drop(_sink_guard);

    // completed 主干骨架对比。
    let sync_skeleton = skeleton(&records, "eq-sync-session");
    let stream_skeleton = skeleton(&records, "eq-stream-session");
    assert_eq!(
        sync_skeleton, stream_skeleton,
        "completed skeleton must match (assistant/chunk excluded)"
    );
    assert_eq!(
        sync_skeleton,
        vec![
            "turn/start".to_string(),
            "context/observation".to_string(),
            "user/message".to_string(),
            // PA-095 #4：初始 call 的 StepStart（turn:started 承担 step 0）。
            "step/start".to_string(),
            "runtime/reminder".to_string(),
            "assistant/message".to_string(),
            "provider/usage".to_string(),
            // PA-095 #4：usage 结算同点的 StepEnd（单 call → 1 对）。
            "step/end".to_string(),
            // 契约变更：F1 I1 新增 turn/speed 事件（见 .dev-team/diag-tps/fix/contract-v3.md）。
            // 它必须作为**显式存在的一条**参与整段有序相等断言（不是「忽略多出事件」的弱断言）；
            // 位置是契约的一部分：`turn_flow::emit_event` 里 `settle_turn_speed_evidence`
            // 先于 `build_turn_end_event` 派发 ⇒ 固定落在 terminal `turn/end` 之前。
            "turn/speed".to_string(),
            "turn/end".to_string(),
        ],
        "completed skeleton shape"
    );

    // failed 分支骨架对比。
    let sync_failed_skeleton = skeleton(&records, "eq-sync-failed-session");
    let stream_failed_skeleton = skeleton(&records, "eq-stream-failed-session");
    assert_eq!(
        sync_failed_skeleton, stream_failed_skeleton,
        "failed skeleton must match"
    );
    assert_eq!(
        sync_failed_skeleton.last().map(String::as_str),
        Some("turn/end"),
        "failed branch terminates with turn/end"
    );

    // 悬挂 turn 不变式：凡有 turn/start 的 turn 必有 turn/end 终态。
    // 只检查本测试的 session（多播 sink 会收到其他并行测试的进行中 turn，
    // 其终态尚未发射，不构成悬挂）。
    let own_sessions: std::collections::HashSet<&str> = [
        "eq-sync-session",
        "eq-stream-session",
        "eq-sync-failed-session",
        "eq-stream-failed-session",
    ]
    .into_iter()
    .collect();
    let mut turns_with_start: std::collections::HashSet<(String, String)> =
        std::collections::HashSet::new();
    let mut turns_with_end: std::collections::HashSet<(String, String)> =
        std::collections::HashSet::new();
    for (session, turn, event_type) in &records {
        if !own_sessions.contains(session.as_str()) {
            continue;
        }
        match event_type.as_str() {
            "turn/start" => {
                turns_with_start.insert((session.clone(), turn.clone()));
            }
            "turn/end" => {
                turns_with_end.insert((session.clone(), turn.clone()));
            }
            _ => {}
        }
    }
    for turn in &turns_with_start {
        assert!(
            turns_with_end.contains(turn),
            "dangling turn without terminal: {turn:?}"
        );
    }
}

/// PA-095 #4：多 hop turn（streaming 3 次 provider call + 2 次工具）事件重建
/// timeline——call_model 条目数 = hop 数，chunk 文本归属正确 hop；
/// StepEnd 与 ProviderUsage 相邻成对。sync 变体（无 StepStart 的 step≥1）
/// 经 usage 兜底创建同样收敛到 hop 数。
#[test]
fn multi_hop_turn_rebuilds_timeline_with_per_hop_call_model_entries() {
    use crate::agent::projection::{Projection, TraceProjectionState};
    use crate::agent::turn_event::TurnEvent;

    // 事件收集：(session, turn, event)，发射序即日志序（合成 seq 用）。
    let collected: Arc<Mutex<Vec<(String, String, TurnEvent)>>> = Arc::new(Mutex::new(Vec::new()));
    let collected_for_sink = Arc::clone(&collected);
    // 守卫式注册：Drop 仅移除本 sink（并行测试互不清除对方注册）。
    let _sink_guard = crate::agent::turn_flow::register_event_persist_test_sink(Arc::new(
        move |session_id, turn_id, event, _terminal| {
            collected_for_sink.lock().expect("collected lock").push((
                session_id.to_string(),
                turn_id.to_string(),
                event,
            ));
        },
    ));

    let own = |records: &[(String, String, TurnEvent)], session: &str| -> Vec<TurnEvent> {
        records
            .iter()
            .filter(|(sid, _, _)| sid == session)
            .map(|(_, _, event)| event.clone())
            .collect()
    };

    // ---- streaming 变体：初始 call + 2 个 followup（各带工具）----
    let final_text = "第三行是 productName。";
    let server = MockHttpServer::start(vec![
        sse_decision_tool_call("workspace_list_files", json!({"path": "."})),
        sse_response(&[
            json!({"choices": [{"delta": {"content": "找到了！让我读取文件内容："}}]}),
            json!({"choices": [{"delta": {"tool_calls": [
                {"index": 0, "id": "call_read_file", "type": "function",
                 "function": {"name": "workspace_read_file", "arguments": "{\"path\":\"tauri.conf.json\"}"}}
            ]}}]}),
        ]),
        sse_response(&[
            json!({"choices": [{"delta": {"content": final_text}}]}),
            json!({"choices": [], "usage": {"prompt_tokens": 9, "completion_tokens": 3, "total_tokens": 12}}),
        ]),
    ]);
    let mut runtime = build_runtime_for_test(test_provider_selection(server.base_url.clone()));
    let sink = RecordingTurnEventSink::new();
    runtime.start_turn_stream(
        &sink,
        "turn-step-hops".to_string(),
        TurnInput {
            message: "读取 tauri.conf.json 第三行".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("step-hop-stream".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            harness_mode: None,
        },
    );
    server.finish();

    let records = collected.lock().expect("collected lock").clone();
    let stream_events = own(&records, "step-hop-stream");
    let stream_types: Vec<&str> = stream_events.iter().map(TurnEvent::type_name).collect();

    // StepStart 序列：step 0（started）+ step 1/2（followup calling_model trace）。
    let step_starts: Vec<u32> = stream_events
        .iter()
        .filter_map(|event| match event {
            TurnEvent::StepStart { step, .. } => Some(*step),
            _ => None,
        })
        .collect();
    assert_eq!(step_starts, vec![0, 1, 2], "step/start per provider call");

    // StepEnd 与 ProviderUsage 相邻成对（usage[i] 紧跟 step/end[i]）。
    for window in stream_types.windows(2) {
        if window[0] == "provider/usage" {
            assert_eq!(window[1], "step/end", "step/end adjacent to usage");
        }
    }
    assert_eq!(
        stream_types.iter().filter(|t| **t == "step/end").count(),
        3,
        "one step/end per settled provider call"
    );

    // chunk step 归属：hop1/hop2 的文本分别落各自事件。
    let chunk_steps: Vec<u32> = stream_events
        .iter()
        .filter_map(|event| match event {
            TurnEvent::AssistantChunk { step, text, .. } if !text.is_empty() => Some(*step),
            _ => None,
        })
        .collect();
    assert_eq!(
        chunk_steps,
        vec![0, 1, 2],
        "non-empty chunks carry their hop step"
    );

    // timeline 重建：call_model 条目数 = hop 数。
    let mut state = TraceProjectionState::init();
    for (index, event) in stream_events.iter().enumerate() {
        TraceProjectionState::apply(&mut state, index as u64 + 1, event);
    }
    let rebuilt = state
        .trace_for_turn("turn-step-hops")
        .expect("rebuilt trace");
    let call_models: Vec<&crate::agent::session::TraceTimelineEntry> = rebuilt
        .trace_timeline
        .iter()
        .filter(|entry| entry.kind == "call_model")
        .collect();
    assert_eq!(call_models.len(), 3, "call_model entries equal hop count");

    // chunk 文本归属正确 hop：hop2 条目含 followup 文本、hop3 含最终文本。
    let hop_texts: Vec<Option<&String>> = call_models
        .iter()
        .map(|entry| entry.text.as_ref())
        .collect();
    assert!(
        !hop_texts[0]
            .is_some_and(|text| text.contains("找到了")),
        "hop1 entry must not contain followup-1 text"
    );
    assert!(
        hop_texts[1]
            .is_some_and(|text| text.contains("找到了！让我读取文件内容：")),
        "followup-1 chunks aggregate into their own call_model entry"
    );
    assert!(
        hop_texts[2]
            .is_some_and(|text| text.contains(final_text)),
        "final chunks aggregate into their own call_model entry"
    );

    // ---- sync 变体：无 step≥1 的 StepStart，usage 兜底创建 call_model ----
    // wave-36 PA-139：归属校验——`同步多跳问题` 是本用例独有的用户消息（首个 decision
    // 请求的 volatile 输入、followup 的 history 均携带；其它用例不会出现该文案），杂散
    // 连接（其它用例迟到重试命中本端口）会被 503 拒绝而不消费队列。
    let sync_server = MockHttpServer::start_with_predicate(
        vec![
        json_response(json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "先调用工具。",
                    "reasoning_content": "需要先列出文件。",
                    "tool_calls": [{
                        "id": "call_sync_list",
                        "type": "function",
                        "function": {"name": "workspace_list_files", "arguments": "{\"path\":\".\"}"}
                    }]
                }
            }]
        })),
        json_completion("同步多跳完成。"),
    ],
        std::sync::Arc::new(|body: &str| body.contains("同步多跳问题")),
    );
    let sync_runtime =
        build_runtime_for_test(test_provider_selection(sync_server.base_url.clone()));
    let sync_result = sync_runtime.run_turn(TurnInput {
        message: "同步多跳问题".to_string(),
        display_message: None,
        provider_id: None,
        model_id: None,
        reasoning_effort: None,
        workspace_mode: None,
        tool_authorization_mode: None,
        session_id: Some("step-hop-sync".to_string()),
        node_id: None,
        history: Vec::new(),
        images: Vec::new(),
        workspace_id: None,
            harness_mode: None,
    });
    assert_eq!(sync_result.phase, "ready");
    sync_server.finish();

    let records = collected.lock().expect("collected lock").clone();
    drop(_sink_guard);

    let sync_events = own(&records, "step-hop-sync");
    let mut sync_state = TraceProjectionState::init();
    for (index, event) in sync_events.iter().enumerate() {
        TraceProjectionState::apply(&mut sync_state, index as u64 + 1, event);
    }
    let sync_rebuilt = sync_state
        .trace_for_turn("sync:step-hop-sync")
        .or_else(|| sync_state.trace_for_turn(&first_turn_id(&sync_events)))
        .expect("sync rebuilt trace");
    let sync_call_models = sync_rebuilt
        .trace_timeline
        .iter()
        .filter(|entry| entry.kind == "call_model")
        .count();
    assert_eq!(
        sync_call_models, 2,
        "sync multi-hop rebuilds via usage fallback (2 provider calls)"
    );
}

/// PA-095 #4：`TurnStreamEvent.step` wire 兼容——旧 payload（无 step 字段）
/// 反序列化得 None（缺省归 step 0）；新 payload 携带 step 序列化往返。
#[test]
fn turn_stream_event_step_serde_roundtrip() {
    let legacy_json = r#"{"turnId":"turn-legacy","kind":"delta"}"#;
    let legacy: TurnStreamEvent = serde_json::from_str(legacy_json).expect("legacy payload");
    assert_eq!(legacy.turn_id, "turn-legacy");
    assert_eq!(legacy.step, None, "missing step deserializes to None");

    let payload = TurnStreamEvent {
        event_id: None,
        session_id: None,
        turn_id: "turn-new".to_string(),
        trace_id: None,
        cost_usd: None,
        kind: "delta".to_string(),
        event_type: None,
        event_version: None,
        sequence: None,
        emitted_at_ms: None,
        phase: None,
        text: Some("hi".to_string()),
        reasoning_content: None,
        error: None,
        provider_requested_name: None,
        provider_name: None,
        provider_protocol: None,
        provider_model: None,
        provider_source: None,
        provider_mode: None,
        fallback_reason: None,
        build_context_observation: None,
        input_tokens: None,
        cache_hit_input_tokens: None,
        reasoning_tokens: None,
        output_tokens: None,
        total_tokens: None,
        first_token_latency_ms: None,
        turn_duration_ms: None,
        trace_steps: None,
        trace_timeline: None,
        tool_activities: None,
        provider_call_records: None,
        hook_trace_records: None,
        session_summary: None,
        step: Some(2),
        stop_reason: None,
        metrics: None,
        error_class: None,
        attention_tier: None,
        decision_summary: None,
        display_text: None,
    };
    let json = serde_json::to_string(&payload).expect("serialize");
    assert!(json.contains(r#""step":2"#), "step serializes: {json}");
    let roundtrip: TurnStreamEvent = serde_json::from_str(&json).expect("roundtrip");
    assert_eq!(roundtrip.step, Some(2));
}

#[test]
fn run_turn_measures_first_token_latency_from_turn_start_across_tool_hops() {
    let final_text = "同步工具调用后返回最终答案。";
    let server = MockHttpServer::start(vec![
        json_response(decision_tool_call(
            "workspace_list_files",
            json!({"path": ".", "limit": 40}),
        )),
        json_response(json!({
            "choices": [
                {
                    "message": {
                        "role": "assistant",
                        "content": final_text
                    }
                }
            ],
            "usage": {
                "prompt_tokens": 40,
                "completion_tokens": 20,
                "total_tokens": 60
            }
        })),
    ]);
    let runtime = build_runtime_for_test_with_tool_executor(
        test_provider_selection(server.base_url.clone()),
        Box::new(SlowToolExecutor { delay_ms: 40 }),
    );

    let result = runtime.run_turn(TurnInput {
        message: "先调用工具再同步回答".to_string(),
        display_message: None,
        provider_id: None,
        model_id: None,
        reasoning_effort: None,
        workspace_mode: None,
        tool_authorization_mode: None,
        session_id: Some("sync-tool-hop-latency".to_string()),
        node_id: None,
        history: Vec::new(),
        images: Vec::new(),
        workspace_id: None,
            harness_mode: None,
    });

    assert_eq!(result.assistant_message, final_text);
    assert_eq!(result.first_token_latency_ms, None);
    assert!(result
        .provider_call_records
        .iter()
        .all(|record| record.latency_kind == ProviderLatencyKind::BufferedResponse));

    let _ = server.finish();
}

#[test]
fn run_turn_completes_multi_hop_tool_followups_in_single_turn() {
    let final_text = "tauri.conf.json 的第 3 行是 `\"productName\": \"Pony Agent\",`。";
    let server = MockHttpServer::start(vec![
        json_response(decision_tool_call(
            "workspace_list_files",
            json!({"path": ".", "limit": 40}),
        )),
        json_response(decision_tool_call(
            "workspace_read_file",
            json!({"path": "tauri.conf.json"}),
        )),
        json_response(json!({
            "choices": [
                {
                    "message": {
                        "role": "assistant",
                        "content": final_text,
                        "reasoning_content": "已完成文件读取。"
                    }
                }
            ]
        })),
    ]);
    let runtime = build_runtime_for_test(test_provider_selection(server.base_url.clone()));

    let result = runtime.run_turn(TurnInput {
        message: "tauri.conf.json 第三行是什么？".to_string(),
        display_message: None,
        provider_id: None,
        model_id: None,
        reasoning_effort: None,
        workspace_mode: None,
        tool_authorization_mode: None,
        session_id: Some("sync-multi-hop".to_string()),
        node_id: None,
        history: Vec::new(),
        images: Vec::new(),
        workspace_id: None,
            harness_mode: None,
    });
    let request_bodies = server.finish();

    assert_eq!(result.phase, "ready");
    assert_eq!(result.assistant_message, final_text);
    assert_eq!(result.tool_activities.len(), 2);
    assert_eq!(request_bodies.len(), 3);
    assert!(request_bodies[1].contains("\"tool_choice\":\"auto\""));
    assert!(request_bodies[2].contains("\"tool_choice\":\"auto\""));

    let snapshot = runtime.load_session_snapshot(Some("sync-multi-hop"));
    assert_eq!(snapshot.provider_native_transcript.len(), 7);
    assert!(snapshot.provider_native_transcript[1]
        .get("content")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|c| c.starts_with("<system-reminder>")));
    assert_eq!(
        snapshot.provider_native_transcript[2]
            .get("tool_calls")
            .and_then(serde_json::Value::as_array)
            .map(|calls| calls.len()),
        Some(1)
    );
    assert_eq!(
        snapshot.provider_native_transcript[4]
            .get("tool_calls")
            .and_then(serde_json::Value::as_array)
            .map(|calls| calls.len()),
        Some(1)
    );
}

#[test]
fn run_turn_accumulates_token_usage_across_tool_followups() {
    let final_text = "已累计整轮 token usage。";
    let server = MockHttpServer::start(vec![
        json_response(json!({
            "choices": [
                {
                    "message": {
                        "role": "assistant",
                        "content": "先调用 workspace_list_files。",
                        "reasoning_content": "需要先执行 workspace_list_files。",
                        "tool_calls": [
                            {
                                "id": "call_workspace_list_files",
                                "type": "function",
                                "function": {
                                    "name": "workspace_list_files",
                                    "arguments": json!({"path": ".", "limit": 40}).to_string()
                                }
                            }
                        ]
                    }
                }
            ],
            "usage": {
                "prompt_tokens": 100,
                "prompt_cache_hit_tokens": 30,
                "prompt_cache_miss_tokens": 70,
                "completion_tokens": 20,
                "total_tokens": 120,
                "completion_tokens_details": {
                    "reasoning_tokens": 7
                }
            }
        })),
        json_response(json!({
            "choices": [
                {
                    "message": {
                        "role": "assistant",
                        "content": "继续调用 workspace_read_file。",
                        "reasoning_content": "目录已找到，继续读取文件。",
                        "tool_calls": [
                            {
                                "id": "call_workspace_read_file",
                                "type": "function",
                                "function": {
                                    "name": "workspace_read_file",
                                    "arguments": json!({"path": "tauri.conf.json"}).to_string()
                                }
                            }
                        ]
                    }
                }
            ],
            "usage": {
                "prompt_tokens": 80,
                "prompt_cache_hit_tokens": 25,
                "prompt_cache_miss_tokens": 55,
                "completion_tokens": 10,
                "total_tokens": 90,
                "completion_tokens_details": {
                    "reasoning_tokens": 3
                }
            }
        })),
        json_response(json!({
            "choices": [
                {
                    "message": {
                        "role": "assistant",
                        "content": final_text,
                        "reasoning_content": "已经整理完最终结果。"
                    }
                }
            ],
            "usage": {
                "prompt_tokens": 60,
                "prompt_cache_hit_tokens": 15,
                "prompt_cache_miss_tokens": 45,
                "completion_tokens": 40,
                "total_tokens": 100,
                "completion_tokens_details": {
                    "reasoning_tokens": 2
                }
            }
        })),
    ]);
    let runtime = build_runtime_for_test(test_provider_selection(server.base_url.clone()));

    let result = runtime.run_turn(TurnInput {
        message: "继续读取 tauri.conf.json 第三行".to_string(),
        display_message: None,
        provider_id: None,
        model_id: None,
        reasoning_effort: None,
        workspace_mode: None,
        tool_authorization_mode: None,
        session_id: Some("sync-usage-accumulated".to_string()),
        node_id: None,
        history: Vec::new(),
        images: Vec::new(),
        workspace_id: None,
            harness_mode: None,
    });

    assert_eq!(result.phase, "ready");
    assert_eq!(result.assistant_message, final_text);
    assert_eq!(result.input_tokens, Some(240));
    assert_eq!(result.cache_hit_input_tokens, Some(70));
    assert_eq!(result.reasoning_tokens, Some(12));
    assert_eq!(result.output_tokens, Some(70));
    assert_eq!(result.total_tokens, Some(310));
    let snapshot = runtime.load_session_snapshot(Some("sync-usage-accumulated"));
    let trace = snapshot
        .turn_trace_history
        .last()
        .expect("sync accumulated trace");
    assert_eq!(trace.provider_call_records.len(), 3);
    assert_eq!(
        trace.provider_call_records[0].request_kind,
        ProviderRequestKind::InitialRequest
    );
    assert_eq!(
        trace.provider_call_records[1].request_kind,
        ProviderRequestKind::ToolFollowup
    );
    assert_eq!(
        trace.provider_call_records[2].cache_miss_input_tokens,
        Some(45)
    );

    let _ = server.finish();
}

#[test]
fn tool_hop_limit_uses_default_when_env_is_missing() {
    assert_eq!(
        parse_max_tool_hops_per_turn(None),
        DEFAULT_MAX_TOOL_HOPS_PER_TURN
    );
}

#[test]
fn tool_hop_limit_accepts_reasonable_env_override() {
    assert_eq!(parse_max_tool_hops_per_turn(Some("24")), 24);
    assert_eq!(parse_max_tool_hops_per_turn(Some("1000")), 1000);
}

#[test]
fn tool_hop_limit_rejects_invalid_env_values() {
    assert_eq!(
        parse_max_tool_hops_per_turn(Some("0")),
        DEFAULT_MAX_TOOL_HOPS_PER_TURN
    );
    assert_eq!(
        parse_max_tool_hops_per_turn(Some("5000")),
        DEFAULT_MAX_TOOL_HOPS_PER_TURN
    );
    assert_eq!(
        parse_max_tool_hops_per_turn(Some("not-a-number")),
        DEFAULT_MAX_TOOL_HOPS_PER_TURN
    );
}

#[test]
fn tool_followup_limit_uses_default_when_env_is_missing() {
    assert_eq!(
        parse_max_tool_followups_per_turn(None),
        DEFAULT_MAX_TOOL_FOLLOWUPS_PER_TURN
    );
}

#[test]
fn tool_followup_limit_accepts_reasonable_env_override() {
    assert_eq!(parse_max_tool_followups_per_turn(Some("3")), 3);
    assert_eq!(parse_max_tool_followups_per_turn(Some("12")), 12);
}

#[test]
fn tool_followup_limit_rejects_invalid_env_values() {
    assert_eq!(
        parse_max_tool_followups_per_turn(Some("0")),
        DEFAULT_MAX_TOOL_FOLLOWUPS_PER_TURN
    );
    // wave-13：上限已升至 MAX_ALLOWED_TOOL_FOLLOWUPS_PER_TURN=2048（ada9cd2），
    // "64" 现为合法覆盖值；仅超上限与非法输入回退默认值。
    assert_eq!(parse_max_tool_followups_per_turn(Some("64")), 64);
    assert_eq!(
        parse_max_tool_followups_per_turn(Some("5000")),
        DEFAULT_MAX_TOOL_FOLLOWUPS_PER_TURN
    );
    assert_eq!(
        parse_max_tool_followups_per_turn(Some("not-a-number")),
        DEFAULT_MAX_TOOL_FOLLOWUPS_PER_TURN
    );
}

#[test]
fn run_turn_stops_followup_after_consecutive_identical_tool_failures() {
    // 固定失败的 executor：同一工具永远返回同一错误码。
    struct AlwaysFailingExecutor;
    impl crate::agent::tools::ToolExecutor for AlwaysFailingExecutor {
        fn execute(&self, call: &ToolCall) -> crate::agent::tools::ToolResult {
            crate::agent::tools::ToolResult {
                tool_name: call.name.clone(),
                status: "error".to_string(),
                output: json!({
                    "ok": false,
                    "tool": call.name,
                    "error": {
                        "code": "invalid_path",
                        "message": "目标路径不存在，请检查后重试。"
                    }
                })
                .to_string(),
                duration_ms: 1,
                images: Vec::new(),
            }
        }
    }

    // wave-13：连续失败指纹 = (tool, 参数归一化, error_code)（43706da「指纹化」），
    // 三次调用必须**同参**才会被计为「连续相同失败」并触发止损；此前用不同路径导致
    // 指纹逐次变化、计数恒为 1，止损永不触发（phase 停留在 ready）。
    //
    // 计数闸契约（契约矩阵 C1/C2，2026-11-07 修订）：同签名重复闸已从 `BTreeSet` 判重升级为
    // `SameSignatureTracker` 计数判重，默认**允许 2 次执行**、第 N+1 次（= 第 3 次）才熔断。
    // 因此 3 个同参决策 = 前 2 次真实执行（工具永远失败）+ 第 3 次命中闸转「恢复式收尾」，
    // 故 mock 队列需要 4 个响应：3 个决策响应 + 1 个恢复式收尾拿到的最终作答。
    let server = MockHttpServer::start(vec![
        json_response(decision_tool_call(
            "workspace_read_file",
            json!({ "path": "missing-a.txt", "description": "读取文件" }),
        )),
        json_response(decision_tool_call(
            "workspace_read_file",
            json!({ "path": "missing-a.txt", "description": "读取文件" }),
        )),
        json_response(decision_tool_call(
            "workspace_read_file",
            json!({ "path": "missing-a.txt", "description": "读取文件" }),
        )),
        json_completion("两次读取都失败，停止重试并给出结论。"),
    ]);
    let runtime = build_runtime_for_test_with_tool_executor(
        test_provider_selection(server.base_url.clone()),
        Box::new(AlwaysFailingExecutor),
    );

    let result = runtime.run_turn(TurnInput {
        message: "读取 missing 文件".to_string(),
        display_message: None,
        provider_id: None,
        model_id: None,
        reasoning_effort: None,
        workspace_mode: None,
        tool_authorization_mode: None,
        session_id: Some("consecutive-failure-stop-loss".to_string()),
        node_id: None,
        history: Vec::new(),
        images: Vec::new(),
        workspace_id: None,
            harness_mode: None,
    });

    assert_eq!(result.phase, "ready");
    // 契约修订（2026-11-07，计数闸）：旧口径「重复工具调用恢复在第二次即拦、共 3 次请求」已失真。
    // 现行口径 = `SameSignatureTracker::is_exhausted`（count >= limit，默认 limit=2）：
    // 同参第 1、2 次真实执行（本用例工具永远失败，故执行后仍 `phase == ready`，
    // 未被「连续失败止损」命中——同指纹失败仅 2 次 < 阈值 3），第 3 次同参调用命中闸后走
    // 恢复式收尾；请求数 = 3 个决策响应 + 1 个恢复响应 = 4，且不得出现第 5 次。
    let requests = server.finish();
    assert_eq!(
        requests.len(),
        4,
        "计数闸口径：前 2 次同参执行 + 第 3 次命中闸的恢复式收尾 = 4 次请求（5 次即 follow-up 失控）"
    );
}

#[test]
fn stream_reasoning_batcher_batches_until_threshold() {
    let mut batcher = StreamReasoningBatcher::default();
    let first = "abc".repeat(10);
    assert_eq!(batcher.push(first.clone()), Some(first));
    assert!(batcher.push("x".repeat(10)).is_none());
    let chunk = batcher
        .push("d".repeat(STREAM_REASONING_BATCH_CHARS))
        .unwrap();
    assert!(chunk.chars().count() >= STREAM_REASONING_BATCH_CHARS);
    assert!(batcher.flush().is_none());
}

#[test]
fn stream_reasoning_batcher_emits_first_non_empty_chunk_immediately_then_batches() {
    // 契约 1 & 3：首帧非空立即释放，后续小块维持批量合批直到阈值，flush 吐出余量并清空。
    let mut batcher = StreamReasoningBatcher::default();
    assert_eq!(
        batcher.push("思考一下".to_string()),
        Some("思考一下".to_string())
    );
    let small = "a".repeat(STREAM_REASONING_BATCH_CHARS - 1);
    assert!(batcher.push(small.clone()).is_none());
    let batched = batcher.push("b".to_string()).unwrap();
    assert_eq!(batched.chars().count(), STREAM_REASONING_BATCH_CHARS);
    assert_eq!(batched, format!("{small}b"));
    assert!(batcher.push("余量".to_string()).is_none());
    assert_eq!(batcher.flush(), Some("余量".to_string()));
    assert!(batcher.flush().is_none());

    // 契约 2：首次空串或纯空白返回 None 且不消耗首帧机会，随后首个非空可见块仍立即返回 Some(...)。
    let mut empty_first = StreamReasoningBatcher::default();
    assert!(empty_first.push(String::new()).is_none());
    assert!(empty_first.push("\n  ".to_string()).is_none());
    assert_eq!(
        empty_first.push("开始思考".to_string()),
        Some("\n  开始思考".to_string())
    );
    assert!(empty_first.push("后续".to_string()).is_none());
    assert_eq!(empty_first.flush(), Some("后续".to_string()));
    assert!(empty_first.flush().is_none());
}

#[test]
fn start_turn_stream_completes_after_multi_hop_followup_stream() {
    let _rt_guard = crate::agent::runtime_helper::TestRuntimeGuard::new();
    let final_text = "tauri.conf.json 的第 3 行是 `\"productName\": \"Pony Agent\",`。";
    let server = MockHttpServer::start(vec![
        sse_response(&[json!({
            "choices": [
                {
                    "delta": {
                        "reasoning_content": "需要先执行 workspace_list_files。",
                        "tool_calls": [
                            {
                                "index": 0,
                                "id": "call_workspace_list_files",
                                "type": "function",
                                "function": {
                                    "name": "workspace_list_files",
                                    "arguments": "{\"path\":\".\",\"limit\":40}"
                                }
                            }
                        ]
                    }
                }
            ]
        })]),
        sse_response(&[
            json!({
                "choices": [
                    {
                        "delta": {
                            "reasoning_content": "已经找到 tauri.conf.json。"
                        }
                    }
                ]
            }),
            json!({
                "choices": [
                    {
                        "delta": {
                            "content": "找到了！让我读取 tauri.conf.json 的内容："
                        }
                    }
                ]
            }),
            json!({
                "choices": [
                    {
                        "delta": {
                            "tool_calls": [
                                {
                                    "index": 0,
                                    "id": "call_read_file",
                                    "type": "function",
                                    "function": {
                                        "name": "workspace_read_file",
                                        "arguments": "{\"path\":\"tauri"
                                    }
                                }
                            ]
                        }
                    }
                ]
            }),
            json!({
                "choices": [
                    {
                        "delta": {
                            "tool_calls": [
                                {
                                    "index": 0,
                                    "function": {
                                        "arguments": ".conf.json\"}"
                                    }
                                }
                            ]
                        }
                    }
                ]
            }),
        ]),
        sse_response(&[
            json!({
                "choices": [
                    {
                        "delta": {
                            "reasoning_content": "已读取目标文件。"
                        }
                    }
                ]
            }),
            json!({
                "choices": [
                    {
                        "delta": {
                            "content": final_text
                        }
                    }
                ]
            }),
        ]),
    ]);
    let mut runtime = AgentRuntime::with_dependencies(
        SessionStore::memory_only(),
        Box::new(StaticResolver {
            selection: test_provider_selection(server.base_url.clone()),
        }),
        Box::new(StubToolExecutor),
        Box::new(SlowPassthroughPlanner { delay_ms: 40 }),
        Box::new(DefaultTurnContextBuilder),
        Box::new(DefaultTurnTelemetryBuilder),
    );
    runtime
        .register_hook_descriptor(observe_hook_descriptor(
            "observe.model",
            10,
            TurnHookPoint::ModelCallStart,
        ))
        .expect("register model hook");
    runtime
        .register_hook_descriptor(observe_hook_descriptor(
            "observe.tool-start",
            20,
            TurnHookPoint::ToolCallStart,
        ))
        .expect("register tool-start hook");
    runtime
        .register_hook_descriptor(observe_hook_descriptor(
            "observe.tool-end",
            30,
            TurnHookPoint::ToolCallEnd,
        ))
        .expect("register tool-end hook");
    let sink = RecordingTurnEventSink::new();

    runtime.start_turn_stream(
        &sink,
        "turn-multi-hop".to_string(),
        TurnInput {
            message: "继续读取 tauri.conf.json 第三行".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("stream-multi-hop".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            harness_mode: None,
        },
    );
    let request_bodies = server.finish();
    let events = sink.events.borrow();
    let completed = events
        .iter()
        .find_map(|(name, payload)| {
            if name == "turn:completed" {
                Some(payload.clone())
            } else {
                None
            }
        })
        .expect("completed event");
    let tool_completed = events
        .iter()
        .find_map(|(name, payload)| {
            (name == "turn:tool"
                && payload.event_type.as_deref() == Some("turn.tool_call_completed"))
            .then_some(payload.clone())
        })
        .expect("tool completed event");
    let checkpoint_phase_changed = events
        .iter()
        .find_map(|(name, payload)| {
            (name == "turn:phase_changed"
                && payload.event_type.as_deref() == Some("turn.phase_changed")
                && payload.phase.as_deref() == Some("checkpointing"))
            .then_some(payload.clone())
        })
        .expect("checkpoint phase changed event");
    let checkpoint_persisted = events
        .iter()
        .find_map(|(name, payload)| {
            (name == "turn:checkpoint_persisted"
                && payload.event_type.as_deref() == Some("turn.checkpoint_persisted"))
            .then_some(payload.clone())
        })
        .expect("checkpoint persisted event");
    let tool_started = events
        .iter()
        .find_map(|(name, payload)| {
            (name == "turn:tool" && payload.event_type.as_deref() == Some("turn.tool_call_started"))
                .then_some(payload.clone())
        })
        .expect("tool started event");
    let model_started_events: Vec<TurnStreamEvent> = events
        .iter()
        .filter_map(|(name, payload)| {
            (name == "turn:trace"
                && payload.event_type.as_deref() == Some("turn.model_call_started"))
            .then_some(payload.clone())
        })
        .collect();

    assert_eq!(completed.text.as_deref(), Some(final_text));
    assert!(model_started_events.len() >= 2);
    assert!(model_started_events.iter().all(|payload| {
        payload
            .hook_trace_records
            .as_ref()
            .map(|records| {
                records.iter().any(|record| {
                    record.hook_name == "observe.model"
                        && record.hook_point == TurnHookPoint::ModelCallStart
                })
            })
            .unwrap_or(false)
    }));
    assert_hook_boundary_alignment(
        &tool_started,
        TurnHookPoint::ToolCallStart,
        "turn.tool_call_started",
        "executing_tool",
    );
    assert_eq!(
        tool_started
            .hook_trace_records
            .as_ref()
            .map(|records| records.len()),
        Some(1)
    );
    assert_eq!(
        tool_started
            .hook_trace_records
            .as_ref()
            .and_then(|records| records.first())
            .map(|record| record.hook_name.as_str()),
        Some("observe.tool-start")
    );
    assert_hook_boundary_alignment(
        &checkpoint_phase_changed,
        TurnHookPoint::CheckpointPersistStart,
        "turn.phase_changed",
        "checkpointing",
    );
    assert_hook_boundary_alignment(
        &checkpoint_persisted,
        TurnHookPoint::CheckpointPersistEnd,
        "turn.checkpoint_persisted",
        "checkpointing",
    );
    assert_hook_boundary_alignment(
        &completed,
        TurnHookPoint::TurnFinalizeEnd,
        "turn.completed",
        "completed",
    );
    assert_hook_boundary_alignment(
        &tool_completed,
        TurnHookPoint::ToolCallEnd,
        "turn.tool_call_completed",
        "tool_result_integrating",
    );
    assert_eq!(
        tool_completed
            .hook_trace_records
            .as_ref()
            .map(|records| records.len()),
        Some(1)
    );
    assert_eq!(
        tool_completed
            .hook_trace_records
            .as_ref()
            .and_then(|records| records.first())
            .map(|record| record.hook_name.as_str()),
        Some("observe.tool-end")
    );
    assert!(
        checkpoint_phase_changed.sequence.unwrap_or_default()
            < checkpoint_persisted.sequence.unwrap_or_default()
    );
    assert!(
        checkpoint_persisted.sequence.unwrap_or_default() < completed.sequence.unwrap_or_default()
    );
    assert_eq!(
        completed
            .trace_timeline
            .as_ref()
            .and_then(|timeline| timeline.last())
            .map(|entry| entry.kind.as_str()),
        Some("checkpoint_persist")
    );
    assert_eq!(
        completed
            .tool_activities
            .as_ref()
            .map(|activities| activities.len()),
        Some(2)
    );
    assert!(events.iter().any(|(name, payload)| {
        name == "turn:tool"
            && payload
                .tool_activities
                .as_ref()
                .map(|activities| activities.iter().any(|activity| activity.name == "Read"))
                .unwrap_or(false)
    }));
    assert_eq!(request_bodies.len(), 3);
    assert!(request_bodies[1].contains("\"tool_choice\":\"auto\""));
    assert!(request_bodies[2].contains("\"tool_choice\":\"auto\""));
}

#[test]
fn start_turn_stream_fails_with_canonical_finalize_boundary_when_tool_hop_limit_is_hit() {
    // wave-35/C1:`ToolHopLimitOverrideGuard` 写的是**进程级** registry(limits.rs),
    // 必须在持有 `MOCK_SERVER_GATE` 期间才生效:旧代码在 `MockHttpServer::start`(抢 gate)
    // **之前** `set(1)`,于是正在持 gate 跑 turn 的并发 gated 用例读到 hop=1 → turn 提前
    // 中止 → 其请求数 < mock 队列 → mock 线程永不等齐 → `finish()` 无限 join → gate 永不
    // 释放 → 整批 mock 用例 futex 等待(整库挂死)。
    let server = MockHttpServer::start(vec![
        sse_decision_tool_call("workspace_list_files", json!({"path": ".", "limit": 40})),
        sse_response(&[
            json!({
                "choices": [
                    {
                        "delta": {
                            "reasoning_content": "已经找到目标文件。"
                        }
                    }
                ]
            }),
            json!({
                "choices": [
                    {
                        "delta": {
                            "tool_calls": [
                                {
                                    "index": 0,
                                    "id": "call_read_file",
                                    "type": "function",
                                    "function": {
                                        "name": "workspace_read_file",
                                        "arguments": "{\"path\":\"tauri.conf.json\"}"
                                    }
                                }
                            ]
                        }
                    }
                ]
            }),
        ]),
    ]);
    // 此处已持有 gate(start 内部 acquire);override 只在此区间内可被观测。
    let _limit_guard = ToolHopLimitOverrideGuard::set(1);
    let mut runtime = build_runtime_for_test(test_provider_selection(server.base_url.clone()));
    let sink = RecordingTurnEventSink::new();

    runtime.start_turn_stream(
        &sink,
        "turn-tool-hop-limit".to_string(),
        TurnInput {
            message: "请连续调用两个工具".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("stream-tool-hop-limit".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            harness_mode: None,
        },
    );

    // `finish()` 按值消费 server ⇒ 返回时 gate 已释放。必须先显式撤销进程级 override,
    // 否则「gate 已放出、override 仍在」的窗口里,下一个 gated 用例会读到 hop=1 并死锁。
    drop(_limit_guard);
    let request_bodies = server.finish();
    let events = sink.events.borrow();
    let failed = events
        .iter()
        .find_map(|(name, payload)| (name == "turn:failed").then_some(payload.clone()))
        .expect("failed event");
    let tool_completed = events
        .iter()
        .find_map(|(name, payload)| {
            (name == "turn:tool"
                && payload.event_type.as_deref() == Some("turn.tool_call_completed"))
            .then_some(payload.clone())
        })
        .expect("tool completed event before hop-limit failure");
    let expected_error = build_tool_hop_limit_error(1);

    assert_hook_boundary_alignment(
        &failed,
        TurnHookPoint::TurnFinalizeEnd,
        "turn.failed",
        "failed",
    );
    assert_hook_boundary_alignment(
        &tool_completed,
        TurnHookPoint::ToolCallEnd,
        "turn.tool_call_completed",
        "tool_result_integrating",
    );
    assert_eq!(failed.error.as_deref(), Some(expected_error.as_str()));
    assert_eq!(
        failed
            .tool_activities
            .as_ref()
            .map(|activities| activities.len()),
        Some(1)
    );
    assert_eq!(request_bodies.len(), 2);

    let snapshot = runtime.load_session_snapshot(Some("stream-tool-hop-limit"));
    let persisted_trace = snapshot
        .turn_trace_history
        .last()
        .expect("failed trace should be persisted");
    assert_eq!(persisted_trace.phase, "failed");
    assert_eq!(
        persisted_trace.error.as_deref(),
        Some(expected_error.as_str())
    );
    assert_eq!(persisted_trace.tool_activities.len(), 1);
}

#[test]
fn start_turn_stream_cancels_with_canonical_finalize_boundary_when_stop_is_requested_during_tool_execution(
) {
    let server = MockHttpServer::start(vec![sse_decision_tool_call(
        "workspace_list_files",
        json!({"path": ".", "limit": 40}),
    )]);
    let control = Arc::new(ExecutionControlRegistry::new());
    let turn_id = "turn-cancel-during-tool".to_string();
    control.register_turn(&turn_id, Some("stream-cancel-during-tool"), None);

    let runtime = build_runtime_for_test_with_tool_executor(
        test_provider_selection(server.base_url.clone()),
        Box::new(RequestStopToolExecutor {
            control: Arc::clone(&control),
            turn_id: turn_id.clone(),
            delay_ms: 30,
        }),
    );
    let sink = RecordingTurnEventSink::new();

    runtime.start_turn_stream_with_control(
        &sink,
        &control,
        turn_id.clone(),
        TurnInput {
            message: "先调用工具，然后我会中止".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("stream-cancel-during-tool".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            harness_mode: None,
        },
    );

    let request_bodies = server.finish();
    let events = sink.events.borrow();
    let cancelled = events
        .iter()
        .find_map(|(name, payload)| (name == "turn:cancelled").then_some(payload.clone()))
        .expect("cancelled event");
    let tool_started = events
        .iter()
        .find_map(|(name, payload)| {
            (name == "turn:tool" && payload.event_type.as_deref() == Some("turn.tool_call_started"))
                .then_some(payload.clone())
        })
        .expect("tool started event");

    assert_hook_boundary_alignment(
        &tool_started,
        TurnHookPoint::ToolCallStart,
        "turn.tool_call_started",
        "executing_tool",
    );
    assert_hook_boundary_alignment(
        &cancelled,
        TurnHookPoint::TurnFinalizeEnd,
        "turn.cancelled",
        "cancelled",
    );
    assert_eq!(cancelled.error.as_deref(), Some("stopped_by_user"));
    assert_eq!(
        cancelled
            .tool_activities
            .as_ref()
            .map(|activities| activities.len()),
        Some(1)
    );
    assert!(!events.iter().any(|(name, payload)| {
        name == "turn:tool" && payload.event_type.as_deref() == Some("turn.tool_call_completed")
    }));
    assert_eq!(request_bodies.len(), 1);

    let snapshot = runtime.load_session_snapshot(Some("stream-cancel-during-tool"));
    // wave-tui-session-resilience C5：工具执行中被中断的轮次不再落占位文案
    // `CANCELLED_TURN_MESSAGE`，而是持久化「中断轮次检查点」投影
    // （纯函数 `session::interrupted_turn_checkpoint_text`，见 `session/store.rs:62-77`；
    // `bin/tui.rs` 依赖该 `[中断轮次检查点]` 标记做逐字回放）。因此这里断言投影结构：
    // 以标记开头 + 含已执行工具步骤段 + 含本用例唯一那条工具活动。
    let cancelled_history_text = snapshot
        .history
        .last()
        .map(|message| message.content.as_str())
        .expect("cancelled turn must persist a final history message");
    assert!(
        cancelled_history_text.starts_with("[中断轮次检查点]"),
        "中断轮次必须以检查点标记开头，实际：{cancelled_history_text:?}"
    );
    assert!(
        cancelled_history_text.contains("已执行的工具步骤："),
        "中断轮次检查点必须列出已执行工具步骤，实际：{cancelled_history_text:?}"
    );
    assert!(
        cancelled_history_text.contains("List Tool call finished with status: ok."),
        "检查点必须记录被中断前已完成的工具活动，实际：{cancelled_history_text:?}"
    );
    // 取消路径不再硬编码空正文：被中断轮**已产出**的 assistant 正文必须随检查点落盘，
    // 否则下一轮会话历史里只剩占位文案，被中断那轮的真实产出（结论所在）直接丢失。
    assert!(
        cancelled_history_text.contains("先调用 workspace_list_files。"),
        "检查点必须保留被中断轮已产出的 assistant 正文，实际：{cancelled_history_text:?}"
    );
    let persisted_trace = snapshot
        .turn_trace_history
        .last()
        .expect("cancelled trace should be persisted");
    assert_eq!(persisted_trace.phase, "cancelled");
    assert_eq!(persisted_trace.error.as_deref(), Some("stopped_by_user"));
    assert_eq!(persisted_trace.tool_activities.len(), 1);
}

#[test]
fn start_turn_stream_preserves_tool_error_activity_when_tool_execution_errors() {
    let server = MockHttpServer::start(vec![sse_decision_tool_call(
        "workspace_list_files",
        json!({"path": ".", "limit": 40}),
    ),
        // B254 C4：流式失败不再合成兜底正文 ⇒ mock 必须给出真实 followup 流式响应。
        sse_response(&[json!({
            "choices": [{ "delta": { "content": "工具执行失败，已记录。" }, "finish_reason": "stop" }]
        })]),
    ]);
    let mut runtime = build_runtime_for_test_with_tool_executor(
        test_provider_selection(server.base_url.clone()),
        Box::new(ErrorToolExecutor),
    );
    let sink = RecordingTurnEventSink::new();

    runtime.start_turn_stream(
        &sink,
        "turn-tool-error".to_string(),
        TurnInput {
            message: "调用工具但让它失败".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("stream-tool-error".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            harness_mode: None,
        },
    );

    let request_bodies = server.finish();
    let events = sink.events.borrow();
    let tool_started = events
        .iter()
        .find_map(|(name, payload)| {
            (name == "turn:tool" && payload.event_type.as_deref() == Some("turn.tool_call_started"))
                .then_some(payload.clone())
        })
        .expect("tool started event");
    let tool_completed = events
        .iter()
        .find_map(|(name, payload)| {
            (name == "turn:tool"
                && payload.event_type.as_deref() == Some("turn.tool_call_completed"))
            .then_some(payload.clone())
        })
        .expect("tool completed event");
    let completed = events
        .iter()
        .find_map(|(name, payload)| (name == "turn:completed").then_some(payload.clone()))
        .expect("completed event");
    assert_hook_boundary_alignment(
        &tool_started,
        TurnHookPoint::ToolCallStart,
        "turn.tool_call_started",
        "executing_tool",
    );
    assert_hook_boundary_alignment(
        &tool_completed,
        TurnHookPoint::ToolCallEnd,
        "turn.tool_call_completed",
        "tool_result_integrating",
    );
    assert_eq!(
        completed
            .tool_activities
            .as_ref()
            .map(|activities| activities.len()),
        Some(1)
    );
    assert!(events.iter().any(|(name, _)| name == "turn:completed"));
    assert!(!events.iter().any(|(name, _)| name == "turn:failed"));
    // B254：followup 不再走「同步回退 + 本地兜底」保底，mock 必须真实应答两跳
    // （决策流 + 工具结果回灌后的 followup 流），故真实请求数 = 2。
    assert_eq!(request_bodies.len(), 2);

    let snapshot = runtime.load_session_snapshot(Some("stream-tool-error"));
    let persisted_trace = snapshot
        .turn_trace_history
        .last()
        .expect("completed trace should be persisted");
    assert_eq!(persisted_trace.phase, "completed");
    assert_eq!(persisted_trace.error.as_deref(), None);
    assert_eq!(persisted_trace.tool_activities.len(), 1);
    let completed_text = completed.text.as_deref().unwrap_or_default();
    // B254 C4：流式 followup 不再合成「本地兜底摘要」；本轮由真实 followup 流收尾。
    // 用户正文必须是模型输出且单行（工具错误的内部细节只进 trace / tool 事件）。
    assert_eq!(completed_text, "工具执行失败，已记录。");
    assert!(!completed_text.contains("tool workspace_list_files failed in test"));
    assert!(!completed_text.contains('\n'));
}

#[test]
fn start_turn_stream_emits_first_token_latency_on_reasoning_delta() {
    let server = MockHttpServer::start(vec![sse_response(&[
        json!({
            "choices": [
                {
                    "delta": {
                        "reasoning_content": "先想一下。"
                    }
                }
            ]
        }),
        json!({
            "choices": [
                {
                    "delta": {
                        "content": "最终答案。"
                    }
                }
            ]
        }),
        json!({
            "choices": [],
            "usage": {
                "prompt_tokens": 20,
                "completion_tokens": 6,
                "total_tokens": 26
            }
        }),
    ])]);
    let mut runtime = build_runtime_for_test(test_provider_selection(server.base_url.clone()));
    let sink = RecordingTurnEventSink::new();

    runtime.start_turn_stream(
        &sink,
        "turn-reasoning-latency".to_string(),
        TurnInput {
            message: "请直接回答。".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("stream-reasoning-latency".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            harness_mode: None,
        },
    );

    let requests = server.finish();
    let events = sink.events.borrow();
    let first_delta = events
        .iter()
        .find_map(|(name, payload)| {
            if name == "turn:delta" {
                Some(payload.clone())
            } else {
                None
            }
        })
        .expect("first delta event");
    let completed = events
        .iter()
        .find_map(|(name, payload)| {
            if name == "turn:completed" {
                Some(payload.clone())
            } else {
                None
            }
        })
        .expect("completed event");
    let checkpoint_phase_changed = events
        .iter()
        .find_map(|(name, payload)| {
            (name == "turn:phase_changed"
                && payload.event_type.as_deref() == Some("turn.phase_changed")
                && payload.phase.as_deref() == Some("checkpointing"))
            .then_some(payload.clone())
        })
        .expect("checkpoint phase changed event");
    let checkpoint_persisted = events
        .iter()
        .find_map(|(name, payload)| {
            (name == "turn:checkpoint_persisted"
                && payload.event_type.as_deref() == Some("turn.checkpoint_persisted"))
            .then_some(payload.clone())
        })
        .expect("checkpoint persisted event");

    assert_eq!(first_delta.reasoning_content.as_deref(), Some("先想一下。"));
    assert_eq!(first_delta.text, None);
    assert!(first_delta.first_token_latency_ms.is_some());
    assert_eq!(
        completed.first_token_latency_ms,
        first_delta.first_token_latency_ms
    );
    assert_hook_boundary_alignment(
        &checkpoint_phase_changed,
        TurnHookPoint::CheckpointPersistStart,
        "turn.phase_changed",
        "checkpointing",
    );
    assert_hook_boundary_alignment(
        &checkpoint_persisted,
        TurnHookPoint::CheckpointPersistEnd,
        "turn.checkpoint_persisted",
        "checkpointing",
    );
    assert!(
        checkpoint_persisted.sequence.unwrap_or_default() < completed.sequence.unwrap_or_default()
    );
    assert_eq!(
        completed
            .trace_timeline
            .as_ref()
            .and_then(|timeline| timeline.last())
            .map(|entry| entry.kind.as_str()),
        Some("checkpoint_persist")
    );
    let decision_request: Value =
        serde_json::from_str(&requests[0]).expect("decision request should be json");
    assert_eq!(
        decision_request.get("stream").and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        completed.provider_source.as_deref(),
        Some("provider_decision_stream")
    );
    let provider_call = completed
        .provider_call_records
        .as_ref()
        .and_then(|records| records.first())
        .expect("initial provider call record");
    assert_eq!(
        provider_call.latency_kind,
        ProviderLatencyKind::ProviderStream
    );
    assert!(provider_call.first_token_latency_ms.is_some());
    assert!(provider_call.turn_duration_ms.is_some());
    assert!(
        provider_call.first_token_latency_ms.unwrap() <= provider_call.turn_duration_ms.unwrap()
    );
    assert!(
        completed.first_token_latency_ms.unwrap() > provider_call.first_token_latency_ms.unwrap()
    );
}
