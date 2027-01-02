use super::{
    push_str, turn_trace_name, AttrValue, LlmSpanInput, ToolSpanInput, TurnSpanInput,
    ATTR_AGENT_TOOL_DURATION_MS, ATTR_AGENT_TOOL_ERROR, ATTR_AGENT_TOOL_STATUS,
    ATTR_AGENT_TURN_FAILED_REASON, ATTR_AGENT_TURN_ID, ATTR_AGENT_TURN_PHASE,
    ATTR_AGENT_TURN_SEQUENCE, ATTR_GEN_AI_COMPLETION, ATTR_GEN_AI_OPERATION_NAME,
    ATTR_GEN_AI_PROMPT, ATTR_GEN_AI_PROVIDER_NAME, ATTR_GEN_AI_REQUEST_MODEL, ATTR_GEN_AI_SYSTEM,
    ATTR_GEN_AI_TOOL_CALL_ID, ATTR_GEN_AI_TOOL_NAME, ATTR_GEN_AI_USAGE_CACHED_INPUT_TOKENS,
    ATTR_GEN_AI_USAGE_INPUT_TOKENS, ATTR_GEN_AI_USAGE_OUTPUT_TOKENS,
    ATTR_GEN_AI_USAGE_REASONING_TOKENS, ATTR_LANGFUSE_OBSERVATION_INPUT,
    ATTR_LANGFUSE_OBSERVATION_MODEL_NAME, ATTR_LANGFUSE_OBSERVATION_OUTPUT,
    ATTR_LANGFUSE_OBSERVATION_TYPE, ATTR_LANGFUSE_SESSION_ID, ATTR_LANGFUSE_TRACE_NAME,
    ATTR_LANGFUSE_USER_ID, ATTR_LLM_CONTEXT_PREFIX_MUTATION_REASONS,
    ATTR_LLM_CONTEXT_PROMPT_CACHE_KEY_PRESENT, ATTR_LLM_CONTEXT_STABLE_PREFIX_HASH,
    ATTR_LLM_REQUEST_MESSAGES, ATTR_LLM_REQUEST_MODE,
    ATTR_LLM_REQUEST_SYSTEM_PREFIX, ATTR_LLM_REQUEST_TRANSPORT, ENV_CAPTURE_LLM_PAYLOADS,
    ENV_CAPTURE_TOOL_PAYLOADS, LLM_PAYLOAD_PREVIEW_LIMIT_BYTES, OBSERVATION_TYPE_TOOL,
    OPERATION_AGENT_TURN, TOOL_PAYLOAD_PREVIEW_LIMIT_BYTES, TOOL_PAYLOAD_TRUNCATION_MARKER,
};

