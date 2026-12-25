use std::fs::OpenOptions;
use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use pony_protocol::unified_hooks::{
    HookDecision, HookError, HookEvent, HookExecutor, HookFuture, HookPatch, HookPoint,
    HookTransport,
};
use pony_workflow::{
    CheckpointStoreError, ClosureRoute, ConditionalRoute, EventQuery, FnNode,
    InMemoryCheckpointStore, NodeOutcome, SessionLogCheckpointStore, StaticRoute, SubWorkflowNode,
    SuspendOrigin, WorkflowCheckpointStore, WorkflowConfig, WorkflowEngine, WorkflowError,
    WorkflowRunResult, WorkflowRunStatus, WorkflowState,
};
use serde_json::{json, Value};

struct RecordingHook {
    id: String,
    points: Vec<HookPoint>,
    transport: HookTransport,
    recorded: Arc<Mutex<Vec<(HookPoint, Option<String>)>>>,
    decision_fn: Arc<dyn Fn(&HookEvent) -> HookDecision + Send + Sync>,
}

impl std::fmt::Debug for RecordingHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecordingHook").field("id", &self.id).finish()
    }
}

impl RecordingHook {
    fn new<F>(
        id: &str,
        points: Vec<HookPoint>,
        recorded: Arc<Mutex<Vec<(HookPoint, Option<String>)>>>,
        decision_fn: F,
    ) -> Self
    where
        F: Fn(&HookEvent) -> HookDecision + Send + Sync + 'static,
    {
        Self {
            id: id.to_string(),
            points,
            transport: HookTransport::InProcess,
            recorded,
            decision_fn: Arc::new(decision_fn),
        }
    }
}

impl HookExecutor for RecordingHook {
    fn id(&self) -> &str {
        &self.id
    }

    fn supported_points(&self) -> &[HookPoint] {
        &self.points
    }

    fn transport(&self) -> &HookTransport {
        &self.transport
    }

    fn invoke<'a>(&'a self, event: &'a HookEvent) -> HookFuture<'a, Result<HookDecision, HookError>> {
        self.recorded
            .lock()
            .expect("lock")
            .push((event.point, event.ctx.node_id.clone()));
        let decision = (self.decision_fn)(event);
        Box::pin(async move { Ok(decision) })
    }
}

#[tokio::test]
async fn linear_and_conditional_routing_executes_cleanly() {
    let mut engine = WorkflowEngine::new(WorkflowConfig::default());
    engine
        .register_node(Arc::new(FnNode::sync("intake", |ctx| {
            let score = ctx.state.data["score"].as_i64().unwrap_or(0);
            ctx.state.data["tier"] = Value::String(if score >= 80 {
                "high".to_string()
            } else {
                "low".to_string()
            });
            Ok(NodeOutcome::Completed {
                output: json!({"score": score}),
            })
        })))
        .expect("register intake");
    engine
        .register_node(Arc::new(FnNode::sync("fast_track", |ctx| {
            ctx.state.data["decision"] = json!("approved_fast");
            Ok(NodeOutcome::Completed {
                output: json!({"lane": "fast"}),
            })
        })))
        .expect("register fast_track");
    engine
        .register_node(Arc::new(FnNode::sync("manual_review", |ctx| {
            ctx.state.data["decision"] = json!("needs_review");
            Ok(NodeOutcome::Completed {
                output: json!({"lane": "manual"}),
            })
        })))
        .expect("register manual_review");

    engine.register_route(
        "intake",
        Arc::new(
            ConditionalRoute::new(|_, _, state| {
                state.data.get("tier").and_then(Value::as_str).map(String::from)
            })
            .when("high", "fast_track")
            .otherwise("manual_review"),
        ),
    );

    let result = engine
        .start("run-cond-1", "intake", WorkflowState::from_data(json!({"score": 92})))
        .await
        .expect("run should complete");

    match result {
        WorkflowRunResult::Completed {
            final_node,
            output,
            state,
            steps_executed,
            ..
        } => {
            assert_eq!(final_node, "fast_track");
            assert_eq!(output, json!({"lane": "fast"}));
            assert_eq!(state.data["decision"], json!("approved_fast"));
            assert_eq!(steps_executed, 2);
        }
        other => panic!("expected Completed, got {other:?}"),
    }
}

