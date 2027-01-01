use super::super::*;
use super::*;

#[test]
fn session_runtime_view_reads_runtime_generated_hook_traces_and_metrics() {
    let _cp_lock = control_plane_test_lock();
    let control_plane = HostControlPlane::with_runtime(AgentRuntimeBuilder::new().session_store(SessionStore::memory_only()).build());
    {
        let mut runtime = control_plane
            .runtime
            .write()
            .expect("runtime lock poisoned");
        runtime.record_turn_trace_for_test(
            Some("session-hook-view"),
            crate::agent::session::TurnTraceRecord {
                // PA-171 C4：失败轮归类（本处非失败轮用例 ⇒ 键缺席）。
                error_class: None,
                turn_id: "turn-hook-view".to_string(),
                session_id: Some("session-hook-view".to_string()),
                event_id: Some("turn-hook-view:1".to_string()),
                trace_id: None,
                cost_usd: None,
                event_type: Some("turn.completed".to_string()),
                event_version: Some("turn-event-v1".to_string()),
                sequence: Some(1),
                emitted_at_ms: Some(1000),
                title: "runtime hook trace view".to_string(),
                phase: "completed".to_string(),
                trace_steps: vec![crate::agent::telemetry::TurnTraceStep {
                    id: "step-return".to_string(),
                    label: "Return result".to_string(),
                    state: "completed".to_string(),
                }],
                trace_timeline: Vec::new(),
                tool_activities: Vec::new(),
                provider_call_records: Vec::new(),
                hook_trace_records: vec![crate::agent::hooks::HookTraceRecord {
                    hook_name: "audit.observe".to_string(),
                    hook_class: crate::agent::hooks::HookClass::Observe,
                    hook_point: crate::agent::hooks::TurnHookPoint::ModelCallStart,
                    hook_order: 1,
                    result_kind: crate::agent::hooks::HookResultKind::Observe,
                    structured_result: crate::agent::hooks::HookStructuredResult::Observe {
                        summary: "runtime observed model boundary".to_string(),
                    },
                    blocked: false,
                    elapsed_ms: 2,
                    input_summary: Some("runtime".to_string()),
                    persistence_evidence_ref: None,
                    summary: "runtime hook summary".to_string(),
                }],
                provider_requested_name: Some("test-openai".to_string()),
                provider_name: Some("test-openai".to_string()),
                provider_protocol: Some("openai".to_string()),
                provider_model: Some("gpt-5.4".to_string()),
                provider_source: Some("provider_decision".to_string()),
                provider_mode: Some("live".to_string()),
                build_context_observation: None,
                build_context_observation_ref: None,
                session_summary: Some("runtime hook trace".to_string()),
                fallback_reason: None,
                error: None,
                input_tokens: Some(10),
                cache_hit_input_tokens: Some(4),
                reasoning_tokens: Some(2),
                output_tokens: Some(12),
                total_tokens: Some(22),
                first_token_latency_ms: Some(100),
                turn_duration_ms: Some(500),
                input_text: None,
                output_text: None,
                updated_at: 0,
                usage_origin: None,
                context_input_tokens: None,
                degraded: None,
                tool_failures: None, provider_fallback: None,
            },
        );
    }

    let view = control_plane.load_session_runtime_view(SessionRuntimeViewQuery {
        session_id: Some("session-hook-view".to_string()),
        ..SessionRuntimeViewQuery::default()
    });

    assert_eq!(view.session.conversation_id, "session-hook-view");
    assert_eq!(view.session.turn_trace_history.len(), 1);
    assert_eq!(
        view.session.turn_trace_history[0].hook_trace_records.len(),
        1
    );
    assert_eq!(
        view.session.turn_trace_history[0].hook_trace_records[0].hook_name,
        "audit.observe"
    );

    let drilldown =
        control_plane.load_model_monitor_session_drilldown(ModelMonitorSessionDrilldownQuery {
            session_id: "session-hook-view".to_string(),
        });
    assert_eq!(drilldown.metrics.hook_call_count, 1);
}

#[test]
fn model_monitor_session_drilldown_preserves_failed_and_cancelled_terminal_evidence() {
    let _cp_lock = control_plane_test_lock();
    let control_plane = HostControlPlane::with_runtime(AgentRuntimeBuilder::new().session_store(SessionStore::memory_only()).build());
    {
        let mut runtime = control_plane
            .runtime
            .write()
            .expect("runtime lock poisoned");
        runtime.record_turn_trace_for_test(
            Some("session-terminal-evidence"),
            crate::agent::session::TurnTraceRecord {
                // PA-171 C4：失败轮归类（本处非失败轮用例 ⇒ 键缺席）。
                error_class: None,
                turn_id: "turn-failed-evidence".to_string(),
                session_id: Some("session-terminal-evidence".to_string()),
                event_id: Some("turn-failed-evidence:4".to_string()),
                trace_id: None,
                cost_usd: None,
                event_type: Some("turn.failed".to_string()),
                event_version: Some("turn-event-v1".to_string()),
                sequence: Some(4),
                emitted_at_ms: Some(4004),
                title: "failed evidence".to_string(),
                phase: "failed".to_string(),
                trace_steps: vec![crate::agent::telemetry::TurnTraceStep {
                    id: "step-return".to_string(),
                    label: "Return result".to_string(),
                    state: "error".to_string(),
                }],
                trace_timeline: Vec::new(),
                tool_activities: vec![crate::agent::telemetry::TurnToolActivity {
                    id: "tool-failed-1".to_string(),
                    name: "workspace_list_files".to_string(),
                    canonical_tool_name: Some("List".to_string()),
                    display_name_zh: Some("列表".to_string()),
                    status: "completed".to_string(),
                    description: "tool completed before failure".to_string(),
                    arguments_text: Some("{\"path\":\".\"}".to_string()),
                    result_text: Some("ok".to_string()),
                    duration_seconds: Some(0.2),
                    parent_activity_id: None,
                    artifacts: None,
                    error: None,
                    capability_invocation: None,
                }],
                provider_call_records: vec![crate::agent::telemetry::ProviderCallCacheRecord {
                    upstream_status: None, // B139：非 2xx 才写值；此处无真实状态码 ⇒ 留空
                    request_kind: crate::agent::telemetry::ProviderRequestKind::InitialRequest,
                    provider_source: Some("provider_decision".to_string()),
                    provider_mode: Some("live".to_string()),
                    input_tokens: Some(12),
                    cache_hit_input_tokens: Some(4),
                    cache_hit_source: None,
                    cache_miss_input_tokens: Some(8),
                    reasoning_tokens: Some(2),
                    output_tokens: Some(0),
                    total_tokens: Some(14),
                    first_token_latency_ms: Some(140),
                    turn_duration_ms: Some(880),
                    latency_kind:
                        crate::agent::telemetry::ProviderLatencyKind::BufferedResponse,
                    prefix_mutation_reasons: vec![
                        crate::agent::provider::PrefixMutationReason::SessionSummaryChanged,
                    ],
                    usage_origin: None,
                    context_input_tokens: None,
                    attempts: None,
                    failed_attempt_ms: None,
                    prelude_ms: None, provider_model: None,
                }],
                hook_trace_records: vec![crate::agent::hooks::HookTraceRecord {
                    hook_name: "observe.failed-finalize".to_string(),
                    hook_class: crate::agent::hooks::HookClass::Observe,
                    hook_point: crate::agent::hooks::TurnHookPoint::TurnFinalizeEnd,
                    hook_order: 1,
                    result_kind: crate::agent::hooks::HookResultKind::Deny,
                    structured_result: crate::agent::hooks::HookStructuredResult::Deny(
                        crate::agent::hooks::HookDenyDecision {
                            reason_code: "hook_blocked_finalize".to_string(),
                            message: "hook blocked finalize".to_string(),
                        },
                    ),
                    blocked: true,
                    elapsed_ms: 5,
                    input_summary: Some("failed".to_string()),
                    persistence_evidence_ref: Some(
                        "trace://turn-failed-evidence/finalize".to_string(),
                    ),
                    summary: "failed finalize hook".to_string(),
                }],
                provider_requested_name: Some("test-openai".to_string()),
                provider_name: Some("test-openai".to_string()),
                provider_protocol: Some("openai".to_string()),
                provider_model: Some("gpt-5.4".to_string()),
                provider_source: Some("provider_decision".to_string()),
                provider_mode: Some("live".to_string()),
                build_context_observation: None,
                build_context_observation_ref: None,
                session_summary: Some("failed summary".to_string()),
                fallback_reason: None,
                error: Some("hook blocked finalize".to_string()),
                input_tokens: Some(12),
                cache_hit_input_tokens: Some(4),
                reasoning_tokens: Some(2),
                output_tokens: Some(0),
                total_tokens: Some(14),
                first_token_latency_ms: Some(140),
                turn_duration_ms: Some(880),
                input_text: None,
                output_text: None,
                updated_at: 0,
                context_input_tokens: None,
                usage_origin: None,
                degraded: None,
                tool_failures: None, provider_fallback: None,
            },
        );
        runtime.record_turn_trace_for_test(
            Some("session-terminal-evidence"),
            crate::agent::session::TurnTraceRecord {
                // PA-171 C4：失败轮归类（本处非失败轮用例 ⇒ 键缺席）。
                error_class: None,
                turn_id: "turn-cancelled-evidence".to_string(),
                session_id: Some("session-terminal-evidence".to_string()),
                event_id: Some("turn-cancelled-evidence:5".to_string()),
                trace_id: None,
                cost_usd: None,
                event_type: Some("turn.cancelled".to_string()),
                event_version: Some("turn-event-v1".to_string()),
                sequence: Some(5),
                emitted_at_ms: Some(5005),
                title: "cancelled evidence".to_string(),
                phase: "cancelled".to_string(),
                trace_steps: vec![crate::agent::telemetry::TurnTraceStep {
                    id: "step-call-tool".to_string(),
                    label: "Call tool".to_string(),
                    state: "completed".to_string(),
                }],
                trace_timeline: Vec::new(),
                tool_activities: vec![crate::agent::telemetry::TurnToolActivity {
                    id: "tool-cancelled-1".to_string(),
                    name: "workspace_list_files".to_string(),
                    canonical_tool_name: Some("List".to_string()),
                    display_name_zh: Some("列表".to_string()),
                    status: "completed".to_string(),
                    description: "tool completed before cancel".to_string(),
                    arguments_text: Some("{\"path\":\".\"}".to_string()),
                    result_text: Some("ok".to_string()),
                    duration_seconds: Some(0.3),
                    parent_activity_id: None,
                    artifacts: None,
                    error: None,
                    capability_invocation: None,
                }],
                provider_call_records: vec![crate::agent::telemetry::ProviderCallCacheRecord {
                    upstream_status: None, // B139：非 2xx 才写值；此处无真实状态码 ⇒ 留空
                    request_kind: crate::agent::telemetry::ProviderRequestKind::InitialRequest,
                    provider_source: Some("provider_stream".to_string()),
                    provider_mode: Some("live".to_string()),
                    input_tokens: Some(9),
                    cache_hit_input_tokens: Some(3),
                    cache_hit_source: None,
                    cache_miss_input_tokens: Some(6),
                    reasoning_tokens: Some(1),
                    output_tokens: Some(0),
                    total_tokens: Some(10),
                    first_token_latency_ms: Some(90),
                    turn_duration_ms: Some(510),
                    latency_kind: crate::agent::telemetry::ProviderLatencyKind::ProviderStream,
                    prefix_mutation_reasons: vec![
                        crate::agent::provider::PrefixMutationReason::HistoryBoundaryShifted,
                    ],
                    usage_origin: None,
                    context_input_tokens: None,
                    attempts: None,
                    failed_attempt_ms: None,
                    prelude_ms: None, provider_model: None,
                }],
                hook_trace_records: vec![crate::agent::hooks::HookTraceRecord {
                    hook_name: "observe.cancelled-finalize".to_string(),
                    hook_class: crate::agent::hooks::HookClass::Observe,
                    hook_point: crate::agent::hooks::TurnHookPoint::TurnFinalizeEnd,
                    hook_order: 1,
                    result_kind: crate::agent::hooks::HookResultKind::Observe,
                    structured_result: crate::agent::hooks::HookStructuredResult::Observe {
                        summary: "cancelled terminal observed".to_string(),
                    },
                    blocked: false,
                    elapsed_ms: 3,
                    input_summary: Some("cancelled".to_string()),
                    persistence_evidence_ref: Some(
                        "trace://turn-cancelled-evidence/finalize".to_string(),
                    ),
                    summary: "cancelled finalize hook".to_string(),
                }],
                provider_requested_name: Some("test-openai".to_string()),
                provider_name: Some("test-openai".to_string()),
                provider_protocol: Some("openai".to_string()),
                provider_model: Some("gpt-5.4".to_string()),
                provider_source: Some("provider_stream".to_string()),
                provider_mode: Some("live".to_string()),
                build_context_observation: None,
                build_context_observation_ref: None,
                session_summary: Some("cancelled summary".to_string()),
                fallback_reason: Some("stopped_by_user".to_string()),
                error: Some("stopped_by_user".to_string()),
                input_tokens: Some(9),
                cache_hit_input_tokens: Some(3),
                reasoning_tokens: Some(1),
                output_tokens: Some(0),
                total_tokens: Some(10),
                first_token_latency_ms: Some(90),
                turn_duration_ms: Some(510),
                input_text: None,
                output_text: None,
                updated_at: 0,
                context_input_tokens: None,
                usage_origin: None,
                degraded: None,
                tool_failures: None, provider_fallback: None,
            },
        );
    }

    let drilldown =
        control_plane.load_model_monitor_session_drilldown(ModelMonitorSessionDrilldownQuery {
            session_id: "session-terminal-evidence".to_string(),
        });

    assert_eq!(drilldown.metrics.request_count, 2);
    assert_eq!(drilldown.runtime_view.session.turn_trace_history.len(), 2);

    let failed_trace = drilldown
        .runtime_view
        .session
        .turn_trace_history
        .iter()
        .find(|trace| trace.turn_id == "turn-failed-evidence")
        .expect("failed trace should be visible");
    assert_eq!(failed_trace.event_type.as_deref(), Some("turn.failed"));
    assert_eq!(failed_trace.provider_call_records.len(), 1);
    assert_eq!(failed_trace.tool_activities.len(), 1);
    assert_eq!(failed_trace.hook_trace_records.len(), 1);
    assert!(failed_trace.hook_trace_records[0].blocked);
    assert_eq!(
        failed_trace.hook_trace_records[0]
            .persistence_evidence_ref
            .as_deref(),
        Some("trace://turn-failed-evidence/finalize")
    );

    let cancelled_trace = drilldown
        .runtime_view
        .session
        .turn_trace_history
        .iter()
        .find(|trace| trace.turn_id == "turn-cancelled-evidence")
        .expect("cancelled trace should be visible");
    assert_eq!(
        cancelled_trace.event_type.as_deref(),
        Some("turn.cancelled")
    );
    assert_eq!(cancelled_trace.provider_call_records.len(), 1);
    assert_eq!(cancelled_trace.tool_activities.len(), 1);
    assert_eq!(cancelled_trace.hook_trace_records.len(), 1);
    assert!(!cancelled_trace.hook_trace_records[0].blocked);
    assert_eq!(
        cancelled_trace.hook_trace_records[0]
            .persistence_evidence_ref
            .as_deref(),
        Some("trace://turn-cancelled-evidence/finalize")
    );
}

