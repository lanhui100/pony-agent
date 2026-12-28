//! `runtime` 的 OTel span 桥接辅助（从 `turn_sync.rs` / `turn_stream.rs` 抽离重复逻辑，并修正 Ask 挂起判定）。

use crate::agent::telemetry::TurnToolActivity;
use crate::agent::tools::{ToolCall, ToolResult};

use super::stream_support::tool_result_control_outcome_pending;
use super::trace_timeline::{turn_tool_activity_error_kind, turn_tool_activity_error_text};

/// 记录顶层工具活动对应的 `tool.call` span；`Ask` / 审批控制请求挂起（`control_outcome_pending`）
/// 记为中性 `suspended` 状态，避免在 Langfuse 被误判为工具失败并拉红整轮 trace。
pub(super) fn record_top_tool_activity_span(
    otel_activity_batch: &[TurnToolActivity],
    tool_call: &ToolCall,
    tool_result: &ToolResult,
) {
    let Some(otel_top_activity) = otel_activity_batch
        .iter()
        .find(|activity| activity.parent_activity_id.is_none())
    else {
        return;
    };
    let otel_tool_error_kind = turn_tool_activity_error_kind(otel_top_activity);
    let is_suspended = tool_result_control_outcome_pending(tool_result)
        || crate::agent::otel::tool_error_kind_is_suspended(otel_tool_error_kind.as_deref());
    let (status, error) = if is_suspended {
        ("suspended".to_string(), None)
    } else if otel_top_activity.status == "done" {
        ("success".to_string(), turn_tool_activity_error_text(otel_top_activity))
    } else {
        ("failed".to_string(), turn_tool_activity_error_text(otel_top_activity))
    };
    crate::agent::otel::record_tool_call_span_with_call_id_and_kind(
        crate::agent::otel::ToolSpanInput {
            tool_name: otel_top_activity
                .canonical_tool_name
                .clone()
                .unwrap_or_else(|| otel_top_activity.name.clone()),
            status,
            duration_ms: otel_top_activity
                .duration_seconds
                .and_then(duration_seconds_to_ms),
            error,
            args_preview: serde_json::to_string(&tool_call.arguments).ok(),
            result_preview: Some(tool_result.output.clone()),
        },
        tool_call.call_id.clone(),
        otel_tool_error_kind.as_deref(),
    );
}

fn duration_seconds_to_ms(seconds: f64) -> Option<u64> {
    let duration = std::time::Duration::try_from_secs_f64(seconds).ok()?;
    Some(u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
}

/// 开启本轮 `agent.turn` root span，并记录用户输入预览。
pub(super) fn begin_turn_trace_with_input(
    session_id: Option<&str>,
    turn_id: &str,
    turn_seq: u64,
    parent_traceparent: Option<&str>,
    input_preview: &str,
) -> crate::agent::otel::TurnTraceGuard {
    let mut scope = crate::agent::otel::begin_turn_trace_with_parent(
        session_id.unwrap_or(""),
        turn_id,
        turn_seq,
        parent_traceparent,
    );
    scope.record_input_preview(input_preview);
    scope
}

/// 正常完成同步轮次时的根 span 收尾（速度真值 + 输出预览 + `completed` 相位）。
pub(super) fn finish_completed_sync_turn_scope(
    scope: &mut crate::agent::otel::TurnTraceGuard,
    result: &super::TurnResult,
) {
    crate::agent::turn_flow::record_turn_speed_truth(
        scope,
        &result.provider_call_records,
        result.turn_duration_ms,
    );
    scope.record_output_preview(&result.assistant_message);
    scope.set_phase("completed");
}

/// 将委托子轮（`handle_stream_tool_turn`）的 checkpoint 终态映射为根 span `agent.turn.phase`。
pub(super) fn resolve_delegated_turn_phase(status: &str) -> &'static str {
    match status {
        "completed" => "completed",
        "cancelled" | "aborted" => "cancelled",
        "failed" | "error" => "failed",
        "suspended" => "suspended",
        _ => "",
    }
}

/// 委托子轮（`handle_stream_tool_turn`）结束时统一回填相位与速度真值。
pub(super) fn finish_delegated_turn_scope(
    scope: &mut crate::agent::otel::TurnTraceGuard,
    delegated_status: &str,
    provider_call_records: &[crate::agent::telemetry::ProviderCallCacheRecord],
    turn_started_at: &std::time::Instant,
) {
    scope.set_phase(resolve_delegated_turn_phase(delegated_status));
    crate::agent::turn_flow::record_turn_speed_truth(
        scope,
        provider_call_records,
        Some(u64::try_from(turn_started_at.elapsed().as_millis()).unwrap_or(u64::MAX)),
    );
}
