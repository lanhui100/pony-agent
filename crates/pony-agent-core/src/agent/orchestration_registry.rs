//! 实例级团队编排状态注册表（`TeamRegistry`）。
//!
//! 取代原先散落/进程全局单例 `static TEAM_STATE`，支持多 `AgentRuntime` 实例隔离运行，
//! 同时保留 `default_team_registry()` 作为旧自由函数的平滑回退槽位。

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use crate::agent::config::ResolvedProviderSelection;
use crate::agent::orchestration::{
    DeliveryDedupEntry, QueuedMessage, SubagentRunRecord, SubagentSettlementNotice, TeamTaskItem,
    TeammateMember,
};

pub(crate) type DeliveryDedupMap = HashMap<String, DeliveryDedupEntry>;

/// 实例级团队/子智能体编排状态持有者。
///
/// 锁粒度保持字段级（与原 `TeamState` 一致），避免跨字段取锁死锁；
/// 锁中毒统一通过 `PoisonError::into_inner` 恢复。
pub struct TeamRegistry {
    driving: Mutex<Option<HashSet<String>>>,
    interrupted: Mutex<Option<HashSet<String>>>,
    /// 每个在飞 teammate turn 的真取消令牌（`interrupt_agent` 触发时立刻取消，不再等到 turn 自然结束）。
    teammate_cancel_tokens:
        Mutex<Option<HashMap<String, Arc<pony_protocol::budget::CancellationToken>>>>,
    tasks: Mutex<Option<HashMap<String, TeamTaskItem>>>,
    teammates: Mutex<Option<HashMap<String, TeammateMember>>>,
    inboxes: Mutex<Option<HashMap<String, VecDeque<QueuedMessage>>>>,
    teammate_providers: Mutex<Option<HashMap<String, ResolvedProviderSelection>>>,
    teammate_sessions: Mutex<Option<HashMap<String, String>>>,
    teammate_host_sessions: Mutex<Option<HashMap<String, String>>>,
    team_task_host_sessions: Mutex<Option<HashMap<String, String>>>,
    teammate_traceparents: Mutex<Option<HashMap<String, String>>>,
    subagent_runs: Mutex<Option<VecDeque<SubagentRunRecord>>>,
    subagent_settlements: Mutex<Option<HashMap<String, VecDeque<SubagentSettlementNotice>>>>,
    delivery_dedups: Mutex<Option<DeliveryDedupMap>>,
    teammate_write_scopes: Mutex<Option<HashMap<String, Vec<String>>>>,
    teammate_allowed_tools: Mutex<Option<HashMap<String, Vec<String>>>>,
    teammate_use_worktree: Mutex<Option<HashMap<String, bool>>>,
    teammate_last_active_ms: Mutex<Option<HashMap<String, u64>>>,
    teammate_parent_policies:
        Mutex<Option<HashMap<String, pony_protocol::execution_policy::ExecutionPolicy>>>,
    teammate_external_agents: Mutex<Option<HashMap<String, String>>>,
    teammate_external_sessions: Mutex<Option<HashMap<String, String>>>,
    teammate_external_last_replies: Mutex<Option<HashMap<String, String>>>,
    settlement_signal_listeners:
        Mutex<Vec<(u64, crate::agent::orchestration::SettlementSignalListener)>>,
    activity_version: Mutex<u64>,
    activity_changed: Condvar,
    subagent_event_observer:
        Mutex<Option<crate::agent::subagent_runtime::SubagentEventObserver>>,
}

impl fmt::Debug for TeamRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let teammates = self
            .teammates
            .try_lock()
            .ok()
            .and_then(|g| g.as_ref().map(HashMap::len));
        let tasks = self
            .tasks
            .try_lock()
            .ok()
            .and_then(|g| g.as_ref().map(HashMap::len));
        let subagent_runs = self
            .subagent_runs
            .try_lock()
            .ok()
            .and_then(|g| g.as_ref().map(VecDeque::len));
        f.debug_struct("TeamRegistry")
            .field("teammates", &teammates)
            .field("tasks", &tasks)
            .field("subagent_runs", &subagent_runs)
            .finish_non_exhaustive()
    }
}

