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
