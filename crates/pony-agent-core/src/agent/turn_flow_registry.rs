//! turn 事件的持久化 / 冲刷注册表（PA-091 / PA-094）。
//!
//! 经 `B1795831358054` 自 L0 `pony-protocol` 迁入 L5 `pony-agent-core`；
//! 进一步收口为实例级 [`TurnFlowRegistry`]（支持 `with_turn_flow_registry` 线程作用域隔离），
//! 同时保留 `default_turn_flow_registry()` 供本地单体与遗留自由函数零破坏平滑回退。

use pony_protocol::turn_event::TurnEvent;
use pony_protocol::turn_stream_types::{EventFlushFn, EventPersistFn};
use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, LazyLock, Mutex};

/// 事件持久化冲刷语义（避免新公共 API 暴露布尔参数）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventPersistMode {
    Buffered,
    Terminal,
}

/// 实例级 turn 事件持久化与冲刷通道注册表。
#[derive(Default)]
pub struct TurnFlowRegistry {
    event_persist: Mutex<Option<Arc<EventPersistFn>>>,
    event_persist_test_sinks: Mutex<Vec<Arc<EventPersistFn>>>,
    session_event_persist_bindings: Mutex<HashMap<String, Arc<EventPersistFn>>>,
    event_flush: Mutex<Option<Arc<EventFlushFn>>>,
    session_event_flush_bindings: Mutex<HashMap<String, Arc<EventFlushFn>>>,
    turn_event_sequences: Mutex<HashMap<String, u64>>,
}

impl fmt::Debug for TurnFlowRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let has_persist = self
            .event_persist
            .try_lock()
            .ok()
            .is_some_and(|g| g.is_some());
        let persist_bindings = self
            .session_event_persist_bindings
            .try_lock()
            .ok()
            .map(|g| g.len());
        let flush_bindings = self
            .session_event_flush_bindings
            .try_lock()
            .ok()
            .map(|g| g.len());
        f.debug_struct("TurnFlowRegistry")
            .field("has_persist", &has_persist)
            .field("persist_bindings", &persist_bindings)
            .field("flush_bindings", &flush_bindings)
            .finish_non_exhaustive()
    }
}

impl TurnFlowRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_event_persist(&self, f: Arc<EventPersistFn>) {
        let mut slot = self
            .event_persist
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(previous) = slot.as_ref() {
            if !Arc::ptr_eq(previous, &f) {
                eprintln!(
                    "[pony-agent][runtime] event persist channel overwritten by a new control plane (multi-control-plane setups must route per session)"
                );
            }
        }
        *slot = Some(f);
    }

    pub fn clear_event_persist(&self) {
        let mut slot = self
            .event_persist
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = None;
    }

    fn current_event_persist(&self) -> Option<Arc<EventPersistFn>> {
        self.event_persist
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn session_event_persist_binding(&self, session_id: &str) -> Option<Arc<EventPersistFn>> {
        self.session_event_persist_bindings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(session_id)
            .cloned()
    }

    fn resolve_event_persist(&self, session_id: &str) -> Option<Arc<EventPersistFn>> {
        if let Some(bound) = self.session_event_persist_binding(session_id) {
            return Some(bound);
        }
        self.current_event_persist()
    }

    #[must_use]
    pub fn has_event_persist_channel(&self, session_id: &str) -> bool {
        self.resolve_event_persist(session_id).is_some()
    }

    pub fn emit_global_event(&self, session_id: &str, turn_id: &str, event: TurnEvent) {
        if let Some(persist) = self.resolve_event_persist(session_id) {
            persist(session_id, turn_id, event, false);
        }
    }

    pub fn next_turn_event_sequence(&self, turn_id: &str) -> u64 {
        let mut state = self
            .turn_event_sequences
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let next = state.get(turn_id).copied().unwrap_or(0).saturating_add(1);
        state.insert(turn_id.to_string(), next);
        next
    }

    pub fn clear_turn_event_sequence(&self, turn_id: &str) {
        let mut state = self
            .turn_event_sequences
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.remove(turn_id);
    }

    pub fn dispatch_event_persist(
        &self,
        session_id: &str,
        turn_id: &str,
        event: TurnEvent,
        mode: EventPersistMode,
    ) {
        let is_terminal = matches!(mode, EventPersistMode::Terminal);
        let resolved_session_id = if session_id.is_empty() {
            pony_protocol::session_types::DEFAULT_SESSION_ID
        } else {
            session_id
        };
        let sinks: Vec<Arc<EventPersistFn>> = self
            .event_persist_test_sinks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(persist) = self.resolve_event_persist(resolved_session_id) {
            if sinks.is_empty() {
                persist(resolved_session_id, turn_id, event, is_terminal);
                return;
            }
            persist(resolved_session_id, turn_id, event.clone(), is_terminal);
        }
        for sink in sinks {
            sink(session_id, turn_id, event.clone(), is_terminal);
        }
    }

    pub fn register_event_flush(&self, f: Arc<EventFlushFn>) {
        let mut slot = self
            .event_flush
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = Some(f);
    }

    pub fn clear_event_flush(&self) {
        let mut slot = self
            .event_flush
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = None;
    }

    pub fn flush_session_buffered_events(&self, session_id: &str) -> Result<usize, String> {
        if let Some(bound) = self
            .session_event_flush_bindings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(session_id)
            .cloned()
        {
            return bound(session_id);
        }
        match self
            .event_flush
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(Arc::clone)
        {
            Some(flush) => flush(session_id),
            None => Ok(0),
        }
    }
}

