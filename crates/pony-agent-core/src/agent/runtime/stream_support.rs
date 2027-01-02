use super::{ProviderResponse, ToolCall, TurnEventSink, emit_stream_event_with_step, Value, NormalizedToolDirective, runtime_log, preview_text, provider_native_assistant_message_with_reasoning_value, provider_native_assistant_message_with_reasoning, provider_native_assistant_tool_call_message_with_reasoning_value, provider_native_assistant_tool_call_message, Path, emit_stream_event, ProviderRequestKind, TokenUsage, ProviderLatencyKind, BuildContextObservation, ProviderCallRetryMeta, ProviderCallCacheRecord, token_usage_parts, merge_fallback_reason, ProviderManager, TurnToolActivity, Map, ToolResult, PendingControlRequest, PendingControlRequestState, PendingControlRequestKind};

use std::collections::BTreeMap;

pub(super) const STREAM_REASONING_BATCH_CHARS: usize = 96;

/// 本 hop 之后是否还有调用：单值字段是「还有调用」的总开关（恢复路径会把它清空），
/// 复数位给出整批（D3b 起 OpenAI 流式入口全量上报；测试替身只填单值时回落单批）。
/// 从 `turn_stream.rs::handle_stream_tool_turn` 外移（该函数已顶到规模基线）。
pub(super) fn drain_next_tool_calls(response: &mut ProviderResponse) -> Vec<ToolCall> {
    match response.tool_call.take() {
        Some(single) => {
            let mut calls = std::mem::take(&mut response.tool_calls);
            if calls.is_empty() {
                calls.push(single);
            }
            calls
        }
        None => Vec::new(),
    }
}

/// F3（I2）：followup 收尾把 pending 的 delta 帧**无视合并窗口**一次发完。
///
/// 语义契约：允许合并，禁止丢最终帧——收尾点若因窗口未到而丢帧，前端会少最后一段正文。
/// 从 `turn_stream.rs::handle_stream_tool_turn` 外移（该函数已顶到规模基线）。
#[expect(clippy::needless_pass_by_value, reason = "保持既有参数值传递签名以维持跨模块与调用点兼容")]
pub(super) fn flush_tail_delta_frames<S: TurnEventSink>(
    sink: &S,
    coalescer: &std::cell::RefCell<StreamDeltaCoalescer>,
    delta_turn_id: &str,
    session_id: Option<String>,
    followup_step: u32,
    now_ms: u64,
) {
    let tail_batch = coalescer.borrow_mut().flush(now_ms);
    if let Some(batch) = tail_batch {
        for frame in batch.into_frames().into_iter().flatten() {
            emit_stream_event_with_step(
                sink,
                "turn:delta",
                delta_turn_id.to_string(),
                "delta",
                Some("calling_model"),
                frame.text,
                frame.reasoning,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                frame.latency_ms,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                session_id.clone(),
                Some(followup_step),
                None,
            );
        }
    }
}


/// 工具参数别名归一（P1-2，真实 trace 实证 9 次无谓失败）。
///
/// 背景：job 系列工具的 JSON Schema 声明 camelCase（`jobId` / `timeoutMs`），而 Rust 侧
/// serde 结构体字段是 snake_case。模型两种拼法都试过，于是分别被 schema 预检
/// （`unexpected argument job_id`）与 serde 解析（`missing field job_id`）拒绝，来回振荡。
///
/// 修法：进入 schema 预检之前，把 snake_case 别名改写成 schema 口径；仅在目标键**缺席**时
/// 改写（已按 schema 写的一律不动）。serde 侧另有 alias 兜底，host/direct 调用同样吃得住。
pub(super) fn canonicalize_tool_argument_aliases(tool_call: &mut ToolCall) {
    use crate::agent::tools::{TOOL_JOB_KILL, TOOL_JOB_OUTPUT, TOOL_JOB_START};
    const ALIASES: &[(&str, &[(&str, &str)])] = &[
        (
            TOOL_JOB_OUTPUT,
            &[("job_id", "jobId"), ("timeout_ms", "timeoutMs")],
        ),
        (TOOL_JOB_KILL, &[("job_id", "jobId")]),
        (TOOL_JOB_START, &[("timeout_ms", "timeoutMs")]),
    ];
    let Some(entries) = ALIASES
        .iter()
        .find(|(tool, _)| tool_call.name.as_str() == *tool)
        .map(|(_, entries)| *entries)
    else {
        return;
    };
    let Some(arguments) = tool_call.arguments.as_object_mut() else {
        return;
    };
    for (snake, camel) in entries {
        if arguments.contains_key(*camel) {
            continue;
        }
        if let Some(value) = arguments.remove(*snake) {
            arguments.insert((*camel).to_string(), value);
        }
    }
}

pub(super) fn normalize_tool_directive(
    mut tool_call: ToolCall,
    assistant_message: Option<Value>,
    output_text: &str,
    reasoning_content: Option<&str>,
    reasoning_content_value: Option<&Value>,
) -> Result<NormalizedToolDirective, String> {
    canonicalize_tool_argument_aliases(&mut tool_call);
    if !tool_call.name.trim().is_empty() {
        return Ok(NormalizedToolDirective {
            tool_call: Some(tool_call),
            assistant_message,
            output_text: output_text.to_string(),
        });
    }

    // 诊断：name 为空时，将完整的 assistant_message 原始数据和 tool_call 字段全部打印出来，
    // 用于排查 provider 返回的原始响应结构。
    if let Some(ref raw_msg) = assistant_message {
        runtime_log(format!(
            "turn:tool-call-empty-name call_id={:?} arguments={} raw_assistant_message={}",
            tool_call.call_id,
            tool_call.arguments,
            preview_text(&raw_msg.to_string(), 800),
        ));
    } else {
        runtime_log(format!(
            "turn:tool-call-empty-name call_id={:?} arguments={} raw_assistant_message=none",
            tool_call.call_id, tool_call.arguments,
        ));
    }

    // 兜底：name 为空且 arguments 也是空对象（上游空洞 tool call，如
    // PonyLlm/fledge-alpha-free 回 name="" arguments={}）时，直接丢弃该调用、
    // 本轮按纯文本继续，而不是整轮 failed。非空参数仍走原有修复/报错路径。
    if is_empty_tool_arguments(&tool_call.arguments) {
        runtime_log(format!(
            "turn:tool-call-empty-dropped call_id={:?} output_chars={}",
            tool_call.call_id,
            output_text.chars().count(),
        ));
        let dropped_message = match reasoning_content_value {
            Some(raw_reasoning) => provider_native_assistant_message_with_reasoning_value(
                &fallback_output_text(output_text),
                Some(raw_reasoning),
            ),
            None => provider_native_assistant_message_with_reasoning(
                &fallback_output_text(output_text),
                reasoning_content,
            ),
        };
        return Ok(NormalizedToolDirective {
            tool_call: None,
            assistant_message: Some(dropped_message),
            output_text: fallback_output_text(output_text),
        });
    }

    let repaired_name = infer_tool_name_from_arguments(&tool_call.arguments).ok_or_else(|| {
        format!(
            "provider 返回了缺少工具名的 tool call，且当前无法根据参数自动修复；arguments={}",
            preview_text(&tool_call.arguments.to_string(), 200)
        )
    })?;
    runtime_log(format!(
        "turn:tool-call-repaired repaired_name={} args={}",
        repaired_name, tool_call.arguments
    ));
    tool_call.name = repaired_name;

    let rebuilt_message = match reasoning_content_value {
        Some(raw_reasoning) => provider_native_assistant_tool_call_message_with_reasoning_value(
            non_empty_text(output_text),
            Some(raw_reasoning),
            &tool_call,
        ),
        None => provider_native_assistant_tool_call_message(
            non_empty_text(output_text),
            reasoning_content,
            &tool_call,
        ),
    };

    Ok(NormalizedToolDirective {
        assistant_message: Some(rebuilt_message),
        tool_call: Some(tool_call),
        output_text: output_text.to_string(),
    })
}

pub(super) fn is_empty_tool_arguments(arguments: &Value) -> bool {
    match arguments {
        Value::Null => true,
        Value::Object(map) => map.is_empty(),
        Value::String(raw) => {
            let trimmed = raw.trim();
            trimmed.is_empty() || trimmed == "{}" || trimmed == "null"
        }
        _ => false,
    }
}

fn fallback_output_text(output_text: &str) -> String {
    if output_text.trim().is_empty() {
        "已忽略上游返回的空工具调用（缺少工具名且无参数），请基于当前上下文继续作答或重试工具调用。".to_string()
    } else {
        output_text.to_string()
    }
}

pub(super) fn infer_tool_name_from_arguments(arguments: &Value) -> Option<String> {
    let object = arguments.as_object()?;

    // Plan 类型：参数包含 calls 数组（用于批量并行执行子调用）
    if object
        .get("calls")
        .and_then(Value::as_array)
        .is_some_and(|calls| !calls.is_empty())
    {
        return Some("BatchExecute".to_string());
    }

    let path = object
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let has_query = object.contains_key("query");
    let has_limit = object.contains_key("limit");
    let has_line_count = object.contains_key("lineCount");
    let has_start_line = object.contains_key("startLine");

    if object
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .is_some()
    {
        return Some("echo_input".to_string());
    }

    let path = path?;
    // PA-100：gather 信号（query/lineCount）优先于 startLine 判定——F1 之后
    // `{path, query, startLine}` 是合法的 gather 搜索+翻页组合；若仍先命中
    // startLine→segment，segment 的 schema 无 query 且 additionalProperties:false，
    // 会换一个门复现 invalid_arguments。纯 `{path, startLine}` 分页仍路由到 segment。
    if has_query || has_line_count {
        return Some("workspace_gather_context".to_string());
    }
    if has_start_line {
        return Some("workspace_read_file_segment".to_string());
    }
    if has_limit {
        if looks_like_file_path(path) {
            return Some("workspace_read_file".to_string());
        }
        return Some("workspace_list_files".to_string());
    }
    if looks_like_file_path(path) {
        return Some("workspace_read_file".to_string());
    }

    Some("workspace_path_info".to_string())
}

