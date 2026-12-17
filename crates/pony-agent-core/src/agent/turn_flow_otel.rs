//! `turn_flow` 的 OTel / Langfuse span 采集辅助（从 `turn_flow.rs` 抽离，控制文件规模并消除 6 处重复）。

use std::time::SystemTime;

use serde_json::Value;

use crate::agent::otel::LlmSpanGuard;
use crate::agent::provider::{
    ProviderClient, ProviderDecision, ProviderRequest, ProviderResponse, ProviderRole, TokenUsage,
};
use crate::agent::tools::{ToolCall, ToolResult};
use crate::agent::turn_flow::{
    cache_reportable_input_tokens, llm_request_shape, record_llm_span_cost, LlmRequestMode,
};
use pony_protocol::speed::calculate_call_generation_speed;

/// 按统一口径开启 `llm.chat` span，并填充请求形状与 Prompt 预览。
pub(crate) fn start_llm_span_for_request<P: ProviderClient>(
    provider: &P,
    request: &ProviderRequest,
    request_mode: LlmRequestMode,
    transport: &'static str,
    followup_hint: Option<String>,
) -> LlmSpanGuard {
    let mut llm_span = crate::agent::otel::start_llm_span_with_provider(
        provider.protocol_label(),
        Some(provider.name()),
        Some(request.model.as_str()),
        "chat",
    );
    let (request_messages, request_has_system_prefix) = llm_request_shape(request);
    llm_span.record_request_shape(
        request_mode.as_str(),
        request_messages,
        request_has_system_prefix,
        transport,
    );
    if crate::agent::otel::is_span_capture_enabled() {
        if let Some(prompt) = followup_hint.or_else(|| extract_request_prompt_preview(request)) {
            llm_span.record_prompt_preview(&prompt);
        }
    }
    llm_span
}