/// turn 属性映射（纯函数，无网络、无全局态）。
///
/// 调用方：`TurnScope::new` 的 span 属性填充，以及单测直接断言属性全集。
/// 语义：按 [`ATTR_LANGFUSE_SESSION_ID`] / [`ATTR_LANGFUSE_TRACE_NAME`] /
/// [`ATTR_GEN_AI_OPERATION_NAME`]（[`OPERATION_AGENT_TURN`]）/ [`ATTR_AGENT_TURN_ID`] /
/// [`ATTR_AGENT_TURN_SEQUENCE`] / [`ATTR_AGENT_TURN_PHASE`] 输出，`user_id` 非空时
/// 才输出 [`ATTR_LANGFUSE_USER_ID`]；**缺失值不输出键**（禁止空串占位）。
pub fn turn_span_attributes(input: &TurnSpanInput) -> Vec<(String, AttrValue)> {
    let mut attributes: Vec<(String, AttrValue)> = Vec::with_capacity(7);

    push_str(&mut attributes, ATTR_LANGFUSE_SESSION_ID, &input.session_id);
    // wave-53 C5 v2：trace 名可读且可区分 —— `pony-agent#turn-<sequence>`（turn_id 为空）/
    // `pony-agent#turn-<sequence>@<turn_id 尾 6 字符>`（turn_id 非空）。
    // 修订缘由：两个运行时入口（turn_sync / turn_stream）均硬传 `sequence = 0`，纯序号命名会让
    // 所有 turn 同名；尾码让「按名检索」重新可用。
    // `langfuse.session.id` / `agent.turn.id` / `agent.turn.sequence` 语义零变更。
    let trace_name = turn_trace_name(input.sequence, &input.turn_id);
    push_str(&mut attributes, ATTR_LANGFUSE_TRACE_NAME, &trace_name);
    push_str(
        &mut attributes,
        ATTR_GEN_AI_OPERATION_NAME,
        OPERATION_AGENT_TURN,
    );
    push_str(&mut attributes, ATTR_AGENT_TURN_ID, &input.turn_id);
    attributes.push((
        ATTR_AGENT_TURN_SEQUENCE.to_string(),
        AttrValue::I64(i64::try_from(input.sequence).unwrap_or(i64::MAX)),
    ));
    push_str(&mut attributes, ATTR_AGENT_TURN_PHASE, &input.phase);
    if let Some(user_id) = input.user_id.as_deref() {
        push_str(&mut attributes, ATTR_LANGFUSE_USER_ID, user_id);
    }
    // P0-3：失败原因**只能追加在最后**（既有键序与取值逐字不变）。
    if let Some(reason) = turn_failed_reason_value(input.failed_reason.as_deref()) {
        push_str(&mut attributes, ATTR_AGENT_TURN_FAILED_REASON, &reason);
    }

    // P0-1：用户输入 Prompt 与最终输出 Response 预览（双轨输出：OTel + Langfuse）。
    if capture_llm_payloads_enabled() {
        if let Some(prompt) = input.prompt_preview.as_deref() {
            push_llm_payload_preview(
                &mut attributes,
                ATTR_GEN_AI_PROMPT,
                ATTR_LANGFUSE_OBSERVATION_INPUT,
                prompt,
            );
        }
        if let Some(response) = input.response_preview.as_deref() {
            push_llm_payload_preview(
                &mut attributes,
                ATTR_GEN_AI_COMPLETION,
                ATTR_LANGFUSE_OBSERVATION_OUTPUT,
                response,
            );
        }
    }

    attributes
}

/// P0-3：失败原因 → 属性值的**单一映射**（`turn_span_attributes` 与 `TurnTraceGuard::drop` 共用，
/// 禁止两处各写一份文案/脱敏口径）。
///
/// `None` / 全空白（trim 后为空）⇒ `None`（不写键）；否则返回 `sanitize` 后的文本。
pub(super) fn turn_failed_reason_value(reason: Option<&str>) -> Option<String> {
    let reason = reason.map(str::trim).filter(|text| !text.is_empty())?;
    let sanitized = crate::ponysentry::sanitize(reason);
    Some(truncate_tool_payload_preview(&sanitized))
}

/// 工具错误属性值单一映射：先脱敏再按 `TOOL_PAYLOAD_PREVIEW_LIMIT_BYTES` 做 UTF-8 安全截断。
pub(super) fn tool_error_value(error: &str) -> Option<String> {
    let error = error.trim();
    if error.is_empty() {
        return None;
    }
    let sanitized = crate::ponysentry::sanitize(error);
    Some(truncate_tool_payload_preview(&sanitized))
}

/// 协议标签 → `gen_ai.system` 枚举值（wave-53 C3）。
///
/// 冻结契约：`openai*` → `openai`；`anthropic*` → `anthropic`；`gemini*` / `google*` → `google`；
/// 其余 → `generic`。入参本身也过映射（幂等：`"openai"` → `"openai"`），因此调用点二次映射
/// 不会漂移。大小写不敏感（`PonyLlm` → `generic`）。
pub fn gen_ai_system_enum(protocol_label: &str) -> &'static str {
    let normalized = protocol_label.trim().to_ascii_lowercase();
    if normalized.starts_with("openai") {
        "openai"
    } else if normalized.starts_with("anthropic") {
        "anthropic"
    } else if normalized.starts_with("gemini") || normalized.starts_with("google") {
        "google"
    } else {
        "generic"
    }
}

