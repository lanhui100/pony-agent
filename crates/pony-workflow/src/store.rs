//! 工作流检查点与事件流存储抽象及内存后端实现。

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::error::CheckpointStoreError;
use crate::state::{
    now_unix_ms, EventQuery, WorkflowEvent, WorkflowEventKind, WorkflowRunStatus, WorkflowSnapshot,
};

/// 工作流权威检查点与事件流存储契约。
pub trait WorkflowCheckpointStore: Send + Sync + fmt::Debug {
    fn save_snapshot(&self, snapshot: &WorkflowSnapshot) -> Result<u64, CheckpointStoreError>;

    fn load_latest(&self, run_id: &str) -> Result<Option<WorkflowSnapshot>, CheckpointStoreError>;

    fn append_event(
        &self,
        run_id: &str,
        kind: WorkflowEventKind,
        payload: Value,
    ) -> Result<u64, CheckpointStoreError>;

    fn list_events(
        &self,
        run_id: &str,
        query: EventQuery,
    ) -> Result<Vec<WorkflowEvent>, CheckpointStoreError>;

    /// 原子校验 `resume_token` 与最新 `Suspended` 快照匹配，并将其标记为已消费，防止并发双恢复或旧 token 重放。
    fn consume_resume_token(
        &self,
        run_id: &str,
        resume_token: &str,
        resume_payload: Value,
    ) -> Result<WorkflowSnapshot, CheckpointStoreError>;

    /// 原子条件取消：仅当最新快照处于 `Suspended` 时翻转为 `Cancelled` 并追写 `Cancelled` + `Snapshot` 事件；
    /// 若当前非 `Suspended`（例如已被并发 `resume()` 消费或已终态）则返回 `Ok(None)` 绝不覆写。
    fn cancel_if_suspended(
        &self,
        run_id: &str,
        reason: &str,
    ) -> Result<Option<WorkflowSnapshot>, CheckpointStoreError>;
}

#[derive(Debug, Default)]
struct InMemoryRunLog {
    next_seq: u64,
    latest: Option<WorkflowSnapshot>,
    events: Vec<WorkflowEvent>,
    consumed_tokens: Vec<String>,
}

/// 进程内线程安全检查点存储（单测与短生命周期场景默认实现）。
#[derive(Debug, Default, Clone)]
pub struct InMemoryCheckpointStore {
    runs: Arc<Mutex<HashMap<String, InMemoryRunLog>>>,
}

impl InMemoryCheckpointStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl WorkflowCheckpointStore for InMemoryCheckpointStore {
    fn save_snapshot(&self, snapshot: &WorkflowSnapshot) -> Result<u64, CheckpointStoreError> {
        let mut guard = self.runs.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = guard.entry(snapshot.run_id.clone()).or_default();
        let seq = entry.next_seq;
        entry.next_seq = entry.next_seq.saturating_add(1);
        let mut stored = snapshot.clone();
        stored.seq = seq;
        let payload = serde_json::to_value(&stored).map_err(|err| {
            CheckpointStoreError::Serialization {
                reason: err.to_string(),
            }
        })?;
        entry.events.push(WorkflowEvent {
            seq,
            kind: WorkflowEventKind::Snapshot,
            ts_ms: now_unix_ms(),
            payload,
        });
        entry.latest = Some(stored);
        Ok(seq)
    }

    fn load_latest(&self, run_id: &str) -> Result<Option<WorkflowSnapshot>, CheckpointStoreError> {
        let guard = self.runs.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(guard.get(run_id).and_then(|run| run.latest.clone()))
    }

    fn append_event(
        &self,
        run_id: &str,
        kind: WorkflowEventKind,
        payload: Value,
    ) -> Result<u64, CheckpointStoreError> {
        let mut guard = self.runs.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = guard.entry(run_id.to_string()).or_default();
        let seq = entry.next_seq;
        entry.next_seq = entry.next_seq.saturating_add(1);
        entry.events.push(WorkflowEvent {
            seq,
            kind,
            ts_ms: now_unix_ms(),
            payload,
        });
        Ok(seq)
    }

