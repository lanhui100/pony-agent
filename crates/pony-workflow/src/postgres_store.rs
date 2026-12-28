//! PostgreSQL 分布式工作流检查点与事件流存储（`remote-storage` feature）。
//!
//! 设计原则：
//! - 复用 `pony-storage` 的 [`PostgresQueryExecutor`] 与 [`SqlParam`] 参数化 SQL 接缝，
//!   **零新增第三方驱动依赖**，保持 `--locked` 构建与本地单机二进制零膨胀；
//! - 所有动态数据严格通过 `$1..$N` 参数绑定，`schema` 与 `table_prefix` 强制 SQL 标识符白名单校验防注入；
//! - 所有多步写入（`save_snapshot` / `append_event` / `consume_resume_token` / `cancel_if_suspended`）
//!   均包裹在 `PostgresQueryExecutor::run_in_transaction` 单事务内，任意中间步骤失败自动回滚；
//! - `consume_resume_token` 与 `cancel_if_suspended` 均在事务内通过行级条件更新实现跨实例原子 CAS；
//! - 内置 [`InMemoryWorkflowPostgresExecutor`] 忠实执行同套参数化 SQL 契约与事务回滚语义，供离线/CI 双实例共享存储测试。

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use pony_storage::remote_storage::{PostgresQueryExecutor, SqlParam};
use serde_json::{json, Value};

use crate::error::CheckpointStoreError;
use crate::state::{
    now_unix_ms, EventQuery, WorkflowEvent, WorkflowEventKind, WorkflowRunStatus, WorkflowSnapshot,
};
use crate::store::WorkflowCheckpointStore;

/// 默认 PostgreSQL schema。
pub const DEFAULT_WORKFLOW_PG_SCHEMA: &str = "public";
/// 默认工作流表前缀（生成 `{prefix}_snapshots` / `{prefix}_events` / `{prefix}_consumed_tokens`）。
pub const DEFAULT_WORKFLOW_PG_TABLE_PREFIX: &str = "pony_workflow";
/// PostgreSQL 标识符 63 字节上限减去 `_consumed_tokens_pkey`（21 字节）= 42 字节。
const MAX_TABLE_PREFIX_LEN: usize = 42;

fn validate_sql_identifier(raw: &str, field: &str, max_len: usize) -> Result<(), CheckpointStoreError> {
    if raw.is_empty() || raw.len() > max_len {
        return Err(CheckpointStoreError::Io {
            reason: format!("{field} must be 1..={max_len} characters"),
        });
    }
    let mut chars = raw.chars();
    let Some(first) = chars.next() else {
        return Err(CheckpointStoreError::Io {
            reason: format!("{field} is empty"),
        });
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return Err(CheckpointStoreError::Io {
            reason: format!("{field} `{raw}` must start with ASCII letter or underscore"),
        });
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(CheckpointStoreError::Io {
            reason: format!("{field} `{raw}` contains invalid SQL identifier characters"),
        });
    }
    Ok(())
}

fn validate_run_id(run_id: &str) -> Result<(), CheckpointStoreError> {
    if run_id.is_empty()
        || run_id.len() > 256
        || run_id
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(CheckpointStoreError::InvalidRunId {
            run_id: run_id.to_string(),
            reason: "run_id must be 1..=256 non-whitespace printable characters".to_string(),
        });
    }
    Ok(())
}

fn status_to_sql(status: WorkflowRunStatus) -> &'static str {
    match status {
        WorkflowRunStatus::Running => "running",
        WorkflowRunStatus::Suspended => "suspended",
        WorkflowRunStatus::Completed => "completed",
        WorkflowRunStatus::Failed => "failed",
        WorkflowRunStatus::Cancelled => "cancelled",
    }
}

/// PostgreSQL 工作流三表参数化 SQL 契约。
#[derive(Debug, Clone)]
pub struct PostgresWorkflowSqlContract {
    schema: String,
    table_prefix: String,
    snapshots_table: String,
    events_table: String,
    tokens_table: String,
}

impl PostgresWorkflowSqlContract {
    pub fn new(schema: &str, table_prefix: &str) -> Result<Self, CheckpointStoreError> {
        validate_sql_identifier(schema, "schema", 63)?;
        validate_sql_identifier(table_prefix, "table_prefix", MAX_TABLE_PREFIX_LEN)?;
        Ok(Self {
            schema: schema.to_string(),
            table_prefix: table_prefix.to_string(),
            snapshots_table: format!("\"{schema}\".\"{table_prefix}_snapshots\""),
            events_table: format!("\"{schema}\".\"{table_prefix}_events\""),
            tokens_table: format!("\"{schema}\".\"{table_prefix}_consumed_tokens\""),
        })
    }

    #[must_use]
    pub fn lock_key(&self, run_id: &str) -> String {
        format!("{}:{}:{run_id}", self.schema, self.table_prefix)
    }