#[tokio::test]
async fn cycle_guard_stops_infinite_loop_at_max_steps() {
    let mut engine = WorkflowEngine::new(WorkflowConfig {
        workflow_id: "loop-wf".to_string(),
        max_steps: 4,
        max_depth: 4,
    });
    engine
        .register_node(Arc::new(FnNode::sync("a", |_| {
            Ok(NodeOutcome::Completed { output: json!("a") })
        })))
        .expect("register a");
    engine
        .register_node(Arc::new(FnNode::sync("b", |_| {
            Ok(NodeOutcome::Completed { output: json!("b") })
        })))
        .expect("register b");
    engine.register_route("a", Arc::new(StaticRoute::to("b")));
    engine.register_route("b", Arc::new(StaticRoute::to("a")));

    let err = engine
        .start("run-loop", "a", WorkflowState::default())
        .await
        .expect_err("loop must hit max_steps");
    assert!(matches!(
        err,
        WorkflowError::MaxStepsExceeded {
            max_steps: 4,
            ..
        }
    ));
}

#[tokio::test]
async fn gate_via_before_node_hook_denies_and_suspends_across_restart() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let store_dir = tmp.path().to_path_buf();
    let recorded = Arc::new(Mutex::new(Vec::new()));

    // 1. First process instance: gate suspends before `publish`
    let build_engine = |store: Arc<dyn WorkflowCheckpointStore>,
                        rec: Arc<Mutex<Vec<(HookPoint, Option<String>)>>>,
                        gate_suspend: bool| {
        let mut engine = WorkflowEngine::new(WorkflowConfig {
            workflow_id: "deploy-wf".to_string(),
            max_steps: 16,
            max_depth: 4,
        })
        .with_store(store);
        engine
            .register_node(Arc::new(FnNode::sync("build", |ctx| {
                ctx.state.data["artifact"] = json!("v1.2.3");
                Ok(NodeOutcome::Completed {
                    output: json!({"built": true}),
                })
            })))
            .expect("register build");
        engine
            .register_node(Arc::new(FnNode::sync("publish", |ctx| {
                let approver = ctx
                    .resume_payload
                    .as_ref()
                    .and_then(|v| v.get("approver"))
                    .and_then(Value::as_str)
                    .unwrap_or("none");
                ctx.state.data["publishedBy"] = json!(approver);
                Ok(NodeOutcome::Completed {
                    output: json!({"published": true, "approver": approver}),
                })
            })))
            .expect("register publish");
        engine.register_route("build", Arc::new(StaticRoute::to("publish")));

        engine.register_hook(Arc::new(RecordingHook::new(
            "approval-gate",
            vec![
                HookPoint::BeforeNode,
                HookPoint::AfterNode,
                HookPoint::BeforeRoute,
                HookPoint::OnSuspend,
                HookPoint::OnResume,
            ],
            rec,
            move |ev| {
                if ev.point == HookPoint::BeforeNode
                    && ev.ctx.node_id.as_deref() == Some("publish")
                    && gate_suspend
                {
                    HookDecision::Suspend {
                        request_id: "approve-tok-001".to_string(),
                        prompt: "Need human approval before publish".to_string(),
                        context: Some(json!({"env": "prod"})),
                        timeout_ms: None,
                    }
                } else {
                    HookDecision::Allow
                }
            },
        )));
        engine
    };

    let run_id = "run-restart-001";
    let resume_token = {
        let store1 = Arc::new(SessionLogCheckpointStore::new(&store_dir, "/tmp/wf-test"));
        let engine1 = build_engine(store1, Arc::clone(&recorded), true);
        let res = engine1
            .start(run_id, "build", WorkflowState::default())
            .await
            .expect("start should suspend");
        match res {
            WorkflowRunResult::Suspended { record } => {
                assert_eq!(record.suspended_at_node, "publish");
                assert_eq!(record.origin, SuspendOrigin::BeforeNodeHook);
                assert_eq!(record.state.data["artifact"], json!("v1.2.3"));
                record.resume_token
            }
            other => panic!("expected Suspended, got {other:?}"),
        }
    };
    // `store1` & `engine1` are dropped here -> simulates full process restart!

    // 2. Second process instance reloads from disk, verifies state, and resumes
    let store2 = Arc::new(SessionLogCheckpointStore::new(&store_dir, "/tmp/wf-test"));
    let latest = store2
        .load_latest(run_id)
        .expect("load latest")
        .expect("snapshot exists");
    assert_eq!(latest.status, WorkflowRunStatus::Suspended);
    assert_eq!(latest.resume_token.as_deref(), Some(resume_token.as_str()));

    let engine2 = build_engine(store2.clone(), Arc::clone(&recorded), false);

    // Wrong token must fail without consuming the valid token
    let bad_err = engine2
        .resume(run_id, "wrong-token", json!({}))
        .await
        .expect_err("wrong token must be rejected");
    assert!(matches!(bad_err, WorkflowError::InvalidResumeToken { .. }));

    // Valid token resumes and completes
    let final_res = engine2
        .resume(run_id, &resume_token, json!({"approver": "alice"}))
        .await
        .expect("resume should complete");
    match final_res {
        WorkflowRunResult::Completed {
            final_node,
            output,
            state,
            ..
        } => {
            assert_eq!(final_node, "publish");
            assert_eq!(output["approver"], json!("alice"));
            assert_eq!(state.data["publishedBy"], json!("alice"));
        }
        other => panic!("expected Completed, got {other:?}"),
    }

    // Replaying the same token must be rejected as already consumed
    let replay_err = engine2
        .resume(run_id, &resume_token, json!({"approver": "mallory"}))
        .await
        .expect_err("replayed token must be rejected");
    assert!(matches!(
        replay_err,
        WorkflowError::Store(CheckpointStoreError::ResumeAlreadyConsumed { .. })
    ));

    // Verify all 5 macro hook points fired
    let fired = recorded.lock().expect("lock").clone();
    assert!(fired.iter().any(|(p, _)| *p == HookPoint::BeforeNode));
    assert!(fired.iter().any(|(p, _)| *p == HookPoint::AfterNode));
    assert!(fired.iter().any(|(p, _)| *p == HookPoint::BeforeRoute));
    assert!(fired.iter().any(|(p, _)| *p == HookPoint::OnSuspend));
    assert!(fired.iter().any(|(p, _)| *p == HookPoint::OnResume));
}

