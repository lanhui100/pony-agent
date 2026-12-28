//! 手动上传历史 turn 的 OTLP span 重放（从 `mod.rs` 抽离，控制单文件规模）。
//!
//! 重放每条 [`TurnTraceRecord`] 为一棵完整的 trace 子树：
//! - 根 span `agent.turn`（含真实 `trace_id`、`langfuse.release`、`user.id`、成本与可选正文字段）
//! - LLM 子 span `llm.chat`（源自 `record.provider_call_records`）
//! - 顶层工具子 span `tool.call`（源自 `record.tool_activities` 中 `parent_activity_id.is_none()` 的项）

use std::time::{Duration, SystemTime};

use opentelemetry::trace::{Span, SpanKind, Status, TraceContextExt, Tracer};
use opentelemetry::{Context, KeyValue};
use pony_protocol::session_types::TurnTraceRecord;
use pony_protocol::telemetry::{ProviderCallCacheRecord, TurnToolActivity};
use serde_json::Value;

use super::{
    capture_llm_payloads_enabled, current_release_version, current_state, env_non_empty,
    flush_state, llm_span_attributes_with_provider, llm_usage_detail_attributes,
    push_surface_tag_attribute, sampled_trace_id, to_key_values, tool_error_kind_is_suspended,
    tool_span_attributes_with_call_id, tool_span_bounds, turn_span_attributes,
    write_turn_payload_attributes, LlmSpanInput, OtelState, ToolSpanInput, TurnSpanInput,
    UploadTraceReceipt, ATTR_AGENT_TURN_COST_USD, ATTR_AGENT_USAGE_ORIGIN, ATTR_GEN_AI_COST_USD,
    ATTR_LANGFUSE_RELEASE, ATTR_LANGFUSE_SESSION_ID, ATTR_LLM_CALL_DURATION_MS,
    ATTR_LLM_CALL_TTFT_MS, ATTR_PONY_OTEL_FORCED, BATCH_MAX_EXPORT_BATCH_SIZE,
    ENV_PONY_OTEL_USER_ID, FORCE_EXPORT_FLUSH_TIMEOUT_MS, SPAN_AGENT_TURN, SPAN_LLM_CHAT,
    SPAN_TOOL_CALL,
};

/// 统计单条 turn 记录重放产生的 span 数（1 个根 span + LLM 子 span + 顶层工具子 span）。
fn record_span_count(record: &TurnTraceRecord) -> usize {
    let top_tools = record
        .tool_activities
        .iter()
        .filter(|activity| activity.parent_activity_id.is_none())
        .count();
    1usize
        .saturating_add(record.provider_call_records.len())
        .saturating_add(top_tools)
}

/// 按 span 数量上限（[`BATCH_MAX_EXPORT_BATCH_SIZE`]）把 records 切分为不会超出批量队列的单批。
fn split_replay_chunks(traces: &[TurnTraceRecord]) -> Vec<(usize, usize)> {
    let mut chunks = Vec::new();
    let mut start = 0usize;
    let mut current_spans = 0usize;

    for (idx, record) in traces.iter().enumerate() {
        let spans = record_span_count(record);
        if current_spans > 0 && current_spans.saturating_add(spans) > BATCH_MAX_EXPORT_BATCH_SIZE {
            chunks.push((start, idx));
            start = idx;
            current_spans = spans;
        } else {
            current_spans = current_spans.saturating_add(spans);
        }
    }
    if start < traces.len() {
        chunks.push((start, traces.len()));
    }
    chunks
}