    #[must_use]
    pub fn ddl_statements(&self) -> Vec<String> {
        vec![
            format!(
                "CREATE TABLE IF NOT EXISTS {} (\
                 run_id TEXT PRIMARY KEY, \
                 seq BIGINT NOT NULL, \
                 status TEXT NOT NULL, \
                 resume_token TEXT, \
                 snapshot_json TEXT NOT NULL, \
                 updated_at_ms BIGINT NOT NULL)",
                self.snapshots_table
            ),
            format!(
                "CREATE TABLE IF NOT EXISTS {} (\
                 run_id TEXT NOT NULL, \
                 seq BIGINT NOT NULL, \
                 kind TEXT NOT NULL, \
                 ts_ms BIGINT NOT NULL, \
                 event_json TEXT NOT NULL, \
                 PRIMARY KEY (run_id, seq))",
                self.events_table
            ),
            format!(
                "CREATE TABLE IF NOT EXISTS {} (\
                 run_id TEXT NOT NULL, \
                 resume_token TEXT NOT NULL, \
                 consumed_at_ms BIGINT NOT NULL, \
                 PRIMARY KEY (run_id, resume_token))",
                self.tokens_table
            ),
        ]
    }

    /// 在事务内按 `schema:table_prefix:run_id` 获取 PostgreSQL 64 位事务级咨询锁，串行化同一 run 的并发序号分配与状态跃迁，
    /// 避免 `READ COMMITTED` 下多副本并发读取 `MAX(seq) + 1` 触发主键冲突或交错写入，并消除多前缀锁碰撞。
    #[must_use]
    pub fn lock_run_tx_sql(&self) -> String {
        "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))".to_string()
    }

    #[must_use]
    pub fn select_next_seq_sql(&self) -> String {
        format!(
            "SELECT COALESCE(MAX(seq) + 1, 0)::TEXT FROM {} WHERE run_id = $1",
            self.events_table
        )
    }

    #[must_use]
    pub fn insert_event_sql(&self) -> String {
        format!(
            "INSERT INTO {} (run_id, seq, kind, ts_ms, event_json) VALUES ($1, $2, $3, $4, $5)",
            self.events_table
        )
    }

    #[must_use]
    pub fn upsert_snapshot_sql(&self) -> String {
        format!(
            "INSERT INTO {} (run_id, seq, status, resume_token, snapshot_json, updated_at_ms) \
             VALUES ($1, $2, $3, NULLIF($4, ''), $5, $6) \
             ON CONFLICT (run_id) DO UPDATE SET \
             seq = EXCLUDED.seq, status = EXCLUDED.status, resume_token = EXCLUDED.resume_token, \
             snapshot_json = EXCLUDED.snapshot_json, updated_at_ms = EXCLUDED.updated_at_ms \
             WHERE EXCLUDED.seq > {}.seq",
            self.snapshots_table, self.snapshots_table
        )
    }

    #[must_use]
    pub fn select_latest_snapshot_sql(&self) -> String {
        format!(
            "SELECT snapshot_json FROM {} WHERE run_id = $1",
            self.snapshots_table
        )
    }

    #[must_use]
    pub fn select_events_all_sql(&self) -> String {
        format!(
            "SELECT event_json FROM {} WHERE run_id = $1 ORDER BY seq ASC",
            self.events_table
        )
    }

    #[must_use]
    pub fn select_events_after_seq_sql(&self) -> String {
        format!(
            "SELECT event_json FROM {} WHERE run_id = $1 AND seq > $2 ORDER BY seq ASC",
            self.events_table
        )
    }

    #[must_use]
    pub fn select_consumed_token_sql(&self) -> String {
        format!(
            "SELECT resume_token FROM {} WHERE run_id = $1 AND resume_token = $2",
            self.tokens_table
        )
    }

    #[must_use]
    pub fn insert_consumed_token_sql(&self) -> String {
        format!(
            "INSERT INTO {} (run_id, resume_token, consumed_at_ms) VALUES ($1, $2, $3) \
             ON CONFLICT (run_id, resume_token) DO NOTHING",
            self.tokens_table
        )
    }

    /// 跨实例原子 CAS：仅当快照当前仍为 `suspended` 且 `resume_token` 精确匹配时才翻转为 `running`。
    #[must_use]
    pub fn cas_consume_resume_snapshot_sql(&self) -> String {
        format!(
            "UPDATE {} SET status = 'running', resume_token = NULL, seq = $3, \
             snapshot_json = $4, updated_at_ms = $5 \
             WHERE run_id = $1 AND status = 'suspended' AND resume_token = $2",
            self.snapshots_table
        )
    }

    /// 跨实例原子条件取消：仅当快照当前仍为 `suspended` 时才翻转为 `cancelled`。
    #[must_use]
    pub fn cas_cancel_suspended_snapshot_sql(&self) -> String {
        format!(
            "UPDATE {} SET status = 'cancelled', resume_token = NULL, seq = $2, \
             snapshot_json = $3, updated_at_ms = $4 \
             WHERE run_id = $1 AND status = 'suspended'",
            self.snapshots_table
        )
    }
}