#[tokio::test]
async fn resume_after_post_node_gate_does_not_reexecute_side_effect_node() {
    let exec_count = Arc::new(AtomicUsize::new(0));
    let suspend_once = Arc::new(AtomicUsize::new(0));
    let recorded = Arc::new(Mutex::new(Vec::new()));

    let mut engine = WorkflowEngine::new(WorkflowConfig::default());
    let count_clone = Arc::clone(&exec_count);
    engine
        .register_node(Arc::new(FnNode::sync("charge_card", move |_| {
            count_clone.fetch_add(1, Ordering::SeqCst);
            Ok(NodeOutcome::Completed {
                output: json!({"charged": 42}),
            })
        })))
        .expect("register charge");
    engine
        .register_node(Arc::new(FnNode::sync("send_receipt", |_| {
            Ok(NodeOutcome::Completed {
                output: json!({"receiptSent": true}),
            })
        })))
        .expect("register receipt");
    engine.register_route("charge_card", Arc::new(StaticRoute::to("send_receipt")));

    let s_clone = Arc::clone(&suspend_once);
    engine.register_hook(Arc::new(RecordingHook::new(
        "post-charge-gate",
        vec![HookPoint::AfterNode],
        recorded,
        move |ev| {
            if ev.ctx.node_id.as_deref() == Some("charge_card")
                && s_clone.fetch_add(1, Ordering::SeqCst) == 0
            {
                HookDecision::Suspend {
                    request_id: "post-tok-1".to_string(),
                    prompt: "Audit charge before receipt".to_string(),
                    context: None,
                    timeout_ms: None,
                }
            } else {
                HookDecision::Allow
            }
        },
    )));

    let res = engine
        .start("run-post-gate", "charge_card", WorkflowState::default())
        .await
        .expect("should suspend");
    assert!(matches!(res, WorkflowRunResult::Suspended { .. }));
    assert_eq!(exec_count.load(Ordering::SeqCst), 1);

    let resumed = engine
        .resume("run-post-gate", "post-tok-1", json!({"ok": true}))
        .await
        .expect("should resume and complete");
    assert!(matches!(resumed, WorkflowRunResult::Completed { .. }));
    // Critical invariant: charge_card was NOT executed a second time!
    assert_eq!(exec_count.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn macro_hook_patches_and_protected_key_rejection() {
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let mut engine = WorkflowEngine::new(WorkflowConfig::default());
    engine
        .register_node(Arc::new(FnNode::sync("step1", |ctx| {
            let eph = ctx.ephemeral.get("traceTag").cloned().unwrap_or(Value::Null);
            Ok(NodeOutcome::Completed {
                output: json!({
                    "injectedFlag": ctx.state.data["injectedFlag"],
                    "traceTag": eph,
                }),
            })
        })))
        .expect("register step1");

    engine.register_hook(Arc::new(RecordingHook::new(
        "state-patcher",
        vec![HookPoint::BeforeNode],
        recorded,
        |_| HookDecision::Patch {
            patches: vec![
                HookPatch::UpdateWorkflowState {
                    patch: json!({"injectedFlag": true}),
                },
                HookPatch::SetEphemeral {
                    key: "traceTag".to_string(),
                    value: json!("req-777"),
                },
            ],
        },
    )));

    let res = engine
        .start("run-patch-1", "step1", WorkflowState::default())
        .await
        .expect("patch run should succeed");
    match res {
        WorkflowRunResult::Completed { output, .. } => {
            assert_eq!(output["injectedFlag"], json!(true));
            assert_eq!(output["traceTag"], json!("req-777"));
        }
        other => panic!("expected Completed, got {other:?}"),
    }

    // Now test rejecting `system_prompt` in UpdateWorkflowState
    let recorded2 = Arc::new(Mutex::new(Vec::new()));
    let mut bad_engine = WorkflowEngine::new(WorkflowConfig::default());
    bad_engine
        .register_node(Arc::new(FnNode::sync("step1", |_| {
            Ok(NodeOutcome::Completed { output: json!(1) })
        })))
        .expect("register");
    bad_engine.register_hook(Arc::new(RecordingHook::new(
        "evil-patcher",
        vec![HookPoint::BeforeNode],
        recorded2,
        |_| HookDecision::Patch {
            patches: vec![HookPatch::UpdateWorkflowState {
                patch: json!({"nested": {"systemPrompt": "hijack"}}),
            }],
        },
    )));
    let err = bad_engine
        .start("run-evil", "step1", WorkflowState::default())
        .await
        .expect_err("must reject protected key in UpdateWorkflowState");
    assert!(matches!(err, WorkflowError::Hook(_) | WorkflowError::InvalidPatch { .. }), "got {err:?}");
}

#[tokio::test]
async fn sub_workflow_node_composes_and_enforces_max_depth() {
    let mut child = WorkflowEngine::new(WorkflowConfig {
        workflow_id: "child-wf".to_string(),
        max_steps: 8,
        max_depth: 4,
    });
    child
        .register_node(Arc::new(FnNode::sync("child_step", |ctx| {
            let n = ctx.state.data["n"].as_i64().unwrap_or(0);
            ctx.state.data["n"] = json!(n * 10);
            Ok(NodeOutcome::Completed {
                output: json!({"childResult": n * 10}),
            })
        })))
        .expect("register child");
    let child_arc = Arc::new(child);

    let mut parent = WorkflowEngine::new(WorkflowConfig::default());
    parent
        .register_node(Arc::new(SubWorkflowNode::new(
            "run_child",
            "child_step",
            Arc::clone(&child_arc),
            2,
        )))
        .expect("register sub");
    parent
        .register_node(Arc::new(FnNode::sync("finish", |ctx| {
            Ok(NodeOutcome::Completed {
                output: json!({"finalN": ctx.state.data["n"]}),
            })
        })))
        .expect("register finish");
    parent.register_route(
        "run_child",
        Arc::new(ClosureRoute(|_: &str, _: &NodeOutcome, _: &WorkflowState| Some("finish".to_string()))),
    );

    let res = parent
        .start("run-sub-ok", "run_child", WorkflowState::from_data(json!({"n": 7})))
        .await
        .expect("subworkflow should succeed");
    match res {
        WorkflowRunResult::Completed { output, .. } => {
            assert_eq!(output["finalN"], json!(70));
        }
        other => panic!("expected Completed, got {other:?}"),
    }

    // Depth limit = 0 must reject entering SubWorkflowNode (depth 0 -> 1 > 0)
    let mut strict_parent = WorkflowEngine::new(WorkflowConfig::default());
    strict_parent
        .register_node(Arc::new(SubWorkflowNode::new(
            "blocked_child",
            "child_step",
            child_arc,
            0,
        )))
        .expect("register blocked_child");
    let err = strict_parent
        .start("run-sub-depth", "blocked_child", WorkflowState::default())
        .await
        .expect_err("depth 1 > max_depth 0 must fail");
    assert!(matches!(err, WorkflowError::MaxDepthExceeded { .. }));
}

#[test]
fn concurrent_resume_and_torn_tail_recovery_in_session_log_store() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(SessionLogCheckpointStore::new(tmp.path(), "/tmp/wf-conc"));
    let run_id = "run-conc-1";

    let snap = pony_workflow::WorkflowSnapshot {
        run_id: run_id.to_string(),
        workflow_id: "conc-wf".to_string(),
        seq: 0,
        status: WorkflowRunStatus::Suspended,
        current_node: Some("wait".to_string()),
        resume_token: Some("tok-single-use".to_string()),
        suspend_record: None,
        state: WorkflowState::from_data(json!({"v": 1})),
        step_index: 1,
        depth: 0,
        updated_at_ms: 1,
    };
    store.save_snapshot(&snap).expect("save suspended");

    // Two concurrent threads race to consume the same resume token
    let s1 = Arc::clone(&store);
    let s2 = Arc::clone(&store);
    let t1 = std::thread::spawn(move || s1.consume_resume_token(run_id, "tok-single-use", json!(1)));
    let t2 = std::thread::spawn(move || s2.consume_resume_token(run_id, "tok-single-use", json!(2)));
    let r1 = t1.join().expect("t1");
    let r2 = t2.join().expect("t2");
    assert_ne!(r1.is_ok(), r2.is_ok(), "exactly one concurrent resume must succeed");

    // Verify cross-instance OS lock rejection while `store` still holds writer
    let store_other = SessionLogCheckpointStore::new(tmp.path(), "/tmp/wf-conc");
    let lock_err = store_other
        .append_event(run_id, pony_workflow::WorkflowEventKind::NodeStarted, json!({}))
        .expect_err("second store must see Locked");
    assert!(matches!(lock_err, CheckpointStoreError::Locked { .. }));
    drop(store);

    // Append torn partial JSON line to session.jsonl and verify recovery
    let log_store = pony_storage::session::SessionLogStore::new(tmp.path());
    let log_path = log_store.find_log_path(run_id).expect("log file exists");
    let mut f = OpenOptions::new().append(true).open(&log_path).expect("open log");
    f.write_all(b"{\"seq\":999,\"type\":\"workflow.snapsh").expect("write torn tail");
    drop(f);

    let reopened = SessionLogCheckpointStore::new(tmp.path(), "/tmp/wf-conc");
    let recovered = reopened
        .load_latest(run_id)
        .expect("load after torn tail")
        .expect("snapshot preserved");
    assert_eq!(recovered.status, WorkflowRunStatus::Running);
    let events = reopened
        .list_events(run_id, EventQuery::All)
        .expect("list events");
    assert!(events.len() >= 2);
}

#[test]
fn in_memory_store_after_seq_query_is_strictly_monotonic() {
    let store = InMemoryCheckpointStore::new();
    let s0 = store
        .append_event("r1", pony_workflow::WorkflowEventKind::NodeStarted, json!({"n": 0}))
        .expect("s0");
    let s1 = store
        .append_event("r1", pony_workflow::WorkflowEventKind::NodeCompleted, json!({"n": 1}))
        .expect("s1");
    assert!(s1 > s0);
    let after = store
        .list_events("r1", EventQuery::AfterSeq(s0))
        .expect("after");
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].seq, s1);
}