/// LLM 属性映射（纯函数，无网络、无全局态）。
///
/// 调用方：LLM 子 span 的属性填充与单测断言。
/// 语义：恒输出 [`ATTR_GEN_AI_SYSTEM`] 与 [`ATTR_GEN_AI_OPERATION_NAME`]；
/// `model` 非空时同时输出 [`ATTR_GEN_AI_REQUEST_MODEL`] 与
/// [`ATTR_LANGFUSE_OBSERVATION_MODEL_NAME`]（同值双写）；token 字段各自非空才输出。
///
/// wave-53 C3：`gen_ai.system` 走 [`gen_ai_system_enum`] 枚举映射（协议标签不直接上 wire）；
/// 本入口无展示名通道 ⇒ **不输出** [`ATTR_GEN_AI_PROVIDER_NAME`]（等价于传 `None` 委托）。
pub fn llm_span_attributes(input: &LlmSpanInput) -> Vec<(String, AttrValue)> {
    llm_span_attributes_with_provider(input, None)
}

/// 带供应商展示名的 LLM 属性映射（wave-53 C3 附加式 API）。
///
/// 冻结契约：`gen_ai.system = gen_ai_system_enum(input.provider_kind)`（入参也过映射，保证幂等）；
/// `provider_name` 非空 ⇒ 追加 [`ATTR_GEN_AI_PROVIDER_NAME`]（展示名，如 `PonyLlm`）；其余键与
/// [`llm_span_attributes`] 完全一致。旧函数等价于传 `None` 委托本函数。
pub fn llm_span_attributes_with_provider(
    input: &LlmSpanInput,
    provider_name: Option<&str>,
) -> Vec<(String, AttrValue)> {
    let mut attributes: Vec<(String, AttrValue)> = Vec::with_capacity(7);

    push_str(
        &mut attributes,
        ATTR_GEN_AI_SYSTEM,
        gen_ai_system_enum(&input.provider_kind),
    );
    if let Some(model) = input.model.as_deref() {
        push_str(&mut attributes, ATTR_GEN_AI_REQUEST_MODEL, model);
        push_str(
            &mut attributes,
            ATTR_LANGFUSE_OBSERVATION_MODEL_NAME,
            model,
        );
    }
    if let Some(input_tokens) = input.input_tokens {
        attributes.push((
            ATTR_GEN_AI_USAGE_INPUT_TOKENS.to_string(),
            AttrValue::I64(i64::try_from(input_tokens).unwrap_or(i64::MAX)),
        ));
    }
    if let Some(output_tokens) = input.output_tokens {
        attributes.push((
            ATTR_GEN_AI_USAGE_OUTPUT_TOKENS.to_string(),
            AttrValue::I64(i64::try_from(output_tokens).unwrap_or(i64::MAX)),
        ));
    }
    push_str(
        &mut attributes,
        ATTR_GEN_AI_OPERATION_NAME,
        &input.operation,
    );
    // 展示名通道：空串/全空白等价于缺失（禁止空串占位）。
    if let Some(provider_name) = provider_name.filter(|name| !name.trim().is_empty()) {
        push_str(&mut attributes, ATTR_GEN_AI_PROVIDER_NAME, provider_name);
    }

    // P0-1：LLM 请求 Prompt 与 Completion 预览（双轨输出：OTel + Langfuse）。
    if capture_llm_payloads_enabled() {
        if let Some(prompt) = input.prompt_preview.as_deref() {
            push_llm_payload_preview(
                &mut attributes,
                ATTR_GEN_AI_PROMPT,
                ATTR_LANGFUSE_OBSERVATION_INPUT,
                prompt,
            );
        }
        if let Some(completion) = input.completion_preview.as_deref() {
            push_llm_payload_preview(
                &mut attributes,
                ATTR_GEN_AI_COMPLETION,
                ATTR_LANGFUSE_OBSERVATION_OUTPUT,
                completion,
            );
        }
    }

    attributes
}

