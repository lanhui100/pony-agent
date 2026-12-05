use super::super::*;
use super::*;

#[test]
fn recording_turn_event_sink_uses_fallback_summary_when_terminal_event_has_none() {
    let sink = NoopSink;
    let recording_sink = RecordingTurnEventSink::new(&sink);

    recording_sink.emit(
        "turn:completed",
        TurnStreamEvent {
            event_id: Some("turn-fallback:1".to_string()),
            session_id: Some("session-fallback".to_string()),
            turn_id: "turn-fallback".to_string(),
            trace_id: None,
            cost_usd: None,
            kind: "completed".to_string(),
            event_type: Some("turn.completed".to_string()),
            event_version: Some("turn-event-v1".to_string()),
            sequence: Some(1),
            emitted_at_ms: Some(1),
            phase: Some("ready".to_string()),
            text: Some("streamed reply".to_string()),
            reasoning_content: None,
            error: None,
            provider_requested_name: Some("test-openai".to_string()),
            provider_name: Some("test-openai".to_string()),
            provider_protocol: Some("openai".to_string()),
            provider_model: Some("gpt-5.4".to_string()),
            provider_source: Some("provider_decision".to_string()),
            provider_mode: Some("live".to_string()),
            fallback_reason: None,
            build_context_observation: None,
            input_tokens: Some(21),
            cache_hit_input_tokens: Some(8),
            reasoning_tokens: Some(5),
            output_tokens: Some(34),
            total_tokens: Some(55),
            first_token_latency_ms: Some(180),
            turn_duration_ms: Some(960),
            trace_steps: Some(Vec::new()),
            trace_timeline: Some(Vec::new()),
            tool_activities: Some(Vec::new()),
            provider_call_records: None,
            hook_trace_records: None,
            session_summary: None,
            step: None,
            stop_reason: None,
            metrics: None,
            error_class: None,
        attention_tier: None,
        decision_summary: None,
        },
    );

    let result = recording_sink
        .build_turn_result(
            &TurnInput {
                message: "continue".to_string(),
                display_message: None,
                provider_id: None,
                model_id: None,
                reasoning_effort: None,
                workspace_mode: None,
                tool_authorization_mode: None,
                session_id: Some("session-fallback".to_string()),
                node_id: None,
                history: Vec::new(),
                images: Vec::new(),
                workspace_id: None,
                plan_execution_approval: None,
            },
            "retrieval summary fallback".to_string(),
        )
        .expect("turn result should be reconstructed");

    assert_eq!(result.event_id.as_deref(), Some("turn-fallback:1"));
    assert_eq!(result.event_type.as_deref(), Some("turn.completed"));
    assert_eq!(result.sequence, Some(1));
    assert_eq!(result.emitted_at_ms, Some(1));
    assert_eq!(result.session_summary, "retrieval summary fallback");
    assert_eq!(result.assistant_message, "streamed reply");
    assert_eq!(result.phase, "ready");
}

#[test]
fn stop_turn_and_checkpoint_queries_share_same_registry_surface() {
    let _cp_lock = control_plane_test_lock();
    let control_plane = HostControlPlane::with_runtime(AgentRuntimeBuilder::new().session_store(SessionStore::memory_only()).build());

    // wave-64 terminal-once 之后：`start_turn_stream` 是**同步跑完整轮**的入口，用它造的
    // 全空白 message turn 会在 prepare 阶段就被判失败并置终态，于是随后 `stop_turn` 必然
    // 返回 `already_terminal`——这不是 registry 面的问题，而是 fixture 拿不到「仍在运行」的轮次。
    //
    // 本用例的意图是「`stop_turn` 与 `load_execution_checkpoint` 共用同一 registry 面」，
    // 故直接用运行时会话命中的同一个 API（`ExecutionControlRegistry::register_turn`）造一个
    // **真正 running** 的轮次：两条查询/命令随后都落到同一份 registry 状态上。
    control_plane.execution_control.register_turn(
        "turn-stream",
        Some("stream-session"),
        None,
    );

    let checkpoint = control_plane
        .load_execution_checkpoint(ExecutionCheckpointQuery {
            turn_id: Some("turn-stream".to_string()),
            session_id: None,
        })
        .expect("checkpoint should exist");
    let stop = control_plane.stop_turn(StopTurnCommand {
        turn_id: "turn-stream".to_string(),
        stop_reason: None,
    });

    assert_eq!(checkpoint.turn_id, "turn-stream");
    assert_eq!(checkpoint.session_id.as_deref(), Some("stream-session"));
    assert_eq!(checkpoint.checkpoint_kind, "runtime_control");
    assert_eq!(checkpoint.recovery_mode, "replay_required");
    assert!(!checkpoint.resumable);
    assert!(!checkpoint.replayable);
    assert!(stop.accepted);
    // wave-60 C1（A5 derivative：纯取值迁移）：state 的封闭集合为
    // {"stopping","not_found","already_terminal"}，旧值 "running" 已废弃。
    assert_eq!(stop.state, "stopping");
}

#[test]
fn graph_run_can_start_and_wait_for_next_user_turn() {
    let (control_plane, server, _rt_guard) =
        build_test_control_plane(vec![json_completion("first response")]);
    let response = control_plane
        .start_graph_run(StartGraphRunCommand {
            run_id: Some("run-alpha".to_string()),
            goal: "audit provider config and continue".to_string(),
            input: TurnInput {
                message: "run the first streamed turn".to_string(),
                display_message: None,
                provider_id: None,
                model_id: None,
                reasoning_effort: None,
                workspace_mode: None,
                tool_authorization_mode: None,
                session_id: Some("graph-session".to_string()),
                node_id: None,
                history: Vec::new(),
                images: Vec::new(),
                workspace_id: None,
                plan_execution_approval: None,
            },
        })
        .expect("graph run should start");

    assert_eq!(response.run.id, "run-alpha");
    assert_eq!(response.run.steps.len(), 1);
    assert_eq!(response.run.phase, GraphRunPhase::Ready);
    assert_eq!(response.event.kind, GraphRunEventKind::Updated);
    assert_eq!(response.decision.kind, GraphDecisionKind::Continue);
    assert!(response
        .turn_result
        .hook_trace_records
        .iter()
        .any(|record| record.hook_point
            == crate::agent::hooks::TurnHookPoint::PlannerGraphDecision));
    assert_eq!(
        response.handoff.turn_id.as_deref(),
        Some("run-alpha-turn-1")
    );
    let snapshot = control_plane.load_session_snapshot(SessionSnapshotQuery {
        session_id: Some("graph-session".to_string()),
    });
    let trace = snapshot
        .turn_trace_history
        .last()
        .expect("graph turn trace should persist");
    assert!(trace
        .hook_trace_records
        .iter()
        .any(|record| record.hook_name == "planner.graph_decision.observe"));
    server.finish();
}