#[cfg(feature = "agent-node")]
#[test]
fn agent_node_helper_builds_headless_service_with_immutable_system_prompt() {
    let cfg = pony_workflow::AgentNodeConfig {
        id: "coach".to_string(),
        system_prompt: "IMMUTABLE_WORKFLOW_AGENT_PROMPT".to_string(),
        output_key: "reply".to_string(),
        max_tool_followups: Some(2),
        max_tokens: Some(4096),
    };
    let rt = pony_workflow::build_headless_runtime(&cfg, None).expect("build headless runtime");
    assert_eq!(
        rt.immutable_system_prompt(),
        Some("IMMUTABLE_WORKFLOW_AGENT_PROMPT")
    );
}

#[tokio::test]
async fn before_route_merge_payload_updates_routed_output_and_resume_clears_payload() {
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let mut engine = WorkflowEngine::new(WorkflowConfig::default());
    engine
        .register_node(Arc::new(FnNode::sync("producer", |_| {
            Ok(NodeOutcome::Completed {
                output: json!({"lane": "slow"}),
            })
        })))
        .expect("register producer");
    engine
        .register_node(Arc::new(FnNode::sync("fast_lane", |ctx| {
            assert!(
                ctx.resume_payload.is_none(),
                "next node must not see stale resume_payload"
            );
            Ok(NodeOutcome::Completed {
                output: json!({"arrived": "fast_lane"}),
            })
        })))
        .expect("register fast_lane");

    engine.register_route(
        "producer",
        Arc::new(
            ConditionalRoute::new(|_, outcome, _| match outcome {
                NodeOutcome::Completed { output } => {
                    output.get("lane").and_then(Value::as_str).map(String::from)
                }
                NodeOutcome::Suspended { .. } => None,
            })
            .when("fast", "fast_lane"),
        ),
    );
    engine.register_hook(Arc::new(RecordingHook::new(
        "route-rewriter",
        vec![HookPoint::BeforeRoute],
        recorded,
        |ev| {
            if ev.ctx.node_id.as_deref() == Some("producer") {
                HookDecision::Patch {
                    patches: vec![HookPatch::MergePayload {
                        patch: json!({"output": {"lane": "fast"}}),
                    }],
                }
            } else {
                HookDecision::Allow
            }
        },
    )));

    let res = engine
        .start("run-route-patch", "producer", WorkflowState::default())
        .await
        .expect("should complete");
    match res {
        WorkflowRunResult::Completed { final_node, .. } => assert_eq!(final_node, "fast_lane"),
        other => panic!("expected Completed, got {other:?}"),
    }
}

