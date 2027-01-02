//! 控制面 P0 基础设施命令面：实例作用域访问器、级联取消树、回合生命周期 RAII 守卫、
//! 心跳流式包装器与权威 7 态快照读面。
//!
//! 独立拆出以遵守 `control_plane/mod.rs` 文件规模门禁（`npm run size:check`）。

use std::sync::atomic::{AtomicU64, Ordering};
use crate::agent::graph::GraphRunPhase;
use crate::agent::runtime::TurnInput;
use std::sync::{Arc, Mutex};

use pony_protocol::agent_state::{AgentRuntimeStateKind, AgentRuntimeStateSnapshot};
use pony_protocol::turn_event::TurnEvent;
use pony_protocol::turn_stream_types::{TurnEventSink, TurnStreamEvent};

use super::{
    now_event_ms, GraphRunTurnResponse, HostControlPlane, PreparedGraphRunStream,
};

/// 流式事件触发心跳续期的最小节流间隔（5 秒，远小于 30 秒默认租约）。
const HEARTBEAT_THROTTLE_MS: u64 = 5_000;

/// 回合生命周期 RAII 守卫（P0-B）：
/// - 构造时登记取消树令牌并标记 `Working`；
/// - 正常收口通过 `finish_from_turn_phase` / `finish_from_graph_phase` / `finish_failed` 准确落终态；
/// - 取消与 panic 展开路径均先级联取消后代再清理令牌，且绝不把已取消的 `Interrupted` 覆写为 `Failed`。
pub(crate) struct TrackedSessionGuard<'a> {
    plane: &'a HostControlPlane,
    session_id: String,
    owner_turn_id: Option<String>,
    session_token: crate::agent::cancel_tree::CancelToken,
    finished: bool,
    _subagent_ctx: crate::agent::subagent_runtime::ScopedSubagentContextGuard,
}

impl<'a> TrackedSessionGuard<'a> {
    pub(crate) fn begin(
        plane: &'a HostControlPlane,
        session_id: impl Into<String>,
        phase_detail: &str,
    ) -> Self {
        Self::begin_for_turn(plane, session_id, phase_detail, None)
    }

    pub(crate) fn begin_for_turn(
        plane: &'a HostControlPlane,
        session_id: impl Into<String>,
        phase_detail: &str,
        owner_turn_id: Option<String>,
    ) -> Self {
        let session_id = session_id.into();
        let session_token = plane.cancel_tree.ensure_session_token(&session_id);
        plane.agent_state_tracker.mark_working(
            &session_id,
            Some(phase_detail.to_string()),
            now_event_ms(),
            None,
        );
        let subagent_ctx = crate::agent::subagent_runtime::enter_active_subagent_scope(
            Arc::clone(&plane.subagent_scope),
        );
        Self {
            plane,
            session_id,
            owner_turn_id,
            session_token,
            finished: false,
            _subagent_ctx: subagent_ctx,
        }
    }

    fn is_superseded(&self) -> bool {
        if !self
            .plane
            .cancel_tree
            .is_current_session_token(&self.session_id, &self.session_token)
        {
            return true;
        }
        if let Some(owner_turn_id) = self.owner_turn_id.as_deref() {
            if self
                .plane
                .execution_control
                .active_turn_ids_for_session(&self.session_id)
                .iter()
                .any(|tid| tid != owner_turn_id)
            {
                return true;
            }
        }
        false
    }

    /// 按单回合终态字符串（`completed`/`failed`/`cancelled`/`suspended`）收口。
    pub(crate) fn finish_from_turn_phase(mut self, phase: &str, error: Option<String>) {
        self.finished = true;
        if self.is_superseded() {
            return;
        }
        let now_ms = now_event_ms();
        let lower = phase.to_ascii_lowercase();
        if self.plane.cancel_tree.is_session_cancelled(&self.session_id) || lower == "cancelled" {
            self.plane.cancel_session_tree_for_turn(&self.session_id, self.owner_turn_id.as_deref());
            self.plane.agent_state_tracker.mark_interrupted(
                &self.session_id,
                error.or_else(|| Some("turn_cancelled".to_string())),
                now_ms,
            );
            self.plane.cancel_tree.remove_session_if_token(&self.session_id, &self.session_token);
        } else if lower == "suspended" {
            self.plane.agent_state_tracker.mark_waiting_approval(
                &self.session_id,
                None,
                error.or_else(|| Some("turn_suspended".to_string())),
                now_ms,
            );
        } else if lower == "failed" {
            self.plane.agent_state_tracker.mark_failed(
                &self.session_id,
                error.or_else(|| Some("turn_failed".to_string())),
                now_ms,
            );
            self.plane.cancel_tree.remove_session_if_token(&self.session_id, &self.session_token);
        } else {
            self.plane
                .agent_state_tracker
                .mark_idle(&self.session_id, now_ms);
            self.plane.cancel_tree.remove_session_if_token(&self.session_id, &self.session_token);
        }
    }