#[test]
fn graph_run_planner_graph_decision_hooks_can_rewrite_decision_summary() {
    let (control_plane, server, _rt_guard) =
        build_test_control_plane(vec![json_completion("first response")]);
    {
        let mut runtime = control_plane
            .runtime
            .write()
            .expect("runtime lock poisoned");
        runtime.set_hook_executor_for_test(Box::new(TransformingPlannerHookExecutor));
        runtime
            .register_hook_descriptor(transform_hook_descriptor(
                "planner.graph_decision.rewrite",
                10,
                crate::agent::hooks::TurnHookPoint::PlannerGraphDecision,
            ))
            .expect("register graph decision transform hook");
    }

    let response = control_plane
        .start_graph_run(StartGraphRunCommand {
            run_id: Some("run-graph-hook".to_string()),
            goal: "audit provider config and continue".to_string(),
            input: TurnInput {
                message: "run the first streamed turn".to_string(),
                display_message: None,
                provider_id: None,
                model_id: None,
                reasoning_effort: None,
                workspace_mode: None,
                tool_authorization_mode: None,
                session_id: Some("graph-decision-hook".to_string()),
                node_id: None,
                history: Vec::new(),
                images: Vec::new(),
                workspace_id: None,
                plan_execution_approval: None,
            },
        })
        .expect("graph run should start");

    assert_eq!(response.decision.summary, "planner summary patched by hook");
    assert!(response
        .turn_result
        .hook_trace_records
        .iter()
        .any(|record| record.hook_name == "planner.graph_decision.rewrite"));

    let snapshot = control_plane.load_session_snapshot(SessionSnapshotQuery {
        session_id: Some("graph-decision-hook".to_string()),
    });
    let trace = snapshot
        .turn_trace_history
        .last()
        .expect("graph decision trace should persist");
    assert!(trace
        .hook_trace_records
        .iter()
        .any(|record| record.hook_name == "planner.graph_decision.rewrite"));
    assert!(trace
        .hook_trace_records
        .iter()
        .any(|record| record.hook_name == "planner.graph_decision.observe"));
    server.finish();
}

#[test]
fn graph_run_can_continue_across_multiple_turns() {
    let (control_plane, server, _rt_guard) = build_test_control_plane(vec![
        json_completion("first response"),
        json_completion("second response"),
    ]);
    let first = control_plane
        .start_graph_run(StartGraphRunCommand {
            run_id: Some("run-beta".to_string()),
            goal: "review config step by step".to_string(),
            input: TurnInput {
                message: "what is tauri.conf.json?".to_string(),
                display_message: None,
                provider_id: None,
                model_id: None,
                reasoning_effort: None,
                workspace_mode: None,
                tool_authorization_mode: None,
                session_id: Some("graph-continue".to_string()),
                node_id: None,
                history: Vec::new(),
                images: Vec::new(),
                workspace_id: None,
                plan_execution_approval: None,
            },
        })
        .expect("graph run should start");
    let second = control_plane
        .continue_graph_run(ContinueGraphRunCommand {
            run_id: "run-beta".to_string(),
            input: TurnInput {
                message: "keep reading the fourth line".to_string(),
                display_message: None,
                provider_id: None,
                model_id: None,
                reasoning_effort: None,
                workspace_mode: None,
                tool_authorization_mode: None,
                session_id: None,
                node_id: None,
                history: Vec::new(),
                images: Vec::new(),
                workspace_id: None,
                plan_execution_approval: None,
            },
        })
        .expect("graph run should continue");

    assert_eq!(first.run.steps.len(), 1);
    assert_eq!(second.run.steps.len(), 2);
    assert_eq!(second.run.session_id.as_deref(), Some("graph-continue"));
    assert_eq!(second.handoff.turn_id.as_deref(), Some("run-beta-turn-2"));
    assert_eq!(first.run.phase, GraphRunPhase::Ready);
    assert_eq!(second.run.phase, GraphRunPhase::Ready);
    server.finish();
}

#[test]
fn graph_run_can_stop_resume_and_expose_checkpoint() {
    let (control_plane, server, _rt_guard) = build_test_control_plane(vec![
        json_completion("first response"),
        json_completion("second response"),
    ]);
    let run_id = format!("run-pause-{}", uuid::Uuid::new_v4());
    let session_id = format!("graph-pause-{}", uuid::Uuid::new_v4());

    let _ = control_plane
        .start_graph_run(StartGraphRunCommand {
            run_id: Some(run_id.clone()),
            goal: "pause then resume".to_string(),
            input: TurnInput {
                message: "execute the first turn".to_string(),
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
                plan_execution_approval: None,
            },
        })
        .expect("graph run should start");

    let stopped = control_plane
        .stop_graph_run(StopGraphRunCommand {
            run_id: run_id.clone(),
        })
        .expect("graph run should stop");
    assert_eq!(stopped.run.phase, GraphRunPhase::Paused);
    assert!(stopped.turn_stop.is_none());
    assert_eq!(stopped.event.hook_point.as_deref(), Some("run_paused"));
    assert_eq!(
        stopped.event.canonical_event_type.as_deref(),
        Some("graph_run.paused")
    );
    assert_eq!(stopped.event.canonical_phase.as_deref(), Some("paused"));
    assert_eq!(
        stopped
            .control_boundary_evidence
            .as_ref()
            .map(|item| item.hook_point.as_str()),
        Some("stop_requested")
    );
    assert_eq!(
        stopped
            .control_boundary_evidence
            .as_ref()
            .map(|item| item.canonical_event_type.as_str()),
        Some("graph_run.stop_requested")
    );
    assert_eq!(
        stopped
            .control_boundary_evidence
            .as_ref()
            .map(|item| item.hook_envelope.command.as_submission_command()),
        Some("stop_graph_run")
    );

    let checkpoint = control_plane
        .load_graph_run_checkpoint(GraphRunCheckpointQuery {
            run_id: Some(run_id.clone()),
        })
        .expect("checkpoint should exist");
    assert_eq!(checkpoint.phase, GraphRunPhase::Paused);
    assert!(checkpoint.resumable);
    assert_eq!(checkpoint.control_boundary_evidence.len(), 1);
    assert_eq!(
        checkpoint.control_boundary_evidence[0].hook_point,
        "stop_requested"
    );
    let recovery_checkpoint = control_plane
        .load_execution_checkpoint(ExecutionCheckpointQuery {
            turn_id: None,
            session_id: Some(session_id.clone()),
        })
        .expect("recovery checkpoint should be projected");
    assert_eq!(recovery_checkpoint.checkpoint_kind, "recovery");
    assert_eq!(recovery_checkpoint.recovery_mode, "persisted_effect");
    assert!(recovery_checkpoint.resumable);
    assert!(recovery_checkpoint.replayable);
    assert_eq!(recovery_checkpoint.status, "ready");
    assert_eq!(recovery_checkpoint.phase, "paused");
    assert_eq!(
        recovery_checkpoint.session_id.as_deref(),
        Some(session_id.as_str())
    );
    let paused_runtime_view =
        control_plane.load_session_runtime_view(SessionRuntimeViewQuery {
            session_id: Some(session_id.clone()),
            run_id: Some(run_id.clone()),
            ..SessionRuntimeViewQuery::default()
        });
    assert_eq!(
        paused_runtime_view
            .control_boundary_evidence
            .as_ref()
            .map(|items| items.len()),
        Some(1)
    );
    assert_eq!(
        paused_runtime_view
            .control_boundary_evidence
            .as_ref()
            .and_then(|items| items.first())
            .map(|item| item.hook_point.as_str()),
        Some("stop_requested")
    );

    let resumed = control_plane
        .resume_graph_run(ResumeGraphRunCommand {
            run_id: run_id.clone(),
            input: TurnInput {
                message: "continue with the second turn".to_string(),
                display_message: None,
                provider_id: None,
                model_id: None,
                reasoning_effort: None,
                workspace_mode: None,
                tool_authorization_mode: None,
                session_id: None,
                node_id: None,
                history: Vec::new(),
                images: Vec::new(),
                workspace_id: None,
                plan_execution_approval: None,
            },
        })
        .expect("graph run should resume");
    assert_eq!(resumed.run.phase, GraphRunPhase::WaitingUser);
    assert_eq!(resumed.run.resume_count, 1);
    assert_eq!(resumed.run.steps.len(), 2);
    assert_eq!(resumed.run.control_boundary_evidence.len(), 2);
    assert_eq!(
        resumed.run.control_boundary_evidence[1].hook_point,
        "run_resume"
    );
    let resumed_runtime_view =
        control_plane.load_session_runtime_view(SessionRuntimeViewQuery {
            session_id: Some(session_id.clone()),
            run_id: Some(run_id.clone()),
            ..SessionRuntimeViewQuery::default()
        });
    assert_eq!(
        resumed_runtime_view
            .control_boundary_evidence
            .as_ref()
            .map(|items| items.len()),
        Some(2)
    );
    assert_eq!(
        resumed_runtime_view
            .control_boundary_evidence
            .as_ref()
            .and_then(|items| items.last())
            .map(|item| item.hook_point.as_str()),
        Some("run_resume")
    );
    server.finish();
}