#[test]
fn fail_turn_for_watchdog_persists_failed_trace_idempotently() {
    // 契约 watchdog-fix backend：按 turn_id 幂等落盘 failed trace + checkpoint failed
    // + request_stop；重复触发不得重复 append 同 turn。
    let (control_plane, server, _rt_guard) = build_test_control_plane(vec![]);
    let session_id = "watchdog-session".to_string();
    let turn_id = "watchdog-turn-1".to_string();

    // 模拟 start_turn_stream 的 register_turn + 运行中 provider 元数据。
    control_plane
        .execution_control
        .register_turn(&turn_id, Some(&session_id), None);
    control_plane
        .execution_control
        .update(&turn_id, |checkpoint| {
            checkpoint.phase = "calling_model".to_string();
            checkpoint.status = "running".to_string();
            checkpoint.provider_requested_name = Some("test-openai".to_string());
            checkpoint.provider_name = Some("test-openai".to_string());
            checkpoint.provider_protocol = Some("openai".to_string());
            checkpoint.provider_model = Some("gpt-5.4".to_string());
            checkpoint.provider_source = Some("provider_decision".to_string());
            checkpoint.provider_mode = Some("live".to_string());
        });

    let command = || FailTurnForWatchdogCommand {
        turn_id: turn_id.clone(),
        session_id: Some(session_id.clone()),
        run_id: None,
        error: "submission_watchdog_timeout".to_string(),
        reason: None,
    };
    let first = control_plane.fail_turn_for_watchdog(command());
    assert!(first.accepted, "首次触发应接受（turn 仍 running）: {first:?}");
    let second = control_plane.fail_turn_for_watchdog(command());
    // 幂等重复触发：turn 已 terminal（failed），request_stop 拒绝重复接受。
    assert!(!second.accepted, "重复触发应已 terminal: {second:?}");
    assert_eq!(second.state, "already_terminal");

    // 幂等：重复触发不得重复 append 同 turn。
    let traces = control_plane.load_session_traces(&session_id);
    assert_eq!(traces.len(), 1, "重复触发不得重复 append 同 turn: {traces:?}");
    let trace = &traces[0];
    assert_eq!(trace.turn_id, turn_id);
    assert_eq!(trace.phase, "failed");
    assert_eq!(trace.error.as_deref(), Some("submission_watchdog_timeout"));
    // provider 元数据从 checkpoint 尽量提取。
    assert_eq!(trace.provider_requested_name.as_deref(), Some("test-openai"));
    assert_eq!(trace.provider_name.as_deref(), Some("test-openai"));
    assert_eq!(trace.provider_model.as_deref(), Some("gpt-5.4"));

    // checkpoint 置 failed + request_stop 生效。
    let checkpoint = control_plane
        .execution_control
        .load_checkpoint(Some(&turn_id), None)
        .expect("checkpoint exists");
    assert_eq!(checkpoint.phase, "failed");
    assert_eq!(checkpoint.status, "failed");
    assert_eq!(checkpoint.error.as_deref(), Some("submission_watchdog_timeout"));
    assert!(
        control_plane.execution_control.is_stop_requested(&turn_id),
        "watchdog 后 request_stop 应已置位"
    );
    server.finish();
}

#[test]
fn fail_turn_for_watchdog_does_not_overwrite_completed_trace() {
    // O1（RACE_DOUBLE_WRITE_TERMINAL）：turn 在 watchdog 边界已自然完成时，
    // 触发 watchdog 不得用 failed trace 覆盖 completed trace，也不得翻回 failed checkpoint。
    let (control_plane, server, _rt_guard) = build_test_control_plane(vec![]);
    let session_id = "watchdog-completed-session".to_string();
    let turn_id = "watchdog-completed-turn".to_string();

    control_plane
        .execution_control
        .register_turn(&turn_id, Some(&session_id), None);
    control_plane
        .execution_control
        .update(&turn_id, |checkpoint| {
            checkpoint.phase = "completed".to_string();
            checkpoint.status = "completed".to_string();
        });
    // 已落盘的 completed trace（模拟正常完成路径）。
    control_plane
        .sessions_rwlock
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .record_turn_trace(
            Some(&session_id),
            TurnTraceRecord {
                turn_id: turn_id.clone(),
                session_id: Some(session_id.clone()),
                title: "initial prompt".to_string(),
                phase: "completed".to_string(),
                ..Default::default()
            },
        );

    let response = control_plane.fail_turn_for_watchdog(FailTurnForWatchdogCommand {
        turn_id: turn_id.clone(),
        session_id: Some(session_id.clone()),
        run_id: None,
        error: "submission_watchdog_timeout".to_string(),
        reason: None,
    });
    assert_eq!(response.state, "already_terminal", "{response:?}");

    let traces = control_plane.load_session_traces(&session_id);
    assert_eq!(traces.len(), 1, "不得追加/覆盖 trace: {traces:?}");
    assert_eq!(traces[0].phase, "completed", "watchdog 不得覆盖 completed trace");
    assert!(traces[0].error.is_none(), "completed trace 不得被写入 error");

    let checkpoint = control_plane
        .execution_control
        .load_checkpoint(Some(&turn_id), None)
        .expect("checkpoint exists");
    assert_eq!(checkpoint.phase, "completed");
    assert_eq!(checkpoint.status, "completed");
    assert_eq!(checkpoint.error, None);
    server.finish();
}

#[test]
fn fail_turn_for_watchdog_persists_checkpoint_user_and_progress_into_history_and_transcript() {
    // 回归：Turn 12 在长工具执行触发 4m watchdog 时，必须优先取 checkpoint.user_message
    // （不得错拿 Turn 11 的旧用户消息），并把本轮原话与已执行工具进度写入 history 与
    // provider_native_transcript，防止 Turn 13「继续」上下文回滚到 Turn 11。
    let (control_plane, server, _rt_guard) = build_test_control_plane(vec![]);
    let session_id = "watchdog-turn12-rollback-session".to_string();
    let turn_id = "watchdog-turn-12".to_string();

    // Seed Turn 11 in session
    {
        let mut store = control_plane
            .sessions_rwlock
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let _ = store.append_turn_with_kind_and_trace(
            Some(&session_id),
            "排查 /oauth/authorize 400 白名单",
            "OAuth 白名单问题已排查完毕。",
            Some(vec![
                serde_json::json!({"role": "user", "content": "排查 /oauth/authorize 400 白名单"}),
                serde_json::json!({"role": "assistant", "content": "OAuth 白名单问题已排查完毕。"}),
            ]),
            Vec::new(),
            None,
            Some("turn-11"),
            None,
        );
    }

    control_plane
        .execution_control
        .register_turn(&turn_id, Some(&session_id), None);
    control_plane
        .execution_control
        .update(&turn_id, |checkpoint| {
            checkpoint.phase = "running_tool".to_string();
            checkpoint.status = "running".to_string();
            checkpoint.user_message = Some("安装并验证 Windows-MCP 本地补丁".to_string());
            checkpoint.partial_assistant_text = Some("已开始应用 Windows-MCP 补丁。".to_string());
            checkpoint.tool_activities = vec![crate::agent::telemetry::TurnToolActivity {
                id: "wd-act-1".to_string(),
                name: "Run".to_string(),
                canonical_tool_name: None,
                display_name_zh: None,
                status: "done".to_string(),
                description: "写入补丁文件".to_string(),
                arguments_text: None,
                result_text: Some("WIN_MCP_PATCH_WRITTEN".to_string()),
                duration_seconds: None,
                parent_activity_id: None,
                artifacts: None,
                error: None,
                capability_invocation: None,
            }];
        });

    let response = control_plane.fail_turn_for_watchdog(FailTurnForWatchdogCommand {
        turn_id: turn_id.clone(),
        session_id: Some(session_id.clone()),
        run_id: None,
        error: "submission_watchdog_timeout".to_string(),
        reason: Some("watchdog_4m".to_string()),
    });
    assert!(response.accepted, "{response:?}");

    let traces = control_plane.load_session_traces(&session_id);
    let trace = traces
        .iter()
        .find(|t| t.turn_id == turn_id)
        .expect("Turn 12 watchdog trace exists");
    assert_eq!(
        trace.input_text.as_deref(),
        Some("安装并验证 Windows-MCP 本地补丁"),
        "watchdog trace 不得错拿上一轮用户消息"
    );

    let snapshot = control_plane.load_session_snapshot(SessionSnapshotQuery {
        session_id: Some(session_id.clone()),
    });
    assert_eq!(
        snapshot.history.len(),
        4,
        "Turn 12 必须写入 history（Turn 11 + Turn 12）：{:?}",
        snapshot.history
    );
    assert_eq!(snapshot.history[2].content, "安装并验证 Windows-MCP 本地补丁");
    assert_eq!(
        snapshot.history[3].kind,
        Some(crate::agent::session::HistoryMessageKind::Error)
    );
    assert!(
        snapshot.history[3].content.contains("WIN_MCP_PATCH_WRITTEN"),
        "Turn 12 助手检查点应保留工具结果: {:?}",
        snapshot.history[3].content
    );
    let transcript_json = serde_json::to_string(&snapshot.provider_native_transcript)
        .expect("serialize transcript");
    assert!(
        transcript_json.contains("安装并验证 Windows-MCP 本地补丁")
            && transcript_json.contains("WIN_MCP_PATCH_WRITTEN"),
        "watchdog 落盘后的 native transcript 必须包含 Turn 12 user 边界与工具结果: {transcript_json}"
    );
    server.finish();
}

