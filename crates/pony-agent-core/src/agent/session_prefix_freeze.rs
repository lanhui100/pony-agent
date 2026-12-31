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
    domain_profile_prompt: &'static str,
    delegation_pool: Option<String>,
    memory: Vec<String>,
    memory_entries: Vec<MemoryEntryKey>,
    last_compacted_trace_turn_id: Option<String>,
    workspace_root: Option<String>,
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
    pub(crate) domain_profile_prompt: &'static str,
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
#[cfg(test)]
pub(crate) fn resolve_frozen_session_prefix(
    conversation_id: &str,
    turn_count: usize,
    last_compacted_trace_turn_id: Option<&str>,
    live_domain_profile_prompt: &'static str,
    live_delegation_pool: Option<String>,
    live_memory: Vec<String>,
    live_memory_entries: &[LongTermMemoryEntry],
) -> FrozenSessionPrefixOutcome {
    resolve_frozen_session_prefix_in_workspace(
        conversation_id,
        None,
        turn_count,
        last_compacted_trace_turn_id,
        live_domain_profile_prompt,
        || live_delegation_pool,
        live_memory,
        live_memory_entries,
    )
}

fn normalize_workspace_root(workspace_root: Option<&str>) -> Option<String> {
    let raw = workspace_root.map(str::trim).filter(|s| !s.is_empty())?;
    let path = std::path::Path::new(raw);
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let rendered = resolved.to_string_lossy();
    let trimmed = rendered.trim_end_matches(['/', '\\']);
    Some(if trimmed.is_empty() {
        rendered.into_owned()
    } else {
        trimmed.to_string()
    })
}