/// 「细分用量」属性映射（纯函数，无网络、无全局态；wave-51 C3 契约桩）。
///
/// 调用方：`LlmSpanGuard::record_usage_details`（`llm.chat` 子 span）与根 `agent.turn`
/// 聚合路径**共用同一份**映射 ⇒ 键名/取值/出现条件只在一处定义，禁止两条口径漂移。
/// 语义：有值才输出（`None` ⇒ 不输出该键）；`Some(0)` 是有效取值、必须输出 0；
/// 值为 `i64`，`u64 -> i64` **安全饱和**（超出 `i64::MAX` 钳到 `i64::MAX`，禁止 `as` 直转成负数）。
/// 输出键：[`ATTR_GEN_AI_USAGE_REASONING_TOKENS`]、[`ATTR_GEN_AI_USAGE_CACHED_INPUT_TOKENS`]。
///
/// 实现（wave-51 C3）：只对有值的键产出条目；`Some(0)` 是有效采集结果（产出 `I64(0)`）；
/// `u64 -> i64` 走 `saturating_token_count`（超出 `i64::MAX` 钳到 `i64::MAX`，绝不出现负值）。
pub fn llm_usage_detail_attributes(
    reasoning_tokens: Option<u64>,
    cached_input_tokens: Option<u64>,
) -> Vec<(String, AttrValue)> {
    let mut attributes: Vec<(String, AttrValue)> = Vec::with_capacity(2);
    if let Some(reasoning_tokens) = reasoning_tokens {
        attributes.push((
            ATTR_GEN_AI_USAGE_REASONING_TOKENS.to_string(),
            AttrValue::I64(saturating_token_count(reasoning_tokens)),
        ));
    }
    if let Some(cached_input_tokens) = cached_input_tokens {
        attributes.push((
            ATTR_GEN_AI_USAGE_CACHED_INPUT_TOKENS.to_string(),
            AttrValue::I64(saturating_token_count(cached_input_tokens)),
        ));
    }
    attributes
}

/// `llm.chat` 请求形状属性映射（纯函数，无网络、无全局态）。
///
/// 调用方：`LlmSpanGuard::record_request_shape`（落 span）与单测断言（同一出口）。
/// 四键同生同灭：调用方必须给出真实的消息条数、前缀判定与传输方式，
/// 禁止用 `false` / `buffered` 占位「未知」。
#[expect(clippy::fn_params_excessive_bools, reason = "request shape flags")]
pub fn llm_request_shape_attributes(
    mode: &'static str,
    messages: usize,
    has_system_prefix: bool,
    transport: &'static str,
) -> Vec<(String, AttrValue)> {
    vec![
        (
            ATTR_LLM_REQUEST_MODE.to_string(),
            AttrValue::Str(mode.to_string()),
        ),
        (
            ATTR_LLM_REQUEST_MESSAGES.to_string(),
            AttrValue::I64(saturating_token_count(u64::try_from(messages).unwrap_or(u64::MAX))),
        ),
        (
            ATTR_LLM_REQUEST_SYSTEM_PREFIX.to_string(),
            AttrValue::Bool(has_system_prefix),
        ),
        (
            ATTR_LLM_REQUEST_TRANSPORT.to_string(),
            AttrValue::Str(transport.to_string()),
        ),
    ]
}

