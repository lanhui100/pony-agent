//! 控制面 P0 基础设施命令面：实例作用域访问器、级联取消树、回合生命周期 RAII 守卫与权威 7 态快照读面。
//!
//! 独立拆出以遵守 `control_plane/mod.rs` 文件规模门禁（`npm run size:check`）。

use std::sync::Arc;

use pony_protocol::agent_state::{AgentRuntimeStateKind, AgentRuntimeStateSnapshot};

use super::{now_event_ms, HostControlPlane};

/// 回合生命周期 RAII 守卫（P0-B）：
/// - 构造时登记取消树令牌并标记 `Working`；
/// - 正常收口通过 `finish_from_turn_phase` / `finish_from_graph_phase` 准确落为 `Idle`/`WaitingApproval`/`Interrupted`/`Failed`；
/// - 若回合内部发生 panic 展开，Drop 兜底落为 `Failed("turn_panicked")` 并回收取消树令牌，绝不留僵尸态。
pub(crate) struct TrackedSessionGuard<'a> {
    plane: &'a HostControlPlane,
    session_id: String,
    finished: bool,
}

impl<'a> TrackedSessionGuard<'a> {
    pub(crate) fn begin(
        plane: &'a HostControlPlane,
        session_id: impl Into<String>,
        phase_detail: &str,
    ) -> Self {
        let session_id = session_id.into();
        plane.cancel_tree.ensure_session_token(&session_id);
        plane.agent_state_tracker.mark_working(
            &session_id,
            Some(phase_detail.to_string()),
            now_event_ms(),
            None,
        );
        Self {
            plane,
            session_id,
            finished: false,
        }
    }

    /// 按单回合终态字符串（`completed`/`failed`/`cancelled`/`suspended`）收口。
    pub(crate) fn finish_from_turn_phase(mut self, phase: &str, error: Option<String>) {
        self.finished = true;
        let now_ms = now_event_ms();
        let lower = phase.to_ascii_lowercase();
        if self.plane.cancel_tree.is_session_cancelled(&self.session_id) || lower == "cancelled" {
            self.plane.agent_state_tracker.mark_interrupted(
                &self.session_id,
                error.or_else(|| Some("turn_cancelled".to_string())),
                now_ms,
            );
            self.plane.cancel_tree.remove_session(&self.session_id);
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
            self.plane.cancel_tree.remove_session(&self.session_id);
        } else {
            self.plane
                .agent_state_tracker
                .mark_idle(&self.session_id, now_ms);
            self.plane.cancel_tree.remove_session(&self.session_id);
        }
    }

    /// 按跨回合 `GraphRunPhase` 收口（供流式 `start_ask_aware_turn_stream` 使用）。
    pub(crate) fn finish_from_graph_phase(
        mut self,
        phase: crate::agent::graph::GraphRunPhase,
        error: Option<String>,
    ) {
        self.finished = true;
        let now_ms = now_event_ms();
        if self.plane.cancel_tree.is_session_cancelled(&self.session_id)
            || matches!(
                phase,
                crate::agent::graph::GraphRunPhase::Cancelled
                    | crate::agent::graph::GraphRunPhase::Paused
            )
        {
            self.plane.agent_state_tracker.mark_interrupted(
                &self.session_id,
                error.or_else(|| Some("graph_run_interrupted".to_string())),
                now_ms,
            );
            self.plane.cancel_tree.remove_session(&self.session_id);
        } else if phase == crate::agent::graph::GraphRunPhase::WaitingUser {
            self.plane.agent_state_tracker.mark_waiting_approval(
                &self.session_id,
                None,
                error.or_else(|| Some("graph_run_waiting_user".to_string())),
                now_ms,
            );
        } else if phase == crate::agent::graph::GraphRunPhase::Failed {
            self.plane.agent_state_tracker.mark_failed(
                &self.session_id,
                error.or_else(|| Some("graph_run_failed".to_string())),
                now_ms,
            );
            self.plane.cancel_tree.remove_session(&self.session_id);
        } else {
            self.plane
                .agent_state_tracker
                .mark_idle(&self.session_id, now_ms);
            self.plane.cancel_tree.remove_session(&self.session_id);
        }
    }