impl Default for TeamRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl TeamRegistry {
    /// 创建一个全新的、与其他运行时实例完全隔离的 `TeamRegistry`。
    #[must_use]
    pub const fn new() -> Self {
        Self {
            driving: Mutex::new(None),
            interrupted: Mutex::new(None),
            teammate_cancel_tokens: Mutex::new(None),
            tasks: Mutex::new(None),
            teammates: Mutex::new(None),
            inboxes: Mutex::new(None),
            teammate_providers: Mutex::new(None),
            teammate_sessions: Mutex::new(None),
            teammate_host_sessions: Mutex::new(None),
            team_task_host_sessions: Mutex::new(None),
            teammate_traceparents: Mutex::new(None),
            subagent_runs: Mutex::new(None),
            subagent_settlements: Mutex::new(None),
            delivery_dedups: Mutex::new(None),
            teammate_write_scopes: Mutex::new(None),
            teammate_allowed_tools: Mutex::new(None),
            teammate_use_worktree: Mutex::new(None),
            teammate_last_active_ms: Mutex::new(None),
            teammate_parent_policies: Mutex::new(None),
            teammate_external_agents: Mutex::new(None),
            teammate_external_sessions: Mutex::new(None),
            teammate_external_last_replies: Mutex::new(None),
            settlement_signal_listeners: Mutex::new(Vec::new()),
            activity_version: Mutex::new(0),
            activity_changed: Condvar::new(),
            subagent_event_observer: Mutex::new(None),
        }
    }

    /// 返回当前实例中已登记的队友数量。
    #[must_use]
    pub fn teammate_count(&self) -> usize {
        self.teammates().as_ref().map_or(0, HashMap::len)
    }

    /// 返回当前实例中已登记的团队任务数量。
    #[must_use]
    pub fn task_count(&self) -> usize {
        self.tasks().as_ref().map_or(0, HashMap::len)
    }

    /// 返回当前实例中的子智能体运行记录数。
    #[must_use]
    pub fn subagent_run_count(&self) -> usize {
        self.subagent_runs().as_ref().map_or(0, VecDeque::len)
    }

    /// 在本实例上登记一名队友（不污染其他 `TeamRegistry` 实例或全局默认注册表）。
    pub fn register_teammate_entry(&self, target: impl Into<String>, member: TeammateMember) {
        let mut lock = self.teammates();
        lock.get_or_insert_with(HashMap::new)
            .insert(target.into(), member);
    }

    /// 在本实例上查询指定 target 的队友快照。
    #[must_use]
    pub fn get_teammate_entry(&self, target: &str) -> Option<TeammateMember> {
        self.teammates()
            .as_ref()
            .and_then(|map| map.get(target).cloned())
    }

    pub(crate) fn driving(&self) -> MutexGuard<'_, Option<HashSet<String>>> {
        recover(&self.driving)
    }

    pub(crate) fn interrupted(&self) -> MutexGuard<'_, Option<HashSet<String>>> {
        recover(&self.interrupted)
    }

    pub(crate) fn teammate_cancel_tokens(
        &self,
    ) -> MutexGuard<'_, Option<HashMap<String, Arc<pony_protocol::budget::CancellationToken>>>> {
        recover(&self.teammate_cancel_tokens)
    }

    pub(crate) fn tasks(&self) -> MutexGuard<'_, Option<HashMap<String, TeamTaskItem>>> {
        recover(&self.tasks)
    }

    pub(crate) fn teammates(&self) -> MutexGuard<'_, Option<HashMap<String, TeammateMember>>> {
        recover(&self.teammates)
    }

    pub(crate) fn inboxes(
        &self,
    ) -> MutexGuard<'_, Option<HashMap<String, VecDeque<QueuedMessage>>>> {
        recover(&self.inboxes)
    }

    pub(crate) fn teammate_providers(
        &self,
    ) -> MutexGuard<'_, Option<HashMap<String, ResolvedProviderSelection>>> {
        recover(&self.teammate_providers)
    }

    pub(crate) fn teammate_sessions(&self) -> MutexGuard<'_, Option<HashMap<String, String>>> {
        recover(&self.teammate_sessions)
    }

    pub(crate) fn teammate_host_sessions(&self) -> MutexGuard<'_, Option<HashMap<String, String>>> {
        recover(&self.teammate_host_sessions)
    }

    pub(crate) fn team_task_host_sessions(&self) -> MutexGuard<'_, Option<HashMap<String, String>>> {
        recover(&self.team_task_host_sessions)
    }

    pub(crate) fn teammate_traceparents(&self) -> MutexGuard<'_, Option<HashMap<String, String>>> {
        recover(&self.teammate_traceparents)
    }

    pub(crate) fn subagent_runs(&self) -> MutexGuard<'_, Option<VecDeque<SubagentRunRecord>>> {
        recover(&self.subagent_runs)
    }

    pub(crate) fn subagent_settlements(
        &self,
    ) -> MutexGuard<'_, Option<HashMap<String, VecDeque<SubagentSettlementNotice>>>> {
        recover(&self.subagent_settlements)
    }

    pub(crate) fn delivery_dedups(&self) -> MutexGuard<'_, Option<DeliveryDedupMap>> {
        recover(&self.delivery_dedups)
    }

    pub(crate) fn teammate_write_scopes(
        &self,
    ) -> MutexGuard<'_, Option<HashMap<String, Vec<String>>>> {
        recover(&self.teammate_write_scopes)
    }

    pub(crate) fn teammate_allowed_tools(
        &self,
    ) -> MutexGuard<'_, Option<HashMap<String, Vec<String>>>> {
        recover(&self.teammate_allowed_tools)
    }

    pub(crate) fn teammate_parent_policies(
        &self,
    ) -> MutexGuard<'_, Option<HashMap<String, pony_protocol::execution_policy::ExecutionPolicy>>>
    {
        recover(&self.teammate_parent_policies)
    }

    pub(crate) fn teammate_use_worktree(&self) -> MutexGuard<'_, Option<HashMap<String, bool>>> {
        recover(&self.teammate_use_worktree)
    }

    pub(crate) fn teammate_last_active_ms(&self) -> MutexGuard<'_, Option<HashMap<String, u64>>> {
        recover(&self.teammate_last_active_ms)
    }

    pub(crate) fn teammate_external_agents(
        &self,
    ) -> MutexGuard<'_, Option<HashMap<String, String>>> {
        recover(&self.teammate_external_agents)
    }

    pub(crate) fn teammate_external_sessions(
        &self,
    ) -> MutexGuard<'_, Option<HashMap<String, String>>> {
        recover(&self.teammate_external_sessions)
    }

    pub(crate) fn teammate_external_last_replies(
        &self,
    ) -> MutexGuard<'_, Option<HashMap<String, String>>> {
        recover(&self.teammate_external_last_replies)
    }

    pub(crate) fn settlement_signal_listeners(
        &self,
    ) -> MutexGuard<'_, Vec<(u64, crate::agent::orchestration::SettlementSignalListener)>> {
        recover(&self.settlement_signal_listeners)
    }

    pub(crate) fn bump_activity(&self) {
        let mut version = recover(&self.activity_version);
        *version = version.wrapping_add(1);
        self.activity_changed.notify_all();
    }

    pub(crate) fn activity_version(&self) -> u64 {
        *recover(&self.activity_version)
    }

    pub(crate) fn wait_for_activity(&self, baseline: u64, timeout: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        let mut version = recover(&self.activity_version);
        loop {
            if *version != baseline {
                return true;
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                return false;
            }
            let (next, _) = self
                .activity_changed
                .wait_timeout(version, deadline.saturating_duration_since(now))
                .unwrap_or_else(PoisonError::into_inner);
            version = next;
        }
    }

    pub(crate) fn subagent_event_observer(
        &self,
    ) -> MutexGuard<'_, Option<crate::agent::subagent_runtime::SubagentEventObserver>> {
        recover(&self.subagent_event_observer)
    }

    #[cfg(test)]
    pub(crate) fn reset_fields(&mut self) {
        *self = Self::new();
    }
}

