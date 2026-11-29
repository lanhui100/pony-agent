use super::super::*;
use super::*;

/// T7 收据：goal 续轮/推进的**授权继承策略**（fail-closed 判据本身可测）。
///
/// 说明（已知未覆盖项，交付说明中登记）：策略函数被私有地接在
/// `execute_graph_run_stream` / `advance_graph_run` 的续轮循环内，集成层要驱动真实续轮需要
/// 私有 mock provider，故此处只钉住"映射规则"，接线部分由代码审查覆盖。
#[test]
fn continuation_authorization_mode_inherits_known_modes_and_falls_back_to_read_only() {
    assert_eq!(
        continuation_tool_authorization_mode(Some("read_only")),
        "read_only"
    );
    assert_eq!(
        continuation_tool_authorization_mode(Some("workspace_write")),
        "workspace_write"
    );
    assert_eq!(
        continuation_tool_authorization_mode(Some("full_access")),
        "full_access"
    );

    // fail-closed 判据：缺失 / 空串 / 未知值 / 大小写变体一律回落最严 read_only，
    // 绝不允许"因为认不出来所以放行"。
    for fallback in [
        None,
        Some(""),
        Some("   "),
        Some("garbage"),
        Some("allow_all"),
        Some("READ_ONLY"),
        Some("Full_Access"),
    ] {
        assert_eq!(
            continuation_tool_authorization_mode(fallback),
            "read_only",
            "非法或缺失的授权模式必须保守回落 read_only，实际 {fallback:?}"
        );
    }
}