    /// 按跨回合 `GraphRunPhase` 收口（供流式 `execute_tracked_graph_run_stream_step` 使用）。
    pub(crate) fn finish_from_graph_phase(
        mut self,
        phase: &crate::agent::graph::GraphRunPhase,
        error: Option<String>,
    ) {
        self.finished = true;
        if self.is_superseded() {
            return;
        }
        let now_ms = now_event_ms();
        if self.plane.cancel_tree.is_session_cancelled(&self.session_id)
            || matches!(
                phase,
                crate::agent::graph::GraphRunPhase::Cancelled
                    | crate::agent::graph::GraphRunPhase::Paused
            )
        {
            self.plane.cancel_session_tree_for_turn(&self.session_id, self.owner_turn_id.as_deref());
            self.plane.agent_state_tracker.mark_interrupted(
                &self.session_id,
                error.or_else(|| Some("graph_run_interrupted".to_string())),
                now_ms,
            );
            self.plane.cancel_tree.remove_session_if_token(&self.session_id, &self.session_token);
        } else if *phase == crate::agent::graph::GraphRunPhase::WaitingUser {
            self.plane.agent_state_tracker.mark_waiting_approval(
                &self.session_id,
                None,
                error.or_else(|| Some("graph_run_waiting_user".to_string())),
                now_ms,
            );
        } else if *phase == crate::agent::graph::GraphRunPhase::Failed {
            self.plane.agent_state_tracker.mark_failed(
                &self.session_id,
                error.or_else(|| Some("graph_run_failed".to_string())),
                now_ms,
            );
            self.plane.cancel_tree.remove_session_if_token(&self.session_id, &self.session_token);
        } else {
            self.plane
                .agent_state_tracker
                .mark_idle(&self.session_id, now_ms);
            self.plane.cancel_tree.remove_session_if_token(&self.session_id, &self.session_token);
        }
    }

    /// 按显式错误收口；若会话已被外部取消，保留 `Interrupted` 而不被 `Failed` 覆写。
    pub(crate) fn finish_failed(mut self, error: String) {
        self.finished = true;
        if self.is_superseded() {
            return;
        }
        let now_ms = now_event_ms();
        if self.plane.cancel_tree.is_session_cancelled(&self.session_id) {
            self.plane.cancel_session_tree_for_turn(&self.session_id, self.owner_turn_id.as_deref());
            self.plane.agent_state_tracker.mark_interrupted(
                &self.session_id,
                Some("turn_cancelled".to_string()),
                now_ms,
            );
        } else {
            self.plane
                .agent_state_tracker
                .mark_failed(&self.session_id, Some(error), now_ms);
        }
        self.plane.cancel_tree.remove_session_if_token(&self.session_id, &self.session_token);
    }
}

impl Drop for TrackedSessionGuard<'_> {
    fn drop(&mut self) {
        if !self.finished && !self.is_superseded() {
            let was_cancelled = self
                .plane
                .cancel_tree
                .is_session_cancelled(&self.session_id);
            // 先级联取消全部后代子代理/任务，防止 panic 留下孤儿。
            self.plane.cancel_session_tree_for_turn(&self.session_id, self.owner_turn_id.as_deref());
            if !was_cancelled {
                self.plane.agent_state_tracker.mark_failed(
                    &self.session_id,
                    Some("turn_panicked".to_string()),
                    now_event_ms(),
                );
            }
            self.plane.cancel_tree.remove_session_if_token(&self.session_id, &self.session_token);
        }
    }
}

/// 流式心跳与终态采集包装器（P0-B）：
/// - 透传所有 `TurnEventSink` 事件至内层宿主 sink；
/// - 按 `HEARTBEAT_THROTTLE_MS` 节流续期 `AgentStateTracker` 心跳，防止 >30s 长回合假过期；
/// - 顺手捕获终态事件（`turn:completed|failed|cancelled|suspended`），供 legacy 回落路径准确落盘。
pub(crate) struct HeartbeatTurnEventSink<'a, S: TurnEventSink> {
    plane: &'a HostControlPlane,
    session_id: String,
    inner: &'a S,
    last_heartbeat_ms: AtomicU64,
    terminal_outcome: Mutex<Option<(String, Option<String>)>>,
}

impl<'a, S: TurnEventSink> HeartbeatTurnEventSink<'a, S> {
    pub(crate) fn new(
        plane: &'a HostControlPlane,
        session_id: impl Into<String>,
        inner: &'a S,
    ) -> Self {
        Self {
            plane,
            session_id: session_id.into(),
            inner,
            last_heartbeat_ms: AtomicU64::new(now_event_ms()),
            terminal_outcome: Mutex::new(None),
        }
    }