#[test]
fn fail_turn_for_watchdog_without_resolved_user_does_not_duplicate_previous_turn_user_boundary() {
    // 回归（Pony Review P1）：已有 Turn 11 历史、Turn 12 checkpoint.user_message=None
    // 且 tool_activities 非空时，watchdog 不得拿 watchdog_user_message 的回退值（Turn 11 原话）
    // 写入 Turn 12 的 history 或 native transcript，避免产生连续重复 user 边界。
    let (control_plane, server, _rt_guard) = build_test_control_plane(vec![]);
    let session_id = "watchdog-unresolved-user-session".to_string();
    let turn_id = "watchdog-turn-12-unresolved".to_string();
    let prev_turn_user = "排查 /oauth/authorize 400 白名单";

    // Seed Turn 11 in session
    {
        let mut store = control_plane
            .sessions_rwlock
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let _ = store.append_turn_with_kind_and_trace(
            Some(&session_id),
            prev_turn_user,
            "OAuth 白名单问题已排查完毕。",
            Some(vec![
                serde_json::json!({"role": "user", "content": prev_turn_user}),
                serde_json::json!({"role": "assistant", "content": "OAuth 白名单问题已排查完毕。"}),
            ]),
            Vec::new(),
            None,
            Some("turn-11"),
            None,
        );
    }

    control_plane
        .execution_control
        .register_turn(&turn_id, Some(&session_id), None);
    control_plane
        .execution_control
        .update(&turn_id, |checkpoint| {
            checkpoint.phase = "running_tool".to_string();
            checkpoint.status = "running".to_string();
            checkpoint.user_message = None;
            checkpoint.partial_assistant_text = Some("部分输出".to_string());
            checkpoint.tool_activities = vec![crate::agent::telemetry::TurnToolActivity {
                id: "wd-unresolved-act-1".to_string(),
                name: "Run".to_string(),
                canonical_tool_name: None,
                display_name_zh: None,
                status: "done".to_string(),
                description: "执行长耗时工具".to_string(),
                arguments_text: None,
                result_text: Some("TOOL_STEP_DONE".to_string()),
                duration_seconds: None,
                parent_activity_id: None,
                artifacts: None,
                error: None,
                capability_invocation: None,
            }];
        });

    let response = control_plane.fail_turn_for_watchdog(FailTurnForWatchdogCommand {
        turn_id: turn_id.clone(),
        session_id: Some(session_id.clone()),
        run_id: None,
        error: "submission_watchdog_timeout".to_string(),
        reason: Some("watchdog_4m".to_string()),
    });
    assert!(response.accepted, "{response:?}");

    // failed trace 仍应记录（trace 标题允许使用回退值）
    let traces = control_plane.load_session_traces(&session_id);
    assert!(
        traces.iter().any(|t| t.turn_id == turn_id && t.phase == "failed"),
        "unresolved watchdog 仍应落盘 failed trace: {traces:?}"
    );

    // history 与 native transcript 不得被伪造的 Turn 11 user 边界污染
    let snapshot = control_plane.load_session_snapshot(SessionSnapshotQuery {
        session_id: Some(session_id.clone()),
    });
    assert_eq!(
        snapshot.history.len(),
        2,
        "resolved_turn_user=None 时不得伪造 Turn 12 history 行：{:?}",
        snapshot.history
    );
    let user_rows: Vec<&str> = snapshot
        .history
        .iter()
        .filter(|m| m.role == "user")
        .map(|m| m.content.as_str())
        .collect();
    assert_eq!(user_rows, vec![prev_turn_user]);

    let transcript_users: Vec<&str> = snapshot
        .provider_native_transcript
        .iter()
        .filter(|item| item.get("role").and_then(|v| v.as_str()) == Some("user"))
        .filter_map(|item| item.get("content").and_then(|v| v.as_str()))
        .collect();
    assert_eq!(
        transcript_users,
        vec![prev_turn_user],
        "native transcript 不得出现重复的上一轮 user 边界: {:?}",
        snapshot.provider_native_transcript
    );
    server.finish();
}

#[test]
fn file_backed_reload_restores_persisted_capability_and_skill_source_ingress() {
    let path = temp_sessions_path();
    let sessions = SessionStore::with_backend(Box::new(
        crate::agent::session::FileSessionBackend::new(path.clone()),
    ));
    let runtime = AgentRuntime::with_dependencies(
        sessions,
        Box::new(StaticResolver {
            selection: test_provider_selection("http://localhost".to_string()),
        }),
        Box::new(ToolRouter::new()),
        Box::new(LocalTurnPlanner),
        Box::new(DefaultTurnContextBuilder),
        Box::new(DefaultTurnTelemetryBuilder),
    );
    let _cp_lock = control_plane_test_lock();
    let control_plane = HostControlPlane::with_runtime(runtime);

    control_plane
        .apply_mcp_source_snapshot(ApplyMcpSourceSnapshotCommand {
            snapshot: crate::agent::capability_bridge::McpSourceSnapshot {
                source: crate::agent::capability_bridge::CapabilitySourceView {
                    source_id: "mcp-reload".to_string(),
                    source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
                    display_name: "Reload MCP".to_string(),
                    transport_kind: "stdio".to_string(),
                    server_identity: "mcp://reload".to_string(),
                    availability:
                        crate::agent::capability_bridge::CapabilityAvailability::Available,
                    declared_capabilities: vec![
                        crate::agent::capability_bridge::CapabilityKind::Tool,
                    ],
                    permission_profile: "host-mediated".to_string(),
                    updated_at_ms: 1,
                    last_ingress_observation: None,
                },
                capabilities: vec![crate::agent::capability_bridge::CapabilityView {
                    capability_id: "mcp:tool:reload-search".to_string(),
                    source_id: "mcp-reload".to_string(),
                    source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
                    kind: crate::agent::capability_bridge::CapabilityKind::Tool,
                    label: "reload.search".to_string(),
                    description: "Reload search tool".to_string(),
                    invocation_mode:
                        crate::agent::capability_bridge::CapabilityInvocationMode::DirectToolCall,
                    input_schema_summary: "{}".to_string(),
                    safety_class: "host_tool".to_string(),
                    visibility: "default".to_string(),
                    observability_tags: vec!["reload".to_string()],
                    requires_approval: false,
                    host_mediated: true,
                    permission_scope: "workspace.read".to_string(),
                }],
            },
        })
        .expect("mcp snapshot should persist");

    control_plane
        .apply_skill_source_snapshot(ApplySkillSourceSnapshotCommand {
            snapshot: crate::agent::capability_bridge::SkillSourceSnapshot {
                source: crate::agent::capability_bridge::SkillSourceView {
                    source_id: "host-reload-skills".to_string(),
                    source_kind: crate::agent::capability_bridge::SkillSourceKind::Host,
                    display_name: "Reload Skills".to_string(),
                    availability:
                        crate::agent::capability_bridge::CapabilityAvailability::Available,
                    transport_kind: "host".to_string(),
                    server_identity: "skills://reload".to_string(),
                    updated_at_ms: 2,
                    last_ingress_observation: None,
                },
                skills: vec![crate::agent::capability_bridge::SkillDescriptor {
                    skill_id: "skill:reload-search".to_string(),
                    source_id: "host-reload-skills".to_string(),
                    source_kind: crate::agent::capability_bridge::SkillSourceKind::Host,
                    label: "reload-search".to_string(),
                    description: "Reload search skill".to_string(),
                    input_schema_summary: "{}".to_string(),
                    safety_class: "".to_string(),
                    visibility: "default".to_string(),
                    observability_tags: vec!["reload".to_string()],
                    requires_approval: false,
                    host_mediated: false,
                    permission_scope: "".to_string(),
                    composed_capability_refs: vec!["mcp:tool:reload-search".to_string()],
                    composed_capability_kinds: vec![],
                    executable_in_v1: false,
                }],
            },
        })
        .expect("skill snapshot should persist");

    let reloaded_sessions = SessionStore::with_backend(Box::new(
        crate::agent::session::FileSessionBackend::new(path.clone()),
    ));
    let reloaded_runtime = AgentRuntime::with_dependencies(
        reloaded_sessions,
        Box::new(StaticResolver {
            selection: test_provider_selection("http://localhost".to_string()),
        }),
        Box::new(ToolRouter::new()),
        Box::new(LocalTurnPlanner),
        Box::new(DefaultTurnContextBuilder),
        Box::new(DefaultTurnTelemetryBuilder),
    );
    let _cp_lock = control_plane_test_lock();
    let reloaded_control_plane = HostControlPlane::with_runtime(reloaded_runtime);

    let reloaded_source = reloaded_control_plane
        .inspect_capability_source(CapabilitySourceInspectionQuery {
            source_id: "mcp-reload".to_string(),
        })
        .expect("reloaded mcp source should be visible");
    let ingress = reloaded_source
        .last_ingress_observation
        .expect("mcp ingress should survive reload");
    assert_eq!(ingress.boundary, "control_plane.apply_mcp_source_snapshot");
    assert_eq!(
        ingress.candidate_ids,
        vec!["mcp:tool:reload-search".to_string()]
    );

    let reloaded_skill_source = reloaded_control_plane
        .inspect_skill_source(SkillSourceInspectionQuery {
            source_id: "host-reload-skills".to_string(),
        })
        .expect("reloaded skill source should be visible");
    let skill_ingress = reloaded_skill_source
        .last_ingress_observation
        .expect("skill ingress should survive reload");
    assert_eq!(
        skill_ingress.boundary,
        "control_plane.apply_skill_source_snapshot"
    );
    assert_eq!(
        skill_ingress.candidate_ids,
        vec!["skill:reload-search".to_string()]
    );

    let reloaded_capabilities = reloaded_control_plane.list_capabilities(CapabilityListQuery {
        source_id: Some("mcp-reload".to_string()),
        kind: None,
    });
    assert_eq!(reloaded_capabilities.len(), 1);
    assert_eq!(
        reloaded_capabilities[0].capability_id,
        "mcp:tool:reload-search"
    );

    let reloaded_skills = reloaded_control_plane.list_skills(SkillListQuery {
        source_id: Some("host-reload-skills".to_string()),
    });
    assert_eq!(reloaded_skills.len(), 1);
    assert_eq!(reloaded_skills[0].skill_id, "skill:reload-search");

    let _ = fs::remove_file(path);
}