#[expect(clippy::too_many_arguments, reason = "workspace-scoped extension of session prefix freeze")]
pub(crate) fn resolve_frozen_session_prefix_in_workspace(
    conversation_id: &str,
    workspace_root: Option<&str>,
    turn_count: usize,
    last_compacted_trace_turn_id: Option<&str>,
    live_domain_profile_prompt: &'static str,
    build_live_delegation_pool: impl FnOnce() -> Option<String>,
    live_memory: Vec<String>,
    live_memory_entries: &[LongTermMemoryEntry],
) -> FrozenSessionPrefixOutcome {
    let key = conversation_id.trim();
    if key.is_empty() {
        return FrozenSessionPrefixOutcome {
            domain_profile_prompt: live_domain_profile_prompt,
            delegation_pool: build_live_delegation_pool(),
            memory: live_memory,
            memory_delta_notice: None,
        };
    }
    let compaction_tag = last_compacted_trace_turn_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let normalized_workspace = normalize_workspace_root(workspace_root);
    let live_keys: Vec<MemoryEntryKey> = live_memory_entries.iter().map(MemoryEntryKey::from).collect();

    let reg = active_frozen_prefix_registry();
    // Pass 1：锁内快路径命中时直接复用，绝不触发磁盘 I/O（providers.json / subagent-presets.json）。
    {
        let mut guard = reg.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let tick = guard.next_tick();
        if let Some(existing) = guard.entries.get_mut(key) {
            if existing.workspace_root == normalized_workspace
                && existing.last_compacted_trace_turn_id == compaction_tag
                && turn_count >= existing.last_seen_turn_count
            {
                existing.last_seen_turn_count = turn_count;
                existing.last_access_tick = tick;
                let memory_delta_notice =
                    compute_structured_memory_delta(&existing.memory_entries, &live_keys);
                return FrozenSessionPrefixOutcome {
                    domain_profile_prompt: existing.domain_profile_prompt,
                    delegation_pool: existing.delegation_pool.clone(),
                    memory: existing.memory.clone(),
                    memory_delta_notice,
                };
            }
        }
    }

    // 锁外求值，避免在全局 Mutex 内执行文件 I/O 或引发锁顺序死锁。
    let live_delegation_pool = build_live_delegation_pool();

    // Pass 2：双检锁（first-writer-wins），防止并发首轮竞争导致前缀不一致。
    let mut guard = reg.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let tick = guard.next_tick();
    if let Some(existing) = guard.entries.get_mut(key) {
        if existing.workspace_root == normalized_workspace
            && existing.last_compacted_trace_turn_id == compaction_tag
            && turn_count >= existing.last_seen_turn_count
        {
            existing.last_seen_turn_count = turn_count;
            existing.last_access_tick = tick;
            let memory_delta_notice =
                compute_structured_memory_delta(&existing.memory_entries, &live_keys);
            return FrozenSessionPrefixOutcome {
                domain_profile_prompt: existing.domain_profile_prompt,
                delegation_pool: existing.delegation_pool.clone(),
                memory: existing.memory.clone(),
                memory_delta_notice,
            };
        }
    }

    // 首次建基线、切换工作区、发生压缩（compaction_tag 变更）或发生回退（turn_count < last_seen_turn_count）=> 刷新基线。
    guard.entries.insert(
        key.to_string(),
        FrozenPrefixEntry {
            domain_profile_prompt: live_domain_profile_prompt,
            delegation_pool: live_delegation_pool.clone(),
            memory: live_memory.clone(),
            memory_entries: live_keys,
            last_compacted_trace_turn_id: compaction_tag,
            workspace_root: normalized_workspace,
            last_seen_turn_count: turn_count,
            last_access_tick: tick,
        },
    );
    guard.evict_if_over_capacity();

    FrozenSessionPrefixOutcome {
        domain_profile_prompt: live_domain_profile_prompt,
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

pub(crate) const CODING_DOMAIN_PROFILE_PROMPT: &str = r"Active domain profile: coding.

- Trace root causes from error output and call sites before proposing fixes.
- Run the narrowest relevant typecheck, lint, or test target first, then broaden as needed; never weaken tests or silence warnings just to pass checks.
- Preserve public signatures, serialization formats, and error contracts unless asked to change them.";

pub(crate) const CODING_READONLY_DOMAIN_PROFILE_PROMPT: &str = r"Active domain profile: coding (read-only).

- Trace root causes from error output, diffs, and call sites with exact file/line evidence.
- Preserve and verify public signatures, serialization formats, and error contracts when reviewing changes.
- Report concrete findings, risks, and minimal recommended fixes without claiming edits or command runs you cannot execute.";

pub(crate) const WORK_DOMAIN_PROFILE_PROMPT: &str = r"Active domain profile: work.

- Focus on writing, analysis, planning, research, and operations.
- Gather evidence first; separate facts, inferences, and recommendations.
- Prefer structured, action-oriented outputs over technical over-detail.
- Cite or name sources when claims depend on external material.
- Keep plans phased, concrete, and easy to scan.";

fn is_readonly_or_no_run(
    capability_snapshot: Option<&crate::agent::capabilities::TurnCapabilitySnapshot>,
) -> bool {
    capability_snapshot.is_some_and(|snap| {
        if snap
            .execution_policy
            .as_deref()
            .is_some_and(|p| p.profile == pony_protocol::execution_policy::PermissionProfile::ReadOnly)
        {
            return true;
        }
        if snap.active_primitives.is_empty() && snap.model_tools.is_empty() {
            return false;
        }
        !snap.allows_tool_name(pony_protocol::tool_contract::TOOL_WORKSPACE_RUN_COMMAND)
    })
}

#[must_use]
pub(crate) fn infer_domain_profile_prompt(
    turn_context: &crate::agent::context::TurnContext,
    capability_snapshot: Option<&crate::agent::capabilities::TurnCapabilitySnapshot>,
) -> &'static str {
    if capability_snapshot.is_some_and(crate::agent::capabilities::TurnCapabilitySnapshot::has_immutable_system_prompt) {
        return "";
    }
    let coding_prompt = if is_readonly_or_no_run(capability_snapshot) {
        CODING_READONLY_DOMAIN_PROFILE_PROMPT
    } else {
        CODING_DOMAIN_PROFILE_PROMPT
    };
    if let Some(workspace_mode) = turn_context.workspace_mode.as_deref() {
        let normalized = workspace_mode.trim().to_ascii_lowercase();
        match normalized.as_str() {
            "" => {}
            "work" => return WORK_DOMAIN_PROFILE_PROMPT,
            "coding" => return coding_prompt,
            other => {
                tracing::warn!(
                    target: "session_prefix_freeze",
                    workspace_mode = %other,
                    "[pony-agent][context] unknown workspace_mode; falling back to coding profile"
                );
            }
        }
    }

    coding_prompt
}

/// 查询指定会话当前冻结的 `workspace_mode`（`"work"` / `"coding"`），供续跑、Ask 恢复与子智能体派生继承。
#[must_use]
pub(crate) fn frozen_workspace_mode_for_session(conversation_id: &str) -> Option<&'static str> {
    let key = conversation_id.trim();
    if key.is_empty() {
        return None;
    }
    let reg = active_frozen_prefix_registry();
    let guard = reg.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.entries.get(key).and_then(|entry| {
        if entry.domain_profile_prompt.trim().is_empty() {
            None
        } else if entry.domain_profile_prompt.starts_with("Active domain profile: work.") {
            Some("work")
        } else {
            Some("coding")
        }
    })
}