#[test]
fn graph_run_stream_can_start_continue_and_resume() {
    let (control_plane, server, _rt_guard) = build_test_control_plane(vec![
        json_completion("ignored stream response one"),
        json_completion("stream response one"),
        json_completion("ignored stream response two"),
        json_completion("stream response two"),
        json_completion("ignored stream response three"),
        json_completion("stream response three"),
    ]);

    let (started, prepared_start) = control_plane
        .prepare_start_graph_run_stream(StartGraphRunStreamCommand {
            turn_id: "run-stream-turn-1".to_string(),
            run_id: Some("run-stream".to_string()),
            goal: "stream config review".to_string(),
            input: TurnInput {
                message: "start the streamed run".to_string(),
                display_message: None,
                provider_id: None,
                model_id: None,
                reasoning_effort: None,
                workspace_mode: None,
                tool_authorization_mode: None,
                session_id: Some("graph-stream".to_string()),
                node_id: None,
                history: Vec::new(),
                images: Vec::new(),
                workspace_id: None,
                plan_execution_approval: None,
            },
        })
        .expect("graph stream run should prepare");
    assert_eq!(started.run.phase, GraphRunPhase::Running);
    assert_eq!(started.turn_id, "run-stream-turn-1");
    assert!(started.control_boundary_evidence.is_none());
    let running_checkpoint = control_plane
        .load_execution_checkpoint(ExecutionCheckpointQuery {
            turn_id: None,
            session_id: Some("graph-stream".to_string()),
        })
        .expect("running graph stream should expose runtime checkpoint");
    assert_eq!(running_checkpoint.checkpoint_kind, "runtime_control");
    assert_eq!(running_checkpoint.recovery_mode, "replay_required");
    assert!(!running_checkpoint.resumable);
    assert!(!running_checkpoint.replayable);

    let first = control_plane
        .execute_graph_run_stream(&NoopSink, prepared_start)
        .expect("graph stream run should execute");
    assert_eq!(first.run.phase, GraphRunPhase::WaitingUser);
    assert_eq!(first.run.steps.len(), 1);
    assert_eq!(first.handoff.turn_id.as_deref(), Some("run-stream-turn-1"));
    let waiting_checkpoint = control_plane
        .load_execution_checkpoint(ExecutionCheckpointQuery {
            turn_id: None,
            session_id: Some("graph-stream".to_string()),
        })
        .expect("waiting graph run should expose recovery checkpoint");
    assert_eq!(waiting_checkpoint.checkpoint_kind, "recovery");
    assert_eq!(waiting_checkpoint.recovery_mode, "persisted_effect");
    assert!(waiting_checkpoint.resumable);
    assert!(waiting_checkpoint.replayable);

    let (continued, prepared_continue) = control_plane
        .prepare_continue_graph_run_stream(ContinueGraphRunStreamCommand {
            turn_id: "run-stream-turn-2".to_string(),
            run_id: "run-stream".to_string(),
            input: TurnInput {
                message: "continue with the next streamed turn".to_string(),
                display_message: None,
                provider_id: None,
                model_id: None,
                reasoning_effort: None,
                workspace_mode: None,
                tool_authorization_mode: None,
                session_id: None,
                node_id: None,
                history: Vec::new(),
                images: Vec::new(),
                workspace_id: None,
                plan_execution_approval: None,
            },
        })
        .expect("graph stream run should continue");
    assert_eq!(continued.run.phase, GraphRunPhase::Running);
    assert_eq!(continued.turn_id, "run-stream-turn-2");
    assert!(continued.control_boundary_evidence.is_none());

    let second = control_plane
        .execute_graph_run_stream(&NoopSink, prepared_continue)
        .expect("graph stream continue should execute");
    assert_eq!(second.run.steps.len(), 2);
    assert_eq!(second.handoff.turn_id.as_deref(), Some("run-stream-turn-2"));

    let stopped = control_plane
        .stop_graph_run(StopGraphRunCommand {
            run_id: "run-stream".to_string(),
        })
        .expect("graph run should stop");
    assert_eq!(stopped.run.phase, GraphRunPhase::Paused);

    let (resumed, prepared_resume) = control_plane
        .prepare_resume_graph_run_stream(ResumeGraphRunStreamCommand {
            turn_id: "run-stream-turn-3".to_string(),
            run_id: "run-stream".to_string(),
            input: TurnInput {
                message: "resume after the pause".to_string(),
                display_message: None,
                provider_id: None,
                model_id: None,
                reasoning_effort: None,
                workspace_mode: None,
                tool_authorization_mode: None,
                session_id: None,
                node_id: None,
                history: Vec::new(),
                images: Vec::new(),
                workspace_id: None,
                plan_execution_approval: None,
            },
        })
        .expect("graph stream run should resume");
    assert_eq!(resumed.run.phase, GraphRunPhase::Running);
    assert_eq!(resumed.turn_id, "run-stream-turn-3");
    assert_eq!(
        resumed
            .control_boundary_evidence
            .as_ref()
            .map(|item| item.hook_point.as_str()),
        Some("run_resume")
    );
    assert_eq!(
        resumed
            .control_boundary_evidence
            .as_ref()
            .map(|item| item.hook_envelope.command.as_submission_command()),
        Some("resume_graph_run_stream")
    );
    assert_eq!(
        resumed
            .run_control_audit_summary
            .action_evidence_summary
            .command_kind
            .as_deref(),
        Some("resume_graph_run_stream")
    );
    assert_eq!(
        resumed
            .run_control_audit_summary
            .action_evidence_summary
            .start_reason
            .as_deref(),
        None
    );
    assert_eq!(
        resumed
            .run_control_audit_summary
            .current_context_projection
            .submission_plan_command
            .as_deref(),
        Some("resume_graph_run_stream")
    );

    let third = control_plane
        .execute_graph_run_stream(&NoopSink, prepared_resume)
        .expect("graph stream resume should execute");
    assert_eq!(third.run.steps.len(), 3);
    assert_eq!(third.run.resume_count, 1);
    assert_eq!(third.handoff.turn_id.as_deref(), Some("run-stream-turn-3"));
    server.finish();
}

