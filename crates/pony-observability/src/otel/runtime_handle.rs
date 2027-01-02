use opentelemetry::trace::{Span, TraceContextExt, Tracer};
use opentelemetry::KeyValue;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use super::constants::{
    ATTR_AGENT_TURN_FAILED_REASON, ATTR_AGENT_TURN_ID, ATTR_AGENT_TURN_OUTCOME,
    ATTR_AGENT_TURN_PHASE, ATTR_LANGFUSE_SESSION_ID, SPAN_HEADLESS_TIMEOUT, TURN_OUTCOME_TIMEOUT,
};
use super::{current_state, spans_allowed, TURN_TRACE_ID_CAPACITY};

/// 有界 FIFO turn 键值表：达上限时仅逐出最旧条目，避免 `clear()` 误清在途并发 turn 锚点。
#[derive(Debug)]
struct BoundedTurnMap<V> {
    map: HashMap<String, V>,
    order: VecDeque<String>,
}

impl<V> Default for BoundedTurnMap<V> {
    fn default() -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
        }
    }
}

impl<V: Clone> BoundedTurnMap<V> {
    fn insert(&mut self, key: &str, value: V, capacity: usize) {
        let trimmed = key.trim();
        if trimmed.is_empty() || capacity == 0 {
            return;
        }
        if let Some(existing) = self.map.get_mut(trimmed) {
            *existing = value;
            return;
        }
        while self.map.len() >= capacity {
            if let Some(oldest) = self.order.pop_front() {
                self.map.remove(&oldest);
            } else {
                self.map.clear();
                break;
            }
        }
        let owned = trimmed.to_string();
        self.order.push_back(owned.clone());
        self.map.insert(owned, value);
    }

    fn get(&self, key: &str) -> Option<V> {
        self.map.get(key.trim()).cloned()
    }
}

/// 显式 OTel 运行时状态句柄（B1795916673642）：收口上报开关与已导出 trace_id / SpanContext 映射，
/// 支持显式实例隔离与并发单测；进程级函数保留为薄默认入口。
#[derive(Debug, Clone, Default)]
pub struct OtelRuntimeHandle {
    reporting_enabled: Arc<AtomicBool>,
    exported_trace_ids: Arc<Mutex<BoundedTurnMap<String>>>,
    exported_span_contexts: Arc<Mutex<BoundedTurnMap<opentelemetry::trace::SpanContext>>>,
}

impl OtelRuntimeHandle {
    /// 创建独立隔离的 OTel 运行时状态实例。
    pub fn new() -> Self {
        Self::default()
    }

    /// 进程级默认薄入口。
    pub fn global() -> &'static Self {
        static GLOBAL: std::sync::OnceLock<OtelRuntimeHandle> = std::sync::OnceLock::new();
        GLOBAL.get_or_init(Self::new)
    }

    /// 设置上报开关状态。
    #[expect(clippy::fn_params_excessive_bools, reason = "preserves existing public set_reporting_enabled(bool) API")]
    pub fn set_reporting_enabled(&self, enabled: bool) {
        self.reporting_enabled.store(enabled, Ordering::SeqCst);
    }

    /// 查询上报开关状态。
    pub fn is_reporting_enabled(&self) -> bool {
        self.reporting_enabled.load(Ordering::SeqCst)
    }

    /// 记录 turn 对应的已导出 trace_id（有界 FIFO 逐出，poison 时 fail-open 恢复）。
    pub fn register_turn_exported_trace_id(&self, turn_id: &str, trace_id: String) {
        let mut map = self
            .exported_trace_ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.insert(turn_id, trace_id, TURN_TRACE_ID_CAPACITY);
    }

    /// 查询指定 turn 的已导出 trace_id（poison 时 fail-open 恢复）。
    pub fn exported_trace_id_for_turn(&self, turn_id: &str) -> Option<String> {
        let map = self
            .exported_trace_ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.get(turn_id)
    }

    /// 记录 turn 对应的已导出根 `SpanContext`（r3-dim3 F2：供 `record_host_timeout` 锚定父 span；
    /// 拒绝空 turn_id 与无效 SpanContext，有界 FIFO 逐出避免误清在途并发 turn）。
    pub fn register_turn_exported_span_context(
        &self,
        turn_id: &str,
        span_context: opentelemetry::trace::SpanContext,
    ) {
        if turn_id.trim().is_empty() || !span_context.is_valid() {
            return;
        }
        let mut map = self
            .exported_span_contexts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.insert(turn_id, span_context, TURN_TRACE_ID_CAPACITY);
    }

    /// 查询指定 turn 的已导出根 `SpanContext`（未登记或无效时返回 `None`，绝不伪造）。
    pub fn exported_span_context_for_turn(
        &self,
        turn_id: &str,
    ) -> Option<opentelemetry::trace::SpanContext> {
        let map = self
            .exported_span_contexts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.get(turn_id)
    }
}