    /// 返回捕获到的最后一个终态 `(phase, error)`。
    pub(crate) fn last_terminal_outcome(&self) -> Option<(String, Option<String>)> {
        self.terminal_outcome
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn maybe_heartbeat(&self, phase_hint: &str, now_ms: u64) {
        let prev = self.last_heartbeat_ms.load(Ordering::Relaxed);
        if now_ms.saturating_sub(prev) >= HEARTBEAT_THROTTLE_MS
            && self
                .last_heartbeat_ms
                .compare_exchange(prev, now_ms, Ordering::SeqCst, Ordering::Relaxed)
                .is_ok()
        {
            let _ = self.plane.agent_state_tracker.heartbeat(
                &self.session_id,
                Some(phase_hint.to_string()),
                now_ms,
                None,
            );
        }
    }
}

impl<S: TurnEventSink> TurnEventSink for HeartbeatTurnEventSink<'_, S> {
    fn emit(&self, name: &str, payload: TurnStreamEvent) {
        let now_ms = now_event_ms();
        let phase_opt = payload.phase.clone();
        let err = payload.error.clone();
        match name {
            "turn:completed" | "turn:failed" | "turn:cancelled" | "turn:suspended" => {
                let mut guard = self
                    .terminal_outcome
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let normalized = name
                    .strip_prefix("turn:")
                    .or(phase_opt.as_deref())
                    .unwrap_or("completed")
                    .to_string();
                *guard = Some((normalized, err));
            }
            _ => {
                let hint = phase_opt
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(name);
                self.maybe_heartbeat(hint, now_ms);
            }
        }
        let mut payload = payload;
        if payload.attention_tier.is_none() {
            payload.attention_tier = Some(crate::agent::attention::classify_turn_stream_event(
                name, &payload,
            ));
        }
        self.plane
            .event_bus
            .publish_turn_event(&self.session_id, name, &payload);
        self.inner.emit(name, payload);
    }

    fn persist(&self, event: TurnEvent) {
        self.inner.persist(event);
    }
}

