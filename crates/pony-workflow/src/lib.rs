//! 极简通用工作流引擎（Step 2）。
//!
//! 核心设计原则：
//! - 引擎仅识别唯一节点抽象 [`WorkflowNode`]（返回 `Completed` 或 `Suspended`）与外部 [`Route`]；
//! - 审批/校验门禁（Gate）不再单独抽象，而是通过 5 个宏级 [`pony_protocol::unified_hooks::HookPoint`]
//!   （`BeforeNode` / `AfterNode` / `BeforeRoute` / `OnSuspend` / `OnResume`）实现；
//! - 复用 L0 `pony_storage::session::SessionLogStore` 落盘快照与事件流，支持进程重启后安全恢复；
//! - `FnNode` / `StructuredLlmNode` / `AgentNode` 均为可选节点辅助封装，不引入独立 PTC（`run_code`）。

pub mod engine;
pub mod error;
pub mod helpers;
pub mod hooks;
pub mod node;
pub mod route;
pub mod session_log_store;
pub mod state;
pub mod store;

pub use engine::{WorkflowConfig, WorkflowEngine, DEFAULT_MAX_DEPTH, DEFAULT_MAX_STEPS};
pub use error::{CheckpointStoreError, WorkflowError};
pub use helpers::FnNode;
#[cfg(feature = "agent-node")]
pub use helpers::{build_headless_runtime, AgentNode, AgentNodeConfig};
#[cfg(feature = "llm-node")]
pub use helpers::StructuredLlmNode;
pub use hooks::{apply_macro_patches, MacroHookOutcome, MacroHookRunner};
pub use node::{NodeFuture, SubWorkflowNode, WorkflowNode};
pub use route::{ClosureRoute, ConditionalRoute, Route, StaticRoute};
pub use session_log_store::SessionLogCheckpointStore;
pub use state::{
    EventQuery, NodeOutcome, SuspendOrigin, SuspendRecord, WorkflowContext, WorkflowEvent,
    WorkflowEventKind, WorkflowRunResult, WorkflowRunStatus, WorkflowSnapshot, WorkflowState,
};
pub use store::{InMemoryCheckpointStore, WorkflowCheckpointStore};