pub(super) fn looks_like_file_path(path: &str) -> bool {
    Path::new(path).extension().is_some()
}

pub(super) fn non_empty_text(text: &str) -> Option<&str> {
    if text.trim().is_empty() {
        None
    } else {
        Some(text)
    }
}

pub(super) fn emit_lightweight_delta(
    sink: &impl TurnEventSink,
    turn_id: &str,
    text: Option<String>,
    reasoning_content: Option<String>,
    first_token_latency_ms: Option<u64>,
    session_id: Option<String>,
) {
    emit_stream_event(
        sink,
        "turn:delta",
        turn_id.to_string(),
        "delta",
        Some("calling_model"),
        text,
        reasoning_content,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        first_token_latency_ms,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        session_id,
    );
}

#[expect(clippy::too_many_arguments, reason = "explicit parameter list preserves stable internal/public call-site contract")]
pub(super) fn build_provider_call_cache_record(
    request_kind: ProviderRequestKind,
    provider_source: Option<&str>,
    provider_mode: Option<&str>,
    protocol_label: Option<&str>,
    // per-call 归因：本次调用**上游 wire 上真实发出的** provider 侧 model id。
    //
    // 口径：非换手调用与 `request.model` / `provider.model()` 一致；failover 换手时
    // `failover_decide_with_tools` 会将 `hop_request.model` 重写为候选 provider 自身的
    // `candidate.model` 并通过 `ProviderDecision.served_model` 回传，调用点优先取 `served_model`。
    // 未知时传 `None`（键缺席），禁止空串占位。
    provider_model: Option<&str>,
    token_usage: Option<&TokenUsage>,
    first_token_latency_ms: Option<u64>,
    turn_duration_ms: Option<u64>,
    latency_kind: ProviderLatencyKind,
    build_context_observation: Option<&BuildContextObservation>,
    // wave-acp-delegate C5.1：本次 call 的**重试观测**（`attempts` / `failed_attempt_ms` /
    // `prelude_ms` 三键的唯一赋值入口）。调用点必须把 `take_pure_call_window` 返回的
    // **账本**带到这里，不能只留 `.duration_ms`——否则重试事实在中途被丢掉（C5.1 红相根因）。
    retry: ProviderCallRetryMeta,
) -> ProviderCallCacheRecord {
    let (input_tokens, cache_hit_input_tokens, reasoning_tokens, output_tokens, total_tokens) =
        token_usage_parts(token_usage);
    let cache_hit_source = token_usage.and_then(|usage| usage.cache_hit_source.clone());
    assert!(!(cache_hit_input_tokens.is_some() && cache_hit_source.is_none()),
            "cache hit tokens require provider usage source; request_kind={request_kind:?} provider_source={provider_source:?} provider_mode={provider_mode:?} cache_hit_input_tokens={cache_hit_input_tokens:?}"
        );

    ProviderCallCacheRecord {
        // B139：非 2xx 才有值（键缺席即「本次调用没失败」），取走即清空。
        upstream_status: crate::agent::telemetry::take_upstream_status(),
        request_kind,
        provider_source: provider_source.map(str::to_string),
        provider_mode: provider_mode.map(str::to_string),
        input_tokens,
        cache_hit_input_tokens,
        cache_hit_source,
        cache_miss_input_tokens: derive_cache_miss_input_tokens(token_usage),
        reasoning_tokens,
        output_tokens,
        total_tokens,
        first_token_latency_ms,
        turn_duration_ms,
        // wave-54 C3：usage 来源随记录透传（`None` ⇒ 未知，不得冒充真值）。
        usage_origin: token_usage.and_then(|usage| usage.origin).map(str::to_string),
        // wave-54 C4：上下文输入按协议归一（anthropic ⇒ input + cache_read）。
        context_input_tokens: context_input_tokens_for(protocol_label, token_usage),
        latency_kind,
        prefix_mutation_reasons: build_context_observation
            .map(|observation| observation.prefix_mutation_reasons.clone())
            .unwrap_or_default(),
        // wave-acp-delegate C5.1：重试元数据（additive）。口径由 `ProviderCallRetryMeta`
        // 单点裁定：`attempts` 恒 Some(≥1)；另两键仅真发生失败重试时 Some(>0)。
        attempts: retry.attempts,
        failed_attempt_ms: retry.failed_attempt_ms,
        prelude_ms: retry.prelude_ms,
        provider_model: normalize_provider_model(provider_model),
    }
}

/// per-call 归因的落值守卫：空白 ⇒ `None`（键缺席 = 未知）。
///
/// 契约 C5 明确「禁止空串占位」：空串在 wire 上是一个**看起来有值**的假真值，
/// 下游 `provider_facts` / trace 归因会把它当已知模型渲染成空模型名。
/// 调用点传的是 `provider.model()`，配置缺 model 时它就是空串——在这里单点收敛，
/// 比要求 6 个调用点各自判空更难漏。
fn normalize_provider_model(provider_model: Option<&str>) -> Option<String> {
    provider_model
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(str::to_string)
}

/// wave-54 C4：上下文输入口径（协议归一）。
///
/// `protocol_label` 以 `anthropic` 开头 ⇒ `input + cache_read`（anthropic 的 `input`
/// 不含缓存命中）；其余协议 ⇒ `input`（上游已含缓存命中）。缺 input ⇒ `None`
/// （UI 回退到上下文解析路径，禁止 0 占位）。
pub(crate) fn context_input_tokens_for(
    protocol_label: Option<&str>,
    token_usage: Option<&TokenUsage>,
) -> Option<u64> {
    let usage = token_usage?;
    let input_tokens = usage.input_tokens?;
    let anthropic = protocol_label
        .is_some_and(|label| label.starts_with("anthropic"));
    if anthropic {
        // anthropic：`input` 既不含 cache_read 也不含 cache_creation ⇒ 三者相加。
        Some(
            input_tokens
                .saturating_add(usage.cache_hit_input_tokens.unwrap_or(0))
                .saturating_add(usage.cache_creation_input_tokens.unwrap_or(0)),
        )
    } else {
        // 其余协议：`input` 已含缓存命中（semconv 口径）。
        Some(input_tokens)
    }
}

/// wave-54 C3：合并累积 usage 的来源标记——`provider` 真值优先于估算值；
/// 两者一致则保持，均缺失 ⇒ `None`（未知）。
pub(super) fn merge_usage_origin(
    left: Option<&'static str>,
    right: Option<&'static str>,
) -> Option<&'static str> {
    use crate::agent::provider::{USAGE_ORIGIN_ESTIMATED_CHARS, USAGE_ORIGIN_PROVIDER};
    // wave-54 C3（L3 收口）：与 `TurnTraceRecord::derive_usage_provenance_from_calls`
    // 及前端同一口径 —— **任一** `estimated_chars` ⇒ 合并结果 `estimated_chars`
    // （只要掺了估算值，整轮数字就必须可辨识）；全 `provider` ⇒ `provider`；
    // 其余（含未知 `None`）⇒ `None`，不臆造。
    let any_estimated = matches!(left, Some(USAGE_ORIGIN_ESTIMATED_CHARS))
        || matches!(right, Some(USAGE_ORIGIN_ESTIMATED_CHARS));
    if any_estimated {
        return Some(USAGE_ORIGIN_ESTIMATED_CHARS);
    }
    let all_provider = (left.is_none() || left == Some(USAGE_ORIGIN_PROVIDER))
        && (right.is_none() || right == Some(USAGE_ORIGIN_PROVIDER))
        && (left == Some(USAGE_ORIGIN_PROVIDER) || right == Some(USAGE_ORIGIN_PROVIDER));
    if all_provider {
        Some(USAGE_ORIGIN_PROVIDER)
    } else {
        None
    }
}

pub(super) fn derive_cache_miss_input_tokens(token_usage: Option<&TokenUsage>) -> Option<u64> {
    let usage = token_usage?;
    let input_tokens = usage.input_tokens?;
    let cache_hit_input_tokens = usage.cache_hit_input_tokens?;
    Some(input_tokens.saturating_sub(cache_hit_input_tokens))
}

/// 把一次 follow-up 响应的 usage / fallback 归并进轮级累加器。
///
/// 与内联的 `merge_token_usage` + `merge_fallback_reason` 两段**逐字等价**
/// （同一顺序、同一借用形态），供 `turn_sync` 的多条恢复分支共用。
pub(super) fn merge_response_usage_into_accumulators(
    accumulated_usage: Option<TokenUsage>,
    accumulated_fallback_reason: Option<String>,
    response: &ProviderResponse,
) -> (Option<TokenUsage>, Option<String>) {
    let usage = merge_token_usage(accumulated_usage, response.token_usage.as_ref());
    let fallback_reason =
        merge_fallback_reason(accumulated_fallback_reason, response.fallback_reason.clone());
    (usage, fallback_reason)
}