#[test]
fn running_graph_stream_uses_runtime_checkpoint_until_waiting_user_boundary() {
    let (control_plane, server, _rt_guard) = build_test_control_plane(vec![
        json_completion("ignored stream response"),
        json_completion("single streamed response"),
    ]);

    let (started, prepared_start) = control_plane
        .prepare_start_graph_run_stream(StartGraphRunStreamCommand {
            turn_id: "run-stream-boundary-turn-1".to_string(),
            run_id: Some("run-stream-boundary".to_string()),
            goal: "stream boundary check".to_string(),
            input: TurnInput {
                message: "start the streamed boundary run".to_string(),
                display_message: None,
                provider_id: None,
                model_id: None,
                reasoning_effort: None,
                workspace_mode: None,
                tool_authorization_mode: None,
                session_id: Some("graph-stream-boundary".to_string()),
                node_id: None,
                history: Vec::new(),
                images: Vec::new(),
                workspace_id: None,
                plan_execution_approval: None,
            },
        })
        .expect("graph stream boundary run should prepare");
    assert_eq!(started.run.phase, GraphRunPhase::Running);

    let running_checkpoint = control_plane
        .load_execution_checkpoint(ExecutionCheckpointQuery {
            turn_id: None,
            session_id: Some("graph-stream-boundary".to_string()),
        })
        .expect("running graph stream should expose runtime checkpoint");
    assert_eq!(running_checkpoint.checkpoint_kind, "runtime_control");
    assert_eq!(running_checkpoint.recovery_mode, "replay_required");
    assert!(!running_checkpoint.resumable);
    assert!(!running_checkpoint.replayable);

    let first = control_plane
        .execute_graph_run_stream(&NoopSink, prepared_start)
        .expect("graph stream boundary run should execute");
    assert_eq!(first.run.phase, GraphRunPhase::WaitingUser);

    let waiting_checkpoint = control_plane
        .load_execution_checkpoint(ExecutionCheckpointQuery {
            turn_id: None,
            session_id: Some("graph-stream-boundary".to_string()),
        })
        .expect("waiting graph stream should expose recovery checkpoint");
    assert_eq!(waiting_checkpoint.checkpoint_kind, "recovery");
    assert_eq!(waiting_checkpoint.recovery_mode, "persisted_effect");
    assert!(waiting_checkpoint.resumable);
    assert!(waiting_checkpoint.replayable);

    server.finish();
}

#[test]
fn ordinary_start_graph_run_stream_does_not_enter_run_control_summary() {
    let (control_plane, server, _rt_guard) = build_test_control_plane(vec![]);

    let (started, _prepared) = control_plane
        .prepare_start_graph_run_stream(StartGraphRunStreamCommand {
            turn_id: "ordinary-start-turn-1".to_string(),
            run_id: Some("ordinary-start-run".to_string()),
            goal: "ordinary start".to_string(),
            input: TurnInput {
                message: "start a normal turn".to_string(),
                display_message: None,
                provider_id: None,
                model_id: None,
                reasoning_effort: None,
                workspace_mode: None,
                tool_authorization_mode: None,
                session_id: Some("ordinary-start-session".to_string()),
                node_id: None,
                history: Vec::new(),
                images: Vec::new(),
                workspace_id: None,
                plan_execution_approval: None,
            },
        })
        .expect("ordinary graph stream should prepare");

    assert_eq!(
        started
            .run_control_audit_summary
            .action_evidence_summary
            .status,
        "missing"
    );
    assert_eq!(
        started
            .run_control_audit_summary
            .action_evidence_summary
            .command_kind,
        None
    );
    assert_eq!(
        started
            .run_control_audit_summary
            .action_evidence_summary
            .start_reason,
        None
    );
    assert_eq!(
        started
            .run_control_audit_summary
            .current_context_projection
            .submission_plan_command
            .as_deref(),
        Some("start_graph_run_stream")
    );

    server.finish();
}

#[test]
fn submission_plan_falls_back_to_graph_run_when_checkpoint_is_absent() {
    let (control_plane, server, _rt_guard) = build_test_control_plane(vec![]);

    let run = {
        let runtime = control_plane
            .runtime
            .write()
            .expect("runtime lock poisoned");
        runtime.start_graph_run("run-plan-ready", "plan fallback", Some("plan-session"))
    };

    {
        let mut graph_runs = control_plane
            .graph_runs
            .lock()
            .expect("graph run lock poisoned");
        control_plane.graph_runner.start_run(&mut graph_runs, run);
    }

    let plan = control_plane.resolve_graph_run_submission_plan(GraphRunSubmissionPlanQuery {
        session_id: None,
        node_id: None,
        run_id: Some("run-plan-ready".to_string()),
    });

    assert_eq!(plan.command, "continue_graph_run_stream");
    assert_eq!(plan.run_id.as_deref(), Some("run-plan-ready"));
    assert_eq!(plan.source, "graph_run");
    assert_eq!(plan.hook_point, "submission_plan_resolved");
    assert_eq!(
        plan.canonical_event_type,
        "graph_run.submission_plan_resolved"
    );
    assert_eq!(plan.canonical_phase, "ready");
    assert_eq!(
        plan.hook_envelope
            .as_ref()
            .map(|envelope| envelope.phase.as_str()),
        Some("ready")
    );

    server.finish();
}

