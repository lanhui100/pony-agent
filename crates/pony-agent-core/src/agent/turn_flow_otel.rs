//! `turn_flow` 的 OTel / Langfuse span 采集辅助（从 `turn_flow.rs` 抽离，控制文件规模并消除 6 处重复）。

use std::time::SystemTime;

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::agent::otel::LlmSpanGuard;
use crate::agent::provider::{
    ProviderClient, ProviderDecision, ProviderRequest, ProviderResponse, ProviderRole, TokenUsage,
};
use crate::agent::tools::{ToolCall, ToolResult};
use crate::agent::turn_flow::{
    cache_reportable_input_tokens, llm_request_shape, record_llm_span_cost, LlmRequestMode,
};
use pony_protocol::provider_types::PrefixMutationReason;
use pony_protocol::speed::calculate_call_generation_speed;

/// 计算工具续跑请求的真实消息数（避免 `tool_followup` 始终冻结在首跳 `request.native_messages.len()`）。
///
/// 当 `accumulated_messages` 非空时以它为基线，否则以 `llm_request_shape(request).0` 为基线：
/// - Anthropic 协议批量续跑固定追加 1 条 assistant（含全部 tool_use）+ 1 条 user（含全部 tool_result）= +2；
/// - OpenAI 兼容协议追加 1 条 assistant + `tool_results_count` 条 tool 消息 = +(1 + N)。
pub(crate) fn llm_followup_request_shape(
    request: &ProviderRequest,
    accumulated_messages: &[Value],
    tool_results_count: usize,
    protocol_label: &str,
) -> (usize, bool) {
    let (base_messages, has_system_prefix) = llm_request_shape(request);
    let prefix_len = if accumulated_messages.is_empty() {
        base_messages
    } else {
        accumulated_messages.len()
    };
    let delta = if protocol_label.starts_with("anthropic") {
        2
    } else {
        1usize.saturating_add(tool_results_count)
    };
    let effective_messages = prefix_len.saturating_add(delta);
    (effective_messages, has_system_prefix)
}

/// 按统一口径开启 `llm.chat` span，并填充请求形状与 Prompt 预览。
#[derive(Clone, Copy)]
struct LlmRequestShape {
    messages: usize,
    has_system_prefix: bool,
}

pub(crate) fn start_llm_span_for_request<P: ProviderClient>(
    provider: &P,
    request: &ProviderRequest,
    request_mode: LlmRequestMode,
    transport: &'static str,
    followup_hint: Option<String>,
) -> LlmSpanGuard {
    let (messages, has_system_prefix) = llm_request_shape(request);
    start_llm_span_with_shape(
        provider,
        request,
        request_mode,
        transport,
        LlmRequestShape {
            messages,
            has_system_prefix,
        },
        followup_hint,
    )
}

/// 为工具续跑（`tool_followup`）开启 `llm.chat` span，按真实 `accumulated_messages` 长度记录 `llm.request.messages`。
pub(crate) fn start_llm_span_for_followup<P: ProviderClient>(
    provider: &P,
    request: &ProviderRequest,
    accumulated_messages: &[Value],
    tool_results_count: usize,
    request_mode: LlmRequestMode,
    transport: &'static str,
    followup_hint: Option<String>,
) -> LlmSpanGuard {
    let (messages, has_system_prefix) = llm_followup_request_shape(
        request,
        accumulated_messages,
        tool_results_count,
        provider.protocol_label(),
    );
    start_llm_span_with_shape(
        provider,
        request,
        request_mode,
        transport,
        LlmRequestShape {
            messages,
            has_system_prefix,
        },
        followup_hint,
    )
}