/// 为子智能体或 teammate 解析应继承的 `workspace_mode`：优先读取 `parent_session_id` 的冻结模式；
/// 若为 teammate 且未传入 `parent_session_id`，则通过宿主会话反查 Lead 的冻结模式。
#[must_use]
pub(crate) fn inherited_workspace_mode_for_child(
    parent_session_id: Option<&str>,
    teammate_session_id: Option<&str>,
) -> Option<String> {
    if let Some(mode) = parent_session_id.and_then(frozen_workspace_mode_for_session) {
        return Some(mode.to_string());
    }
    if let Some(host) = crate::agent::orchestration::host_session_for_caller(teammate_session_id) {
        if let Some(mode) = frozen_workspace_mode_for_session(&host) {
            return Some(mode.to_string());
        }
    }
    None
}

/// 解析会话工作区根，与 `context::resolve_session_instruction_root` 保持一致：
/// 优先使用非空绝对路径 `env_info.cwd`，否则回退到进程 `current_dir()` 或 `.`。
fn resolve_session_workspace_root(
    session: &crate::agent::context::SessionContext,
) -> std::path::PathBuf {
    let session_root = session
        .env_info
        .as_ref()
        .map(|env_info| env_info.cwd.trim())
        .filter(|cwd| !cwd.is_empty())
        .map(std::path::PathBuf::from)
        .filter(|root| root.is_absolute());
    if let Some(root) = session_root {
        return root;
    }
    std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
}