    fn list_events(
        &self,
        run_id: &str,
        query: EventQuery,
    ) -> Result<Vec<WorkflowEvent>, CheckpointStoreError> {
        let guard = self.runs.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(run) = guard.get(run_id) else {
            return Ok(Vec::new());
        };
        let events = match query {
            EventQuery::All => run.events.clone(),
            EventQuery::AfterSeq(seq) => run
                .events
                .iter()
                .filter(|ev| ev.seq > seq)
                .cloned()
                .collect(),
        };
        Ok(events)
    }

    fn consume_resume_token(
        &self,
        run_id: &str,
        resume_token: &str,
        resume_payload: Value,
    ) -> Result<WorkflowSnapshot, CheckpointStoreError> {
        let mut guard = self.runs.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(run) = guard.get_mut(run_id) else {
            return Err(CheckpointStoreError::NotFound {
                run_id: run_id.to_string(),
            });
        };
        if run.consumed_tokens.iter().any(|t| t == resume_token) {
            return Err(CheckpointStoreError::ResumeAlreadyConsumed {
                run_id: run_id.to_string(),
                token: resume_token.to_string(),
            });
        }
        let Some(latest) = run.latest.clone() else {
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
        run.consumed_tokens.push(resume_token.to_string());
        let resumed_seq = run.next_seq;
        run.next_seq = run.next_seq.saturating_add(1);
        run.events.push(WorkflowEvent {
            seq: resumed_seq,
            kind: WorkflowEventKind::Resumed,
            ts_ms: now_unix_ms(),
            payload: json!({
                "resumeToken": resume_token,
                "payload": resume_payload,
            }),
        });
        let snap_seq = run.next_seq;
        run.next_seq = run.next_seq.saturating_add(1);
        let mut next_snapshot = latest;
        next_snapshot.seq = snap_seq;
        next_snapshot.status = WorkflowRunStatus::Running;
        next_snapshot.resume_token = None;
        next_snapshot.updated_at_ms = now_unix_ms();
        let snap_payload = serde_json::to_value(&next_snapshot).map_err(|err| {
            CheckpointStoreError::Serialization {
                reason: err.to_string(),
            }
        })?;
        run.events.push(WorkflowEvent {
            seq: snap_seq,
            kind: WorkflowEventKind::Snapshot,
            ts_ms: next_snapshot.updated_at_ms,
            payload: snap_payload,
        });
        run.latest = Some(next_snapshot.clone());
        Ok(next_snapshot)
    }

    fn cancel_if_suspended(
        &self,
        run_id: &str,
        reason: &str,
    ) -> Result<Option<WorkflowSnapshot>, CheckpointStoreError> {
        let mut guard = self.runs.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(run) = guard.get_mut(run_id) else {
            return Ok(None);
        };
        let Some(latest) = run.latest.clone() else {
            return Ok(None);
        };
        if latest.status != WorkflowRunStatus::Suspended {
            return Ok(None);
        }
        let now = now_unix_ms();
        let cancel_seq = run.next_seq;
        run.next_seq = run.next_seq.saturating_add(1);
        run.events.push(WorkflowEvent {
            seq: cancel_seq,
            kind: WorkflowEventKind::Cancelled,
            ts_ms: now,
            payload: json!({
                "reason": reason,
                "nodeId": latest.current_node,
            }),
        });
        let snap_seq = run.next_seq;
        run.next_seq = run.next_seq.saturating_add(1);
        let mut next_snapshot = latest;
        next_snapshot.seq = snap_seq;
        next_snapshot.status = WorkflowRunStatus::Cancelled;
        next_snapshot.resume_token = None;
        next_snapshot.suspend_record = None;
        next_snapshot.updated_at_ms = now;
        let snap_payload = serde_json::to_value(&next_snapshot).map_err(|err| {
            CheckpointStoreError::Serialization {
                reason: err.to_string(),
            }
        })?;
        run.events.push(WorkflowEvent {
            seq: snap_seq,
            kind: WorkflowEventKind::Snapshot,
            ts_ms: now,
            payload: snap_payload,
        });
        run.latest = Some(next_snapshot.clone());
        Ok(Some(next_snapshot))
    }
}
