//! 外部路由契约 [`Route`] 与常用路由构建器。

use std::collections::BTreeMap;
use std::fmt;

use crate::state::{NodeOutcome, WorkflowState};

/// 外部路由：由业务层决定当前节点完成后的下一跳节点（返回 `None` 表示工作流正常结束）。
pub trait Route: Send + Sync + fmt::Debug {
    fn next(
        &self,
        current_node: &str,
        outcome: &NodeOutcome,
        state: &WorkflowState,
    ) -> Option<String>;
}

/// 静态无条件单跳路由。
#[derive(Clone, Debug)]
pub struct StaticRoute {
    next_node: String,
}

impl StaticRoute {
    #[must_use]
    pub fn to(next_node: impl Into<String>) -> Self {
        Self {
            next_node: next_node.into(),
        }
    }
}

impl Route for StaticRoute {
    fn next(
        &self,
        _current_node: &str,
        outcome: &NodeOutcome,
        _state: &WorkflowState,
    ) -> Option<String> {
        match outcome {
            NodeOutcome::Completed { .. } => Some(self.next_node.clone()),
            NodeOutcome::Suspended { .. } => None,
        }
    }
}

type BranchSelector =
    Box<dyn Fn(&str, &NodeOutcome, &WorkflowState) -> Option<String> + Send + Sync>;

/// 基于键选择器的条件分支路由表。
pub struct ConditionalRoute {
    selector: BranchSelector,
    branches: BTreeMap<String, String>,
    default_node: Option<String>,
}

impl fmt::Debug for ConditionalRoute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConditionalRoute")
            .field("branches", &self.branches)
            .field("default_node", &self.default_node)
            .finish_non_exhaustive()
    }
}

impl ConditionalRoute {
    #[must_use]
    pub fn new<F>(selector: F) -> Self
    where
        F: Fn(&str, &NodeOutcome, &WorkflowState) -> Option<String> + Send + Sync + 'static,
    {
        Self {
            selector: Box::new(selector),
            branches: BTreeMap::new(),
            default_node: None,
        }
    }

    #[must_use]
    pub fn when(mut self, key: impl Into<String>, target: impl Into<String>) -> Self {
        self.branches.insert(key.into(), target.into());
        self
    }

    #[must_use]
    pub fn otherwise(mut self, target: impl Into<String>) -> Self {
        self.default_node = Some(target.into());
        self
    }
}

impl Route for ConditionalRoute {
    fn next(
        &self,
        current_node: &str,
        outcome: &NodeOutcome,
        state: &WorkflowState,
    ) -> Option<String> {
        if !matches!(outcome, NodeOutcome::Completed { .. }) {
            return None;
        }
        if let Some(key) = (self.selector)(current_node, outcome, state) {
            if let Some(target) = self.branches.get(&key) {
                return Some(target.clone());
            }
        }
        self.default_node.clone()
    }
}

/// 任意闭包路由。
pub struct ClosureRoute<F>(pub F);

impl<F> fmt::Debug for ClosureRoute<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ClosureRoute").finish_non_exhaustive()
    }
}

impl<F> Route for ClosureRoute<F>
where
    F: Fn(&str, &NodeOutcome, &WorkflowState) -> Option<String> + Send + Sync,
{
    fn next(
        &self,
        current_node: &str,
        outcome: &NodeOutcome,
        state: &WorkflowState,
    ) -> Option<String> {
        (self.0)(current_node, outcome, state)
    }
}