/// 一次性应用会话级冻结前缀并合并 delta_notice，避免撑大 `context.rs` 主装配函数。
pub(crate) fn freeze_prompt_memory_and_pool(
    session: &crate::agent::context::SessionContext,
    live_domain_profile_prompt: &'static str,
    build_live_delegation_pool: impl FnOnce() -> Option<String>,
    live_memory: Vec<String>,
    live_memory_entries: &[LongTermMemoryEntry],
    semistable_delta: Option<&str>,
) -> (&'static str, Option<String>, Vec<String>, Option<String>) {
    let workspace_root = resolve_session_workspace_root(session);
    let workspace_root_str = workspace_root.to_string_lossy();
    let out = resolve_frozen_session_prefix_in_workspace(
        &session.conversation_id,
        Some(workspace_root_str.as_ref()),
        session.turn_count,
        session.last_compacted_trace_turn_id.as_deref(),
        live_domain_profile_prompt,
        build_live_delegation_pool,
        live_memory,
        live_memory_entries,
    );
    let combined = combine_delta_notices(semistable_delta, out.memory_delta_notice.as_deref());
    (out.domain_profile_prompt, out.delegation_pool, out.memory, combined)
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
        let t0 = resolve_frozen_session_prefix(&sid, 0, None, "Active domain profile: work.", Some("pool-v1".to_string()), vec![], &[]);
        assert_eq!(t0.domain_profile_prompt, "Active domain profile: work.");
        assert_eq!(frozen_workspace_mode_for_session(&sid), Some("work"));
        assert_eq!(t0.delegation_pool.as_deref(), Some("pool-v1"));
        assert!(t0.memory.is_empty());
        assert!(t0.memory_delta_notice.is_none());

        // Turn 0 同轮重复调用（例如 Prefix-Fork 压缩/重试）：不覆盖基线
        let t0_repeat = resolve_frozen_session_prefix(
            &sid,
            0,
            None,
            "Active domain profile: coding.",
            Some("pool-mutated-same-turn".to_string()),
            vec!["Long-term memory status: available. Retrieved 1 long-term memory entry for this session.".to_string()],
            std::slice::from_ref(&e1),
        );
        assert_eq!(t0_repeat.domain_profile_prompt, "Active domain profile: work.");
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
            "Active domain profile: coding.",
            Some("pool-v2".to_string()),
            vec!["Long-term memory status: available. Retrieved 2 long-term memory entries for this session.".to_string()],
            &[e1.clone(), e2.clone()],
        );
        assert_eq!(t1.domain_profile_prompt, "Active domain profile: work.");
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
            "Active domain profile: coding.",
            Some("pool-v2".to_string()),
            vec!["Long-term memory status: available. Retrieved 2 long-term memory entries for this session.".to_string()],
            &[e1.clone(), e2.clone()],
        );
        assert_eq!(t2.domain_profile_prompt, "Active domain profile: coding.");
        assert_eq!(frozen_workspace_mode_for_session(&sid), Some("coding"));
        assert_eq!(t2.delegation_pool.as_deref(), Some("pool-v2"));
        assert_eq!(t2.memory.len(), 1);
        assert!(t2.memory_delta_notice.is_none());

        // Turn 3：删除 e1、更新 e2 -> delta 同时表达移除与新增
        let e2_updated = mem("active_task_focus", "Updated focus");
        let t3 = resolve_frozen_session_prefix(
            &sid,
            3,
            Some("turn-compacted-1"),
            "Active domain profile: work.",
            Some("pool-v3".to_string()),
            vec!["Long-term memory status: available. Retrieved 1 long-term memory entry for this session.".to_string()],
            std::slice::from_ref(&e2_updated),
        );
        assert_eq!(t3.domain_profile_prompt, "Active domain profile: coding.");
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
            "Active domain profile: work.",
            Some("pool-v3".to_string()),
            vec!["Long-term memory status: available. Retrieved 1 long-term memory entry for this session.".to_string()],
            &[e2_updated],
        );
        assert_eq!(rewind.domain_profile_prompt, "Active domain profile: work.");
        assert_eq!(rewind.delegation_pool.as_deref(), Some("pool-v3"));
        assert!(rewind.memory_delta_notice.is_none());
    }

    #[test]
    fn blank_conversation_id_never_pollutes_shared_registry() {
        let a = resolve_frozen_session_prefix("", 1, None, "Active domain profile: work.", Some("p1".to_string()), vec!["m1".to_string()], &[]);
        let b = resolve_frozen_session_prefix("  ", 2, None, "Active domain profile: coding.", Some("p2".to_string()), vec!["m2".to_string()], &[]);
        assert_eq!(frozen_workspace_mode_for_session(""), None);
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
    #[test]
    fn infer_domain_profile_prunes_run_instructions_for_readonly_and_no_run_sessions() {
        use crate::agent::capabilities::TurnCapabilitySnapshot;
        use crate::agent::context::TurnContext;
        use pony_protocol::execution_policy::{ExecutionPolicy, PermissionProfile};
        use std::collections::BTreeSet;
        use std::sync::Arc;

        let make_ctx = |mode: Option<&str>| TurnContext {
            user_message: "audit".to_string(),
            images: Vec::new(),
            references_image: false,
            workspace_mode: mode.map(str::to_string),
            harness_mode: pony_protocol::harness_mode::HarnessMode::Standard,
            meter_line: None,
            execution_boundary_summary: None,
            client_surface: None,
            turn_time_snapshot: None,
        };
        let coding_ctx = make_ctx(Some("coding"));
        let work_ctx = make_ctx(Some("work"));

        // 1. None snapshot defaults to full coding profile
        assert_eq!(
            infer_domain_profile_prompt(&coding_ctx, None),
            CODING_DOMAIN_PROFILE_PROMPT
        );

        // 2. Empty snapshot with no execution_policy defaults to full coding profile
        let empty_snap = TurnCapabilitySnapshot {
            model_tools: Vec::new(),
            active_primitives: BTreeSet::new(),
            tool_surface_is_dynamic: false,
            rendered_base_prompt: Arc::from(""),
            rendered_team_policy: None,
            rendered_preset_persona: None,
            immutable_system_prompt: None,
            execution_policy: None,
        };
        assert_eq!(
            infer_domain_profile_prompt(&coding_ctx, Some(&empty_snap)),
            CODING_DOMAIN_PROFILE_PROMPT
        );

        // 3. ReadOnly execution_policy selects readonly coding profile (but work mode still wins)
        let readonly_snap = TurnCapabilitySnapshot {
            execution_policy: Some(Arc::new(ExecutionPolicy::non_interactive(
                PermissionProfile::ReadOnly,
            ))),
            ..empty_snap.clone()
        };
        assert_eq!(
            infer_domain_profile_prompt(&coding_ctx, Some(&readonly_snap)),
            CODING_READONLY_DOMAIN_PROFILE_PROMPT
        );
        assert_eq!(
            infer_domain_profile_prompt(&work_ctx, Some(&readonly_snap)),
            WORK_DOMAIN_PROFILE_PROMPT
        );

        // 4. Non-empty tool surface without Run selects readonly coding profile
        let mut no_run_primitives = BTreeSet::new();
        no_run_primitives.insert(pony_protocol::tool_contract::TOOL_WORKSPACE_READ_FILE.to_string());
        let no_run_snap = TurnCapabilitySnapshot {
            active_primitives: no_run_primitives,
            ..empty_snap.clone()
        };
        assert_eq!(
            infer_domain_profile_prompt(&coding_ctx, Some(&no_run_snap)),
            CODING_READONLY_DOMAIN_PROFILE_PROMPT
        );

        // 5. Non-empty tool surface with Run keeps full coding profile
        let mut with_run_primitives = BTreeSet::new();
        with_run_primitives.insert(pony_protocol::tool_contract::TOOL_WORKSPACE_RUN_COMMAND.to_string());
        let with_run_snap = TurnCapabilitySnapshot {
            active_primitives: with_run_primitives,
            ..empty_snap
        };
        assert_eq!(
            infer_domain_profile_prompt(&coding_ctx, Some(&with_run_snap)),
            CODING_DOMAIN_PROFILE_PROMPT
        );

        // 6. model_tools-only snapshot with visible name "Run" keeps full coding profile
        let model_tools_run_snap = TurnCapabilitySnapshot {
            model_tools: vec![pony_protocol::tool_contract::ToolDefinition {
                name: "Run",
                description: "run shell command",
                input_schema: serde_json::json!({"type": "object"}),
            }],
            ..with_run_snap.clone()
        };
        let model_tools_only_run_snap = TurnCapabilitySnapshot {
            active_primitives: BTreeSet::new(),
            ..model_tools_run_snap
        };
        assert_eq!(
            infer_domain_profile_prompt(&coding_ctx, Some(&model_tools_only_run_snap)),
            CODING_DOMAIN_PROFILE_PROMPT
        );

        // 7. workspace_mode normalization (trim + ascii lowercase) and unknown fallback
        assert_eq!(
            infer_domain_profile_prompt(&make_ctx(Some("  WoRk ")), Some(&readonly_snap)),
            WORK_DOMAIN_PROFILE_PROMPT
        );
        assert_eq!(
            infer_domain_profile_prompt(&make_ctx(Some(" CODING ")), None),
            CODING_DOMAIN_PROFILE_PROMPT
        );
        let unknown_ctx = make_ctx(Some("unknown_mode"));
        assert_eq!(
            infer_domain_profile_prompt(&unknown_ctx, Some(&readonly_snap)),
            CODING_READONLY_DOMAIN_PROFILE_PROMPT
        );

        // 8. Host-pinned immutable_system_prompt skips default domain profile regardless of workspace_mode
        let immutable_snap = TurnCapabilitySnapshot {
            immutable_system_prompt: Some(Arc::from("pinned")),
            ..readonly_snap
        };
        assert_eq!(
            infer_domain_profile_prompt(&coding_ctx, Some(&immutable_snap)),
            ""
        );
        assert_eq!(
            infer_domain_profile_prompt(&work_ctx, Some(&immutable_snap)),
            ""
        );
        let _ = resolve_frozen_session_prefix(
            "immutable-prompt-session-mode-check",
            1,
            None,
            "",
            None,
            Vec::new(),
            &[],
        );
        assert_eq!(
            frozen_workspace_mode_for_session("immutable-prompt-session-mode-check"),
            None
        );
    }

    #[test]
    fn workspace_rebind_refreshes_frozen_session_prefix_and_skips_closure_on_hit() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let sid = format!("l3-m8-ws-{}", uuid::Uuid::new_v4());
        let eval_count = AtomicUsize::new(0);
        let first = resolve_frozen_session_prefix_in_workspace(
            &sid,
            Some("/ws/a"),
            0,
            None,
            "profile-a",
            || {
                eval_count.fetch_add(1, Ordering::SeqCst);
                Some("pool-a".to_string())
            },
            vec![],
            &[],
        );
        assert_eq!(first.delegation_pool.as_deref(), Some("pool-a"));
        assert_eq!(eval_count.load(Ordering::SeqCst), 1);

        let same_ws = resolve_frozen_session_prefix_in_workspace(
            &sid,
            Some("/ws/a"),
            1,
            None,
            "profile-b",
            || {
                eval_count.fetch_add(1, Ordering::SeqCst);
                Some("pool-b".to_string())
            },
            vec![],
            &[],
        );
        assert_eq!(same_ws.delegation_pool.as_deref(), Some("pool-a"));
        assert_eq!(
            eval_count.load(Ordering::SeqCst),
            1,
            "cache hit must skip lazy delegation_pool closure"
        );

        let rebound = resolve_frozen_session_prefix_in_workspace(
            &sid,
            Some("/ws/b"),
            2,
            None,
            "profile-b",
            || {
                eval_count.fetch_add(1, Ordering::SeqCst);
                Some("pool-b".to_string())
            },
            vec![],
            &[],
        );
        assert_eq!(rebound.delegation_pool.as_deref(), Some("pool-b"));
        assert_eq!(eval_count.load(Ordering::SeqCst), 2);
    }

}