/// 同步（buffered）follow-up 的 per-call 记录装配并追加进 `records`。
///
/// 与内联 `records.push(build_provider_call_cache_record(...))` **逐字等价**：
/// 固定 `ProviderRequestKind::ToolFollowup` / `ProviderLatencyKind::BufferedResponse`，
/// 无首包观测（`first_token_latency_ms = None`）。
///
/// wave-acp-delegate C5.1：入参收 `PureCallWindow` 而不是裸 `duration_ms`——账本（window）
/// 必须随记录一路带到结算点，只留耗时会把「重试事实」丢掉。
pub(super) fn push_buffered_followup_call_record(
    records: &mut Vec<ProviderCallCacheRecord>,
    provider: &ProviderManager,
    response: &ProviderResponse,
    pure_call_window: &crate::agent::retry::PureCallWindow,
    context_observation: &BuildContextObservation,
) {
    records.push(build_provider_call_cache_record(
        ProviderRequestKind::ToolFollowup,
        Some(response.provider_source.as_str()),
        Some(response.provider_mode.as_str()),
        // wave-54 C4：协议归一上下文输入口径（anthropic ⇒ input + cache_read）。
        Some(provider.protocol_label()),
        // per-call 归因：本次 followup 调用真实使用的模型。
        Some(provider.model()),
        response.token_usage.as_ref(),
        None,
        Some(pure_call_window.duration_ms),
        ProviderLatencyKind::BufferedResponse,
        Some(context_observation),
        ProviderCallRetryMeta::from_window(pure_call_window.window.as_ref()),
    ));
}

pub(super) fn merge_token_usage(
    existing: Option<TokenUsage>,
    next: Option<&TokenUsage>,
) -> Option<TokenUsage> {
    match (existing, next) {
        (Some(existing), Some(next)) => Some(TokenUsage {
            input_tokens: add_optional_u64(existing.input_tokens, next.input_tokens),
            cache_hit_input_tokens: add_optional_u64(
                existing.cache_hit_input_tokens,
                next.cache_hit_input_tokens,
            ),
            cache_hit_source: merge_cache_hit_source(
                existing.cache_hit_source,
                next.cache_hit_source.clone(),
            ),
            reasoning_tokens: add_optional_u64(existing.reasoning_tokens, next.reasoning_tokens),
            output_tokens: add_optional_u64(existing.output_tokens, next.output_tokens),
            total_tokens: add_optional_u64(existing.total_tokens, next.total_tokens),
            origin: merge_usage_origin(existing.origin, next.origin),
            cache_creation_input_tokens: add_optional_u64(
                existing.cache_creation_input_tokens,
                next.cache_creation_input_tokens,
            ),
        }),
        (Some(existing), None) => Some(existing),
        (None, Some(next)) => Some(next.clone()),
        (None, None) => None,
    }
}

pub(super) fn merge_cache_hit_source(
    left: Option<String>,
    right: Option<String>,
) -> Option<String> {
    match (left, right) {
        (Some(left), Some(right)) if left == right => Some(left),
        (Some(left), Some(right)) => Some(format!("{left}+{right}")),
        (Some(left), None) => Some(left),
        (None, Some(right)) => Some(right),
        (None, None) => None,
    }
}

pub(super) fn add_optional_u64(left: Option<u64>, right: Option<u64>) -> Option<u64> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.saturating_add(right)),
        (Some(left), None) => Some(left),
        (None, Some(right)) => Some(right),
        (None, None) => None,
    }
}

pub(super) fn running_tool_activities_with_history(
    completed: &[TurnToolActivity],
    running: Vec<TurnToolActivity>,
) -> Vec<TurnToolActivity> {
    let mut combined = completed.to_vec();
    combined.extend(running);
    combined
}

#[derive(Default)]
pub(super) struct StreamReasoningBatcher {
    pub(super) buffer: String,
    emitted_first: bool,
}

pub(super) fn canonicalize_tool_argument_value(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(canonicalize_tool_argument_value)
                .collect::<Vec<_>>(),
        ),
        Value::Object(map) => {
            let mut normalized = Map::new();
            let mut keys = map.keys().cloned().collect::<Vec<_>>();
            keys.sort();
            for key in keys {
                // `description` 是系统提示要求模型在每次工具调用时附上的自由文本说明，
                // 措辞每次可能不同；它不属于任何工具 schema 的正式参数，若参与签名，
                // 模型只要换一种措辞就能绕过同一 turn 内的重复调用检测，导致重复检索。
                if key == "description" {
                    continue;
                }
                if let Some(entry) = map.get(&key) {
                    normalized.insert(key, canonicalize_tool_argument_value(entry));
                }
            }
            Value::Object(normalized)
        }
        _ => value.clone(),
    }
}

/// Run 类工具名（契约 P0-1）：只有这些工具的 `timeout` 失败才做指纹归一化。
fn is_run_class_tool_name(name: &str) -> bool {
    matches!(
        name,
        "Run" | "workspace_run_command" | "workspace.run_command"
    )
}

/// Parse a leading `NAME=value` assignment, returning the remainder after the value.
/// `NAME` must be a POSIX shell identifier; the value may be bare or double-quoted.
fn strip_inline_env_assignment(input: &str) -> Option<&str> {
    let eq = input.find('=')?;
    let name = &input[..eq];
    if name.is_empty()
        || !name.chars().enumerate().all(|(index, ch)| {
            ch == '_' || ch.is_ascii_alphabetic() || (index > 0 && ch.is_ascii_digit())
        })
    {
        return None;
    }
    let after_eq = &input[eq + 1..];
    if let Some(quoted) = after_eq.strip_prefix('"') {
        let end = quoted.find('"')?;
        return Some(&quoted[end + 1..]);
    }
    let end = after_eq
        .find(|ch: char| ch.is_whitespace() || ch == '&')
        .unwrap_or(after_eq.len());
    if end == 0 {
        return None;
    }
    Some(&after_eq[end..])
}

/// Strip one leading inline environment-assignment prefix: POSIX `NAME=value ` or Windows
/// `set NAME=value&&` / `set NAME=value &&` (case-insensitive). Returns the remainder.
fn strip_one_inline_env_prefix(input: &str) -> Option<&str> {
    if input
        .get(..4)
        .is_some_and(|head| head.eq_ignore_ascii_case("set "))
    {
        if let Some(after_value) = strip_inline_env_assignment(&input[4..]) {
            if let Some(rest) = after_value.trim_start().strip_prefix("&&") {
                let rest = rest.trim_start();
                if !rest.is_empty() {
                    return Some(rest);
                }
            }
        }
    }
    let after_value = strip_inline_env_assignment(input)?;
    let rest = after_value.strip_prefix(|ch: char| ch.is_whitespace())?;
    if rest.trim().is_empty() {
        return None;
    }
    Some(rest)
}

/// Repeatedly strip leading inline environment-assignment prefixes (契约 P0-1 归一化规则 b),
/// so that retries of the same core command share one fingerprint. Returns the trimmed core
/// command; it may be empty when the whole command consists of prefixes.
fn strip_leading_inline_env_prefixes(command: &str) -> &str {
    let mut rest = command.trim();
    while let Some(next) = strip_one_inline_env_prefix(rest) {
        rest = next.trim();
    }
    rest
}

/// Run 类工具 `timeout` 失败的参数指纹：删除 `timeoutMs`，并把 `command` 归一化为核心命令。
fn normalize_run_timeout_argument_value(value: &Value) -> Value {
    let mut normalized = canonicalize_tool_argument_value(value);
    if let Value::Object(map) = &mut normalized {
        // 契约 v8（B015）：`timeoutMs` 不再整体删除，而是按 2 的幂**分桶**后写回同名键。
        //
        // 语义：延长超时 = 换新策略（落进更大的桶 ⇒ 指纹改变），因此「同一命令 + 明显更长的超时」
        // 不会再被既有 timeout 指纹吞掉；但同一量级内的抖动（120s vs 121s）仍归一到同一桶，
        // 避免模型靠微调毫秒数绕过指纹。真正的防重试风暴由「同工具连续失败 4 次」闸兜底
        // ——那道闸**不看参数**，故分桶不会放宽它。
        //
        // bucket = floor(log2(ms))，写回 `1u64 << bucket`；`timeoutMs` 缺失/非 u64 时与既有行为
        // 一致：不写该键（归化结果里不出现）。
        match value.get("timeoutMs").and_then(Value::as_u64) {
            Some(ms) => {
                // `ilog2(0)` 未定义：0 与 1 同归 0 号桶（1ms），避免下溢 panic
                // （真实生效值由 `resolve_run_timeout_ms` 夹紧到 ≥1）。
                let bucket = if ms == 0 { 0 } else { ms.ilog2() };
                map.insert("timeoutMs".to_string(), Value::from(1u64 << bucket));
            }
            None => {
                map.remove("timeoutMs");
            }
        }
        if let Some(Value::String(command)) = map.get("command") {
            let stripped = strip_leading_inline_env_prefixes(command);
            if !stripped.is_empty() {
                map.insert("command".to_string(), Value::String(stripped.to_string()));
            }
        }
    }
    normalized
}

pub(super) fn tool_call_signature(tool_call: &ToolCall) -> String {
    let normalized = canonicalize_tool_argument_value(&tool_call.arguments);
    format!(
        "{}:{}",
        tool_call.name,
        serde_json::to_string(&normalized).unwrap_or_else(|_| "{}".to_string())
    )
}

