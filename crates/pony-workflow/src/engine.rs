//! 极简通用工作流执行引擎 [`WorkflowEngine`]。

use std::collections::BTreeMap;
use std::sync::Arc;

use pony_protocol::unified_hooks::{HookContext, HookEvent, HookExecutor, HookPoint};
use serde_json::{json, Value};

use crate::error::WorkflowError;
use crate::hooks::{apply_macro_patches, MacroHookOutcome, MacroHookRunner};
use crate::node::WorkflowNode;
use crate::route::Route;
use crate::state::{
    now_unix_ms, NodeOutcome, SuspendOrigin, SuspendRecord, WorkflowContext, WorkflowEventKind,
    WorkflowRunResult, WorkflowRunStatus, WorkflowSnapshot, WorkflowState,
};
use crate::store::{InMemoryCheckpointStore, WorkflowCheckpointStore};

/// 默认最大执行步数（防循环死锁）。
pub const DEFAULT_MAX_STEPS: usize = 128;
/// 默认最大子图嵌套深度。
pub const DEFAULT_MAX_DEPTH: usize = 8;

/// 工作流引擎配置。
#[derive(Clone, Debug)]
pub struct WorkflowConfig {
    pub workflow_id: String,
    pub max_steps: usize,
    pub max_depth: usize,
}

impl Default for WorkflowConfig {
    fn default() -> Self {
        Self {
            workflow_id: "default-workflow".to_string(),
            max_steps: DEFAULT_MAX_STEPS,
            max_depth: DEFAULT_MAX_DEPTH,
        }
    }
}

/// 极简工作流引擎：只认 `WorkflowNode` + 外部 `Route` + 5 个宏级 `HookPoint` + `WorkflowCheckpointStore`。
#[derive(Debug)]
pub struct WorkflowEngine {
    config: WorkflowConfig,
    nodes: BTreeMap<String, Arc<dyn WorkflowNode>>,
    routes: BTreeMap<String, Arc<dyn Route>>,
    hooks: MacroHookRunner,
    store: Arc<dyn WorkflowCheckpointStore>,
}

struct ResumeState {
    origin: SuspendOrigin,
    last_output: Option<Value>,
}

impl WorkflowEngine {
    #[must_use]
    pub fn new(config: WorkflowConfig) -> Self {
        Self {
            config,
            nodes: BTreeMap::new(),
            routes: BTreeMap::new(),
            hooks: MacroHookRunner::new(),
            store: Arc::new(InMemoryCheckpointStore::new()),
        }
    }

    #[must_use]
    pub fn with_store(mut self, store: Arc<dyn WorkflowCheckpointStore>) -> Self {
        self.store = store;
        self
    }

    #[must_use]
    pub fn store(&self) -> &Arc<dyn WorkflowCheckpointStore> {
        &self.store
    }

    pub fn register_node(
        &mut self,
        node: Arc<dyn WorkflowNode>,
    ) -> Result<&mut Self, WorkflowError> {
        let id = node.id().to_string();
        if self.nodes.contains_key(&id) {
            return Err(WorkflowError::DuplicateNode { node_id: id });
        }
        self.nodes.insert(id, node);
        Ok(self)
    }

    pub fn register_route(
        &mut self,
        from_node: impl Into<String>,
        route: Arc<dyn Route>,
    ) -> &mut Self {
        self.routes.insert(from_node.into(), route);
        self
    }

    pub fn register_hook(&mut self, executor: Arc<dyn HookExecutor>) -> &mut Self {
        self.hooks.register(executor);
        self
    }

    /// 从指定入口节点启动一次新的工作流执行。
    pub async fn start(
        &self,
        run_id: impl Into<String>,
        entry_node: &str,
        initial_state: WorkflowState,
    ) -> Result<WorkflowRunResult, WorkflowError> {
        let ctx = WorkflowContext {
            run_id: run_id.into(),
            session_id: String::new(),
            current_node: entry_node.to_string(),
            step_index: 0,
            depth: 0,
            state: initial_state,
            ephemeral: BTreeMap::new(),
            resume_payload: None,
        };
        let mut ctx = ctx;
        ctx.session_id = ctx.run_id.clone();
        self.run_loop(ctx, None).await
    }

