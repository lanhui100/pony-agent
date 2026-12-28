//! 工作流状态、节点返回、挂起记录与快照/事件模型。

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// 跨节点、跨挂起恢复边界持久化的工作流状态。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowState {
    #[serde(default = "default_json_object")]
    pub data: Value,
    #[serde(default)]
    pub metadata: BTreeMap<String, Value>,
}

fn default_json_object() -> Value {
    Value::Object(Map::new())
}

impl Default for WorkflowState {
    fn default() -> Self {
        Self {
            data: default_json_object(),
            metadata: BTreeMap::new(),
        }
    }
}

impl WorkflowState {
    #[must_use]
    pub fn from_data(data: Value) -> Self {
        Self {
            data,
            metadata: BTreeMap::new(),
        }
    }
}

/// 传入每个 [`crate::WorkflowNode::execute`] 的执行上下文。
#[derive(Clone, Debug)]
pub struct WorkflowContext {
    pub run_id: String,
    pub session_id: String,
    pub current_node: String,
    pub step_index: usize,
    pub depth: usize,
    pub state: WorkflowState,
    /// 仅内存瞬态字段，不落盘快照。
    pub ephemeral: BTreeMap<String, Value>,
    /// `resume()` 后首次进入节点时携带的恢复载荷。
    pub resume_payload: Option<Value>,
    /// 协作式取消标志（取消协调器触发时置 `true`，供长耗时或 `spawn_blocking` 节点主动感知退出）。
    pub cancel_flag: Arc<AtomicBool>,
}

impl WorkflowContext {
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancel_flag.load(Ordering::SeqCst)
    }
}

/// 节点执行的唯一二元返回契约：`Completed` 或 `Suspended`。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum NodeOutcome {
    Completed {
        output: Value,
    },
    Suspended {
        reason: String,
        resume_token: String,
        payload: Value,
    },
}

/// 标识挂起发生在生命周期的哪个阶段，供 `resume()` 精确续跑而不重复执行已完成的副作用节点。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuspendOrigin {
    BeforeNodeHook,
    NodeExecution,
    AfterNodeHook,
    BeforeRouteHook,
}

/// 挂起时的完整可序列化记录。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SuspendRecord {
    pub run_id: String,
    pub suspended_at_node: String,
    pub resume_token: String,
    pub reason: String,
    pub payload: Value,
    pub step_index: usize,
    pub depth: usize,
    pub state: WorkflowState,
    pub origin: SuspendOrigin,
    /// 若挂起发生在 `AfterNodeHook` / `BeforeRouteHook`，保存已完成节点的输出供恢复后继续路由。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_output: Option<Value>,
}

/// 工作流单次运行状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowRunStatus {
    Running,
    Suspended,
    Completed,
    Failed,
    Cancelled,
}

impl WorkflowRunStatus {
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

/// 持久化在检查点存储中的权威快照。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowSnapshot {
    pub run_id: String,
    pub workflow_id: String,
    pub seq: u64,
    pub status: WorkflowRunStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_node: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suspend_record: Option<SuspendRecord>,
    pub state: WorkflowState,
    pub step_index: usize,
    pub depth: usize,
    pub updated_at_ms: i64,
}

/// 追写审计/重放事件。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowEvent {
    pub seq: u64,
    pub kind: WorkflowEventKind,
    pub ts_ms: i64,
    pub payload: Value,
}

/// 工作流事件类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowEventKind {
    Snapshot,
    NodeStarted,
    NodeDelta,
    NodeCompleted,
    NodeFailed,
    Suspended,
    Resumed,
    Cancelled,
}

impl WorkflowEventKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Snapshot => "snapshot",
            Self::NodeStarted => "node_started",
            Self::NodeDelta => "node_delta",
            Self::NodeCompleted => "node_completed",
            Self::NodeFailed => "node_failed",
            Self::Suspended => "suspended",
            Self::Resumed => "resumed",
            Self::Cancelled => "cancelled",
        }
    }
}

impl WorkflowEvent {
    /// 判断该事件是否标志着本次工作流运行进入终态（`completed` / `failed` / `cancelled`）。
    #[must_use]
    pub fn is_terminal(&self) -> bool {
        matches!(self.kind, WorkflowEventKind::Snapshot)
            && matches!(
                self.payload.get("status").and_then(Value::as_str),
                Some("completed" | "failed" | "cancelled")
            )
    }
}

/// 事件查询范围（避免布尔参数）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventQuery {
    All,
    AfterSeq(u64),
}

/// 工作流引擎 `start` / `resume` 的返回结果。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum WorkflowRunResult {
    Completed {
        run_id: String,
        final_node: String,
        output: Value,
        state: WorkflowState,
        steps_executed: usize,
    },
    Suspended {
        record: SuspendRecord,
    },
}

/// 返回当前 Unix 毫秒时间戳。
#[must_use]
pub fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}
