//! 实例级运行时隔离上下文（`RuntimeIsolationScope`）。
//!
//! 将 `pony-agent-core` 内核中所有可被多实例并发共享的状态（团队注册表与活动信号、
//! 事件流通道与事件序号、会话前缀冻结缓存、技能未命中去重表、自动标题去重表、
//! 单轮限额覆写）统一收口到 `Arc<RuntimeIsolationScope>`，通过线程作用域守卫实现
//! 单进程多实例零串扰并发，同时保留全部既有自由函数回落进程默认槽位，保证本地单体
//! （TUI / Desktop / CLI）零破坏。
//!
//! ## 异步边界说明
//! [`RuntimeIsolationScope::enter`] 与 [`RuntimeIsolationScope::enter_arc`] 基于线程局部存储
//! （`thread_local!`），仅对同步闭包体生效：切勿在闭包内返回未 poll 的 `Future` 并在闭包外
//! `.await`。跨线程或跨异步任务时请显式克隆 `Arc<RuntimeIsolationScope>`（或通过
//! [`active_isolation_scope`] 快照当前作用域）并在目标线程/同步段入口重新 `enter_arc`。

use std::cell::RefCell;
use std::sync::Arc;

use crate::agent::control_plane::{
    with_auto_title_attempt_registry, AutoTitleAttemptRegistry,
};
use crate::agent::orchestration_registry::{with_team_registry, TeamRegistry};
use crate::agent::runtime::{with_runtime_limits, RuntimeLimitsOverride};
use crate::agent::session_prefix_freeze::{
    with_frozen_prefix_registry, SessionPrefixFreezeRegistry,
};
use crate::agent::skill_invocation::{
    with_skill_invocation_miss_registry, SkillInvocationMissRegistry,
};
use crate::agent::turn_flow_registry::{with_turn_flow_registry, TurnFlowRegistry};

thread_local! {
    static SCOPED_RUNTIME_ISOLATION: RefCell<Option<Arc<RuntimeIsolationScope>>> =
        const { RefCell::new(None) };
}

struct IsolationScopeGuard {
    previous: Option<Arc<RuntimeIsolationScope>>,
}

impl Drop for IsolationScopeGuard {
    fn drop(&mut self) {
        let prev = self.previous.take();
        SCOPED_RUNTIME_ISOLATION.with(|slot| {
            *slot.borrow_mut() = prev;
        });
    }
}

/// 读取当前线程激活的 `RuntimeIsolationScope`（若未进入作用域则返回 `None`）。
///
/// 供子线程/后台子代理 `std::thread::spawn` 前快照并在子线程入口重新绑定。
#[must_use]
pub fn active_isolation_scope() -> Option<Arc<RuntimeIsolationScope>> {
    SCOPED_RUNTIME_ISOLATION.with(|slot| slot.borrow().as_ref().map(Arc::clone))
}

/// 单实例运行时隔离上下文：每个独立 `AgentRuntime` / `HostControlPlane` / `AgentNode`
/// 可持有各自专属的 `Arc<RuntimeIsolationScope>`，在单进程内并发执行而互不干扰。
#[derive(Debug, Clone)]
pub struct RuntimeIsolationScope {
    pub team_registry: Arc<TeamRegistry>,
    pub turn_flow_registry: Arc<TurnFlowRegistry>,
    pub frozen_prefix_registry: Arc<SessionPrefixFreezeRegistry>,
    pub skill_invocation_registry: Arc<SkillInvocationMissRegistry>,
    pub auto_title_registry: Arc<AutoTitleAttemptRegistry>,
    pub limits: Arc<RuntimeLimitsOverride>,
}

impl Default for RuntimeIsolationScope {
    fn default() -> Self {
        Self::new()
    }
}

impl RuntimeIsolationScope {
    /// 创建一个全新且与其他实例完全隔离的运行时上下文。
    #[must_use]
    pub fn new() -> Self {
        Self {
            team_registry: Arc::new(TeamRegistry::new()),
            turn_flow_registry: Arc::new(TurnFlowRegistry::new()),
            frozen_prefix_registry: Arc::new(SessionPrefixFreezeRegistry::new()),
            skill_invocation_registry: Arc::new(SkillInvocationMissRegistry::new()),
            auto_title_registry: Arc::new(AutoTitleAttemptRegistry::new()),
            limits: Arc::new(RuntimeLimitsOverride::default()),
        }
    }

    #[must_use]
    pub fn with_team_registry(mut self, registry: Arc<TeamRegistry>) -> Self {
        self.team_registry = registry;
        self
    }

    #[must_use]
    pub fn with_turn_flow_registry(mut self, registry: Arc<TurnFlowRegistry>) -> Self {
        self.turn_flow_registry = registry;
        self
    }

    #[must_use]
    pub fn with_frozen_prefix_registry(
        mut self,
        registry: Arc<SessionPrefixFreezeRegistry>,
    ) -> Self {
        self.frozen_prefix_registry = registry;
        self
    }

    #[must_use]
    pub fn with_skill_invocation_registry(
        mut self,
        registry: Arc<SkillInvocationMissRegistry>,
    ) -> Self {
        self.skill_invocation_registry = registry;
        self
    }

    #[must_use]
    pub fn with_auto_title_registry(mut self, registry: Arc<AutoTitleAttemptRegistry>) -> Self {
        self.auto_title_registry = registry;
        self
    }

    #[must_use]
    pub fn with_limits(mut self, limits: RuntimeLimitsOverride) -> Self {
        self.limits = Arc::new(limits);
        self
    }

    /// 在当前线程作用域内激活本隔离上下文（panic 安全，退出时自动恢复先前的绑定），
    /// 并同步记录 [`active_isolation_scope`] 供子线程继承。
    pub fn enter_arc<R>(self: &Arc<Self>, f: impl FnOnce() -> R) -> R {
        let previous = SCOPED_RUNTIME_ISOLATION.with(|slot| slot.borrow_mut().replace(Arc::clone(self)));
        let _guard = IsolationScopeGuard { previous };
        self.enter_registries(f)
    }

    /// 派生一个自动继承当前 `Arc<RuntimeIsolationScope>` 的子线程，避免在异步/多线程切换边界丢失作用域。
    pub fn spawn_scoped_thread<F, T>(self: &Arc<Self>, f: F) -> std::thread::JoinHandle<T>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        let scope = Arc::clone(self);
        std::thread::spawn(move || scope.enter_arc(f))
    }

    /// 在当前线程作用域内激活本隔离上下文（panic 安全，退出时自动恢复先前的绑定）。
    pub fn enter<R>(&self, f: impl FnOnce() -> R) -> R {
        let arc = Arc::new(self.clone());
        arc.enter_arc(f)
    }

    fn enter_registries<R>(&self, f: impl FnOnce() -> R) -> R {
        with_team_registry(Arc::clone(&self.team_registry), || {
            with_turn_flow_registry(Arc::clone(&self.turn_flow_registry), || {
                with_frozen_prefix_registry(Arc::clone(&self.frozen_prefix_registry), || {
                    with_skill_invocation_miss_registry(
                        Arc::clone(&self.skill_invocation_registry),
                        || {
                            with_auto_title_attempt_registry(
                                Arc::clone(&self.auto_title_registry),
                                || with_runtime_limits(Arc::clone(&self.limits), f),
                            )
                        },
                    )
                })
            })
        })
    }
}
