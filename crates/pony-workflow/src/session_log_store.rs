//! 复用 L0 `pony_storage::session::SessionLogStore` 的持久化工作流检查点存储。
//!
//! 每条 `WorkflowSnapshot` 与生命周期事件均以命名空间前缀 `workflow.*` 追写至
//! `<root>/--<cwd>--/<run_id>/session.jsonl`（单行 JSONL + fsync），重启后可通过
//! `load_latest` 与 `consume_resume_token` 原子恢复并杜绝并发双恢复或旧 token 重放。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

use pony_storage::session::{
    LogStoreError, LogWriter, NewSessionLogEvent, SessionLogMeta, SessionLogStore,
};
use serde_json::{json, Value};

use crate::error::CheckpointStoreError;
use crate::state::{
    now_unix_ms, EventQuery, WorkflowEvent, WorkflowEventKind, WorkflowRunStatus, WorkflowSnapshot,
};
use crate::store::WorkflowCheckpointStore;

const KIND_SNAPSHOT: &str = "workflow.snapshot";
const KIND_NODE_STARTED: &str = "workflow.node_started";
const KIND_NODE_DELTA: &str = "workflow.node_delta";
const KIND_NODE_COMPLETED: &str = "workflow.node_completed";
const KIND_NODE_FAILED: &str = "workflow.node_failed";
const KIND_SUSPENDED: &str = "workflow.suspended";
const KIND_RESUMED: &str = "workflow.resumed";
const KIND_CANCELLED: &str = "workflow.cancelled";

fn kind_to_wire(kind: WorkflowEventKind) -> &'static str {
    match kind {
        WorkflowEventKind::Snapshot => KIND_SNAPSHOT,
        WorkflowEventKind::NodeStarted => KIND_NODE_STARTED,
        WorkflowEventKind::NodeDelta => KIND_NODE_DELTA,
        WorkflowEventKind::NodeCompleted => KIND_NODE_COMPLETED,
        WorkflowEventKind::NodeFailed => KIND_NODE_FAILED,
        WorkflowEventKind::Suspended => KIND_SUSPENDED,
        WorkflowEventKind::Resumed => KIND_RESUMED,
        WorkflowEventKind::Cancelled => KIND_CANCELLED,
    }
}

fn wire_to_kind(wire: &str) -> Option<WorkflowEventKind> {
    match wire {
        KIND_SNAPSHOT => Some(WorkflowEventKind::Snapshot),
        KIND_NODE_STARTED => Some(WorkflowEventKind::NodeStarted),
        KIND_NODE_DELTA => Some(WorkflowEventKind::NodeDelta),
        KIND_NODE_COMPLETED => Some(WorkflowEventKind::NodeCompleted),
        KIND_NODE_FAILED => Some(WorkflowEventKind::NodeFailed),
        KIND_SUSPENDED => Some(WorkflowEventKind::Suspended),
        KIND_RESUMED => Some(WorkflowEventKind::Resumed),
        KIND_CANCELLED => Some(WorkflowEventKind::Cancelled),
        _ => None,
    }
}

fn is_terminal_status(status: WorkflowRunStatus) -> bool {
    matches!(
        status,
        WorkflowRunStatus::Completed | WorkflowRunStatus::Failed | WorkflowRunStatus::Cancelled
    )
}

fn map_log_error(run_id: &str, err: LogStoreError) -> CheckpointStoreError {
    match err {
        LogStoreError::InvalidSessionId { .. } => CheckpointStoreError::InvalidRunId {
            run_id: run_id.to_string(),
            reason: err.to_string(),
        },
        LogStoreError::SessionNotFound { .. } => CheckpointStoreError::NotFound {
            run_id: run_id.to_string(),
        },
        LogStoreError::Locked { .. } => CheckpointStoreError::Locked {
            run_id: run_id.to_string(),
        },
        LogStoreError::Serialize { .. } => CheckpointStoreError::Serialization {
            reason: err.to_string(),
        },
        other => CheckpointStoreError::Io {
            reason: other.to_string(),
        },
    }
}

/// 基于 `pony_storage::session::SessionLogStore` 的持久化检查点后端。
#[derive(Debug)]
pub struct SessionLogCheckpointStore {
    log_store: SessionLogStore,
    cwd: String,
    writers: Mutex<HashMap<String, LogWriter>>,
}

impl SessionLogCheckpointStore {
    #[must_use]
    pub fn new(root: impl Into<PathBuf>, cwd: impl Into<String>) -> Self {
        Self {
            log_store: SessionLogStore::new(root),
            cwd: cwd.into(),
            writers: Mutex::new(HashMap::new()),
        }
    }