    /// 按显式错误收口。
    pub(crate) fn finish_failed(mut self, error: String) {
        self.finished = true;
        self.plane
            .agent_state_tracker
            .mark_failed(&self.session_id, Some(error), now_event_ms());
        self.plane.cancel_tree.remove_session(&self.session_id);
    }
}

impl Drop for TrackedSessionGuard<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.plane.agent_state_tracker.mark_failed(
                &self.session_id,
                Some("turn_panicked".to_string()),
                now_event_ms(),
            );
            self.plane.cancel_tree.remove_session(&self.session_id);
        }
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

    /// P0-2：获取本控制面的结构化级联取消树。
    pub fn cancel_tree(&self) -> &Arc<crate::agent::cancel_tree::CancellationTree> {
        &self.cancel_tree
    }

    /// P0-2：取消指定会话及其全部后代子代理会话，并同步将所有被级联取消的会话标为 `Interrupted`。
    ///
    /// 若根会话此前未在取消树登记但在状态追踪器中处于活跃态，同样无条件标为 `Interrupted`。
    pub fn cancel_session_tree(&self, session_id: &str) -> usize {
        let now_ms = now_event_ms();
        let (cancelled, cancelled_sessions) =
            self.cancel_tree.cancel_session_tree_collecting(session_id);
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
    ///
    /// 优先级收敛规则：
    /// 1. 内存 `agent_state_tracker` 若存在晚于待决审批单的 `Interrupted`/`Failed` 终态，优先反映终态；
    /// 2. 持久化 `pending_asks` 中存在 `Pending` 审批单 → 返回 `WaitingApproval`；
    /// 3. 内存 `agent_state_tracker` 存在记录 → 按 `now_ms` 校验心跳租约与冷却到期；
    /// 4. 回查 `graph_runs` 最新记录（锁中毒按 PA-069-C 恢复）：持久化仍为 `Running` 但无活跃心跳租约 ⇒ `Interrupted`；
    /// 5. 其余返回 `Idle`。
    pub fn get_agent_state_at(
        &self,
        session_id: &str,
        now_ms: u64,
    ) -> AgentRuntimeStateSnapshot {
        let tracked = self.agent_state_tracker.snapshot_at(session_id, now_ms);

        // 1. 检查持久化审批单；但若内存已有更晚的 Interrupted/Failed 终态，不得被陈旧待决单掩盖。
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
                        return AgentRuntimeStateSnapshot {
                            session_id: session_id.to_string(),
                            state: AgentRuntimeStateKind::WaitingApproval,
                            phase_detail: Some("pending_ask".to_string()),
                            started_at_ms: Some(ask.created_at_ms),
                            updated_at_ms: ask.created_at_ms,
                            lease_expires_at_ms: None,
                            blocking_reason: Some(ask.prompt.clone()),
                            pending_ask_id: Some(ask.request_id.clone()),
                            allowed_actions: AgentRuntimeStateKind::WaitingApproval
                                .default_allowed_actions(),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracked_session_guard_marks_failed_and_cleans_cancel_tree_on_panic() {
        let plane = HostControlPlane::new();
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = plane.begin_tracked_session("panic-sess", "streaming");
            assert_eq!(
                plane.get_agent_state("panic-sess").state,
                AgentRuntimeStateKind::Working
            );
            panic!("boom inside turn");
        }));
        assert!(res.is_err());
        let snap = plane.get_agent_state("panic-sess");
        assert_eq!(snap.state, AgentRuntimeStateKind::Failed);
        assert_eq!(snap.blocking_reason.as_deref(), Some("turn_panicked"));
        assert!(!plane.cancel_tree().is_session_cancelled("panic-sess"));
    }
}