pub(super) fn force_export_session_trace(
    session_id: &str,
    traces: &[TurnTraceRecord],
) -> UploadTraceReceipt {
    if traces.is_empty() {
        return UploadTraceReceipt::default();
    }
    let Some(state) = current_state() else {
        return UploadTraceReceipt {
            turns: 0,
            trace_ids: Vec::new(),
            failures: vec!["otel::force_export_session_trace：尚未 init，无法导出".to_string()],
        };
    };

    let total_deadline =
        std::time::Instant::now() + Duration::from_millis(FORCE_EXPORT_FLUSH_TIMEOUT_MS);
    let mut receipt = UploadTraceReceipt::default();
    let chunk_ranges = split_replay_chunks(traces);
    let total_chunks = chunk_ranges.len();
    let default_user_id = env_non_empty(ENV_PONY_OTEL_USER_ID);
    let release_version = current_release_version();

    for (chunk_idx, (start, end)) in chunk_ranges.into_iter().enumerate() {
        let remaining = total_deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            let skipped = total_chunks - chunk_idx;
            receipt.failures.push(format!(
                "otel::force_export_session_trace：整体导出预算已耗尽（{FORCE_EXPORT_FLUSH_TIMEOUT_MS}ms），剩余 {skipped} 个 chunk 未发送"
            ));
            break;
        }
        let chunk = &traces[start..end];
        let chunk_timeout_ms = u64::try_from(remaining.as_millis())
            .unwrap_or(u64::MAX)
            .clamp(1, FORCE_EXPORT_FLUSH_TIMEOUT_MS);
        let mut chunk_trace_ids: Vec<String> = Vec::with_capacity(chunk.len());

        for (offset, record) in chunk.iter().enumerate() {
            if let Some(trace_id) = replay_single_turn_record(
                &state,
                session_id,
                record,
                start.saturating_add(offset),
                default_user_id.as_deref(),
                &release_version,
            ) {
                chunk_trace_ids.push(trace_id);
            }
        }

        match flush_state(&state, chunk_timeout_ms) {
            Ok(()) => {
                receipt.turns += chunk.len();
                receipt.trace_ids.extend(chunk_trace_ids);
            }
            Err(message) => {
                receipt.failures.push(format!(
                    "chunk {}/{}: {message}",
                    chunk_idx + 1,
                    total_chunks
                ));
            }
        }
    }

    receipt
}

fn replay_single_turn_record(
    state: &OtelState,
    fallback_session_id: &str,
    record: &TurnTraceRecord,
    fallback_sequence: usize,
    user_id: Option<&str>,
    release_version: &str,
) -> Option<String> {
    let record_session = record
        .session_id
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(fallback_session_id);
    let sequence = record
        .sequence
        .unwrap_or(u64::try_from(fallback_sequence).unwrap_or(u64::MAX));
    let mut attributes = to_key_values(turn_span_attributes(&TurnSpanInput {
        session_id: record_session.to_string(),
        user_id: user_id.map(ToString::to_string),
        turn_id: record.turn_id.clone(),
        sequence,
        phase: record.phase.clone(),
        failed_reason: record.error_class.clone(),
        prompt_preview: None,
        response_preview: None,
    }));
    attributes.push(KeyValue::new(ATTR_LANGFUSE_RELEASE, release_version.to_string()));
    push_surface_tag_attribute(&mut attributes);
    if let Some(cost_usd) = record
        .cost_usd
        .filter(|value| value.is_finite() && *value > 0.0)
    {
        attributes.push(KeyValue::new(ATTR_AGENT_TURN_COST_USD, cost_usd));
        attributes.push(KeyValue::new(ATTR_GEN_AI_COST_USD, cost_usd));
    }
    attributes.push(KeyValue::new(ATTR_PONY_OTEL_FORCED, true));

    let mut span = state.tracer.build_with_context(
        opentelemetry::trace::SpanBuilder::from_name(SPAN_AGENT_TURN)
            .with_kind(SpanKind::Internal)
            .with_attributes(attributes),
        &Context::new(),
    );
    if capture_llm_payloads_enabled() {
        write_turn_payload_attributes(
            &mut span,
            super::TurnTraceScope::Root,
            record.input_text.as_deref(),
            record.output_text.as_deref(),
        );
    }

    let exported_trace_id = sampled_trace_id(&mut span);
    let span_context = opentelemetry::trace::Span::span_context(&span).clone();
    if span_context.is_valid() {
        let root_ctx = Context::new().with_remote_span_context(span_context);
        for call in &record.provider_call_records {
            replay_llm_child_span(state, &root_ctx, record_session, record, call);
        }
        for activity in record
            .tool_activities
            .iter()
            .filter(|activity| activity.parent_activity_id.is_none())
        {
            replay_tool_child_span(state, &root_ctx, record_session, activity);
        }
    }
    span.end();
    exported_trace_id
}