    /// 供 `SubWorkflowNode` 传递嵌套深度调用。
    pub(crate) async fn start_with_depth(
        &self,
        run_id: String,
        entry_node: &str,
        initial_state: WorkflowState,
        depth: usize,
    ) -> Result<WorkflowRunResult, WorkflowError> {
        if depth > self.config.max_depth {
            return Err(WorkflowError::MaxDepthExceeded {
                run_id,
                max_depth: self.config.max_depth,
                node_id: entry_node.to_string(),
            });
        }
        let ctx = WorkflowContext {
            session_id: run_id.clone(),
            run_id,
            current_node: entry_node.to_string(),
            step_index: 0,
            depth,
            state: initial_state,
            ephemeral: BTreeMap::new(),
            resume_payload: None,
        };
        self.run_loop(ctx, None).await
    }

    /// 从持久化检查点恢复挂起的工作流（支持进程重启后恢复，先校验 `OnResume` 门禁再原子消费 `resume_token`）。
    pub async fn resume(
        &self,
        run_id: &str,
        resume_token: &str,
        mut resume_payload: Value,
    ) -> Result<WorkflowRunResult, WorkflowError> {
        // 1. 先只读检查快照与挂起记录，避免 OnResume 拒绝时误消费 token。
        let Some(latest) = self.store.load_latest(run_id)? else {
            return Err(WorkflowError::RunNotFound {
                run_id: run_id.to_string(),
            });
        };
        if latest.status != WorkflowRunStatus::Suspended {
            // 若该 token 已被消费过，走 store 校验以返回精确的 ResumeAlreadyConsumed 错误。
            let _ = self
                .store
                .consume_resume_token(run_id, resume_token, resume_payload.clone())?;
            return Err(WorkflowError::RunNotSuspended {
                run_id: run_id.to_string(),
            });
        }
        if latest.resume_token.as_deref() != Some(resume_token) {
            return Err(WorkflowError::InvalidResumeToken {
                run_id: run_id.to_string(),
                expected: latest.resume_token,
                actual: resume_token.to_string(),
            });
        }
        let Some(record) = latest.suspend_record.clone() else {
            return Err(WorkflowError::RunNotSuspended {
                run_id: run_id.to_string(),
            });
        };

        let mut ctx = WorkflowContext {
            run_id: run_id.to_string(),
            session_id: run_id.to_string(),
            current_node: record.suspended_at_node.clone(),
            step_index: record.step_index,
            depth: record.depth,
            state: latest.state,
            ephemeral: BTreeMap::new(),
            resume_payload: Some(resume_payload.clone()),
        };

        // 2. 在消费 token 前执行 OnResume 钩子，防止 Denied/Terminated/Error 把运行锁死在 Running。
        let hook_outcome = self
            .dispatch_macro_hook(HookPoint::OnResume, &mut ctx, &mut resume_payload)
            .await?;
        match hook_outcome {
            MacroHookOutcome::Allowed { .. } => {}
            MacroHookOutcome::Denied {
                hook_id,
                code,
                reason,
            } => {
                return Err(WorkflowError::HookDenied {
                    hook_id,
                    code,
                    reason,
                });
            }
            MacroHookOutcome::Terminated {
                hook_id,
                code,
                reason,
            } => {
                self.save_terminal_snapshot(&ctx, WorkflowRunStatus::Cancelled)?;
                return Err(WorkflowError::HookTerminated {
                    hook_id,
                    code,
                    reason,
                });
            }
            MacroHookOutcome::Suspended {
                request_id,
                prompt,
                context,
                ..
            } => {
                if request_id == resume_token {
                    return Err(WorkflowError::InvalidPatch {
                        reason: "OnResume Suspend cannot reuse the current resume_token"
                            .to_string(),
                    });
                }
                let _ = self
                    .store
                    .consume_resume_token(run_id, resume_token, resume_payload.clone())?;
                let re_suspended = self
                    .persist_suspend(
                        &ctx,
                        request_id,
                        prompt,
                        context.unwrap_or(Value::Null),
                        record.origin,
                        record.last_output,
                    )
                    .await?;
                return Ok(WorkflowRunResult::Suspended {
                    record: re_suspended,
                });
            }
        }

        // 3. 原子消费 token（并发竞争下仍保证仅一个恢复成功）。
        let _ = self
            .store
            .consume_resume_token(run_id, resume_token, resume_payload.clone())?;

        ctx.resume_payload = Some(resume_payload);
        let resume_state = ResumeState {
            origin: record.origin,
            last_output: record.last_output,
        };
        self.run_loop(ctx, Some(resume_state)).await
    }