fn start_llm_span_with_shape<P: ProviderClient>(
    provider: &P,
    request: &ProviderRequest,
    request_mode: LlmRequestMode,
    transport: &'static str,
    shape: LlmRequestShape,
    followup_hint: Option<String>,
) -> LlmSpanGuard {
    let request_messages = shape.messages;
    let request_has_system_prefix = shape.has_system_prefix;
    let mut llm_span = crate::agent::otel::start_llm_span_with_provider(
        provider.protocol_label(),
        Some(provider.name()),
        Some(request.model.as_str()),
        "chat",
    );
    llm_span.record_request_shape(
        request_mode.as_str(),
        request_messages,
        request_has_system_prefix,
        transport,
    );
    // 3-B1：Prompt Cache 诊断字段不含任何 PII 原文（仅 16 位 hex 哈希、枚举名、bool），
    // 不受 `is_span_capture_enabled()` 开关阻断，确保关闭内容采集时仍能观测缓存命中与前缀稳定性。
    let stable_prefix_hash = stable_prefix_hash_hex(&request.observation.stable_prefix_text);
    // 3-B2：仅在发生完整前缀重装配的 `initial` / `tool_recovery` 模式下输出 `prefix_mutation_reasons`，
    // 避免同轮 `tool_followup` / `compaction` / `title` 重复透传轮初原因造成假阳性漂移告警。
    let mutation_reasons =
        prefix_mutation_reasons_for_mode(request_mode, &request.observation.prefix_mutation_reasons);
    let prompt_cache_key_present = request
        .observation
        .prompt_cache_key
        .as_deref()
        .is_some_and(|key| !key.trim().is_empty());
    llm_span.record_cache_prefix_diagnostics(
        stable_prefix_hash.as_deref(),
        mutation_reasons.as_deref(),
        prompt_cache_key_present,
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

fn is_system_reminder_text(text: &str) -> bool {
    let trimmed = text.trim();
    trimmed.starts_with("<system-reminder>") && trimmed.ends_with("</system-reminder>")
}

pub(crate) fn extract_request_prompt_preview(request: &ProviderRequest) -> Option<String> {
    if !request.native_messages.is_empty() {
        let mut non_reminder_fallback: Option<String> = None;
        let mut reminder_fallback: Option<String> = None;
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
                    let formatted = format!("[{role}] {text}");
                    if !is_system_reminder_text(&text) {
                        // 优先命中非 <system-reminder> 的真实 user 消息，避免误抓 assistant/tool/system。
                        if role == "user" {
                            return Some(formatted);
                        }
                        if non_reminder_fallback.is_none() {
                            non_reminder_fallback = Some(formatted);
                        }
                    } else if reminder_fallback.is_none() {
                        reminder_fallback = Some(formatted);
                    }
                }
            }
        }
        if let Some(found) = non_reminder_fallback.or(reminder_fallback) {
            return Some(found);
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn prompt_preview_skips_trailing_system_reminder_and_picks_user_message() {
        let mut req = ProviderRequest {
            model: "deepseek-chat".to_string(),
            input: vec![],
            images: vec![],
            native_messages: vec![],
            observation: Default::default(),
            temperature: 0.0,
            max_output_tokens: 4096,
        };
        req.native_messages = vec![
            json!({"role": "system", "content": "You are Pony."}),
            json!({"role": "user", "content": "拉取远程更新"}),
            json!({"role": "user", "content": "<system-reminder>\nEnvironment: cwd=/tmp\n</system-reminder>"}),
        ];
        assert_eq!(
            extract_request_prompt_preview(&req).as_deref(),
            Some("[user] 拉取远程更新")
        );
    }

    #[test]
    fn prompt_preview_falls_back_to_system_reminder_when_only_reminders_exist() {
        let mut req = ProviderRequest {
            model: "deepseek-chat".to_string(),
            input: vec![],
            images: vec![],
            native_messages: vec![],
            observation: Default::default(),
            temperature: 0.0,
            max_output_tokens: 4096,
        };
        req.native_messages = vec![
            json!({"role": "user", "content": "<system-reminder>only reminder</system-reminder>"}),
        ];
        assert_eq!(
            extract_request_prompt_preview(&req).as_deref(),
            Some("[user] <system-reminder>only reminder</system-reminder>")
        );
    }

    #[test]
    fn prompt_preview_prefers_user_over_assistant_when_skipping_system_reminder() {
        let mut req = ProviderRequest {
            model: "deepseek-chat".to_string(),
            input: vec![],
            images: vec![],
            native_messages: vec![],
            observation: Default::default(),
            temperature: 0.0,
            max_output_tokens: 4096,
        };
        req.native_messages = vec![
            json!({"role": "user", "content": "修复编译错误"}),
            json!({"role": "assistant", "content": "正在检查"}),
            json!({"role": "user", "content": "<system-reminder>cwd=/tmp</system-reminder>"}),
        ];
        assert_eq!(
            extract_request_prompt_preview(&req).as_deref(),
            Some("[user] 修复编译错误")
        );
    }

    #[test]
    fn followup_request_shape_reflects_protocol_and_accumulated_messages_growth() {
        let mut req = ProviderRequest {
            model: "deepseek-chat".to_string(),
            input: vec![],
            images: vec![],
            native_messages: vec![],
            observation: Default::default(),
            temperature: 0.0,
            max_output_tokens: 4096,
        };
        req.native_messages = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": "hi"}),
        ];
        // OpenAI 首跳续跑（accumulated 为空，1 个 tool result）：2 + 1 + 1 = 4
        assert_eq!(llm_followup_request_shape(&req, &[], 1, "openai"), (4, true));
        // OpenAI 二跳续跑（accumulated 已有 4 条，本跳 4 个 tool results）：4 + 1 + 4 = 9
        let acc = vec![json!({}), json!({}), json!({}), json!({})];
        assert_eq!(llm_followup_request_shape(&req, &acc, 4, "openai"), (9, true));
        // Anthropic 批量续跑（accumulated 已有 4 条，本跳 4 个 tool results 合并为 1 assistant + 1 user）：4 + 2 = 6
        assert_eq!(
            llm_followup_request_shape(&req, &acc, 4, "anthropic"),
            (6, true)
        );
    }
}