#[test]
fn submission_plan_starts_fresh_run_when_recovery_contract_requires_replay() {
    let _cp_lock = control_plane_test_lock();
    let control_plane = HostControlPlane::with_runtime(AgentRuntimeBuilder::new().session_store(SessionStore::memory_only()).build());
    control_plane.execution_control.register_turn(
        "turn-replay-plan",
        Some("replay-plan-session"),
        Some("run-stale"),
    );
    control_plane
        .execution_control
        .update("turn-replay-plan", |checkpoint| {
            checkpoint.checkpoint_kind = "recovery".to_string();
            checkpoint.recovery_mode = "replay_required".to_string();
            checkpoint.status = "ready".to_string();
            checkpoint.phase = "waiting_user".to_string();
            checkpoint.run_id = Some("run-stale".to_string());
            checkpoint.resumable = false;
            checkpoint.replayable = true;
            refresh_execution_checkpoint_projection(checkpoint);
        });

    let plan = control_plane.resolve_graph_run_submission_plan(GraphRunSubmissionPlanQuery {
        session_id: Some("replay-plan-session".to_string()),
        node_id: None,
        run_id: Some("run-stale".to_string()),
    });

    assert_eq!(plan.command, "start_graph_run_stream");
    assert_eq!(plan.run_id, None);
    assert_eq!(plan.source, "checkpoint");
    assert_eq!(plan.canonical_phase, "ready");
    assert_eq!(
        plan.hook_envelope
            .as_ref()
            .map(|envelope| envelope.phase.as_str()),
        Some("ready")
    );
}

#[test]
fn submission_plan_does_not_resume_when_run_is_not_resumable() {
    let (control_plane, server, _rt_guard) = build_test_control_plane(vec![]);

    let run = {
        let runtime = control_plane
            .runtime
            .write()
            .expect("runtime lock poisoned");
        runtime.start_graph_run(
            "run-not-resumable",
            "plan reconcile",
            Some("plan-reconcile"),
        )
    };

    {
        let mut graph_runs = control_plane
            .graph_runs
            .lock()
            .expect("graph run lock poisoned");
        control_plane.graph_runner.start_run(&mut graph_runs, run);
        control_plane
            .graph_runner
            .begin_turn(
                &mut graph_runs,
                "run-not-resumable",
                "turn-not-resumable-1",
                Some("plan-reconcile"),
            )
            .expect("graph run should enter running");
    }

    control_plane.execution_control.register_turn(
        "turn-not-resumable-1",
        Some("plan-reconcile"),
        Some("run-not-resumable"),
    );
    control_plane
        .execution_control
        .update("turn-not-resumable-1", |checkpoint| {
            checkpoint.checkpoint_kind = "recovery".to_string();
            checkpoint.recovery_mode = "persisted_effect".to_string();
            checkpoint.status = "ready".to_string();
            checkpoint.phase = "paused".to_string();
            checkpoint.resumable = true;
            checkpoint.replayable = true;
            refresh_execution_checkpoint_projection(checkpoint);
        });

    let plan = control_plane.resolve_graph_run_submission_plan(GraphRunSubmissionPlanQuery {
        session_id: Some("plan-reconcile".to_string()),
        node_id: None,
        run_id: Some("run-not-resumable".to_string()),
    });

    assert_eq!(plan.command, "start_graph_run_stream");
    assert_eq!(plan.run_id, None);
    assert_eq!(plan.source, "graph_run_reconciled");

    server.finish();
}

