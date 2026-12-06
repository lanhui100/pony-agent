//! turn 事件的持久化 / 冲刷注册表（PA-091 / PA-094）。
//!
//! 经 `B1795831358054` 自 L0 `pony-protocol` 迁入 L5 `pony-agent-core`：
//! L0 `pony-protocol` 不再持有任何 `OnceLock` 服务定位器；下层 `pony-storage`、`pony-provider`、
//! `pony-tools`、`pony-acp` 全部改为显式 DI 注入，本模块仅服务 L5 `pony-agent-core` 自身及测试观测面。

use pony_protocol::turn_event::TurnEvent;
use pony_protocol::turn_stream_types::{EventFlushFn, EventPersistFn};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

static EVENT_PERSIST_REGISTRY: OnceLock<Mutex<Option<Arc<EventPersistFn>>>> = OnceLock::new();

fn event_persist_registry() -> &'static Mutex<Option<Arc<EventPersistFn>>> {
    EVENT_PERSIST_REGISTRY.get_or_init(|| Mutex::new(None))
}

/// 注册生产事件持久化通道（幂等：重复注册覆盖）。
pub fn register_event_persist(f: Arc<EventPersistFn>) {
    let mut slot = event_persist_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(previous) = slot.as_ref() {
        if !Arc::ptr_eq(previous, &f) {
            eprintln!(
                "[pony-agent][runtime] event persist channel overwritten by a new control plane (multi-control-plane setups must route per session)"
            );
        }
    }
    *slot = Some(f);
}

/// 清空事件持久化通道（测试用）。
pub fn clear_event_persist() {
    let mut slot = event_persist_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *slot = None;
}

/// 非 turn 生命周期事实（checkpoint/checkout、fork/created）经通道落盘。
pub fn emit_global_event(session_id: &str, turn_id: &str, event: TurnEvent) {
    if let Some(persist) = resolve_event_persist(session_id) {
        persist(session_id, turn_id, event, false);
    }
}

/// turn 作用域的过程事实（非终态）——与 turn 事件共用同一条 buffered 通道。
pub fn emit_turn_scoped_event(session_id: &str, turn_id: &str, event: TurnEvent) {
    dispatch_event_persist(session_id, turn_id, event, false);
}

fn current_event_persist() -> Option<Arc<EventPersistFn>> {
    event_persist_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// 该会话当前是否有可用的事件持久化通道（会话绑定优先，回退全局单槽）。
pub fn has_event_persist_channel(session_id: &str) -> bool {
    resolve_event_persist(session_id).is_some()
}

/// 分发事件到生产通道与测试多播 sink。
#[expect(clippy::fn_params_excessive_bools, reason = "Preserves existing EventPersistFn terminal-flush boolean contract")]
pub fn dispatch_event_persist(
    session_id: &str,
    turn_id: &str,
    event: TurnEvent,
    is_terminal: bool,
) {
    let resolved_session_id = if session_id.is_empty() {
        pony_protocol::session_types::DEFAULT_SESSION_ID
    } else {
        session_id
    };
    let sinks: Vec<Arc<EventPersistFn>> = event_persist_test_sinks()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if let Some(persist) = resolve_event_persist(resolved_session_id) {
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

fn resolve_event_persist(session_id: &str) -> Option<Arc<EventPersistFn>> {
    if let Some(bound) = session_event_persist_binding(session_id) {
        return Some(bound);
    }
    current_event_persist()
}

static EVENT_PERSIST_TEST_SINKS: OnceLock<Mutex<Vec<Arc<EventPersistFn>>>> = OnceLock::new();

fn event_persist_test_sinks() -> &'static Mutex<Vec<Arc<EventPersistFn>>> {
    EVENT_PERSIST_TEST_SINKS.get_or_init(|| Mutex::new(Vec::new()))
}

/// 注册测试专用多播持久化 sink（不受生产单槽覆盖影响）。
pub fn register_event_persist_test_sink(f: Arc<EventPersistFn>) -> EventPersistTestSinkGuard {
    let mut sinks = event_persist_test_sinks()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    sinks.push(Arc::clone(&f));
    drop(sinks);
    EventPersistTestSinkGuard { sink: f }
}

pub struct EventPersistTestSinkGuard {
    sink: Arc<EventPersistFn>,
}

impl std::fmt::Debug for EventPersistTestSinkGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EventPersistTestSinkGuard").finish_non_exhaustive()
    }
}

