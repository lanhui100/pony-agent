// W56-C：自由函数调度原型已删除（与 `ingress_mediation.rs` 的活方法分叉，见 C5/P2-2）。
// 本模块只保留工具循环结果聚合与 checkpoint/cancel 辅助工具。
use crate::agent::execution_control::ExecutionControlRegistry;
use crate::agent::hooks::HookTraceRecord;
use crate::agent::provider::TokenUsage;
use crate::agent::telemetry::{ProviderCallCacheRecord, TurnToolActivity, TurnTraceStep};
use serde_json::Value;

// ── Tool loop outcome collected during execution ──
#[derive(Debug, Default)]
pub struct ToolLoopOutcome {
    pub assistant_message: String,
    pub provider_native_transcript: Option<Vec<Value>>,
    pub provider_source: String,
    pub provider_mode: String,
    pub fallback_reason: Option<String>,
    pub token_usage: Option<TokenUsage>,
    pub trace_steps: Vec<TurnTraceStep>,
    pub tool_activities: Vec<TurnToolActivity>,
    pub hook_trace_records: Vec<HookTraceRecord>,
    pub first_token_latency_ms: Option<u64>,
    pub turn_duration_ms: Option<u64>,
    pub planner_hook_trace_records: Vec<HookTraceRecord>,
    pub provider_call_records: Vec<ProviderCallCacheRecord>,
}

// ── Helper utilities ──

#[expect(clippy::too_many_arguments, reason = "explicit parameter list preserves stable internal/public call-site contract")]
pub fn update_execution_checkpoint(
    control: &ExecutionControlRegistry,
    turn_id: &str,
    phase: &str,
    provider_meta: Option<&super::ProviderEventMeta>,
    completed_hops: usize,
    max_hops: usize,
    active_tool_name: Option<&str>,
    trace_steps: &[TurnTraceStep],
    tool_activities: &[TurnToolActivity],
    provider_source: Option<&str>,
    provider_mode: Option<&str>,
    fallback_reason: Option<&str>,
    status: Option<&str>,
    error: Option<&str>,
) {
    control.update(turn_id, |checkpoint| {
        checkpoint.phase = phase.to_string();
        checkpoint.completed_hops = completed_hops;
        checkpoint.max_hops = max_hops;
        checkpoint.active_tool_name = active_tool_name.map(str::to_string);
        checkpoint.trace_steps = trace_steps.to_vec();
        checkpoint.tool_activities = tool_activities.to_vec();
        if let Some(meta) = provider_meta {
            checkpoint.provider_requested_name = Some(meta.requested_name.clone());
            checkpoint.provider_name = Some(meta.provider_name.clone());
            checkpoint.provider_protocol = Some(meta.protocol.clone());
            checkpoint.provider_model = Some(meta.model.clone());
        }
        checkpoint.provider_source = provider_source.map(str::to_string);
        checkpoint.provider_mode = provider_mode.map(str::to_string);
        checkpoint.fallback_reason = fallback_reason.map(str::to_string);
        checkpoint.error = error.map(str::to_string);
        if let Some(s) = status {
            checkpoint.status = s.to_string();
        }
    });
}

pub fn should_cancel_turn(control: &ExecutionControlRegistry, turn_id: &str) -> bool {
    control.is_stop_requested(turn_id)
}