/// 基于 PostgreSQL 参数化 SQL 契约的 [`WorkflowCheckpointStore`] 分布式实现。
#[derive(Clone)]
pub struct PostgresWorkflowCheckpointStore {
    contract: PostgresWorkflowSqlContract,
    executor: Arc<dyn PostgresQueryExecutor>,
}

impl fmt::Debug for PostgresWorkflowCheckpointStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PostgresWorkflowCheckpointStore")
            .field("contract", &self.contract)
            .finish_non_exhaustive()
    }
}

impl PostgresWorkflowCheckpointStore {
    pub fn new(
        schema: &str,
        table_prefix: &str,
        executor: Arc<dyn PostgresQueryExecutor>,
    ) -> Result<Self, CheckpointStoreError> {
        let contract = PostgresWorkflowSqlContract::new(schema, table_prefix)?;
        Ok(Self { contract, executor })
    }

    pub fn with_defaults(executor: Arc<dyn PostgresQueryExecutor>) -> Result<Self, CheckpointStoreError> {
        Self::new(
            DEFAULT_WORKFLOW_PG_SCHEMA,
            DEFAULT_WORKFLOW_PG_TABLE_PREFIX,
            executor,
        )
    }

    #[must_use]
    pub fn contract(&self) -> &PostgresWorkflowSqlContract {
        &self.contract
    }

    /// 执行建表 DDL（幂等 `CREATE TABLE IF NOT EXISTS`）。
    pub fn ensure_schema(&self) -> Result<(), CheckpointStoreError> {
        for ddl in self.contract.ddl_statements() {
            self.executor
                .execute(&ddl, &[])
                .map_err(|reason| CheckpointStoreError::Io {
                    reason: format!("postgres ensure_schema failed: {reason}"),
                })?;
        }
        Ok(())
    }

    fn lock_run_on(
        &self,
        exec: &dyn PostgresQueryExecutor,
        run_id: &str,
    ) -> Result<(), CheckpointStoreError> {
        exec.execute(
            &self.contract.lock_run_tx_sql(),
            &[SqlParam::Text(self.contract.lock_key(run_id))],
        )
        .map(|_| ())
        .map_err(|reason| CheckpointStoreError::Io {
            reason: format!("postgres advisory xact lock failed: {reason}"),
        })
    }

    fn next_seq_on(
        &self,
        exec: &dyn PostgresQueryExecutor,
        run_id: &str,
    ) -> Result<u64, CheckpointStoreError> {
        let raw = exec
            .query_optional_text(
                &self.contract.select_next_seq_sql(),
                &[SqlParam::Text(run_id.to_string())],
            )
            .map_err(|reason| CheckpointStoreError::Io {
                reason: format!("postgres next_seq failed: {reason}"),
            })?;
        match raw {
            None => Ok(0),
            Some(text) => text.trim().parse::<u64>().map_err(|err| {
                CheckpointStoreError::Serialization {
                    reason: format!("invalid next_seq `{text}` from postgres: {err}"),
                }
            }),
        }
    }

    fn load_latest_on(
        &self,
        exec: &dyn PostgresQueryExecutor,
        run_id: &str,
    ) -> Result<Option<WorkflowSnapshot>, CheckpointStoreError> {
        let raw = exec
            .query_optional_text(
                &self.contract.select_latest_snapshot_sql(),
                &[SqlParam::Text(run_id.to_string())],
            )
            .map_err(|reason| CheckpointStoreError::Io {
                reason: format!("postgres load_latest failed: {reason}"),
            })?;
        raw.map(|text| {
            serde_json::from_str::<WorkflowSnapshot>(&text).map_err(|err| {
                CheckpointStoreError::Serialization {
                    reason: format!("corrupt workflow snapshot JSON for `{run_id}`: {err}"),
                }
            })
        })
        .transpose()
    }

    fn insert_event_on(
        &self,
        exec: &dyn PostgresQueryExecutor,
        run_id: &str,
        event: &WorkflowEvent,
    ) -> Result<(), CheckpointStoreError> {
        let event_json = serde_json::to_string(event).map_err(|err| {
            CheckpointStoreError::Serialization {
                reason: err.to_string(),
            }
        })?;
        let seq_i64 = i64::try_from(event.seq).map_err(|_| CheckpointStoreError::Serialization {
            reason: format!("workflow event seq {} exceeds i64::MAX", event.seq),
        })?;
        exec.execute(
            &self.contract.insert_event_sql(),
            &[
                SqlParam::Text(run_id.to_string()),
                SqlParam::BigInt(seq_i64),
                SqlParam::Text(event.kind.as_str().to_string()),
                SqlParam::BigInt(event.ts_ms),
                SqlParam::Text(event_json),
            ],
        )
        .map(|_| ())
        .map_err(|reason| CheckpointStoreError::Io {
            reason: format!("postgres insert_event failed: {reason}"),
        })
    }