fn json_error_is_control_outcome_pending(err: &Value) -> bool {
    err.get("code")
        .or_else(|| err.get("kind"))
        .and_then(Value::as_str)
        == Some("control_outcome_pending")
}

fn composite_has_control_outcome_pending_child(parsed: &Value) -> bool {
    parsed
        .get("results")
        .and_then(Value::as_array)
        .is_some_and(|results| {
            results.iter().any(|entry| {
                entry
                    .get("error")
                    .is_some_and(json_error_is_control_outcome_pending)
                    || entry
                        .get("output")
                        .and_then(|o| o.get("error"))
                        .is_some_and(json_error_is_control_outcome_pending)
            })
        })
}

/// Detect a `control_outcome_pending` legacy tool result: the governed executor surfaces a
/// pending control outcome as `status == "error"` with a structured `error.code` or `error.kind`
/// equal to `"control_outcome_pending"` (design.md Decision 5), including composite batch children.
/// Such a result is never provider-consumable and must pause the run instead of being fed back as
/// an ordinary tool error.
pub(super) fn tool_result_control_outcome_pending(tool_result: &ToolResult) -> bool {
    let Ok(parsed) = serde_json::from_str::<Value>(&tool_result.output) else {
        return false;
    };
    (tool_result.status == "error"
        && parsed
            .get("error")
            .is_some_and(json_error_is_control_outcome_pending))
        || composite_has_control_outcome_pending_child(&parsed)
}

/// Extract the consecutive-failure signal for a tool result:
/// `(tool name, argument fingerprint, error code)`.
/// `ok`/`partial` results, aborted executions, and pending control outcomes (`Ask` waits) never
/// count as failures, so they reset the consecutive counter.
/// Using the argument fingerprint ensures that trying different arguments (e.g. `pnpm test` then `pnpm build`)
/// does not trigger a false-positive consecutive failure loop break.
pub fn tool_failure_signal(
    tool_call: &ToolCall,
    tool_result: &ToolResult,
) -> Option<(String, String, String)> {
    if tool_result_control_outcome_pending(tool_result) {
        return None;
    }
    let Ok(parsed) = serde_json::from_str::<Value>(&tool_result.output) else {
        return None;
    };
    // 契约 B010（CT-B010-1）：Run 到期 promote 成后台作业后，结果是 `status="ok"` 且**没有**
    // `error.code=timeout` —— 若不在这里补一条 timeout 类信号，连续失败熔断、超时指纹归一、
    // 非幂等盲重试防护会同时失去输入。判定口径只看载荷根级事实：`timedOut == true`。
    // 指纹与 error 路径**共用同一归一化面**（Run 类工具去掉/归一 timeoutMs），保证
    // 「同命令同超时稳定、不同命令可区分」。
    if tool_result.status == "ok" {
        if parsed.get("timedOut").and_then(Value::as_bool) != Some(true) {
            return None;
        }
        let normalized_args = if is_run_class_tool_name(&tool_call.name) {
            normalize_run_timeout_argument_value(&tool_call.arguments)
        } else {
            canonicalize_tool_argument_value(&tool_call.arguments)
        };
        return Some((
            tool_call.name.clone(),
            normalized_args.to_string(),
            "timeout".to_string(),
        ));
    }
    if tool_result.status != "error" {
        return None;
    }
    let error = parsed.get("error")?;
    let code = error
        .get("kind")
        .or_else(|| error.get("code"))
        .and_then(Value::as_str)?;
    let normalized_args = if code == "timeout" && is_run_class_tool_name(&tool_call.name) {
        normalize_run_timeout_argument_value(&tool_call.arguments)
    } else {
        canonicalize_tool_argument_value(&tool_call.arguments)
    };
    let arg_fingerprint = normalized_args.to_string();
    Some((tool_call.name.clone(), arg_fingerprint, code.to_string()))
}

/// Tracks how many consecutive failures share the same `(tool name, argument fingerprint, error code)` signal.
/// A success, an unclassifiable result, or a different signal resets the run.
#[derive(Clone, Debug, Default)]
struct BatchFailureAcc {
    tool: Option<String>,
    max_severity: Option<super::failure_gate::FailureSeverity>,
    had_success: bool,
    had_exempt: bool,
    last_error_code: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub(super) struct ConsecutiveFailureTracker {
    pub(super) signal: Option<(String, String, String)>,
    pub(super) count: usize,
    /// 工具级连续失败：只看工具名，忽略入参与错误码（P1-3 第二道闸）。
    pub(super) tool_name: Option<String>,
    pub(super) tool_count: usize,
    /// 当前连续失败序列的严重级别模式（一旦混入阻塞类错误即单调锁存为 `Blocking`）。
    streak_mode: super::failure_gate::StreakMode,
    /// 当前连续失败序列的最近一次错误码。
    last_error_code: Option<String>,
    /// 批边界累计器：`Some` 表示正在执行一批工具调用，在 `finish_batch()` 一次性提交。
    batch: Option<BatchFailureAcc>,
}

/// 单轮（per-turn）连续空命中搜索软护栏：当 `workspace_search_text` / `workspace_glob_files`
/// （及其模型面别名 `Search` / `Glob`）在同一 turn 内连续返回 `matchCount == 0` 达到阈值时，
/// 在工具结果 JSON 中附加非阻塞的 `emptySearchGuard` 提示，不阻断工具执行、不修改全局系统提示词，
/// 保持多 Agent / Bot 无值守自动化的连续性；一旦命中非空结果或切到其它工具即重置计数。
#[derive(Clone, Debug, Default)]
pub(super) struct ConsecutiveEmptySearchGuard {
    consecutive_empty: usize,
}

impl ConsecutiveEmptySearchGuard {
    pub(super) const THRESHOLD: usize = 2;

    pub(super) fn new() -> Self {
        Self {
            consecutive_empty: 0,
        }
    }

    pub(super) fn observe_and_annotate(
        &mut self,
        tool_call: &ToolCall,
        tool_result: &mut ToolResult,
    ) {
        let is_search_tool = matches!(
            tool_call.name.as_str(),
            "Search" | "Glob" | "workspace_search_text" | "workspace_glob_files"
        ) || matches!(
            tool_result.tool_name.as_str(),
            "Search" | "Glob" | "workspace_search_text" | "workspace_glob_files"
        );

        if !is_search_tool {
            if tool_result.status == "ok" {
                self.consecutive_empty = 0;
            }
            return;
        }

        if tool_result.status != "ok" {
            return;
        }

        let Ok(mut payload) = serde_json::from_str::<Value>(&tool_result.output) else {
            return;
        };
        let Some(match_count) = payload.get("matchCount").and_then(Value::as_u64) else {
            return;
        };

        if match_count > 0 {
            self.consecutive_empty = 0;
            return;
        }

        self.consecutive_empty += 1;
        if self.consecutive_empty >= Self::THRESHOLD {
            if let Some(obj) = payload.as_object_mut() {
                obj.insert(
                    "emptySearchGuard".to_string(),
                    serde_json::json!({
                        "consecutiveEmptyCount": self.consecutive_empty,
                        "hint": "Recent searches returned 0 matches. Consider checking workspace structure (e.g. List) or, if the requested target does not exist in this workspace, state that clearly instead of continuing empty searches."
                    }),
                );
                if let Ok(updated) = serde_json::to_string(&payload) {
                    tool_result.output = updated;
                }
            }
        }
    }
}

/// 同一 turn 内的「同签名执行次数」计数器（契约矩阵 C2）：把既有的 `BTreeSet` 判重升级为
/// 计数判重，使同一工具 + 同一归一化参数可以**有限次**执行，而不是第 2 次即被拒。
///
/// 关键不变量：
/// - **闸点只读、执行点才记账**：`is_exhausted` / `occurrence_count` 纯读，`record_executed`
///   是唯一记账点；被闸拦下的调用不得记账，否则恢复式收尾后的重试会被自己推高计数。
/// - **不预置首批计数**：turn 起始一律用 `new()` 建空计数。若按首批调用预置（note 最初的
///   `from_batch`），预置 1 次 + 执行点再记 1 次构成双重计数，默认 limit=2 时第 2 次即熔断。
/// - **写类成功只清空其它签名计数、保留自身**：`record_executed(.., changed_world = true)` 时，
///   若该工具确实改变了世界，则证明模型已推进任务，其它签名的历史计数不再代表打转；自身计数
///   必须保留，否则「同一读法反复写同一处」会被自己清空而无限放行。
#[derive(Default, Clone, Debug)]
pub(super) struct SameSignatureTracker {
    pub(super) counts: BTreeMap<String, usize>,
}

impl SameSignatureTracker {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// 只读：该签名在本 turn 内已执行成功放行的次数。
    pub(super) fn occurrence_count(&self, signature: &str) -> usize {
        self.counts.get(signature).copied().unwrap_or(0)
    }

    /// 只读闸点：`count >= limit` 即视为耗尽（不记账、不改状态）。
    pub(super) fn is_exhausted(&self, signature: &str, limit: usize) -> bool {
        self.occurrence_count(signature) >= limit
    }

    /// 仅清除单个签名的历史计数（用于观测类工具取得真实进展时重置其自身打转计数，不伤及其它签名）。
    pub(super) fn clear_signature(&mut self, signature: &str) {
        self.counts.remove(signature);
    }