fn recover<T>(slot: &Mutex<T>) -> MutexGuard<'_, T> {
    slot.lock().unwrap_or_else(PoisonError::into_inner)
}

/// 进程级默认 `TeamRegistry` 槽位（供未显式注入 `Arc<TeamRegistry>` 的遗留自由函数平滑兼容）。
pub(crate) static DEFAULT_TEAM_REGISTRY: std::sync::LazyLock<Arc<TeamRegistry>> =
    std::sync::LazyLock::new(|| Arc::new(TeamRegistry::new()));

/// 获取进程级默认 `TeamRegistry` 的共享句柄。
#[must_use]
pub fn default_team_registry() -> &'static Arc<TeamRegistry> {
    &DEFAULT_TEAM_REGISTRY
}

std::thread_local! {
    static SCOPED_TEAM_REGISTRY: std::cell::RefCell<Option<Arc<TeamRegistry>>> =
        const { std::cell::RefCell::new(None) };
}

struct TeamRegistryScopeGuard {
    previous: Option<Arc<TeamRegistry>>,
}

impl Drop for TeamRegistryScopeGuard {
    fn drop(&mut self) {
        SCOPED_TEAM_REGISTRY.with(|cell| {
            *cell.borrow_mut() = self.previous.take();
        });
    }
}

/// 在当前线程作用域内将编排状态绑定到指定 `Arc<TeamRegistry>`（panic 安全自动恢复）。
pub fn with_team_registry<R>(registry: Arc<TeamRegistry>, f: impl FnOnce() -> R) -> R {
    let previous = SCOPED_TEAM_REGISTRY.with(|cell| cell.borrow_mut().replace(registry));
    let _guard = TeamRegistryScopeGuard { previous };
    f()
}

/// 返回当前活跃的 `Arc<TeamRegistry>`（优先取线程作用域绑定的实例注册表，否则回落全局默认注册表）。
#[must_use]
pub fn active_team_registry() -> Arc<TeamRegistry> {
    SCOPED_TEAM_REGISTRY.with(|cell| {
        cell.borrow().as_ref().map_or_else(
            || Arc::clone(&DEFAULT_TEAM_REGISTRY),
            Arc::clone,
        )
    })
}