fn replay_llm_child_span(
    state: &OtelState,
    root_ctx: &Context,
    session_id: &str,
    record: &TurnTraceRecord,
    call: &ProviderCallCacheRecord,
) {
    let mut attributes = to_key_values(llm_span_attributes_with_provider(
        &LlmSpanInput {
            provider_kind: record
                .provider_protocol
                .as_deref()
                .unwrap_or("unknown")
                .to_string(),
            model: record.provider_model.clone(),
            input_tokens: call.input_tokens,
            output_tokens: call.output_tokens,
            operation: "chat".to_string(),
            prompt_preview: None,
            completion_preview: None,
        },
        record.provider_name.as_deref(),
    ));
    if !session_id.trim().is_empty() {
        attributes.push(KeyValue::new(
            ATTR_LANGFUSE_SESSION_ID,
            crate::ponysentry::sanitize(session_id),
        ));
    }
    for attr in to_key_values(llm_usage_detail_attributes(
        call.reasoning_tokens,
        call.cache_hit_input_tokens,
    )) {
        attributes.push(attr);
    }
    if let Some(duration_ms) = call.turn_duration_ms {
        attributes.push(KeyValue::new(
            ATTR_LLM_CALL_DURATION_MS,
            i64::try_from(duration_ms).unwrap_or(i64::MAX),
        ));
    }
    if let Some(ttft_ms) = call.first_token_latency_ms {
        attributes.push(KeyValue::new(
            ATTR_LLM_CALL_TTFT_MS,
            i64::try_from(ttft_ms).unwrap_or(i64::MAX),
        ));
    }
    if let Some(origin) = call
        .usage_origin
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        attributes.push(KeyValue::new(ATTR_AGENT_USAGE_ORIGIN, origin.to_string()));
    }
    attributes.push(KeyValue::new(ATTR_PONY_OTEL_FORCED, true));

    let mut child = state.tracer.build_with_context(
        opentelemetry::trace::SpanBuilder::from_name(SPAN_LLM_CHAT)
            .with_kind(SpanKind::Internal)
            .with_attributes(attributes),
        root_ctx,
    );
    child.end();
}

fn replay_tool_child_span(
    state: &OtelState,
    root_ctx: &Context,
    session_id: &str,
    activity: &TurnToolActivity,
) {
    let error_kind = extract_tool_error_kind(activity);
    let suspended =
        activity.status == "suspended" || tool_error_kind_is_suspended(error_kind.as_deref());
    let status = if suspended {
        "suspended".to_string()
    } else if activity.status == "done" || activity.status == "success" {
        "success".to_string()
    } else {
        activity.status.clone()
    };
    let error = if suspended || status == "success" {
        None
    } else {
        extract_tool_error_message(activity)
    };
    let duration_ms = activity
        .duration_seconds
        .and_then(|secs| Duration::try_from_secs_f64(secs).ok())
        .map(|dur| u64::try_from(dur.as_millis()).unwrap_or(u64::MAX));
    let tool_name = activity
        .canonical_tool_name
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(&activity.name);
    let call_id = (!activity.id.trim().is_empty()).then_some(activity.id.as_str());

    let mut attributes = to_key_values(tool_span_attributes_with_call_id(
        &ToolSpanInput {
            tool_name: tool_name.to_string(),
            status: status.clone(),
            duration_ms,
            error: error.clone(),
            args_preview: None,
            result_preview: None,
        },
        call_id,
    ));
    if !session_id.trim().is_empty() {
        attributes.push(KeyValue::new(
            ATTR_LANGFUSE_SESSION_ID,
            crate::ponysentry::sanitize(session_id),
        ));
    }
    attributes.push(KeyValue::new(ATTR_PONY_OTEL_FORCED, true));

    let (started_at, ended_at) = tool_span_bounds(SystemTime::now(), duration_ms);
    let mut child = state.tracer.build_with_context(
        opentelemetry::trace::SpanBuilder::from_name(SPAN_TOOL_CALL)
            .with_kind(SpanKind::Internal)
            .with_start_time(started_at)
            .with_attributes(attributes),
        root_ctx,
    );
    if !suspended && (status == "failed" || status == "error" || status == "aborted" || error.is_some())
    {
        let status_message = error
            .as_deref()
            .map_or_else(|| "tool call failed".to_string(), crate::ponysentry::sanitize);
        child.set_status(Status::error(status_message));
    }
    child.end_with_timestamp(ended_at);
}

fn extract_tool_error_kind(activity: &TurnToolActivity) -> Option<String> {
    let Value::Object(map) = activity.error.as_ref()? else {
        return None;
    };
    map.get("kind")
        .or_else(|| map.get("code"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn extract_tool_error_message(activity: &TurnToolActivity) -> Option<String> {
    let error = activity.error.as_ref()?;
    let raw = match error {
        Value::String(text) => text.clone(),
        Value::Object(map) => {
            let kind = map
                .get("kind")
                .or_else(|| map.get("code"))
                .and_then(Value::as_str);
            let message = map.get("message").and_then(Value::as_str);
            match (kind, message) {
                (Some(kind), Some(message)) => format!("{kind}: {message}"),
                (Some(kind), None) => kind.to_string(),
                (None, Some(message)) => message.to_string(),
                (None, None) => error.to_string(),
            }
        }
        other => other.to_string(),
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(crate::ponysentry::sanitize(trimmed))
}
