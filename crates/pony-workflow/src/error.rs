//! 工作流执行与持久化存储错误类型。

use std::fmt;

use pony_protocol::unified_hooks::HookError;

use crate::state::WorkflowRunStatus;

/// 检查点与事件日志存储错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckpointStoreError {
    NotFound {
        run_id: String,
    },
    InvalidRunId {
        run_id: String,
        reason: String,
    },
    Locked {
        run_id: String,
    },
    ResumeTokenMismatch {
        run_id: String,
        expected: Option<String>,
        provided: String,
    },
    ResumeAlreadyConsumed {
        run_id: String,
        token: String,
    },
    Serialization {
        reason: String,
    },
    Io {
        reason: String,
    },
}

impl fmt::Display for CheckpointStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound { run_id } => write!(f, "workflow run `{run_id}` not found"),
            Self::InvalidRunId { run_id, reason } => {
                write!(f, "invalid workflow run id `{run_id}`: {reason}")
            }
            Self::Locked { run_id } => write!(f, "workflow run `{run_id}` log is locked"),
            Self::ResumeTokenMismatch {
                run_id,
                expected,
                provided,
            } => write!(
                f,
                "resume token mismatch for `{run_id}`: expected {expected:?}, got `{provided}`"
            ),
            Self::ResumeAlreadyConsumed { run_id, token } => {
                write!(f, "resume token `{token}` for `{run_id}` was already consumed")
            }
            Self::Serialization { reason } => write!(f, "checkpoint serialization error: {reason}"),
            Self::Io { reason } => write!(f, "checkpoint I/O error: {reason}"),
        }
    }
}

impl std::error::Error for CheckpointStoreError {}

/// 工作流引擎统一错误类型。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkflowError {
    NodeNotFound {
        node_id: String,
    },
    DuplicateNode {
        node_id: String,
    },
    MaxStepsExceeded {
        run_id: String,
        max_steps: usize,
        last_node: String,
    },
    MaxDepthExceeded {
        run_id: String,
        max_depth: usize,
        node_id: String,
    },
    InvalidResumeToken {
        run_id: String,
        expected: Option<String>,
        actual: String,
    },
    RunNotSuspended {
        run_id: String,
    },
    RunNotFound {
        run_id: String,
    },
    NodeFailed {
        node_id: String,
        message: String,
    },
    Hook(HookError),
    HookDenied {
        hook_id: String,
        code: Option<String>,
        reason: String,
    },
    HookTerminated {
        hook_id: String,
        code: Option<String>,
        reason: String,
    },
    InvalidPatch {
        reason: String,
    },
    Cancelled {
        run_id: String,
        reason: String,
    },
    RunAlreadyTerminal {
        run_id: String,
        status: WorkflowRunStatus,
    },
    Store(CheckpointStoreError),
}

impl fmt::Display for WorkflowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NodeNotFound { node_id } => write!(f, "workflow node `{node_id}` not found"),
            Self::DuplicateNode { node_id } => write!(f, "duplicate workflow node `{node_id}`"),
            Self::MaxStepsExceeded {
                run_id,
                max_steps,
                last_node,
            } => write!(
                f,
                "workflow `{run_id}` exceeded max_steps ({max_steps}) at node `{last_node}`"
            ),
            Self::MaxDepthExceeded {
                run_id,
                max_depth,
                node_id,
            } => write!(
                f,
                "workflow `{run_id}` exceeded max_depth ({max_depth}) entering `{node_id}`"
            ),
            Self::InvalidResumeToken {
                run_id,
                expected,
                actual,
            } => write!(
                f,
                "invalid resume token for `{run_id}`: expected {expected:?}, got `{actual}`"
            ),
            Self::RunNotSuspended { run_id } => write!(f, "workflow `{run_id}` is not suspended"),
            Self::RunNotFound { run_id } => write!(f, "workflow `{run_id}` not found"),
            Self::NodeFailed { node_id, message } => {
                write!(f, "workflow node `{node_id}` failed: {message}")
            }
            Self::Hook(err) => write!(f, "workflow hook error: {err}"),
            Self::HookDenied {
                hook_id,
                code,
                reason,
            } => write!(f, "workflow denied by hook `{hook_id}` ({code:?}): {reason}"),
            Self::HookTerminated {
                hook_id,
                code,
                reason,
            } => write!(f, "workflow terminated by hook `{hook_id}` ({code:?}): {reason}"),
            Self::InvalidPatch { reason } => write!(f, "invalid workflow hook patch: {reason}"),
            Self::Cancelled { run_id, reason } => {
                write!(f, "workflow `{run_id}` cancelled: {reason}")
            }
            Self::RunAlreadyTerminal { run_id, status } => {
                write!(f, "workflow `{run_id}` is already in terminal status `{status:?}`")
            }
            Self::Store(err) => write!(f, "workflow store error: {err}"),
        }
    }
}

impl std::error::Error for WorkflowError {}

impl From<HookError> for WorkflowError {
    fn from(err: HookError) -> Self {
        Self::Hook(err)
    }
}

impl From<CheckpointStoreError> for WorkflowError {
    fn from(err: CheckpointStoreError) -> Self {
        match err {
            CheckpointStoreError::ResumeTokenMismatch {
                run_id,
                expected,
                provided,
            } => Self::InvalidResumeToken {
                run_id,
                expected,
                actual: provided,
            },
            CheckpointStoreError::NotFound { run_id } => Self::RunNotFound { run_id },
            other => Self::Store(other),
        }
    }
}