impl HostControlPlane {
    /// P0-B：开启一次受状态追踪与取消树保护的会话执行守卫。
    pub(crate) fn begin_tracked_session(
        &self,
        session_id: impl Into<String>,
        phase_detail: &str,
    ) -> TrackedSessionGuard<'_> {
        TrackedSessionGuard::begin(self, session_id, phase_detail)
    }

    /// P0-B：受 `TrackedSessionGuard` + `HeartbeatTurnEventSink` 统一包裹的流式图步执行入口。
    ///
    /// 统一覆盖 Tauri（`execute_graph_run_stream`）、TUI/CLI（`start_ask_aware_turn_stream`）
    /// 与审批续轮（`continue_bound_graph_run_stream`）三条全部流式主路径，且不膨胀
    /// `execute_graph_run_stream_step` 函数行数。
    pub(crate) fn execute_tracked_graph_run_stream_step<S: TurnEventSink>(
        &self,
        sink: &S,
        prepared: PreparedGraphRunStream,
    ) -> Result<GraphRunTurnResponse, String> {
        let session_id = prepared
            .input
            .session_id
            .clone()
            .unwrap_or_else(|| crate::agent::session::DEFAULT_SESSION_ID.to_string());
        let state_guard = TrackedSessionGuard::begin_for_turn(
            self,
            &session_id,
            "streaming_turn",
            Some(prepared.turn_id.clone()),
        );
        let hb_sink = HeartbeatTurnEventSink::new(self, &session_id, sink);
        match self.execute_graph_run_stream_step(&hb_sink, prepared) {
            Ok(response) => {
                state_guard.finish_from_graph_phase(
                    &response.run.phase,
                    response.run.stop_reason.as_ref().map(|r| format!("{r:?}")),
                );
                Ok(response)
            }
            Err(error) => {
                state_guard.finish_failed(error.clone());
                Err(error)
            }
        }
    }

    /// P0-1：获取本控制面独占的 Provider 冷却注册表（隔离于全局单例）。
    pub fn cooldown_registry(
        &self,
    ) -> &Arc<crate::agent::provider::ProviderCooldownRegistry> {
        &self.cooldown_registry
    }

    /// P0-1：获取本控制面独占的子代理运行时作用域（隔离于全局单例）。
    pub fn subagent_scope(&self) -> &Arc<crate::agent::subagent_runtime::SubagentRuntimeScope> {
        &self.subagent_scope
    }

    /// P0-C：获取本控制面实例隔离的 Goal 存储与事件观察者作用域。
    pub fn goal_scope(&self) -> &Arc<pony_storage::goal::GoalStoreScope> {
        &self.goal_scope
    }

    /// P1-B：获取本控制面实例隔离的幂等双模式信箱。
    pub fn mailbox(&self) -> &Arc<crate::agent::mailbox::SessionMailbox> {
        &self.mailbox
    }

    /// P1-2：通过控制面统一投递异步信箱消息（支持 `delivery_id` 幂等、静默注入与唤醒投递），
    /// 并按唤醒语义在事件总线发布带分级标签的 `mailbox:delivered` 控制面事件。
    pub fn deliver_mailbox_message(
        &self,
        request: crate::agent::mailbox::MailboxDeliverRequest,
    ) -> Result<crate::agent::mailbox::MailboxDeliverOutcome, String> {
        let target = request.target.trim().to_string();
        let outcome = self.mailbox.deliver(request, now_event_ms())?;
        let tier = if outcome.should_wake {
            pony_protocol::attention::EventAttentionTier::Milestone
        } else {
            pony_protocol::attention::EventAttentionTier::Detail
        };
        self.event_bus.publish_control_event(
            &target,
            "mailbox:delivered",
            &outcome.message_id,
            tier,
            &serde_json::json!({
                "messageId": outcome.message_id,
                "deduplicated": outcome.deduplicated,
                "shouldWake": outcome.should_wake,
                "pendingInboxLen": outcome.pending_inbox_len,
                "mode": outcome.mode,
            }),
        );
        Ok(outcome)
    }

    /// P1-2：消费指定会话的待读信箱消息并格式化为上下文前缀；无待读消息返回 `None`。
    pub fn drain_mailbox_context(&self, session_id: &str) -> Option<String> {
        let drained = self.mailbox.drain(session_id);
        if drained.is_empty() {
            return None;
        }
        let mut lines = Vec::with_capacity(drained.len() + 1);
        lines.push("[Inbox Messages]".to_string());
        for msg in drained {
            let sender = msg.sender.as_deref().unwrap_or("system");
            lines.push(format!("- ({sender}): {}", msg.content));
        }
        Some(lines.join("
"))
    }

    /// P1-2：回合启动前自动把该会话已积压的静默/唤醒信箱消息注入模型输入，同时保持用户 `display_message` 干净。
    pub(super) fn inject_mailbox_into_turn_input(&self, input: &mut crate::agent::runtime::TurnInput) {
        let Some(sid) = input.session_id.as_deref() else {
            return;
        };
        let Some(prefix) = self.drain_mailbox_context(sid) else {
            return;
        };
        if input.display_message.is_none() {
            input.display_message = Some(input.message.clone());
        }
        input.message = format!("{prefix}

{}", input.message);
    }

    /// P1-C：获取本控制面实例隔离的可演进存储端口（Blob + 会话快照）。
    pub fn storage_port(&self) -> &Arc<dyn pony_storage::storage_port::StoragePort> {
        &self.storage_port
    }

    /// P1-C：获取本控制面实例隔离的热会话内存 LRU 闲置换出缓存。
    pub fn session_cache(&self) -> &Arc<pony_storage::session_lru::SessionLruCache<String>> {
        &self.session_cache
    }

    /// P1-3：持久化会话快照（经 `StoragePort` 单写队列落盘）并同步刷新热会话 LRU 缓存。
    pub fn save_tiered_session_snapshot(
        &self,
        session_id: &str,
        payload: &str,
        now_ms: u64,
    ) -> Result<(), String> {
        self.storage_port
            .sessions()
            .save_snapshot_json(session_id, payload)?;
        let _ = self
            .session_cache
            .put(session_id, payload.to_string(), payload.len(), now_ms);
        Ok(())
    }

    /// P1-3：分层读取会话快照——优先命中热 `SessionLruCache`，miss 时从 `StoragePort` 回读并回填热缓存。
    pub fn load_tiered_session_snapshot(
        &self,
        session_id: &str,
        now_ms: u64,
    ) -> Result<Option<String>, String> {
        if let Some(hit) = self.session_cache.get(session_id, now_ms) {
            return Ok(Some(hit));
        }
        let loaded = self.storage_port.sessions().load_snapshot_json(session_id)?;
        if let Some(ref payload) = loaded {
            let _ = self
                .session_cache
                .put(session_id, payload.clone(), payload.len(), now_ms);
        }
        Ok(loaded)
    }

    /// P1-3：按空闲 TTL 换出热缓存中的闲置会话（持久化快照保留在 `StoragePort`，随时可快读恢复）。
    pub fn evict_idle_session_snapshots(&self, now_ms: u64) -> Vec<String> {
        self.session_cache.evict_idle(now_ms)
    }

    /// P1-3：超大工具输出/附件按 16 KiB 阈值自动外置为 Blob 指针，小载荷保持内联。
    pub fn externalize_tool_output(
        &self,
        text: &str,
        content_type: &str,
    ) -> Result<pony_storage::storage_port::ExternalizedPayload, String> {
        pony_storage::storage_port::externalize_text(
            self.storage_port.blobs(),
            text,
            pony_storage::storage_port::DEFAULT_BLOB_INLINE_THRESHOLD_BYTES,
            content_type,
        )
    }

    /// P1-3：还原内联或外置 Blob 指针对应的完整文本。
    pub fn resolve_tool_output(
        &self,
        payload: &pony_storage::storage_port::ExternalizedPayload,
    ) -> Result<String, String> {
        pony_storage::storage_port::resolve_text(self.storage_port.blobs(), payload)
    }

    /// P2-A：获取本控制面实例隔离的实时 SSE/控制面事件总线。
    pub fn event_bus(&self) -> &Arc<crate::agent::sse_adapter::ControlPlaneEventBus> {
        &self.event_bus
    }

    /// P2-A：在 `SessionStore` 与 `CancellationTree` 中注册会话（使 `POST /v1/sessions` 立即对 `GET /v1/sessions` 可见）。
    pub fn ensure_session_registered(&self, session_id: &str) {
        let mut store = self
            .sessions_rwlock
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = store.load_history_cursor(Some(session_id));
        drop(store);
        let _ = self.cancel_tree.ensure_session_token(session_id);
    }

    /// P0-C：同步图步入口 `advance_graph_run_step` 的 `TrackedSessionGuard` 包装。
    pub(crate) fn execute_tracked_graph_run_advance_step(
        &self,
        run_id: String,
        input: TurnInput,
        turn_kind: Option<crate::agent::dispatcher::TurnKind>,
    ) -> Result<GraphRunTurnResponse, String> {
        let tracked_session_id = input
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .unwrap_or(&run_id)
            .to_string();
        let state_guard = self.begin_tracked_session(tracked_session_id, "graph_advance");
        match self.advance_graph_run_step(run_id, input, turn_kind) {
            Ok(response) => {
                let fail_reason = if response.run.phase == GraphRunPhase::Failed {
                    Some(response.decision.summary.clone())
                } else {
                    None
                };
                state_guard.finish_from_graph_phase(&response.run.phase, fail_reason);
                Ok(response)
            }
            Err(error) => {
                state_guard.finish_failed(error.clone());
                Err(error)
            }
        }
    }

    /// P1-1：返回本控制面子代理有界优先级队列的实时背压指标快照。
    pub fn subagent_queue_metrics(&self) -> crate::agent::priority_queue::SubagentQueueMetrics {
        self.subagent_scope.queue_metrics()
    }

    /// P1-1：为指定会话绑定角色权限预设（如 `BackgroundWorker` 禁止人工交互工具、`ReadOnlyAuditor` 禁止写/执行）。
    pub fn set_session_role_preset(
        &self,
        session_id: &str,
        preset: pony_tools::governed_executor::SessionRolePreset,
    ) {
        self.session_policies.set_role_preset(session_id, preset);
    }

    /// P1-1：为指定会话显式配置工具白名单/黑名单与预算隔离策略。
    pub fn set_session_tool_policy(
        &self,
        session_id: &str,
        policy: pony_tools::governed_executor::SessionToolPolicy,
    ) {
        self.session_policies.set_policy(session_id, policy);
    }

    /// P1-1：读取指定会话当前生效的工具与预算策略（未配置时返回 `None`）。
    pub fn get_session_tool_policy(
        &self,
        session_id: &str,
    ) -> Option<pony_tools::governed_executor::SessionToolPolicy> {
        self.session_policies.get_policy(session_id)
    }

    /// P0-2：获取本控制面的结构化级联取消树。
    pub fn cancel_tree(&self) -> &Arc<crate::agent::cancel_tree::CancellationTree> {
        &self.cancel_tree
    }

    /// P0-2：取消指定会话及其全部后代子代理会话，同步：
    /// 1) 级联触发 `cancel_tree` 令牌与回调（含子代理 `turn_cancel` 同步置位）；
    /// 2) 将所有受影响会话在 `agent_state_tracker` 标为 `Interrupted`；
    /// 3) 联动停止 `execution_control` 中属于这些会话的活跃 turn（避免直调 `cancel_session_tree` 漏停）；
    /// 4) 终止这些会话名下所有后台作业及子进程组（POSIX `killpg` / Windows Job Object），确保无孤儿进程。
    pub fn cancel_session_tree(&self, session_id: &str) -> usize {
        self.cancel_session_tree_for_turn(session_id, None)
    }

    fn cancel_session_tree_for_turn(
        &self,
        session_id: &str,
        owner_turn_id: Option<&str>,
    ) -> usize {
        let now_ms = now_event_ms();
        let (cancelled, cancelled_sessions) =
            self.cancel_tree.cancel_session_tree_collecting(session_id);
        let mut affected = cancelled_sessions.clone();
        if !affected.iter().any(|sid| sid == session_id) {
            affected.push(session_id.to_string());
        }
        for sid in &cancelled_sessions {
            self.agent_state_tracker.mark_interrupted(
                sid,
                Some("session_tree_cancelled".to_string()),
                now_ms,
            );
        }
        if !cancelled_sessions.iter().any(|sid| sid == session_id) {
            if let Some(snap) = self.agent_state_tracker.snapshot_at(session_id, now_ms) {
                if !matches!(
                    snap.state,
                    AgentRuntimeStateKind::Idle
                        | AgentRuntimeStateKind::Interrupted
                        | AgentRuntimeStateKind::Failed
                ) {
                    self.agent_state_tracker.mark_interrupted(
                        session_id,
                        Some("session_cancelled".to_string()),
                        now_ms,
                    );
                }
            }
        }
        for sid in &affected {
            for turn_id in self.execution_control.active_turn_ids_for_session(sid) {
                if sid == session_id && owner_turn_id.is_some_and(|owner| owner != turn_id) {
                    continue;
                }
                let _ = self
                    .execution_control
                    .request_stop(&turn_id, crate::agent::stop_escalation::StopReason::User);
            }
            let _ = pony_tools::jobs::kill_jobs_for_session(sid, Some("session_tree_cancelled"));
        }
        cancelled
    }

    /// P0-3：获取本控制面的单 Agent 权威状态追踪器。
    pub fn agent_state_tracker(
        &self,
    ) -> &Arc<crate::agent::agent_state_tracker::AgentStateTracker> {
        &self.agent_state_tracker
    }

    /// P0-3：读取指定会话的唯一权威 7 态运行状态快照（统一内部自检、UI 观察窗口与外部调用）。
    pub fn get_agent_state(&self, session_id: &str) -> AgentRuntimeStateSnapshot {
        self.get_agent_state_at(session_id, now_event_ms())
    }

    /// 在显式指定时刻 `now_ms` 读取权威运行状态快照（便于确定性测试租约与冷却到期）。
    pub fn get_agent_state_at(
        &self,
        session_id: &str,
        now_ms: u64,
    ) -> AgentRuntimeStateSnapshot {
        let tracked = self.agent_state_tracker.snapshot_at(session_id, now_ms);

        // 1. 检查持久化审批单；若内存已有更晚的 Interrupted/Failed 终态，不得被陈旧待决单掩盖。
        if let Some(store) = self.ask_store.as_ref() {
            if let Ok(pending) = store.load_pending(session_id) {
                if let Some(ask) = pending.first() {
                    let overridden_by_terminal = tracked.as_ref().is_some_and(|snap| {
                        matches!(
                            snap.state,
                            AgentRuntimeStateKind::Interrupted | AgentRuntimeStateKind::Failed
                        ) && snap.updated_at_ms >= ask.created_at_ms
                    });
                    if !overridden_by_terminal {
                        let (kind_state, phase_detail) = match ask.kind {
                            pony_protocol::control_types::PendingControlRequestKind::ExternalEvent => {
                                (AgentRuntimeStateKind::WaitingExternal, "waiting_external_event")
                            }
                            pony_protocol::control_types::PendingControlRequestKind::SubtaskWait => {
                                (AgentRuntimeStateKind::WaitingExternal, "waiting_subtask")
                            }
                            pony_protocol::control_types::PendingControlRequestKind::Interaction
                            | pony_protocol::control_types::PendingControlRequestKind::Approval => {
                                (AgentRuntimeStateKind::WaitingApproval, "pending_ask")
                            }
                        };
                        return AgentRuntimeStateSnapshot {
                            session_id: session_id.to_string(),
                            state: kind_state,
                            phase_detail: Some(phase_detail.to_string()),
                            started_at_ms: Some(ask.created_at_ms),
                            updated_at_ms: ask.created_at_ms,
                            lease_expires_at_ms: None,
                            blocking_reason: Some(ask.prompt.clone()),
                            pending_ask_id: Some(ask.request_id.clone()),
                            allowed_actions: kind_state.default_allowed_actions(),
                        };
                    }
                }
            }
        }

        // 2. 读取控制面实时状态追踪器（含 Working 租约过期转 Interrupted 与 Cooldown 到期转 Idle）。
        if let Some(snap) = tracked {
            return snap;
        }

        // 3. 回查持久化 GraphRunStore（遵循 PA-069-C 锁中毒恢复）。
        let latest = {
            let runs = self.graph_runs.lock().unwrap_or_else(|e| {
                tracing::warn!(
                    target: "control_plane",
                    error = %e,
                    "[pony-agent] graph run lock poisoned in get_agent_state_at"
                );
                e.into_inner()
            });
            runs.list_runs()
                .into_iter()
                .filter(|run| run.session_id.as_deref() == Some(session_id))
                .max_by_key(|run| run.updated_at_ms)
        };
        if let Some(latest) = latest {
            let (state, reason) = match latest.phase {
                crate::agent::graph::GraphRunPhase::Running => (
                    AgentRuntimeStateKind::Interrupted,
                    Some("persisted_running_without_active_lease".to_string()),
                ),
                crate::agent::graph::GraphRunPhase::WaitingUser => (
                    AgentRuntimeStateKind::WaitingApproval,
                    Some("graph_run_waiting_user".to_string()),
                ),
                crate::agent::graph::GraphRunPhase::Paused
                | crate::agent::graph::GraphRunPhase::Cancelled => (
                    AgentRuntimeStateKind::Interrupted,
                    Some("graph_run_interrupted".to_string()),
                ),
                crate::agent::graph::GraphRunPhase::Failed => (
                    AgentRuntimeStateKind::Failed,
                    latest.stop_reason.as_ref().map(|r| format!("{r:?}")),
                ),
                crate::agent::graph::GraphRunPhase::Ready
                | crate::agent::graph::GraphRunPhase::Completed => {
                    (AgentRuntimeStateKind::Idle, None)
                }
            };
            return AgentRuntimeStateSnapshot {
                session_id: session_id.to_string(),
                state,
                phase_detail: Some(format!("graph_run:{:?}", latest.phase).to_lowercase()),
                started_at_ms: Some(latest.created_at_ms),
                updated_at_ms: latest.updated_at_ms,
                lease_expires_at_ms: None,
                blocking_reason: reason,
                pending_ask_id: None,
                allowed_actions: state.default_allowed_actions(),
            };
        }

        AgentRuntimeStateSnapshot::idle(session_id, now_ms)
    }
}

pub(super) type P0InfraAndRuntime = (
    Arc<crate::agent::provider::ProviderCooldownRegistry>,
    Arc<crate::agent::subagent_runtime::SubagentRuntimeScope>,
    Arc<crate::agent::cancel_tree::CancellationTree>,
    Arc<crate::agent::agent_state_tracker::AgentStateTracker>,
    Arc<pony_storage::goal::GoalStoreScope>,
    crate::agent::runtime::AgentRuntime,
);

pub(super) fn default_agent_lease_store_path() -> std::path::PathBuf {
    pony_storage::sqlite_session::default_sqlite_path().with_file_name("agent-leases.json")
}

pub(super) fn build_p0_infra_and_runtime(
    provided: Option<crate::agent::runtime::AgentRuntime>,
    provided_builder: Option<crate::agent::runtime::AgentRuntimeBuilder>,
    goal_scope: Option<Arc<pony_storage::goal::GoalStoreScope>>,
    subagent_queue_config: Option<crate::agent::priority_queue::SubagentQueueConfig>,
    session_policies: Arc<pony_tools::governed_executor::SessionPolicyRegistry>,
    lease_store_path: Option<std::path::PathBuf>,
) -> P0InfraAndRuntime {
    let cooldown_registry: Arc<crate::agent::provider::ProviderCooldownRegistry> = Arc::default();
    let subagent_scope: Arc<crate::agent::subagent_runtime::SubagentRuntimeScope> = Arc::default();
    if let Some(cfg) = subagent_queue_config {
        subagent_scope.set_queue_config(cfg);
    }
    let cancel_tree: Arc<crate::agent::cancel_tree::CancellationTree> = Arc::default();
    let agent_state_tracker = match lease_store_path {
        Some(path) => Arc::new(
            crate::agent::agent_state_tracker::AgentStateTracker::with_persistence(
                crate::agent::agent_state_tracker::DEFAULT_AGENT_LEASE_TTL_MS,
                path,
                now_event_ms(),
            ),
        ),
        None => Arc::default(),
    };
    let goal_scope = goal_scope.unwrap_or_else(|| Arc::new(pony_storage::goal::GoalStoreScope::in_memory()));
    let runtime = match provided {
        Some(mut rt) => {
            rt.cooldown_registry = Arc::clone(&cooldown_registry);
            // P1-A：即使调用方经 `HostControlPlaneBuilder::runtime(rt)` 注入已有 runtime，
            // 也为当前控制面装配独立的实例级 `HostTurnEngine`，彻底解除全局 `OnceLock` 串话。
            let scoped_engine = Arc::new(
                crate::agent::subagent_runtime::HostTurnEngine::new()
                    .with_workspace_root(rt.workspace_root().map(std::path::PathBuf::from))
                    .with_shared_sessions(Some(rt.sessions_handle()))
                    .with_scope(Arc::clone(&subagent_scope))
                    .with_cancel_tree(Arc::clone(&cancel_tree))
                    .with_state_tracker(Arc::clone(&agent_state_tracker))
                    .with_cooldown_registry(Arc::clone(&cooldown_registry)),
            );
            subagent_scope.set_engine(scoped_engine);
            rt
        }
        None => provided_builder.unwrap_or_default()
            .cooldown_registry(Arc::clone(&cooldown_registry))
            .session_policies(session_policies)
            .subagent_wiring(
                Arc::clone(&subagent_scope),
                Arc::clone(&cancel_tree),
                Arc::clone(&agent_state_tracker),
            )
            .build(),
    };
    (cooldown_registry, subagent_scope, cancel_tree, agent_state_tracker, goal_scope, runtime)
}


pub(super) fn resolve_stop_escalation(
    provided: Option<Arc<crate::agent::stop_escalation::StopEscalation>>,
    execution_control: &crate::agent::execution_control::ExecutionControlRegistry,
) -> Arc<crate::agent::stop_escalation::StopEscalation> {
    provided.unwrap_or_else(|| {
        Arc::new(crate::agent::stop_escalation::StopEscalation::with_registry(
            crate::agent::stop_escalation::StopEscalationConfig::default(),
            execution_control.clone(),
        ))
    })
}

pub(super) fn resolve_storage_port(
    provided: Option<Arc<dyn pony_storage::storage_port::StoragePort>>,
) -> Arc<dyn pony_storage::storage_port::StoragePort> {
    provided.unwrap_or_else(|| {
        Arc::new(pony_storage::storage_port::CompositeStoragePort::in_memory())
    })
}

pub(super) fn resolve_session_cache(
    config: Option<pony_storage::session_lru::SessionLruConfig>,
) -> Arc<pony_storage::session_lru::SessionLruCache<String>> {
    Arc::new(pony_storage::session_lru::SessionLruCache::new(
        config.unwrap_or_default(),
    ))
}

/// P2-2（B1796122744899）：初始化插件 Sidecar 管理器，并在 `load_local_plugins == true` 时
/// fail-soft 装载默认本地注册表中全部已启用且通过双重信任校验的插件。
pub(super) fn init_plugin_sidecars(
    registry: Option<pony_tools::plugin_host::bundle::PluginRegistry>,
    dispatcher: &pony_tools::dispatcher::GovernedDispatcher,
) -> Arc<pony_tools::plugin_host::PluginSidecarManager> {
    let sidecars = Arc::new(pony_tools::plugin_host::PluginSidecarManager::new());
    if let Some(registry) = registry {
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        if let Err(err) = pony_tools::plugin_host::load_trusted_plugins(
            &registry,
            dispatcher,
            Some(sidecars.as_ref()),
            &cwd,
        ) {
            tracing::warn!(target: "control_plane", error = %err, "[pony-plugin] failed to load local plugins");
        }
    }
    sidecars
}

impl HostControlPlane {
    /// P2-2（B1796122744899）：从指定 `PluginRegistry` 按双重信任校验装载受信任插件与 Sidecar。
    pub fn load_trusted_plugins_from(
        &self,
        registry: &pony_tools::plugin_host::bundle::PluginRegistry,
        workspace_root: &std::path::Path,
    ) -> Result<pony_tools::plugin_host::PluginLoadReport, String> {
        pony_tools::plugin_host::load_trusted_plugins(
            registry,
            self.ask_dispatcher.as_ref(),
            Some(self.plugin_sidecars.as_ref()),
            workspace_root,
        )
    }

    /// P2-2（B1796122744899）：查询当前受控运行的插件 Sidecar 状态快照。
    pub fn list_running_plugin_sidecars(&self) -> Vec<pony_tools::plugin_host::SidecarStatus> {
        self.plugin_sidecars.list_running()
    }

    /// P2-2（B1796122744899）：停止并回收指定插件的 Sidecar 进程。
    pub fn stop_plugin_sidecar(&self, plugin_name: &str) -> Result<bool, String> {
        self.plugin_sidecars.stop_plugin(plugin_name)
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracked_session_guard_panic_cascades_to_children_and_marks_failed() {
        let plane = HostControlPlane::new();
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = plane.begin_tracked_session("panic-parent", "streaming");
            let child = plane
                .cancel_tree()
                .attach_child_session("panic-parent", "panic-child");
            plane
                .agent_state_tracker()
                .mark_working("panic-child", None, now_event_ms(), None);
            assert!(!child.is_cancelled());
            panic!("boom inside turn");
        }));
        assert!(res.is_err());
        let parent_snap = plane.get_agent_state("panic-parent");
        assert_eq!(parent_snap.state, AgentRuntimeStateKind::Failed);
        assert_eq!(parent_snap.blocking_reason.as_deref(), Some("turn_panicked"));
        // 子会话必须已被级联取消并标记 Interrupted，绝不成孤儿
        assert!(plane.cancel_tree().is_session_cancelled("panic-child"));
        assert_eq!(
            plane.get_agent_state("panic-child").state,
            AgentRuntimeStateKind::Interrupted
        );
    }

    #[test]
    fn finish_failed_preserves_interrupted_when_session_already_cancelled() {
        let plane = HostControlPlane::new();
        let guard = plane.begin_tracked_session("cancel-vs-fail", "streaming");
        plane.cancel_session_tree("cancel-vs-fail");
        guard.finish_failed("cancelled_io_err".to_string());
        assert_eq!(
            plane.get_agent_state("cancel-vs-fail").state,
            AgentRuntimeStateKind::Interrupted
        );
    }

    #[test]
    fn heartbeat_sink_renews_lease_and_captures_terminal_failure() {
        let plane = HostControlPlane::new();
        let _guard = plane.begin_tracked_session("hb-sess", "streaming");
        struct CaptureSink(std::sync::Mutex<Vec<TurnStreamEvent>>);
        impl TurnEventSink for CaptureSink {
            fn emit(&self, _name: &str, payload: TurnStreamEvent) {
                self.0.lock().unwrap().push(payload);
            }
        }
        let capture = CaptureSink(std::sync::Mutex::new(Vec::new()));
        let hb = HeartbeatTurnEventSink::new(&plane, "hb-sess", &capture);
        // 强制将上次心跳拨回 10s 前，模拟长回合触发节流续期
        hb.last_heartbeat_ms
            .store(now_event_ms().saturating_sub(10_000), Ordering::SeqCst);
        hb.maybe_heartbeat("executing_tool", now_event_ms());
        assert_eq!(
            plane.get_agent_state("hb-sess").phase_detail.as_deref(),
            Some("executing_tool")
        );

        let failed_evt: TurnStreamEvent = serde_json::from_value(serde_json::json!({
            "turnId": "t1",
            "sessionId": "hb-sess",
            "kind": "failed",
            "phase": "failed",
            "error": "ask_resume_unavailable"
        }))
        .expect("valid TurnStreamEvent");
        hb.emit("turn:failed", failed_evt);
        assert_eq!(
            hb.last_terminal_outcome(),
            Some(("failed".to_string(), Some(crate::agent::runtime::ASK_RESUME_UNAVAILABLE_CODE.to_string())))
        );
        assert_eq!(
            capture.0.lock().unwrap()[0].attention_tier,
            Some(crate::agent::attention::EventAttentionTier::Decision)
        );
    }

    #[test]
    fn control_plane_restarts_recover_persisted_working_lease_as_interrupted() {
        let dir = std::env::temp_dir().join(format!(
            "pony-agent-cp-lease-{}-{}",
            std::process::id(),
            now_event_ms()
        ));
        let lease_path = dir.join("agent-leases.json");
        let plane1 = crate::agent::control_plane::HostControlPlaneBuilder::new()
            .lease_store_path(lease_path.clone())
            .build();
        plane1.agent_state_tracker().mark_working(
            "restart-sess",
            Some("streaming_turn".to_string()),
            1_000,
            Some(500),
        );
        plane1.agent_state_tracker().flush_persistence();
        drop(plane1);

        let plane2 = crate::agent::control_plane::HostControlPlaneBuilder::new()
            .lease_store_path(lease_path)
            .build();
        let snap = plane2.get_agent_state("restart-sess");
        assert_eq!(snap.state, AgentRuntimeStateKind::Interrupted);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