    async fn run_loop(
        &self,
        mut ctx: WorkflowContext,
        mut resume_state: Option<ResumeState>,
    ) -> Result<WorkflowRunResult, WorkflowError> {
        loop {
            if ctx.step_index >= self.config.max_steps {
                self.save_terminal_snapshot(&ctx, WorkflowRunStatus::Failed)?;
                return Err(WorkflowError::MaxStepsExceeded {
                    run_id: ctx.run_id,
                    max_steps: self.config.max_steps,
                    last_node: ctx.current_node,
                });
            }
            let Some(node) = self.nodes.get(&ctx.current_node).cloned() else {
                self.save_terminal_snapshot(&ctx, WorkflowRunStatus::Failed)?;
                return Err(WorkflowError::NodeNotFound {
                    node_id: ctx.current_node,
                });
            };

            let active_resume = resume_state.take();
            let (skip_before_and_exec, skip_after, precomputed_output) = match active_resume {
                Some(ResumeState {
                    origin: SuspendOrigin::AfterNodeHook,
                    last_output,
                }) => (true, false, last_output),
                Some(ResumeState {
                    origin: SuspendOrigin::BeforeRouteHook,
                    last_output,
                }) => (true, true, last_output),
                _ => (false, false, None),
            };

            let mut output = if skip_before_and_exec {
                precomputed_output.unwrap_or(Value::Null)
            } else {
                let mut before_payload = json!({ "nodeId": ctx.current_node, "state": &ctx.state });
                if let Some(suspended) = self
                    .handle_gate_hook(
                        HookPoint::BeforeNode,
                        &mut ctx,
                        &mut before_payload,
                        SuspendOrigin::BeforeNodeHook,
                        None,
                    )
                    .await?
                {
                    return Ok(WorkflowRunResult::Suspended { record: suspended });
                }

                self.store.append_event(
                    &ctx.run_id,
                    WorkflowEventKind::NodeStarted,
                    json!({ "nodeId": ctx.current_node, "stepIndex": ctx.step_index }),
                )?;

                let outcome = match node.execute(&mut ctx).await {
                    Ok(o) => o,
                    Err(err) => {
                        let _ = self.store.append_event(
                            &ctx.run_id,
                            WorkflowEventKind::NodeFailed,
                            json!({ "nodeId": ctx.current_node, "error": err.to_string() }),
                        );
                        let _ = self.save_terminal_snapshot(&ctx, WorkflowRunStatus::Failed);
                        return Err(err);
                    }
                };
                ctx.resume_payload = None;

                match outcome {
                    NodeOutcome::Completed { output } => {
                        self.store.append_event(
                            &ctx.run_id,
                            WorkflowEventKind::NodeCompleted,
                            json!({ "nodeId": ctx.current_node, "stepIndex": ctx.step_index }),
                        )?;
                        output
                    }
                    NodeOutcome::Suspended {
                        reason,
                        resume_token,
                        payload,
                    } => {
                        let record = self
                            .persist_suspend(
                                &ctx,
                                resume_token,
                                reason,
                                payload,
                                SuspendOrigin::NodeExecution,
                                None,
                            )
                            .await?;
                        return Ok(WorkflowRunResult::Suspended { record });
                    }
                }
            };

            if !skip_after {
                let output_snapshot = output.clone();
                if let Some(suspended) = self
                    .handle_gate_hook(
                        HookPoint::AfterNode,
                        &mut ctx,
                        &mut output,
                        SuspendOrigin::AfterNodeHook,
                        Some(output_snapshot),
                    )
                    .await?
                {
                    return Ok(WorkflowRunResult::Suspended { record: suspended });
                }
            }

            let mut route_payload = json!({
                "nodeId": ctx.current_node,
                "output": output,
            });
            if let Some(suspended) = self
                .handle_gate_hook(
                    HookPoint::BeforeRoute,
                    &mut ctx,
                    &mut route_payload,
                    SuspendOrigin::BeforeRouteHook,
                    Some(output.clone()),
                )
                .await?
            {
                return Ok(WorkflowRunResult::Suspended { record: suspended });
            }
            // 将 BeforeRoute 钩子通过 MergePayload 对 `output` 的修订同步回路由与最终输出。
            if let Some(patched_output) = route_payload.get("output") {
                output = patched_output.clone();
            }

            // 无论本步是从哪个 SuspendOrigin 恢复，进入下一跳前均清空 resume_payload 避免泄漏。
            ctx.resume_payload = None;

            let completed_outcome = NodeOutcome::Completed {
                output: output.clone(),
            };
            let next_node = self
                .routes
                .get(&ctx.current_node)
                .and_then(|route| route.next(&ctx.current_node, &completed_outcome, &ctx.state));

            match next_node {
                Some(next_id) => {
                    self.save_running_snapshot(&ctx, Some(next_id.clone()))?;
                    ctx.current_node = next_id;
                    ctx.step_index = ctx.step_index.saturating_add(1);
                }
                None => {
                    self.save_terminal_snapshot(&ctx, WorkflowRunStatus::Completed)?;
                    return Ok(WorkflowRunResult::Completed {
                        run_id: ctx.run_id,
                        final_node: ctx.current_node,
                        output,
                        state: ctx.state,
                        steps_executed: ctx.step_index.saturating_add(1),
                    });
                }
            }
        }
    }

