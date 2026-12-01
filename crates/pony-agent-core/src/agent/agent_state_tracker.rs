//! 控制面级单 Agent 权威状态追踪与心跳租约管理器（P0-3）。
//!
//! 按 `HostControlPlane` 实例独立持有（非进程级全局单例），维护活跃会话的心跳租约，
//! 并与持久化审批表 / `GraphRunStore` 联合投影出唯一权威的 [`AgentRuntimeStateSnapshot`]。

use std::collections::HashMap;
use std::sync::Mutex;

use pony_protocol::agent_state::{AgentRuntimeStateKind, AgentRuntimeStateSnapshot};

/// 默认活跃心跳租约时长（30 秒）。
pub const DEFAULT_AGENT_LEASE_TTL_MS: u64 = 30_000;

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

    /// 标记会话进入 `Working` 态并签发心跳租约。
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
            .filter(|prev| prev.state == AgentRuntimeStateKind::Working)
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

    /// 续期活跃 `Working` 会话的心跳租约（若尚无记录则自动建立 `Working` 态）。
    pub fn heartbeat(
        &self,
        session_id: &str,
        phase_detail: Option<String>,
        now_ms: u64,
        lease_ttl_ms: Option<u64>,
    ) -> AgentRuntimeStateSnapshot {
        self.mark_working(session_id, phase_detail, now_ms, lease_ttl_ms)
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
        snap
    }

    /// 扫描并回收所有心跳租约已过期的 `Working` 会话，将其落为 `Interrupted`，返回被回收的会话 ID 列表。
    pub fn reap_stale_leases(&self, now_ms: u64) -> Vec<String> {
        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut reaped = Vec::new();
        for (sid, snap) in guard.iter_mut() {
            if snap.state == AgentRuntimeStateKind::Working {
                if let Some(exp) = snap.lease_expires_at_ms {
                    if now_ms >= exp {
                        *snap = snap.effective_at(now_ms);
                        reaped.push(sid.clone());
                    }
                }
            }
        }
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