#[test]
fn inspection_can_include_graph_run_views() {
    let (control_plane, server, _rt_guard) =
        build_test_control_plane(vec![json_completion("summary response")]);
    let _ = control_plane.start_graph_run(StartGraphRunCommand {
        run_id: Some("run-gamma".to_string()),
        goal: "summarize recent conversation".to_string(),
        input: TurnInput {
            message: "summarize the current project status".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("graph-inspect".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            plan_execution_approval: None,
        },
    });

    let snapshot = control_plane.inspect(HostInspectionQuery {
        turn_id: None,
        session_id: None,
        run_id: Some("run-gamma".to_string()),
        include_session: false,
        include_retrieved: true,
        include_sessions: false,
        include_run: true,
        include_runs: true,
    });

    assert_eq!(
        snapshot.run.as_ref().map(|run| run.id.as_str()),
        Some("run-gamma")
    );
    assert_eq!(
        snapshot
            .retrieved
            .as_ref()
            .and_then(|retrieved| retrieved.run_state.run_id.as_deref()),
        Some("run-gamma")
    );
    assert_eq!(snapshot.runs.as_ref().map(|runs| runs.len()), Some(1));
    server.finish();
}

/// PA-095：graph sync fallback（control_plane.run_turn）端到端事件落盘——
/// 同步入口 turn 经生产注册通道（builder.build 注册的缓冲闭包）flush 到
/// SessionStore，事件流骨架与 streaming 入口等价（非仅声明受益）。
/// 用 SQLite 后端（MemoryBackend persist_command Unsupported，事件不落盘）。
/// 并行测试下全局单槽通道可能被其他测试的 control-plane 构建覆盖（结构性
/// 已知问题，登记于 PA-095 任务卡），重试重建以在调度噪声下保持确定性。
#[test]
fn graph_sync_run_turn_persists_event_stream_end_to_end() {
    // 全局 event persist/flush 单槽 + MockServerGate 的获取顺序必须全文件一致：
    // 先 cp 锁再起 mock server。否则与本文件其它用例形成 ABBA 死锁。
    let _cp_lock = control_plane_test_lock();
    // provider HTTP 调用需要 tokio runtime 上下文（与 build_test_control_plane 一致）。
    let _rt_guard = crate::agent::runtime_helper::TestRuntimeGuard::new();
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before unix epoch")
        .as_nanos();
    let dir = { let raw = std::env::temp_dir().join(format!("pony-e2e-events-{stamp}")); raw.canonicalize().unwrap_or(raw) };
    fs::create_dir_all(&dir).expect("create temp dir");

    let expected_types = [
        "turn/start",
        "context/observation",
        "user/message",
        // PA-095 #4：初始 call 的 StepStart + usage 结算同点的 StepEnd。
        "step/start",
        "assistant/message",
        "provider/usage",
        "step/end",
        "turn/speed", "turn/end", // F1 I1：turn/speed 显式参与有序断言，位置先于 terminal turn/end
    ];
    let mut loaded: Vec<(u64, String, crate::agent::turn_event::TurnEvent)> = Vec::new();
    for attempt in 0..8 {
        let server = MockHttpServer::start(vec![json_completion("端到端事件答案")]);
        let sessions = SessionStore::with_backend(Box::new(
            crate::agent::sqlite_session::SqliteSessionBackend::new_with_trace_mode(
                dir.join(format!("sessions-{stamp}-{attempt}.db")),
                crate::agent::session::SeparateTraceTableMode::WriteSeparate,
            ),
        ));
        let runtime = AgentRuntime::with_dependencies(
            sessions,
            Box::new(StaticResolver {
                selection: test_provider_selection(server.base_url.clone()),
            }),
            Box::new(ToolRouter::new()),
            Box::new(LocalTurnPlanner),
            Box::new(DefaultTurnContextBuilder),
            Box::new(DefaultTurnTelemetryBuilder),
        );
        let control_plane = HostControlPlane::with_runtime(runtime);
        // PA-095 #3：会话绑定路由——本控制面通道绑到 e2e session，
        // 全局默认单槽被并行构建覆盖不再影响事件落盘（重试保留为兜底）。
        let _persist_guard = crate::agent::turn_flow::bind_event_persist_session(
            "e2e-sync-events",
            control_plane.event_persist_channel(),
        );
        let _flush_guard = crate::agent::turn_flow::bind_event_flush_session(
            "e2e-sync-events",
            control_plane.event_flush_channel(),
        );

        let result = control_plane.run_turn(RunTurnCommand {
            input: TurnInput {
                message: "端到端事件问题".to_string(),
                display_message: None,
                provider_id: None,
                model_id: None,
                reasoning_effort: None,
                workspace_mode: None,
                tool_authorization_mode: None,
                session_id: Some("e2e-sync-events".to_string()),
                node_id: None,
                history: Vec::new(),
                images: Vec::new(),
                workspace_id: None,
                plan_execution_approval: None,
            },
        });
        assert_eq!(result.phase, "ready", "sync turn must complete");
        server.finish();

        // 事件经生产通道 flush 落盘（SessionStore.load_turn_events 读回）。
        // 注意：pre-materialization flush 会先提交 started 批——表非空不代表
        // 终态已落（终态批可能被并行抢占的通道吞掉），必须以 turn/end 在表
        // 为完成判据。
        loaded = control_plane
            .sessions_rwlock
            .read()
            .expect("sessions lock poisoned")
            .load_turn_events("e2e-sync-events", None);
        let terminal_reached = loaded
            .last()
            .map(|(_, _, event)| event.type_name() == "turn/end")
            .unwrap_or(false);
        if terminal_reached {
            break;
        }
    }

    let types: Vec<&str> = loaded.iter().map(|(_, _, event)| event.type_name()).collect();
    assert_eq!(
        types, expected_types,
        "event stream persisted end to end through the production channel"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn ask_control_plane_surface_lists_answers_cancels_and_expires() {
    let registry = Arc::new(
        ToolRegistrySnapshot::from_descriptors(
            "test-ask-snapshot",
            vec![host_mediated_ask_descriptor()],
        )
        .expect("ask registry must build"),
    );
    let dispatcher = Arc::new(GovernedDispatcher::new(
        registry,
        Arc::new(FakeClock::new(1_000)),
    ));
    let _cp_lock = control_plane_test_lock();
    let control_plane = HostControlPlaneBuilder::new().runtime(AgentRuntimeBuilder::new().session_store(SessionStore::memory_only()).build()).ask_store(in_memory_ask_store()).ask_dispatcher(Arc::clone(&dispatcher)).build();

    let context = DispatchContext {
        session_id: Some("session-1".to_string()),
        run_id: Some("run-1".to_string()),
        turn_id: Some("turn-1".to_string()),
        ..Default::default()
    };
    let dispatch = |call_id: &str, text: &str| {
        let outcome = dispatcher.dispatch_governed(
            ToolDispatchRequest {
                origin: InvocationOrigin::Model,
                descriptor_id: "builtin:ask".to_string(),
                call_id: call_id.to_string(),
                arguments: json!({ "text": text }),
            },
            &context,
        );
        outcome
            .control_outcome
            .expect("ask control outcome")
            .request_id
    };

    let request_id = dispatch("call-1", "first");

    // ask_list_pending requires a session scope (contract §5): unscoped is fail-closed.
    assert_eq!(
        control_plane
            .list_pending_asks(None)
            .as_array()
            .map(Vec::len),
        Some(0),
        "unscoped listing must not leak other sessions' pending asks"
    );
    assert_eq!(
        control_plane
            .list_pending_asks(Some("session-1"))
            .as_array()
            .map(Vec::len),
        Some(1)
    );
    assert_eq!(
        control_plane
            .list_pending_asks(Some("session-2"))
            .as_array()
            .map(Vec::len),
        Some(0)
    );
    let listed = control_plane.list_pending_asks(Some("session-1"));
    assert_eq!(listed[0]["requestId"].as_str(), Some(request_id.as_str()));
    assert_eq!(listed[0]["requestKind"].as_str(), Some("interaction"));
    assert_eq!(listed[0]["version"].as_u64(), Some(1));
    assert_eq!(listed[0]["callId"].as_str(), Some("call-1"));

    // Answer with the current version consumes the request.
    let answered = control_plane
        .answer_ask_in_session("session-1", &request_id, 1, json!("continue"))
        .expect("answer");
    assert_eq!(answered["request"]["state"].as_str(), Some("consumed"));
    assert_eq!(answered["answer"].as_str(), Some("continue"));

    // A stale version is rejected after consumption.
    let stale = control_plane
        .answer_ask_in_session("session-1", &request_id, 1, json!("again"))
        .expect_err("stale answer must fail closed");
    assert!(
        stale.contains("ask_state_conflict") || stale.contains("ask_version_mismatch"),
        "stale answers must carry a stable CAS code: {stale}"
    );

    // Unscoped legacy entries fail closed without touching the record.
    let unscoped = control_plane
        .answer_ask(&request_id, 1, json!("again"))
        .expect_err("unscoped answer must fail closed");
    assert!(unscoped.contains("ask_scope_required"), "{unscoped}");

    // Cancel path.
    let cancel_id = dispatch("call-2", "second");
    let cancelled = control_plane
        .cancel_ask_in_session("session-1", &cancel_id, 1)
        .expect("cancel");
    assert_eq!(cancelled["request"]["state"].as_str(), Some("cancelled"));

    // Expire path is GC only (ADR 0074): advancing wall-clock time must never expire a
    // pending Ask — it stays answerable until the user ignores it, a new user message
    // supersedes it, or the owning session is archived.
    let expire_id = dispatch("call-3", "third");
    let pending = dispatcher.pending_request(&expire_id).expect("pending ask");
    let reconciled = control_plane.expire_asks(Some(pending.expires_at_ms + 1));
    assert_eq!(
        reconciled["expired"].as_u64(),
        Some(0),
        "an Ask must never be expired by wall clock"
    );
    assert_eq!(reconciled["orphaned"].as_u64(), Some(0));
    assert_eq!(
        control_plane
            .list_pending_asks(Some("session-1"))
            .as_array()
            .map(Vec::len),
        Some(1),
        "time alone must not remove the still-pending Ask"
    );
    assert_eq!(
        dispatcher.pending_request(&expire_id).expect("stored ask").state,
        PendingControlRequestState::Pending,
        "the retired expiry path must leave the request pending"
    );
}

#[test]
fn graph_ask_wait_control_plane_surface_binds_lists_and_resumes() {
    let registry = Arc::new(
        ToolRegistrySnapshot::from_descriptors(
            "test-ask-snapshot",
            vec![host_mediated_ask_descriptor()],
        )
        .expect("ask registry must build"),
    );
    let dispatcher = Arc::new(GovernedDispatcher::new(
        registry,
        Arc::new(FakeClock::new(1_000)),
    ));
    let mut graph_store = GraphRunStore::new();
    GraphRunner::new().start_run(
        &mut graph_store,
        GraphEngine::new("state-machine-v1").start_run(
            "run-ask",
            "ask flow",
            Some("session-1"),
        ),
    );
    let _cp_lock = control_plane_test_lock();
    let control_plane = HostControlPlaneBuilder::new().runtime(AgentRuntimeBuilder::new().session_store(SessionStore::memory_only()).build()).ask_store(in_memory_ask_store()).ask_dispatcher(Arc::clone(&dispatcher)).graph_run_store(graph_store).build();

    let context = DispatchContext {
        session_id: Some("session-1".to_string()),
        run_id: Some("run-ask".to_string()),
        turn_id: Some("turn-1".to_string()),
        ..Default::default()
    };
    let outcome = dispatcher.dispatch_governed(
        ToolDispatchRequest {
            origin: InvocationOrigin::Model,
            descriptor_id: "builtin:ask".to_string(),
            call_id: "call-1".to_string(),
            arguments: json!({ "text": "continue?" }),
        },
        &context,
    );
    let request_id = outcome
        .control_outcome
        .expect("ask control outcome")
        .request_id;
    let pending = dispatcher
        .pending_request(&request_id)
        .expect("pending ask");

    let binding = GraphAskWaitBinding {
        request_id: request_id.clone(),
        expected_version: pending.version,
        run_id: "run-ask".to_string(),
        turn_id: pending.turn_id.clone(),
        session_id: pending.session_id.clone(),
        call_id: pending.call_id.clone(),
        tool_name: "Ask".to_string(),
        assistant_transcript: json!({ "toolCalls": [{ "id": pending.call_id }] }),
        created_at_ms: 1_000,
    };
    let bound = control_plane
        .graph_bind_ask_wait("run-ask", binding)
        .expect("bind ask wait");
    assert_eq!(bound["phase"].as_str(), Some("waiting_user"));

    let waits = control_plane.graph_list_ask_waits("run-ask");
    assert_eq!(waits.as_array().map(Vec::len), Some(1));
    assert_eq!(waits[0]["requestId"].as_str(), Some(request_id.as_str()));
    assert_eq!(waits[0]["expectedVersion"].as_u64(), Some(pending.version));

    // Phase-4 P1-2: graph_resume_ask refuses to resume a request that has not been
    // CAS-consumed through the Ask control surface — it must not bypass the single
    // consumption entry point with an arbitrary answer.
    let unconsumed = control_plane
        .graph_resume_ask("run-ask", &request_id, pending.version, json!("continue"))
        .expect_err("resume of an unconsumed request must fail closed");
    assert!(
        unconsumed.contains("CAS-consumed") || unconsumed.contains("cannot resume"),
        "{unconsumed}"
    );

    // The host answers through the shared dispatcher (CAS consumes the pending request).
    let authorization = crate::agent::dispatcher::ControlRequestAuthorization::for_request(
        &pending,
        Some(json!("continue")),
    );
    let consumed = control_plane
        .ask_dispatcher
        .answer_control_request(&request_id, &authorization)
        .expect("answer must succeed on shared dispatcher");
    assert_eq!(consumed.request.state, PendingControlRequestState::Consumed);

    // Stale version rejected by the graph resume (binding version must be presented, not the
    // post-consumption request version).
    let stale = control_plane
        .graph_resume_ask(
            "run-ask",
            &request_id,
            pending.version + 1,
            json!("continue"),
        )
        .expect_err("stale graph resume must fail closed");
    assert!(stale.contains("stale"), "{stale}");

    let resumed = control_plane
        .graph_resume_ask("run-ask", &request_id, pending.version, json!("continue"))
        .expect("resume");
    assert_eq!(resumed["callId"].as_str(), Some("call-1"));
    assert_eq!(
        resumed["terminalResult"]["toolCallId"].as_str(),
        Some("call-1")
    );
    assert_eq!(
        resumed["terminalResult"]["output"]["answer"].as_str(),
        Some("continue")
    );

    assert_eq!(
        control_plane
            .graph_list_ask_waits("run-ask")
            .as_array()
            .map(Vec::len),
        Some(0)
    );
}

#[test]
fn graph_run_stream_ask_suspends_returns_waiting_user_and_resumes_unique_terminal() {
    // 锁获取顺序必须与全文件一致：先 cp 锁再起 mock server（否则 ABBA 死锁）。
    let _cp_lock = control_plane_test_lock();
    // PA-076 P1-1: the frontend's main path is the graph-run stream. A real streamed turn
    // must persist the Ask pending request against run/turn facts, `execute_graph_run_stream`
    // must return a `WaitingUser` suspension (provider never called again), and the host
    // answering through the shared dispatcher must let `graph_resume_ask` inject exactly one
    // terminal result keyed to the original tool-call id.
    let rt_guard = crate::agent::runtime_helper::TestRuntimeGuard::new();
    let workspace =
        std::env::temp_dir().join(format!("pony-ask-cp-stream-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&workspace);
    std::fs::create_dir_all(&workspace).expect("create temp workspace for ask cp stream test");
    let server = MockHttpServer::start(Vec::new());
    let runtime = AgentRuntime::with_dependencies(
        SessionStore::memory_only(),
        Box::new(StaticResolver {
            selection: test_chat_provider_selection(server.base_url.clone()),
        }),
        Box::new(crate::agent::governed_executor::build_governed_executor(
            Some(workspace),
            None,
        )),
        Box::new(ForcedToolPlanner {
            tool_name: "Ask".to_string(),
            arguments: json!({ "question": "继续吗？", "description": "test" }),
        }),
        Box::new(DefaultTurnContextBuilder),
        Box::new(DefaultTurnTelemetryBuilder),
    );
    let control_plane = HostControlPlaneBuilder::new().runtime(runtime).build();

    let (started, prepared) = control_plane
        .prepare_start_graph_run_stream(StartGraphRunStreamCommand {
            turn_id: "run-ask-stream-turn-1".to_string(),
            run_id: Some("run-ask-stream".to_string()),
            goal: "ask stream flow".to_string(),
            input: TurnInput {
                message: "start the ask stream run".to_string(),
                display_message: None,
                provider_id: None,
                model_id: None,
                reasoning_effort: None,
                workspace_mode: None,
                tool_authorization_mode: None,
                session_id: Some("session-ask-stream".to_string()),
                node_id: None,
                history: Vec::new(),
                images: Vec::new(),
                workspace_id: None,
                plan_execution_approval: None,
            },
        })
        .expect("graph stream run should prepare");
    assert_eq!(started.run.phase, GraphRunPhase::Running);

    let suspended = control_plane
        .execute_graph_run_stream(&NoopSink, prepared)
        .expect("graph stream run should execute");
    assert_eq!(suspended.turn_result.phase, SUSPENDED_TURN_PHASE);
    assert!(suspended
        .turn_result
        .fallback_reason
        .as_deref()
        .is_some_and(|reason| reason.contains("control_outcome_pending")));
    assert_eq!(suspended.run.phase, GraphRunPhase::WaitingUser);
    assert_eq!(suspended.decision.kind, GraphDecisionKind::WaitUser);
    assert_eq!(
        suspended.decision.reason,
        GraphDecisionReason::TurnCompletedAwaitingUser
    );
    assert_eq!(suspended.event.kind, GraphRunEventKind::Updated);

    // The Ask request was persisted against the real run/turn, and the run is bound.
    let pending = control_plane.ask_dispatcher.pending_requests();
    assert_eq!(pending.len(), 1);
    assert_eq!(
        pending[0].request_kind,
        PendingControlRequestKind::Interaction
    );
    assert_eq!(pending[0].session_id.as_deref(), Some("session-ask-stream"));
    assert_eq!(pending[0].run_id.as_deref(), Some("run-ask-stream"));
    assert_eq!(pending[0].turn_id, "run-ask-stream-turn-1");
    assert_eq!(pending[0].prompt.as_deref(), Some("继续吗？"));
    let request_id = pending[0].request_id.clone();
    let expected_version = pending[0].version;
    let original_call_id = pending[0].call_id.clone();
    assert_eq!(
        control_plane
            .graph_list_ask_waits("run-ask-stream")
            .as_array()
            .map(Vec::len),
        Some(1)
    );

    // Host answers through the shared dispatcher (same store the runtime persisted into).
    let authorization = crate::agent::dispatcher::ControlRequestAuthorization::for_request(
        &pending[0],
        Some(json!("继续")),
    );
    let consumed = control_plane
        .ask_dispatcher
        .answer_control_request(&request_id, &authorization)
        .expect("answer must succeed on shared dispatcher");
    assert_eq!(consumed.request.state, PendingControlRequestState::Consumed);
    assert_eq!(
        consumed.answer.as_ref().and_then(Value::as_str),
        Some("继续")
    );

    // Graph resume injects exactly one terminal result for the original tool-call id.
    let resumed = control_plane
        .graph_resume_ask(
            "run-ask-stream",
            &request_id,
            expected_version,
            json!("继续"),
        )
        .expect("graph resume must succeed");
    assert_eq!(resumed["callId"].as_str(), Some(original_call_id.as_str()));
    assert_eq!(
        resumed["terminalResult"]["toolCallId"].as_str(),
        Some(original_call_id.as_str())
    );
    assert_eq!(
        resumed["terminalResult"]["output"]["answer"].as_str(),
        Some("继续")
    );
    assert_eq!(
        control_plane
            .graph_list_ask_waits("run-ask-stream")
            .as_array()
            .map(Vec::len),
        Some(0)
    );

    server.finish();
    drop(rt_guard);
}

#[test]
fn graph_run_stream_normal_tool_turn_completes() {
    // 锁获取顺序必须与全文件一致：先 cp 锁再起 mock server（否则 ABBA 死锁）。
    let _cp_lock = control_plane_test_lock();
    // Regression: the app.s exact entry (prepare_start_graph_run_stream →
    // execute_graph_run_stream) with a real workspace tool + followup must complete, not hang.
    let rt_guard = crate::agent::runtime_helper::TestRuntimeGuard::new();
    let workspace =
        std::env::temp_dir().join(format!("pony-repro-glob-cp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&workspace);
    std::fs::create_dir_all(&workspace).expect("create temp workspace for repro");
    std::fs::write(workspace.join("a.txt"), "hello").expect("write file");
    // Streaming (SSE) followup response: the assistant's final answer after the glob tool
    // executes — mirrors the real app's DeepSeek streaming provider.
    let sse_chunks = [
        json!({"choices": [{"delta": {"content": "done listing files"}}]}),
        json!({"choices": [{"delta": {"content": "\n"}}]}),
        json!({"choices": [{"delta": {}}]}),
    ];
    let mut sse_body = String::new();
    for chunk in &sse_chunks {
        sse_body.push_str(&format!("data: {chunk}\n\n"));
    }
    sse_body.push_str("data: [DONE]\n\n");
    let server = MockHttpServer::start(vec![MockHttpResponse {
        content_type: "text/event-stream",
        body: sse_body,
    }]);
    let runtime = AgentRuntime::with_dependencies(
        SessionStore::memory_only(),
        Box::new(StaticResolver {
            selection: test_provider_selection(server.base_url.clone()),
        }),
        Box::new(crate::agent::governed_executor::build_governed_executor(
            None, None,
        )),
        Box::new(ForcedToolPlanner {
            tool_name: "workspace_glob_files".to_string(),
            arguments: json!({ "pattern": "**/*" }),
        }),
        Box::new(DefaultTurnContextBuilder),
        Box::new(DefaultTurnTelemetryBuilder),
    );
    let control_plane = HostControlPlaneBuilder::new().runtime(runtime).build();

    let (started, prepared) = control_plane
        .prepare_start_graph_run_stream(StartGraphRunStreamCommand {
            turn_id: "run-repro-glob-turn-1".to_string(),
            run_id: Some("run-repro-glob".to_string()),
            goal: "repro glob flow".to_string(),
            input: TurnInput {
                message: "list files".to_string(),
                display_message: None,
                provider_id: None,
                model_id: None,
                reasoning_effort: None,
                workspace_mode: None,
                tool_authorization_mode: None,
                session_id: Some("session-repro-glob".to_string()),
                node_id: None,
                history: Vec::new(),
                images: Vec::new(),
                workspace_id: None,
                plan_execution_approval: None,
            },
        })
        .expect("repro graph stream should prepare");
    assert_eq!(started.run.phase, GraphRunPhase::Running);

    let result = control_plane
        .execute_graph_run_stream(&NoopSink, prepared)
        .expect("repro graph stream should execute and return");
    // A normal tool turn must NOT suspend on an Ask wait.
    assert_ne!(
        result.turn_result.phase, SUSPENDED_TURN_PHASE,
        "normal glob tool turn must not suspend"
    );
    server.finish();
    drop(rt_guard);
}
