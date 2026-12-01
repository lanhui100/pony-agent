//! 控制面级单 Agent 权威状态追踪与心跳租约管理器（P0-3）。
//!
//! 按 `HostControlPlane` 实例独立持有（非进程级全局单例），维护活跃会话的心跳租约，
//! 并提供终态容量淘汰与防迟到心跳复活保护。

use std::collections::HashMap;
use std::sync::Mutex;

use pony_protocol::agent_state::{AgentRuntimeStateKind, AgentRuntimeStateSnapshot};

/// 默认活跃心跳租约时长（30 秒）。
pub const DEFAULT_AGENT_LEASE_TTL_MS: u64 = 30_000;

/// 终态记录保留上限（超出时淘汰最早更新的终态记录，活跃态永不淘汰）。
const MAX_TERMINAL_ENTRIES: usize = 256;

#[derive(Debug)]
pub struct AgentStateTracker {
    entries: Mutex<HashMap<String, AgentRuntimeStateSnapshot>>,
    default_lease_ttl_ms: u64,
}

impl Default for AgentStateTracker {
    fn default() -> Self {
        Self::new(DEFAULT_AGENT_LEASE_TTL_MS)
    }
}

impl AgentStateTracker {
    pub fn new(default_lease_ttl_ms: u64) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            default_lease_ttl_ms: default_lease_ttl_ms.max(1_000),
        }
    }

    fn is_terminal(state: AgentRuntimeStateKind) -> bool {
        matches!(
            state,
            AgentRuntimeStateKind::Idle
                | AgentRuntimeStateKind::Interrupted
                | AgentRuntimeStateKind::Failed
        )
    }

    fn evict_terminal_if_needed(entries: &mut HashMap<String, AgentRuntimeStateSnapshot>) {
        let terminal_count = entries
            .values()
            .filter(|snap| Self::is_terminal(snap.state))
            .count();
        if terminal_count <= MAX_TERMINAL_ENTRIES {
            return;
        }
        let excess = terminal_count - MAX_TERMINAL_ENTRIES;
        let mut candidates: Vec<(String, u64)> = entries
            .iter()
            .filter(|(_, snap)| Self::is_terminal(snap.state))
            .map(|(k, v)| (k.clone(), v.updated_at_ms))
            .collect();
        candidates.sort_by_key(|(_, ts)| *ts);
        for (key, _) in candidates.into_iter().take(excess) {
            entries.remove(&key);
        }
    }

    /// 标记会话进入 `Working` 态并签发心跳租约。
    /// 仅当旧 `Working` 租约尚未过期时才继承其 `started_at_ms`。
    pub fn mark_working(
        &self,
        session_id: &str,
        phase_detail: Option<String>,
        now_ms: u64,
        lease_ttl_ms: Option<u64>,
    ) -> AgentRuntimeStateSnapshot {
        let ttl = lease_ttl_ms.unwrap_or(self.default_lease_ttl_ms).max(1_000);
        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let started_at_ms = guard
            .get(session_id)
            .filter(|prev| {
                prev.state == AgentRuntimeStateKind::Working
                    && prev.lease_expires_at_ms.is_none_or(|exp| now_ms < exp)
            })
            .and_then(|prev| prev.started_at_ms)
            .or(Some(now_ms));
        let snap = AgentRuntimeStateSnapshot {
            session_id: session_id.to_string(),
            state: AgentRuntimeStateKind::Working,
            phase_detail,
            started_at_ms,
            updated_at_ms: now_ms,
            lease_expires_at_ms: Some(now_ms.saturating_add(ttl)),
            blocking_reason: None,
            pending_ask_id: None,
            allowed_actions: AgentRuntimeStateKind::Working.default_allowed_actions(),
        };
        guard.insert(session_id.to_string(), snap.clone());
        snap
    }

    /// 仅续期当前仍处于**未过期 `Working` 态**的会话心跳；
    /// 若会话已被取消（`Interrupted`）、失败或已完结，直接返回 `None`，绝不将已取消会话“复活”为 `Working`。
    pub fn heartbeat(
        &self,
        session_id: &str,
        phase_detail: Option<String>,
        now_ms: u64,
        lease_ttl_ms: Option<u64>,
    ) -> Option<AgentRuntimeStateSnapshot> {
        let ttl = lease_ttl_ms.unwrap_or(self.default_lease_ttl_ms).max(1_000);
        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let prev = guard.get(session_id)?;
        if prev.state != AgentRuntimeStateKind::Working {
            return None;
        }
        if prev.lease_expires_at_ms.is_some_and(|exp| now_ms >= exp) {
            return None;
        }
        let snap = AgentRuntimeStateSnapshot {
            session_id: session_id.to_string(),
            state: AgentRuntimeStateKind::Working,
            phase_detail: phase_detail.or_else(|| prev.phase_detail.clone()),
            started_at_ms: prev.started_at_ms.or(Some(now_ms)),
            updated_at_ms: now_ms,
            lease_expires_at_ms: Some(now_ms.saturating_add(ttl)),
            blocking_reason: None,
            pending_ask_id: None,
            allowed_actions: AgentRuntimeStateKind::Working.default_allowed_actions(),
        };
        guard.insert(session_id.to_string(), snap.clone());
        Some(snap)
    }

    /// 标记会话挂起等待人工审批。
    pub fn mark_waiting_approval(
        &self,
        session_id: &str,
        pending_ask_id: Option<String>,
        blocking_reason: Option<String>,
        now_ms: u64,
    ) -> AgentRuntimeStateSnapshot {
        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let started_at_ms = guard.get(session_id).and_then(|p| p.started_at_ms);
        let snap = AgentRuntimeStateSnapshot {
            session_id: session_id.to_string(),
            state: AgentRuntimeStateKind::WaitingApproval,
            phase_detail: Some("waiting_approval".to_string()),
            started_at_ms,
            updated_at_ms: now_ms,
            lease_expires_at_ms: None,
            blocking_reason,
            pending_ask_id,
            allowed_actions: AgentRuntimeStateKind::WaitingApproval.default_allowed_actions(),
        };
        guard.insert(session_id.to_string(), snap.clone());
        snap
    }

    /// 标记会话挂起等待外部异步事件/子任务。
    pub fn mark_waiting_external(
        &self,
        session_id: &str,
        blocking_reason: Option<String>,
        now_ms: u64,
    ) -> AgentRuntimeStateSnapshot {
        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let started_at_ms = guard.get(session_id).and_then(|p| p.started_at_ms);
        let snap = AgentRuntimeStateSnapshot {
            session_id: session_id.to_string(),
            state: AgentRuntimeStateKind::WaitingExternal,
            phase_detail: Some("waiting_external".to_string()),
            started_at_ms,
            updated_at_ms: now_ms,
            lease_expires_at_ms: None,
            blocking_reason,
            pending_ask_id: None,
            allowed_actions: AgentRuntimeStateKind::WaitingExternal.default_allowed_actions(),
        };
        guard.insert(session_id.to_string(), snap.clone());
        snap
    }

    /// 标记会话进入限流/重试冷却态。
    pub fn mark_cooldown(
        &self,
        session_id: &str,
        blocking_reason: Option<String>,
        until_ms: Option<u64>,
        now_ms: u64,
    ) -> AgentRuntimeStateSnapshot {
        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let started_at_ms = guard.get(session_id).and_then(|p| p.started_at_ms);
        let snap = AgentRuntimeStateSnapshot {
            session_id: session_id.to_string(),
            state: AgentRuntimeStateKind::Cooldown,
            phase_detail: Some("cooldown".to_string()),
            started_at_ms,
            updated_at_ms: now_ms,
            lease_expires_at_ms: until_ms,
            blocking_reason,
            pending_ask_id: None,
            allowed_actions: AgentRuntimeStateKind::Cooldown.default_allowed_actions(),
        };
        guard.insert(session_id.to_string(), snap.clone());
        snap
    }

    /// 标记会话异常中断（如用户取消或租约过期）。
    pub fn mark_interrupted(
        &self,
        session_id: &str,
        reason: Option<String>,
        now_ms: u64,
    ) -> AgentRuntimeStateSnapshot {
        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let started_at_ms = guard.get(session_id).and_then(|p| p.started_at_ms);
        let snap = AgentRuntimeStateSnapshot {
            session_id: session_id.to_string(),
            state: AgentRuntimeStateKind::Interrupted,
            phase_detail: Some("interrupted".to_string()),
            started_at_ms,
            updated_at_ms: now_ms,
            lease_expires_at_ms: None,
            blocking_reason: reason,
            pending_ask_id: None,
            allowed_actions: AgentRuntimeStateKind::Interrupted.default_allowed_actions(),
        };
        guard.insert(session_id.to_string(), snap.clone());
        Self::evict_terminal_if_needed(&mut guard);
        snap
    }

    /// 标记会话执行失败。
    pub fn mark_failed(
        &self,
        session_id: &str,
        reason: Option<String>,
        now_ms: u64,
    ) -> AgentRuntimeStateSnapshot {
        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let started_at_ms = guard.get(session_id).and_then(|p| p.started_at_ms);
        let snap = AgentRuntimeStateSnapshot {
            session_id: session_id.to_string(),
            state: AgentRuntimeStateKind::Failed,
            phase_detail: Some("failed".to_string()),
            started_at_ms,
            updated_at_ms: now_ms,
            lease_expires_at_ms: None,
            blocking_reason: reason,
            pending_ask_id: None,
            allowed_actions: AgentRuntimeStateKind::Failed.default_allowed_actions(),
        };
        guard.insert(session_id.to_string(), snap.clone());
        Self::evict_terminal_if_needed(&mut guard);
        snap
    }

    /// 标记会话回到空闲态。
    pub fn mark_idle(&self, session_id: &str, now_ms: u64) -> AgentRuntimeStateSnapshot {
        let snap = AgentRuntimeStateSnapshot::idle(session_id, now_ms);
        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.insert(session_id.to_string(), snap.clone());
        Self::evict_terminal_if_needed(&mut guard);
        snap
    }

    /// 显式移除已清理会话的内存记录。
    pub fn remove_session(&self, session_id: &str) {
        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.remove(session_id);
    }

    /// 扫描并回收所有心跳租约已过期的 `Working` 会话（转为 `Interrupted`）与已到期 `Cooldown` 会话（转为 `Idle`）。
    pub fn reap_stale_leases(&self, now_ms: u64) -> Vec<String> {
        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut reaped = Vec::new();
        for (sid, snap) in guard.iter_mut() {
            let effective = snap.effective_at(now_ms);
            if effective.state != snap.state {
                *snap = effective;
                reaped.push(sid.clone());
            }
        }
        Self::evict_terminal_if_needed(&mut guard);
        reaped
    }

    /// 读取指定会话在 `now_ms` 时刻的有效状态快照。
    pub fn snapshot_at(&self, session_id: &str, now_ms: u64) -> Option<AgentRuntimeStateSnapshot> {
        let guard = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.get(session_id).map(|snap| snap.effective_at(now_ms))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_heartbeat_cannot_resurrect_interrupted_or_expired_session() {
        let tracker = AgentStateTracker::new(10_000);
        tracker.mark_working("s1", Some("calling_model".to_string()), 1_000, Some(10_000));
        assert!(tracker
            .heartbeat("s1", Some("streaming".to_string()), 5_000, Some(10_000))
            .is_some());

        tracker.mark_interrupted("s1", Some("user_stop".to_string()), 6_000);
        assert!(tracker
            .heartbeat("s1", Some("late".to_string()), 6_500, Some(10_000))
            .is_none());
        assert_eq!(
            tracker.snapshot_at("s1", 7_000).unwrap().state,
            AgentRuntimeStateKind::Interrupted
        );
    }

    #[test]
    fn reap_stale_leases_transitions_working_and_cooldown() {
        let tracker = AgentStateTracker::new(5_000);
        tracker.mark_working("w1", None, 1_000, Some(5_000));
        tracker.mark_cooldown("c1", Some("429".to_string()), Some(4_000), 1_000);
        let reaped = tracker.reap_stale_leases(6_000);
        assert_eq!(reaped.len(), 2);
        assert_eq!(
            tracker.snapshot_at("w1", 6_000).unwrap().state,
            AgentRuntimeStateKind::Interrupted
        );
        assert_eq!(
            tracker.snapshot_at("c1", 6_000).unwrap().state,
            AgentRuntimeStateKind::Idle
        );
    }
}