    #[must_use]
    pub fn with_current_cwd(root: impl Into<PathBuf>) -> Self {
        let cwd = std::env::current_dir().ok().map_or_else(
            || ".".to_string(),
            |p| p.to_string_lossy().into_owned(),
        );
        Self::new(root, cwd)
    }

    /// 显式释放指定 `run_id` 持有的文件句柄与 OS 锁（终态写入后也会自动释放）。
    pub fn release_writer(&self, run_id: &str) {
        let mut guard = self.writers.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.remove(run_id);
    }

    fn ensure_writer<'a>(
        &self,
        writers: &'a mut HashMap<String, LogWriter>,
        run_id: &str,
    ) -> Result<&'a mut LogWriter, CheckpointStoreError> {
        if !writers.contains_key(run_id) {
            let meta = SessionLogMeta::new(run_id, &self.cwd);
            let writer = self
                .log_store
                .open_write(run_id, &meta)
                .map_err(|err| map_log_error(run_id, err))?;
            writers.insert(run_id.to_string(), writer);
        }
        writers.get_mut(run_id).ok_or_else(|| CheckpointStoreError::Io {
            reason: format!("writer missing after open for `{run_id}`"),
        })
    }

    fn read_raw_events(
        &self,
        run_id: &str,
        after_seq: Option<u64>,
    ) -> Result<Vec<pony_storage::session::SessionLogEvent>, CheckpointStoreError> {
        match self.log_store.open_read(run_id, after_seq) {
            Ok(mut reader) => reader
                .collect_events()
                .map_err(|err| map_log_error(run_id, err)),
            Err(LogStoreError::SessionNotFound { .. }) => Ok(Vec::new()),
            Err(err) => Err(map_log_error(run_id, err)),
        }
    }
}

impl WorkflowCheckpointStore for SessionLogCheckpointStore {
    fn save_snapshot(&self, snapshot: &WorkflowSnapshot) -> Result<u64, CheckpointStoreError> {
        let mut guard = self.writers.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let writer = self.ensure_writer(&mut guard, &snapshot.run_id)?;
        let expected_seq = writer.next_seq();
        let mut stored = snapshot.clone();
        stored.seq = expected_seq;
        let payload = serde_json::to_value(&stored).map_err(|err| {
            CheckpointStoreError::Serialization {
                reason: err.to_string(),
            }
        })?;
        let event = NewSessionLogEvent::new(KIND_SNAPSHOT, payload);
        let seq = writer
            .append_one(event)
            .map_err(|err| map_log_error(&snapshot.run_id, err))?;
        if is_terminal_status(snapshot.status) {
            guard.remove(&snapshot.run_id);
        }
        Ok(seq)
    }

    fn load_latest(&self, run_id: &str) -> Result<Option<WorkflowSnapshot>, CheckpointStoreError> {
        let raw = self.read_raw_events(run_id, None)?;
        let mut latest: Option<WorkflowSnapshot> = None;
        for ev in raw {
            if ev.kind == KIND_SNAPSHOT {
                let mut snap: WorkflowSnapshot =
                    serde_json::from_value(ev.payload).map_err(|err| {
                        CheckpointStoreError::Serialization {
                            reason: err.to_string(),
                        }
                    })?;
                snap.seq = ev.seq;
                latest = Some(snap);
            }
        }
        Ok(latest)
    }

    fn append_event(
        &self,
        run_id: &str,
        kind: WorkflowEventKind,
        payload: Value,
    ) -> Result<u64, CheckpointStoreError> {
        let mut guard = self.writers.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let writer = self.ensure_writer(&mut guard, run_id)?;
        let event = NewSessionLogEvent::new(kind_to_wire(kind), payload);
        writer
            .append_one(event)
            .map_err(|err| map_log_error(run_id, err))
    }

    fn list_events(
        &self,
        run_id: &str,
        query: EventQuery,
    ) -> Result<Vec<WorkflowEvent>, CheckpointStoreError> {
        let after_seq = match query {
            EventQuery::All => None,
            EventQuery::AfterSeq(seq) => Some(seq),
        };
        let raw = self.read_raw_events(run_id, after_seq)?;
        let mut out = Vec::with_capacity(raw.len());
        for ev in raw {
            if let Some(kind) = wire_to_kind(&ev.kind) {
                out.push(WorkflowEvent {
                    seq: ev.seq,
                    kind,
                    ts_ms: ev.ts,
                    payload: ev.payload,
                });
            }
        }
        Ok(out)
    }

