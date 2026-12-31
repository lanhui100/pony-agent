use crate::provider::{
    normalize_token_usage, surface_contract_views, to_chat_role,
    USAGE_ORIGIN_ESTIMATED_CHARS,
};
use pony_protocol::provider_types::{
    BuildContextObservation, ProviderMessage, ProviderRequest, ProviderRequestObservation,
    ProviderRole, TokenUsage,
};
use pony_protocol::tool_contract::ToolDefinition;
use serde_json::Value;

pub fn build_context_observation(
    request: &ProviderRequest,
    tools: &[ToolDefinition],
) -> BuildContextObservation {
    let observation = if request.observation.is_empty() {
        derive_request_observation(request)
    } else {
        request.observation.clone()
    };
    let (request_format, request_messages_text, message_count) =
        if request.native_messages.is_empty() {
            (
                "normalized-input".to_string(),
                render_input_messages(&request.input),
                request.input.len(),
            )
        } else {
            (
                "provider-native".to_string(),
                render_native_messages(&request.native_messages),
                request.native_messages.len(),
            )
        };

    BuildContextObservation {
        request_format,
        message_count,
        image_count: request.images.len(),
        tool_count: tools.len(),
        temperature: request.temperature,
        max_output_tokens: request.max_output_tokens,
        stable_prefix_text: observation.stable_prefix_text,
        semi_stable_context_text: observation.semi_stable_context_text,
        volatile_input_text: observation.volatile_input_text,
        prefix_mutation_reasons: observation.prefix_mutation_reasons,
        context_refresh_reason: observation.context_refresh_reason,
        instruction_scope_sources: observation.instruction_scope_sources,
        conversation_carry_mode: observation.conversation_carry_mode,
        request_messages_text,
        tool_definitions_text: render_tool_definitions(tools),
    }
}

pub(super) fn estimate_token_usage(request: &ProviderRequest, output_text: &str) -> TokenUsage {
    let input_chars = if request.native_messages.is_empty() {
        request
            .input
            .iter()
            .map(|message| message.content.chars().count())
            .sum::<usize>()
    } else {
        request
            .native_messages
            .iter()
            .map(estimate_native_message_chars)
            .sum::<usize>()
    };
    let output_chars = output_text.chars().count();

    normalize_token_usage(TokenUsage {
        input_tokens: Some(estimate_tokens_from_chars(input_chars)),
        cache_hit_input_tokens: None,
        cache_hit_source: None,
        reasoning_tokens: None,
        output_tokens: Some(estimate_tokens_from_chars(output_chars)),
        total_tokens: None,
        cache_creation_input_tokens: None,
        // wave-54 C3：估算值必须可辨识（UI 以 `≈` 呈现，不得冒充真值）。
        origin: Some(USAGE_ORIGIN_ESTIMATED_CHARS),
    })
}

pub(super) fn estimate_tokens_from_chars(char_count: usize) -> u64 {
    if char_count == 0 {
        0
    } else {
        u64::try_from(char_count.div_ceil(4)).unwrap_or(u64::MAX)
    }
}

pub(super) fn estimate_native_message_chars(message: &Value) -> usize {
    if let Some(content) = message.get("content").and_then(Value::as_str) {
        return content.chars().count();
    }

    if let Some(content) = message.get("content").and_then(Value::as_array) {
        return content.iter().map(estimate_native_content_chars).sum();
    }

    message.to_string().chars().count()
}

pub(super) fn estimate_native_content_chars(block: &Value) -> usize {
    if block.get("type").and_then(Value::as_str) == Some("image")
        || block.get("type").and_then(Value::as_str) == Some("image_url")
    {
        return 1024;
    }

    if let Some(text) = block.get("text").and_then(Value::as_str) {
        return text.chars().count();
    }

    if let Some(text) = block
        .get("text")
        .and_then(|value| value.get("value"))
        .and_then(Value::as_str)
    {
        return text.chars().count();
    }

    block.to_string().chars().count()
}

