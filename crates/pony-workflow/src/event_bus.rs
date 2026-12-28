//! 进程内工作流实时事件总线（[`WorkflowEventBus`]）。
//!
//! 供 [`crate::WorkflowEngine`] 在每次检查点/事件落盘后同步广播给实时订阅者
//! （例如 `pony-http` 的 SSE 端点 `GET /v1/workflows/runs/{run_id}/events`），
//! 与持久化存储 `WorkflowCheckpointStore` 严格共享同一单调递增 `seq`，
//! 支持「先订阅后回放、按 `seq` 去重、`Lagged` 时从存储追平」的零丢事件语义。

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

use tokio::sync::broadcast;

use crate::state::WorkflowEvent;

/// 每个 `run_id` 广播通道默认缓冲容量。
pub const DEFAULT_EVENT_BUS_CAPACITY: usize = 256;

/// 进程内按 `run_id` 隔离的工作流事件广播总线。
#[derive(Debug)]
pub struct WorkflowEventBus {
    capacity: usize,
    channels: Mutex<HashMap<String, broadcast::Sender<WorkflowEvent>>>,
}

impl Default for WorkflowEventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkflowEventBus {
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_EVENT_BUS_CAPACITY)
    }

    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(16),
            channels: Mutex::new(HashMap::new()),
        }
    }

    /// 订阅指定 `run_id` 的实时事件流。
    pub fn subscribe(&self, run_id: &str) -> broadcast::Receiver<WorkflowEvent> {
        let mut guard = self
            .channels
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let sender = guard
            .entry(run_id.to_string())
            .or_insert_with(|| broadcast::channel(self.capacity).0);
        sender.subscribe()
    }

    /// 向当前活跃订阅者广播一条已持久化事件（无订阅者时零开销返回）。
    pub fn publish(&self, run_id: &str, event: WorkflowEvent) {
        let sender = {
            let guard = self
                .channels
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            guard.get(run_id).cloned()
        };
        if let Some(tx) = sender {
            let _ = tx.send(event);
        }
    }

    /// 当 `run_id` 无活跃订阅者时回收其通道，防止长运行进程内存无限增长。
    pub fn prune_if_idle(&self, run_id: &str) {
        let mut guard = self
            .channels
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if guard
            .get(run_id)
            .is_some_and(|tx| tx.receiver_count() == 0)
        {
            guard.remove(run_id);
        }
    }

    /// 返回当前已分配通道数量（便于观测与测试）。
    #[must_use]
    pub fn active_channel_count(&self) -> usize {
        self.channels
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }
}