    fn run_tx<T>(
        &self,
        mut f: impl FnMut(&dyn PostgresQueryExecutor) -> Result<T, CheckpointStoreError>,
    ) -> Result<T, CheckpointStoreError> {
        let mut outcome: Option<Result<T, CheckpointStoreError>> = None;
        let tx_res = self.executor.run_in_transaction(&mut |tx| match f(tx) {
            Ok(val) => {
                outcome = Some(Ok(val));
                Ok(())
            }
            Err(err) => {
                let msg = err.to_string();
                outcome = Some(Err(err));
                Err(msg)
            }
        });
        match outcome {
            Some(Ok(val)) => {
                tx_res.map_err(|reason| CheckpointStoreError::Io {
                    reason: format!("postgres transaction commit failed: {reason}"),
                })?;
                Ok(val)
            }
            Some(Err(err)) => Err(err),
            None => Err(CheckpointStoreError::Io {
                reason: format!(
                    "postgres transaction failed before body: {}",
                    tx_res.err().unwrap_or_default()
                ),
            }),
        }
    }
}

impl WorkflowCheckpointStore for PostgresWorkflowCheckpointStore {
    fn save_snapshot(&self, snapshot: &WorkflowSnapshot) -> Result<u64, CheckpointStoreError> {
        validate_run_id(&snapshot.run_id)?;
        self.run_tx(|tx| {
            self.lock_run_on(tx, &snapshot.run_id)?;
            let seq = self.next_seq_on(tx, &snapshot.run_id)?;
            let mut stored = snapshot.clone();
            stored.seq = seq;
            let snapshot_json = serde_json::to_string(&stored).map_err(|err| {
                CheckpointStoreError::Serialization {
                    reason: err.to_string(),
                }
            })?;
            let payload = serde_json::to_value(&stored).map_err(|err| {
                CheckpointStoreError::Serialization {
                    reason: err.to_string(),
                }
            })?;
            let seq_i64 = i64::try_from(seq).map_err(|_| CheckpointStoreError::Serialization {
                reason: format!("snapshot seq {seq} exceeds i64::MAX"),
            })?;
            let updated = tx
                .execute(
                    &self.contract.upsert_snapshot_sql(),
                    &[
                        SqlParam::Text(stored.run_id.clone()),
                        SqlParam::BigInt(seq_i64),
                        SqlParam::Text(status_to_sql(stored.status).to_string()),
                        SqlParam::Text(stored.resume_token.clone().unwrap_or_default()),
                        SqlParam::Text(snapshot_json),
                        SqlParam::BigInt(stored.updated_at_ms),
                    ],
                )
                .map_err(|reason| CheckpointStoreError::Io {
                    reason: format!("postgres upsert_snapshot failed: {reason}"),
                })?;
            if updated == 0 {
                return Err(CheckpointStoreError::Locked {
                    run_id: stored.run_id.clone(),
                });
            }
            let ev = WorkflowEvent {
                seq,
                kind: WorkflowEventKind::Snapshot,
                ts_ms: stored.updated_at_ms,
                payload,
            };
            self.insert_event_on(tx, &stored.run_id, &ev)?;
            Ok(seq)
        })
    }

    fn load_latest(&self, run_id: &str) -> Result<Option<WorkflowSnapshot>, CheckpointStoreError> {
        validate_run_id(run_id)?;
        self.load_latest_on(self.executor.as_ref(), run_id)
    }

    fn append_event(
        &self,
        run_id: &str,
        kind: WorkflowEventKind,
        payload: Value,
    ) -> Result<u64, CheckpointStoreError> {
        validate_run_id(run_id)?;
        self.run_tx(|tx| {
            self.lock_run_on(tx, run_id)?;
            let seq = self.next_seq_on(tx, run_id)?;
            let ev = WorkflowEvent {
                seq,
                kind,
                ts_ms: now_unix_ms(),
                payload: payload.clone(),
            };
            self.insert_event_on(tx, run_id, &ev)?;
            Ok(seq)
        })
    }

    fn list_events(
        &self,
        run_id: &str,
        query: EventQuery,
    ) -> Result<Vec<WorkflowEvent>, CheckpointStoreError> {
        validate_run_id(run_id)?;
        let rows = match query {
            EventQuery::All => self.executor.query_text_column(
                &self.contract.select_events_all_sql(),
                &[SqlParam::Text(run_id.to_string())],
            ),
            EventQuery::AfterSeq(after_seq) => {
                let after_i64 =
                    i64::try_from(after_seq).map_err(|_| CheckpointStoreError::Serialization {
                        reason: format!("after_seq {after_seq} exceeds i64::MAX"),
                    })?;
                self.executor.query_text_column(
                    &self.contract.select_events_after_seq_sql(),
                    &[SqlParam::Text(run_id.to_string()), SqlParam::BigInt(after_i64)],
                )
            }
        }
        .map_err(|reason| CheckpointStoreError::Io {
            reason: format!("postgres list_events failed: {reason}"),
        })?;

        rows.into_iter()
            .map(|text| {
                serde_json::from_str::<WorkflowEvent>(&text).map_err(|err| {
                    CheckpointStoreError::Serialization {
                        reason: format!("corrupt workflow event JSON for `{run_id}`: {err}"),
                    }
                })
            })
            .collect()
    }