#[test]
fn retrieved_context_queries_flow_through_control_plane() {
    let (control_plane, server, _rt_guard) =
        build_test_control_plane(vec![json_completion("retrieved")]);

    {
        let runtime = control_plane
            .runtime
            .write()
            .expect("runtime lock poisoned");
        let _ = runtime.run_turn(TurnInput {
            message: "请记住这个项目优先推进 PA-018。".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("session-retrieved".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            plan_execution_approval: None,
        });
    }

    let retrieved = control_plane.load_retrieved_context(RetrievedContextQuery {
        session_id: Some("session-retrieved".to_string()),
        ..RetrievedContextQuery::default()
    });

    assert_eq!(
        retrieved.session_context.conversation_id,
        "session-retrieved"
    );
    assert_eq!(retrieved.long_term_memory.status, "available");
    assert!(retrieved
        .long_term_memory
        .entries
        .iter()
        .any(|entry| entry.kind == "user_memory.explicit_note"));
    server.finish();
}

#[test]
fn non_resumable_recovery_checkpoint_still_exposes_replayable_contract() {
    let checkpoint =
        HostControlPlane::execution_checkpoint_from_graph_run_checkpoint(GraphRunCheckpoint {
            contract_version: "graph/v1".to_string(),
            run_id: "run-replay-only".to_string(),
            goal: "replay only".to_string(),
            session_id: Some("replay-only-session".to_string()),
            phase: GraphRunPhase::Running,
            active_turn_id: Some("turn-running".to_string()),
            last_completed_turn_id: Some("turn-prev".to_string()),
            stop_reason: None,
            steps: Vec::new(),
            last_decision: None,
            last_handoff: None,
            resume_count: 0,
            control_boundary_evidence: Vec::new(),
            resumable: false,
            created_at_ms: 1000,
            updated_at_ms: 1200,
        });

    assert_eq!(checkpoint.checkpoint_kind, "recovery");
    assert_eq!(checkpoint.recovery_mode, "replay_required");
    assert!(!checkpoint.resumable);
    assert!(checkpoint.replayable);
}

#[test]
fn submission_plan_prefers_checkpoint_projection_when_available() {
    let (control_plane, server, _rt_guard) = build_test_control_plane(vec![]);

    let run = {
        let runtime = control_plane
            .runtime
            .write()
            .expect("runtime lock poisoned");
        runtime.start_graph_run("run-plan-recovery", "plan recovery", Some("plan-recovery"))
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
                "run-plan-recovery",
                "turn-plan-recovery-1",
                Some("plan-recovery"),
            )
            .expect("graph run should enter running");
    }

    control_plane.execution_control.register_turn(
        "turn-plan-recovery-1",
        Some("plan-recovery"),
        Some("run-plan-recovery"),
    );

    {
        let mut graph_runs = control_plane
            .graph_runs
            .lock()
            .expect("graph run lock poisoned");
        control_plane
            .graph_runner
            .apply_turn_result(
                &mut graph_runs,
                "run-plan-recovery",
                GraphTurnHandoff {
                    contract_version: "graph/v1".to_string(),
                    turn_id: Some("turn-plan-recovery-1".to_string()),
                    session_id: Some("plan-recovery".to_string()),
                    turn_phase: "ready".to_string(),
                    checkpoint_status: Some("completed".to_string()),
                    checkpoint_phase: Some("ready".to_string()),
                    user_message: "resume me".to_string(),
                    assistant_message: "checkpoint ready".to_string(),
                    session_summary: "plan recovery summary".to_string(),
                    conversation_id: "plan-recovery".to_string(),
                    session_turn_count: 1,
                    run_id: Some("run-plan-recovery".to_string()),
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
        .update("turn-plan-recovery-1", |checkpoint| {
            checkpoint.status = "completed".to_string();
            checkpoint.phase = "ready".to_string();
        });

    let plan = control_plane.resolve_graph_run_submission_plan(GraphRunSubmissionPlanQuery {
        session_id: Some("plan-recovery".to_string()),
        node_id: None,
        run_id: None,
    });

    assert_eq!(plan.command, "continue_graph_run_stream");
    assert_eq!(plan.run_id.as_deref(), Some("run-plan-recovery"));
    assert_eq!(plan.source, "graph_run_reconciled");
    assert_eq!(plan.canonical_phase, "ready");
    assert_eq!(
        plan.hook_envelope
            .as_ref()
            .and_then(|envelope| envelope.checkpoint_kind.as_deref()),
        Some("recovery")
    );
    assert_eq!(
        plan.hook_envelope
            .as_ref()
            .and_then(|envelope| envelope.recovery_mode.as_deref()),
        Some("persisted_effect")
    );

    server.finish();
}

#[test]
fn lifecycle_boundary_checkpoint_does_not_override_default_submission_plan() {
    let (control_plane, server, _rt_guard) =
        build_test_control_plane(vec![json_completion("lifecycle boundary completed")]);

    {
        let runtime = control_plane
            .runtime
            .write()
            .expect("runtime lock poisoned");
        let _ = runtime.run_turn(TurnInput {
            message: "完成一个普通 turn".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("plan-lifecycle-boundary".to_string()),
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
            session_id: Some("plan-lifecycle-boundary".to_string()),
        })
        .expect("completed session should expose lifecycle boundary checkpoint");
    assert_eq!(checkpoint.checkpoint_kind, "lifecycle_boundary");
    assert!(checkpoint.submission_command.is_none());

    let plan = control_plane.resolve_graph_run_submission_plan(GraphRunSubmissionPlanQuery {
        session_id: Some("plan-lifecycle-boundary".to_string()),
        node_id: None,
        run_id: None,
    });

    assert_eq!(plan.command, "start_graph_run_stream");
    assert_eq!(plan.run_id, None);
    assert_eq!(plan.source, "default");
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
fn lifecycle_boundary_checkpoint_keeps_replay_required_when_latest_node_has_no_memory_write_evidence(
) {
    let (control_plane, server, _rt_guard) = build_test_control_plane(vec![
        json_completion("我会记住这条信息。"),
        json_completion("好的，我继续推进。"),
    ]);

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
            session_id: Some("checkpoint-memory-evidence-stale".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            plan_execution_approval: None,
        });
        let _ = runtime.run_turn(TurnInput {
            message: "继续检查 control_plane 的恢复判定。".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("checkpoint-memory-evidence-stale".to_string()),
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
            session_id: Some("checkpoint-memory-evidence-stale".to_string()),
        })
        .expect("completed session should expose lifecycle boundary checkpoint");
    assert_eq!(checkpoint.checkpoint_kind, "lifecycle_boundary");
    assert_eq!(checkpoint.recovery_mode, "replay_required");
    assert!(!checkpoint.replayable);
    assert!(checkpoint.persisted_effect_evidence.is_empty());

    let runtime_view = control_plane.load_session_runtime_view(SessionRuntimeViewQuery {
        session_id: Some("checkpoint-memory-evidence-stale".to_string()),
        ..SessionRuntimeViewQuery::default()
    });
    assert!(!runtime_view.session.memory_write_evidence.is_empty());
    let projected = runtime_view
        .checkpoint
        .expect("runtime view should expose lifecycle boundary checkpoint");
    assert_eq!(projected.recovery_mode, "replay_required");
    assert!(projected.persisted_effect_evidence.is_empty());

    server.finish();
}

#[test]
fn file_backed_reload_restores_lifecycle_boundary_projection() {
    let path = temp_sessions_path();
    let backend = Box::new(crate::agent::session::FileSessionBackend::new(path.clone()));
    let mut sessions = SessionStore::with_backend(backend);

    sessions.record_turn_trace(
        Some("reload-lifecycle-boundary"),
        TurnTraceRecord {
            turn_id: "turn-reload-lifecycle-boundary".to_string(),
            session_id: Some("reload-lifecycle-boundary".to_string()),
            event_id: Some("turn-reload-lifecycle-boundary:9".to_string()),
            event_type: Some("turn.completed".to_string()),
            event_version: Some("turn-event-v1".to_string()),
            sequence: Some(9),
            emitted_at_ms: Some(9009),
            title: "reload lifecycle boundary".to_string(),
            phase: "completed".to_string(),
            trace_steps: vec![crate::agent::telemetry::TurnTraceStep {
                id: "step-return".to_string(),
                label: "Return result".to_string(),
                state: "completed".to_string(),
            }],
            trace_timeline: vec![
                crate::agent::session::TraceTimelineEntry {
                    id: "return-1".to_string(),
                    kind: "return".to_string(),
                    label: "RETURN RESULT".to_string(),
                    state: "completed".to_string(),
                    sequence: 1,
                    text: Some("assistant result synthesized".to_string()),
                    output_tokens: Some(13),
                    total_tokens: Some(21),
                    turn_duration_ms: Some(400),
                    ..crate::agent::session::TraceTimelineEntry::default()
                },
                crate::agent::session::TraceTimelineEntry {
                    id: "checkpoint-2".to_string(),
                    kind: "checkpoint_persist".to_string(),
                    label: "PERSIST CHECKPOINT".to_string(),
                    state: "completed".to_string(),
                    sequence: 2,
                    output_tokens: Some(13),
                    total_tokens: Some(21),
                    turn_duration_ms: Some(401),
                    ..crate::agent::session::TraceTimelineEntry::default()
                },
            ],
            session_summary: Some("checkpoint boundary available after reload".to_string()),
            ..TurnTraceRecord::default()
        },
    );

    let reloaded_sessions = SessionStore::with_backend(Box::new(
        crate::agent::session::FileSessionBackend::new(path.clone()),
    ));
    let runtime = AgentRuntime::with_dependencies(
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
    let control_plane = HostControlPlane::with_runtime(runtime);

    let checkpoint = control_plane
        .load_execution_checkpoint(ExecutionCheckpointQuery {
            turn_id: None,
            session_id: Some("reload-lifecycle-boundary".to_string()),
        })
        .expect("reloaded trace should project lifecycle boundary checkpoint");
    assert_eq!(checkpoint.checkpoint_kind, "lifecycle_boundary");
    assert_eq!(checkpoint.recovery_mode, "replay_required");
    assert_eq!(checkpoint.phase, "checkpointing");
    assert_eq!(checkpoint.projected_runtime_phase, "connecting");
    assert!(!checkpoint.resumable);
    assert!(!checkpoint.replayable);
    assert!(checkpoint.submission_command.is_none());

    let runtime_view = control_plane.load_session_runtime_view(SessionRuntimeViewQuery {
        session_id: Some("reload-lifecycle-boundary".to_string()),
        ..SessionRuntimeViewQuery::default()
    });
    let projected = runtime_view
        .checkpoint
        .expect("runtime view should expose lifecycle boundary after reload");
    assert_eq!(projected.checkpoint_kind, "lifecycle_boundary");
    assert_eq!(projected.phase, "checkpointing");
    assert_eq!(projected.projected_runtime_phase, "connecting");
    let submission_plan = runtime_view
        .submission_plan
        .expect("runtime view should expose submission plan after reload");
    assert_eq!(submission_plan.command, "start_graph_run_stream");
    assert_eq!(submission_plan.run_id, None);
    assert_eq!(submission_plan.source, "default");

    let _ = fs::remove_file(path);
}

#[test]
fn list_capabilities_exposes_builtin_tools_through_unified_registry() {
    let _cp_lock = control_plane_test_lock();
    let control_plane = HostControlPlane::with_runtime(AgentRuntimeBuilder::new().session_store(SessionStore::memory_only()).build());

    let sources = control_plane.list_capability_sources();
    assert!(sources
        .iter()
        .any(|source| source.source_id == "builtin-tools"));

    let capabilities = control_plane.list_capabilities(CapabilityListQuery {
        source_id: Some("builtin-tools".to_string()),
        kind: Some("tool".to_string()),
    });
    assert!(!capabilities.is_empty());
    assert!(capabilities
        .iter()
        .any(|capability| capability.capability_id == "builtin:time_now"));
}

#[test]
fn model_dimension_key_keeps_same_model_names_separate_across_providers() {
    let openai_trace = crate::agent::session::TurnTraceRecord {
        provider_name: Some("openai".to_string()),
        provider_model: Some("gpt-5".to_string()),
        hook_trace_records: vec![crate::agent::hooks::HookTraceRecord {
            hook_name: "audit.observe".to_string(),
            hook_class: crate::agent::hooks::HookClass::Observe,
            hook_point: crate::agent::hooks::TurnHookPoint::ModelCallStart,
            hook_order: 1,
            result_kind: crate::agent::hooks::HookResultKind::Observe,
            structured_result: crate::agent::hooks::HookStructuredResult::Observe {
                summary: "hook observed lifecycle boundary without mutation".to_string(),
            },
            blocked: false,
            elapsed_ms: 1,
            input_summary: Some("openai".to_string()),
            persistence_evidence_ref: None,
            summary: "observe hook summary".to_string(),
        }],
        ..crate::agent::session::TurnTraceRecord::default()
    };
    let anthropic_trace = crate::agent::session::TurnTraceRecord {
        provider_name: Some("anthropic".to_string()),
        provider_model: Some("gpt-5".to_string()),
        hook_trace_records: vec![crate::agent::hooks::HookTraceRecord {
            hook_name: "guard.input".to_string(),
            hook_class: crate::agent::hooks::HookClass::Guard,
            hook_point: crate::agent::hooks::TurnHookPoint::ContextBuildStart,
            hook_order: 1,
            result_kind: crate::agent::hooks::HookResultKind::Allow,
            structured_result: crate::agent::hooks::HookStructuredResult::Allow {
                summary: "guard allowed runtime to continue".to_string(),
            },
            blocked: false,
            elapsed_ms: 1,
            input_summary: Some("anthropic".to_string()),
            persistence_evidence_ref: None,
            summary: "guard hook summary".to_string(),
        }],
        ..crate::agent::session::TurnTraceRecord::default()
    };

    let (openai_key, openai_label) = model_dimension_key_and_label(&openai_trace);
    let (anthropic_key, anthropic_label) = model_dimension_key_and_label(&anthropic_trace);

    assert_eq!(openai_key, "openai/gpt-5");
    assert_eq!(openai_label, "openai/gpt-5");
    assert_eq!(anthropic_key, "anthropic/gpt-5");
    assert_eq!(anthropic_label, "anthropic/gpt-5");
    assert_ne!(openai_key, anthropic_key);
}

/// Plan 模式控制面：进入 → 提交方案 → 审核批准 → 退出（ADR 2026-11-27）。
///
/// 旧用例覆盖的是「create/merge/complete_step/replace」步骤机；步骤进度已归 TodoWrite，
/// 这里改为覆盖模式四动作，并锁住「批准后写权限解锁、继续规划保持锁定」两条语义。
#[test]
fn plan_mode_control_plane_surface_toggles_and_reviews_the_submitted_plan() {
    let _cp_lock = control_plane_test_lock();
    let control_plane = HostControlPlaneBuilder::new()
        .runtime(
            AgentRuntimeBuilder::new()
                .session_store(SessionStore::memory_only())
                .build(),
        )
        .build();
    // 每例唯一会话 id：`plan_mode` 是**进程级注册表 + 持久 sidecar**，固定 id 会让
    // 同一进程内其它用例/上一次运行留下的 `plan` 正文污染首断言（"初始无方案"）。
    let session = format!("session-plan-mode-surface-{}", uuid::Uuid::new_v4());
    let session = session.as_str();

    // 1. 初始未激活。
    let initial = control_plane.plan_mode_get(session);
    assert_eq!(initial["active"].as_bool(), Some(false));
    assert!(initial["plan"].is_null());

    // 2. 进入（写 pending，未 commit 前 active 已按用户意图回答）。
    let entered = control_plane.plan_mode_set(session, pony_tools::plan_mode::ModeToggle::Enter).expect("enter");
    assert_eq!(entered["active"].as_bool(), Some(true));
    assert_eq!(entered["committedActive"].as_bool(), Some(false));

    // 3. commit 后正式生效。
    let committed = control_plane.plan_mode_commit(session);
    assert_eq!(committed["committedActive"].as_bool(), Some(true));
    assert!(committed["pending"].is_null());

    // 4. 无方案时审核必须 fail-closed（不许空批准解锁写权限）。
    let no_plan = control_plane
        .plan_mode_review(session, pony_tools::plan_mode::PlanReviewDecision::Approve)
        .expect_err("没有提交方案时不得批准");
    assert!(no_plan.starts_with("plan_review_no_plan:"), "{no_plan}");

    // 5. 模型提交方案（ExitPlanMode handler 的落点）。
    pony_tools::plan_mode::submit_plan(session, "# 方案\n- 步骤");
    let submitted = control_plane.plan_mode_get(session);
    assert_eq!(submitted["plan"].as_str(), Some("# 方案\n- 步骤"));
    assert_eq!(submitted["planApproved"].as_bool(), Some(false));

    // 6. 批准 → 退出模式并标记方案已批准。
    let approved = control_plane
        .plan_mode_review(session, pony_tools::plan_mode::PlanReviewDecision::Approve)
        .expect("approve");
    assert_eq!(approved["active"].as_bool(), Some(false));
    assert_eq!(approved["planApproved"].as_bool(), Some(true));

    // 7. 空会话作用域一律 fail-closed（否则状态会落到空键上无法回读）。
    assert!(control_plane.plan_mode_set("  ", pony_tools::plan_mode::ModeToggle::Enter).is_err());
    assert!(control_plane.plan_mode_review("  ", pony_tools::plan_mode::PlanReviewDecision::Approve).is_err());
}

/// 「继续规划」必须保持模式激活且方案仍未批准（默认不放大权限）。
#[test]
fn plan_mode_review_keep_planning_keeps_the_mode_active() {
    let _cp_lock = control_plane_test_lock();
    let control_plane = HostControlPlaneBuilder::new()
        .runtime(
            AgentRuntimeBuilder::new()
                .session_store(SessionStore::memory_only())
                .build(),
        )
        .build();
    // 同上：固定 id 会读到 sidecar 里上一轮残留的 `plan`，导致 KeepPlanning 断言不稳。
    let session = format!("session-plan-mode-keep-{}", uuid::Uuid::new_v4());
    let session = session.as_str();
    control_plane.plan_mode_set(session, pony_tools::plan_mode::ModeToggle::Enter).expect("enter");
    control_plane.plan_mode_commit(session);
    pony_tools::plan_mode::submit_plan(session, "# 方案");

    let kept = control_plane
        .plan_mode_review(session, pony_tools::plan_mode::PlanReviewDecision::KeepPlanning)
        .expect("keep planning");
    assert_eq!(kept["active"].as_bool(), Some(true));
    assert_eq!(kept["planApproved"].as_bool(), Some(false));
}

#[test]
fn test_wave1_auto_continue_bounded_by_goal_and_limit() {
    let _lock = crate::agent::goal::test_support::lock();
    let _store = crate::agent::goal::test_support::TempGoalStore::install("auto-continue");
    let rt_guard = crate::agent::runtime_helper::TestRuntimeGuard::new();
    let session_id = "test-session-auto-continue";

    // Create armed goal with max 3 rounds
    let created = crate::agent::goal::create_goal(crate::agent::goal::CreateGoalArgs {
        session_id: Some(session_id.to_string()),
        objective: "自动续行测试目标".to_string(),
        max_goal_rounds: Some(3),
    })
    .expect("create_goal")
    .goal;
    assert_eq!(created.rounds_started, 0);

    let active = crate::agent::goal::active_goal_for_session(session_id);
    assert!(active.is_some());

    // Verify advance_goal_round increments rounds_started up to max_goal_rounds
    let r1 = crate::agent::goal::advance_goal_round(&created.id).expect("round 1");
    assert_eq!(r1.rounds_started, 1);
    let r2 = crate::agent::goal::advance_goal_round(&created.id).expect("round 2");
    assert_eq!(r2.rounds_started, 2);
    let r3 = crate::agent::goal::advance_goal_round(&created.id).expect("round 3");
    assert_eq!(r3.rounds_started, 3);

    let active_at_limit = crate::agent::goal::active_goal_for_session(session_id).unwrap();
    assert!(active_at_limit.rounds_started >= active_at_limit.max_goal_rounds);

    drop(rt_guard);
}
