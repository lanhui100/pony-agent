//! Stage 3（缺口 2）分布式集成测试：双实例共享 PostgreSQL 检查点存储 + Redis 取消协调器。

#![cfg(feature = "remote-storage")]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use pony_storage::remote_storage::InMemoryRedisExecutor;
use pony_workflow::{
    CheckpointStoreError, EventQuery, FnNode, InMemoryWorkflowPostgresExecutor, NodeOutcome,
    PostgresWorkflowCheckpointStore, RedisCancellationCoordinator, StaticRoute, WorkflowConfig,
    WorkflowCheckpointStore, WorkflowEngine, WorkflowError, WorkflowEventKind, WorkflowRunResult,
    WorkflowRunStatus, WorkflowState,
};
use serde_json::json;

fn build_distributed_engine(
    pg: Arc<PostgresWorkflowCheckpointStore>,
    redis_cancel: Arc<RedisCancellationCoordinator>,
    exec_counter: Arc<AtomicUsize>,
) -> WorkflowEngine {
    let mut engine = WorkflowEngine::new(WorkflowConfig {
        workflow_id: "dist-wf".to_string(),
        ..WorkflowConfig::default()
    })
    .with_store(pg)
    .with_cancellation(redis_cancel)
    .with_cancel_poll_interval(Duration::from_millis(10));

    let counter_clone = Arc::clone(&exec_counter);
    engine
        .register_node(Arc::new(FnNode::sync("gate", move |ctx| {
            if let Some(payload) = ctx.resume_payload.clone() {
                counter_clone.fetch_add(1, Ordering::SeqCst);
                Ok(NodeOutcome::Completed {
                    output: json!({ "resumedWith": payload }),
                })
            } else {
                Ok(NodeOutcome::Suspended {
                    reason: "awaiting_human".to_string(),
                    resume_token: "tok-dist-1".to_string(),
                    payload: json!({ "prompt": "approve?" }),
                })
            }
        })))
        .expect("register gate");
    engine
        .register_node(Arc::new(FnNode::sync("finish", |_ctx| {
            Ok(NodeOutcome::Completed {
                output: json!({ "done": true }),
            })
        })))
        .expect("register finish");
    engine.register_route("gate", Arc::new(StaticRoute::to("finish")));
    engine
}

#[test]
fn postgres_store_rejects_sql_injection_identifiers() {
    let exec = Arc::new(InMemoryWorkflowPostgresExecutor::new());
    assert!(PostgresWorkflowCheckpointStore::new("public; DROP TABLE x", "wf", Arc::clone(&exec) as _).is_err());
    assert!(PostgresWorkflowCheckpointStore::new("public", "123_invalid", Arc::clone(&exec) as _).is_err());
    assert!(PostgresWorkflowCheckpointStore::new("public", "wf-bad", exec).is_err());
}

#[tokio::test]
async fn suspend_on_instance_a_and_resume_on_instance_b_via_shared_postgres() {
    let pg_exec = Arc::new(InMemoryWorkflowPostgresExecutor::new());
    let pg_store = Arc::new(
        PostgresWorkflowCheckpointStore::with_defaults(pg_exec).expect("valid pg store"),
    );
    pg_store.ensure_schema().expect("ensure ddl");

    let redis_exec = Arc::new(InMemoryRedisExecutor::new());
    let cancel = Arc::new(
        RedisCancellationCoordinator::new("pony_test", redis_exec).expect("valid redis cancel"),
    );

    let counter = Arc::new(AtomicUsize::new(0));
    let instance_a = build_distributed_engine(
        Arc::clone(&pg_store),
        Arc::clone(&cancel),
        Arc::clone(&counter),
    );
    let instance_b = build_distributed_engine(
        Arc::clone(&pg_store),
        Arc::clone(&cancel),
        Arc::clone(&counter),
    );

    // 实例 A 启动并挂起
    let start_res = instance_a
        .start("run-pg-1", "gate", WorkflowState::from_data(json!({"k": 1})))
        .await
        .expect("start suspended");
    let token = match start_res {
        WorkflowRunResult::Suspended { record } => record.resume_token,
        other => panic!("expected Suspended, got {other:?}"),
    };

    // 实例 B 从共享 PostgreSQL 恢复至完成
    let resume_res = instance_b
        .resume("run-pg-1", &token, json!({ "approved": true }))
        .await
        .expect("instance B resume");
    match resume_res {
        WorkflowRunResult::Completed {
            final_node, output, ..
        } => {
            assert_eq!(final_node, "finish");
            assert_eq!(output, json!({ "done": true }));
        }
        other => panic!("expected Completed, got {other:?}"),
    }
    assert_eq!(counter.load(Ordering::SeqCst), 1);

    // 验证全量事件严格单调递增
    let events = instance_a
        .list_events("run-pg-1", EventQuery::All)
        .expect("list events");
    assert!(events.len() >= 6);
    for w in events.windows(2) {
        assert!(w[1].seq > w[0].seq);
    }
    assert!(events.iter().any(|e| e.kind == WorkflowEventKind::Resumed));
}