    fn consume_resume_token(
        &self,
        run_id: &str,
        resume_token: &str,
        resume_payload: Value,
    ) -> Result<WorkflowSnapshot, CheckpointStoreError> {
        validate_run_id(run_id)?;
        if resume_token.is_empty() {
            return Err(CheckpointStoreError::ResumeTokenMismatch {
                run_id: run_id.to_string(),
                expected: None,
                provided: String::new(),
            });
        }

        self.run_tx(|tx| {
            self.lock_run_on(tx, run_id)?;
            // 1. 先检查该 token 是否已被历史消费过。
            let already_consumed = tx
                .query_optional_text(
                    &self.contract.select_consumed_token_sql(),
                    &[
                        SqlParam::Text(run_id.to_string()),
                        SqlParam::Text(resume_token.to_string()),
                    ],
                )
                .map_err(|reason| CheckpointStoreError::Io {
                    reason: format!("postgres check consumed token failed: {reason}"),
                })?
                .is_some();
            if already_consumed {
                return Err(CheckpointStoreError::ResumeAlreadyConsumed {
                    run_id: run_id.to_string(),
                    token: resume_token.to_string(),
                });
            }

            let Some(latest) = self.load_latest_on(tx, run_id)? else {
                return Err(CheckpointStoreError::NotFound {
                    run_id: run_id.to_string(),
                });
            };
            if latest.status != WorkflowRunStatus::Suspended
                || latest.resume_token.as_deref() != Some(resume_token)
            {
                return Err(CheckpointStoreError::ResumeTokenMismatch {
                    run_id: run_id.to_string(),
                    expected: latest.resume_token,
                    provided: resume_token.to_string(),
                });
            }

            // 2. 分配连续的两个事件序号（resumed_seq = snap_seq - 1），严格保持与 InMemory/SessionLog 一致。
            let now = now_unix_ms();
            let resumed_seq = self.next_seq_on(tx, run_id)?;
            let snap_seq = resumed_seq.saturating_add(1);
            let mut next_snapshot = latest;
            next_snapshot.seq = snap_seq;
            next_snapshot.status = WorkflowRunStatus::Running;
            next_snapshot.resume_token = None;
            next_snapshot.updated_at_ms = now;
            let next_snapshot_json = serde_json::to_string(&next_snapshot).map_err(|err| {
                CheckpointStoreError::Serialization {
                    reason: err.to_string(),
                }
            })?;
            let snap_seq_i64 =
                i64::try_from(snap_seq).map_err(|_| CheckpointStoreError::Serialization {
                    reason: format!("snapshot seq {snap_seq} exceeds i64::MAX"),
                })?;

            // 3. 在事务内先执行行级 CAS UPDATE，再写入 consumed_tokens 与事件，任意失败整体回滚。
            let updated = tx
                .execute(
                    &self.contract.cas_consume_resume_snapshot_sql(),
                    &[
                        SqlParam::Text(run_id.to_string()),
                        SqlParam::Text(resume_token.to_string()),
                        SqlParam::BigInt(snap_seq_i64),
                        SqlParam::Text(next_snapshot_json),
                        SqlParam::BigInt(now),
                    ],
                )
                .map_err(|reason| CheckpointStoreError::Io {
                    reason: format!("postgres cas_consume_resume_snapshot failed: {reason}"),
                })?;
            if updated == 0 {
                let consumed_now = tx
                    .query_optional_text(
                        &self.contract.select_consumed_token_sql(),
                        &[
                            SqlParam::Text(run_id.to_string()),
                            SqlParam::Text(resume_token.to_string()),
                        ],
                    )
                    .map_err(|reason| CheckpointStoreError::Io {
                        reason: format!("postgres re-check consumed token failed: {reason}"),
                    })?
                    .is_some();
                if consumed_now {
                    return Err(CheckpointStoreError::ResumeAlreadyConsumed {
                        run_id: run_id.to_string(),
                        token: resume_token.to_string(),
                    });
                }
                let Some(current) = self.load_latest_on(tx, run_id)? else {
                    return Err(CheckpointStoreError::NotFound {
                        run_id: run_id.to_string(),
                    });
                };
                return Err(CheckpointStoreError::ResumeTokenMismatch {
                    run_id: run_id.to_string(),
                    expected: current.resume_token,
                    provided: resume_token.to_string(),
                });
            }

            let inserted = tx
                .execute(
                    &self.contract.insert_consumed_token_sql(),
                    &[
                        SqlParam::Text(run_id.to_string()),
                        SqlParam::Text(resume_token.to_string()),
                        SqlParam::BigInt(now),
                    ],
                )
                .map_err(|reason| CheckpointStoreError::Io {
                    reason: format!("postgres insert consumed token failed: {reason}"),
                })?;
            if inserted == 0 {
                return Err(CheckpointStoreError::ResumeAlreadyConsumed {
                    run_id: run_id.to_string(),
                    token: resume_token.to_string(),
                });
            }

            // 4. 追写 Resumed 与 Running Snapshot 事件。
            self.insert_event_on(
                tx,
                run_id,
                &WorkflowEvent {
                    seq: resumed_seq,
                    kind: WorkflowEventKind::Resumed,
                    ts_ms: now,
                    payload: json!({
                        "resumeToken": resume_token,
                        "payload": resume_payload.clone(),
                    }),
                },
            )?;
            let snap_payload = serde_json::to_value(&next_snapshot).map_err(|err| {
                CheckpointStoreError::Serialization {
                    reason: err.to_string(),
                }
            })?;
            self.insert_event_on(
                tx,
                run_id,
                &WorkflowEvent {
                    seq: snap_seq,
                    kind: WorkflowEventKind::Snapshot,
                    ts_ms: now,
                    payload: snap_payload,
                },
            )?;
            Ok(next_snapshot)
        })
    }