    fn consume_resume_token(
        &self,
        run_id: &str,
        resume_token: &str,
        resume_payload: Value,
    ) -> Result<WorkflowSnapshot, CheckpointStoreError> {
        // 先在互斥锁内确认日志文件已存在，杜绝不存在的 run_id 触发建目录/建空文件并泄漏锁与 FD。
        let mut guard = self.writers.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !guard.contains_key(run_id) && self.log_store.find_log_path(run_id).is_none() {
            return Err(CheckpointStoreError::NotFound {
                run_id: run_id.to_string(),
            });
        }
        let writer = self.ensure_writer(&mut guard, run_id)?;

        let raw = self.read_raw_events(run_id, None)?;
        let mut latest: Option<WorkflowSnapshot> = None;
        for ev in raw {
            if ev.kind == KIND_RESUMED {
                if ev.payload.get("resumeToken").and_then(Value::as_str) == Some(resume_token) {
                    return Err(CheckpointStoreError::ResumeAlreadyConsumed {
                        run_id: run_id.to_string(),
                        token: resume_token.to_string(),
                    });
                }
            } else if ev.kind == KIND_SNAPSHOT {
                let mut snap: WorkflowSnapshot =
                    serde_json::from_value(ev.payload).map_err(|err| {
                        CheckpointStoreError::Serialization {
                            reason: err.to_string(),
                        }
                    })?;
                snap.seq = ev.seq;
                latest = Some(snap);
            }
        }

        let Some(mut next_snapshot) = latest else {
            return Err(CheckpointStoreError::NotFound {
                run_id: run_id.to_string(),
            });
        };
        if next_snapshot.status != WorkflowRunStatus::Suspended
            || next_snapshot.resume_token.as_deref() != Some(resume_token)
        {
            return Err(CheckpointStoreError::ResumeTokenMismatch {
                run_id: run_id.to_string(),
                expected: next_snapshot.resume_token,
                provided: resume_token.to_string(),
            });
        }

        let resumed_ev = NewSessionLogEvent::new(
            KIND_RESUMED,
            json!({
                "resumeToken": resume_token,
                "payload": resume_payload,
            }),
        );
        let snap_seq = writer.next_seq().saturating_add(1);
        next_snapshot.seq = snap_seq;
        next_snapshot.status = WorkflowRunStatus::Running;
        next_snapshot.resume_token = None;
        next_snapshot.updated_at_ms = now_unix_ms();
        let snap_payload = serde_json::to_value(&next_snapshot).map_err(|err| {
            CheckpointStoreError::Serialization {
                reason: err.to_string(),
            }
        })?;
        let snap_ev = NewSessionLogEvent::new(KIND_SNAPSHOT, snap_payload);

        // 单批原子追写 + fsync，确保崩溃恢复后 token 永久已消费。
        writer
            .append(&[resumed_ev, snap_ev])
            .map_err(|err| map_log_error(run_id, err))?;

        Ok(next_snapshot)
    }

    fn cancel_if_suspended(
        &self,
        run_id: &str,
        reason: &str,
    ) -> Result<Option<WorkflowSnapshot>, CheckpointStoreError> {
        let mut guard = self.writers.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !guard.contains_key(run_id) && self.log_store.find_log_path(run_id).is_none() {
            return Ok(None);
        }
        let writer = self.ensure_writer(&mut guard, run_id)?;
        let raw = self.read_raw_events(run_id, None)?;
        let mut latest: Option<WorkflowSnapshot> = None;
        for ev in raw {
            if ev.kind == KIND_SNAPSHOT {
                let mut snap: WorkflowSnapshot =
                    serde_json::from_value(ev.payload).map_err(|err| {
                        CheckpointStoreError::Serialization {
                            reason: err.to_string(),
                        }
                    })?;
                snap.seq = ev.seq;
                latest = Some(snap);
            }
        }
        let Some(mut next_snapshot) = latest else {
            return Ok(None);
        };
        if next_snapshot.status != WorkflowRunStatus::Suspended {
            return Ok(None);
        }

        let cancelled_ev = NewSessionLogEvent::new(
            KIND_CANCELLED,
            json!({
                "reason": reason,
                "nodeId": next_snapshot.current_node,
            }),
        );
        let snap_seq = writer.next_seq().saturating_add(1);
        next_snapshot.seq = snap_seq;
        next_snapshot.status = WorkflowRunStatus::Cancelled;
        next_snapshot.resume_token = None;
        next_snapshot.suspend_record = None;
        next_snapshot.updated_at_ms = now_unix_ms();
        let snap_payload = serde_json::to_value(&next_snapshot).map_err(|err| {
            CheckpointStoreError::Serialization {
                reason: err.to_string(),
            }
        })?;
        let snap_ev = NewSessionLogEvent::new(KIND_SNAPSHOT, snap_payload);

        writer
            .append(&[cancelled_ev, snap_ev])
            .map_err(|err| map_log_error(run_id, err))?;
        guard.remove(run_id);

        Ok(Some(next_snapshot))
    }
}