#[test]
fn load_model_monitor_summary_aggregates_existing_session_traces() {
    let (control_plane, server, _rt_guard) = build_test_control_plane(vec![
        json_completion("第一轮总结"),
        json_completion("第二轮总结"),
    ]);

    {
        let runtime = control_plane
            .runtime
            .write()
            .expect("runtime lock poisoned");
        let _ = runtime.run_turn(TurnInput {
            message: "先看第一轮".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("monitor-summary".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            harness_mode: None,
        });
        let _ = runtime.run_turn(TurnInput {
            message: "再继续第二轮".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("monitor-summary".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            harness_mode: None,
        });
    }

    let summary = control_plane.load_model_monitor_summary(ModelMonitorSummaryQuery {
        session_id: Some("monitor-summary".to_string()),
    });

    assert_eq!(summary.overview.session_count, 1);
    assert_eq!(summary.overview.request_count, 2);
    assert_eq!(summary.overview.model_call_count, 2);
    assert_eq!(summary.sessions.len(), 1);
    assert_eq!(summary.sessions[0].session_id, "monitor-summary");
    assert_eq!(summary.providers.len(), 1);
    assert_eq!(summary.models.len(), 1);
    server.finish();
}

#[test]
fn load_model_monitor_summary_aggregates_capability_usage_dimensions() {
    let mut sessions = SessionStore::memory_only();
    sessions.record_turn_trace(
        Some("monitor-capability"),
        crate::agent::session::TurnTraceRecord {
            turn_id: "turn-1".to_string(),
            event_id: Some("turn-1:4".to_string()),
            event_type: Some("turn.completed".to_string()),
            event_version: Some("turn-event-v1".to_string()),
            sequence: Some(4),
            emitted_at_ms: Some(4004),
            title: "Capability summary".to_string(),
            phase: "completed".to_string(),
            tool_activities: vec![
                crate::agent::telemetry::TurnToolActivity {
                    id: "activity-1".to_string(),
                    name: "workspace_search".to_string(),
                    canonical_tool_name: Some("Search".to_string()),
                    display_name_zh: Some("搜索".to_string()),
                    status: "completed".to_string(),
                    description: "tool ok".to_string(),
                    arguments_text: None,
                    result_text: None,
                    duration_seconds: Some(0.2),
                    parent_activity_id: None,
                    artifacts: None,
                    error: None,
                    capability_invocation: Some(
                        crate::agent::telemetry::CapabilityInvocationRecord {
                            tool_name: "workspace_search".to_string(),
                            capability_id: Some("mcp:tool:workspace_search".to_string()),
                            source_id: Some("mcp-local".to_string()),
                            source_kind: Some("mcp".to_string()),
                            capability_kind: Some("tool".to_string()),
                            invocation_mode: Some("direct_tool_call".to_string()),
                            failure_kind: None,
                            requires_approval: Some(false),
                            host_mediated: Some(true),
                            permission_scope: Some("workspace.read".to_string()),
                            permission_facts: Some(crate::agent::tools::ToolPermissionFacts {
                                requires_approval: Some(false),
                                permission_scope: Some("workspace.read".to_string()),
                                host_mediated: Some(true),
                                permission_profile: Some("capability_registry".to_string()),
                                approval_mode: Some("none".to_string()),
                                decision_source: Some("capability_registry".to_string()),
                            }),
                            skill_id: Some("skill:search".to_string()),
                            skill_source_id: Some("host-skills".to_string()),
                            composed_capability_refs: Some(vec![
                                "mcp:tool:workspace_search".to_string()
                            ]),
                            composed_capability_kinds: Some(vec!["tool".to_string()]),
                            failure_layer: Some("ok".to_string()),
                        },
                    ),
                },
                crate::agent::telemetry::TurnToolActivity {
                    id: "activity-2".to_string(),
                    name: "workspace_read".to_string(),
                    canonical_tool_name: Some("Read".to_string()),
                    display_name_zh: Some("读取".to_string()),
                    status: "error".to_string(),
                    description: "resource denied".to_string(),
                    arguments_text: None,
                    result_text: None,
                    duration_seconds: Some(0.4),
                    parent_activity_id: None,
                    artifacts: None,
                    error: None,
                    capability_invocation: Some(
                        crate::agent::telemetry::CapabilityInvocationRecord {
                            tool_name: "workspace_read".to_string(),
                            capability_id: Some("mcp:resource:workspace_read".to_string()),
                            source_id: Some("mcp-local".to_string()),
                            source_kind: Some("mcp".to_string()),
                            capability_kind: Some("resource".to_string()),
                            invocation_mode: Some("read_only_fetch".to_string()),
                            failure_kind: Some("permission_denied".to_string()),
                            requires_approval: Some(true),
                            host_mediated: Some(false),
                            permission_scope: Some("workspace.read".to_string()),
                            permission_facts: Some(crate::agent::tools::ToolPermissionFacts {
                                requires_approval: Some(true),
                                permission_scope: Some("workspace.read".to_string()),
                                host_mediated: Some(false),
                                permission_profile: Some("capability_registry".to_string()),
                                approval_mode: Some("approval_required".to_string()),
                                decision_source: Some("capability_registry".to_string()),
                            }),
                            skill_id: None,
                            skill_source_id: None,
                            composed_capability_refs: None,
                            composed_capability_kinds: None,
                            failure_layer: None,
                        },
                    ),
                },
                crate::agent::telemetry::TurnToolActivity {
                    id: "activity-3".to_string(),
                    name: "local_tool".to_string(),
                    canonical_tool_name: Some("Run".to_string()),
                    display_name_zh: Some("运行".to_string()),
                    status: "completed".to_string(),
                    description: "local only".to_string(),
                    arguments_text: None,
                    result_text: None,
                    duration_seconds: Some(0.1),
                    parent_activity_id: None,
                    artifacts: None,
                    error: None,
                    capability_invocation: None,
                },
            ],
            provider_name: Some("test-openai".to_string()),
            provider_model: Some("gpt-5.4".to_string()),
            provider_protocol: Some("openai".to_string()),
            provider_source: Some("test".to_string()),
            provider_mode: Some("chat".to_string()),
            session_summary: Some("capability summary".to_string()),
            input_tokens: Some(10),
            output_tokens: Some(5),
            total_tokens: Some(15),
            hook_trace_records: vec![
                crate::agent::hooks::HookTraceRecord {
                    hook_name: "audit.observe".to_string(),
                    hook_class: crate::agent::hooks::HookClass::Observe,
                    hook_point: crate::agent::hooks::TurnHookPoint::ModelCallStart,
                    hook_order: 1,
                    result_kind: crate::agent::hooks::HookResultKind::Observe,
                    structured_result: crate::agent::hooks::HookStructuredResult::Observe {
                        summary: "hook observed lifecycle boundary without mutation"
                            .to_string(),
                    },
                    blocked: false,
                    elapsed_ms: 1,
                    input_summary: Some("monitor".to_string()),
                    persistence_evidence_ref: None,
                    summary: "observe hook summary".to_string(),
                },
                crate::agent::hooks::HookTraceRecord {
                    hook_name: "guard.input".to_string(),
                    hook_class: crate::agent::hooks::HookClass::Guard,
                    hook_point: crate::agent::hooks::TurnHookPoint::ContextBuildStart,
                    hook_order: 2,
                    result_kind: crate::agent::hooks::HookResultKind::Deny,
                    structured_result: crate::agent::hooks::HookStructuredResult::Deny(
                        crate::agent::hooks::HookDenyDecision {
                            reason_code: "unsafe_input".to_string(),
                            message: "guard denied the input".to_string(),
                        },
                    ),
                    blocked: true,
                    elapsed_ms: 3,
                    input_summary: Some("monitor-guard".to_string()),
                    persistence_evidence_ref: None,
                    summary: "guard hook blocked the turn".to_string(),
                },
            ],
            ..crate::agent::session::TurnTraceRecord::default()
        },
    );

    let runtime = AgentRuntime::with_dependencies(
        sessions,
        Box::new(StaticResolver {
            selection: test_provider_selection("http://localhost".to_string()),
        }),
        Box::new(ToolRouter::new()),
        Box::new(LocalTurnPlanner),
        Box::new(DefaultTurnContextBuilder),
        Box::new(DefaultTurnTelemetryBuilder),
    );
    let _cp_lock = control_plane_test_lock();
    let control_plane = HostControlPlane::with_runtime(runtime);

    let summary = control_plane.load_model_monitor_summary(ModelMonitorSummaryQuery {
        session_id: Some("monitor-capability".to_string()),
    });

    assert_eq!(summary.overview.hook_call_count, 2);
    assert_eq!(summary.overview.blocked_hook_count, 1);
    assert_eq!(summary.overview.avg_hook_duration_ms, Some(2));
    assert_eq!(summary.overview.total_hook_duration_ms, 4);
    assert_eq!(summary.sessions.len(), 1);
    assert_eq!(summary.sessions[0].hook_call_count, 2);
    assert_eq!(summary.sessions[0].blocked_hook_count, 1);
    assert_eq!(summary.sessions[0].avg_hook_duration_ms, Some(2));
    assert_eq!(summary.sessions[0].total_hook_duration_ms, 4);
    assert_eq!(summary.hook_classes.len(), 2);
    assert!(summary
        .hook_classes
        .iter()
        .any(|row| row.key == "observe" && row.call_count == 1 && row.blocked_call_count == 0));
    assert!(summary
        .hook_classes
        .iter()
        .any(|row| row.key == "guard" && row.call_count == 1 && row.blocked_call_count == 1));
    assert_eq!(summary.hooks.len(), 2);
    assert!(summary
        .hooks
        .iter()
        .any(|row| row.key == "audit.observe" && row.total_duration_ms == 1));
    assert!(summary
        .hooks
        .iter()
        .any(|row| row.key == "guard.input" && row.blocked_call_count == 1));

    assert_eq!(summary.capability_sources.len(), 1);
    assert_eq!(summary.capability_sources[0].key, "mcp-local");
    assert_eq!(summary.capability_sources[0].call_count, 2);
    assert_eq!(summary.capability_sources[0].failed_call_count, 1);

    assert_eq!(summary.capability_invocation_modes.len(), 2);
    assert!(summary
        .capability_invocation_modes
        .iter()
        .any(|row| row.key == "direct_tool_call" && row.call_count == 1));
    assert!(summary
        .capability_invocation_modes
        .iter()
        .any(|row| row.key == "read_only_fetch" && row.failed_call_count == 1));

    assert_eq!(summary.capability_failure_classes.len(), 2);
    assert!(summary
        .capability_failure_classes
        .iter()
        .any(|row| row.key == "ok" && row.call_count == 1));
    assert!(summary
        .capability_failure_classes
        .iter()
        .any(|row| row.key == "permission_denied" && row.failed_call_count == 1));
    assert_eq!(summary.skill_selections.len(), 1);
    assert!(summary
        .skill_selections
        .iter()
        .any(|row| row.key == "skill:search" && row.call_count == 1));
    assert_eq!(summary.skill_sources.len(), 1);
    assert!(summary
        .skill_sources
        .iter()
        .any(|row| row.key == "host-skills" && row.call_count == 1));
    assert_eq!(summary.skill_failure_layers.len(), 1);
    assert!(summary
        .skill_failure_layers
        .iter()
        .any(|row| row.key == "ok" && row.call_count == 1));
}

#[test]
fn monitor_summary_excludes_raw_traces_without_terminal_envelope_from_canonical_metrics() {
    let mut sessions = SessionStore::memory_only();
    sessions.record_turn_trace(
        Some("monitor-raw-terminal"),
        crate::agent::session::TurnTraceRecord {
            turn_id: "turn-canonical".to_string(),
            session_id: Some("monitor-raw-terminal".to_string()),
            event_id: Some("turn-canonical:5".to_string()),
            event_type: Some("turn.completed".to_string()),
            event_version: Some("turn-event-v1".to_string()),
            sequence: Some(5),
            emitted_at_ms: Some(5005),
            title: "canonical terminal".to_string(),
            phase: "completed".to_string(),
            provider_name: Some("test-openai".to_string()),
            provider_model: Some("gpt-5.4".to_string()),
            provider_protocol: Some("openai".to_string()),
            provider_source: Some("test".to_string()),
            provider_mode: Some("chat".to_string()),
            session_summary: Some("canonical".to_string()),
            input_tokens: Some(10),
            output_tokens: Some(7),
            total_tokens: Some(17),
            first_token_latency_ms: Some(120),
            turn_duration_ms: Some(800),
            ..crate::agent::session::TurnTraceRecord::default()
        },
    );
    sessions.record_turn_trace(
        Some("monitor-raw-terminal"),
        crate::agent::session::TurnTraceRecord {
            turn_id: "turn-raw".to_string(),
            session_id: Some("monitor-raw-terminal".to_string()),
            title: "raw terminal".to_string(),
            phase: "completed".to_string(),
            provider_name: Some("test-openai".to_string()),
            provider_model: Some("gpt-5.4".to_string()),
            provider_protocol: Some("openai".to_string()),
            provider_source: Some("test".to_string()),
            provider_mode: Some("chat".to_string()),
            session_summary: Some("raw".to_string()),
            input_tokens: Some(99),
            output_tokens: Some(88),
            total_tokens: Some(187),
            first_token_latency_ms: Some(999),
            turn_duration_ms: Some(1999),
            ..crate::agent::session::TurnTraceRecord::default()
        },
    );

    let runtime = AgentRuntime::with_dependencies(
        sessions,
        Box::new(StaticResolver {
            selection: test_provider_selection("http://localhost".to_string()),
        }),
        Box::new(ToolRouter::new()),
        Box::new(LocalTurnPlanner),
        Box::new(DefaultTurnContextBuilder),
        Box::new(DefaultTurnTelemetryBuilder),
    );
    let _cp_lock = control_plane_test_lock();
    let control_plane = HostControlPlane::with_runtime(runtime);

    let summary = control_plane.load_model_monitor_summary(ModelMonitorSummaryQuery {
        session_id: Some("monitor-raw-terminal".to_string()),
    });
    assert_eq!(summary.overview.request_count, 1);
    assert_eq!(summary.overview.input_tokens, 10);
    assert_eq!(summary.overview.output_tokens, 7);
    assert_eq!(summary.overview.total_tokens, 17);
    assert_eq!(summary.sessions.len(), 1);
    assert_eq!(summary.sessions[0].request_count, 1);
    assert_eq!(summary.sessions[0].total_tokens, 17);

    let drilldown =
        control_plane.load_model_monitor_session_drilldown(ModelMonitorSessionDrilldownQuery {
            session_id: "monitor-raw-terminal".to_string(),
        });
    assert_eq!(drilldown.metrics.request_count, 1);
    assert_eq!(drilldown.runtime_view.session.turn_trace_history.len(), 2);
    let raw_trace = drilldown
        .runtime_view
        .session
        .turn_trace_history
        .iter()
        .find(|trace| trace.turn_id == "turn-raw")
        .expect("raw trace should remain visible in drilldown");
    assert!(raw_trace.event_type.is_none());
}

#[test]
fn monitor_summary_aggregates_mixed_sync_and_stream_terminal_truth_from_persisted_traces() {
    let mut sessions = SessionStore::memory_only();
    sessions.record_turn_trace(
        Some("monitor-sync-session"),
        crate::agent::session::TurnTraceRecord {
            turn_id: "turn-sync".to_string(),
            session_id: Some("monitor-sync-session".to_string()),
            event_id: Some("sync:monitor-sync-session:1".to_string()),
            event_type: Some("turn.completed".to_string()),
            event_version: Some("turn-event-v1".to_string()),
            sequence: Some(1),
            emitted_at_ms: Some(1001),
            title: "sync terminal".to_string(),
            phase: "completed".to_string(),
            provider_name: Some("test-openai".to_string()),
            provider_model: Some("gpt-5.4".to_string()),
            provider_protocol: Some("openai".to_string()),
            provider_source: Some("provider_decision".to_string()),
            provider_mode: Some("live".to_string()),
            session_summary: Some("sync summary".to_string()),
            input_tokens: Some(10),
            output_tokens: Some(7),
            total_tokens: Some(17),
            first_token_latency_ms: Some(120),
            turn_duration_ms: Some(800),
            provider_call_records: vec![crate::agent::telemetry::ProviderCallCacheRecord {
                upstream_status: None, // B139：非 2xx 才写值；此处无真实状态码 ⇒ 留空
                request_kind: crate::agent::telemetry::ProviderRequestKind::InitialRequest,
                provider_source: Some("provider_decision".to_string()),
                provider_mode: Some("live".to_string()),
                input_tokens: Some(10),
                cache_hit_input_tokens: Some(3),
                cache_hit_source: None,
                cache_miss_input_tokens: Some(7),
                reasoning_tokens: Some(1),
                output_tokens: Some(7),
                total_tokens: Some(17),
                first_token_latency_ms: Some(120),
                turn_duration_ms: Some(800),
                latency_kind: crate::agent::telemetry::ProviderLatencyKind::BufferedResponse,
                prefix_mutation_reasons: Vec::new(),
                usage_origin: None,
                context_input_tokens: None,
                attempts: None,
                failed_attempt_ms: None,
                prelude_ms: None,
                provider_model: None,
            }],
            ..crate::agent::session::TurnTraceRecord::default()
        },
    );
    sessions.record_turn_trace(
        Some("monitor-stream-session"),
        crate::agent::session::TurnTraceRecord {
            turn_id: "turn-stream".to_string(),
            session_id: Some("monitor-stream-session".to_string()),
            event_id: Some("turn-stream:7".to_string()),
            event_type: Some("turn.failed".to_string()),
            event_version: Some("turn-event-v1".to_string()),
            sequence: Some(7),
            emitted_at_ms: Some(7007),
            title: "stream terminal".to_string(),
            phase: "failed".to_string(),
            provider_name: Some("test-openai".to_string()),
            provider_model: Some("gpt-5.4".to_string()),
            provider_protocol: Some("openai".to_string()),
            provider_source: Some("provider_stream".to_string()),
            provider_mode: Some("live".to_string()),
            session_summary: Some("stream summary".to_string()),
            error: Some("provider timeout".to_string()),
            input_tokens: Some(20),
            output_tokens: Some(9),
            total_tokens: Some(29),
            first_token_latency_ms: Some(220),
            turn_duration_ms: Some(1500),
            provider_call_records: vec![crate::agent::telemetry::ProviderCallCacheRecord {
                upstream_status: None, // B139：非 2xx 才写值；此处无真实状态码 ⇒ 留空
                request_kind: crate::agent::telemetry::ProviderRequestKind::InitialRequest,
                provider_source: Some("provider_stream".to_string()),
                provider_mode: Some("live".to_string()),
                input_tokens: Some(20),
                cache_hit_input_tokens: Some(5),
                cache_hit_source: None,
                cache_miss_input_tokens: Some(15),
                reasoning_tokens: Some(2),
                output_tokens: Some(9),
                total_tokens: Some(29),
                first_token_latency_ms: Some(220),
                turn_duration_ms: Some(1500),
                latency_kind: crate::agent::telemetry::ProviderLatencyKind::ProviderStream,
                prefix_mutation_reasons: Vec::new(),
                usage_origin: None,
                context_input_tokens: None,
                attempts: None,
                failed_attempt_ms: None,
                prelude_ms: None,
                provider_model: None,
            }],
            ..crate::agent::session::TurnTraceRecord::default()
        },
    );

    let runtime = AgentRuntime::with_dependencies(
        sessions,
        Box::new(StaticResolver {
            selection: test_provider_selection("http://localhost".to_string()),
        }),
        Box::new(ToolRouter::new()),
        Box::new(LocalTurnPlanner),
        Box::new(DefaultTurnContextBuilder),
        Box::new(DefaultTurnTelemetryBuilder),
    );
    let _cp_lock = control_plane_test_lock();
    let control_plane = HostControlPlane::with_runtime(runtime);

    let summary = control_plane.load_model_monitor_summary(ModelMonitorSummaryQuery::default());

    assert_eq!(summary.overview.session_count, 2);
    assert_eq!(summary.overview.request_count, 2);
    assert_eq!(summary.overview.model_call_count, 2);
    assert_eq!(summary.overview.failed_request_count, 1);
    assert_eq!(summary.overview.input_tokens, 30);
    assert_eq!(summary.overview.output_tokens, 16);
    assert_eq!(summary.overview.total_tokens, 46);
    assert_eq!(summary.overview.avg_first_token_latency_ms, Some(170));
    assert_eq!(summary.overview.avg_turn_duration_ms, Some(1150));
    assert_eq!(summary.sessions.len(), 2);
    assert!(summary
        .sessions
        .iter()
        .any(|row| row.session_id == "monitor-sync-session" && row.total_tokens == 17));
    assert!(summary
        .sessions
        .iter()
        .any(|row| row.session_id == "monitor-stream-session"
            && row.total_tokens == 29
            && row.failed_request_count == 1));
    assert_eq!(summary.providers.len(), 1);
    assert_eq!(summary.providers[0].request_count, 2);
    assert_eq!(summary.models.len(), 1);
    assert_eq!(summary.models[0].request_count, 2);
}

#[test]
fn load_model_monitor_summary_reads_capability_activity_from_runtime_generated_trace() {
    let (control_plane, server, _rt_guard) = build_test_control_plane(vec![
        json_response(json!({
            "choices": [
                {
                    "message": {
                        "role": "assistant",
                        "content": "先列出文件。",
                        "tool_calls": [
                            {
                                "id": "call_workspace_list_files",
                                "type": "function",
                                "function": {
                                    "name": "workspace_list_files",
                                    "arguments": json!({"path": ".", "limit": 20}).to_string()
                                }
                            }
                        ]
                    }
                }
            ],
            "usage": {
                "prompt_tokens": 10,
                "completion_tokens": 5,
                "total_tokens": 15
            }
        })),
        json_completion("文件已列出。"),
    ]);
    let session_id = format!("monitor-runtime-capability-{}", uuid::Uuid::new_v4());

    {
        let runtime = control_plane
            .runtime
            .write()
            .expect("runtime lock poisoned");
        let result = runtime.run_turn(TurnInput {
            message: "列出当前目录文件".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some(session_id.clone()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            harness_mode: None,
        });
        assert_eq!(result.phase, "ready");
        assert_eq!(result.tool_activities.len(), 1);

        let invocation = result.tool_activities[0]
            .capability_invocation
            .as_ref()
            .expect("runtime should annotate capability invocation");
        assert_eq!(invocation.tool_name, "workspace_list_files");
        assert_eq!(invocation.source_id.as_deref(), Some("builtin-tools"));
        assert_eq!(invocation.capability_kind.as_deref(), Some("tool"));
        assert_eq!(
            invocation.invocation_mode.as_deref(),
            Some("direct_tool_call")
        );
        assert_eq!(invocation.failure_kind, None);

        let snapshot = runtime.load_session_snapshot(Some(&session_id));
        let trace = snapshot
            .turn_trace_history
            .last()
            .expect("trace should be persisted");
        let persisted_invocation = trace.tool_activities[0]
            .capability_invocation
            .as_ref()
            .expect("persisted trace should keep capability invocation");
        assert_eq!(
            persisted_invocation.source_id.as_deref(),
            Some("builtin-tools")
        );
    }

    let summary = control_plane.load_model_monitor_summary(ModelMonitorSummaryQuery {
        session_id: Some(session_id),
    });
    assert!(summary
        .capability_sources
        .iter()
        .any(|row| row.key == "builtin-tools" && row.call_count == 1));
    assert!(summary
        .capability_invocation_modes
        .iter()
        .any(|row| row.key == "direct_tool_call" && row.call_count == 1));
    assert!(summary
        .capability_failure_classes
        .iter()
        .any(|row| row.key == "ok" && row.call_count == 1));

    server.finish();
}

#[test]
fn monitor_summary_keeps_source_ingress_out_of_canonical_trace_aggregates() {
    let mut sessions = SessionStore::memory_only();
    sessions.record_turn_trace(
        Some("monitor-source-ingress"),
        crate::agent::session::TurnTraceRecord {
            turn_id: "turn-monitor-source-ingress".to_string(),
            session_id: Some("monitor-source-ingress".to_string()),
            event_id: Some("turn-monitor-source-ingress:3".to_string()),
            event_type: Some("turn.completed".to_string()),
            event_version: Some("turn-event-v1".to_string()),
            sequence: Some(3),
            emitted_at_ms: Some(3003),
            title: "plain terminal summary".to_string(),
            phase: "completed".to_string(),
            provider_name: Some("test-openai".to_string()),
            provider_model: Some("gpt-5.4".to_string()),
            provider_protocol: Some("openai".to_string()),
            provider_source: Some("test".to_string()),
            provider_mode: Some("chat".to_string()),
            session_summary: Some("plain summary".to_string()),
            input_tokens: Some(12),
            output_tokens: Some(8),
            total_tokens: Some(20),
            first_token_latency_ms: Some(150),
            turn_duration_ms: Some(900),
            ..crate::agent::session::TurnTraceRecord::default()
        },
    );

    let runtime = AgentRuntime::with_dependencies(
        sessions,
        Box::new(StaticResolver {
            selection: test_provider_selection("http://localhost".to_string()),
        }),
        Box::new(ToolRouter::new()),
        Box::new(LocalTurnPlanner),
        Box::new(DefaultTurnContextBuilder),
        Box::new(DefaultTurnTelemetryBuilder),
    );
    let _cp_lock = control_plane_test_lock();
    let control_plane = HostControlPlane::with_runtime(runtime);

    control_plane
        .apply_mcp_source_snapshot(ApplyMcpSourceSnapshotCommand {
            snapshot: crate::agent::capability_bridge::McpSourceSnapshot {
                source: crate::agent::capability_bridge::CapabilitySourceView {
                    source_id: "mcp-monitor-source".to_string(),
                    source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
                    display_name: "Monitor Source MCP".to_string(),
                    transport_kind: "stdio".to_string(),
                    server_identity: "mcp://monitor-source".to_string(),
                    availability:
                        crate::agent::capability_bridge::CapabilityAvailability::Available,
                    declared_capabilities: vec![
                        crate::agent::capability_bridge::CapabilityKind::Tool,
                    ],
                    permission_profile: "host-mediated".to_string(),
                    updated_at_ms: 1,
                    last_ingress_observation: None,
                },
                capabilities: vec![crate::agent::capability_bridge::CapabilityView {
                    capability_id: "mcp:tool:monitor-source-search".to_string(),
                    source_id: "mcp-monitor-source".to_string(),
                    source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
                    kind: crate::agent::capability_bridge::CapabilityKind::Tool,
                    label: "monitor.source.search".to_string(),
                    description: "Search for monitor source test".to_string(),
                    invocation_mode:
                        crate::agent::capability_bridge::CapabilityInvocationMode::DirectToolCall,
                    input_schema_summary: "{}".to_string(),
                    safety_class: "host_tool".to_string(),
                    visibility: "default".to_string(),
                    observability_tags: vec!["monitor".to_string()],
                    requires_approval: false,
                    host_mediated: true,
                    permission_scope: "workspace.read".to_string(),
                }],
            },
        })
        .expect("mcp source snapshot should apply");

    control_plane
        .apply_skill_source_snapshot(ApplySkillSourceSnapshotCommand {
            snapshot: crate::agent::capability_bridge::SkillSourceSnapshot {
                source: crate::agent::capability_bridge::SkillSourceView {
                    source_id: "host-monitor-source-skills".to_string(),
                    source_kind: crate::agent::capability_bridge::SkillSourceKind::Host,
                    display_name: "Monitor Source Skills".to_string(),
                    availability:
                        crate::agent::capability_bridge::CapabilityAvailability::Available,
                    transport_kind: "host".to_string(),
                    server_identity: "skills://monitor-source".to_string(),
                    updated_at_ms: 2,
                    last_ingress_observation: None,
                },
                skills: vec![crate::agent::capability_bridge::SkillDescriptor {
                    skill_id: "skill:monitor-source-search".to_string(),
                    source_id: "host-monitor-source-skills".to_string(),
                    source_kind: crate::agent::capability_bridge::SkillSourceKind::Host,
                    label: "monitor-source-search".to_string(),
                    description: "Skill for monitor source test".to_string(),
                    input_schema_summary: "{}".to_string(),
                    safety_class: "".to_string(),
                    visibility: "default".to_string(),
                    observability_tags: vec!["monitor".to_string()],
                    requires_approval: false,
                    host_mediated: false,
                    permission_scope: "".to_string(),
                    composed_capability_refs: vec![
                        "mcp:tool:monitor-source-search".to_string(),
                    ],
                    composed_capability_kinds: vec![],
                    executable_in_v1: false,
                }],
            },
        })
        .expect("skill source snapshot should apply");

    let summary = control_plane.load_model_monitor_summary(ModelMonitorSummaryQuery {
        session_id: Some("monitor-source-ingress".to_string()),
    });
    assert_eq!(summary.overview.request_count, 1);
    assert_eq!(summary.overview.total_tokens, 20);
    assert!(summary.capability_sources.is_empty());
    assert!(summary.skill_sources.is_empty());

    let source = control_plane
        .inspect_capability_source(CapabilitySourceInspectionQuery {
            source_id: "mcp-monitor-source".to_string(),
        })
        .expect("source drilldown should still exist");
    assert!(source.last_ingress_observation.is_some());

    let skill_source = control_plane
        .inspect_skill_source(SkillSourceInspectionQuery {
            source_id: "host-monitor-source-skills".to_string(),
        })
        .expect("skill source drilldown should still exist");
    assert!(skill_source.last_ingress_observation.is_some());
}

#[test]
fn monitor_and_drilldown_read_runtime_generated_capability_hook_evidence() {
    let (control_plane, server, _rt_guard) = build_test_control_plane(vec![
        json_response(json!({
            "choices": [
                {
                    "message": {
                        "role": "assistant",
                        "content": "先列出文件。",
                        "tool_calls": [
                            {
                                "id": "call_workspace_list_files",
                                "type": "function",
                                "function": {
                                    "name": "workspace_list_files",
                                    "arguments": json!({"path": ".", "limit": 20}).to_string()
                                }
                            }
                        ]
                    }
                }
            ],
            "usage": {
                "prompt_tokens": 10,
                "completion_tokens": 5,
                "total_tokens": 15
            }
        })),
        json_completion("文件已列出。"),
    ]);
    let session_id = format!("monitor-capability-hook-{}", uuid::Uuid::new_v4());

    let result = control_plane.run_turn(RunTurnCommand {
        input: TurnInput {
            message: "列出当前目录文件".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some(session_id.clone()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            harness_mode: None,
        },
    });
    assert!(result
        .hook_trace_records
        .iter()
        .any(|record| record.hook_name == "capability.resolve.observe"));

    let runtime_view = control_plane.load_session_runtime_view(SessionRuntimeViewQuery {
        session_id: Some(session_id.clone()),
        ..SessionRuntimeViewQuery::default()
    });
    let trace = runtime_view
        .session
        .turn_trace_history
        .last()
        .expect("capability hook trace should persist");
    assert!(trace
        .hook_trace_records
        .iter()
        .any(|record| record.hook_name == "capability.resolve.observe"));

    let drilldown =
        control_plane.load_model_monitor_session_drilldown(ModelMonitorSessionDrilldownQuery {
            session_id: session_id.clone(),
        });
    assert!(drilldown.metrics.hook_call_count >= 1);
    assert!(drilldown
        .runtime_view
        .session
        .turn_trace_history
        .last()
        .expect("drilldown trace should exist")
        .hook_trace_records
        .iter()
        .any(|record| record.hook_name == "capability.resolve.observe"));

    let summary = control_plane.load_model_monitor_summary(ModelMonitorSummaryQuery {
        session_id: Some(session_id),
    });
    assert!(summary
        .hooks
        .iter()
        .any(|row| row.key == "capability.resolve.observe" && row.call_count >= 1));

    server.finish();
}

#[test]
fn monitor_and_drilldown_read_runtime_generated_planner_hook_evidence() {
    let (control_plane, server, _rt_guard) =
        build_test_control_plane(vec![json_completion("目录已分析。")]);
    let session_id = format!("monitor-planner-hook-{}", uuid::Uuid::new_v4());

    let result = control_plane.run_turn(RunTurnCommand {
        input: TurnInput {
            message: "列出当前目录文件".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some(session_id.clone()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            harness_mode: None,
        },
    });
    assert!(result
        .hook_trace_records
        .iter()
        .any(|record| record.hook_name == "planner.preflight.observe"));
    assert!(result
        .hook_trace_records
        .iter()
        .any(|record| record.hook_name == "planner.tool_selection.observe"));

    let runtime_view = control_plane.load_session_runtime_view(SessionRuntimeViewQuery {
        session_id: Some(session_id.clone()),
        ..SessionRuntimeViewQuery::default()
    });
    let trace = runtime_view
        .session
        .turn_trace_history
        .last()
        .expect("planner hook trace should persist");
    assert!(trace
        .hook_trace_records
        .iter()
        .any(|record| record.hook_name == "planner.preflight.observe"));
    assert!(trace
        .hook_trace_records
        .iter()
        .any(|record| record.hook_name == "planner.tool_selection.observe"));

    let drilldown =
        control_plane.load_model_monitor_session_drilldown(ModelMonitorSessionDrilldownQuery {
            session_id,
        });
    assert!(drilldown.metrics.hook_call_count >= 2);
    let drilldown_trace = drilldown
        .runtime_view
        .session
        .turn_trace_history
        .last()
        .expect("planner drilldown trace should exist");
    assert!(drilldown_trace
        .hook_trace_records
        .iter()
        .any(|record| record.hook_name == "planner.preflight.observe"));
    assert!(drilldown_trace
        .hook_trace_records
        .iter()
        .any(|record| record.hook_name == "planner.tool_selection.observe"));

    server.finish();
}

#[test]
fn monitor_and_drilldown_read_runtime_generated_skill_hook_evidence() {
    let (control_plane, server, _rt_guard) = build_test_control_plane(vec![
        json_response(json!({
            "choices": [
                {
                    "message": {
                        "role": "assistant",
                        "content": "先执行 skill。",
                        "tool_calls": [
                            {
                                "id": "call_skill_echo",
                                "type": "function",
                                "function": {
                                    "name": "echo_skill",
                                    "arguments": json!({"text": "original"}).to_string()
                                }
                            }
                        ]
                    }
                }
            ],
            "usage": {
                "prompt_tokens": 10,
                "completion_tokens": 5,
                "total_tokens": 15
            }
        })),
        json_completion("skill 已执行。"),
    ]);
    let session_id = format!("monitor-skill-hook-{}", uuid::Uuid::new_v4());
    control_plane
        .apply_skill_source_snapshot(ApplySkillSourceSnapshotCommand {
            snapshot: crate::agent::capability_bridge::SkillSourceSnapshot {
                source: crate::agent::capability_bridge::SkillSourceView {
                    source_id: "builtin-skills".to_string(),
                    source_kind: crate::agent::capability_bridge::SkillSourceKind::Host,
                    display_name: "Builtin Skills".to_string(),
                    availability:
                        crate::agent::capability_bridge::CapabilityAvailability::Available,
                    transport_kind: "host".to_string(),
                    server_identity: "skills://builtin".to_string(),
                    updated_at_ms: 1,
                    last_ingress_observation: None,
                },
                skills: vec![crate::agent::capability_bridge::SkillDescriptor {
                    skill_id: "skill:echo".to_string(),
                    source_id: "builtin-skills".to_string(),
                    source_kind: crate::agent::capability_bridge::SkillSourceKind::Host,
                    label: "echo_skill".to_string(),
                    description: "Echo message".to_string(),
                    input_schema_summary: "{}".to_string(),
                    safety_class: "".to_string(),
                    visibility: "default".to_string(),
                    observability_tags: vec![],
                    requires_approval: false,
                    host_mediated: false,
                    permission_scope: "".to_string(),
                    composed_capability_refs: vec!["builtin:echo_input".to_string()],
                    composed_capability_kinds: vec![
                        crate::agent::capability_bridge::CapabilityKind::Tool,
                    ],
                    executable_in_v1: true,
                }],
            },
        })
        .expect("skill snapshot should apply");

    let result = control_plane.run_turn(RunTurnCommand {
        input: TurnInput {
            message: "运行 echo skill".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some(session_id.clone()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            harness_mode: None,
        },
    });
    assert!(result
        .hook_trace_records
        .iter()
        .any(|record| record.hook_name == "skill.tool_actions.observe"));

    let runtime_view = control_plane.load_session_runtime_view(SessionRuntimeViewQuery {
        session_id: Some(session_id.clone()),
        ..SessionRuntimeViewQuery::default()
    });
    let trace = runtime_view
        .session
        .turn_trace_history
        .last()
        .expect("skill hook trace should persist");
    assert!(trace
        .hook_trace_records
        .iter()
        .any(|record| record.hook_name == "skill.tool_actions.observe"));

    let drilldown =
        control_plane.load_model_monitor_session_drilldown(ModelMonitorSessionDrilldownQuery {
            session_id,
        });
    assert!(drilldown.metrics.hook_call_count >= 1);
    assert!(drilldown
        .runtime_view
        .session
        .turn_trace_history
        .last()
        .expect("drilldown trace should exist")
        .hook_trace_records
        .iter()
        .any(|record| record.hook_name == "skill.tool_actions.observe"));

    server.finish();
}

#[test]
fn apply_mcp_source_snapshot_updates_read_plane_and_runtime_registry() {
    let _cp_lock = control_plane_test_lock();
    let control_plane = HostControlPlane::with_runtime(AgentRuntimeBuilder::new().session_store(SessionStore::memory_only()).build());

    let snapshot = crate::agent::capability_bridge::McpSourceSnapshot {
        source: crate::agent::capability_bridge::CapabilitySourceView {
            source_id: "mcp-local".to_string(),
            source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
            display_name: "Local MCP".to_string(),
            transport_kind: "stdio".to_string(),
            server_identity: "mcp://local".to_string(),
            availability: crate::agent::capability_bridge::CapabilityAvailability::Available,
            declared_capabilities: vec![crate::agent::capability_bridge::CapabilityKind::Tool],
            permission_profile: "host-mediated".to_string(),
            updated_at_ms: 1,
            last_ingress_observation: None,
        },
        capabilities: vec![crate::agent::capability_bridge::CapabilityView {
            capability_id: "mcp:tool:workspace-search".to_string(),
            source_id: "mcp-local".to_string(),
            source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
            kind: crate::agent::capability_bridge::CapabilityKind::Tool,
            label: "workspace.search".to_string(),
            description: "Search workspace files".to_string(),
            invocation_mode:
                crate::agent::capability_bridge::CapabilityInvocationMode::DirectToolCall,
            input_schema_summary: "{\"query\":\"string\"}".to_string(),
            safety_class: "host_tool".to_string(),
            visibility: "default".to_string(),
            observability_tags: vec!["mcp".to_string(), "tool".to_string()],
            requires_approval: false,
            host_mediated: true,
            permission_scope: "workspace.read".to_string(),
        }],
    };

    control_plane
        .apply_mcp_source_snapshot(ApplyMcpSourceSnapshotCommand {
            snapshot: snapshot.clone(),
        })
        .expect("snapshot should apply");

    let source = control_plane
        .inspect_capability_source(CapabilitySourceInspectionQuery {
            source_id: "mcp-local".to_string(),
        })
        .expect("source should be visible");
    assert_eq!(source.transport_kind, "stdio");
    let ingress = source
        .last_ingress_observation
        .expect("mcp source ingress observation should be recorded");
    assert_eq!(ingress.boundary, "control_plane.apply_mcp_source_snapshot");
    assert_eq!(
        ingress.candidate_ids,
        vec!["mcp:tool:workspace-search".to_string()]
    );
    assert!(ingress.summary.contains("mcp-local"));

    let capabilities = control_plane.list_capabilities(CapabilityListQuery {
        source_id: Some("mcp-local".to_string()),
        kind: None,
    });
    assert_eq!(capabilities.len(), 1);
    assert_eq!(capabilities[0].capability_id, "mcp:tool:workspace-search");

    let runtime = control_plane
        .runtime
        .write()
        .expect("runtime lock poisoned");
    let runtime_source = runtime
        .inspect_capability_source("mcp-local")
        .expect("runtime source registry should be synchronized");
    let runtime_ingress = runtime_source
        .last_ingress_observation
        .expect("runtime mcp source ingress observation should be synchronized");
    assert_eq!(
        runtime_ingress.boundary,
        "control_plane.apply_mcp_source_snapshot"
    );
    assert_eq!(
        runtime_ingress.candidate_ids,
        vec!["mcp:tool:workspace-search".to_string()]
    );
    let runtime_capability = runtime
        .inspect_capability("mcp:tool:workspace-search")
        .expect("runtime registry should be synchronized");
    assert_eq!(runtime_capability.source_id, "mcp-local");
}

#[test]
fn apply_mcp_source_snapshot_replaces_stale_capabilities_for_same_source() {
    let _cp_lock = control_plane_test_lock();
    let control_plane = HostControlPlane::with_runtime(AgentRuntimeBuilder::new().session_store(SessionStore::memory_only()).build());

    let old_snapshot = crate::agent::capability_bridge::McpSourceSnapshot {
        source: crate::agent::capability_bridge::CapabilitySourceView {
            source_id: "mcp-local".to_string(),
            source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
            display_name: "Local MCP".to_string(),
            transport_kind: "stdio".to_string(),
            server_identity: "mcp://local".to_string(),
            availability: crate::agent::capability_bridge::CapabilityAvailability::Available,
            declared_capabilities: vec![],
            permission_profile: "host-mediated".to_string(),
            updated_at_ms: 1,
            last_ingress_observation: None,
        },
        capabilities: vec![
            crate::agent::capability_bridge::CapabilityView {
                capability_id: "mcp:tool:a".to_string(),
                source_id: "mcp-local".to_string(),
                source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
                kind: crate::agent::capability_bridge::CapabilityKind::Tool,
                label: "tool.a".to_string(),
                description: "A".to_string(),
                invocation_mode:
                    crate::agent::capability_bridge::CapabilityInvocationMode::DirectToolCall,
                input_schema_summary: "{}".to_string(),
                safety_class: "host_tool".to_string(),
                visibility: "default".to_string(),
                observability_tags: vec!["mcp".to_string()],
                requires_approval: false,
                host_mediated: true,
                permission_scope: "workspace.read".to_string(),
            },
            crate::agent::capability_bridge::CapabilityView {
                capability_id: "mcp:tool:b".to_string(),
                source_id: "mcp-local".to_string(),
                source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
                kind: crate::agent::capability_bridge::CapabilityKind::Tool,
                label: "tool.b".to_string(),
                description: "B".to_string(),
                invocation_mode:
                    crate::agent::capability_bridge::CapabilityInvocationMode::DirectToolCall,
                input_schema_summary: "{}".to_string(),
                safety_class: "host_tool".to_string(),
                visibility: "default".to_string(),
                observability_tags: vec!["mcp".to_string()],
                requires_approval: false,
                host_mediated: true,
                permission_scope: "workspace.read".to_string(),
            },
        ],
    };
    let new_snapshot = crate::agent::capability_bridge::McpSourceSnapshot {
        source: crate::agent::capability_bridge::CapabilitySourceView {
            updated_at_ms: 2,
            ..old_snapshot.source.clone()
        },
        capabilities: vec![
            crate::agent::capability_bridge::CapabilityView {
                capability_id: "mcp:tool:b".to_string(),
                source_id: "mcp-local".to_string(),
                source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
                kind: crate::agent::capability_bridge::CapabilityKind::Tool,
                label: "tool.b".to_string(),
                description: "B".to_string(),
                invocation_mode:
                    crate::agent::capability_bridge::CapabilityInvocationMode::DirectToolCall,
                input_schema_summary: "{}".to_string(),
                safety_class: "host_tool".to_string(),
                visibility: "default".to_string(),
                observability_tags: vec!["mcp".to_string()],
                requires_approval: false,
                host_mediated: true,
                permission_scope: "workspace.read".to_string(),
            },
            crate::agent::capability_bridge::CapabilityView {
                capability_id: "mcp:tool:c".to_string(),
                source_id: "mcp-local".to_string(),
                source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
                kind: crate::agent::capability_bridge::CapabilityKind::Tool,
                label: "tool.c".to_string(),
                description: "C".to_string(),
                invocation_mode:
                    crate::agent::capability_bridge::CapabilityInvocationMode::DirectToolCall,
                input_schema_summary: "{}".to_string(),
                safety_class: "host_tool".to_string(),
                visibility: "default".to_string(),
                observability_tags: vec!["mcp".to_string()],
                requires_approval: false,
                host_mediated: true,
                permission_scope: "workspace.read".to_string(),
            },
        ],
    };

    control_plane
        .apply_mcp_source_snapshot(ApplyMcpSourceSnapshotCommand {
            snapshot: old_snapshot,
        })
        .expect("old snapshot should apply");
    control_plane
        .apply_mcp_source_snapshot(ApplyMcpSourceSnapshotCommand {
            snapshot: new_snapshot,
        })
        .expect("new snapshot should replace prior entries");

    let capabilities = control_plane.list_capabilities(CapabilityListQuery {
        source_id: Some("mcp-local".to_string()),
        kind: Some("tool".to_string()),
    });
    assert_eq!(capabilities.len(), 2);
    assert!(capabilities
        .iter()
        .all(|capability| capability.capability_id != "mcp:tool:a"));
    assert!(capabilities
        .iter()
        .any(|capability| capability.capability_id == "mcp:tool:b"));
    assert!(capabilities
        .iter()
        .any(|capability| capability.capability_id == "mcp:tool:c"));
}

#[test]
fn apply_mcp_source_snapshot_keeps_unreachable_source_visible_without_capabilities() {
    let _cp_lock = control_plane_test_lock();
    let control_plane = HostControlPlane::with_runtime(AgentRuntimeBuilder::new().session_store(SessionStore::memory_only()).build());

    control_plane
        .apply_mcp_source_snapshot(ApplyMcpSourceSnapshotCommand {
            snapshot: crate::agent::capability_bridge::McpSourceSnapshot {
                source: crate::agent::capability_bridge::CapabilitySourceView {
                    source_id: "mcp-offline".to_string(),
                    source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
                    display_name: "Offline MCP".to_string(),
                    transport_kind: "stdio".to_string(),
                    server_identity: "mcp://offline".to_string(),
                    availability:
                        crate::agent::capability_bridge::CapabilityAvailability::Unreachable,
                    declared_capabilities: vec![
                        crate::agent::capability_bridge::CapabilityKind::Tool,
                        crate::agent::capability_bridge::CapabilityKind::Resource,
                    ],
                    permission_profile: "host-mediated".to_string(),
                    updated_at_ms: 3,
                    last_ingress_observation: None,
                },
                capabilities: vec![],
            },
        })
        .expect("offline snapshot should apply");

    let source = control_plane
        .inspect_capability_source(CapabilitySourceInspectionQuery {
            source_id: "mcp-offline".to_string(),
        })
        .expect("source should remain visible");
    assert_eq!(
        source.availability,
        crate::agent::capability_bridge::CapabilityAvailability::Unreachable
    );

    let capabilities = control_plane.list_capabilities(CapabilityListQuery {
        source_id: Some("mcp-offline".to_string()),
        kind: None,
    });
    assert!(capabilities.is_empty());
}

#[test]
fn apply_skill_source_snapshot_updates_read_plane_and_runtime_registry() {
    let _cp_lock = control_plane_test_lock();
    let control_plane = HostControlPlane::with_runtime(AgentRuntimeBuilder::new().session_store(SessionStore::memory_only()).build());

    control_plane
        .apply_mcp_source_snapshot(ApplyMcpSourceSnapshotCommand {
            snapshot: crate::agent::capability_bridge::McpSourceSnapshot {
                source: crate::agent::capability_bridge::CapabilitySourceView {
                    source_id: "mcp-skills".to_string(),
                    source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
                    display_name: "Skills MCP".to_string(),
                    transport_kind: "stdio".to_string(),
                    server_identity: "mcp://skills".to_string(),
                    availability:
                        crate::agent::capability_bridge::CapabilityAvailability::Available,
                    declared_capabilities: vec![
                        crate::agent::capability_bridge::CapabilityKind::Tool,
                    ],
                    permission_profile: "host-mediated".to_string(),
                    updated_at_ms: 1,
                    last_ingress_observation: None,
                },
                capabilities: vec![crate::agent::capability_bridge::CapabilityView {
                    capability_id: "mcp:tool:workspace-search".to_string(),
                    source_id: "mcp-skills".to_string(),
                    source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
                    kind: crate::agent::capability_bridge::CapabilityKind::Tool,
                    label: "workspace_search".to_string(),
                    description: "Search workspace files".to_string(),
                    invocation_mode:
                        crate::agent::capability_bridge::CapabilityInvocationMode::DirectToolCall,
                    input_schema_summary: "{}".to_string(),
                    safety_class: "host_tool".to_string(),
                    visibility: "default".to_string(),
                    observability_tags: vec!["mcp".to_string(), "tool".to_string()],
                    requires_approval: false,
                    host_mediated: true,
                    permission_scope: "workspace.read".to_string(),
                }],
            },
        })
        .expect("capability snapshot should apply");

    control_plane
        .apply_skill_source_snapshot(ApplySkillSourceSnapshotCommand {
            snapshot: crate::agent::capability_bridge::SkillSourceSnapshot {
                source: crate::agent::capability_bridge::SkillSourceView {
                    source_id: "host-skills".to_string(),
                    source_kind: crate::agent::capability_bridge::SkillSourceKind::Host,
                    display_name: "Host Skills".to_string(),
                    availability:
                        crate::agent::capability_bridge::CapabilityAvailability::Available,
                    transport_kind: "host".to_string(),
                    server_identity: "skills://host".to_string(),
                    updated_at_ms: 2,
                    last_ingress_observation: None,
                },
                skills: vec![crate::agent::capability_bridge::SkillDescriptor {
                    skill_id: "skill:search".to_string(),
                    source_id: "host-skills".to_string(),
                    source_kind: crate::agent::capability_bridge::SkillSourceKind::Host,
                    label: "search".to_string(),
                    description: "Search workspace".to_string(),
                    input_schema_summary: "{}".to_string(),
                    safety_class: "".to_string(),
                    visibility: "default".to_string(),
                    observability_tags: vec!["host".to_string()],
                    requires_approval: false,
                    host_mediated: false,
                    permission_scope: "".to_string(),
                    composed_capability_refs: vec!["mcp:tool:workspace-search".to_string()],
                    composed_capability_kinds: vec![],
                    executable_in_v1: false,
                }],
            },
        })
        .expect("skill snapshot should apply");

    let skills = control_plane.list_skills(SkillListQuery {
        source_id: Some("host-skills".to_string()),
    });
    assert_eq!(skills.len(), 1);
    assert_eq!(skills[0].skill_id, "skill:search");
    assert_eq!(skills[0].composed_capability_kinds.len(), 1);
    assert!(skills[0].executable_in_v1);
    let source = control_plane
        .inspect_skill_source(SkillSourceInspectionQuery {
            source_id: "host-skills".to_string(),
        })
        .expect("skill source should be visible");
    let ingress = source
        .last_ingress_observation
        .expect("skill source ingress observation should be recorded");
    assert_eq!(
        ingress.boundary,
        "control_plane.apply_skill_source_snapshot"
    );
    assert_eq!(ingress.candidate_ids, vec!["skill:search".to_string()]);
    assert!(ingress.summary.contains("host-skills"));

    let runtime = control_plane
        .runtime
        .write()
        .expect("runtime lock poisoned");
    let runtime_source = runtime
        .inspect_skill_source("host-skills")
        .expect("runtime skill source registry should be synchronized");
    let runtime_ingress = runtime_source
        .last_ingress_observation
        .expect("runtime skill source ingress observation should be synchronized");
    assert_eq!(
        runtime_ingress.boundary,
        "control_plane.apply_skill_source_snapshot"
    );
    assert_eq!(
        runtime_ingress.candidate_ids,
        vec!["skill:search".to_string()]
    );
    let runtime_skill = runtime
        .inspect_skill("skill:search")
        .expect("runtime skill registry should be synchronized");
    assert_eq!(runtime_skill.source_id, "host-skills");
}

#[test]
fn skill_source_ingress_hooks_can_block_snapshot_apply_without_persisting_source() {
    let _cp_lock = control_plane_test_lock();
    let control_plane = HostControlPlane::with_runtime(AgentRuntimeBuilder::new().session_store(SessionStore::memory_only()).build());
    {
        let mut runtime = control_plane
            .runtime
            .write()
            .expect("runtime lock poisoned");
        runtime.set_hook_executor_for_test(Box::new(BlockingSkillSourceIngressHookExecutor));
        runtime
            .register_hook_descriptor(guard_hook_descriptor(
                "skill.source_ingress.guard",
                10,
                TurnHookPoint::SkillSourceIngress,
            ))
            .expect("register skill source ingress guard hook");
    }

    let error = control_plane
        .apply_skill_source_snapshot(ApplySkillSourceSnapshotCommand {
            snapshot: crate::agent::capability_bridge::SkillSourceSnapshot {
                source: crate::agent::capability_bridge::SkillSourceView {
                    source_id: "blocked-skills".to_string(),
                    source_kind: crate::agent::capability_bridge::SkillSourceKind::Host,
                    display_name: "Blocked Skills".to_string(),
                    availability:
                        crate::agent::capability_bridge::CapabilityAvailability::Available,
                    transport_kind: "host".to_string(),
                    server_identity: "skills://blocked".to_string(),
                    updated_at_ms: 1,
                    last_ingress_observation: None,
                },
                skills: vec![],
            },
        })
        .expect_err("skill source ingress hook should block apply");

    assert!(error.contains("skill source ingress blocked by hook"));
    assert!(control_plane
        .inspect_skill_source(SkillSourceInspectionQuery {
            source_id: "blocked-skills".to_string(),
        })
        .is_none());
}

#[test]
fn apply_skill_source_snapshot_replaces_stale_skills_for_same_source() {
    let _cp_lock = control_plane_test_lock();
    let control_plane = HostControlPlane::with_runtime(AgentRuntimeBuilder::new().session_store(SessionStore::memory_only()).build());

    control_plane
        .apply_mcp_source_snapshot(ApplyMcpSourceSnapshotCommand {
            snapshot: crate::agent::capability_bridge::McpSourceSnapshot {
                source: crate::agent::capability_bridge::CapabilitySourceView {
                    source_id: "mcp-skills".to_string(),
                    source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
                    display_name: "Skills MCP".to_string(),
                    transport_kind: "stdio".to_string(),
                    server_identity: "mcp://skills".to_string(),
                    availability:
                        crate::agent::capability_bridge::CapabilityAvailability::Available,
                    declared_capabilities: vec![
                        crate::agent::capability_bridge::CapabilityKind::Tool,
                    ],
                    permission_profile: "host-mediated".to_string(),
                    updated_at_ms: 1,
                    last_ingress_observation: None,
                },
                capabilities: vec![crate::agent::capability_bridge::CapabilityView {
                    capability_id: "mcp:tool:workspace-search".to_string(),
                    source_id: "mcp-skills".to_string(),
                    source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
                    kind: crate::agent::capability_bridge::CapabilityKind::Tool,
                    label: "workspace_search".to_string(),
                    description: "Search workspace files".to_string(),
                    invocation_mode:
                        crate::agent::capability_bridge::CapabilityInvocationMode::DirectToolCall,
                    input_schema_summary: "{}".to_string(),
                    safety_class: "host_tool".to_string(),
                    visibility: "default".to_string(),
                    observability_tags: vec!["mcp".to_string(), "tool".to_string()],
                    requires_approval: false,
                    host_mediated: true,
                    permission_scope: "workspace.read".to_string(),
                }],
            },
        })
        .expect("capability snapshot should apply");

    let old_snapshot = crate::agent::capability_bridge::SkillSourceSnapshot {
        source: crate::agent::capability_bridge::SkillSourceView {
            source_id: "host-skills".to_string(),
            source_kind: crate::agent::capability_bridge::SkillSourceKind::Host,
            display_name: "Host Skills".to_string(),
            availability: crate::agent::capability_bridge::CapabilityAvailability::Available,
            transport_kind: "host".to_string(),
            server_identity: "skills://host".to_string(),
            updated_at_ms: 1,
            last_ingress_observation: None,
        },
        skills: vec![crate::agent::capability_bridge::SkillDescriptor {
            skill_id: "skill:a".to_string(),
            source_id: "host-skills".to_string(),
            source_kind: crate::agent::capability_bridge::SkillSourceKind::Host,
            label: "a".to_string(),
            description: "A".to_string(),
            input_schema_summary: "{}".to_string(),
            safety_class: "".to_string(),
            visibility: "default".to_string(),
            observability_tags: vec![],
            requires_approval: false,
            host_mediated: false,
            permission_scope: "".to_string(),
            composed_capability_refs: vec!["mcp:tool:workspace-search".to_string()],
            composed_capability_kinds: vec![],
            executable_in_v1: false,
        }],
    };
    let new_snapshot = crate::agent::capability_bridge::SkillSourceSnapshot {
        source: crate::agent::capability_bridge::SkillSourceView {
            updated_at_ms: 2,
            ..old_snapshot.source.clone()
        },
        skills: vec![crate::agent::capability_bridge::SkillDescriptor {
            skill_id: "skill:b".to_string(),
            source_id: "host-skills".to_string(),
            source_kind: crate::agent::capability_bridge::SkillSourceKind::Host,
            label: "b".to_string(),
            description: "B".to_string(),
            input_schema_summary: "{}".to_string(),
            safety_class: "".to_string(),
            visibility: "default".to_string(),
            observability_tags: vec![],
            requires_approval: false,
            host_mediated: false,
            permission_scope: "".to_string(),
            composed_capability_refs: vec!["mcp:tool:workspace-search".to_string()],
            composed_capability_kinds: vec![],
            executable_in_v1: false,
        }],
    };

    control_plane
        .apply_skill_source_snapshot(ApplySkillSourceSnapshotCommand {
            snapshot: old_snapshot,
        })
        .expect("old skill snapshot should apply");
    control_plane
        .apply_skill_source_snapshot(ApplySkillSourceSnapshotCommand {
            snapshot: new_snapshot,
        })
        .expect("new skill snapshot should replace old entries");

    let skills = control_plane.list_skills(SkillListQuery {
        source_id: Some("host-skills".to_string()),
    });
    assert_eq!(skills.len(), 1);
    assert_eq!(skills[0].skill_id, "skill:b");
    assert!(control_plane
        .inspect_skill(SkillInspectionQuery {
            skill_id: "skill:a".to_string(),
        })
        .is_none());
}

#[test]
fn inspect_capability_returns_normalized_builtin_capability_view() {
    let _cp_lock = control_plane_test_lock();
    let control_plane = HostControlPlane::with_runtime(AgentRuntimeBuilder::new().session_store(SessionStore::memory_only()).build());

    let capability = control_plane
        .inspect_capability(CapabilityInspectionQuery {
            capability_id: "builtin:time_now".to_string(),
        })
        .expect("builtin capability should exist");

    assert_eq!(capability.source_id, "builtin-tools");
    assert_eq!(capability.kind.as_str(), "tool");
    assert_eq!(
        capability.invocation_mode,
        crate::agent::capability_bridge::CapabilityInvocationMode::DirectToolCall
    );
}

#[test]
fn load_model_monitor_session_drilldown_returns_metrics_and_runtime_view() {
    let (control_plane, server, _rt_guard) =
        build_test_control_plane(vec![json_completion("下钻摘要")]);
    let session_id = format!("monitor-drilldown-{}", uuid::Uuid::new_v4());

    {
        let runtime = control_plane
            .runtime
            .write()
            .expect("runtime lock poisoned");
        let _ = runtime.run_turn(TurnInput {
            message: "请准备一个下钻样本".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some(session_id.clone()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            harness_mode: None,
        });
    }

    let drilldown =
        control_plane.load_model_monitor_session_drilldown(ModelMonitorSessionDrilldownQuery {
            session_id: session_id.clone(),
        });

    assert_eq!(drilldown.session_id, session_id);
    assert_eq!(drilldown.metrics.session_id, session_id);
    assert_eq!(drilldown.metrics.request_count, 1);
    assert_eq!(
        drilldown.runtime_view.session.conversation_id,
        session_id
    );
    assert_eq!(drilldown.runtime_view.session.turn_trace_history.len(), 1);
    server.finish();
}