    fn cancel_if_suspended(
        &self,
        run_id: &str,
        reason: &str,
    ) -> Result<Option<WorkflowSnapshot>, CheckpointStoreError> {
        validate_run_id(run_id)?;
        self.run_tx(|tx| {
            self.lock_run_on(tx, run_id)?;
            let Some(latest) = self.load_latest_on(tx, run_id)? else {
                return Ok(None);
            };
            if latest.status != WorkflowRunStatus::Suspended {
                return Ok(None);
            }
            let now = now_unix_ms();
            let cancelled_seq = self.next_seq_on(tx, run_id)?;
            let snap_seq = cancelled_seq.saturating_add(1);
            let node_id = latest.current_node.clone();
            let mut terminal = latest;
            terminal.seq = snap_seq;
            terminal.status = WorkflowRunStatus::Cancelled;
            terminal.resume_token = None;
            terminal.suspend_record = None;
            terminal.updated_at_ms = now;
            let terminal_json = serde_json::to_string(&terminal).map_err(|err| {
                CheckpointStoreError::Serialization {
                    reason: err.to_string(),
                }
            })?;
            let snap_seq_i64 =
                i64::try_from(snap_seq).map_err(|_| CheckpointStoreError::Serialization {
                    reason: format!("snapshot seq {snap_seq} exceeds i64::MAX"),
                })?;

            let updated = tx
                .execute(
                    &self.contract.cas_cancel_suspended_snapshot_sql(),
                    &[
                        SqlParam::Text(run_id.to_string()),
                        SqlParam::BigInt(snap_seq_i64),
                        SqlParam::Text(terminal_json),
                        SqlParam::BigInt(now),
                    ],
                )
                .map_err(|err| CheckpointStoreError::Io {
                    reason: format!("postgres cas_cancel_suspended_snapshot failed: {err}"),
                })?;
            if updated == 0 {
                return Ok(None);
            }

            self.insert_event_on(
                tx,
                run_id,
                &WorkflowEvent {
                    seq: cancelled_seq,
                    kind: WorkflowEventKind::Cancelled,
                    ts_ms: now,
                    payload: json!({
                        "reason": reason,
                        "nodeId": node_id,
                    }),
                },
            )?;
            let snap_payload = serde_json::to_value(&terminal).map_err(|err| {
                CheckpointStoreError::Serialization {
                    reason: err.to_string(),
                }
            })?;
            self.insert_event_on(
                tx,
                run_id,
                &WorkflowEvent {
                    seq: snap_seq,
                    kind: WorkflowEventKind::Snapshot,
                    ts_ms: now,
                    payload: snap_payload,
                },
            )?;
            Ok(Some(terminal))
        })
    }
}

#[derive(Debug, Default, Clone)]
struct InMemoryPgSnapshotRow {
    seq: i64,
    status: String,
    resume_token: Option<String>,
    snapshot_json: String,
    updated_at_ms: i64,
}

#[derive(Debug, Default, Clone)]
struct InMemoryWorkflowPgState {
    snapshots: HashMap<String, InMemoryPgSnapshotRow>,
    events: HashMap<String, Vec<(i64, String)>>,
    consumed_tokens: HashSet<(String, String)>,
}

/// 进程内 PostgreSQL 工作流 SQL 契约执行器（忠实实现三表参数化 SQL、事务级咨询锁、行级 CAS 与事务回滚语义）。
#[derive(Debug, Default, Clone)]
pub struct InMemoryWorkflowPostgresExecutor {
    state: Arc<Mutex<InMemoryWorkflowPgState>>,
    sql_log: Arc<Mutex<Vec<String>>>,
}