/// `llm.chat` 缓存前缀诊断属性映射（纯函数，无网络、无全局态，避开 `gen_ai.usage.*`）。
///
/// 独立于 [`llm_request_shape_attributes`]，不改变既有请求形状四键的索引顺序：
/// - [`ATTR_LLM_CONTEXT_PROMPT_CACHE_KEY_PRESENT`] 恒输出（Bool）；
/// - [`ATTR_LLM_CONTEXT_STABLE_PREFIX_HASH`] 仅在非空时输出（16 位小写 hex，非 PII）；
/// - [`ATTR_LLM_CONTEXT_PREFIX_MUTATION_REASONS`] 仅在非空时输出（逗号拼接枚举名）。
#[expect(clippy::fn_params_excessive_bools, reason = "explicit prompt_cache_key_present flag")]
pub fn llm_cache_prefix_attributes(
    stable_prefix_hash: Option<&str>,
    prefix_mutation_reasons: Option<&str>,
    prompt_cache_key_present: bool,
) -> Vec<(String, AttrValue)> {
    let mut attributes = Vec::with_capacity(3);
    attributes.push((
        ATTR_LLM_CONTEXT_PROMPT_CACHE_KEY_PRESENT.to_string(),
        AttrValue::Bool(prompt_cache_key_present),
    ));
    if let Some(hash) = stable_prefix_hash.map(str::trim).filter(|s| !s.is_empty()) {
        attributes.push((
            ATTR_LLM_CONTEXT_STABLE_PREFIX_HASH.to_string(),
            AttrValue::Str(hash.to_string()),
        ));
    }
    if let Some(reasons) = prefix_mutation_reasons
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        attributes.push((
            ATTR_LLM_CONTEXT_PREFIX_MUTATION_REASONS.to_string(),
            AttrValue::Str(reasons.to_string()),
        ));
    }
    attributes
}

/// `u64 -> i64` 安全饱和（契约 PA51-C3-T3）：超出 `i64::MAX` 钳到 `i64::MAX`。
///
/// 为什么不能用 `as`：`value as i64` 对 `u64::MAX` 会产生 **-1**，把用量写成负数会污染
/// Langfuse 成本/用量聚合与阈值判定。
pub(super) fn saturating_token_count(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// 工具属性映射（纯函数，无网络、无全局态）。
///
/// 调用方：工具子 span 的属性填充与单测断言。
/// 语义：恒输出 [`ATTR_GEN_AI_TOOL_NAME`]、[`ATTR_LANGFUSE_OBSERVATION_TYPE`]
/// （[`OBSERVATION_TYPE_TOOL`]）、[`ATTR_AGENT_TOOL_STATUS`]；`duration_ms` 与
/// `error` 各自非空才输出。
pub fn tool_span_attributes(input: &ToolSpanInput) -> Vec<(String, AttrValue)> {
    let mut attributes: Vec<(String, AttrValue)> = Vec::with_capacity(5);

    push_str(&mut attributes, ATTR_GEN_AI_TOOL_NAME, &input.tool_name);
    push_str(
        &mut attributes,
        ATTR_LANGFUSE_OBSERVATION_TYPE,
        OBSERVATION_TYPE_TOOL,
    );
    push_str(&mut attributes, ATTR_AGENT_TOOL_STATUS, &input.status);
    if let Some(duration_ms) = input.duration_ms {
        attributes.push((
            ATTR_AGENT_TOOL_DURATION_MS.to_string(),
            AttrValue::I64(i64::try_from(duration_ms).unwrap_or(i64::MAX)),
        ));
    }
    if let Some(err) = input.error.as_deref().and_then(tool_error_value) {
        attributes.push((ATTR_AGENT_TOOL_ERROR.to_string(), AttrValue::Str(err)));
    }

    // P0-1：入参/结果预览（默认开启采集）。`None` ⇒ 不写键；非 None ⇒ 走统一的
    // 「脱敏 → UTF-8 安全截断 → push_str（再脱敏一次，幂等）」链路。
    if capture_tool_payloads_enabled() {
        if let Some(args) = input.args_preview.as_deref() {
            push_tool_payload_preview(
                &mut attributes,
                ATTR_LANGFUSE_OBSERVATION_INPUT,
                args,
            );
        }
        if let Some(result) = input.result_preview.as_deref() {
            push_tool_payload_preview(
                &mut attributes,
                ATTR_LANGFUSE_OBSERVATION_OUTPUT,
                result,
            );
        }
    }

    attributes
}

/// P0-1：LLM / Turn span payload 采集开关判定（默认开启 = opt-out）。
///
/// env 缺失 ⇒ `true`；`1`/`true`/`on`/`yes` ⇒ `true`；`0`/`false`/`off`/`no` ⇒ `false`；
/// 未识别值 ⇒ 回落默认 `true` 并 warn（避免「开关拼错却静默生效」）。
pub fn capture_llm_payloads_enabled() -> bool {
    let Ok(value) = std::env::var(ENV_CAPTURE_LLM_PAYLOADS) else {
        return true;
    };
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => true,
        "0" | "false" | "off" | "no" => false,
        _ => {
            static WARN_ONCE: std::sync::Once = std::sync::Once::new();
            WARN_ONCE.call_once(|| {
                eprintln!(
                    "[otel] unrecognized {ENV_CAPTURE_LLM_PAYLOADS}={value:?}; falling back to default (llm payload capture enabled)"
                );
            });
            true
        }
    }
}

