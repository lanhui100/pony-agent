//! Phase 4（P2）：会话级冻结 `delegation_pool` 与 `memory` 前缀。
//!
//! 动机：
//! - `delegation_pool` 与 `memory` 位于历史对话之前的系统前缀区；若会话中途因磁盘配置变更
//!   或 `append_turn` 新抽取/更新/删除的长期记忆而改写前缀，会直接击穿整段历史对话的 KV Cache。
//! - 本模块按 `conversation_id`（及压缩纪元 `last_compacted_trace_turn_id`）冻结首轮基线：
//!   * 同一压缩纪元内且 `turn_count >= last_seen_turn_count`（含同轮重复调用如 Prefix-Fork 压缩
//!     与重试）时，`delegation_pool` 与 `memory` 前缀逐字节不变；
//!   * `delegation_pool` 盘上变更在当前压缩纪元内保持冻结，直到新会话、回退或压缩后生效；
//!   * 会话中途新增/更新/删除的结构化 `LongTermMemoryEntry` 通过 `memory_delta_notice` 注入尾部
//!     易变 `<system-reminder>`（`+ [kind] content` / `- [kind] content`），保留多行条目边界且
//!     不破坏前缀缓存；
//!   * 发生上下文压缩（`last_compacted_trace_turn_id` 变化）或会话回退（`turn_count < last_seen_turn_count`）
//!     时，自动刷新基线；
//!   * `HarnessMode::Minimal` 不包含 `memory` 与 `delegation_pool`，因此直接旁路本冻结层。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};

use crate::agent::context::LongTermMemoryEntry;

const MAX_FROZEN_PREFIX_SESSIONS: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct MemoryEntryKey {
    kind: String,
    content: String,
    source: String,
}

impl From<&LongTermMemoryEntry> for MemoryEntryKey {
    fn from(entry: &LongTermMemoryEntry) -> Self {
        Self {
            kind: entry.kind.clone(),
            content: entry.content.clone(),
            source: entry.source.clone(),
        }
    }
}

#[derive(Debug, Clone)]
struct FrozenPrefixEntry {
    delegation_pool: Option<String>,
    memory: Vec<String>,
    memory_entries: Vec<MemoryEntryKey>,
    last_compacted_trace_turn_id: Option<String>,
    last_seen_turn_count: usize,
    last_access_tick: u64,
}

#[derive(Debug, Default)]
struct FrozenPrefixRegistry {
    tick: u64,
    entries: HashMap<String, FrozenPrefixEntry>,
}

impl FrozenPrefixRegistry {
    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    fn evict_if_over_capacity(&mut self) {
        while self.entries.len() > MAX_FROZEN_PREFIX_SESSIONS {
            let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_access_tick)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.entries.remove(&oldest_key);
        }
    }
}

/// 实例级会话前缀冻结注册表。
#[derive(Debug, Default)]
pub struct SessionPrefixFreezeRegistry {
    inner: Mutex<FrozenPrefixRegistry>,
}

impl SessionPrefixFreezeRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

static DEFAULT_FROZEN_PREFIX_REGISTRY: LazyLock<Arc<SessionPrefixFreezeRegistry>> =
    LazyLock::new(|| Arc::new(SessionPrefixFreezeRegistry::new()));

std::thread_local! {
    static SCOPED_FROZEN_PREFIX_REGISTRY: std::cell::RefCell<Option<Arc<SessionPrefixFreezeRegistry>>> =
        const { std::cell::RefCell::new(None) };
}

struct FrozenPrefixScopeGuard {
    previous: Option<Arc<SessionPrefixFreezeRegistry>>,
}

impl Drop for FrozenPrefixScopeGuard {
    fn drop(&mut self) {
        SCOPED_FROZEN_PREFIX_REGISTRY.with(|cell| {
            *cell.borrow_mut() = self.previous.take();
        });
    }
}

/// 在当前线程作用域内将会话前缀冻结缓存绑定到指定实例注册表。
pub(crate) fn with_frozen_prefix_registry<R>(
    registry: Arc<SessionPrefixFreezeRegistry>,
    f: impl FnOnce() -> R,
) -> R {
    let previous = SCOPED_FROZEN_PREFIX_REGISTRY.with(|cell| cell.borrow_mut().replace(registry));
    let _guard = FrozenPrefixScopeGuard { previous };
    f()
}