#[tokio::test]
async fn concurrent_double_resume_across_instances_succeeds_at_most_once() {
    let pg_exec = Arc::new(InMemoryWorkflowPostgresExecutor::new());
    let pg_store = Arc::new(
        PostgresWorkflowCheckpointStore::with_defaults(pg_exec).expect("valid pg store"),
    );
    pg_store.ensure_schema().expect("ensure ddl");

    let redis_exec = Arc::new(InMemoryRedisExecutor::new());
    let cancel = Arc::new(
        RedisCancellationCoordinator::new("pony_cas", redis_exec).expect("valid redis cancel"),
    );

    let counter = Arc::new(AtomicUsize::new(0));
    let instance_a = Arc::new(build_distributed_engine(
        Arc::clone(&pg_store),
        Arc::clone(&cancel),
        Arc::clone(&counter),
    ));
    let instance_b = Arc::new(build_distributed_engine(
        Arc::clone(&pg_store),
        Arc::clone(&cancel),
        Arc::clone(&counter),
    ));

    let _ = instance_a
        .start("run-cas-1", "gate", WorkflowState::default())
        .await
        .expect("start suspended");

    // 10 个并发任务分布在实例 A / B 上同时恢复同一 token
    let mut handles = Vec::new();
    for i in 0..10 {
        let eng = if i % 2 == 0 {
            Arc::clone(&instance_a)
        } else {
            Arc::clone(&instance_b)
        };
        handles.push(tokio::spawn(async move {
            eng.resume("run-cas-1", "tok-dist-1", json!({ "winner": i }))
                .await
        }));
    }

    let mut successes = 0usize;
    let mut failures = 0usize;
    for h in handles {
        match h.await.unwrap() {
            Ok(WorkflowRunResult::Completed { .. }) => successes += 1,
            Err(_) => failures += 1,
            other => panic!("unexpected result: {other:?}"),
        }
    }
    assert_eq!(successes, 1, "exactly one concurrent resume must succeed");
    assert_eq!(failures, 9, "all other concurrent resumes must fail");
    assert_eq!(counter.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn cross_instance_redis_cancel_aborts_inflight_node_within_bounded_time() {
    let pg_exec = Arc::new(InMemoryWorkflowPostgresExecutor::new());
    let pg_store = Arc::new(
        PostgresWorkflowCheckpointStore::with_defaults(pg_exec).expect("valid pg store"),
    );
    pg_store.ensure_schema().expect("ensure ddl");

    let redis_exec = Arc::new(InMemoryRedisExecutor::new());
    let cancel_a = Arc::new(
        RedisCancellationCoordinator::new("pony_cancel", Arc::clone(&redis_exec) as _)
            .expect("cancel a"),
    );
    let cancel_b = Arc::new(
        RedisCancellationCoordinator::new("pony_cancel", redis_exec as _).expect("cancel b"),
    );

    let mut instance_a = WorkflowEngine::new(WorkflowConfig {
        workflow_id: "cancel-wf".to_string(),
        ..WorkflowConfig::default()
    })
    .with_store(Arc::clone(&pg_store) as _)
    .with_cancellation(cancel_a)
    .with_cancel_poll_interval(Duration::from_millis(10));

    instance_a
        .register_node(Arc::new(FnNode::from_async("slow", |ctx| async move {
            tokio::time::sleep(Duration::from_secs(10)).await;
            Ok((ctx, NodeOutcome::Completed { output: json!("too_late") }))
        })))
        .expect("register slow");

    let instance_b = WorkflowEngine::new(WorkflowConfig {
        workflow_id: "cancel-wf".to_string(),
        ..WorkflowConfig::default()
    })
    .with_store(Arc::clone(&pg_store) as _)
    .with_cancellation(cancel_b);

    let started = Instant::now();
    let cancel_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(35)).await;
        instance_b
            .cancel_run("run-cancel-1", "operator_stop")
            .expect("instance B cancel");
    });

    let run_res = instance_a
        .start("run-cancel-1", "slow", WorkflowState::default())
        .await;
    cancel_task.await.unwrap();
    let elapsed = started.elapsed();

    match run_res {
        Err(WorkflowError::Cancelled { run_id, reason }) => {
            assert_eq!(run_id, "run-cancel-1");
            assert_eq!(reason, "operator_stop");
        }
        other => panic!("expected WorkflowError::Cancelled, got {other:?}"),
    }
    assert!(
        elapsed < Duration::from_secs(1),
        "in-flight node must abort promptly, took {elapsed:?}"
    );

    let latest = pg_store
        .load_latest("run-cancel-1")
        .expect("load latest")
        .expect("snapshot exists");
    assert_eq!(latest.status, WorkflowRunStatus::Cancelled);
}