/// P0-1：LLM / Turn payload 统一脱敏 + 4KB UTF-8 安全截断；空或纯空白 ⇒ `None`。
pub(super) fn sanitize_and_truncate_llm_payload(raw: &str) -> Option<String> {
    if raw.trim().is_empty() {
        return None;
    }
    let sanitized = crate::ponysentry::sanitize(raw);
    let truncated = truncate_llm_payload_preview(&sanitized);
    if truncated.trim().is_empty() {
        None
    } else {
        Some(truncated)
    }
}

/// P0-1：双轨写出 LLM / Turn payload 预览属性（OTel GenAI 语义轨与 Langfuse 语义轨）。
///
/// 顺序固定为「先脱敏、再截断、最后 `push_str`」：
/// 1. 先脱敏 ⇒ 截断不会把凭据切成「前缀残缺但仍可识别」的碎片留在属性里；
/// 2. 再截断到 [`LLM_PAYLOAD_PREVIEW_LIMIT_BYTES`]（4096 字节，**含**截断标记），保证属性长度有硬上界；
/// 3. `push_str` 内部还会再脱敏一次 —— 对已脱敏文本是**幂等**的。
pub(super) fn push_llm_payload_preview(
    attributes: &mut Vec<(String, AttrValue)>,
    otel_key: &str,
    langfuse_key: &str,
    raw: &str,
) {
    let Some(truncated) = sanitize_and_truncate_llm_payload(raw) else {
        return;
    };
    push_str(attributes, otel_key, &truncated);
    push_str(attributes, langfuse_key, &truncated);
}

/// P0-1：按 **char 边界**把 LLM / Turn 预览截到 [`LLM_PAYLOAD_PREVIEW_LIMIT_BYTES`] 以内，并追加截断标记。
///
/// 不切出非法 UTF-8：从「预算末尾」向前回退到最近的 `is_char_boundary` 位置。
/// 未超限的文本原样返回（不追加标记）。
pub(super) fn truncate_llm_payload_preview(text: &str) -> String {
    if text.len() <= LLM_PAYLOAD_PREVIEW_LIMIT_BYTES {
        return text.to_string();
    }
    let budget = LLM_PAYLOAD_PREVIEW_LIMIT_BYTES.saturating_sub(TOOL_PAYLOAD_TRUNCATION_MARKER.len());
    let mut end = budget.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut truncated = String::with_capacity(end + TOOL_PAYLOAD_TRUNCATION_MARKER.len());
    truncated.push_str(&text[..end]);
    truncated.push_str(TOOL_PAYLOAD_TRUNCATION_MARKER);
    truncated
}

/// P0-1：工具 span payload 采集开关判定（默认开启 = opt-out）。
///
/// env 缺失 ⇒ `true`；`1`/`true`/`on`/`yes` ⇒ `true`；`0`/`false`/`off`/`no` ⇒ `false`；
/// 未识别值 ⇒ 回落默认 `true` 并 warn（避免「开关拼错却静默生效」）。
pub(super) fn capture_tool_payloads_enabled() -> bool {
    let Ok(value) = std::env::var(ENV_CAPTURE_TOOL_PAYLOADS) else {
        return true;
    };
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => true,
        "0" | "false" | "off" | "no" => false,
        _ => {
            static WARN_ONCE: std::sync::Once = std::sync::Once::new();
            WARN_ONCE.call_once(|| {
                eprintln!(
                    "[otel] unrecognized {ENV_CAPTURE_TOOL_PAYLOADS}={value:?}; falling back to default (tool payload capture enabled)"
                );
            });
            true
        }
    }
}