    /// 唯一记账点：仅在工具调用真正被放行执行时调用。
    /// `changed_world` = 本次执行是否改变了世界（见 `tool_execution_changed_world`）。
    #[expect(clippy::fn_params_excessive_bools, reason = "保持既有显式布尔开关参数签名以维持调用契约")]
    pub(super) fn record_executed(&mut self, signature: String, changed_world: bool) {
        // 写类成功 ⇒ 任务已被推进，其它签名的历史计数不再代表「打转」，整体清空；
        // 但**保留自身**（`retain` 只留 `signature`），否则「反复写同一处」会自我清空而无限放行。
        if changed_world {
            self.counts.retain(|key, _| key == &signature);
        }
        *self.counts.entry(signature).or_insert(0) += 1;
    }
}

fn drain_inbox_result_has_messages(output: &str) -> bool {
    let Ok(parsed) = serde_json::from_str::<Value>(output) else {
        return false;
    };
    parsed
        .get("result")
        .and_then(|result| result.get("messages"))
        .and_then(Value::as_array)
        .is_some_and(|messages| !messages.is_empty())
}

fn list_agents_result_had_wait_progress(output: &str) -> bool {
    let Ok(parsed) = serde_json::from_str::<Value>(output) else {
        return false;
    };
    let Some(wait) = parsed.get("wait").and_then(Value::as_object) else {
        return false;
    };
    let timed_out = wait
        .get("timed_out")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let no_progress = wait
        .get("no_progress")
        .is_some_and(|value| !value.is_null());
    !timed_out && !no_progress
}

fn team_mutation_result_changed_world(canonical: &str, output: &str) -> bool {
    use pony_protocol::tool_contract::{TOOL_INTERRUPT_AGENT, TOOL_SEND_MESSAGE};

    let Ok(parsed) = serde_json::from_str::<Value>(output) else {
        // 兼容单元测试里未构造 JSON 的简写桩返回（`status` 已排除 error/aborted/cancelled）。
        return true;
    };
    if parsed.get("ok").and_then(Value::as_bool) == Some(false) {
        return false;
    }
    if canonical == TOOL_SEND_MESSAGE
        && parsed.pointer("/result/delivery_state").and_then(Value::as_str) == Some("deduplicated")
    {
        return false;
    }
    if canonical == TOOL_INTERRUPT_AGENT {
        if let Some(result) = parsed.get("result").and_then(Value::as_object) {
            if let (Some(prev), Some(next)) =
                (result.get("previous_status"), result.get("new_status"))
            {
                if prev == next {
                    return false;
                }
            }
        }
    }
    true
}

/// 判定一次工具执行是否「改变了世界」（成功推进任务，清空其它签名计数的输入事实）。
///
/// 语义（AMEND-2 + Team 扩展）：`tool_result.status ∉ {"error", "aborted", "cancelled"}` **且**
/// 属于以下之一：
/// 1. `ToolKind::Write`（文件写工具）；
/// 2. 改变团队状态的编排写工具（`spawn_teammate` / `send_message` / `interrupt_agent` / `team_task_create` / `team_task_update`，排除 `ok: false`、去重命中或无状态边沿变更的 `interrupt_agent`）；
/// 3. `drain_inbox` 且实际消费到了非空消息（`result.messages` 非空）。
///
/// 失败/中止/取消、只读/搜索/执行类（含 `Execute` 下的 `Run` / `Job*`）一律视为未改变世界。
pub(super) fn tool_execution_changed_world(tool_call: &ToolCall, tool_result: &ToolResult) -> bool {
    use crate::agent::tools::{tool_kind_for_name, ToolKind};
    use pony_protocol::tool_contract::{
        canonical_tool_name, TOOL_DRAIN_INBOX, TOOL_INTERRUPT_AGENT, TOOL_SEND_MESSAGE,
        TOOL_SPAWN_TEAMMATE, TOOL_TEAM_TASK_CREATE, TOOL_TEAM_TASK_UPDATE,
        TOOL_UPDATE_TEAMMATE_SCOPE,
    };

    if matches!(
        tool_result.status.as_str(),
        "error" | "aborted" | "cancelled"
    ) {
        return false;
    }
    if matches!(tool_kind_for_name(&tool_call.name), ToolKind::Write) {
        return true;
    }
    let canonical = canonical_tool_name(&tool_call.name).unwrap_or(tool_call.name.as_str());
    match canonical {
        TOOL_SPAWN_TEAMMATE
        | TOOL_SEND_MESSAGE
        | TOOL_INTERRUPT_AGENT
        | TOOL_UPDATE_TEAMMATE_SCOPE
        | TOOL_TEAM_TASK_CREATE
        | TOOL_TEAM_TASK_UPDATE => team_mutation_result_changed_world(canonical, &tool_result.output),
        TOOL_DRAIN_INBOX => drain_inbox_result_has_messages(&tool_result.output),
        _ => false,
    }
}

/// 判定观测/消费类团队工具的本次调用是否应计入同签名重复次数：
/// - `drain_inbox` 收到非空消息时代表真实消费了新交付 → 不计入打转次数；空信箱或失败仍计数（防空刷死循环）。
/// - `list_agents` 带 `wait_ms` 等到了真实团队边沿进展（`timed_out == false && no_progress.is_none()`）→ 不计入打转次数；纯轮询/无进展/超时仍计数。
/// - 其它全部工具照常计数。
pub(super) fn should_count_same_signature_execution(
    tool_call: &ToolCall,
    tool_result: &ToolResult,
) -> bool {
    use pony_protocol::tool_contract::{canonical_tool_name, TOOL_DRAIN_INBOX, TOOL_LIST_AGENTS};

    if matches!(
        tool_result.status.as_str(),
        "error" | "aborted" | "cancelled"
    ) {
        return true;
    }
    let canonical = canonical_tool_name(&tool_call.name).unwrap_or(tool_call.name.as_str());
    match canonical {
        TOOL_DRAIN_INBOX => !drain_inbox_result_has_messages(&tool_result.output),
        TOOL_LIST_AGENTS => !list_agents_result_had_wait_progress(&tool_result.output),
        _ => true,
    }
}

/// 统一同签名执行记账入口（`turn_stream` 与 `turn_sync` 对称调用）。
pub(super) fn record_tool_execution_for_same_signature(
    tracker: &mut SameSignatureTracker,
    tool_call: &ToolCall,
    tool_result: &ToolResult,
) {
    let signature = tool_call_signature(tool_call);
    let changed_world = tool_execution_changed_world(tool_call, tool_result);
    if should_count_same_signature_execution(tool_call, tool_result) {
        tracker.record_executed(signature, changed_world);
    } else if changed_world {
        tracker.counts.clear();
    } else {
        tracker.clear_signature(&signature);
    }
}

/// DSH 借鉴（`repeat-tool-reminder`）：非阻断软提醒阈值。
/// 当同签名调用达到软提醒阈值（2、3、5、8 或已触达本轮同签名上限）时，向本次工具输出追加
/// `<system_reminder>` 引导模型调整参数或进入汇总，避免长程运行中毫无预警地撞上硬熔断墙。
pub(super) fn build_repeat_tool_soft_reminder(
    tool_name: &str,
    occurrences: usize,
    limit: usize,
) -> Option<String> {
    if occurrences < 2 || limit == 0 {
        return None;
    }
    let at_milestone = matches!(occurrences, 2 | 3 | 5 | 8);
    let at_limit = occurrences >= limit;
    if !at_milestone && !at_limit {
        return None;
    }
    if at_limit {
        Some(format!(
            "You have now called `{tool_name}` with identical arguments {occurrences} times (limit: {limit}). Repeating the exact same call again will trigger a loop guard and force turn wrap-up. Change parameters, inspect different evidence, or synthesize your answer now."
        ))
    } else {
        Some(format!(
            "You have called `{tool_name}` with identical arguments {occurrences} times in this turn. Avoid repeating identical calls without new state changes; adjust arguments or move to the next step."
        ))
    }
}

/// 在同签名记账之后按需向 `tool_result.output` 注入非阻断重复调用软提醒。
/// - 跳过已产生状态变更（`changed_world == true`）的写入调用；
/// - 若 `tool_result.output` 为 JSON 对象，注入 `repeat_tool_reminder` 字段保真 JSON 结构；
///   仅对纯文本输出追加 `<system_reminder>` 尾注。
pub(super) fn annotate_repeat_tool_soft_reminder(
    tracker: &SameSignatureTracker,
    tool_call: &ToolCall,
    tool_result: &mut ToolResult,
    limit: usize,
) {
    if !should_count_same_signature_execution(tool_call, tool_result)
        || tool_execution_changed_world(tool_call, tool_result)
    {
        return;
    }
    let signature = tool_call_signature(tool_call);
    let occurrences = tracker.occurrence_count(&signature);
    let Some(reminder) = build_repeat_tool_soft_reminder(&tool_call.name, occurrences, limit) else {
        return;
    };
    if let Ok(mut parsed) = serde_json::from_str::<serde_json::Value>(&tool_result.output) {
        if let Some(obj) = parsed.as_object_mut() {
            obj.insert(
                "repeat_tool_reminder".to_string(),
                serde_json::Value::String(reminder.clone()),
            );
            if let Ok(serialized) = serde_json::to_string(&parsed) {
                tool_result.output = serialized;
                return;
            }
        }
    }
    tool_result.output.push_str("\n\n<system_reminder>");
    tool_result.output.push_str(&reminder);
    tool_result.output.push_str("</system_reminder>");
}

/// Match the dispatcher's persisted `PendingControlRequest` to the originating tool call. The
/// request's `call_id` is the dispatch call id the executor persisted, which equals the original
/// assistant tool-call id when one was supplied; a missing call id falls back to the most recent
/// pending request, **Approval and Interaction alike**.
///
/// 契约 C6（W1）：旧实现无 `call_id` 时只回退匹配 `Interaction`（Ask 路径），需要审批的工具调用
/// 在恢复回合时永远拿不到待审批请求（`pending_request=None` ⇒ 用户看到一条无法恢复的挂起）。
/// 现在回退集合 = 所有 `Pending` 状态的 `Approval` / `Interaction`，多条时取“最新”一条：
/// `expires_at_ms` 最大者（= 最晚登记/最晚过期），仍并列则取数组中靠后的一条。
pub(super) fn match_pending_control_request<'a>(
    requests: &'a [PendingControlRequest],
    tool_call: &ToolCall,
) -> Option<&'a PendingControlRequest> {
    if let Some(call_id) = tool_call.call_id.as_deref() {
        if let Some(found) = requests.iter().find(|request| {
            request.state == PendingControlRequestState::Pending && request.call_id == call_id
        }) {
            return Some(found);
        }
    }
    requests
        .iter()
        .filter(|request| {
            request.state == PendingControlRequestState::Pending
                && matches!(
                    request.request_kind,
                    PendingControlRequestKind::Approval | PendingControlRequestKind::Interaction
                )
        })
        // `max_by_key` 在并列时返回**最后**一个最大值 ⇒ 同 `expires_at_ms` 时按数组顺序取最新一条。
        .max_by_key(|request| request.expires_at_ms)
}