/// 统一完成一次 `ProviderDecision` 调用的 `llm.chat` span 记账（含失败路径、无 usage 路径、原生 TTFT 与预览）。
pub(crate) fn finish_llm_span_decision<P: ProviderClient>(
    llm_span: &mut LlmSpanGuard,
    provider: &P,
    request: &ProviderRequest,
    result: &Result<ProviderDecision, String>,
    elapsed_ms: u64,
    ttft_ms: Option<u64>,
    first_token_wall_time: Option<SystemTime>,
) {
    finish_llm_span_decision_with_propagation(
        llm_span,
        provider,
        request,
        result,
        elapsed_ms,
        ttft_ms,
        first_token_wall_time,
        TurnErrorPropagation::Propagate,
    );
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TurnErrorPropagation {
    Propagate,
    LocalOnly,
}

/// 与 [`finish_llm_span_decision`] 相同，但允许调用方控制失败是否向父 `agent.turn` 传播
/// （尽力而为的压缩调用传 `TurnErrorPropagation::LocalOnly`，避免污染主对话 turn outcome）。
#[expect(clippy::too_many_arguments, reason = "span finalization mirrors finish_llm_span_decision plus propagation mode")]
pub(crate) fn finish_llm_span_decision_with_propagation<P: ProviderClient>(
    llm_span: &mut LlmSpanGuard,
    provider: &P,
    request: &ProviderRequest,
    result: &Result<ProviderDecision, String>,
    elapsed_ms: u64,
    ttft_ms: Option<u64>,
    first_token_wall_time: Option<SystemTime>,
    propagation: TurnErrorPropagation,
) {
    llm_span.record_call_timing(Some(elapsed_ms), ttft_ms);
    if let Some(at) = first_token_wall_time {
        llm_span.record_completion_start_time(at);
    }
    match result {
        Ok(decision) => {
            if crate::agent::otel::is_span_capture_enabled() {
                if let Some(completion) = format_completion_preview(
                    &decision.output_text,
                    &decision.tool_calls,
                    decision.tool_call.as_ref(),
                ) {
                    llm_span.record_completion_preview(&completion);
                }
            }
            let effective_model = decision
                .served_model
                .as_deref()
                .map(str::trim)
                .filter(|model| !model.is_empty());
            if let Some(served_model) = effective_model {
                llm_span.record_served_model(served_model);
            }
            if let Some(usage) = decision.token_usage.as_ref() {
                record_usage_and_cost(
                    llm_span,
                    provider,
                    effective_model.unwrap_or(request.model.as_str()),
                    usage,
                    elapsed_ms,
                    ttft_ms,
                );
            }
        }
        Err(error) => {
            if propagation == TurnErrorPropagation::Propagate {
                llm_span.record_error(error);
            } else {
                llm_span.record_error_without_turn_propagation(error);
            }
        }
    }
}

/// 统一完成一次 `ProviderResponse` 调用的 `llm.chat` span 记账（followup 单调用与批量共用）。
pub(crate) fn finish_llm_span_response<P: ProviderClient>(
    llm_span: &mut LlmSpanGuard,
    provider: &P,
    request: &ProviderRequest,
    result: &Result<ProviderResponse, String>,
    elapsed_ms: u64,
    ttft_ms: Option<u64>,
    first_token_wall_time: Option<SystemTime>,
) {
    llm_span.record_call_timing(Some(elapsed_ms), ttft_ms);
    if let Some(at) = first_token_wall_time {
        llm_span.record_completion_start_time(at);
    }
    match result {
        Ok(response) => {
            if crate::agent::otel::is_span_capture_enabled() {
                if let Some(completion) = format_completion_preview(
                    &response.output_text,
                    &response.tool_calls,
                    response.tool_call.as_ref(),
                ) {
                    llm_span.record_completion_preview(&completion);
                }
            }
            if let Some(usage) = response.token_usage.as_ref() {
                record_usage_and_cost(
                    llm_span,
                    provider,
                    request.model.as_str(),
                    usage,
                    elapsed_ms,
                    ttft_ms,
                );
            }
        }
        Err(error) => {
            llm_span.record_error(error);
        }
    }
}

/// 为单次工具 followup 构造输入预览（避免仅传空 `request.input`）。
pub(crate) fn format_single_followup_hint(
    tool_call: &ToolCall,
    tool_result: &ToolResult,
) -> Option<String> {
    if tool_call.name.trim().is_empty() && tool_result.output.trim().is_empty() {
        return None;
    }
    Some(format!(
        "tool_result({} [{}]): {}",
        tool_call.name, tool_result.status, tool_result.output
    ))
}

/// 为批量工具 followup 构造输入预览。
pub(crate) fn format_batch_followup_hint(
    calls: &[ToolCall],
    results: &[ToolResult],
) -> Option<String> {
    if results.is_empty() {
        return None;
    }
    let mut parts = Vec::with_capacity(results.len());
    for (idx, result) in results.iter().enumerate() {
        let name = calls
            .get(idx)
            .map_or(result.tool_name.as_str(), |call| call.name.as_str());
        parts.push(format!(
            "tool_result({name} [{}]): {}",
            result.status, result.output
        ));
    }
    Some(parts.join("\n---\n"))
}

fn record_usage_and_cost<P: ProviderClient>(
    llm_span: &mut LlmSpanGuard,
    provider: &P,
    model_name: &str,
    usage: &TokenUsage,
    elapsed_ms: u64,
    ttft_ms: Option<u64>,
) {
    llm_span.record_usage(usage.input_tokens, usage.output_tokens);
    // wave-51 C3：思考/缓存命中细分用量（cache 键经协议门控，见契约 PA51-C3-T6）。
    llm_span.record_usage_details(
        usage.reasoning_tokens,
        cache_reportable_input_tokens(provider.protocol_label(), usage),
    );
    let speed = calculate_call_generation_speed(usage.output_tokens, elapsed_ms, ttft_ms);
    llm_span.record_usage_origin(usage.origin);
    llm_span.record_speed_and_context(speed, provider.context_window_tokens().map(u64::from));
    llm_span.record_context_normalized_input(crate::agent::runtime::context_input_tokens_for(
        Some(provider.protocol_label()),
        Some(usage),
    ));
    if provider
        .protocol_label()
        .trim()
        .to_ascii_lowercase()
        .starts_with("anthropic")
    {
        llm_span.record_anthropic_cache_usage(
            usage.input_tokens,
            usage.output_tokens,
            usage.cache_hit_input_tokens,
            usage.cache_creation_input_tokens,
        );
    }
    record_llm_span_cost(
        llm_span,
        model_name,
        provider.protocol_label(),
        usage,
    );
}

fn extract_request_prompt_preview(request: &ProviderRequest) -> Option<String> {
    if !request.native_messages.is_empty() {
        for message in request.native_messages.iter().rev() {
            let role = message
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("message");
            if let Some(content) = message.get("content") {
                let text = match content {
                    Value::String(s) => s.clone(),
                    other => serde_json::to_string(other).unwrap_or_default(),
                };
                if !text.trim().is_empty() {
                    return Some(format!("[{role}] {text}"));
                }
            }
        }
    }
    if let Some(user_msg) = request
        .input
        .iter()
        .rev()
        .find(|msg| matches!(msg.role, ProviderRole::User) && !msg.content.trim().is_empty())
    {
        return Some(user_msg.content.clone());
    }
    request
        .input
        .iter()
        .rev()
        .find(|msg| !msg.content.trim().is_empty())
        .map(|msg| msg.content.clone())
}

fn format_completion_preview(
    output_text: &str,
    tool_calls: &[ToolCall],
    single_tool_call: Option<&ToolCall>,
) -> Option<String> {
    if !output_text.trim().is_empty() {
        return Some(output_text.to_string());
    }
    if !tool_calls.is_empty() {
        let summaries: Vec<String> = tool_calls.iter().map(format_tool_call_summary).collect();
        return Some(format!("[tool_calls] {}", summaries.join("; ")));
    }
    single_tool_call.map(|call| format!("[tool_call] {}", format_tool_call_summary(call)))
}

fn format_tool_call_summary(call: &ToolCall) -> String {
    let args = serde_json::to_string(&call.arguments).unwrap_or_else(|_| "{}".to_string());
    format!("{}({})", call.name, args)
}