/// P0-1：写出一个 payload 预览属性。
///
/// 顺序固定为「先脱敏、再首尾截断、直接落属性」：
/// 1. 先过 [`crate::ponysentry::sanitize`] 脱敏 ⇒ 截断不会把裸凭据切成残缺碎片留在属性里；
/// 2. 再按 [`TOOL_PAYLOAD_PREVIEW_LIMIT_BYTES`] 做首尾截断（**含**中置截断标记），保证属性长度有硬上界；
/// 3. 不再经 `push_str` 二次脱敏 ⇒ 避免 `RE_KEY_VALUE_SECRET`（`[^"]+` 可跨换行）在敏感 JSON 键值对
///    恰好跨中置截断标记时吞掉 `…[truncated]` 与尾部内容，同时也避免把已截断的占位符重新展开顶破 2KB 上限。
pub(super) fn push_tool_payload_preview(
    attributes: &mut Vec<(String, AttrValue)>,
    key: &str,
    raw: &str,
) {
    if raw.is_empty() {
        return;
    }
    let sanitized = crate::ponysentry::sanitize(raw);
    let truncated = truncate_tool_payload_preview(&sanitized);
    attributes.push((key.to_string(), AttrValue::Str(truncated)));
}

/// P0-1：按 **char 边界**把工具预览截到 [`TOOL_PAYLOAD_PREVIEW_LIMIT_BYTES`] 以内，
/// 采用首尾均衡保留（50% 头部 + 截断标记 + 50% 尾部），确保命令退出码、最终健康状态
/// 与尾部错误堆栈不会因头部日志过长而被截丢。
///
/// 不切出非法 UTF-8：头部向前回退到 `is_char_boundary`，尾部向后推进到 `is_char_boundary`。
/// 未超限的文本原样返回（不追加标记）。
pub(super) fn truncate_tool_payload_preview(text: &str) -> String {
    if text.len() <= TOOL_PAYLOAD_PREVIEW_LIMIT_BYTES {
        return text.to_string();
    }
    let marker = format!("\n{TOOL_PAYLOAD_TRUNCATION_MARKER}\n");
    if TOOL_PAYLOAD_PREVIEW_LIMIT_BYTES <= marker.len() {
        let mut end = TOOL_PAYLOAD_PREVIEW_LIMIT_BYTES.min(text.len());
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        return text[..end].to_string();
    }
    let budget = TOOL_PAYLOAD_PREVIEW_LIMIT_BYTES - marker.len();
    let head_budget = budget.div_ceil(2);
    let tail_budget = budget - head_budget;

    let mut head_end = head_budget.min(text.len());
    while head_end > 0 && !text.is_char_boundary(head_end) {
        head_end -= 1;
    }

    let mut tail_start = text.len().saturating_sub(tail_budget);
    while tail_start < text.len() && !text.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    tail_start = tail_start.max(head_end);

    let mut truncated =
        String::with_capacity(head_end + marker.len() + (text.len() - tail_start));
    truncated.push_str(&text[..head_end]);
    truncated.push_str(&marker);
    truncated.push_str(&text[tail_start..]);
    truncated
}


/// 带模型侧 tool call id 的工具属性映射（wave-53 C6 附加式 API）。
///
/// 冻结契约：`call_id` 非空 ⇒ 追加 [`ATTR_GEN_AI_TOOL_CALL_ID`]；`None`/空串 ⇒ **不输出该键**；
/// 其余键与 [`tool_span_attributes`] 完全一致。旧函数等价于传 `None`。
pub fn tool_span_attributes_with_call_id(
    input: &ToolSpanInput,
    call_id: Option<&str>,
) -> Vec<(String, AttrValue)> {
    let mut attributes = tool_span_attributes(input);
    if let Some(call_id) = call_id.filter(|value| !value.trim().is_empty()) {
        push_str(&mut attributes, ATTR_GEN_AI_TOOL_CALL_ID, call_id);
    }
    attributes
}

// ---------------------------------------------------------------- W3C Trace Context 契约辅助与空桩