    async fn handle_gate_hook(
        &self,
        point: HookPoint,
        ctx: &mut WorkflowContext,
        payload: &mut Value,
        suspend_origin: SuspendOrigin,
        last_output: Option<Value>,
    ) -> Result<Option<SuspendRecord>, WorkflowError> {
        match self.dispatch_macro_hook(point, ctx, payload).await? {
            MacroHookOutcome::Allowed { .. } => Ok(None),
            MacroHookOutcome::Denied {
                hook_id,
                code,
                reason,
            } => {
                self.save_terminal_snapshot(ctx, WorkflowRunStatus::Failed)?;
                Err(WorkflowError::HookDenied {
                    hook_id,
                    code,
                    reason,
                })
            }
            MacroHookOutcome::Terminated {
                hook_id,
                code,
                reason,
            } => {
                self.save_terminal_snapshot(ctx, WorkflowRunStatus::Cancelled)?;
                Err(WorkflowError::HookTerminated {
                    hook_id,
                    code,
                    reason,
                })
            }
            MacroHookOutcome::Suspended {
                request_id,
                prompt,
                context,
                ..
            } => {
                let record = self
                    .persist_suspend(
                        ctx,
                        request_id,
                        prompt,
                        context.unwrap_or(Value::Null),
                        suspend_origin,
                        last_output,
                    )
                    .await?;
                Ok(Some(record))
            }
        }
    }

    async fn dispatch_macro_hook(
        &self,
        point: HookPoint,
        ctx: &mut WorkflowContext,
        payload: &mut Value,
    ) -> Result<MacroHookOutcome, WorkflowError> {
        if self.hooks.is_empty() {
            return Ok(MacroHookOutcome::Allowed {
                patches: Vec::new(),
            });
        }
        let hook_ctx = HookContext {
            session_id: ctx.session_id.clone(),
            turn_id: format!("wf-step-{}", ctx.step_index),
            run_id: Some(ctx.run_id.clone()),
            node_id: Some(ctx.current_node.clone()),
            ..HookContext::default()
        };
        let mut event = HookEvent::new(point, hook_ctx, payload.clone());
        event.workflow_state = Some(ctx.state.data.clone());
        event.ephemeral = ctx.ephemeral.clone();

        let outcome = self.hooks.dispatch(&event).await?;
        if let MacroHookOutcome::Allowed { ref patches } = outcome {
            apply_macro_patches(point, patches, ctx, payload)?;
        }
        Ok(outcome)
    }