struct FaultInjectingPostgresExecutor {
    inner: InMemoryWorkflowPostgresExecutor,
    fail_on_event_insert: std::sync::atomic::AtomicBool,
    event_inserts_in_tx: std::sync::atomic::AtomicUsize,
}

impl FaultInjectingPostgresExecutor {
    fn new(inner: InMemoryWorkflowPostgresExecutor) -> Self {
        Self {
            inner,
            fail_on_event_insert: std::sync::atomic::AtomicBool::new(true),
            event_inserts_in_tx: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

impl pony_storage::remote_storage::PostgresQueryExecutor for FaultInjectingPostgresExecutor {
    fn query_optional_text(
        &self,
        sql: &str,
        params: &[pony_storage::remote_storage::SqlParam],
    ) -> Result<Option<String>, String> {
        self.inner.query_optional_text(sql, params)
    }

    fn query_text_column(
        &self,
        sql: &str,
        params: &[pony_storage::remote_storage::SqlParam],
    ) -> Result<Vec<String>, String> {
        self.inner.query_text_column(sql, params)
    }

    fn execute(
        &self,
        sql: &str,
        params: &[pony_storage::remote_storage::SqlParam],
    ) -> Result<u64, String> {
        self.inner.execute(sql, params)
    }

    fn run_in_transaction(
        &self,
        f: &mut dyn FnMut(&dyn pony_storage::remote_storage::PostgresQueryExecutor) -> Result<(), String>,
    ) -> Result<(), String> {
        struct FaultTx<'a> {
            tx: &'a dyn pony_storage::remote_storage::PostgresQueryExecutor,
            fail_flag: &'a std::sync::atomic::AtomicBool,
            counter: &'a std::sync::atomic::AtomicUsize,
        }
        impl pony_storage::remote_storage::PostgresQueryExecutor for FaultTx<'_> {
            fn query_optional_text(
                &self,
                sql: &str,
                params: &[pony_storage::remote_storage::SqlParam],
            ) -> Result<Option<String>, String> {
                self.tx.query_optional_text(sql, params)
            }
            fn query_text_column(
                &self,
                sql: &str,
                params: &[pony_storage::remote_storage::SqlParam],
            ) -> Result<Vec<String>, String> {
                self.tx.query_text_column(sql, params)
            }
            fn execute(
                &self,
                sql: &str,
                params: &[pony_storage::remote_storage::SqlParam],
            ) -> Result<u64, String> {
                if sql.contains("_events\"")
                    && sql.starts_with("INSERT INTO ")
                    && self.fail_flag.load(std::sync::atomic::Ordering::SeqCst)
                {
                    let n = self.counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if n == 1 {
                        return Err("simulated mid-transaction disk/network failure".to_string());
                    }
                }
                self.tx.execute(sql, params)
            }
            fn run_in_transaction(
                &self,
                f: &mut dyn FnMut(&dyn pony_storage::remote_storage::PostgresQueryExecutor) -> Result<(), String>,
            ) -> Result<(), String> {
                self.tx.run_in_transaction(f)
            }
        }
        self.event_inserts_in_tx.store(0, std::sync::atomic::Ordering::SeqCst);
        self.inner.run_in_transaction(&mut |tx| {
            let wrapped = FaultTx {
                tx,
                fail_flag: &self.fail_on_event_insert,
                counter: &self.event_inserts_in_tx,
            };
            f(&wrapped)
        })
    }
}

#[tokio::test]
async fn postgres_consume_resume_rolls_back_atomically_on_mid_tx_error() {
    let base_exec = InMemoryWorkflowPostgresExecutor::new();
    let fault_exec = Arc::new(FaultInjectingPostgresExecutor::new(base_exec.clone()));
    let store = Arc::new(
        PostgresWorkflowCheckpointStore::with_defaults(Arc::clone(&fault_exec) as _)
            .expect("create fault store"),
    );
    store.ensure_schema().expect("ensure schema");

    // 先关闭故障注入，正常启动并挂起。
    fault_exec
        .fail_on_event_insert
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let redis_exec = Arc::new(InMemoryRedisExecutor::new());
    let cancel = Arc::new(
        RedisCancellationCoordinator::new("pony_tx", redis_exec as _).expect("cancel"),
    );
    let engine = build_distributed_engine(Arc::clone(&store), cancel, Arc::new(AtomicUsize::new(0)));
    let start_res = engine
        .start("run-tx-rollback", "gate", WorkflowState::default())
        .await
        .expect("start suspended");
    let token = match start_res {
        WorkflowRunResult::Suspended { record } => record.resume_token,
        other => panic!("expected Suspended, got {other:?}"),
    };

    // 打开故障注入：consume_resume_token 在第 2 条 event 写入时失败，整事务必须完整回滚。
    fault_exec
        .fail_on_event_insert
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let failed = store.consume_resume_token("run-tx-rollback", &token, json!({ "try": 1 }));
    assert!(
        matches!(failed, Err(CheckpointStoreError::Io { .. })),
        "expected Io error on injected failure, got {failed:?}"
    );

    // 验证快照仍为 Suspended 且 resume_token 未被毒化或清空，关闭故障后重试必须成功。
    let snap_after_rollback = store
        .load_latest("run-tx-rollback")
        .expect("load latest")
        .expect("snapshot exists");
    assert_eq!(snap_after_rollback.status, WorkflowRunStatus::Suspended);
    assert_eq!(snap_after_rollback.resume_token.as_deref(), Some(token.as_str()));

    fault_exec
        .fail_on_event_insert
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let retry = engine
        .resume("run-tx-rollback", &token, json!({ "approved": true }))
        .await
        .expect("retry after rollback must succeed");
    assert!(matches!(retry, WorkflowRunResult::Completed { .. }));
}

#[tokio::test]
async fn concurrent_cancel_and_resume_never_corrupts_snapshot_or_overwrites_completed() {
    let pg_exec = Arc::new(InMemoryWorkflowPostgresExecutor::new());
    let pg_store = Arc::new(
        PostgresWorkflowCheckpointStore::with_defaults(pg_exec as _).expect("pg store"),
    );
    pg_store.ensure_schema().expect("ensure schema");
    let redis_exec = Arc::new(InMemoryRedisExecutor::new());

    let cancel_a = Arc::new(
        RedisCancellationCoordinator::new("pony_race", Arc::clone(&redis_exec) as _)
            .expect("cancel a"),
    );
    let cancel_b = Arc::new(
        RedisCancellationCoordinator::new("pony_race", redis_exec as _).expect("cancel b"),
    );

    let engine_a = build_distributed_engine(
        Arc::clone(&pg_store),
        cancel_a,
        Arc::new(AtomicUsize::new(0)),
    );
    let engine_b = build_distributed_engine(
        Arc::clone(&pg_store),
        cancel_b,
        Arc::new(AtomicUsize::new(0)),
    );

    let start_res = engine_a
        .start("run-race-1", "gate", WorkflowState::default())
        .await
        .expect("start suspended");
    let token = match start_res {
        WorkflowRunResult::Suspended { record } => record.resume_token,
        other => panic!("expected Suspended, got {other:?}"),
    };

    let (res_resume, res_cancel) = tokio::join!(
        engine_a.resume("run-race-1", &token, json!({ "approved": true })),
        async { engine_b.cancel_run("run-race-1", "race_stop") }
    );

    let latest = pg_store
        .load_latest("run-race-1")
        .expect("load latest")
        .expect("snapshot exists");
    let events = pg_store
        .list_events("run-race-1", pony_workflow::EventQuery::All)
        .expect("list events");
    let cancelled_event_count = events
        .iter()
        .filter(|e| e.kind == pony_workflow::WorkflowEventKind::Cancelled)
        .count();

    match latest.status {
        WorkflowRunStatus::Completed => {
            assert!(res_resume.is_ok(), "completed snapshot implies resume succeeded");
            assert_eq!(cancelled_event_count, 0, "completed run must never have Cancelled event");
            // 再次取消已完成的运行必须返回 RunAlreadyTerminal
            let again = engine_b.cancel_run("run-race-1", "late_cancel");
            assert!(matches!(
                again,
                Err(WorkflowError::RunAlreadyTerminal {
                    status: WorkflowRunStatus::Completed,
                    ..
                })
            ));
        }
        WorkflowRunStatus::Cancelled => {
            assert!(res_cancel.is_ok(), "cancelled snapshot implies cancel succeeded");
            assert_eq!(
                cancelled_event_count, 1,
                "cancelled run must emit exactly one Cancelled event, got {cancelled_event_count}"
            );
            // 幂等重复取消绝不追加第二个 Cancelled 事件
            engine_b
                .cancel_run("run-race-1", "repeat_cancel")
                .expect("idempotent repeat cancel");
            let events_after = pg_store
                .list_events("run-race-1", pony_workflow::EventQuery::All)
                .expect("list events after");
            let cancelled_after = events_after
                .iter()
                .filter(|e| e.kind == pony_workflow::WorkflowEventKind::Cancelled)
                .count();
            assert_eq!(cancelled_after, 1);
        }
        other => panic!("unexpected terminal status after cancel/resume race: {other:?}"),
    }
}

#[test]
fn postgres_store_emits_advisory_xact_lock_before_next_seq_in_all_write_txs() {
    let exec = Arc::new(InMemoryWorkflowPostgresExecutor::new());
    let store = PostgresWorkflowCheckpointStore::with_defaults(Arc::clone(&exec) as _)
        .expect("build pg store");
    store.ensure_schema().expect("ensure schema");

    let snap = pony_workflow::WorkflowSnapshot {
        run_id: "run-lock-1".to_string(),
        workflow_id: "wf-lock".to_string(),
        seq: 0,
        status: WorkflowRunStatus::Suspended,
        current_node: Some("gate".to_string()),
        resume_token: Some("tok-lock-1".to_string()),
        suspend_record: None,
        state: WorkflowState::default(),
        step_index: 0,
        depth: 0,
        updated_at_ms: 1000,
    };
    store.save_snapshot(&snap).expect("save_snapshot");
    store
        .append_event("run-lock-1", pony_workflow::WorkflowEventKind::NodeDelta, json!({"k": 1}))
        .expect("append_event");
    store
        .consume_resume_token("run-lock-1", "tok-lock-1", json!({"ok": true}))
        .expect("consume_resume_token");

    // 重新挂起再测 cancel_if_suspended
    let snap2 = pony_workflow::WorkflowSnapshot {
        status: WorkflowRunStatus::Suspended,
        resume_token: Some("tok-lock-2".to_string()),
        ..snap
    };
    store.save_snapshot(&snap2).expect("save_snapshot 2");
    store
        .cancel_if_suspended("run-lock-1", "stop")
        .expect("cancel_if_suspended");

    let log = exec.executed_sql_log();
    let lock_sql = store.contract().lock_run_tx_sql();
    let next_seq_sql = store.contract().select_next_seq_sql();

    let lock_positions: Vec<usize> = log
        .iter()
        .enumerate()
        .filter_map(|(i, s)| (*s == lock_sql).then_some(i))
        .collect();
    let next_seq_positions: Vec<usize> = log
        .iter()
        .enumerate()
        .filter_map(|(i, s)| (*s == next_seq_sql).then_some(i))
        .collect();

    assert_eq!(lock_positions.len(), 5, "expected 5 advisory locks for 5 write txs");
    assert_eq!(next_seq_positions.len(), 5, "expected 5 next_seq queries");
    for (lock_idx, seq_idx) in lock_positions.iter().zip(next_seq_positions.iter()) {
        assert!(
            lock_idx < seq_idx,
            "advisory lock ({lock_idx}) must precede next_seq ({seq_idx})"
        );
    }
}

#[test]
fn postgres_save_snapshot_stale_upsert_rolls_back_without_orphan_events() {
    use pony_storage::remote_storage::{PostgresQueryExecutor, SqlParam};

    let exec = Arc::new(InMemoryWorkflowPostgresExecutor::new());
    let store = PostgresWorkflowCheckpointStore::with_defaults(Arc::clone(&exec) as _)
        .expect("build pg store");
    store.ensure_schema().expect("ensure schema");

    // 手动预置一条 seq=10 的高序号快照行，但 events 表为空（模拟并发写入导致 next_seq=0 <= existing.seq=10）
    let stale_existing = pony_workflow::WorkflowSnapshot {
        run_id: "run-stale-1".to_string(),
        workflow_id: "wf-stale".to_string(),
        seq: 10,
        status: WorkflowRunStatus::Running,
        current_node: Some("n1".to_string()),
        resume_token: None,
        suspend_record: None,
        state: WorkflowState::default(),
        step_index: 1,
        depth: 0,
        updated_at_ms: 1000,
    };
    let existing_json = serde_json::to_string(&stale_existing).unwrap();
    exec.execute(
        &store.contract().upsert_snapshot_sql(),
        &[
            SqlParam::Text("run-stale-1".to_string()),
            SqlParam::BigInt(10),
            SqlParam::Text("running".to_string()),
            SqlParam::Text(String::new()),
            SqlParam::Text(existing_json),
            SqlParam::BigInt(1000),
        ],
    )
    .expect("seed higher seq snapshot");

    let err = store
        .save_snapshot(&stale_existing)
        .expect_err("stale upsert (0 rows affected) must fail with Locked");
    assert!(
        matches!(err, pony_workflow::CheckpointStoreError::Locked { .. }),
        "expected Locked error on stale upsert, got {err:?}"
    );

    let events = store
        .list_events("run-stale-1", pony_workflow::EventQuery::All)
        .expect("list events");
    assert!(
        events.is_empty(),
        "rolled-back stale save_snapshot must leave zero orphan Snapshot events, got {events:?}"
    );
}

#[tokio::test]
async fn resume_aborts_before_on_resume_hook_when_cancel_signal_is_set() {
    use pony_protocol::unified_hooks::{
        HookDecision, HookError, HookEvent, HookExecutor, HookPoint, HookTransport,
    };
    use pony_workflow::CancellationCoordinator;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingOnResumeHook {
        calls: Arc<AtomicUsize>,
        transport: HookTransport,
    }
    impl HookExecutor for CountingOnResumeHook {
        fn id(&self) -> &str {
            "counting-on-resume"
        }
        fn transport(&self) -> &HookTransport {
            &self.transport
        }
        fn supported_points(&self) -> &[HookPoint] {
            &[HookPoint::OnResume]
        }
        fn invoke<'a>(
            &'a self,
            _event: &'a HookEvent,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<HookDecision, HookError>> + Send + 'a>>
        {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(HookDecision::Allow) })
        }
    }

    let store: Arc<dyn WorkflowCheckpointStore> = Arc::new(pony_workflow::InMemoryCheckpointStore::new());
    let cancel: Arc<dyn CancellationCoordinator> = Arc::new(pony_workflow::InMemoryCancellationCoordinator::new());
    let hook_calls = Arc::new(AtomicUsize::new(0));

    let mut engine = WorkflowEngine::new(WorkflowConfig {
        workflow_id: "wf-pre-cancel-resume".to_string(),
        ..WorkflowConfig::default()
    })
        .with_store(Arc::clone(&store))
        .with_cancellation(Arc::clone(&cancel));
    engine
        .register_node(Arc::new(FnNode::new("gate", |ctx| {
            let has_resume = ctx.resume_payload.is_some();
            Box::pin(async move {
                if has_resume {
                    Ok(NodeOutcome::Completed { output: json!({"done": true}) })
                } else {
                    Ok(NodeOutcome::Suspended {
                        reason: "wait".to_string(),
                        resume_token: "tok-cancel-before-resume".to_string(),
                        payload: json!({}),
                    })
                }
            })
        })))
        .expect("reg");
    engine.register_hook(Arc::new(CountingOnResumeHook {
        calls: Arc::clone(&hook_calls),
        transport: HookTransport::InProcess,
    }));

    let res = engine
        .start("run-pre-cancel-resume", "gate", WorkflowState::default())
        .await
        .expect("start suspended");
    assert!(matches!(res, WorkflowRunResult::Suspended { .. }));

    // 仅写入取消协调器信号（模拟跨实例取消刚写入协调器、尚未翻转 store）
    cancel
        .request_cancel("run-pre-cancel-resume", "external_abort")
        .expect("request cancel");

    let err = engine
        .resume("run-pre-cancel-resume", "tok-cancel-before-resume", json!({}))
        .await
        .expect_err("resume must abort when cancelled");
    assert!(matches!(err, WorkflowError::Cancelled { .. }));
    assert_eq!(
        hook_calls.load(Ordering::SeqCst),
        0,
        "OnResume hook must NOT execute on a cancelled run"
    );
    let latest = store
        .load_latest("run-pre-cancel-resume")
        .expect("load latest")
        .expect("snapshot exists");
    assert_eq!(latest.status, WorkflowRunStatus::Cancelled);
}
