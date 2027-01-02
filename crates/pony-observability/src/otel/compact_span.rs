//! P0 专项 3 (3-M2, OBS-DEBT-COMPACT-SPAN-1)：`agent.session.compact` 容器 span。
//!
//! 语义契约：
//! - 位于活动 turn 内（自动压缩）时挂在当前已导出 turn 下，`pony.compact.parent = "turn"`；
//! - 位于 turn 之外（手动 `/compact`）时以 root span 启动，`pony.compact.parent = "none"`，
//!   并通过线程局部栈向嵌套的 `llm.chat(mode=compaction)` 提供父 `SpanContext`，消除孤儿 span。
//! - 门禁关闭时返回零分配 no-op 守卫；`Drop` 自动弹栈并结束 span（含 panic unwind 路径）。

use std::cell::RefCell;

use opentelemetry::trace::{Span, SpanBuilder, SpanContext, SpanKind, Status, Tracer};
use opentelemetry::{Context, KeyValue};

use super::constants::{
    ATTR_COMPACT_OUTCOME, ATTR_COMPACT_PARENT, ATTR_COMPACT_REASON, ATTR_LANGFUSE_SESSION_ID,
    SPAN_SESSION_COMPACT,
};
use super::span_attrs::turn_failed_reason_value;
use super::{active_exported_turn_context, current_state, spans_allowed};

thread_local! {
    static THREAD_COMPACT_PARENTS: RefCell<Vec<SpanContext>> = const { RefCell::new(Vec::new()) };
}

/// 返回当前线程正在执行的 `agent.session.compact` 父 `SpanContext`（若存在）。
pub(crate) fn current_compact_parent_context() -> Option<SpanContext> {
    THREAD_COMPACT_PARENTS.with(|stack| stack.borrow().last().cloned())
}

/// `agent.session.compact` 的 RAII 生命周期守卫。
pub struct SessionCompactSpanGuard {
    span: Option<opentelemetry_sdk::trace::Span>,
    pushed_parent: bool,
}

impl std::fmt::Debug for SessionCompactSpanGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionCompactSpanGuard")
            .field("active", &self.span.is_some())
            .field("pushed_parent", &self.pushed_parent)
            .finish()
    }
}

impl SessionCompactSpanGuard {
    const fn noop() -> Self {
        Self {
            span: None,
            pushed_parent: false,
        }
    }

    /// 记录压缩终态与原因。
    ///
    /// - `outcome`: `"compacted"` | `"skipped"` | `"failed"`
    /// - `reason`: 经 [`turn_failed_reason_value`] 统一脱敏与长度截断后写入 `pony.compact.reason`
    /// - 仅当 `outcome == "failed"` 时设置 `Status::error(...)`
    pub fn record_outcome(&mut self, outcome: &str, reason: Option<&str>) {
        let Some(span) = self.span.as_mut() else {
            return;
        };
        let normalized_outcome = outcome.trim();
        if !normalized_outcome.is_empty() {
            span.set_attribute(KeyValue::new(
                ATTR_COMPACT_OUTCOME,
                normalized_outcome.to_string(),
            ));
        }
        let sanitized_reason = turn_failed_reason_value(reason);
        if let Some(ref clean_reason) = sanitized_reason {
            span.set_attribute(KeyValue::new(ATTR_COMPACT_REASON, clean_reason.clone()));
        }
        if normalized_outcome == "failed" {
            let err_desc = sanitized_reason.unwrap_or_else(|| "compaction_failed".to_string());
            span.set_status(Status::error(err_desc));
        }
    }
}

impl Drop for SessionCompactSpanGuard {
    fn drop(&mut self) {
        if self.pushed_parent {
            THREAD_COMPACT_PARENTS.with(|stack| {
                stack.borrow_mut().pop();
            });
            self.pushed_parent = false;
        }
        if let Some(mut span) = self.span.take() {
            span.end();
        }
    }
}

/// 启动 `agent.session.compact` 容器 span；OTel 门禁关闭或未初始化时返回零分配 no-op 守卫。
pub fn begin_session_compact_span(session_id: &str) -> SessionCompactSpanGuard {
    if !spans_allowed() {
        return SessionCompactSpanGuard::noop();
    }
    let Some(state) = current_state() else {
        return SessionCompactSpanGuard::noop();
    };
    begin_session_compact_span_with_tracer(&state.tracer, session_id)
}

/// 测试可注入 tracer 的核心构造逻辑。
pub(crate) fn begin_session_compact_span_with_tracer(
    tracer: &opentelemetry_sdk::trace::SdkTracer,
    session_id: &str,
) -> SessionCompactSpanGuard {
    let (parent_cx, parent_label) = match active_exported_turn_context() {
        Some(turn_cx) => (turn_cx, "turn"),
        None => (Context::new(), "none"),
    };

    let mut attributes = vec![KeyValue::new(ATTR_COMPACT_PARENT, parent_label)];
    let trimmed_session = session_id.trim();
    if !trimmed_session.is_empty() {
        attributes.push(KeyValue::new(
            ATTR_LANGFUSE_SESSION_ID,
            trimmed_session.to_string(),
        ));
    }

    let span = tracer.build_with_context(
        SpanBuilder::from_name(SPAN_SESSION_COMPACT.to_string())
            .with_kind(SpanKind::Internal)
            .with_attributes(attributes),
        &parent_cx,
    );

    let sc = span.span_context().clone();
    let pushed_parent = if sc.is_valid() {
        THREAD_COMPACT_PARENTS.with(|stack| {
            stack.borrow_mut().push(sc);
        });
        true
    } else {
        false
    };

    SessionCompactSpanGuard {
        span: Some(span),
        pushed_parent,
    }
}
