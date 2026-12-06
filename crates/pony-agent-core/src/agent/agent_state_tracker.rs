//! 控制面级单 Agent 权威状态追踪与心跳租约管理器（P0-3）。
//!
//! 按 `HostControlPlane` 实例独立持有（非进程级全局单例），维护活跃会话的心跳租约，
//! 并提供终态容量淘汰与防迟到心跳复活保护。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use pony_protocol::agent_state::{AgentRuntimeStateKind, AgentRuntimeStateSnapshot};
use serde::{Deserialize, Serialize};

/// 默认活跃心跳租约时长（30 秒）。
pub const DEFAULT_AGENT_LEASE_TTL_MS: u64 = 30_000;

/// 终态记录保留上限（超出时淘汰最早更新的终态记录，活跃态永不淘汰）。
const MAX_TERMINAL_ENTRIES: usize = 256;
static TMP_FILE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedLeaseState {
    owner_pid: u32,
    entries: HashMap<String, AgentRuntimeStateSnapshot>,
}

#[derive(Debug)]
pub struct AgentStateTracker {
    entries: Mutex<HashMap<String, AgentRuntimeStateSnapshot>>,
    default_lease_ttl_ms: u64,
    lease_store_path: Option<PathBuf>,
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
            lease_store_path: None,
        }
    }

    /// B1796122744543：带持久化租约文件的状态追踪器。
    ///
    /// 启动装载时自动执行重启恢复：
    /// - 凡属于前序进程（`owner_pid != current_pid`）的 `Working` 租约立即转为 `Interrupted`；
    /// - 凡在 `now_ms` 已过期的 `Working` / `Cooldown` 租约按 `effective_at(now_ms)` 自动收口；
    /// - 恢复后的快照立即原子写回磁盘。
    pub fn with_persistence(default_lease_ttl_ms: u64, path: PathBuf, now_ms: u64) -> Self {
        let mut entries = HashMap::new();
        let mut needs_flush = false;
        if let Ok(raw) = std::fs::read_to_string(&path) {
            match serde_json::from_str::<PersistedLeaseState>(&raw) {
                Ok(persisted) => {
                    let pid_changed = persisted.owner_pid != std::process::id();
                    for (sid, snap) in persisted.entries {
                        let recovered =
                            if snap.state == AgentRuntimeStateKind::Working && pid_changed {
                                needs_flush = true;
                                AgentRuntimeStateSnapshot {
                                    session_id: snap.session_id,
                                    state: AgentRuntimeStateKind::Interrupted,
                                    phase_detail: Some("interrupted_on_restart".to_string()),
                                    started_at_ms: snap.started_at_ms,
                                    updated_at_ms: now_ms,
                                    lease_expires_at_ms: None,
                                    blocking_reason: Some("process_restarted".to_string()),
                                    pending_ask_id: None,
                                    allowed_actions: AgentRuntimeStateKind::Interrupted
                                        .default_allowed_actions(),
                                }
                            } else {
                                let eff = snap.effective_at(now_ms);
                                if eff.state != snap.state {
                                    needs_flush = true;
                                }
                                eff
                            };
                        entries.insert(sid, recovered);
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        target: "agent_state_tracker",
                        path = %path.display(),
                        error = %error,
                        "[pony-agent] failed to parse persisted agent lease file; starting clean"
                    );
                }
            }
        }
        Self::evict_terminal_if_needed(&mut entries);
        if needs_flush {
            Self::persist_entries(&path, &entries);
        }
        Self {
            entries: Mutex::new(entries),
            default_lease_ttl_ms: default_lease_ttl_ms.max(1_000),
            lease_store_path: Some(path),
        }
    }

    fn persist_entries(path: &Path, entries: &HashMap<String, AgentRuntimeStateSnapshot>) {
        if let Some(parent) = path.parent() {
            if let Err(error) = std::fs::create_dir_all(parent) {
                tracing::warn!(
                    target: "agent_state_tracker",
                    path = %path.display(),
                    error = %error,
                    "[pony-agent] failed to create parent dir for lease store"
                );
                return;
            }
        }
        let payload = PersistedLeaseState {
            owner_pid: std::process::id(),
            entries: entries.clone(),
        };
        let Ok(json) = serde_json::to_string_pretty(&payload) else {
            return;
        };
        let seq = TMP_FILE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp_name = format!(
            "{}.tmp.{}.{}",
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("agent-leases.json"),
            std::process::id(),
            seq
        );
        let tmp_path = path.with_file_name(tmp_name);
        if let Err(error) = std::fs::write(&tmp_path, json) {
            tracing::warn!(
                target: "agent_state_tracker",
                path = %tmp_path.display(),
                error = %error,
                "[pony-agent] failed to write temp lease file"
            );
            return;
        }
        if let Err(error) = std::fs::rename(&tmp_path, path) {
            tracing::warn!(
                target: "agent_state_tracker",
                path = %path.display(),
                error = %error,
                "[pony-agent] failed to atomically replace lease file"
            );
            let _ = std::fs::remove_file(&tmp_path);
        }
    }

    fn persist_if_configured(&self, entries: &HashMap<String, AgentRuntimeStateSnapshot>) {
        if let Some(path) = self.lease_store_path.as_deref() {
            Self::persist_entries(path, entries);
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
        self.persist_if_configured(&guard);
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
        self.persist_if_configured(&guard);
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
        self.persist_if_configured(&guard);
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
        self.persist_if_configured(&guard);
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
        self.persist_if_configured(&guard);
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
        self.persist_if_configured(&guard);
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
        self.persist_if_configured(&guard);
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
        self.persist_if_configured(&guard);
        snap
    }

    /// 显式移除已清理会话的内存记录。
    pub fn remove_session(&self, session_id: &str) {
        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.remove(session_id).is_some() {
            self.persist_if_configured(&guard);
        }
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
        if !reaped.is_empty() {
            self.persist_if_configured(&guard);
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

    #[test]
    fn persisted_working_lease_recovers_as_interrupted_on_restart() {
        let dir = std::env::temp_dir().join(format!(
            "pony-agent-lease-restart-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let path = dir.join("agent-leases.json");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let mut stale_entries = HashMap::new();
        stale_entries.insert(
            "crashed-sess".to_string(),
            AgentRuntimeStateSnapshot {
                session_id: "crashed-sess".to_string(),
                state: AgentRuntimeStateKind::Working,
                phase_detail: Some("calling_model".to_string()),
                started_at_ms: Some(1_000),
                updated_at_ms: 2_000,
                lease_expires_at_ms: Some(99_000),
                blocking_reason: None,
                pending_ask_id: None,
                allowed_actions: AgentRuntimeStateKind::Working.default_allowed_actions(),
            },
        );
        let stale = PersistedLeaseState {
            owner_pid: std::process::id().wrapping_add(99_999),
            entries: stale_entries,
        };
        std::fs::write(&path, serde_json::to_string(&stale).expect("serialize"))
            .expect("write stale lease");

        let recovered = AgentStateTracker::with_persistence(30_000, path.clone(), 5_000);
        let snap = recovered
            .snapshot_at("crashed-sess", 5_000)
            .expect("recovered snapshot present");
        assert_eq!(snap.state, AgentRuntimeStateKind::Interrupted);
        assert_eq!(snap.blocking_reason.as_deref(), Some("process_restarted"));
        assert!(recovered
            .heartbeat("crashed-sess", Some("late".to_string()), 5_500, None)
            .is_none());

        recovered.mark_working("expiring-sess", Some("tool".to_string()), 10_000, Some(5_000));
        let reloaded = AgentStateTracker::with_persistence(30_000, path.clone(), 20_000);
        assert_eq!(
            reloaded.snapshot_at("expiring-sess", 20_000).unwrap().state,
            AgentRuntimeStateKind::Interrupted
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupted_lease_file_falls_back_cleanly() {
        let dir = std::env::temp_dir().join(format!(
            "pony-agent-lease-corrupt-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let path = dir.join("agent-leases.json");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        std::fs::write(&path, "{ not valid json !!!").expect("write corrupt lease file");

        let tracker = AgentStateTracker::with_persistence(30_000, path.clone(), 1_000);
        assert!(tracker.snapshot_at("any", 1_000).is_none());

        tracker.mark_working("fresh-sess", Some("running".to_string()), 2_000, Some(10_000));
        let reloaded = AgentStateTracker::with_persistence(30_000, path.clone(), 3_000);
        assert_eq!(
            reloaded.snapshot_at("fresh-sess", 3_000).unwrap().state,
            AgentRuntimeStateKind::Working
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
