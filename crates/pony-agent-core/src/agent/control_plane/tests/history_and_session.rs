use super::super::*;
use super::*;

#[test]
fn import_attachment_resolves_workspace_via_registry() {
    // PA-078×PA-079：workspace_id 经注册表解析目标 root；未注册 id → 明确错误。
    let _cp_lock = control_plane_test_lock();
    let control_plane = HostControlPlane::with_runtime(AgentRuntimeBuilder::new().session_store(SessionStore::memory_only()).build());

    // 未注册 workspace → 明确错误
    let err = control_plane
        .import_attachment(
            "a.txt",
            "aGVsbG8=",
            "text/plain",
            Some("ws-nope"),
            None,
            None,
        )
        .expect_err("未注册 workspace 应被拒绝");
    assert!(err.contains("workspace 不存在"), "err={err}");

    // root_override 注入（测试接缝）仍生效
    let root = { let raw = std::env::temp_dir().join(format!("pa079-cp-{}", std::process::id())); raw.canonicalize().unwrap_or(raw) };
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let ok = control_plane.import_attachment(
        "a.txt",
        "aGVsbG8=",
        "text/plain",
        Some("default"),
        Some(root.to_str().unwrap()),
        None,
    );
    assert!(
        ok.is_ok(),
        "默认 workspace + root_override 应被允许: {ok:?}"
    );
    let _ = std::fs::remove_dir_all(&root);

    // 注册一个 workspace 后，import 落其 root
    let ws_root = {
        let raw = std::env::temp_dir().join(format!("pa079-ws-import-{}", std::process::id()));
        std::fs::create_dir_all(&raw).unwrap();
        let canon = raw.canonicalize().unwrap_or(raw);
        crate::agent::path_permission::normalize_canonical(&canon)
    };
    let created = control_plane
        .create_workspace("Import Target", ws_root.to_str().unwrap())
        .unwrap();
    let imported = control_plane
        .import_attachment(
            "doc.pdf",
            "aGVsbG8=",
            "application/pdf",
            Some(&created.id),
            None,
            None,
        )
        .unwrap();
    assert!(imported.path.starts_with(ws_root.join(".tmp/imports")));
    assert_eq!(
        imported.relative_path.as_deref(),
        Some(".tmp/imports/doc.pdf")
    );
    let _ = std::fs::remove_dir_all(&ws_root);
}