/// r3-dim3 F2：无头宿主超时时，按 `turn_id` 回查已导出的根 `SpanContext`，
/// 在同一 trace 下发出并立即结束 `headless.timeout` span；无锚点绝不新建孤儿 trace。
pub fn record_host_timeout(turn_id: &str, session_id: &str) -> bool {
    if !spans_allowed() {
        return false;
    }
    let Some(state) = current_state() else {
        return false;
    };
    record_host_timeout_with_tracer(&state.tracer, turn_id, session_id)
}

pub(crate) fn record_host_timeout_with_tracer(
    tracer: &opentelemetry_sdk::trace::Tracer,
    turn_id: &str,
    session_id: &str,
) -> bool {
    let Some(parent_sc) = OtelRuntimeHandle::global()
        .exported_span_context_for_turn(turn_id)
        .filter(opentelemetry::trace::SpanContext::is_valid)
    else {
        return false;
    };
    let parent = opentelemetry::Context::new().with_remote_span_context(parent_sc);
    let mut attributes = vec![
        KeyValue::new(ATTR_AGENT_TURN_ID, turn_id.to_string()),
        KeyValue::new(ATTR_AGENT_TURN_PHASE, "timeout"),
        KeyValue::new(ATTR_AGENT_TURN_OUTCOME, TURN_OUTCOME_TIMEOUT),
        KeyValue::new(ATTR_AGENT_TURN_FAILED_REASON, "timeout"),
    ];
    if !session_id.trim().is_empty() {
        attributes.push(KeyValue::new(
            ATTR_LANGFUSE_SESSION_ID,
            session_id.to_string(),
        ));
    }
    let mut span = tracer.build_with_context(
        opentelemetry::trace::SpanBuilder::from_name(SPAN_HEADLESS_TIMEOUT)
            .with_kind(opentelemetry::trace::SpanKind::Internal)
            .with_attributes(attributes),
        &parent,
    );
    span.set_status(opentelemetry::trace::Status::error("timeout"));
    span.end();
    true
}

#[cfg(test)]
mod runtime_handle_isolation_tests {
    use super::{OtelRuntimeHandle, TURN_TRACE_ID_CAPACITY};

    #[test]
    fn isolated_otel_runtime_handles_do_not_interfere() {
        let a = OtelRuntimeHandle::new();
        let b = OtelRuntimeHandle::new();

        a.set_reporting_enabled(true);
        a.register_turn_exported_trace_id("turn-1", "trace-abc".to_string());

        assert!(a.is_reporting_enabled());
        assert!(!b.is_reporting_enabled());
        assert_eq!(
            a.exported_trace_id_for_turn("turn-1").as_deref(),
            Some("trace-abc")
        );
        assert!(b.exported_trace_id_for_turn("turn-1").is_none());
    }

    #[test]
    fn global_handle_stays_in_sync_with_legacy_free_functions() {
        let global = OtelRuntimeHandle::global();
        global.register_turn_exported_trace_id("turn-sync-check", "trace-sync-123".to_string());
        assert_eq!(
            crate::otel::exported_trace_id_for_turn("turn-sync-check").as_deref(),
            Some("trace-sync-123")
        );
    }

    #[test]
    fn fifo_eviction_preserves_recent_turns_across_capacity() {
        let handle = OtelRuntimeHandle::new();
        for idx in 0..=TURN_TRACE_ID_CAPACITY {
            handle.register_turn_exported_trace_id(&format!("turn-{idx}"), format!("trace-{idx}"));
        }
        assert!(handle.exported_trace_id_for_turn("turn-0").is_none());
        let recent = format!("turn-{TURN_TRACE_ID_CAPACITY}");
        assert_eq!(
            handle.exported_trace_id_for_turn(&recent).as_deref(),
            Some(format!("trace-{TURN_TRACE_ID_CAPACITY}").as_str())
        );
    }
}