impl StreamReasoningBatcher {
    #[expect(clippy::needless_pass_by_value, reason = "保持既有参数值传递签名以维持跨模块与调用点兼容")]
    pub(super) fn push(&mut self, reasoning: String) -> Option<String> {
        if reasoning.is_empty() {
            return None;
        }
        self.buffer.push_str(&reasoning);
        if !self.emitted_first && !self.buffer.trim().is_empty() {
            self.emitted_first = true;
            return self.flush();
        }
        if self.buffer.chars().count() >= STREAM_REASONING_BATCH_CHARS {
            return self.flush();
        }
        None
    }

    pub(super) fn flush(&mut self) -> Option<String> {
        if self.buffer.is_empty() {
            return None;
        }
        self.emitted_first = true;
        Some(std::mem::take(&mut self.buffer))
    }
}

impl ConsecutiveFailureTracker {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// 标记进入新一批（单轮 LLM 响应）工具调用；批内累计最高严重级别并在 `finish_batch()`
    /// 一次性提交，避免单批并行 Read 误触硬熔断或先出现的探索类错误掩盖后出现的阻塞类错误。
    pub(super) fn begin_batch(&mut self) {
        self.batch = Some(BatchFailureAcc::default());
    }

    /// 在批边界一次性结算本批对 Gate 2（同工具连续失败）状态的影响。
    pub(super) fn finish_batch(&mut self) {
        let Some(acc) = self.batch.take() else {
            return;
        };
        if acc.had_success || (acc.tool.is_none() && acc.had_exempt) {
            self.reset_same_tool_streak();
        } else if let (Some(tool), Some(sev)) = (acc.tool, acc.max_severity) {
            self.commit_same_tool_failure(&tool, sev, acc.last_error_code);
        }
    }

    fn reset_same_tool_streak(&mut self) {
        self.tool_name = None;
        self.tool_count = 0;
        self.streak_mode = super::failure_gate::StreakMode::PureExploratory;
        self.last_error_code = None;
    }

    fn commit_same_tool_failure(
        &mut self,
        tool: &str,
        severity: super::failure_gate::FailureSeverity,
        error_code: Option<String>,
    ) {
        use super::failure_gate::{FailureSeverity, StreakMode};
        let next_mode = if severity == FailureSeverity::Exploratory {
            StreakMode::PureExploratory
        } else {
            StreakMode::Blocking
        };
        if self.tool_name.as_deref() == Some(tool) {
            self.tool_count += 1;
            if next_mode == StreakMode::Blocking {
                self.streak_mode = StreakMode::Blocking;
            }
        } else {
            self.tool_name = Some(tool.to_string());
            self.tool_count = 1;
            self.streak_mode = next_mode;
        }
        self.last_error_code = error_code;
    }

    /// Record one tool outcome signal; returns the updated consecutive-failure count (Gate 1).
    pub(super) fn record(&mut self, signal: Option<(String, String, String)>) -> usize {
        use super::failure_gate::{classify_failure_code, FailureSeverity};
        if let Some(next) = signal {
            let severity = classify_failure_code(&next.2);
            if let Some(acc) = self.batch.as_mut() {
                match severity {
                    FailureSeverity::Exempt => {
                        acc.had_exempt = true;
                    }
                    FailureSeverity::Exploratory | FailureSeverity::Blocking => {
                        // 批内高严重度永远优先（Blocking > Exploratory），同级别以最后出现者为准，
                        // 防止后出现的探索类失败掩盖同批已发生的阻塞类失败及错误码。
                        if acc.max_severity.is_none_or(|prev| severity >= prev) {
                            acc.tool = Some(next.0.clone());
                            acc.max_severity = Some(severity);
                            acc.last_error_code = Some(next.2.clone());
                        }
                    }
                }
            } else {
                match severity {
                    FailureSeverity::Exempt => self.reset_same_tool_streak(),
                    FailureSeverity::Exploratory | FailureSeverity::Blocking => {
                        self.commit_same_tool_failure(&next.0, severity, Some(next.2.clone()));
                    }
                }
            }
            if self.signal.as_ref() == Some(&next) {
                self.count += 1;
                self.count
            } else {
                self.signal = Some(next);
                self.count = 1;
                1
            }
        } else {
            self.signal = None;
            self.count = 0;
            if let Some(acc) = self.batch.as_mut() {
                acc.had_success = true;
            } else {
                self.reset_same_tool_streak();
            }
            0
        }
    }

    /// 同一工具连续失败次数（成功或换工具即归零；批内最多递增一次）。
    pub(super) fn same_tool_count(&self) -> usize {
        self.tool_count
    }

    /// 当前连续失败序列归属的工具名。
    pub(super) fn same_tool_name(&self) -> Option<&str> {
        self.tool_name.as_deref()
    }

    /// 当前连续失败序列的严重级别模式（阻塞类失败单调锁存为 `Blocking`）。
    pub(super) fn streak_mode(&self) -> super::failure_gate::StreakMode {
        self.streak_mode
    }

    /// 当前连续失败序列最近一次记录的错误码。
    pub(super) fn last_error_code(&self) -> Option<&str> {
        self.last_error_code.as_deref()
    }
}

// ── F3：非阻塞 delta 聚合（原 `turn_stream.rs`，按读线程聚合语义归位本模块） ──

// ─────────────────── F3：非阻塞 delta 聚合（SSE 读线程零阻塞） ───────────────────
//
// 取证：`on_delta` 在**阻塞 SSE 读循环内联执行**——`provider::openai_sse::push_payload`
// 每解析到一个 chunk 就同步调 `on_delta`（`openai_sse.rs:133/139/149`）。旧实现曾在 6 处
// `on_delta` 里做「阻塞睡眠到 16ms 间隔」的客户端节流（`turn_stream.rs` 的
// followup/initial 两条流 + `tool_recovery.rs` 的恢复流，均已删除）：睡眠期间停止读
// socket ⇒ TCP 背压 ⇒ 突发路由（1 token/chunk，间隔中位 0ms）下 token 率被硬顶在 ~62.5/s。
//
// 现在改为**非阻塞时间窗聚合**：窗口内的 text/reasoning 合并进 pending，窗口外的
// 第一个 delta 把 pending 一次性上屏。读线程每处理一个 delta 只做一次字符串拼接 +
// 一次时间戳比较，耗时**与客户端消费速度无关**（I3）；内容只合并、不丢弃，收尾
// 必须调 `flush()`（I2：禁止丢最终帧；终态派发本就不经此路径）。
//
// `sink` 契约（F3 修订 v2，Lead 裁决）：`TurnEventSink::emit` 必须是**非阻塞投递**
// （Tauri `emit` fire-and-forget / TUI 无界 channel / headless 无消费者）。
// 已知限制：`emit` 仍**内联**在读循环里，若将来出现阻塞式 sink（例如有界 channel
// 满后等待），慢消费者会重新串进读线程——届时必须在 sink 实现侧解决，而不是在本
// 聚合器里加等待（本聚合器**永不**阻塞读线程）。

/// 聚合后的单帧内容（`None` 字段表示本次没有该内容，禁止用空串冒充）。
pub(super) struct CoalescedFrame {
    pub(super) text: Option<String>,
    pub(super) reasoning: Option<String>,
    pub(super) latency_ms: Option<u64>,
}

/// 一个节流窗口里攒下的内容（reasoning 与 text 各至多一段）。
///
/// 为什么分两槽而不是揉成一帧：既有语义要求「思考帧」与「正文帧」的载荷形状分开
/// （旧实现也是先 flush 思考、再 flush 正文，两帧同刻发出、中间不睡眠）。合并只发生在
/// **同类型**之内，帧形状与顺序因此与旧实现逐字一致。
pub(super) struct CoalescedBatch {
    reasoning: Option<String>,
    text: Option<String>,
    latency_ms: Option<u64>,
}