#[test]
fn inspection_can_join_turn_and_session_views() {
    let (control_plane, server, _rt_guard) =
        build_test_control_plane(vec![json_completion("inspected")]);
    control_plane.execution_control.register_turn(
        "turn-inspect",
        Some("session-inspect"),
        None,
    );

    {
        let runtime = control_plane
            .runtime
            .write()
            .expect("runtime lock poisoned");
        let _ = runtime.run_turn(TurnInput {
            message: "check Cargo.toml".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("session-inspect".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            plan_execution_approval: None,
        });
    }

    let snapshot = control_plane.inspect(HostInspectionQuery {
        turn_id: Some("turn-inspect".to_string()),
        session_id: None,
        run_id: None,
        include_session: true,
        include_retrieved: true,
        include_sessions: false,
        include_run: false,
        include_runs: false,
    });

    assert_eq!(snapshot.surface, "host-control-plane/v1");
    assert_eq!(
        snapshot
            .turn
            .as_ref()
            .map(|checkpoint| checkpoint.turn_id.as_str()),
        Some("turn-inspect")
    );
    assert_eq!(
        snapshot
            .session
            .as_ref()
            .map(|session| session.conversation_id.as_str()),
        Some("session-inspect")
    );
    assert_eq!(
        snapshot
            .retrieved
            .as_ref()
            .map(|retrieved| retrieved.session_context.conversation_id.as_str()),
        Some("session-inspect")
    );
    assert!(snapshot.sessions.is_none());
    server.finish();
}

#[test]
fn session_snapshot_queries_flow_through_control_plane() {
    let _cp_lock = control_plane_test_lock();
    let control_plane = HostControlPlane::with_runtime(AgentRuntimeBuilder::new().session_store(SessionStore::memory_only()).build());

    let snapshot = control_plane.load_session_snapshot(SessionSnapshotQuery {
        session_id: Some("alpha".to_string()),
    });

    assert_eq!(snapshot.conversation_id, "alpha");
    assert_eq!(
        control_plane
            .list_sessions()
            .into_iter()
            .filter(|session| session.conversation_id == "alpha")
            .count(),
        0
    );
}

#[test]
fn session_runtime_view_queries_flow_through_control_plane() {
    let (control_plane, server, _rt_guard) =
        build_test_control_plane(vec![json_completion("runtime-view")]);
    let session_id = format!("session-runtime-view-{}", uuid::Uuid::new_v4());

    {
        let runtime = control_plane
            .runtime
            .write()
            .expect("runtime lock poisoned");
        let _ = runtime.run_turn(TurnInput {
            message: "请继续推进 PA-018。".to_string(),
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
        });
    }

    let view = control_plane.load_session_runtime_view(SessionRuntimeViewQuery {
        session_id: Some(session_id.clone()),
        ..SessionRuntimeViewQuery::default()
    });

    assert_eq!(view.session.conversation_id, session_id);
    assert_eq!(
        view.retrieved.session_context.conversation_id,
        session_id
    );
    let checkpoint = view
        .checkpoint
        .expect("completed session should expose lifecycle boundary checkpoint");
    assert_eq!(checkpoint.checkpoint_kind, "lifecycle_boundary");
    assert_eq!(checkpoint.recovery_mode, "replay_required");
    assert!(!checkpoint.resumable);
    assert!(!checkpoint.replayable);
    assert_eq!(checkpoint.phase, "checkpointing");
    assert_eq!(checkpoint.status, "completed");
    assert_eq!(checkpoint.projected_runtime_phase, "connecting");
    server.finish();
}

#[test]
fn completed_session_can_project_checkpoint_lifecycle_boundary_without_recovery() {
    let (control_plane, server, _rt_guard) =
        build_test_control_plane(vec![json_completion("checkpoint lifecycle ready")]);

    {
        let runtime = control_plane
            .runtime
            .write()
            .expect("runtime lock poisoned");
        let _ = runtime.run_turn(TurnInput {
            message: "请验证 checkpoint boundary".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("trace-boundary-session".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            plan_execution_approval: None,
        });
    }

    let checkpoint = control_plane
        .load_execution_checkpoint(ExecutionCheckpointQuery {
            turn_id: None,
            session_id: Some("trace-boundary-session".to_string()),
        })
        .expect("completed session should expose lifecycle boundary checkpoint");

    assert_eq!(checkpoint.checkpoint_kind, "lifecycle_boundary");
    assert_eq!(checkpoint.recovery_mode, "replay_required");
    assert_eq!(checkpoint.phase, "checkpointing");
    assert_eq!(checkpoint.status, "completed");
    assert_eq!(checkpoint.projected_runtime_phase, "connecting");
    assert!(checkpoint.submission_command.is_none());
    assert!(!checkpoint.resumable);
    assert!(!checkpoint.replayable);

    let view = control_plane.load_session_runtime_view(SessionRuntimeViewQuery {
        session_id: Some("trace-boundary-session".to_string()),
        ..SessionRuntimeViewQuery::default()
    });
    assert_eq!(
        view.checkpoint
            .as_ref()
            .map(|checkpoint| checkpoint.checkpoint_kind.as_str()),
        Some("lifecycle_boundary")
    );
    assert_eq!(
        view.checkpoint
            .as_ref()
            .map(|checkpoint| checkpoint.phase.as_str()),
        Some("checkpointing")
    );

    server.finish();
}

#[test]
fn retrieved_context_can_infer_active_graph_run_from_session_id() {
    let (control_plane, server, _rt_guard) =
        build_test_control_plane(vec![json_completion("session-aware retrieval")]);
    let started = control_plane
        .start_graph_run(StartGraphRunCommand {
            run_id: Some("run-session-aware".to_string()),
            goal: "resume by retrieval boundary".to_string(),
            input: TurnInput {
                message: "continue the active session run".to_string(),
                display_message: None,
                provider_id: None,
                model_id: None,
                reasoning_effort: None,
                workspace_mode: None,
                tool_authorization_mode: None,
                session_id: Some("session-aware".to_string()),
                node_id: None,
                history: Vec::new(),
                images: Vec::new(),
                workspace_id: None,
                plan_execution_approval: None,
            },
        })
        .expect("graph run should start");

    let retrieved = control_plane.load_retrieved_context(RetrievedContextQuery {
        session_id: Some("session-aware".to_string()),
        ..RetrievedContextQuery::default()
    });

    assert_eq!(started.run.id, "run-session-aware");
    assert_eq!(
        retrieved.run_state.run_id.as_deref(),
        Some("run-session-aware")
    );
    assert_eq!(retrieved.run_state.phase.as_deref(), Some("waiting_user"));
    server.finish();
}

#[test]
fn fail_turn_for_watchdog_prefers_checkpoint_session_id() {
    // O2（RACE_SESSION_ID）：checkpoint 内 session_id 为权威；前台传入的 session
    // （如会话切换残留）仅作 fallback，不得遮蔽 checkpoint 归属。
    let (control_plane, server, _rt_guard) = build_test_control_plane(vec![]);
    let turn_id = "watchdog-session-priority".to_string();
    control_plane
        .execution_control
        .register_turn(&turn_id, Some("checkpoint-authoritative-session"), None);
    control_plane
        .execution_control
        .update(&turn_id, |checkpoint| {
            checkpoint.phase = "calling_model".to_string();
            checkpoint.status = "running".to_string();
            checkpoint.provider_requested_name = Some("test-openai".to_string());
            checkpoint.provider_name = Some("test-openai".to_string());
        });

    let response = control_plane.fail_turn_for_watchdog(FailTurnForWatchdogCommand {
        turn_id: turn_id.clone(),
        session_id: Some("frontend-stale-session".to_string()),
        run_id: None,
        error: "submission_watchdog_timeout".to_string(),
        reason: None,
    });
    assert!(response.accepted, "{response:?}");

    let traces = control_plane.load_session_traces("checkpoint-authoritative-session");
    assert_eq!(traces.len(), 1, "trace 应落盘到 checkpoint 权威 session: {traces:?}");
    assert_eq!(traces[0].turn_id, turn_id);
    assert_eq!(
        traces[0].session_id.as_deref(),
        Some("checkpoint-authoritative-session")
    );
    assert_eq!(
        traces[0].provider_requested_name.as_deref(),
        Some("test-openai")
    );
    assert!(
        control_plane.load_session_traces("frontend-stale-session").is_empty(),
        "前台传入的 session 仅作 fallback，不得成为落盘点"
    );
    server.finish();
}

#[test]
fn session_checkpoint_query_switches_from_runtime_control_to_recovery_after_turn_boundary() {
    let (control_plane, server, _rt_guard) = build_test_control_plane(vec![]);

    let run = {
        let runtime = control_plane
            .runtime
            .write()
            .expect("runtime lock poisoned");
        runtime.start_graph_run(
            "run-boundary-internal",
            "boundary contract",
            Some("graph-boundary-internal"),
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
                "run-boundary-internal",
                "turn-boundary-internal-1",
                Some("graph-boundary-internal"),
            )
            .expect("graph run should enter running");
    }

    control_plane.execution_control.register_turn(
        "turn-boundary-internal-1",
        Some("graph-boundary-internal"),
        Some("run-boundary-internal"),
    );

    let running_checkpoint = control_plane
        .load_execution_checkpoint(ExecutionCheckpointQuery {
            turn_id: None,
            session_id: Some("graph-boundary-internal".to_string()),
        })
        .expect("running session should expose runtime checkpoint");
    assert_eq!(running_checkpoint.checkpoint_kind, "runtime_control");
    assert_eq!(running_checkpoint.recovery_mode, "replay_required");
    assert!(!running_checkpoint.resumable);
    assert!(!running_checkpoint.replayable);

    {
        let mut graph_runs = control_plane
            .graph_runs
            .lock()
            .expect("graph run lock poisoned");
        control_plane
            .graph_runner
            .apply_turn_result(
                &mut graph_runs,
                "run-boundary-internal",
                GraphTurnHandoff {
                    contract_version: "graph/v1".to_string(),
                    turn_id: Some("turn-boundary-internal-1".to_string()),
                    session_id: Some("graph-boundary-internal".to_string()),
                    turn_phase: "ready".to_string(),
                    checkpoint_status: Some("completed".to_string()),
                    checkpoint_phase: Some("ready".to_string()),
                    user_message: "boundary question".to_string(),
                    assistant_message: "boundary answer".to_string(),
                    session_summary: "boundary summary".to_string(),
                    conversation_id: "graph-boundary-internal".to_string(),
                    session_turn_count: 1,
                    run_id: Some("run-boundary-internal".to_string()),
                    run_phase: Some("waiting_user".to_string()),
                    active_task_focus: None,
                    acceptance_focus: None,
                    closeout_focus: None,
                    last_referenced_file: None,
                    recent_attachment_asset_count: 0,
                    long_term_memory_status: "empty".to_string(),
                    long_term_memory_entry_count: 0,
                    trace_step_count: 0,
                    tool_activity_count: 0,
                    provider_name: "OpenAI".to_string(),
                    provider_model: "gpt-5".to_string(),
                },
                GraphDecision {
                    kind: GraphDecisionKind::WaitUser,
                    reason: GraphDecisionReason::TurnCompletedAwaitingUser,
                    summary: "wait for next turn".to_string(),
                    target_phase: GraphRunPhase::WaitingUser,
                },
            )
            .expect("graph run should reach waiting-user boundary");
    }

    control_plane
        .execution_control
        .update("turn-boundary-internal-1", |checkpoint| {
            checkpoint.status = "completed".to_string();
            checkpoint.phase = "ready".to_string();
        });

    let waiting_checkpoint = control_plane
        .load_execution_checkpoint(ExecutionCheckpointQuery {
            turn_id: None,
            session_id: Some("graph-boundary-internal".to_string()),
        })
        .expect("waiting session should expose recovery checkpoint");
    assert_eq!(waiting_checkpoint.checkpoint_kind, "recovery");
    assert_eq!(waiting_checkpoint.recovery_mode, "persisted_effect");
    assert!(waiting_checkpoint.resumable);
    assert!(waiting_checkpoint.replayable);

    server.finish();
}

#[test]
fn lifecycle_boundary_checkpoint_projects_memory_write_evidence_from_session_snapshot() {
    let (control_plane, server, _rt_guard) =
        build_test_control_plane(vec![json_completion("我会记住这条信息。")]);

    {
        let runtime = control_plane
            .runtime
            .write()
            .expect("runtime lock poisoned");
        let _ = runtime.run_turn(TurnInput {
            message: "请记住这个项目当前优先推进 PA-039。".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("checkpoint-memory-evidence".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            plan_execution_approval: None,
        });
    }

    let checkpoint = control_plane
        .load_execution_checkpoint(ExecutionCheckpointQuery {
            turn_id: None,
            session_id: Some("checkpoint-memory-evidence".to_string()),
        })
        .expect("completed session should expose lifecycle boundary checkpoint");
    assert_eq!(checkpoint.checkpoint_kind, "lifecycle_boundary");
    assert_eq!(checkpoint.recovery_mode, "persisted_effect");
    assert!(checkpoint.replayable);
    assert!(!checkpoint.persisted_effect_evidence.is_empty());
    assert!(checkpoint.persisted_effect_evidence.iter().all(|evidence| {
        evidence.effect_kind == "memory_write.long_term_memory"
            && evidence.replay_required_if_missing
            && evidence.source_history_node_id.is_some()
    }));

    let runtime_view = control_plane.load_session_runtime_view(SessionRuntimeViewQuery {
        session_id: Some("checkpoint-memory-evidence".to_string()),
        ..SessionRuntimeViewQuery::default()
    });
    let projected = runtime_view
        .checkpoint
        .expect("runtime view should expose lifecycle boundary checkpoint");
    assert_eq!(projected.recovery_mode, "persisted_effect");
    assert!(projected.replayable);
    assert_eq!(
        projected.persisted_effect_evidence,
        runtime_view
            .session
            .memory_write_evidence
            .iter()
            .filter(|evidence| {
                runtime_view
                    .session
                    .history_cursor
                    .visible_node_id
                    .as_deref()
                    .is_some_and(|history_node_id| {
                        evidence.source_history_node_id.as_deref() == Some(history_node_id)
                    })
            })
            .cloned()
            .collect::<Vec<_>>()
    );

    server.finish();
}

#[test]
fn submission_plan_switches_with_session_checkpoint_boundary() {
    let (control_plane, server, _rt_guard) = build_test_control_plane(vec![]);

    let run = {
        let runtime = control_plane
            .runtime
            .write()
            .expect("runtime lock poisoned");
        runtime.start_graph_run(
            "run-plan-boundary",
            "boundary plan check",
            Some("graph-plan-boundary"),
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
                "run-plan-boundary",
                "turn-plan-boundary-1",
                Some("graph-plan-boundary"),
            )
            .expect("graph run should enter running");
    }

    control_plane.execution_control.register_turn(
        "turn-plan-boundary-1",
        Some("graph-plan-boundary"),
        Some("run-plan-boundary"),
    );

    let running_plan =
        control_plane.resolve_graph_run_submission_plan(GraphRunSubmissionPlanQuery {
            session_id: Some("graph-plan-boundary".to_string()),
            node_id: None,
            run_id: Some("run-plan-boundary".to_string()),
        });
    assert_eq!(running_plan.command, "continue_graph_run_stream");
    assert_eq!(running_plan.run_id.as_deref(), Some("run-plan-boundary"));
    assert_eq!(running_plan.source, "graph_run");

    {
        let mut graph_runs = control_plane
            .graph_runs
            .lock()
            .expect("graph run lock poisoned");
        control_plane
            .graph_runner
            .apply_turn_result(
                &mut graph_runs,
                "run-plan-boundary",
                GraphTurnHandoff {
                    contract_version: "graph/v1".to_string(),
                    turn_id: Some("turn-plan-boundary-1".to_string()),
                    session_id: Some("graph-plan-boundary".to_string()),
                    turn_phase: "ready".to_string(),
                    checkpoint_status: Some("completed".to_string()),
                    checkpoint_phase: Some("ready".to_string()),
                    user_message: "boundary plan question".to_string(),
                    assistant_message: "boundary plan answer".to_string(),
                    session_summary: "boundary plan summary".to_string(),
                    conversation_id: "graph-plan-boundary".to_string(),
                    session_turn_count: 1,
                    run_id: Some("run-plan-boundary".to_string()),
                    run_phase: Some("waiting_user".to_string()),
                    active_task_focus: None,
                    acceptance_focus: None,
                    closeout_focus: None,
                    last_referenced_file: None,
                    recent_attachment_asset_count: 0,
                    long_term_memory_status: "empty".to_string(),
                    long_term_memory_entry_count: 0,
                    trace_step_count: 0,
                    tool_activity_count: 0,
                    provider_name: "OpenAI".to_string(),
                    provider_model: "gpt-5".to_string(),
                },
                GraphDecision {
                    kind: GraphDecisionKind::WaitUser,
                    reason: GraphDecisionReason::TurnCompletedAwaitingUser,
                    summary: "wait for boundary resume".to_string(),
                    target_phase: GraphRunPhase::WaitingUser,
                },
            )
            .expect("graph run should reach waiting-user boundary");
    }

    control_plane
        .execution_control
        .update("turn-plan-boundary-1", |checkpoint| {
            checkpoint.status = "completed".to_string();
            checkpoint.phase = "ready".to_string();
        });

    let waiting_plan =
        control_plane.resolve_graph_run_submission_plan(GraphRunSubmissionPlanQuery {
            session_id: Some("graph-plan-boundary".to_string()),
            node_id: None,
            run_id: Some("run-plan-boundary".to_string()),
        });
    assert_eq!(waiting_plan.command, "continue_graph_run_stream");
    assert_eq!(waiting_plan.run_id.as_deref(), Some("run-plan-boundary"));
    assert_eq!(waiting_plan.source, "graph_run_reconciled");

    // When a run has unresolved ask waits, it cannot accept continue_graph_run_stream;
    // resolve_graph_run_submission_plan must not return continue_graph_run_stream with an unusable run.
    let binding = crate::agent::graph::GraphAskWaitBinding {
        run_id: "run-plan-boundary".to_string(),
        request_id: "req-ask-1".to_string(),
        expected_version: 1,
        turn_id: "turn-plan-boundary-1".to_string(),
        session_id: Some("graph-plan-boundary".to_string()),
        call_id: "call-ask-1".to_string(),
        tool_name: "ask_user_question".to_string(),
        assistant_transcript: serde_json::json!({}),
        created_at_ms: 1000,
    };
    control_plane
        .graph_bind_ask_wait("run-plan-boundary", binding)
        .expect("should bind ask wait");

    let ask_bound_plan =
        control_plane.resolve_graph_run_submission_plan(GraphRunSubmissionPlanQuery {
            session_id: Some("graph-plan-boundary".to_string()),
            node_id: None,
            run_id: Some("run-plan-boundary".to_string()),
        });
    assert_eq!(
        ask_bound_plan.command, "start_graph_run_stream",
        "A run with unresolved ask waits cannot accept a turn, submission plan must self-heal to start_graph_run_stream"
    );
    assert_eq!(ask_bound_plan.run_id, None);

    server.finish();
}

#[test]
fn inspection_can_infer_session_run_without_explicit_run_id() {
    let (control_plane, server, _rt_guard) =
        build_test_control_plane(vec![json_completion("summary response")]);
    let _ = control_plane.start_graph_run(StartGraphRunCommand {
        run_id: Some("run-delta".to_string()),
        goal: "infer graph run from session".to_string(),
        input: TurnInput {
            message: "summarize the inferred session run".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("graph-infer".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            plan_execution_approval: None,
        },
    });

    let snapshot = control_plane.inspect(HostInspectionQuery {
        turn_id: None,
        session_id: Some("graph-infer".to_string()),
        run_id: None,
        include_session: false,
        include_retrieved: true,
        include_sessions: false,
        include_run: true,
        include_runs: false,
    });

    assert_eq!(
        snapshot.run.as_ref().map(|run| run.id.as_str()),
        Some("run-delta")
    );
    assert_eq!(
        snapshot
            .retrieved
            .as_ref()
            .and_then(|retrieved| retrieved.run_state.run_id.as_deref()),
        Some("run-delta")
    );
    server.finish();
}

#[test]
fn history_commands_and_runtime_view_follow_persisted_history_graph() {
    let (control_plane, server, _rt_guard) = build_test_control_plane(vec![
        json_completion("第一答"),
        json_completion("第二答"),
        json_completion("分叉回答"),
    ]);

    {
        let runtime = control_plane
            .runtime
            .write()
            .expect("runtime lock poisoned");
        let _ = runtime.run_turn(TurnInput {
            message: "第一问".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("history-control".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            plan_execution_approval: None,
        });
        let _ = runtime.run_turn(TurnInput {
            message: "第二问".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("history-control".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            plan_execution_approval: None,
        });
    }

    let graph = control_plane.load_history_graph(HistoryGraphQuery {
        session_id: Some("history-control".to_string()),
    });
    assert_eq!(graph.nodes.len(), 3);
    assert_eq!(graph.branches.len(), 1);

    // The graph includes a checkpoint root node before the two committed
    // turns, so the first turn is graph.nodes[1] and the main branch head
    // (the last turn) is graph.nodes[2].
    let first_node_id = graph.nodes[1].node_id.clone();
    let latest_node_id = graph.nodes[2].node_id.clone();
    let checkout = control_plane
        .checkout_history_node(CheckoutHistoryNodeCommand {
            session_id: Some("history-control".to_string()),
            node_id: first_node_id.clone(),
            mode: HistoryCheckoutMode::TranscriptAndWorkspace,
            expected_cursor_version: None,
        })
        .expect("checkout should succeed");
    assert!(checkout.transcript_restore_applied);
    assert!(!checkout.workspace_rollback_capable);
    assert!(!checkout.workspace_rollback_applied);
    assert!(checkout.degraded);
    assert_eq!(
        checkout.degradation_reason.as_deref(),
        Some("workspace_rollback_unsupported")
    );
    assert_eq!(checkout.cursor.mode, HistoryCursorMode::Live);

    let historical_view = control_plane.load_session_runtime_view(SessionRuntimeViewQuery {
        session_id: Some("history-control".to_string()),
        node_id: Some(first_node_id.clone()),
        ..SessionRuntimeViewQuery::default()
    });
    assert_eq!(historical_view.authority_mode, "host_authoritative");
    assert_eq!(
        historical_view.resolved_visible_node_id.as_deref(),
        Some(first_node_id.as_str())
    );
    // checkout_history_node truncates the later node and makes the
    // checked-out node the branch head, so the runtime view at
    // first_node_id is at the (new) branch head.
    assert_eq!(
        historical_view.active_branch_head_node_id.as_deref(),
        Some(first_node_id.as_str())
    );
    assert!(historical_view.is_at_branch_head);
    assert_eq!(historical_view.cursor_version, Some(0));
    assert_eq!(
        historical_view
            .history_cursor
            .as_ref()
            .map(|cursor| cursor.authority_mode.as_str()),
        Some("host_authoritative")
    );
    assert_eq!(
        historical_view
            .history_cursor
            .as_ref()
            .and_then(|cursor| cursor.cursor_version),
        checkout.cursor.cursor_version
    );
    assert_eq!(
        historical_view.session.resolved_node_id.as_deref(),
        Some(first_node_id.as_str())
    );
    assert_eq!(historical_view.session.history.len(), 2);
    assert_eq!(historical_view.session.history[0].content, "第一问");
    let historical_nodes = historical_view
        .history_nodes
        .clone()
        .expect("history nodes should be present in runtime view");
    // Node index 0 is the checkpoint root; the first turn is index 1.
    // Turn ids are generated by the runtime as "sync:{session}:{elapsed}".
    assert!(historical_nodes[1]
        .turn_id
        .as_deref()
        .is_some_and(|value| value.starts_with("sync:history-control:")));
    assert_eq!(historical_nodes[1].workspace_ref.rollback_capable, false);

    let fork = control_plane
        .fork_from_history_node(ForkFromHistoryNodeCommand {
            session_id: Some("history-control".to_string()),
            node_id: first_node_id.clone(),
            expected_cursor_version: None,
        })
        .expect("fork should succeed");
    assert_ne!(fork.branch.branch_id.as_str(), "branch-main");
    assert_eq!(
        fork.branch.base_node_id.as_deref(),
        Some(first_node_id.as_str())
    );
    assert_eq!(
        fork.cursor.active_branch_id.as_deref(),
        Some(fork.branch.branch_id.as_str())
    );

    {
        let runtime = control_plane
            .runtime
            .write()
            .expect("runtime lock poisoned");
        let _ = runtime.run_turn(TurnInput {
            message: "在分叉上继续".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("history-control".to_string()),
            node_id: fork.cursor.visible_node_id.clone(),
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            plan_execution_approval: None,
        });
    }

    let post_fork_graph = control_plane.load_history_graph(HistoryGraphQuery {
        session_id: Some("history-control".to_string()),
    });
    let fork_branch = post_fork_graph
        .branches
        .iter()
        .find(|branch| branch.branch_id == fork.branch.branch_id)
        .expect("fork branch should exist after append");
    // root + two turns + one fork turn = 4 nodes
    assert_eq!(post_fork_graph.nodes.len(), 4);
    assert_ne!(
        fork_branch.head_node_id.as_deref(),
        Some(latest_node_id.as_str())
    );

    let switched = control_plane
        .switch_history_branch(SwitchHistoryBranchCommand {
            session_id: Some("history-control".to_string()),
            branch_id: "branch-main".to_string(),
            expected_cursor_version: None,
        })
        .expect("switch back to main should succeed");
    // `checkout_history_node(first_node_id)` marks the truncated suffix as
    // `TurnRewound`, so `ensure_history_graph` during `fork_from_history_node`
    // keeps `branch-main`'s head at `first_node_id` instead of resurrecting
    // the rewound turn. (Genuine interrupted `TurnCancelled` turns still count
    // as active branch heads via `resolve_main_branch_head`.)
    let expected_main_head = post_fork_graph
        .branches
        .iter()
        .find(|branch| branch.branch_id == "branch-main")
        .and_then(|branch| branch.head_node_id.clone());
    assert_eq!(
        switched.node_id, expected_main_head,
        "切回 main 必须落在该分支头（first_node_id），实际 = {:?}",
        switched.node_id
    );
    assert_eq!(
        switched.node_id.as_deref(),
        Some(first_node_id.as_str()),
        "已撤回节点标为 TurnRewound 后，branch-main head 保持在首轮节点，不会被重新复活"
    );

    let restored = control_plane
        .restore_branch_head(RestoreBranchHeadCommand {
            session_id: Some("history-control".to_string()),
            branch_id: Some(fork.branch.branch_id.clone()),
            expected_cursor_version: None,
        })
        .expect("restore fork head should succeed");
    assert_eq!(
        restored.branch_id.as_deref(),
        Some(fork.branch.branch_id.as_str())
    );
    assert!(restored.transcript_restore_applied);
    assert!(!restored.workspace_rollback_capable);
    assert!(!restored.workspace_rollback_applied);
    assert!(!restored.degraded);
    assert!(restored.degradation_reason.is_none());
    assert_eq!(restored.cursor.mode, HistoryCursorMode::Live);
    assert_ne!(
        restored.restored_node_id.as_deref(),
        Some(latest_node_id.as_str())
    );

    server.finish();
}

#[test]
fn history_checkout_response_and_runtime_view_share_same_history_state_evidence_projection() {
    let (control_plane, server, _rt_guard) =
        build_test_control_plane(vec![json_completion("第一答"), json_completion("第二答")]);

    {
        let mut runtime = control_plane
            .runtime
            .write()
            .expect("runtime lock poisoned");
        runtime.set_history_state_hook_executor_for_test(Box::new(
            StaticHistoryStateHookExecutor {
                start_results: vec![crate::agent::hooks::HookExecutionResult {
                    hook_name: "history.guard.observe".to_string(),
                    hook_class: HookClass::Observe,
                    hook_point: TurnHookPoint::TurnPrepareStart,
                    hook_order: 1,
                    result_kind: HookResultKind::Observe,
                    structured_result: HookStructuredResult::Observe {
                        summary: "history checkout start observed".to_string(),
                    },
                    blocked: false,
                    elapsed_ms: 2,
                    input_summary: Some("checkout start".to_string()),
                    persistence_evidence_ref: None,
                    trace_summary: "history checkout start observed".to_string(),
                }],
                resolved_results: vec![crate::agent::hooks::HookExecutionResult {
                    hook_name: "history.resolved.observe".to_string(),
                    hook_class: HookClass::Observe,
                    hook_point: TurnHookPoint::TurnPrepareEnd,
                    hook_order: 1,
                    result_kind: HookResultKind::Observe,
                    structured_result: HookStructuredResult::Observe {
                        summary: "history checkout resolved".to_string(),
                    },
                    blocked: false,
                    elapsed_ms: 3,
                    input_summary: Some("checkout resolved".to_string()),
                    persistence_evidence_ref: None,
                    trace_summary: "history checkout resolved".to_string(),
                }],
            },
        ));
        let _ = runtime.run_turn(TurnInput {
            message: "第一问".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("history-evidence-control".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            plan_execution_approval: None,
        });
        let _ = runtime.run_turn(TurnInput {
            message: "第二问".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("history-evidence-control".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            plan_execution_approval: None,
        });
    }

    let graph = control_plane.load_history_graph(HistoryGraphQuery {
        session_id: Some("history-evidence-control".to_string()),
    });
    let first_node_id = graph.nodes[0].node_id.clone();
    let checkout = control_plane
        .checkout_history_node(CheckoutHistoryNodeCommand {
            session_id: Some("history-evidence-control".to_string()),
            node_id: first_node_id.clone(),
            mode: HistoryCheckoutMode::TranscriptOnly,
            expected_cursor_version: None,
        })
        .expect("checkout should succeed");

    let runtime_view = control_plane.load_session_runtime_view(SessionRuntimeViewQuery {
        session_id: Some("history-evidence-control".to_string()),
        node_id: Some(first_node_id.clone()),
        ..SessionRuntimeViewQuery::default()
    });

    let checkout_evidence = checkout
        .history_state_evidence
        .expect("checkout response should project history state evidence");
    let runtime_evidence = runtime_view
        .history_state_evidence
        .expect("runtime view should project history state evidence");
    assert_eq!(checkout_evidence, runtime_evidence);
    assert_eq!(checkout_evidence.len(), 2);
    assert_eq!(checkout_evidence[0].boundary, "history.checkout.start");
    assert_eq!(checkout_evidence[1].boundary, "history.checkout.resolved");
    assert_eq!(
        checkout_evidence[1].resolved_node_id.as_deref(),
        Some(first_node_id.as_str())
    );
    assert_eq!(
        runtime_view.session.history_state_evidence,
        checkout_evidence
    );
    // Both the checkout response and runtime view should agree on the
    // action-level summary (status, boundary, resolved node).  The
    // current_context.mode may differ between the two code paths because
    // the checkout response derives its cursor from the session's live
    // cursor (which is updated to Live by truncation), while the runtime
    // view snapshot_at reconstructs the cursor from history branch head.
    assert_eq!(
        checkout.history_state_audit_summary.action.status,
        runtime_view.history_state_audit_summary.action.status
    );
    assert_eq!(
        checkout.history_state_audit_summary.action.boundary,
        runtime_view.history_state_audit_summary.action.boundary
    );
    assert_eq!(
        checkout.history_state_audit_summary.action.resolved_node_id,
        runtime_view
            .history_state_audit_summary
            .action
            .resolved_node_id
    );
    // After truncation, the checkout response cursor is always Live
    // because the target node is now the branch head.
    assert_eq!(checkout.cursor.mode, HistoryCursorMode::Live);
    assert_eq!(
        checkout.history_state_audit_summary.action.status,
        "available"
    );
    assert_eq!(
        checkout
            .history_state_audit_summary
            .action
            .boundary
            .as_deref(),
        Some("history.checkout.resolved")
    );
    assert_eq!(
        checkout
            .history_state_audit_summary
            .current_context
            .visible_node_id
            .as_deref(),
        Some(first_node_id.as_str())
    );

    server.finish();
}

#[test]
fn history_restore_fork_switch_responses_project_history_state_evidence() {
    let (control_plane, server, _rt_guard) =
        build_test_control_plane(vec![json_completion("第一答"), json_completion("第二答")]);

    {
        let mut runtime = control_plane
            .runtime
            .write()
            .expect("runtime lock poisoned");
        runtime.set_history_state_hook_executor_for_test(Box::new(
            StaticHistoryStateHookExecutor {
                start_results: vec![crate::agent::hooks::HookExecutionResult {
                    hook_name: "history.guard.observe".to_string(),
                    hook_class: HookClass::Observe,
                    hook_point: TurnHookPoint::TurnPrepareStart,
                    hook_order: 1,
                    result_kind: HookResultKind::Observe,
                    structured_result: HookStructuredResult::Observe {
                        summary: "history start observed".to_string(),
                    },
                    blocked: false,
                    elapsed_ms: 2,
                    input_summary: Some("history start".to_string()),
                    persistence_evidence_ref: None,
                    trace_summary: "history start observed".to_string(),
                }],
                resolved_results: vec![crate::agent::hooks::HookExecutionResult {
                    hook_name: "history.resolved.observe".to_string(),
                    hook_class: HookClass::Observe,
                    hook_point: TurnHookPoint::TurnPrepareEnd,
                    hook_order: 1,
                    result_kind: HookResultKind::Observe,
                    structured_result: HookStructuredResult::Observe {
                        summary: "history resolved observed".to_string(),
                    },
                    blocked: false,
                    elapsed_ms: 3,
                    input_summary: Some("history resolved".to_string()),
                    persistence_evidence_ref: None,
                    trace_summary: "history resolved observed".to_string(),
                }],
            },
        ));
        let _ = runtime.run_turn(TurnInput {
            message: "第一问".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("history-command-evidence".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            plan_execution_approval: None,
        });
        let _ = runtime.run_turn(TurnInput {
            message: "第二问".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("history-command-evidence".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            plan_execution_approval: None,
        });
    }

    let graph = control_plane.load_history_graph(HistoryGraphQuery {
        session_id: Some("history-command-evidence".to_string()),
    });
    let first_node_id = graph.nodes[0].node_id.clone();
    let fork = control_plane
        .fork_from_history_node(ForkFromHistoryNodeCommand {
            session_id: Some("history-command-evidence".to_string()),
            node_id: first_node_id.clone(),
            expected_cursor_version: None,
        })
        .expect("fork should succeed");
    assert_eq!(
        fork.history_state_evidence
            .as_ref()
            .map(|items| items.len()),
        Some(2)
    );
    assert_eq!(
        fork.history_state_evidence
            .as_ref()
            .and_then(|items| items.last())
            .map(|evidence| evidence.boundary.as_str()),
        Some("history.branch_fork.resolved")
    );

    let switch = control_plane
        .switch_history_branch(SwitchHistoryBranchCommand {
            session_id: Some("history-command-evidence".to_string()),
            branch_id: "branch-main".to_string(),
            expected_cursor_version: None,
        })
        .expect("switch should succeed");
    assert_eq!(
        switch
            .history_state_evidence
            .as_ref()
            .map(|items| items.len()),
        Some(4)
    );
    assert_eq!(
        switch
            .history_state_evidence
            .as_ref()
            .and_then(|items| items.get(2))
            .map(|evidence| evidence.boundary.as_str()),
        Some("history.branch_switch.start")
    );
    assert_eq!(
        switch
            .history_state_evidence
            .as_ref()
            .and_then(|items| items.last())
            .map(|evidence| evidence.boundary.as_str()),
        Some("history.branch_switch.resolved")
    );

    let restore = control_plane
        .restore_branch_head(RestoreBranchHeadCommand {
            session_id: Some("history-command-evidence".to_string()),
            branch_id: Some("branch-main".to_string()),
            expected_cursor_version: None,
        })
        .expect("restore should succeed");
    assert_eq!(
        restore
            .history_state_evidence
            .as_ref()
            .map(|items| items.len()),
        Some(6)
    );
    assert_eq!(
        restore
            .history_state_evidence
            .as_ref()
            .and_then(|items| items.get(4))
            .map(|evidence| evidence.boundary.as_str()),
        Some("history.branch_restore.start")
    );
    assert_eq!(
        restore
            .history_state_evidence
            .as_ref()
            .and_then(|items| items.last())
            .map(|evidence| evidence.boundary.as_str()),
        Some("history.branch_restore.resolved")
    );

    let runtime_view = control_plane.load_session_runtime_view(SessionRuntimeViewQuery {
        session_id: Some("history-command-evidence".to_string()),
        node_id: Some(first_node_id),
        ..SessionRuntimeViewQuery::default()
    });
    assert_eq!(
        Some(runtime_view.session.history_state_evidence),
        restore.history_state_evidence
    );

    server.finish();
}

#[test]
fn history_checkout_degrade_truth_source_does_not_depend_on_hooks_evidence() {
    let (control_plane, server, _rt_guard) =
        build_test_control_plane(vec![json_completion("第一答"), json_completion("第二答")]);

    {
        let mut runtime = control_plane
            .runtime
            .write()
            .expect("runtime lock poisoned");
        runtime.set_history_state_hook_executor_for_test(Box::new(
            StaticHistoryStateHookExecutor {
                start_results: vec![crate::agent::hooks::HookExecutionResult {
                    hook_name: "history.guard.observe".to_string(),
                    hook_class: HookClass::Observe,
                    hook_point: TurnHookPoint::TurnPrepareStart,
                    hook_order: 1,
                    result_kind: HookResultKind::Observe,
                    structured_result: HookStructuredResult::Observe {
                        summary: "history checkout start observed".to_string(),
                    },
                    blocked: false,
                    elapsed_ms: 2,
                    input_summary: Some("checkout start".to_string()),
                    persistence_evidence_ref: None,
                    trace_summary: "history checkout start observed".to_string(),
                }],
                resolved_results: vec![crate::agent::hooks::HookExecutionResult {
                    hook_name: "history.resolved.observe".to_string(),
                    hook_class: HookClass::Observe,
                    hook_point: TurnHookPoint::TurnPrepareEnd,
                    hook_order: 1,
                    result_kind: HookResultKind::Observe,
                    structured_result: HookStructuredResult::Observe {
                        summary: "history checkout resolved".to_string(),
                    },
                    blocked: false,
                    elapsed_ms: 3,
                    input_summary: Some("checkout resolved".to_string()),
                    persistence_evidence_ref: None,
                    trace_summary: "history checkout resolved".to_string(),
                }],
            },
        ));
        let _ = runtime.run_turn(TurnInput {
            message: "第一问".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("history-degrade-control".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            plan_execution_approval: None,
        });
        let _ = runtime.run_turn(TurnInput {
            message: "第二问".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("history-degrade-control".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            plan_execution_approval: None,
        });
    }

    let graph = control_plane.load_history_graph(HistoryGraphQuery {
        session_id: Some("history-degrade-control".to_string()),
    });
    let first_node_id = graph.nodes[0].node_id.clone();
    let checkout = control_plane
        .checkout_history_node(CheckoutHistoryNodeCommand {
            session_id: Some("history-degrade-control".to_string()),
            node_id: first_node_id.clone(),
            mode: HistoryCheckoutMode::TranscriptAndWorkspace,
            expected_cursor_version: None,
        })
        .expect("degraded checkout should succeed");

    assert!(checkout.degraded);
    assert!(!checkout.workspace_rollback_capable);
    assert!(!checkout.workspace_rollback_applied);
    assert_eq!(
        checkout.degradation_reason.as_deref(),
        Some("workspace_rollback_unsupported")
    );
    assert_eq!(checkout.cursor.mode, HistoryCursorMode::Live);
    let evidence = checkout
        .history_state_evidence
        .as_ref()
        .expect("degraded checkout should still project evidence");
    assert_eq!(evidence.len(), 2);
    assert!(evidence.last().expect("resolved evidence").degraded);

    let runtime_view = control_plane.load_session_runtime_view(SessionRuntimeViewQuery {
        session_id: Some("history-degrade-control".to_string()),
        node_id: Some(first_node_id),
        ..SessionRuntimeViewQuery::default()
    });
    assert_eq!(
        runtime_view.session.history_cursor.checkout_status,
        crate::agent::session::HistoryCheckoutStatus::DegradedToTranscriptOnly
    );
    assert_eq!(runtime_view.session.history_state_evidence.len(), 2);
    assert!(runtime_view
        .history_state_evidence
        .as_ref()
        .and_then(|items| items.last())
        .is_some_and(|evidence| evidence.degraded));

    server.finish();
}