static DEFAULT_TURN_FLOW_REGISTRY: LazyLock<Arc<TurnFlowRegistry>> =
    LazyLock::new(|| Arc::new(TurnFlowRegistry::new()));

/// 获取进程级默认 `TurnFlowRegistry` 句柄。
#[must_use]
pub fn default_turn_flow_registry() -> &'static Arc<TurnFlowRegistry> {
    &DEFAULT_TURN_FLOW_REGISTRY
}

std::thread_local! {
    static SCOPED_TURN_FLOW_REGISTRY: std::cell::RefCell<Option<Arc<TurnFlowRegistry>>> =
        const { std::cell::RefCell::new(None) };
}

struct TurnFlowRegistryScopeGuard {
    previous: Option<Arc<TurnFlowRegistry>>,
}

impl Drop for TurnFlowRegistryScopeGuard {
    fn drop(&mut self) {
        SCOPED_TURN_FLOW_REGISTRY.with(|cell| {
            *cell.borrow_mut() = self.previous.take();
        });
    }
}

/// 在当前线程作用域内将事件流通道绑定到指定 `Arc<TurnFlowRegistry>`（panic 安全自动恢复）。
pub fn with_turn_flow_registry<R>(registry: Arc<TurnFlowRegistry>, f: impl FnOnce() -> R) -> R {
    let previous = SCOPED_TURN_FLOW_REGISTRY.with(|cell| cell.borrow_mut().replace(registry));
    let _guard = TurnFlowRegistryScopeGuard { previous };
    f()
}

/// 返回当前活跃的 `Arc<TurnFlowRegistry>`（优先线程作用域绑定，否则回落默认槽位）。
#[must_use]
pub fn active_turn_flow_registry() -> Arc<TurnFlowRegistry> {
    SCOPED_TURN_FLOW_REGISTRY.with(|cell| {
        cell.borrow().as_ref().map_or_else(
            || Arc::clone(&DEFAULT_TURN_FLOW_REGISTRY),
            Arc::clone,
        )
    })
}

/// 注册生产事件持久化通道（幂等：重复注册覆盖）。
pub fn register_event_persist(f: Arc<EventPersistFn>) {
    active_turn_flow_registry().register_event_persist(f);
}

/// 清空事件持久化通道（测试用）。
pub fn clear_event_persist() {
    active_turn_flow_registry().clear_event_persist();
}

/// 非 turn 生命周期事实（checkpoint/checkout、fork/created）经通道落盘。
pub fn emit_global_event(session_id: &str, turn_id: &str, event: TurnEvent) {
    active_turn_flow_registry().emit_global_event(session_id, turn_id, event);
}

/// turn 作用域的过程事实（非终态）——与 turn 事件共用同一条 buffered 通道。
pub fn emit_turn_scoped_event(session_id: &str, turn_id: &str, event: TurnEvent) {
    dispatch_event_persist(session_id, turn_id, event, false);
}

/// 该会话当前是否有可用的事件持久化通道（会话绑定优先，回退全局单槽）。
pub fn has_event_persist_channel(session_id: &str) -> bool {
    active_turn_flow_registry().has_event_persist_channel(session_id)
}

/// 分发事件到生产通道与测试多播 sink。
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "Preserves existing EventPersistFn terminal-flush boolean contract"
)]
pub fn dispatch_event_persist(
    session_id: &str,
    turn_id: &str,
    event: TurnEvent,
    is_terminal: bool,
) {
    let mode = if is_terminal {
        EventPersistMode::Terminal
    } else {
        EventPersistMode::Buffered
    };
    active_turn_flow_registry().dispatch_event_persist(session_id, turn_id, event, mode);
}

/// 注册测试专用多播持久化 sink（不受生产单槽覆盖影响）。
pub fn register_event_persist_test_sink(f: Arc<EventPersistFn>) -> EventPersistTestSinkGuard {
    let registry = active_turn_flow_registry();
    let mut sinks = registry
        .event_persist_test_sinks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    sinks.push(Arc::clone(&f));
    drop(sinks);
    EventPersistTestSinkGuard { registry, sink: f }
}