pub(super) fn render_input_messages(messages: &[ProviderMessage]) -> String {
    messages
        .iter()
        .enumerate()
        .map(|(index, message)| {
            format!(
                "[{}] {}\n{}",
                index,
                to_chat_role(&message.role),
                message.content.trim()
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

pub(super) fn render_native_messages(messages: &[Value]) -> String {
    messages
        .iter()
        .enumerate()
        .map(|(index, message)| {
            let role = message
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let content = match message.get("content") {
                Some(Value::String(text)) => text.trim().to_string(),
                Some(other) => {
                    serde_json::to_string_pretty(other).unwrap_or_else(|_| other.to_string())
                }
                None => message.to_string(),
            };
            format!("[{index}] {role}\n{content}")
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

pub(super) fn render_tool_definitions(tools: &[ToolDefinition]) -> String {
    if tools.is_empty() {
        return "none".to_string();
    }

    let contract_views = surface_contract_views(tools);

    contract_views
        .iter()
        .enumerate()
        .map(|(index, tool)| {
            format!(
                "[{}] {}\ndescription: {}\nschema:\n{}",
                index,
                tool.name,
                tool.description,
                serde_json::to_string_pretty(&tool.input_schema)
                    .unwrap_or_else(|_| tool.input_schema.to_string())
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

pub(super) fn derive_request_observation(request: &ProviderRequest) -> ProviderRequestObservation {
    if request.native_messages.is_empty() {
        derive_input_request_observation(&request.input)
    } else {
        derive_native_request_observation(&request.native_messages)
    }
}

pub(super) fn derive_input_request_observation(messages: &[ProviderMessage]) -> ProviderRequestObservation {
    if messages.is_empty() {
        return ProviderRequestObservation::default();
    }

    let stable_prefix_end = messages
        .iter()
        .enumerate()
        .take_while(|(index, message)| is_stable_input_prefix_message(*index, message))
        .count()
        .min(messages.len().saturating_sub(1));
    let volatile_input_start = messages
        .iter()
        .rposition(|message| matches!(message.role, ProviderRole::User))
        .unwrap_or(messages.len().saturating_sub(1));

    ProviderRequestObservation {
        stable_prefix_text: render_input_messages(&messages[..stable_prefix_end]),
        semi_stable_context_text: render_input_messages(
            &messages[stable_prefix_end..volatile_input_start],
        ),
        volatile_input_text: render_input_messages(&messages[volatile_input_start..]),
        prefix_mutation_reasons: Vec::new(),
        context_refresh_reason: None,
        instruction_scope_sources: Vec::new(),
        conversation_carry_mode: None,
        prompt_cache_key: None,
        structured_output: None,
    }
}

pub(super) fn derive_native_request_observation(messages: &[Value]) -> ProviderRequestObservation {
    if messages.is_empty() {
        return ProviderRequestObservation::default();
    }

    let stable_prefix_end = messages
        .iter()
        .enumerate()
        .take_while(|(index, message)| is_stable_native_prefix_message(*index, message))
        .count()
        .min(messages.len().saturating_sub(1));
    let volatile_input_start = messages
        .iter()
        .rposition(pony_protocol::tool_pruner::is_real_native_user_message)
        .unwrap_or_else(|| {
            messages
                .iter()
                .rposition(|message| message.get("role").and_then(Value::as_str) == Some("user"))
                .unwrap_or(messages.len().saturating_sub(1))
        });

    ProviderRequestObservation {
        stable_prefix_text: render_native_messages(&messages[..stable_prefix_end]),
        semi_stable_context_text: render_native_messages(
            &messages[stable_prefix_end..volatile_input_start],
        ),
        volatile_input_text: render_native_messages(&messages[volatile_input_start..]),
        prefix_mutation_reasons: Vec::new(),
        context_refresh_reason: None,
        instruction_scope_sources: Vec::new(),
        conversation_carry_mode: None,
        prompt_cache_key: None,
        structured_output: None,
    }
}

pub(super) fn is_stable_input_prefix_message(index: usize, message: &ProviderMessage) -> bool {
    match message.role {
        ProviderRole::System => index == 0 || !looks_like_dynamic_prefix_content(&message.content),
        ProviderRole::Developer => !looks_like_dynamic_prefix_content(&message.content),
        ProviderRole::User => false,
    }
}

pub(super) fn is_stable_native_prefix_message(index: usize, message: &Value) -> bool {
    if message.get("role").and_then(Value::as_str) != Some("system") {
        return false;
    }

    let Some(Value::String(content)) = message.get("content") else {
        return index == 0;
    };

    index == 0 || !looks_like_dynamic_prefix_content(content)
}

pub(super) fn looks_like_dynamic_prefix_content(content: &str) -> bool {
    if content.starts_with("Capability profile:") {
        return false;
    }
    if content.trim_start().starts_with("<system-reminder>") {
        return true;
    }

    let line_prefixes = [
        "Session label: graph=",
        "Environment:",
        "Client surface:",
        "Active model:",
        "Focus file:",
        "Active goal:",
        "Todos:",
        "Active background jobs:",
        "Plan mode ",
        "Available executable skills",
        "Time:",
        "[meter] ",
        "Notice: Workspace configuration",
        "[Session Memory Delta]",
    ];
    if content.lines().any(|line| {
        let trimmed = line.trim_start();
        line_prefixes.iter().any(|prefix| trimmed.starts_with(prefix))
    }) {
        return true;
    }

    [
        "Session summary:",
        "Run goal:",
        "Long-term memory status:",
        "Older context was truncated",
        "supportsImageInput=false for this model.",
        "This model is marked as image-capable.",
        "The user appears to reference image content",
    ]
    .iter()
    .any(|marker| content.contains(marker))
}

pub(super) fn provider_log(message: impl AsRef<str>) {
    pony_observability::otel::log::emit_diagnostic_line(&format!(
        "[pony-provider] {}",
        message.as_ref()
    ));
}

/// Stage3 P1–P5 协议/上游可观测前缀（error_code 注册表线码，String wire 兼容）。
/// P6 门禁：本文件内不新增 `lower.contains`/`to_ascii_lowercase`（分类仍走 retry 码表）。
// Stage3 协议/上游可观测包装器五件套：本任务(P1-P5)仅落符号，调用点由 task-7 接线，
// 故当前 crate 内未引用，临时 allow(dead_code) 通过 CI deny-warnings；task-7 接线后移除本标注。
pub const PROTOCOL_SSE_PARSE_CODE: &str = "protocol_sse_parse";
pub const PROTOCOL_TOOL_CALL_SCHEMA_CODE: &str = "protocol_tool_call_schema";
pub const PROTOCOL_MODEL_CATALOG_CODE: &str = "protocol_model_catalog";
pub const PROTOCOL_UNKNOWN_MODEL_CODE: &str = "protocol_unknown_model";
pub const PROTOCOL_REASONING_EFFORT_CODE: &str = "protocol_reasoning_effort";

/// Stage3 P2：SSE 失败可观测包装——code=protocol_sse_parse，
/// message 含原始错误 + endpoint/parsed_bytes/elapsed 证据。fallback 链不动
/// （调用方仍按 `Err(String)` 走原有 sync/stream 回退）。
pub fn protocol_sse_parse_error(
    detail: &str,
    endpoint: &str,
    parsed_bytes: usize,
    elapsed_ms: u64,
) -> String {
    format!(
        "{PROTOCOL_SSE_PARSE_CODE}: {detail}; endpoint={endpoint}; parsed_bytes={parsed_bytes}; elapsed={elapsed_ms}ms"
    )
}

/// Stage3 P3：tool_call schema 不匹配可观测包装——code=protocol_tool_call_schema。
/// 消灭静默 default `{}`：坏 JSON / 多调 / 空输出一律显式错误，由调用方走既有回退链。
pub fn protocol_tool_call_schema_error(detail: &str, evidence: &str) -> String {
    format!(
        "{}: {}; evidence={}",
        PROTOCOL_TOOL_CALL_SCHEMA_CODE,
        detail,
        preview_text(evidence, 400)
    )
}

/// Stage3 P4：model catalog 可观测包装——code=protocol_model_catalog。
pub fn protocol_model_catalog_error(detail: &str, evidence: &str) -> String {
    format!(
        "{}: {}; evidence={}",
        PROTOCOL_MODEL_CATALOG_CODE,
        detail,
        preview_text(evidence, 400)
    )
}

/// Stage3 P4：选择期未知模型可观测包装——code=protocol_unknown_model。
/// provider/ 内无选择期校验点（选择在 config 层），本函数为调用方预留构造器，
/// 不改变现有选择流程。
pub fn protocol_unknown_model_error(model: &str, known_count: usize) -> String {
    format!(
        "{}: 未知模型 `{}`（已知 {} 个候选）；evidence=model={}",
        PROTOCOL_UNKNOWN_MODEL_CODE,
        preview_text(model, 120),
        known_count,
        preview_text(model, 120)
    )
}

/// Stage3 P5：reasoning effort 冲突本地报错构造器——code=protocol_reasoning_effort。
pub fn protocol_reasoning_effort_error(detail: &str, evidence: &str) -> String {
    format!(
        "{}: {}; evidence={}",
        PROTOCOL_REASONING_EFFORT_CODE,
        detail,
        preview_text(evidence, 200)
    )
}

pub(super) fn provider_log_token_usage(context: &str, usage: &TokenUsage) {
    provider_log(format!(
        "usage:{} input={:?} cache_hit_input={:?} cache_hit_source={:?} reasoning={:?} output={:?} total={:?}",
        context,
        usage.input_tokens,
        usage.cache_hit_input_tokens,
        usage.cache_hit_source,
        usage.reasoning_tokens,
        usage.output_tokens,
        usage.total_tokens
    ));
}

pub(super) fn preview_text(text: &str, max_chars: usize) -> String {
    let normalized = text.replace('\n', "\\n");
    let count = normalized.chars().count();
    if count <= max_chars {
        normalized
    } else {
        let preview = normalized.chars().take(max_chars).collect::<String>();
        format!("{}...(+{} chars)", preview, count - max_chars)
    }
}

pub(super) fn preview_json(value: &Value, max_chars: usize) -> String {
    match serde_json::to_string(value) {
        Ok(text) => preview_text(&text, max_chars),
        Err(error) => format!("json-serialize-error: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::looks_like_dynamic_prefix_content;

    #[test]
    fn dynamic_prefix_classifier_matches_modern_reminders_and_avoids_bare_key_false_positives() {
        assert!(looks_like_dynamic_prefix_content("<system-reminder>\nTime: 2026-01-01\n</system-reminder>"));
        assert!(looks_like_dynamic_prefix_content("Environment: cwd=/repo"));
        assert!(looks_like_dynamic_prefix_content("Active model: gpt-5"));
        assert!(looks_like_dynamic_prefix_content("Session label: graph=g1 session=s1"));
        assert!(looks_like_dynamic_prefix_content("[Session Memory Delta]\n+ foo"));
        assert!(!looks_like_dynamic_prefix_content("Capability profile: tools enabled"));
        assert!(!looks_like_dynamic_prefix_content("Use graph=directed and session=isolated as CLI flags."));
    }
}