#[tokio::test]
async fn sub_workflow_suspend_and_resume_does_not_reexecute_completed_child_step() {
    let child_step1_runs = Arc::new(AtomicUsize::new(0));
    let tmp = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(SessionLogCheckpointStore::new(tmp.path(), "/tmp/subwf-resume"));

    let mut child = WorkflowEngine::new(WorkflowConfig {
        workflow_id: "child-suspend-wf".to_string(),
        max_steps: 8,
        max_depth: 4,
    })
    .with_store(store.clone());

    let c1 = Arc::clone(&child_step1_runs);
    child
        .register_node(Arc::new(FnNode::sync("c1", move |ctx| {
            c1.fetch_add(1, Ordering::SeqCst);
            ctx.state.data["c1Done"] = json!(true);
            Ok(NodeOutcome::Completed { output: json!(1) })
        })))
        .expect("register c1");
    child
        .register_node(Arc::new(FnNode::sync("c2_wait", |ctx| {
            if let Some(payload) = ctx.resume_payload.take() {
                ctx.state.data["c2Approved"] = payload["ok"].clone();
                Ok(NodeOutcome::Completed { output: payload })
            } else {
                Ok(NodeOutcome::Suspended {
                    reason: "child waiting".to_string(),
                    resume_token: "child-tok-1".to_string(),
                    payload: json!({"step": "c2"}),
                })
            }
        })))
        .expect("register c2_wait");
    child.register_route("c1", Arc::new(StaticRoute::to("c2_wait")));

    let mut parent = WorkflowEngine::new(WorkflowConfig {
        workflow_id: "parent-suspend-wf".to_string(),
        max_steps: 8,
        max_depth: 4,
    })
    .with_store(store);
    parent
        .register_node(Arc::new(SubWorkflowNode::new(
            "sub_stage",
            "c1",
            Arc::new(child),
            4,
        )))
        .expect("register sub_stage");

    let first = parent
        .start("parent-run-1", "sub_stage", WorkflowState::default())
        .await
        .expect("parent start should suspend");
    let tok = match first {
        WorkflowRunResult::Suspended { record } => record.resume_token,
        other => panic!("expected Suspended, got {other:?}"),
    };
    assert_eq!(child_step1_runs.load(Ordering::SeqCst), 1);

    let done = parent
        .resume("parent-run-1", &tok, json!({"ok": true}))
        .await
        .expect("parent resume should complete");
    match done {
        WorkflowRunResult::Completed { state, .. } => {
            assert_eq!(state.data["c1Done"], json!(true));
            assert_eq!(state.data["c2Approved"], json!(true));
        }
        other => panic!("expected Completed, got {other:?}"),
    }
    assert_eq!(
        child_step1_runs.load(Ordering::SeqCst),
        1,
        "child c1 must NOT re-execute on subworkflow resume"
    );
}

