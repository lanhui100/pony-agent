//! 极简通用工作流执行引擎 [`WorkflowEngine`]。

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use pony_protocol::unified_hooks::{HookContext, HookEvent, HookExecutor, HookPoint};
use serde_json::{json, Value};

use crate::cancellation::{CancellationCoordinator, InMemoryCancellationCoordinator};
use crate::error::WorkflowError;
use crate::event_bus::WorkflowEventBus;
use crate::hooks::{apply_macro_patches, MacroHookOutcome, MacroHookRunner};
use crate::node::WorkflowNode;
use crate::route::Route;
use crate::state::{
    now_unix_ms, EventQuery, NodeOutcome, SuspendOrigin, SuspendRecord, WorkflowContext,
    WorkflowEvent, WorkflowEventKind, WorkflowRunResult, WorkflowRunStatus, WorkflowSnapshot,
    WorkflowState,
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
    event_bus: Arc<WorkflowEventBus>,
    cancellation: Arc<dyn CancellationCoordinator>,
    cancel_poll_interval: Duration,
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
            event_bus: Arc::new(WorkflowEventBus::new()),
            cancellation: Arc::new(InMemoryCancellationCoordinator::new()),
            cancel_poll_interval: Duration::from_millis(100),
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

    #[must_use]
    pub fn with_event_bus(mut self, event_bus: Arc<WorkflowEventBus>) -> Self {
        self.event_bus = event_bus;
        self
    }

    #[must_use]
    pub fn event_bus(&self) -> &Arc<WorkflowEventBus> {
        &self.event_bus
    }

    #[must_use]
    pub fn with_cancellation(mut self, coordinator: Arc<dyn CancellationCoordinator>) -> Self {
        self.cancellation = coordinator;
        self
    }

    #[must_use]
    pub fn with_cancel_poll_interval(mut self, interval: Duration) -> Self {
        self.cancel_poll_interval = interval.max(Duration::from_millis(5));
        self
    }

    #[must_use]
    pub fn cancellation(&self) -> &Arc<dyn CancellationCoordinator> {
        &self.cancellation
    }

    /// 跨实例请求取消指定 `run_id`。
    ///
    /// - 若已处于 `Completed`/`Failed` 终态，直接返回 [`WorkflowError::RunAlreadyTerminal`] 且不写入取消键；
    /// - 若已处于 `Cancelled` 终态，幂等返回 `Ok(())` 且不覆写既有取消原因或重复写事件；
    /// - 否则写入 [`CancellationCoordinator`] 取消信号，并通过原子 `cancel_if_suspended` 将挂起态翻转为 `Cancelled`。
    pub fn cancel_run(
        &self,
        run_id: &str,
        reason: impl Into<String>,
    ) -> Result<(), WorkflowError> {
        let reason = reason.into();
        let reason = if reason.trim().is_empty() {
            "cancelled".to_string()
        } else {
            reason
        };
        if let Some(latest) = self.store.load_latest(run_id)? {
            match latest.status {
                WorkflowRunStatus::Completed | WorkflowRunStatus::Failed => {
                    return Err(WorkflowError::RunAlreadyTerminal {
                        run_id: run_id.to_string(),
                        status: latest.status,
                    });
                }
                WorkflowRunStatus::Cancelled => {
                    return Ok(());
                }
                WorkflowRunStatus::Running | WorkflowRunStatus::Suspended => {}
            }
        }
        self.cancellation.request_cancel(run_id, &reason)?;
        if let Some(cancelled_snap) = self.store.cancel_if_suspended(run_id, &reason)? {
            self.publish_cancelled_events(run_id, &reason, &cancelled_snap);
        }
        Ok(())
    }

    fn publish_cancelled_events(
        &self,
        run_id: &str,
        reason: &str,
        cancelled_snap: &WorkflowSnapshot,
    ) {
        let query = if cancelled_snap.seq >= 2 {
            EventQuery::AfterSeq(cancelled_snap.seq - 2)
        } else {
            EventQuery::All
        };
        if let Ok(events) = self.store.list_events(run_id, query) {
            let tail: Vec<WorkflowEvent> = events
                .into_iter()
                .filter(|ev| {
                    ev.seq <= cancelled_snap.seq
                        && matches!(
                            ev.kind,
                            WorkflowEventKind::Cancelled | WorkflowEventKind::Snapshot
                        )
                })
                .collect();
            if !tail.is_empty() {
                for ev in tail {
                    self.event_bus.publish(run_id, ev);
                }
                self.event_bus.prune_if_idle(run_id);
                return;
            }
        }
        let cancelled_seq = cancelled_snap.seq.saturating_sub(1);
        self.event_bus.publish(
            run_id,
            WorkflowEvent {
                seq: cancelled_seq,
                kind: WorkflowEventKind::Cancelled,
                ts_ms: cancelled_snap.updated_at_ms,
                payload: json!({
                    "reason": reason,
                    "nodeId": cancelled_snap.current_node,
                }),
            },
        );
        if let Ok(snap_payload) = serde_json::to_value(cancelled_snap) {
            self.event_bus.publish(
                run_id,
                WorkflowEvent {
                    seq: cancelled_snap.seq,
                    kind: WorkflowEventKind::Snapshot,
                    ts_ms: cancelled_snap.updated_at_ms,
                    payload: snap_payload,
                },
            );
        }
        self.event_bus.prune_if_idle(run_id);
    }

    async fn check_cancelled_async(&self, run_id: &str) -> Result<Option<String>, WorkflowError> {
        let coordinator = Arc::clone(&self.cancellation);
        let run_id_owned = run_id.to_string();
        let res = tokio::task::spawn_blocking(move || coordinator.is_cancelled(&run_id_owned))
            .await
            .map_err(|err| {
                WorkflowError::Store(crate::error::CheckpointStoreError::Io {
                    reason: format!("cancellation check task join failed: {err}"),
                })
            })?;
        Ok(res?)
    }

    async fn wait_for_cancellation(&self, run_id: &str, cancel_flag: &Arc<AtomicBool>) -> String {
        if let Some(notify) = self.cancellation.cancel_notifier(run_id) {
            loop {
                // 先 pin 并 enable 注册到 Notify 等待队列，再检查状态，彻底消除丢失唤醒窗口。
                let notified = notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if let Ok(Some(reason)) = self.cancellation.is_cancelled(run_id) {
                    cancel_flag.store(true, Ordering::SeqCst);
                    return reason;
                }
                notified.await;
            }
        }
        let mut backoff = self.cancel_poll_interval;
        let max_backoff = Duration::from_secs(2);
        loop {
            let coordinator = Arc::clone(&self.cancellation);
            let run_id_owned = run_id.to_string();
            let poll =
                tokio::task::spawn_blocking(move || coordinator.is_cancelled(&run_id_owned)).await;
            match poll {
                Ok(Ok(Some(reason))) => {
                    cancel_flag.store(true, Ordering::SeqCst);
                    return reason;
                }
                Ok(Ok(None)) => {
                    backoff = self.cancel_poll_interval;
                }
                Ok(Err(_)) | Err(_) => {
                    backoff = backoff.saturating_mul(2).min(max_backoff);
                }
            }
            tokio::time::sleep(backoff).await;
        }
    }

    fn finalize_cancelled(&self, ctx: &WorkflowContext, reason: &str) -> Result<(), WorkflowError> {
        self.record_event(
            &ctx.run_id,
            WorkflowEventKind::Cancelled,
            json!({
                "nodeId": ctx.current_node,
                "stepIndex": ctx.step_index,
                "reason": reason,
            }),
        )?;
        self.save_terminal_snapshot(ctx, WorkflowRunStatus::Cancelled)?;
        Ok(())
    }

    /// 订阅指定 `run_id` 的实时工作流事件流（配合 [`Self::list_events`] 实现零丢事件重放 + 实时推送）。
    #[must_use]
    pub fn subscribe(&self, run_id: &str) -> tokio::sync::broadcast::Receiver<WorkflowEvent> {
        self.event_bus.subscribe(run_id)
    }

    /// 按单调 `seq` 游标查询已持久化的工作流事件列表。
    pub fn list_events(
        &self,
        run_id: &str,
        query: EventQuery,
    ) -> Result<Vec<WorkflowEvent>, WorkflowError> {
        Ok(self.store.list_events(run_id, query)?)
    }

    /// 持久化并向实时总线广播一条事件（如 `NodeDelta` 等增量事件）。
    pub fn emit_event(
        &self,
        run_id: &str,
        kind: WorkflowEventKind,
        payload: Value,
    ) -> Result<WorkflowEvent, WorkflowError> {
        self.record_event(run_id, kind, payload)
    }

    fn record_event(
        &self,
        run_id: &str,
        kind: WorkflowEventKind,
        payload: Value,
    ) -> Result<WorkflowEvent, WorkflowError> {
        let seq = self.store.append_event(run_id, kind, payload.clone())?;
        let event = WorkflowEvent {
            seq,
            kind,
            ts_ms: now_unix_ms(),
            payload,
        };
        self.event_bus.publish(run_id, event.clone());
        Ok(event)
    }

    fn publish_resume_events(
        &self,
        run_id: &str,
        resume_token: &str,
        resume_payload: &Value,
        resumed_snap: &WorkflowSnapshot,
    ) {
        let query = if resumed_snap.seq >= 2 {
            EventQuery::AfterSeq(resumed_snap.seq - 2)
        } else {
            EventQuery::All
        };
        if let Ok(events) = self.store.list_events(run_id, query) {
            let tail: Vec<WorkflowEvent> = events
                .into_iter()
                .filter(|ev| {
                    ev.seq <= resumed_snap.seq
                        && matches!(
                            ev.kind,
                            WorkflowEventKind::Resumed | WorkflowEventKind::Snapshot
                        )
                })
                .collect();
            if !tail.is_empty() {
                for ev in tail {
                    self.event_bus.publish(run_id, ev);
                }
                return;
            }
        }
        let resumed_seq = resumed_snap.seq.saturating_sub(1);
        self.event_bus.publish(
            run_id,
            WorkflowEvent {
                seq: resumed_seq,
                kind: WorkflowEventKind::Resumed,
                ts_ms: resumed_snap.updated_at_ms,
                payload: json!({
                    "resumeToken": resume_token,
                    "payload": resume_payload,
                }),
            },
        );
        if let Ok(snap_payload) = serde_json::to_value(resumed_snap) {
            self.event_bus.publish(
                run_id,
                WorkflowEvent {
                    seq: resumed_snap.seq,
                    kind: WorkflowEventKind::Snapshot,
                    ts_ms: resumed_snap.updated_at_ms,
                    payload: snap_payload,
                },
            );
        }
    }

    fn record_snapshot(&self, snapshot: &WorkflowSnapshot) -> Result<u64, WorkflowError> {
        let seq = self.store.save_snapshot(snapshot)?;
        let mut published = snapshot.clone();
        published.seq = seq;
        if let Ok(payload) = serde_json::to_value(&published) {
            self.event_bus.publish(
                &snapshot.run_id,
                WorkflowEvent {
                    seq,
                    kind: WorkflowEventKind::Snapshot,
                    ts_ms: published.updated_at_ms,
                    payload,
                },
            );
        }
        if snapshot.status.is_terminal() {
            self.event_bus.prune_if_idle(&snapshot.run_id);
        }
        Ok(seq)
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
            cancel_flag: Arc::new(AtomicBool::new(false)),
        };
        let mut ctx = ctx;
        ctx.session_id.clone_from(&ctx.run_id);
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
            cancel_flag: Arc::new(AtomicBool::new(false)),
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
        // 0. 恢复前先检查跨实例取消信号：若已取消则直接落盘 Cancelled 并中止，避免执行 OnResume 副作用。
        if let Some(reason) = self.check_cancelled_async(run_id).await? {
            if let Some(cancelled_snap) = self.store.cancel_if_suspended(run_id, &reason)? {
                self.publish_cancelled_events(run_id, &reason, &cancelled_snap);
            }
            return Err(WorkflowError::Cancelled {
                run_id: run_id.to_string(),
                reason,
            });
        }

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
            cancel_flag: Arc::new(AtomicBool::new(false)),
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
                self.finalize_cancelled(&ctx, &reason)?;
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
                let resumed_snap = self.store.consume_resume_token(
                    run_id,
                    resume_token,
                    resume_payload.clone(),
                )?;
                self.publish_resume_events(run_id, resume_token, &resume_payload, &resumed_snap);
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
        let resumed_snap = self.store.consume_resume_token(
            run_id,
            resume_token,
            resume_payload.clone(),
        )?;
        self.publish_resume_events(run_id, resume_token, &resume_payload, &resumed_snap);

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
            if let Some(reason) = self.check_cancelled_async(&ctx.run_id).await? {
                ctx.cancel_flag.store(true, Ordering::SeqCst);
                self.finalize_cancelled(&ctx, &reason)?;
                return Err(WorkflowError::Cancelled {
                    run_id: ctx.run_id,
                    reason,
                });
            }
            if ctx.step_index >= self.config.max_steps {
                let _ = self.record_event(
                    &ctx.run_id,
                    WorkflowEventKind::NodeFailed,
                    json!({
                        "nodeId": ctx.current_node,
                        "stepIndex": ctx.step_index,
                        "error": format!("max steps exceeded ({})", self.config.max_steps),
                    }),
                );
                self.save_terminal_snapshot(&ctx, WorkflowRunStatus::Failed)?;
                return Err(WorkflowError::MaxStepsExceeded {
                    run_id: ctx.run_id,
                    max_steps: self.config.max_steps,
                    last_node: ctx.current_node,
                });
            }
            let Some(node) = self.nodes.get(&ctx.current_node).cloned() else {
                let _ = self.record_event(
                    &ctx.run_id,
                    WorkflowEventKind::NodeFailed,
                    json!({
                        "nodeId": ctx.current_node,
                        "stepIndex": ctx.step_index,
                        "error": format!("node not found: {}", ctx.current_node),
                    }),
                );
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

                self.record_event(
                    &ctx.run_id,
                    WorkflowEventKind::NodeStarted,
                    json!({ "nodeId": ctx.current_node, "stepIndex": ctx.step_index }),
                )?;

                let run_id_for_cancel = ctx.run_id.clone();
                let cancel_flag = Arc::clone(&ctx.cancel_flag);
                let exec_res = tokio::select! {
                    biased;
                    reason = self.wait_for_cancellation(&run_id_for_cancel, &cancel_flag) => {
                        self.finalize_cancelled(&ctx, &reason)?;
                        return Err(WorkflowError::Cancelled {
                            run_id: ctx.run_id,
                            reason,
                        });
                    }
                    res = node.execute(&mut ctx) => res,
                };
                let outcome = match exec_res {
                    Ok(o) => o,
                    Err(err) => {
                        let _ = self.record_event(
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
                        self.record_event(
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

            if let Some(next_id) = next_node {
                self.save_running_snapshot(&ctx, Some(next_id.clone()))?;
                ctx.current_node = next_id;
                ctx.step_index = ctx.step_index.saturating_add(1);
            } else {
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
                let _ = self.record_event(
                    &ctx.run_id,
                    WorkflowEventKind::NodeFailed,
                    json!({
                        "nodeId": ctx.current_node,
                        "stepIndex": ctx.step_index,
                        "hookId": hook_id,
                        "code": code,
                        "error": reason,
                    }),
                );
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
                self.finalize_cancelled(ctx, &reason)?;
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
        self.record_snapshot(&snapshot)?;
        self.record_event(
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
        self.record_snapshot(&snapshot)?;
        Ok(())
    }

    fn save_terminal_snapshot(
        &self,
        ctx: &WorkflowContext,
        status: WorkflowRunStatus,
    ) -> Result<(), WorkflowError> {
        let step_index = match status {
            WorkflowRunStatus::Completed => ctx.step_index.saturating_add(1),
            _ => ctx.step_index,
        };
        let snapshot = WorkflowSnapshot {
            run_id: ctx.run_id.clone(),
            workflow_id: self.config.workflow_id.clone(),
            seq: 0,
            status,
            current_node: Some(ctx.current_node.clone()),
            resume_token: None,
            suspend_record: None,
            state: ctx.state.clone(),
            step_index,
            depth: ctx.depth,
            updated_at_ms: now_unix_ms(),
        };
        self.record_snapshot(&snapshot)?;
        Ok(())
    }
}