impl CoalescedBatch {
    /// 拆成至多两帧：**先 reasoning 后 text**（与旧实现「先 flush 思考再 flush 正文」同序）。
    /// 两帧携带同一个首字延迟值（旧实现同样把同一个 `latency` 传给两次 flush）。
    pub(super) fn into_frames(self) -> [Option<CoalescedFrame>; 2] {
        let latency_ms = self.latency_ms;
        [
            self.reasoning.map(|reasoning| CoalescedFrame {
                text: None,
                reasoning: Some(reasoning),
                latency_ms,
            }),
            self.text.map(|text| CoalescedFrame {
                text: Some(text),
                reasoning: None,
                latency_ms,
            }),
        ]
    }
}

/// F3：读线程侧的 delta 聚合器（禁止任何阻塞等待，契约见上方注释）。
pub(super) struct StreamDeltaCoalescer {
    window_ms: u64,
    /// 上一次真正上屏的时刻（毫秒，调用方提供的单调时钟）。
    last_emit_ms: Option<u64>,
    pending_text: String,
    pending_reasoning: String,
    pending_latency_ms: Option<u64>,
}

impl StreamDeltaCoalescer {
    /// 客户端节流窗口：沿用旧节流口径（16ms ⇒ 上屏帧率上限不变），
    /// 变的只是「窗口内不再阻塞读线程」。
    const CLIENT_WINDOW_MS: u64 = 16;

    pub(super) fn new() -> Self {
        Self {
            window_ms: Self::CLIENT_WINDOW_MS,
            last_emit_ms: None,
            pending_text: String::new(),
            pending_reasoning: String::new(),
            pending_latency_ms: None,
        }
    }

    fn is_empty(&self) -> bool {
        self.pending_text.is_empty() && self.pending_reasoning.is_empty()
    }

    /// 入队一段增量（`text` / `reasoning` 至多一个非空）。**只拼接，绝不 sleep**。
    ///
    /// `latency_ms` 取**第一个**非空值：即「首个内容增量」的首字延迟，随第一个
    /// 真正上屏的帧一起下发（合并不会把首字延迟挪后或丢失）。
    pub(super) fn push(
        &mut self,
        text: Option<String>,
        reasoning: Option<String>,
        latency_ms: Option<u64>,
    ) {
        if let Some(text) = text {
            self.pending_text.push_str(&text);
        }
        if let Some(reasoning) = reasoning {
            self.pending_reasoning.push_str(&reasoning);
        }
        if self.pending_latency_ms.is_none() {
            self.pending_latency_ms = latency_ms;
        }
    }

    /// 到窗口 ⇒ 取走本窗口攒下的内容；仍在窗口内 ⇒ `None`（内容留在 pending，
    /// 等下一次 delta 或收尾 `flush`）。
    pub(super) fn take_if_due(&mut self, now_ms: u64) -> Option<CoalescedBatch> {
        if self.is_empty() {
            return None;
        }
        match self.last_emit_ms {
            Some(last) if now_ms.saturating_sub(last) < self.window_ms => None,
            _ => Some(self.take(now_ms)),
        }
    }

    /// 收尾 flush：**无视窗口**把 pending 全部发完（禁止丢最终帧）。
    pub(super) fn flush(&mut self, now_ms: u64) -> Option<CoalescedBatch> {
        if self.is_empty() {
            return None;
        }
        Some(self.take(now_ms))
    }

    fn take(&mut self, now_ms: u64) -> CoalescedBatch {
        self.last_emit_ms = Some(now_ms);
        let text = (!self.pending_text.is_empty()).then(|| std::mem::take(&mut self.pending_text));
        let reasoning = (!self.pending_reasoning.is_empty())
            .then(|| std::mem::take(&mut self.pending_reasoning));
        let latency_ms = self.pending_latency_ms.take();
        CoalescedBatch {
            reasoning,
            text,
            latency_ms,
        }
    }
}

#[cfg(test)]
mod b010_timeout_signal_tests {
    use super::*;
    use serde_json::json;

    fn run_call(command: &str, timeout_ms: u64) -> ToolCall {
        ToolCall {
            name: "workspace_run_command".to_string(),
            arguments: json!({
                "command": command,
                "cwd": "/repo",
                "timeoutMs": timeout_ms,
                "description": "b010",
            }),
            call_id: Some("call-b010".to_string()),
            plan: None,
        }
    }

    /// promote 成功载荷（status=ok + 根部 timedOut=true + promoted/jobId）。
    fn promoted_result(timeout_ms: u64) -> ToolResult {
        ToolResult {
            tool_name: "workspace_run_command".to_string(),
            status: "ok".to_string(),
            duration_ms: 0,
            output: json!({
                "ok": true,
                "command": "pnpm test",
                "timeoutMs": timeout_ms,
                "timedOut": true,
                "promoted": true,
                "jobId": "job-b010",
                "exitCode": serde_json::Value::Null,
                "error": serde_json::Value::Null,
            })
            .to_string(),
            images: Vec::new(),
        }
    }

    /// 波次一的超时错误载荷（status=error + error.code=timeout）。
    fn timeout_error_result(timeout_ms: u64) -> ToolResult {
        ToolResult {
            tool_name: "workspace_run_command".to_string(),
            status: "error".to_string(),
            duration_ms: 0,
            output: json!({
                "ok": false,
                "command": "pnpm test",
                "timeoutMs": timeout_ms,
                "timedOut": true,
                "error": { "code": "timeout", "kind": "timeout", "message": "超时" },
            })
            .to_string(),
            images: Vec::new(),
        }
    }

    /// 普通成功载荷（不得产生失败信号）。
    fn plain_ok_result() -> ToolResult {
        ToolResult {
            tool_name: "workspace_run_command".to_string(),
            status: "ok".to_string(),
            duration_ms: 0,
            output: json!({ "ok": true, "exitCode": 0, "timedOut": false }).to_string(),
            images: Vec::new(),
        }
    }

    /// 契约 v8 / B015：`timeoutMs` 按 2 的幂分桶后参与指纹。
    ///
    /// 等价类：同桶 ⇒ 同指纹；跨桶 ⇒ 不同指纹；缺失 ⇒ 不写该键（与既有归一化一致）。
    #[test]
    fn timeout_ms_buckets_follow_power_of_two() {
        fn normalized_timeout(ms: u64) -> u64 {
            let normalized = normalize_run_timeout_argument_value(&json!({
                "command": "pnpm test",
                "timeoutMs": ms,
            }));
            normalized
                .get("timeoutMs")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or_else(|| panic!("timeoutMs={ms} 归一化后必须写回同名键：{normalized}"))
        }

        let cases = [
            (120_000u64, 65_536u64, 16u32),
            (121_000, 65_536, 16),
            (300_000, 262_144, 18),
            (600_000, 524_288, 19),
            (60_000, 32_768, 15),
        ];
        for (requested, expected, bucket) in cases {
            let actual = normalized_timeout(requested);
            eprintln!(
                "[b015] timeoutMs={requested} ⇒ bucket={bucket} ⇒ 归一值={actual}（期望 {expected}）"
            );
            assert_eq!(actual, expected, "B015：timeoutMs={requested} 必须分桶到 {expected}");
            assert_eq!(
                bucket,
                if requested == 0 { 0 } else { requested.ilog2() },
                "B015：桶号必须是 floor(log2)"
            );
        }

        // 同桶等价、跨桶不等价（指纹由同一函数产生）。
        let same_bucket = normalize_run_timeout_argument_value(&json!({
            "command": "pnpm test", "timeoutMs": 120_000u64,
        }));
        let same_bucket_2 = normalize_run_timeout_argument_value(&json!({
            "command": "pnpm test", "timeoutMs": 121_000u64,
        }));
        let bigger_bucket = normalize_run_timeout_argument_value(&json!({
            "command": "pnpm test", "timeoutMs": 600_000u64,
        }));
        assert_eq!(same_bucket, same_bucket_2, "B015：同桶必须归一到同一指纹");
        assert_ne!(same_bucket, bigger_bucket, "B015：跨桶必须产生不同指纹");

        // 缺失/非 u64：不写该键（与既有归一化结果一致）。
        let missing = normalize_run_timeout_argument_value(&json!({ "command": "pnpm test" }));
        eprintln!("[b015] 缺失 timeoutMs ⇒ 归一化结果={missing}");
        assert!(
            missing.get("timeoutMs").is_none(),
            "B015：timeoutMs 缺失时不得凭空写入该键"
        );
        let non_integer =
            normalize_run_timeout_argument_value(&json!({ "command": "pnpm test", "timeoutMs": 1.5 }));
        assert!(
            non_integer.get("timeoutMs").is_none(),
            "B015：非 u64 的 timeoutMs 同样不写该键"
        );
    }

    /// 契约 B010：promote 载荷必须产出与 timeout 错误路径**完全一致**的三元组，
    /// 且指纹对命令敏感；普通成功载荷不得产出信号。
    #[test]
    fn promote_result_yields_same_timeout_signal_as_error_path() {
        let call = run_call("pnpm test", 120_000);
        let promote = tool_failure_signal(&call, &promoted_result(120_000));
        let error = tool_failure_signal(&call, &timeout_error_result(120_000));
        eprintln!("[b010] promote signal      = {promote:?}");
        eprintln!("[b010] timeout-error signal = {error:?}");
        assert_eq!(
            promote, error,
            "B010：promote 与 timeout 错误路径必须产出同一 (tool, fingerprint, code) 三元组"
        );

        let other_call = run_call("pnpm build", 120_000);
        let other = tool_failure_signal(&other_call, &promoted_result(120_000));
        eprintln!("[b010] other-command signal = {other:?}");
        let promote_fingerprint = promote.expect("promote 必须产生信号").1;
        let other_fingerprint = other.expect("promote 必须产生信号").1;
        assert_ne!(
            promote_fingerprint, other_fingerprint,
            "B010：不同 command 必须产生不同指纹"
        );

        assert!(
            tool_failure_signal(&call, &plain_ok_result()).is_none(),
            "B010：非 timeout 的成功载荷不得产生失败信号（不得放宽为「所有 ok 都算失败」）"
        );
    }
}