/// 返回当前活跃的会话前缀冻结注册表（优先线程作用域绑定，否则回落全局默认槽位）。
#[must_use]
pub(crate) fn active_frozen_prefix_registry() -> Arc<SessionPrefixFreezeRegistry> {
    SCOPED_FROZEN_PREFIX_REGISTRY.with(|cell| {
        cell.borrow().as_ref().map_or_else(
            || Arc::clone(&DEFAULT_FROZEN_PREFIX_REGISTRY),
            Arc::clone,
        )
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FrozenSessionPrefixOutcome {
    pub delegation_pool: Option<String>,
    pub memory: Vec<String>,
    pub memory_delta_notice: Option<String>,
}

fn compute_structured_memory_delta(
    baseline: &[MemoryEntryKey],
    live: &[MemoryEntryKey],
) -> Option<String> {
    if baseline == live {
        return None;
    }
    let baseline_set: HashSet<&MemoryEntryKey> = baseline.iter().collect();
    let live_set: HashSet<&MemoryEntryKey> = live.iter().collect();

    let mut lines = Vec::new();
    for entry in baseline {
        if !live_set.contains(entry) {
            lines.push(format!("- [{}] {}", entry.kind, entry.content));
        }
    }
    for entry in live {
        if !baseline_set.contains(entry) {
            lines.push(format!("+ [{}] {}", entry.kind, entry.content));
        }
    }
    if lines.is_empty() {
        return None;
    }
    Some(format!("[Session Memory Delta]\n{}", lines.join("\n")))
}

/// 解析本轮应使用的会话级冻结 `delegation_pool`、`memory` 以及可选的尾部记忆增量提示。
pub(crate) fn resolve_frozen_session_prefix(
    conversation_id: &str,
    turn_count: usize,
    last_compacted_trace_turn_id: Option<&str>,
    live_delegation_pool: Option<String>,
    live_memory: Vec<String>,
    live_memory_entries: &[LongTermMemoryEntry],
) -> FrozenSessionPrefixOutcome {
    let key = conversation_id.trim();
    if key.is_empty() {
        return FrozenSessionPrefixOutcome {
            delegation_pool: live_delegation_pool,
            memory: live_memory,
            memory_delta_notice: None,
        };
    }
    let compaction_tag = last_compacted_trace_turn_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let live_keys: Vec<MemoryEntryKey> = live_memory_entries.iter().map(MemoryEntryKey::from).collect();

    let reg = active_frozen_prefix_registry();
    let mut guard = reg.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let tick = guard.next_tick();

    // 同压缩纪元且 turn_count 未回退（含同轮重复调用如 Prefix-Fork 压缩或重试）=> 复用冻结基线。
    if let Some(existing) = guard.entries.get_mut(key) {
        if existing.last_compacted_trace_turn_id == compaction_tag
            && turn_count >= existing.last_seen_turn_count
        {
            existing.last_seen_turn_count = turn_count;
            existing.last_access_tick = tick;
            let memory_delta_notice =
                compute_structured_memory_delta(&existing.memory_entries, &live_keys);
            return FrozenSessionPrefixOutcome {
                delegation_pool: existing.delegation_pool.clone(),
                memory: existing.memory.clone(),
                memory_delta_notice,
            };
        }
    }

    // 首次建基线、发生压缩（compaction_tag 变更）或发生回退（turn_count < last_seen_turn_count）=> 刷新基线。
    guard.entries.insert(
        key.to_string(),
        FrozenPrefixEntry {
            delegation_pool: live_delegation_pool.clone(),
            memory: live_memory.clone(),
            memory_entries: live_keys,
            last_compacted_trace_turn_id: compaction_tag,
            last_seen_turn_count: turn_count,
            last_access_tick: tick,
        },
    );
    guard.evict_if_over_capacity();

    FrozenSessionPrefixOutcome {
        delegation_pool: live_delegation_pool,
        memory: live_memory,
        memory_delta_notice: None,
    }
}

/// 合并 `semistable` 变更提示与 `memory` 增量提示，供尾部易变 `<system-reminder>` 使用。
pub(crate) fn combine_delta_notices(
    semistable_delta: Option<&str>,
    memory_delta: Option<&str>,
) -> Option<String> {
    let parts: Vec<&str> = [semistable_delta, memory_delta]
        .into_iter()
        .flatten()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n\n"))
    }
}

/// 一次性应用会话级冻结前缀并合并 delta_notice，避免撑大 `context.rs` 主装配函数。
pub(crate) fn freeze_prompt_memory_and_pool(
    session: &crate::agent::context::SessionContext,
    live_delegation_pool: Option<String>,
    live_memory: Vec<String>,
    live_memory_entries: &[LongTermMemoryEntry],
    semistable_delta: Option<&str>,
) -> (Option<String>, Vec<String>, Option<String>) {
    let out = resolve_frozen_session_prefix(
        &session.conversation_id,
        session.turn_count,
        session.last_compacted_trace_turn_id.as_deref(),
        live_delegation_pool,
        live_memory,
        live_memory_entries,
    );
    let combined = combine_delta_notices(semistable_delta, out.memory_delta_notice.as_deref());
    (out.delegation_pool, out.memory, combined)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem(kind: &str, content: &str) -> LongTermMemoryEntry {
        LongTermMemoryEntry {
            kind: kind.to_string(),
            content: content.to_string(),
            source: "explicit_user_message".to_string(),
            updated_at_ms: 0,
        }
    }

    #[test]
    fn freezes_pool_and_memory_across_same_turn_next_turn_updates_removals_rewind_and_compaction() {
        let sid = format!("pa-freeze-test-{}", uuid::Uuid::new_v4());
        let e1 = mem("user_preference", "Reply concisely");
        let e2 = mem("active_task_focus", "Line 1\nLine 2");

        // Turn 0 建立基线（空记忆）
        let t0 = resolve_frozen_session_prefix(&sid, 0, None, Some("pool-v1".to_string()), vec![], &[]);
        assert_eq!(t0.delegation_pool.as_deref(), Some("pool-v1"));
        assert!(t0.memory.is_empty());
        assert!(t0.memory_delta_notice.is_none());

        // Turn 0 同轮重复调用（例如 Prefix-Fork 压缩/重试）：不覆盖基线
        let t0_repeat = resolve_frozen_session_prefix(
            &sid,
            0,
            None,
            Some("pool-mutated-same-turn".to_string()),
            vec!["Long-term memory status: available. Retrieved 1 long-term memory entry for this session.".to_string()],
            std::slice::from_ref(&e1),
        );
        assert_eq!(t0_repeat.delegation_pool.as_deref(), Some("pool-v1"));
        assert!(t0_repeat.memory.is_empty());
        assert!(t0_repeat
            .memory_delta_notice
            .as_deref()
            .is_some_and(|d| d.contains("+ [user_preference] Reply concisely")));

        // Turn 1：新增多行记忆 -> 前缀保持空，增量包含两条新增
        let t1 = resolve_frozen_session_prefix(
            &sid,
            1,
            None,
            Some("pool-v2".to_string()),
            vec!["Long-term memory status: available. Retrieved 2 long-term memory entries for this session.".to_string()],
            &[e1.clone(), e2.clone()],
        );
        assert_eq!(t1.delegation_pool.as_deref(), Some("pool-v1"));
        assert!(t1.memory.is_empty());
        let d1 = t1.memory_delta_notice.expect("delta on add");
        assert!(d1.contains("+ [user_preference] Reply concisely"));
        assert!(d1.contains("+ [active_task_focus] Line 1\nLine 2"));

        // 发生压缩（compaction tag 变更）-> 刷新基线到 [e1, e2] + pool-v2
        let t2 = resolve_frozen_session_prefix(
            &sid,
            2,
            Some("turn-compacted-1"),
            Some("pool-v2".to_string()),
            vec!["Long-term memory status: available. Retrieved 2 long-term memory entries for this session.".to_string()],
            &[e1.clone(), e2.clone()],
        );
        assert_eq!(t2.delegation_pool.as_deref(), Some("pool-v2"));
        assert_eq!(t2.memory.len(), 1);
        assert!(t2.memory_delta_notice.is_none());

        // Turn 3：删除 e1、更新 e2 -> delta 同时表达移除与新增
        let e2_updated = mem("active_task_focus", "Updated focus");
        let t3 = resolve_frozen_session_prefix(
            &sid,
            3,
            Some("turn-compacted-1"),
            Some("pool-v3".to_string()),
            vec!["Long-term memory status: available. Retrieved 1 long-term memory entry for this session.".to_string()],
            std::slice::from_ref(&e2_updated),
        );
        assert_eq!(t3.delegation_pool.as_deref(), Some("pool-v2"));
        let d3 = t3.memory_delta_notice.expect("delta on update/remove");
        assert!(d3.contains("- [user_preference] Reply concisely"));
        assert!(d3.contains("- [active_task_focus] Line 1\nLine 2"));
        assert!(d3.contains("+ [active_task_focus] Updated focus"));

        // 会话回退（turn_count 3 -> 1）-> 自动刷新基线，不保留旧的冻结态
        let rewind = resolve_frozen_session_prefix(
            &sid,
            1,
            Some("turn-compacted-1"),
            Some("pool-v3".to_string()),
            vec!["Long-term memory status: available. Retrieved 1 long-term memory entry for this session.".to_string()],
            &[e2_updated],
        );
        assert_eq!(rewind.delegation_pool.as_deref(), Some("pool-v3"));
        assert!(rewind.memory_delta_notice.is_none());
    }

    #[test]
    fn blank_conversation_id_never_pollutes_shared_registry() {
        let a = resolve_frozen_session_prefix("", 1, None, Some("p1".to_string()), vec!["m1".to_string()], &[]);
        let b = resolve_frozen_session_prefix("  ", 2, None, Some("p2".to_string()), vec!["m2".to_string()], &[]);
        assert_eq!(a.delegation_pool.as_deref(), Some("p1"));
        assert_eq!(b.delegation_pool.as_deref(), Some("p2"));
        assert!(b.memory_delta_notice.is_none());
    }

    #[test]
    fn combine_delta_notices_joins_non_empty_sections() {
        assert_eq!(combine_delta_notices(None, None), None);
        assert_eq!(combine_delta_notices(Some("semi"), None).as_deref(), Some("semi"));
        assert_eq!(combine_delta_notices(Some("semi"), Some("mem")).as_deref(), Some("semi\n\nmem"));
    }
}
