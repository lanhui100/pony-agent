//! 唯一核心节点抽象 [`WorkflowNode`] 与可组合子图节点 [`SubWorkflowNode`]。

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::{json, Value};
use uuid::Uuid;

use crate::engine::WorkflowEngine;
use crate::error::WorkflowError;
use crate::state::{NodeOutcome, WorkflowContext, WorkflowRunResult};

/// 对象安全的异步节点 Future 别名（零 `async-trait` 依赖）。
pub type NodeFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 工作流引擎识别的唯一节点抽象。
pub trait WorkflowNode: Send + Sync + fmt::Debug {
    fn id(&self) -> &str;

    fn execute<'a>(
        &'a self,
        ctx: &'a mut WorkflowContext,
    ) -> NodeFuture<'a, Result<NodeOutcome, WorkflowError>>;
}

/// 可组合子图节点：将整个子 [`WorkflowEngine`] 封装为一个普通 [`WorkflowNode`]，内置嵌套深度守卫与子图挂起恢复支持。
#[derive(Clone, Debug)]
pub struct SubWorkflowNode {
    node_id: String,
    entry_node: String,
    engine: Arc<WorkflowEngine>,
    max_depth: usize,
}

impl SubWorkflowNode {
    #[must_use]
    pub fn new(
        node_id: impl Into<String>,
        entry_node: impl Into<String>,
        engine: Arc<WorkflowEngine>,
        max_depth: usize,
    ) -> Self {
        Self {
            node_id: node_id.into(),
            entry_node: entry_node.into(),
            engine,
            max_depth,
        }
    }

    fn pending_metadata_key(&self) -> String {
        format!("__subwf.{}.pending", self.node_id)
    }
}

impl WorkflowNode for SubWorkflowNode {
    fn id(&self) -> &str {
        &self.node_id
    }

    fn execute<'a>(
        &'a self,
        ctx: &'a mut WorkflowContext,
    ) -> NodeFuture<'a, Result<NodeOutcome, WorkflowError>> {
        Box::pin(async move {
            let next_depth = ctx.depth.saturating_add(1);
            if next_depth > self.max_depth {
                return Err(WorkflowError::MaxDepthExceeded {
                    run_id: ctx.run_id.clone(),
                    max_depth: self.max_depth,
                    node_id: self.node_id.clone(),
                });
            }

            let pending_key = self.pending_metadata_key();
            let pending_child = ctx
                .state
                .metadata
                .get(&pending_key)
                .and_then(|v| {
                    let child_run_id = v.get("childRunId")?.as_str()?.to_string();
                    let child_token = v.get("resumeToken")?.as_str()?.to_string();
                    Some((child_run_id, child_token))
                });

            let (child_run_id, result) = if let (Some((existing_child_id, child_token)), Some(resume_payload)) =
                (pending_child, ctx.resume_payload.take())
            {
                let res = self
                    .engine
                    .resume(&existing_child_id, &child_token, resume_payload)
                    .await?;
                (existing_child_id, res)
            } else {
                // 使用定长安全 UUIDv7（38 字符，全小写十六进制），避免深层嵌套超出 SessionLogStore 128 字符限制或含非法字符。
                let fresh_child_id = format!("wfsub_{}", Uuid::now_v7().simple());
                let res = self
                    .engine
                    .start_with_depth(
                        fresh_child_id.clone(),
                        &self.entry_node,
                        ctx.state.clone(),
                        next_depth,
                    )
                    .await?;
                (fresh_child_id, res)
            };

            match result {
                WorkflowRunResult::Completed { output, mut state, .. } => {
                    state.metadata.remove(&pending_key);
                    ctx.state = state;
                    Ok(NodeOutcome::Completed { output })
                }
                WorkflowRunResult::Suspended { record } => {
                    ctx.state.metadata.insert(
                        pending_key,
                        json!({
                            "childRunId": child_run_id,
                            "resumeToken": record.resume_token,
                        }),
                    );
                    let payload = serde_json::to_value(&record).unwrap_or(Value::Null);
                    Ok(NodeOutcome::Suspended {
                        reason: record.reason,
                        resume_token: record.resume_token,
                        payload,
                    })
                }
            }
        })
    }
}