/// 计算 `stable_prefix_text` 的 16 位小写 SHA-256 十六进制指纹（空文本返回 `None`）。
pub(crate) fn stable_prefix_hash_hex(stable_prefix_text: &str) -> Option<String> {
    if stable_prefix_text.trim().is_empty() {
        return None;
    }
    let digest = Sha256::digest(stable_prefix_text.as_bytes());
    let mut out = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    Some(out)
}

fn prefix_mutation_reason_label(reason: &PrefixMutationReason) -> &'static str {
    match reason {
        PrefixMutationReason::SessionSummaryChanged => "session_summary_changed",
        PrefixMutationReason::RunGoalChanged => "run_goal_changed",
        PrefixMutationReason::LongTermMemoryChanged => "long_term_memory_changed",
        PrefixMutationReason::PlannerSkillsChanged => "planner_skills_changed",
        PrefixMutationReason::ImageNoteChanged => "image_note_changed",
        PrefixMutationReason::TruncationNoteChanged => "truncation_note_changed",
        PrefixMutationReason::HistoryBoundaryShifted => "history_boundary_shifted",
        PrefixMutationReason::NativeTranscriptBoundaryShifted => {
            "native_transcript_boundary_shifted"
        }
        PrefixMutationReason::ToolSurfaceDynamic => "tool_surface_dynamic",
        PrefixMutationReason::ModelSelectionChanged => "model_selection_changed",
    }
}

/// 将 `PrefixMutationReason` 列表格式化为去重后的逗号拼接字符串（空列表返回 `None`）。
pub(crate) fn format_prefix_mutation_reasons(reasons: &[PrefixMutationReason]) -> Option<String> {
    if reasons.is_empty() {
        return None;
    }
    let mut labels: Vec<&'static str> = Vec::with_capacity(reasons.len());
    for reason in reasons {
        let label = prefix_mutation_reason_label(reason);
        if !labels.contains(&label) {
            labels.push(label);
        }
    }
    Some(labels.join(","))
}

/// 3-B2：按 `LlmRequestMode` 门控 `prefix_mutation_reasons` 输出。
/// 仅 `Initial` 与 `ToolRecovery` 允许输出；`ToolFollowup` / `Compaction` / `Title` 恒返回 `None`。
pub(crate) fn prefix_mutation_reasons_for_mode(
    mode: LlmRequestMode,
    reasons: &[PrefixMutationReason],
) -> Option<String> {
    match mode {
        LlmRequestMode::Initial | LlmRequestMode::ToolRecovery => {
            format_prefix_mutation_reasons(reasons)
        }
        LlmRequestMode::ToolFollowup | LlmRequestMode::Compaction | LlmRequestMode::Title => None,
    }
}

#[cfg(test)]
mod cache_prefix_otel_tests {
    use super::*;

    #[test]
    fn stable_prefix_hash_is_deterministic_16_hex_and_skips_empty() {
        assert_eq!(stable_prefix_hash_hex(""), None);
        assert_eq!(stable_prefix_hash_hex("   \n\t  "), None);
        let h1 = stable_prefix_hash_hex("system: deterministic prefix").expect("non-empty hash");
        let h2 = stable_prefix_hash_hex("system: deterministic prefix").expect("non-empty hash");
        let h3 = stable_prefix_hash_hex("system: changed prefix").expect("non-empty hash");
        assert_eq!(h1.len(), 16);
        assert!(h1.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert_eq!(h1, h2);
        assert_ne!(h1, h3);
    }

    #[test]
    fn format_prefix_mutation_reasons_dedupes_and_preserves_order() {
        assert_eq!(format_prefix_mutation_reasons(&[]), None);
        let formatted = format_prefix_mutation_reasons(&[
            PrefixMutationReason::HistoryBoundaryShifted,
            PrefixMutationReason::ModelSelectionChanged,
            PrefixMutationReason::HistoryBoundaryShifted,
        ]);
        assert_eq!(
            formatted.as_deref(),
            Some("history_boundary_shifted,model_selection_changed")
        );
    }

    #[test]
    fn spec3_3b2_prefix_mutation_reasons_only_emitted_for_initial_and_recovery() {
        let reasons = [
            PrefixMutationReason::SessionSummaryChanged,
            PrefixMutationReason::HistoryBoundaryShifted,
        ];
        assert_eq!(
            prefix_mutation_reasons_for_mode(LlmRequestMode::Initial, &reasons).as_deref(),
            Some("session_summary_changed,history_boundary_shifted")
        );
        assert_eq!(
            prefix_mutation_reasons_for_mode(LlmRequestMode::ToolRecovery, &reasons).as_deref(),
            Some("session_summary_changed,history_boundary_shifted")
        );
        for suppressed in [
            LlmRequestMode::ToolFollowup,
            LlmRequestMode::Compaction,
            LlmRequestMode::Title,
        ] {
            assert_eq!(
                prefix_mutation_reasons_for_mode(suppressed, &reasons),
                None,
                "{suppressed:?} 不得重复输出 prefix_mutation_reasons"
            );
        }
    }
}