pub struct EventPersistTestSinkGuard {
    registry: Arc<TurnFlowRegistry>,
    sink: Arc<EventPersistFn>,
}

impl std::fmt::Debug for EventPersistTestSinkGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EventPersistTestSinkGuard")
            .finish_non_exhaustive()
    }
}

impl Drop for EventPersistTestSinkGuard {
    fn drop(&mut self) {
        let mut sinks = self
            .registry
            .event_persist_test_sinks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        sinks.retain(|sink| !Arc::ptr_eq(sink, &self.sink));
    }
}

/// 绑定会话的事件持久化通道；返回守卫，Drop 解绑。
pub fn bind_event_persist_session(
    session_id: &str,
    f: Arc<EventPersistFn>,
) -> SessionEventPersistBindingGuard {
    let registry = active_turn_flow_registry();
    registry
        .session_event_persist_bindings
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(session_id.to_string(), Arc::clone(&f));
    SessionEventPersistBindingGuard {
        registry,
        session_id: session_id.to_string(),
        bound: f,
    }
}

pub struct SessionEventPersistBindingGuard {
    registry: Arc<TurnFlowRegistry>,
    session_id: String,
    bound: Arc<EventPersistFn>,
}

impl std::fmt::Debug for SessionEventPersistBindingGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionEventPersistBindingGuard")
            .field("session_id", &self.session_id)
            .finish_non_exhaustive()
    }
}

impl Drop for SessionEventPersistBindingGuard {
    fn drop(&mut self) {
        let mut bindings = self
            .registry
            .session_event_persist_bindings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if bindings
            .get(&self.session_id)
            .is_some_and(|current| Arc::ptr_eq(current, &self.bound))
        {
            bindings.remove(&self.session_id);
        }
    }
}

/// 绑定会话的 flush 请求通道；返回守卫，Drop 解绑。
pub fn bind_event_flush_session(
    session_id: &str,
    f: Arc<EventFlushFn>,
) -> SessionEventFlushBindingGuard {
    let registry = active_turn_flow_registry();
    registry
        .session_event_flush_bindings
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(session_id.to_string(), Arc::clone(&f));
    SessionEventFlushBindingGuard {
        registry,
        session_id: session_id.to_string(),
        bound: f,
    }
}

pub struct SessionEventFlushBindingGuard {
    registry: Arc<TurnFlowRegistry>,
    session_id: String,
    bound: Arc<EventFlushFn>,
}

impl std::fmt::Debug for SessionEventFlushBindingGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionEventFlushBindingGuard")
            .field("session_id", &self.session_id)
            .finish_non_exhaustive()
    }
}

impl Drop for SessionEventFlushBindingGuard {
    fn drop(&mut self) {
        let mut bindings = self
            .registry
            .session_event_flush_bindings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if bindings
            .get(&self.session_id)
            .is_some_and(|current| Arc::ptr_eq(current, &self.bound))
        {
            bindings.remove(&self.session_id);
        }
    }
}

/// 注册会话级 flush 请求通道（幂等：重复注册覆盖）。
pub fn register_event_flush(f: Arc<EventFlushFn>) {
    active_turn_flow_registry().register_event_flush(f);
}

/// 清空 flush 请求通道（测试用）。
pub fn clear_event_flush() {
    active_turn_flow_registry().clear_event_flush();
}

/// 请求提交某会话的全部缓冲事件；返回提交的事件数（0 = 无缓冲）。
pub fn flush_session_buffered_events(session_id: &str) -> Result<usize, String> {
    active_turn_flow_registry().flush_session_buffered_events(session_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn event_flush_registry_recovers_from_poisoned_mutex() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|value| value.as_nanos())
            .unwrap_or(0);
        let poison_session = format!("poison-test-{unique}");
        let healed_session = format!("healed-session-{unique}");

        let handle = std::thread::spawn(move || {
            let _poison_guard = bind_event_flush_session(
                &poison_session,
                Arc::new(|_| {
                    panic!("Intentional panic to poison mutex");
                }),
            );
            let _ = flush_session_buffered_events(&poison_session);
        });
        let _ = handle.join();

        let healed_flag = Arc::new(AtomicBool::new(false));
        let healed_flag_clone = Arc::clone(&healed_flag);
        let _healed_guard = bind_event_flush_session(
            &healed_session,
            Arc::new(move |_| {
                healed_flag_clone.store(true, Ordering::SeqCst);
                Ok(42)
            }),
        );

        let flush_res = flush_session_buffered_events(&healed_session);
        assert!(
            flush_res.is_ok(),
            "Flush succeeds after recovering from poisoned lock"
        );
        assert_eq!(flush_res.unwrap(), 42);
        assert!(healed_flag.load(Ordering::SeqCst));
    }
}