impl InMemoryWorkflowPostgresExecutor {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 返回按执行顺序记录的 SQL 契约日志（用于测试验证事务锁与语句顺序）。
    #[must_use]
    pub fn executed_sql_log(&self) -> Vec<String> {
        self.sql_log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

fn expect_text(params: &[SqlParam], idx: usize) -> Result<&str, String> {
    match params.get(idx) {
        Some(SqlParam::Text(s)) => Ok(s.as_str()),
        other => Err(format!("expected Text at ${}, got {other:?}", idx + 1)),
    }
}

fn expect_bigint(params: &[SqlParam], idx: usize) -> Result<i64, String> {
    match params.get(idx) {
        Some(SqlParam::BigInt(n)) => Ok(*n),
        other => Err(format!("expected BigInt at ${}, got {other:?}", idx + 1)),
    }
}

fn eval_query_optional_text(
    state: &InMemoryWorkflowPgState,
    sql: &str,
    params: &[SqlParam],
) -> Result<Option<String>, String> {
    if sql.starts_with("SELECT COALESCE(MAX(seq) + 1, 0)::TEXT FROM ") {
        let run_id = expect_text(params, 0)?;
        let next = state
            .events
            .get(run_id)
            .and_then(|rows| rows.iter().map(|(seq, _)| *seq).max())
            .map_or(0, |m| m.saturating_add(1));
        return Ok(Some(next.to_string()));
    }
    if sql.starts_with("SELECT snapshot_json FROM ") {
        let run_id = expect_text(params, 0)?;
        return Ok(state
            .snapshots
            .get(run_id)
            .map(|row| row.snapshot_json.clone()));
    }
    if sql.starts_with("SELECT resume_token FROM ") {
        let run_id = expect_text(params, 0)?;
        let token = expect_text(params, 1)?;
        return Ok(state
            .consumed_tokens
            .contains(&(run_id.to_string(), token.to_string()))
            .then(|| token.to_string()));
    }
    Err(format!("unsupported query_optional_text SQL: {sql}"))
}

fn eval_query_text_column(
    state: &InMemoryWorkflowPgState,
    sql: &str,
    params: &[SqlParam],
) -> Result<Vec<String>, String> {
    if sql.starts_with("SELECT event_json FROM ") && sql.contains("AND seq > $2") {
        let run_id = expect_text(params, 0)?;
        let after_seq = expect_bigint(params, 1)?;
        let mut rows = state
            .events
            .get(run_id)
            .map(|v| {
                v.iter()
                    .filter(|(seq, _)| *seq > after_seq)
                    .cloned()
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        rows.sort_by_key(|(seq, _)| *seq);
        return Ok(rows.into_iter().map(|(_, json)| json).collect());
    }
    if sql.starts_with("SELECT event_json FROM ") {
        let run_id = expect_text(params, 0)?;
        let mut rows = state.events.get(run_id).cloned().unwrap_or_default();
        rows.sort_by_key(|(seq, _)| *seq);
        return Ok(rows.into_iter().map(|(_, json)| json).collect());
    }
    Err(format!("unsupported query_text_column SQL: {sql}"))
}

fn eval_execute(
    state: &mut InMemoryWorkflowPgState,
    sql: &str,
    params: &[SqlParam],
) -> Result<u64, String> {
    if sql == "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))" {
        let _lock_key = expect_text(params, 0)?;
        return Ok(0);
    }
    if sql.starts_with("CREATE TABLE IF NOT EXISTS ") {
        return Ok(0);
    }
    if sql.contains("_events\"") && sql.starts_with("INSERT INTO ") {
        let run_id = expect_text(params, 0)?.to_string();
        let seq = expect_bigint(params, 1)?;
        let event_json = expect_text(params, 4)?.to_string();
        let list = state.events.entry(run_id).or_default();
        if list.iter().any(|(existing_seq, _)| *existing_seq == seq) {
            return Err(format!("duplicate primary key (run_id, seq={seq})"));
        }
        list.push((seq, event_json));
        return Ok(1);
    }
    if sql.contains("_snapshots\"") && sql.starts_with("INSERT INTO ") {
        let run_id = expect_text(params, 0)?.to_string();
        let seq = expect_bigint(params, 1)?;
        let status = expect_text(params, 2)?.to_string();
        let raw_token = expect_text(params, 3)?;
        let resume_token = if raw_token.is_empty() {
            None
        } else {
            Some(raw_token.to_string())
        };
        let snapshot_json = expect_text(params, 4)?.to_string();
        let updated_at_ms = expect_bigint(params, 5)?;
        if let Some(existing) = state.snapshots.get(&run_id) {
            if seq <= existing.seq {
                return Ok(0);
            }
        }
        state.snapshots.insert(
            run_id,
            InMemoryPgSnapshotRow {
                seq,
                status,
                resume_token,
                snapshot_json,
                updated_at_ms,
            },
        );
        return Ok(1);
    }
    if sql.contains("_consumed_tokens\"") && sql.starts_with("INSERT INTO ") {
        let run_id = expect_text(params, 0)?.to_string();
        let token = expect_text(params, 1)?.to_string();
        let _consumed_at = expect_bigint(params, 2)?;
        let inserted = state.consumed_tokens.insert((run_id, token));
        return Ok(u64::from(inserted));
    }
    if sql.contains("_snapshots\"")
        && sql.starts_with("UPDATE ")
        && sql.contains("SET status = 'running'")
    {
        let run_id = expect_text(params, 0)?;
        let resume_token = expect_text(params, 1)?;
        let seq = expect_bigint(params, 2)?;
        let snapshot_json = expect_text(params, 3)?.to_string();
        let updated_at_ms = expect_bigint(params, 4)?;
        if let Some(row) = state.snapshots.get_mut(run_id) {
            if row.status == "suspended" && row.resume_token.as_deref() == Some(resume_token) {
                row.status = "running".to_string();
                row.resume_token = None;
                row.seq = seq;
                row.snapshot_json = snapshot_json;
                row.updated_at_ms = updated_at_ms;
                return Ok(1);
            }
        }
        return Ok(0);
    }
    if sql.contains("_snapshots\"")
        && sql.starts_with("UPDATE ")
        && sql.contains("SET status = 'cancelled'")
    {
        let run_id = expect_text(params, 0)?;
        let seq = expect_bigint(params, 1)?;
        let snapshot_json = expect_text(params, 2)?.to_string();
        let updated_at_ms = expect_bigint(params, 3)?;
        if let Some(row) = state.snapshots.get_mut(run_id) {
            if row.status == "suspended" {
                row.status = "cancelled".to_string();
                row.resume_token = None;
                row.seq = seq;
                row.snapshot_json = snapshot_json;
                row.updated_at_ms = updated_at_ms;
                return Ok(1);
            }
        }
        return Ok(0);
    }
    Err(format!("unsupported execute SQL: {sql}"))
}

struct InMemoryTxExecutor {
    staged: Mutex<InMemoryWorkflowPgState>,
    sql_log: Arc<Mutex<Vec<String>>>,
}

impl PostgresQueryExecutor for InMemoryTxExecutor {
    fn query_optional_text(&self, sql: &str, params: &[SqlParam]) -> Result<Option<String>, String> {
        self.sql_log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(sql.to_string());
        let guard = self.staged.lock().unwrap_or_else(PoisonError::into_inner);
        eval_query_optional_text(&guard, sql, params)
    }

    fn query_text_column(&self, sql: &str, params: &[SqlParam]) -> Result<Vec<String>, String> {
        self.sql_log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(sql.to_string());
        let guard = self.staged.lock().unwrap_or_else(PoisonError::into_inner);
        eval_query_text_column(&guard, sql, params)
    }

    fn execute(&self, sql: &str, params: &[SqlParam]) -> Result<u64, String> {
        self.sql_log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(sql.to_string());
        let mut guard = self.staged.lock().unwrap_or_else(PoisonError::into_inner);
        eval_execute(&mut guard, sql, params)
    }

    fn run_in_transaction(
        &self,
        f: &mut dyn FnMut(&dyn PostgresQueryExecutor) -> Result<(), String>,
    ) -> Result<(), String> {
        let mut guard = self.staged.lock().unwrap_or_else(PoisonError::into_inner);
        let nested = InMemoryTxExecutor {
            staged: Mutex::new(guard.clone()),
            sql_log: Arc::clone(&self.sql_log),
        };
        match f(&nested) {
            Ok(()) => {
                *guard = nested
                    .staged
                    .into_inner()
                    .unwrap_or_else(PoisonError::into_inner);
                Ok(())
            }
            Err(err) => Err(err),
        }
    }
}

impl PostgresQueryExecutor for InMemoryWorkflowPostgresExecutor {
    fn query_optional_text(&self, sql: &str, params: &[SqlParam]) -> Result<Option<String>, String> {
        self.sql_log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(sql.to_string());
        let guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        eval_query_optional_text(&guard, sql, params)
    }

    fn query_text_column(&self, sql: &str, params: &[SqlParam]) -> Result<Vec<String>, String> {
        self.sql_log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(sql.to_string());
        let guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        eval_query_text_column(&guard, sql, params)
    }

    fn execute(&self, sql: &str, params: &[SqlParam]) -> Result<u64, String> {
        self.sql_log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(sql.to_string());
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        eval_execute(&mut guard, sql, params)
    }

    fn run_in_transaction(
        &self,
        f: &mut dyn FnMut(&dyn PostgresQueryExecutor) -> Result<(), String>,
    ) -> Result<(), String> {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let tx = InMemoryTxExecutor {
            staged: Mutex::new(guard.clone()),
            sql_log: Arc::clone(&self.sql_log),
        };
        match f(&tx) {
            Ok(()) => {
                *guard = tx.staged.into_inner().unwrap_or_else(PoisonError::into_inner);
                Ok(())
            }
            Err(err) => Err(err),
        }
    }
}