/// W1 RED（task-4）：`match_pending_control_request` 的证据。
///
/// 现状缺陷：当 `tool_call.call_id` 为 `None` 时，函数只回退匹配 `Interaction`（Ask 路径），
/// 永远不命中 `Approval`，导致需要审批的工具调用在恢复流式回合时拿不到待审批请求。
/// 契约 C6 要求：无 call_id 时必须能命中 Pending Approval，同时保留 Interaction 兜底。
#[cfg(test)]
mod w1_pending_control_match_tests {
    use super::*;
    use serde_json::json;

    fn pending_request(
        request_id: &str,
        request_kind: PendingControlRequestKind,
        call_id: &str,
        state: PendingControlRequestState,
    ) -> PendingControlRequest {
        PendingControlRequest {
            request_id: request_id.to_string(),
            request_kind,
            session_id: Some("session-w1".to_string()),
            run_id: Some("run-w1".to_string()),
            turn_id: "turn-w1".to_string(),
            call_id: call_id.to_string(),
            descriptor_snapshot_id: "snapshot-w1".to_string(),
            descriptor_id: "descriptor-w1".to_string(),
            final_args_digest: "digest-w1".to_string(),
            policy_digest: "policy-w1".to_string(),
            nonce: "nonce-w1".to_string(),
            version: 1,
            expires_at_ms: u64::MAX,
            state,
            prompt: Some("需要确认".to_string()),
            options: None,
            multi_select: None,
            intent: None,
        }
    }

    fn approval(request_id: &str, call_id: &str) -> PendingControlRequest {
        pending_request(
            request_id,
            PendingControlRequestKind::Approval,
            call_id,
            PendingControlRequestState::Pending,
        )
    }

    fn interaction(request_id: &str, call_id: &str) -> PendingControlRequest {
        pending_request(
            request_id,
            PendingControlRequestKind::Interaction,
            call_id,
            PendingControlRequestState::Pending,
        )
    }

    fn tool_call(call_id: Option<&str>) -> ToolCall {
        ToolCall {
            call_id: call_id.map(str::to_string),
            name: "workspace_run_command".to_string(),
            arguments: json!({ "command": "pnpm test", "description": "w1" }),
            plan: None,
        }
    }

    fn observed(request: Option<&PendingControlRequest>) -> Option<(String, PendingControlRequestKind)> {
        request.map(|request| (request.request_id.clone(), request.request_kind.clone()))
    }

    /// 契约 C6 主断言：call_id=None 且存在 Pending Approval ⇒ 必须命中该 Approval。
    #[test]
    fn w1_missing_call_id_matches_pending_approval() {
        let requests = vec![approval("req-approval", "dispatch-call-1")];

        let matched = match_pending_control_request(&requests, &tool_call(None));

        assert!(
            matched.is_some(),
            "契约 C6：tool_call.call_id=None 且存在 Pending Approval 时必须返回 Some(该 Approval)，实际 = {:?}",
            observed(matched)
        );
        assert_eq!(
            matched.map(|request| request.request_id.as_str()),
            Some("req-approval"),
            "契约 C6：必须命中唯一的 Pending Approval"
        );
        assert_eq!(
            matched.map(|request| request.request_kind.clone()),
            Some(PendingControlRequestKind::Approval),
            "契约 C6：命中的请求类型必须是 Approval"
        );
    }

    /// 契约 C6 回归保护：Ask/Interaction 兜底不得被削弱。
    #[test]
    fn w1_missing_call_id_still_falls_back_to_pending_interaction() {
        let requests = vec![interaction("req-ask", "dispatch-call-2")];

        let matched = match_pending_control_request(&requests, &tool_call(None));

        assert_eq!(
            matched.map(|request| request.request_id.as_str()),
            Some("req-ask"),
            "契约 C6：无 Approval 时 Ask/Interaction 兜底必须保留，实际 = {:?}",
            observed(matched)
        );
    }

    /// 契约 C6 回归保护：有 call_id 时按 call_id 精确命中 Approval。
    #[test]
    fn w1_call_id_still_matches_approval_by_id() {
        let requests = vec![
            approval("req-other", "call-zzz"),
            approval("req-target", "call-abc"),
        ];

        let matched = match_pending_control_request(&requests, &tool_call(Some("call-abc")));

        assert_eq!(
            matched.map(|request| request.request_id.as_str()),
            Some("req-target"),
            "契约 C6：call_id 精确匹配必须优先，实际 = {:?}",
            observed(matched)
        );
    }

    /// 契约 C6 边界：非 Pending 的 Approval 不得被“无 call_id 回退”命中。
    #[test]
    fn w1_non_pending_approval_is_never_matched() {
        let requests = vec![pending_request(
            "req-consumed",
            PendingControlRequestKind::Approval,
            "dispatch-call-3",
            PendingControlRequestState::Consumed,
        )];

        let matched = match_pending_control_request(&requests, &tool_call(None));

        assert!(
            matched.is_none(),
            "契约 C6：state != Pending 的 Approval 不得命中，实际 = {:?}",
            observed(matched)
        );
    }

    /// 契约 C6 边界：Approval 与 Interaction 同时待定 ⇒ 必须命中其中之一（不得 None）。
    #[test]
    fn w1_mixed_pending_requests_hit_a_pending_one() {
        let requests = vec![
            approval("req-approval", "dispatch-call-4"),
            interaction("req-ask", "dispatch-call-5"),
        ];

        let matched = match_pending_control_request(&requests, &tool_call(None));

        let matched_id = matched.map(|request| request.request_id.as_str());
        assert!(
            matched_id == Some("req-approval") || matched_id == Some("req-ask"),
            "契约 C6：同时存在 Pending Approval / Interaction 时必须命中其中一个，实际 = {matched_id:?}"
        );
        assert_eq!(
            matched.map(|request| request.state.clone()),
            Some(PendingControlRequestState::Pending),
            "契约 C6：命中的请求必须是 Pending 状态"
        );
    }

    /// 契约 C6 边界：空列表始终返回 None。
    #[test]
    fn w1_empty_requests_yield_none() {
        assert!(
            match_pending_control_request(&[], &tool_call(None)).is_none(),
            "契约 C6：无待定请求时必须返回 None"
        );
    }

    #[test]
    fn consecutive_empty_search_guard_annotates_on_second_empty_and_resets_on_hit() {
        let mut guard = ConsecutiveEmptySearchGuard::new();
        let search_call = ToolCall {
            call_id: Some("c1".to_string()),
            name: "Search".to_string(),
            arguments: serde_json::json!({ "query": "nonexistent" }),
            plan: None,
        };
        let glob_call = ToolCall {
            call_id: Some("c2".to_string()),
            name: "Glob".to_string(),
            arguments: serde_json::json!({ "pattern": "**/nope*" }),
            plan: None,
        };

        // 第 1 次空命中：不注入护栏
        let mut res1 = ToolResult {
            tool_name: "workspace_search_text".to_string(),
            status: "ok".to_string(),
            output: serde_json::json!({ "matchCount": 0, "matches": [] }).to_string(),
            duration_ms: 5,
            images: Vec::new(),
        };
        guard.observe_and_annotate(&search_call, &mut res1);
        let p1: serde_json::Value = serde_json::from_str(&res1.output).unwrap();
        assert!(p1.get("emptySearchGuard").is_none());
        assert_eq!(res1.status, "ok");

        // 第 2 次连续空命中：注入非阻塞软护栏，保持 status == "ok"
        let mut res2 = ToolResult {
            tool_name: "workspace_glob_files".to_string(),
            status: "ok".to_string(),
            output: serde_json::json!({ "matchCount": 0, "matches": [] }).to_string(),
            duration_ms: 4,
            images: Vec::new(),
        };
        guard.observe_and_annotate(&glob_call, &mut res2);
        let p2: serde_json::Value = serde_json::from_str(&res2.output).unwrap();
        assert_eq!(res2.status, "ok");
        assert_eq!(p2["emptySearchGuard"]["consecutiveEmptyCount"], serde_json::json!(2));
        assert!(p2["emptySearchGuard"]["hint"].as_str().is_some_and(|s| !s.is_empty()));

        // 命中非空结果后计数归零，下一次空命中不应立即再次注入
        let mut res_hit = ToolResult {
            tool_name: "workspace_search_text".to_string(),
            status: "ok".to_string(),
            output: serde_json::json!({ "matchCount": 3, "matches": ["a", "b", "c"] }).to_string(),
            duration_ms: 4,
            images: Vec::new(),
        };
        guard.observe_and_annotate(&search_call, &mut res_hit);
        let mut res_after = ToolResult {
            tool_name: "workspace_search_text".to_string(),
            status: "ok".to_string(),
            output: serde_json::json!({ "matchCount": 0, "matches": [] }).to_string(),
            duration_ms: 4,
            images: Vec::new(),
        };
        guard.observe_and_annotate(&search_call, &mut res_after);
        let p_after: serde_json::Value = serde_json::from_str(&res_after.output).unwrap();
        assert!(p_after.get("emptySearchGuard").is_none());
    }
}