    async fn persist_suspend(
        &self,
        ctx: &WorkflowContext,
        resume_token: String,
        reason: String,
        payload: Value,
        origin: SuspendOrigin,
        last_output: Option<Value>,
    ) -> Result<SuspendRecord, WorkflowError> {
        let record = SuspendRecord {
            run_id: ctx.run_id.clone(),
            suspended_at_node: ctx.current_node.clone(),
            resume_token: resume_token.clone(),
            reason: reason.clone(),
            payload: payload.clone(),
            step_index: ctx.step_index,
            depth: ctx.depth,
            state: ctx.state.clone(),
            origin,
            last_output,
        };

        let snapshot = WorkflowSnapshot {
            run_id: ctx.run_id.clone(),
            workflow_id: self.config.workflow_id.clone(),
            seq: 0,
            status: WorkflowRunStatus::Suspended,
            current_node: Some(ctx.current_node.clone()),
            resume_token: Some(resume_token),
            suspend_record: Some(record.clone()),
            state: ctx.state.clone(),
            step_index: ctx.step_index,
            depth: ctx.depth,
            updated_at_ms: now_unix_ms(),
        };
        self.store.save_snapshot(&snapshot)?;
        self.store.append_event(
            &ctx.run_id,
            WorkflowEventKind::Suspended,
            json!({
                "nodeId": ctx.current_node,
                "reason": reason,
                "origin": origin,
            }),
        )?;

        // 触发 OnSuspend 通知钩子（严格 observe-only、非重入，不因通知钩子递归挂起）。
        if !self.hooks.is_empty() {
            let hook_ctx = HookContext {
                session_id: ctx.session_id.clone(),
                turn_id: format!("wf-step-{}", ctx.step_index),
                run_id: Some(ctx.run_id.clone()),
                node_id: Some(ctx.current_node.clone()),
                ..HookContext::default()
            };
            let mut event = HookEvent::new(HookPoint::OnSuspend, hook_ctx, payload);
            event.workflow_state = Some(ctx.state.data.clone());
            event.ephemeral = ctx.ephemeral.clone();
            let _ = self.hooks.dispatch(&event).await?;
        }
        Ok(record)
    }

    fn save_running_snapshot(
        &self,
        ctx: &WorkflowContext,
        next_node: Option<String>,
    ) -> Result<(), WorkflowError> {
        let snapshot = WorkflowSnapshot {
            run_id: ctx.run_id.clone(),
            workflow_id: self.config.workflow_id.clone(),
            seq: 0,
            status: WorkflowRunStatus::Running,
            current_node: next_node,
            resume_token: None,
            suspend_record: None,
            state: ctx.state.clone(),
            step_index: ctx.step_index.saturating_add(1),
            depth: ctx.depth,
            updated_at_ms: now_unix_ms(),
        };
        self.store.save_snapshot(&snapshot)?;
        Ok(())
    }

    fn save_terminal_snapshot(
        &self,
        ctx: &WorkflowContext,
        status: WorkflowRunStatus,
    ) -> Result<(), WorkflowError> {
        let snapshot = WorkflowSnapshot {
            run_id: ctx.run_id.clone(),
            workflow_id: self.config.workflow_id.clone(),
            seq: 0,
            status,
            current_node: Some(ctx.current_node.clone()),
            resume_token: None,
            suspend_record: None,
            state: ctx.state.clone(),
            step_index: ctx.step_index.saturating_add(1),
            depth: ctx.depth,
            updated_at_ms: now_unix_ms(),
        };
        self.store.save_snapshot(&snapshot)?;
        Ok(())
    }
}