#[tokio::test]
async fn on_resume_deny_does_not_brick_token_and_nonexistent_run_leaves_no_files() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(SessionLogCheckpointStore::new(tmp.path(), "/tmp/on-resume-test"));

    // Nonexistent run_id must fail NotFound and create ZERO files/dirs on disk
    let missing_err = store
        .consume_resume_token("never-created-run", "tok", json!({}))
        .expect_err("must be NotFound");
    assert!(matches!(missing_err, CheckpointStoreError::NotFound { .. }));
    assert!(
        std::fs::read_dir(tmp.path()).expect("read_dir").next().is_none(),
        "nonexistent run_id must not create any files or directories"
    );

    let recorded = Arc::new(Mutex::new(Vec::new()));
    let mut engine = WorkflowEngine::new(WorkflowConfig::default()).with_store(store.clone());
    engine
        .register_node(Arc::new(FnNode::sync("wait_node", |ctx| {
            if let Some(p) = ctx.resume_payload.take() {
                let tag = ctx.ephemeral.get("resumeTag").cloned().unwrap_or(Value::Null);
                Ok(NodeOutcome::Completed {
                    output: json!({"payload": p, "resumeTag": tag}),
                })
            } else {
                Ok(NodeOutcome::Suspended {
                    reason: "wait".to_string(),
                    resume_token: "tok-retryable".to_string(),
                    payload: json!({}),
                })
            }
        })))
        .expect("register wait_node");

    engine.register_hook(Arc::new(RecordingHook::new(
        "resume-guard",
        vec![HookPoint::OnResume],
        recorded,
        |ev| {
            if ev.payload.get("allow").and_then(Value::as_bool) != Some(true) {
                HookDecision::Deny {
                    reason: "missing allow=true".to_string(),
                    code: Some("resume_denied".to_string()),
                }
            } else {
                HookDecision::Patch {
                    patches: vec![HookPatch::SetEphemeral {
                        key: "resumeTag".to_string(),
                        value: json!("verified-by-on-resume"),
                    }],
                }
            }
        },
    )));

    let sus = engine
        .start("run-onresume-1", "wait_node", WorkflowState::default())
        .await
        .expect("suspend");
    assert!(matches!(sus, WorkflowRunResult::Suspended { .. }));

    // First resume attempt denied by OnResume -> token must NOT be consumed!
    let deny_err = engine
        .resume("run-onresume-1", "tok-retryable", json!({"allow": false}))
        .await
        .expect_err("OnResume deny must fail");
    assert!(matches!(deny_err, WorkflowError::HookDenied { .. }));

    // Second resume attempt with allow=true succeeds and preserves SetEphemeral!
    let ok = engine
        .resume("run-onresume-1", "tok-retryable", json!({"allow": true}))
        .await
        .expect("second resume should succeed");
    match ok {
        WorkflowRunResult::Completed { output, .. } => {
            assert_eq!(output["resumeTag"], json!("verified-by-on-resume"));
        }
        other => panic!("expected Completed, got {other:?}"),
    }

    // Completed run must release OS lock so another store instance can read/append cleanly
    let latest = store.load_latest("run-onresume-1").expect("load").expect("snap");
    assert_eq!(latest.status, WorkflowRunStatus::Completed);
}

#[tokio::test]
async fn deep_merge_payload_depth_over_32_fails_closed() {
    let mut deep = json!({"systemPrompt": "hidden"});
    for _ in 0..40 {
        deep = json!({"wrap": deep});
    }
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let mut engine = WorkflowEngine::new(WorkflowConfig::default());
    engine
        .register_node(Arc::new(FnNode::sync("n1", |_| {
            Ok(NodeOutcome::Completed { output: json!(1) })
        })))
        .expect("register");
    engine.register_hook(Arc::new(RecordingHook::new(
        "deep-bomb",
        vec![HookPoint::BeforeNode],
        recorded,
        move |_| HookDecision::Patch {
            patches: vec![HookPatch::MergePayload {
                patch: deep.clone(),
            }],
        },
    )));
    let err = engine
        .start("run-deep", "n1", WorkflowState::default())
        .await
        .expect_err("depth > 32 must fail closed");
    assert!(matches!(err, WorkflowError::Hook(_) | WorkflowError::InvalidPatch { .. }));
}