impl Drop for EventPersistTestSinkGuard {
    fn drop(&mut self) {
        let mut sinks = event_persist_test_sinks()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        sinks.retain(|sink| !Arc::ptr_eq(sink, &self.sink));
    }
}

static SESSION_EVENT_PERSIST_BINDINGS: OnceLock<Mutex<HashMap<String, Arc<EventPersistFn>>>> =
    OnceLock::new();

fn session_event_persist_bindings() -> &'static Mutex<HashMap<String, Arc<EventPersistFn>>> {
    SESSION_EVENT_PERSIST_BINDINGS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn session_event_persist_binding(session_id: &str) -> Option<Arc<EventPersistFn>> {
    session_event_persist_bindings()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(session_id)
        .cloned()
}

/// 绑定会话的事件持久化通道；返回守卫，Drop 解绑。
pub fn bind_event_persist_session(
    session_id: &str,
    f: Arc<EventPersistFn>,
) -> SessionEventPersistBindingGuard {
    session_event_persist_bindings()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(session_id.to_string(), Arc::clone(&f));
    SessionEventPersistBindingGuard {
        session_id: session_id.to_string(),
        bound: f,
    }
}

pub struct SessionEventPersistBindingGuard {
    session_id: String,
    bound: Arc<EventPersistFn>,
}

impl std::fmt::Debug for SessionEventPersistBindingGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionEventPersistBindingGuard").field("session_id", &self.session_id).finish_non_exhaustive()
    }
}

impl Drop for SessionEventPersistBindingGuard {
    fn drop(&mut self) {
        let mut bindings = session_event_persist_bindings()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if bindings
            .get(&self.session_id)
            .is_some_and(|current| Arc::ptr_eq(current, &self.bound))
        {
            bindings.remove(&self.session_id);
        }
    }
}

static EVENT_FLUSH_REGISTRY: OnceLock<Mutex<Option<Arc<EventFlushFn>>>> = OnceLock::new();

static SESSION_EVENT_FLUSH_BINDINGS: OnceLock<Mutex<HashMap<String, Arc<EventFlushFn>>>> =
    OnceLock::new();

fn session_event_flush_bindings() -> &'static Mutex<HashMap<String, Arc<EventFlushFn>>> {
    SESSION_EVENT_FLUSH_BINDINGS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 绑定会话的 flush 请求通道；返回守卫，Drop 解绑。
pub fn bind_event_flush_session(
    session_id: &str,
    f: Arc<EventFlushFn>,
) -> SessionEventFlushBindingGuard {
    session_event_flush_bindings()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(session_id.to_string(), Arc::clone(&f));
    SessionEventFlushBindingGuard {
        session_id: session_id.to_string(),
        bound: f,
    }
}

pub struct SessionEventFlushBindingGuard {
    session_id: String,
    bound: Arc<EventFlushFn>,
}

impl std::fmt::Debug for SessionEventFlushBindingGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionEventFlushBindingGuard").field("session_id", &self.session_id).finish_non_exhaustive()
    }
}

impl Drop for SessionEventFlushBindingGuard {
    fn drop(&mut self) {
        let mut bindings = session_event_flush_bindings()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if bindings
            .get(&self.session_id)
            .is_some_and(|current| Arc::ptr_eq(current, &self.bound))
        {
            bindings.remove(&self.session_id);
        }
    }
}

fn event_flush_registry() -> &'static Mutex<Option<Arc<EventFlushFn>>> {
    EVENT_FLUSH_REGISTRY.get_or_init(|| Mutex::new(None))
}

/// 注册会话级 flush 请求通道（幂等：重复注册覆盖）。
pub fn register_event_flush(f: Arc<EventFlushFn>) {
    let mut slot = event_flush_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *slot = Some(f);
}

/// 清空 flush 请求通道（测试用）。
pub fn clear_event_flush() {
    let mut slot = event_flush_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *slot = None;
}

/// 请求提交某会话的全部缓冲事件；返回提交的事件数（0 = 无缓冲）。
pub fn flush_session_buffered_events(session_id: &str) -> Result<usize, String> {
    if let Some(bound) = session_event_flush_bindings()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(session_id)
        .cloned()
    {
        return bound(session_id);
    }
    match event_flush_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(Arc::clone)
    {
        Some(flush) => flush(session_id),
        None => Ok(0),
    }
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
        assert!(flush_res.is_ok(), "Flush succeeds after recovering from poisoned lock");
        assert_eq!(flush_res.unwrap(), 42);
        assert!(healed_flag.load(Ordering::SeqCst));
    }
}
