#[cfg(test)]
use std::io::BufRead;
#[cfg(test)]
use super::ProviderRequestObservation;
// openai_sse: OpenAI SSE 流式响应累积器（OpenAiSseAccumulator）与相关类型的独立模块。
// 由 provider/mod.rs 拆分而来，行为与结构保持一致。
use super::{json, ToolCall, Value, TokenUsage, BTreeMap, ProviderStreamChunk, extract_openai_usage, provider_log, Instant, ProviderStreamGuard, preview_text, openai_original_tool_name, is_hollow_tool_arguments, ProviderRequest, ProviderResponse, extract_openai_message_text, extract_openai_tool_calls, estimate_token_usage, provider_log_token_usage, extract_openai_message_reasoning_value, normalize_openai_assistant_message, build_openai_stream_assistant_message, extract_openai_message_reasoning_content, ProviderDecision, extract_reasoning_text_from_value};

#[derive(Debug, Clone)]
pub(super) struct OpenAiStreamMessage {
    pub output_text: String,
    /// D3b（P1-1 / B018）：本次流式响应携带的**整批**调用（按 SSE `index` 保序）。
    /// 单值字段 `tool_call` 仍是首元素的兼容视图（D1a 不变量），批执行读本字段。
    pub tool_calls: Vec<ToolCall>,
    pub tool_call: Option<ToolCall>,
    pub reasoning_content: Option<String>,
    pub reasoning_content_value: Option<Value>,
    pub token_usage: Option<TokenUsage>,
}

#[derive(Debug, Default)]
struct OpenAiSseAccumulator {
    output_text: String,
    reasoning_content: String,
    reasoning_content_value: Option<Value>,
    tool_calls: BTreeMap<usize, PartialOpenAiToolCall>,
    token_usage: Option<TokenUsage>,
    saw_data: bool,
    /// 上游声明的终结原因（`choices[0].finish_reason`）。None = 流未给出终态就结束了。
    finish_reason: Option<String>,
    /// 是否收到 `data: [DONE]` 结束哨兵。
    saw_done: bool,
    /// ADR 0055 P0-2：首个 SSE data 事件是否已发出 `StreamStart` 时点信号。
    saw_first_chunk: bool,
    /// B060：缺 name 诊断降噪器（每个流式响应一个实例，随累积器生命周期）。
    missing_name_diagnostics: MissingNameDiagnostics,
    /// 有状态流式 DSML 隔离与解析器（跨 chunk 缓冲可疑协议前缀与完整协议块）。
    dsml_filter: pony_protocol::dsml::DsmlStreamFilter,
}
#[derive(Debug, Default)]
struct PartialOpenAiToolCall {
    id: Option<String>,
    name: Option<String>,
    arguments: String,
}

/// B060：`sse-tool-call-missing-name` 诊断降噪器（每个流式响应一个实例）。
/// 语义见 `.dev-team/contract-matrix-b060.md`：同一 index 每流至多输出 1 条诊断，
/// 重复次数只累计不打印，流结束时至多输出 1 条汇总。
#[derive(Debug, Default)]
pub(super) struct MissingNameDiagnostics {
    seen_indexes: std::collections::BTreeSet<usize>,
    /// 至少被抑制过一次的 index 集合（汇总行口径：受抑制的不同 index 数）。
    suppressed_indexes: std::collections::BTreeSet<usize>,
    suppressed_total: u32,
    summary_taken: bool,
}

impl MissingNameDiagnostics {
    /// B060 R2：构造本次观测的诊断行文本——首见返回 `Some(line)`（前缀与字段逐字保持），
    /// 重复返回 `None` 并累计抑制计数。
    pub(super) fn diagnostic_line(&mut self, index: usize, item_preview: &str) -> Option<String> {
        if !self.seen_indexes.insert(index) {
            self.suppressed_total = self.suppressed_total.saturating_add(1);
            self.suppressed_indexes.insert(index);
            return None;
        }
        Some(format!(
            "provider:sse-tool-call-missing-name index={index} item_preview={item_preview}"
        ))
    }

    /// B060 R2：构造流结束汇总行文本——存在被抑制的重复时返回 `Some(line)` 且只返回一次；
    /// 文本前缀必须**不含** `sse-tool-call-missing-name` 子串（巡检针口径隔离，契约 C7）。
    pub(super) fn summary_line(&mut self) -> Option<String> {
        if self.summary_taken || self.suppressed_total() == 0 {
            return None;
        }
        self.summary_taken = true;
        Some(format!(
            "provider:sse-missing-name-suppressed suppressed_total={} suppressed_indexes={}",
            self.suppressed_total(),
            self.suppressed_indexes.len()
        ))
    }

    /// 已抑制的累计条数（只读，供测试与汇总使用）。
    pub(super) fn suppressed_total(&self) -> u32 {
        self.suppressed_total
    }
}

impl OpenAiSseAccumulator {
    fn push_payload<F>(&mut self, payload: &str, on_delta: &mut F) -> Result<bool, String>
    where
        F: FnMut(ProviderStreamChunk),
    {
        if payload == "[DONE]" {
            self.saw_done = true;
            return Ok(true);
        }

        self.saw_data = true;
        let value = serde_json::from_str::<Value>(payload).map_err(|error| {
            format!(
                "解析 provider SSE chunk 失败: {error}; 原始 chunk: {payload}"
            )
        })?;

        if let Some(token_usage) = extract_openai_usage(&value) {
            self.token_usage = Some(token_usage);
        }

        let choice = value
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|choices| choices.first());
        if let Some(reason) = choice
            .and_then(|choice| choice.get("finish_reason"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|reason| !reason.is_empty())
        {
            self.finish_reason = Some(reason.to_string());
        }
        let delta = choice.and_then(|choice| choice.get("delta"));

        let raw_delta_text = delta
            .and_then(extract_openai_delta_content_text)
            .unwrap_or_default();

        // 有状态流式 DSML 协议隔离：跨 chunk 缓冲可疑前缀与完整协议块，绝不向可见流泄出碎片。
        let delta_text = self.dsml_filter.push(&raw_delta_text);
        let delta_reasoning_value = delta.and_then(extract_openai_delta_reasoning_value);
        let delta_reasoning = delta
            .and_then(extract_openai_delta_reasoning_content)
            .unwrap_or_default();
        if let Some(delta) = delta {
            merge_openai_stream_tool_calls(
                &mut self.tool_calls,
                &mut self.missing_name_diagnostics,
                delta,
            );
        }

        let mut emitted_content = false;
        if !delta_reasoning.is_empty() {
            self.reasoning_content.push_str(&delta_reasoning);
            on_delta(ProviderStreamChunk::Reasoning(delta_reasoning));
            emitted_content = true;
        }

        if !delta_text.is_empty() {
            self.output_text.push_str(&delta_text);
            on_delta(ProviderStreamChunk::Text(delta_text));
            emitted_content = true;
        }
        // ADR 0055 P0-2：首包时点信号。**仅当该首包不含 text/reasoning 增量时**才需要它
        // （纯工具调用轮次的后续 chunk 不会有内容增量，否则 ttft 永久缺失、速度分母退化成整段耗时）。
        // 首包本身带内容时既有 Text/Reasoning 增量已完成时点采集，不再额外发信号 ⇒
        // 既有「内容增量顺序」契约零变更。
        if !self.saw_first_chunk {
            self.saw_first_chunk = true;
            if !emitted_content {
                on_delta(ProviderStreamChunk::StreamStart);
            }
        }
        // 字符串分片（如 DeepSeek 思考模式）逐片到达，value 只需在 finish() 中
        // 用完整累计文本回填；结构化值（如数组块）保留首块语义。
        if let Some(value) = delta_reasoning_value {
            if !matches!(value, Value::String(_)) && self.reasoning_content_value.is_none() {
                self.reasoning_content_value = Some(value);
            }
        }

        Ok(false)
    }

    fn finish<F>(
        self,
        response_preview: &str,
        on_delta: &mut F,
    ) -> Result<OpenAiStreamMessage, String>
    where
        F: FnMut(ProviderStreamChunk),
    {
        let OpenAiSseAccumulator {
            mut output_text,
            reasoning_content,
            reasoning_content_value,
            tool_calls,
            token_usage,
            saw_data,
            finish_reason,
            saw_done,
            saw_first_chunk: _,
            mut missing_name_diagnostics,
            dsml_filter,
        } = self;

        // B060：流结束至多输出 1 条降噪汇总行（存在被抑制的重复诊断时才输出）。
        // 汇总行前缀与诊断巡检针口径隔离（不含 `sse-tool-call-missing-name`，契约 C7）。
        if let Some(line) = missing_name_diagnostics.summary_line() {
            provider_log(line);
        }

        if !saw_data {
            return Err(format!(
                "provider 流式返回中未找到 SSE data 事件；响应预览: {response_preview}"
            ));
        }

        let finish_reason = finish_reason.as_deref();
        provider_log(format!(
            "provider:sse-finish finish_reason={} saw_done={} prompt_tokens={} completion_tokens={}",
            finish_reason.unwrap_or("<none>"),
            saw_done,
            token_usage.as_ref().and_then(|usage| usage.input_tokens).unwrap_or(0),
            token_usage.as_ref().and_then(|usage| usage.output_tokens).unwrap_or(0),
        ));
        match finish_reason {
            Some("length") => {
                return Err(format!(
                    "provider 输出被截断（finish_reason=length，输出 token 预算耗尽）；响应预览: {response_preview}"
                ));
            }
            Some("content_filter") => {
                return Err(format!(
                    "provider 输出被内容过滤器截断（finish_reason=content_filter）；响应预览: {response_preview}"
                ));
            }
            None if !saw_done => {
                return Err(format!(
                    "provider 流式返回提前结束（未收到 [DONE] 且无 finish_reason）；响应预览: {response_preview}"
                ));
            }
            _ => {}
        }

        let dsml_finish = dsml_filter.finish();
        if !dsml_finish.trailing_text.is_empty() {
            output_text.push_str(&dsml_finish.trailing_text);
            on_delta(ProviderStreamChunk::Text(dsml_finish.trailing_text));
        }

        // D3b：不再丢弃多余调用——按 `index` 保序收集整批（空洞调用逐项跳过）。
        let mut tool_calls: Vec<ToolCall> = tool_calls
            .into_iter()
            .filter_map(|(_, partial)| partial_openai_tool_call_to_tool_call(partial))
            .collect();
        if tool_calls.is_empty()
            && !dsml_finish.had_malformed_block
            && !dsml_finish.tool_calls.is_empty()
        {
            tool_calls = recover_dsml_tool_calls(&dsml_finish.tool_calls, "openai-sse");
            if output_text.trim().is_empty() {
                output_text.clear();
            }
        } else if tool_calls.is_empty()
            && dsml_finish.saw_dsml_block
            && output_text.trim().is_empty()
        {
            return Err(format!(
                "provider 流式返回中仅包含未闭合或畸形 DSML 工具调用协议，未提取到文本或有效工具调用；响应预览: {response_preview}"
            ));
        }

        // 单值字段 = 首元素（D1a 兼容视图），既有单调用语义逐字不变。
        let tool_call = tool_calls.first().cloned();

        if output_text.is_empty() && tool_call.is_none() {
            return Err(format!(
                "provider 流式返回中未提取到文本内容；响应预览: {response_preview}"
            ));
        }

        // DeepSeek 等 thinking 模式要求后续请求回传完整的 reasoning_content，
        // 因此字符串类型的 value 必须用累计的完整思考文本回填，而不是首个分片。
        let final_reasoning_value = if reasoning_content_value
            .as_ref()
            .is_none_or(|value| matches!(value, Value::String(_)))
            && !reasoning_content.trim().is_empty()
        {
            Some(Value::String(reasoning_content.clone()))
        } else {
            reasoning_content_value.or_else(|| {
                (!reasoning_content.trim().is_empty())
                    .then(|| Value::String(reasoning_content.clone()))
            })
        };

        Ok(OpenAiStreamMessage {
            output_text,
            tool_calls,
            tool_call,
            reasoning_content: if reasoning_content.trim().is_empty() {
                None
            } else {
                Some(reasoning_content)
            },
            reasoning_content_value: final_reasoning_value,
            token_usage,
        })
    }
}

#[cfg(test)]
pub fn collect_openai_sse_message_from_reader<R, F>(
    reader: R,
    response_preview: &str,
    on_delta: &mut F,
) -> Result<OpenAiStreamMessage, String>
where
    R: BufRead,
    F: FnMut(ProviderStreamChunk),
{
    let mut accumulator = OpenAiSseAccumulator::default();

    for line in reader.lines() {
        let line = line.map_err(|error| format!("读取 provider SSE 数据失败: {}", error))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let Some(data) = trimmed.strip_prefix("data:") else {
            continue;
        };

        if accumulator.push_payload(data.trim(), on_delta)? {
            break;
        }
    }

    accumulator.finish(response_preview, on_delta)
}

pub(super) fn collect_openai_sse_message_from_response<F>(
    response: reqwest::Response,
    started_at: Instant,
    endpoint: &str,
    on_delta: &mut F,
    guard: &ProviderStreamGuard<'_>,
) -> Result<OpenAiStreamMessage, String>
where
    F: FnMut(ProviderStreamChunk),
{
    let response_preview = endpoint;
    // 帧循环复用公共 sse_data_line_reader（架构裁决 R5：拒绝第二份帧骨架）。
    // finish() 按 self 消费，这里用 Option 承载累积器。
    let mut accumulator = Some(OpenAiSseAccumulator::default());
    let mut finished: Option<Result<OpenAiStreamMessage, String>> = None;

    let read_result =
        super::responses_api::sse_data_line_reader_with_guard(
            response,
            started_at,
            endpoint,
            |data| {
            let acc = accumulator
                .as_mut()
                .expect("accumulator present until [DONE] finish");
            if acc.push_payload(data, on_delta)? {
                let acc = accumulator.take().expect("accumulator taken once");
                finished = Some(acc.finish(response_preview, on_delta).map_err(|error| {
                    format!(
                        "解析 provider SSE 流失败: {}; elapsed={}ms; endpoint={}",
                        error,
                        started_at.elapsed().as_millis(),
                        endpoint,
                    )
                }));
                return Ok(true);
            }
            Ok(false)
            },
            guard,
        );

    if let Some(result) = finished { result } else {
        read_result?;
        let acc = accumulator.expect("accumulator still present at end of stream");
        acc.finish(response_preview, on_delta).map_err(|error| {
            format!(
                "解析 provider SSE 流失败: {}; elapsed={}ms; endpoint={}",
                error,
                started_at.elapsed().as_millis(),
                endpoint,
            )
        })
    }
}

#[cfg(test)]
pub fn collect_openai_sse_message<F>(
    raw_text: &str,
    on_delta: &mut F,
) -> Result<OpenAiStreamMessage, String>
where
    F: FnMut(ProviderStreamChunk),
{
    let mut combined = String::new();
    let mut reasoning = String::new();
    let mut reasoning_value = None;
    let mut saw_data = false;
    let mut dsml_filter = pony_protocol::dsml::DsmlStreamFilter::new();

    for line in raw_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let Some(data) = trimmed.strip_prefix("data:") else {
            continue;
        };

        let payload = data.trim();
        if payload == "[DONE]" {
            break;
        }

        saw_data = true;
        let value = serde_json::from_str::<Value>(payload).map_err(|error| {
            format!(
                "解析 provider SSE chunk 失败：{}；原始 chunk：{}",
                error, payload
            )
        })?;

        let delta = value
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|choices| choices.first())
            .and_then(|choice| choice.get("delta"));

        let raw_delta_text = delta
            .and_then(extract_openai_delta_content_text)
            .unwrap_or_default();

        let delta_text = dsml_filter.push(&raw_delta_text);
        let delta_reasoning_value = delta.and_then(extract_openai_delta_reasoning_value);
        let delta_reasoning = delta
            .and_then(extract_openai_delta_reasoning_content)
            .unwrap_or_default();

        if !delta_reasoning.is_empty() {
            reasoning.push_str(&delta_reasoning);
            on_delta(ProviderStreamChunk::Reasoning(delta_reasoning));
        }

        if !delta_text.is_empty() {
            combined.push_str(&delta_text);
            on_delta(ProviderStreamChunk::Text(delta_text));
        }
        // 与 OpenAiSseAccumulator 保持一致：字符串分片只累计文本，
        // value 在下方用完整文本回填；结构化值保留首块。
        if let Some(value) = delta_reasoning_value {
            if !matches!(value, Value::String(_)) && reasoning_value.is_none() {
                reasoning_value = Some(value);
            }
        }
    }

    if !saw_data {
        return Err(format!(
            "provider 流式返回中未找到 SSE data 事件；原始响应：{}",
            raw_text
        ));
    }

    let dsml_finish = dsml_filter.finish();
    if !dsml_finish.trailing_text.is_empty() {
        combined.push_str(&dsml_finish.trailing_text);
        on_delta(ProviderStreamChunk::Text(dsml_finish.trailing_text));
    }

    if combined.is_empty() {
        return Err(format!(
            "provider 流式返回中未提取到文本内容；原始响应：{}",
            raw_text
        ));
    }

    let final_reasoning_value = if reasoning_value
        .as_ref()
        .is_none_or(|value| matches!(value, Value::String(_)))
        && !reasoning.trim().is_empty()
    {
        Some(Value::String(reasoning.clone()))
    } else {
        reasoning_value
            .or_else(|| (!reasoning.trim().is_empty()).then(|| Value::String(reasoning.clone())))
    };

    Ok(OpenAiStreamMessage {
        output_text: combined,
        // 纯文本收集器（仅测试用）：不解析 tool_calls，故整批恒为空。
        tool_calls: Vec::new(),
        tool_call: None,
        reasoning_content: if reasoning.trim().is_empty() {
            None
        } else {
            Some(reasoning.clone())
        },
        reasoning_content_value: final_reasoning_value,
        token_usage: None,
    })
}

#[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
#[expect(clippy::cast_possible_truncation, reason = "领域数值范围受限（时间戳/长度/终端坐标），截断转换在契约边界内安全")]
fn merge_openai_stream_tool_calls(
    tool_calls: &mut BTreeMap<usize, PartialOpenAiToolCall>,
    missing_name_diagnostics: &mut MissingNameDiagnostics,
    delta: &Value,
) {
    let Some(items) = delta.get("tool_calls").and_then(Value::as_array) else {
        return;
    };

    for item in items {
        let index = item
            .get("index")
            .and_then(Value::as_u64)
            .map_or(0, |value| value as usize);
        let partial = tool_calls.entry(index).or_default();

        if let Some(id) = item.get("id").and_then(Value::as_str) {
            if !id.is_empty() {
                partial.id = Some(id.to_string());
            }
        }

        if let Some(function) = item.get("function") {
            // 只在 name 非空时覆盖。ppx 等 provider 可能在后续 chunk 中发送空 name，
            // 导致之前已经正确设置的 name 被覆盖。
            if let Some(name) = function.get("name").and_then(Value::as_str) {
                let trimmed = name.trim();
                if partial.name.is_none() || !trimmed.is_empty() {
                    partial.name = Some(trimmed.to_string());
                }
            }

            if let Some(arguments) = function.get("arguments").and_then(Value::as_str) {
                partial.arguments.push_str(arguments);
            }
        }

        // 诊断：当 tool call item 包含 arguments 但缺少 function.name 时，
        // 说明 provider 返回了非标准格式，打印原始 delta 用于排查。
        let has_arguments = item.get("arguments").is_some()
            || item
                .get("function")
                .and_then(|f| f.get("arguments"))
                .is_some();
        let has_name_via_function = item
            .get("function")
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
            .is_some_and(|n| !n.is_empty());
        let has_name_direct = item
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|n| !n.is_empty());
        if has_arguments && !has_name_via_function && !has_name_direct {
            // B060 降噪：同一 index 每流只输出 1 条诊断行，重复观测仅累计计数
            // （汇总由 `finish()` 至多输出 1 条）。前缀/字段/preview 上限保持不变。
            if let Some(line) = missing_name_diagnostics
                .diagnostic_line(index, &preview_text(&item.to_string(), 400))
            {
                provider_log(line);
            }
        }
    }
}

fn partial_openai_tool_call_to_tool_call(partial: PartialOpenAiToolCall) -> Option<ToolCall> {
    // 空洞防护（46040ae 意图收窄，与 provider/mod.rs extract_openai_tool_call 同构）：
    // 仅"空名 + 空参数"的上游空洞 tool call（如 PonyLlm 某些网关只发了空 arguments）
    // 按无工具调用处理，交给 normalize_tool_directive 兜底丢弃，避免构造 name=""
    // 的 ToolCall 向下游传播；空名但参数非空时保留 name="" 的 ToolCall，交给
    // normalize_tool_directive 的修复路径（infer_tool_name_from_arguments）收编，
    // 不得在此丢弃（否则 SSE 流里"仅 reasoning + 空名非空参数 tool call、无 content"
    // 会被 finish() 误判为"未提取到文本内容"而整体失败）。
    let name = openai_original_tool_name(partial.name.as_deref().unwrap_or("").trim());
    let arguments = if partial.arguments.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str::<Value>(&partial.arguments).map_or_else(|_| json!({}), |v| if v.is_null() { json!({}) } else { v })
    };
    if name.trim().is_empty() && is_hollow_tool_arguments(&arguments) {
        return None;
    }

    Some(ToolCall {
        call_id: partial.id,
        name,
        arguments,
        plan: None,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DsmlSyncResolution {
    Unchanged,
    Modified,
}

pub(super) fn recover_dsml_tool_calls(
    parsed: &[pony_protocol::dsml::ParsedDsmlToolCall],
    source: &str,
) -> Vec<ToolCall> {
    let calls: Vec<ToolCall> = parsed
        .iter()
        .map(|item| {
            let uuid_hex = uuid::Uuid::now_v7().simple().to_string();
            let short_id = &uuid_hex[..16.min(uuid_hex.len())];
            ToolCall {
                call_id: Some(format!("call_dsml_{short_id}")),
                name: openai_original_tool_name(item.name.trim()),
                arguments: item.arguments.clone(),
                plan: None,
            }
        })
        .collect();
    if !calls.is_empty() {
        let names = calls
            .iter()
            .map(|call| call.name.as_str())
            .collect::<Vec<_>>()
            .join(",");
        provider_log(format!(
            "provider:dsml-tool-call-recovered source={source} count={} names={names}",
            calls.len()
        ));
    }
    calls
}

pub(super) fn resolve_openai_sync_dsml(
    raw_text: String,
    mut tool_calls: Vec<ToolCall>,
    label: &str,
) -> Result<(String, Vec<ToolCall>, DsmlSyncResolution), String> {
    if raw_text.is_empty() {
        return Ok((raw_text, tool_calls, DsmlSyncResolution::Unchanged));
    }
    let dsml_finish = pony_protocol::dsml::extract_dsml_text_and_tool_calls(&raw_text);
    if !dsml_finish.saw_dsml_block {
        return Ok((raw_text, tool_calls, DsmlSyncResolution::Unchanged));
    }

    let mut cleaned_text = dsml_finish.trailing_text;
    if tool_calls.is_empty() {
        if !dsml_finish.had_malformed_block && !dsml_finish.tool_calls.is_empty() {
            tool_calls = recover_dsml_tool_calls(&dsml_finish.tool_calls, label);
            if cleaned_text.trim().is_empty() {
                cleaned_text.clear();
            }
        } else if cleaned_text.trim().is_empty() {
            return Err(format!(
                "{label}: provider 返回中仅包含未闭合或畸形 DSML 工具调用协议，未提取到文本或有效工具调用"
            ));
        }
    }
    Ok((cleaned_text, tool_calls, DsmlSyncResolution::Modified))
}

pub(super) fn parse_openai_sync_response(
    request: &ProviderRequest,
    payload: &Value,
    message: &Value,
    log_label: &str,
) -> Result<ProviderResponse, String> {
    let raw_output_text = extract_openai_message_text(message).unwrap_or_default();
    let raw_tool_calls = extract_openai_tool_calls(message);
    let (output_text, tool_calls, dsml_resolution) =
        resolve_openai_sync_dsml(raw_output_text, raw_tool_calls, log_label)?;
    let tool_call = tool_calls.first().cloned();
    if output_text.trim().is_empty() && tool_call.is_none() {
        return Err("openai tool follow-up missing text or tool call".to_string());
    }

    let token_usage = extract_openai_usage(payload)
        .unwrap_or_else(|| estimate_token_usage(request, &output_text));
    provider_log_token_usage(log_label, &token_usage);
    let reasoning_content_value = extract_openai_message_reasoning_value(message);
    let assistant_message = match dsml_resolution {
        DsmlSyncResolution::Unchanged => normalize_openai_assistant_message(message),
        DsmlSyncResolution::Modified => build_openai_stream_assistant_message(
            &output_text,
            reasoning_content_value.as_ref(),
            tool_call.as_ref(),
            &tool_calls,
        ),
    };

    Ok(ProviderResponse {
        output_text,
        tool_calls,
        tool_call,
        reasoning_content: extract_openai_message_reasoning_content(message),
        reasoning_content_value,
        assistant_message: Some(assistant_message),
        provider_source: "provider_followup_sync".to_string(),
        provider_mode: "live".to_string(),
        fallback_reason: None,
        token_usage: Some(token_usage),
    })
}

pub(super) fn parse_openai_sync_decision(
    request: &ProviderRequest,
    payload: &Value,
    message: &Value,
) -> Result<ProviderDecision, String> {
    let raw_output_text = extract_openai_message_text(message).unwrap_or_default();
    let raw_tool_calls = extract_openai_tool_calls(message);
    let (output_text, decision_tool_calls, dsml_resolution) =
        resolve_openai_sync_dsml(raw_output_text, raw_tool_calls, "openai decision-sync")?;
    let decision_tool_call = decision_tool_calls.first().cloned();

    let token_usage = extract_openai_usage(payload)
        .unwrap_or_else(|| estimate_token_usage(request, &output_text));
    provider_log_token_usage("openai decision", &token_usage);
    let reasoning_content_value = extract_openai_message_reasoning_value(message);
    let assistant_message = match dsml_resolution {
        DsmlSyncResolution::Unchanged => normalize_openai_assistant_message(message),
        DsmlSyncResolution::Modified => build_openai_stream_assistant_message(
            &output_text,
            reasoning_content_value.as_ref(),
            decision_tool_call.as_ref(),
            &decision_tool_calls,
        ),
    };

    Ok(ProviderDecision {
        output_text,
        tool_calls: decision_tool_calls,
        tool_call: decision_tool_call,
        reasoning_content: extract_openai_message_reasoning_content(message),
        reasoning_content_value,
        assistant_message: Some(assistant_message),
        provider_source: "provider_decision".to_string(),
        provider_mode: "live".to_string(),
        fallback_reason: None,
        token_usage: Some(token_usage),
        served_model: None,
    })
}

fn extract_openai_delta_content_text(delta: &Value) -> Option<String> {
    match delta.get("content")? {
        Value::String(text) => Some(text.clone()),
        Value::Array(items) => {
            let parts = items
                .iter()
                .filter_map(|item| {
                    if let Some(text) = item.get("text").and_then(Value::as_str) {
                        return Some(text.to_string());
                    }
                    item.get("text")
                        .and_then(|value| value.get("value"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .collect::<Vec<_>>();

            if parts.is_empty() {
                None
            } else {
                Some(parts.join(""))
            }
        }
        _ => None,
    }
}

fn extract_openai_delta_reasoning_content(delta: &Value) -> Option<String> {
    extract_openai_delta_reasoning_value(delta)
        .as_ref()
        .and_then(extract_reasoning_text_from_value)
}

fn extract_openai_delta_reasoning_value(delta: &Value) -> Option<Value> {
    delta.get("reasoning_content").cloned()
}

#[cfg(test)]
mod adr0055_tests {
    use super::*;
    use super::super::*;

    /// ADR 0055 P0-2：纯工具调用响应（只有 tool_calls 增量、无 text/reasoning）也必须发出
    /// 一次 `StreamStart`，否则 ttft 永久缺失、速度分母退化成整段耗时。
    #[test]
    fn stream_start_emitted_for_tool_call_only_chunk() {
        let mut acc = OpenAiSseAccumulator::default();
        let payload = r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"Read","arguments":"{\"path\":"}}]}}]}"#;
        let mut seen: Vec<ProviderStreamChunk> = Vec::new();
        let mut on_delta = |chunk: ProviderStreamChunk| seen.push(chunk);
        acc.push_payload(payload, &mut on_delta).expect("chunk 必须可解析");
        assert_eq!(
            seen,
            vec![ProviderStreamChunk::StreamStart],
            "首个 SSE 事件必须恰好发出一次 StreamStart，且不得产生任何内容增量"
        );
    }

    /// 首包自带内容时**不**发 `StreamStart`：既有「内容增量顺序」契约零变更
    /// （时点已由首个 Text 增量采集，无需额外信号）。
    #[test]
    fn no_stream_start_when_first_chunk_carries_content() {
        let mut acc = OpenAiSseAccumulator::default();
        let first = r#"{"choices":[{"delta":{"content":"你好"}}]}"#;
        let second = r#"{"choices":[{"delta":{"content":"世界"}}]}"#;
        let mut seen: Vec<ProviderStreamChunk> = Vec::new();
        let mut on_delta = |chunk: ProviderStreamChunk| seen.push(chunk);
        acc.push_payload(first, &mut on_delta).unwrap();
        acc.push_payload(second, &mut on_delta).unwrap();
        assert_eq!(
            seen,
            vec![
                ProviderStreamChunk::Text("你好".to_string()),
                ProviderStreamChunk::Text("世界".to_string()),
            ]
        );
    }

    /// 首个内容增量之后再来的工具调用块不会补发 `StreamStart`（幂等：全流至多一次且只在开头）。
    #[test]
    fn stream_start_is_emitted_at_most_once() {
        let mut acc = OpenAiSseAccumulator::default();
        let tool_only = r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"Run","arguments":"{}"}}]}}]}"#;
        let mut seen: Vec<ProviderStreamChunk> = Vec::new();
        let mut on_delta = |chunk: ProviderStreamChunk| seen.push(chunk);
        acc.push_payload(tool_only, &mut on_delta).unwrap();
        acc.push_payload(tool_only, &mut on_delta).unwrap();
        assert_eq!(seen, vec![ProviderStreamChunk::StreamStart]);
    }

    /// 同一 SSE chunk 同时携带 `reasoning_content` 与 `content` 时，必须先发 Reasoning 再发 Text，
    /// 避免在思考收尾边界将「先思考后正文」契约倒置。
    #[test]
    fn same_chunk_reasoning_and_content_emits_reasoning_before_text() {
        let payload = r#"{"choices":[{"delta":{"reasoning_content":".","content":"已快"}}]}"#;

        let mut acc = OpenAiSseAccumulator::default();
        let mut live_seen: Vec<ProviderStreamChunk> = Vec::new();
        let mut live_on_delta = |chunk: ProviderStreamChunk| live_seen.push(chunk);
        acc.push_payload(payload, &mut live_on_delta).unwrap();
        assert_eq!(
            live_seen,
            vec![
                ProviderStreamChunk::Reasoning(".".to_string()),
                ProviderStreamChunk::Text("已快".to_string()),
            ]
        );

        let raw_sse = format!("data: {payload}\n\ndata: [DONE]\n\n");
        let mut replay_seen: Vec<ProviderStreamChunk> = Vec::new();
        let mut replay_on_delta = |chunk: ProviderStreamChunk| replay_seen.push(chunk);
        collect_openai_sse_message(&raw_sse, &mut replay_on_delta).unwrap();
        assert_eq!(
            replay_seen,
            vec![
                ProviderStreamChunk::Reasoning(".".to_string()),
                ProviderStreamChunk::Text("已快".to_string()),
            ]
        );
    }
}

#[cfg(test)]
mod dsml_sse_tests {
    use super::*;

    fn test_provider_request() -> ProviderRequest {
        ProviderRequest {
            model: "deepseek-free".to_string(),
            input: Vec::new(),
            images: Vec::new(),
            native_messages: Vec::new(),
            observation: ProviderRequestObservation::default(),
            temperature: 0.0,
            max_output_tokens: 1024,
        }
    }

    fn sse_lines_from_content_chunks(reasoning: &str, chunks: &[&str]) -> String {
        let mut raw = String::new();
        raw.push_str(&format!(
            "data: {}\n\n",
            json!({"choices": [{"delta": {"reasoning_content": reasoning}}]})
        ));
        for chunk in chunks {
            raw.push_str(&format!(
                "data: {}\n\n",
                json!({"choices": [{"delta": {"content": chunk}}]})
            ));
        }
        raw.push_str("data: [DONE]\n\n");
        raw
    }

    #[test]
    fn sse_stream_recovers_split_single_pipe_dsml_tool_call_without_leaking_text() {
        let chunks = [
            "<",
            "｜DSML｜function_calls>\n<｜DSML｜invoke name=\"Run\">\n<",
            "｜DSML｜parameter name=\"command\"",
            " string=\"true\">gh pr checks 175 2>&1 | sed 's#https://[^ ]*##g'<",
            "/｜DSML｜parameter>\n<｜DSML｜parameter name=\"description\" string=\"true\">查看 PR 检查</｜DSML｜parameter>\n",
            "<｜DSML｜parameter name=\"timeoutMs\" string=\"false\">120000</｜DSML｜parameter>\n</｜DSML｜invoke>\n</｜DSML｜function_calls>",
        ];
        let raw_sse = sse_lines_from_content_chunks(
            "I need to check status differently — use gh pr checks (non-watch) via Run.",
            &chunks,
        );
        let mut deltas = Vec::new();
        let message = collect_openai_sse_message_from_reader(
            std::io::Cursor::new(raw_sse.as_bytes()),
            "unit-test",
            &mut |chunk| deltas.push(chunk),
        )
        .expect("完整 DSML 流必须成功还原为工具调用");

        assert!(
            deltas
                .iter()
                .all(|chunk| !matches!(chunk, ProviderStreamChunk::Text(_))),
            "纯 DSML 流不得发出任何 Text 增量或占位符: {deltas:?}"
        );
        assert!(
            deltas
                .iter()
                .any(|chunk| matches!(chunk, ProviderStreamChunk::Reasoning(_))),
            "思考增量必须保留: {deltas:?}"
        );
        assert!(
            message.output_text.is_empty(),
            "还原后 output_text 必须为空: {:?}",
            message.output_text
        );
        assert_eq!(message.tool_calls.len(), 1);
        let call = &message.tool_calls[0];
        assert_eq!(call.name, "Run");
        assert!(
            call.call_id
                .as_deref()
                .is_some_and(|id| id.starts_with("call_dsml_")),
            "恢复出的 ToolCall 必须带 call_dsml_ 标识: {:?}",
            call.call_id
        );
        assert_eq!(
            call.arguments,
            json!({
                "command": "gh pr checks 175 2>&1 | sed 's#https://[^ ]*##g'",
                "description": "查看 PR 检查",
                "timeoutMs": 120000
            })
        );
    }

    #[test]
    fn sse_stream_malformed_dsml_only_returns_error() {
        let chunks = [
            "<｜DSML｜function_calls>\n",
            "<｜DSML｜invoke name=\"Run\">\n",
            "<｜DSML｜parameter name=\"command\" string=\"true\">cargo test",
        ];
        let raw_sse = sse_lines_from_content_chunks("thinking", &chunks);
        let mut deltas = Vec::new();
        let err = collect_openai_sse_message_from_reader(
            std::io::Cursor::new(raw_sse.as_bytes()),
            "unit-test",
            &mut |chunk| deltas.push(chunk),
        )
        .expect_err("纯畸形/未闭合 DSML 流必须 fail-closed 返回错误");

        assert!(err.contains("DSML"), "错误文案必须指明 DSML 失败: {err}");
        assert!(
            deltas
                .iter()
                .all(|chunk| !matches!(chunk, ProviderStreamChunk::Text(_))),
            "畸形流同样不得泄露任何文本增量: {deltas:?}"
        );
    }

    #[test]
    fn sse_stream_prefers_native_tool_calls_and_strips_dsml_content() {
        let raw_sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"准备检查。\\n<｜DSML｜function_calls>\\n<｜DSML｜invoke name=\\\"Write\\\"><｜DSML｜parameter name=\\\"path\\\">bad</｜DSML｜parameter></｜DSML｜invoke>\\n</｜DSML｜function_calls>\",\"tool_calls\":[{\"index\":0,\"id\":\"call_native_1\",\"function\":{\"name\":\"Read\",\"arguments\":\"{\\\"path\\\":\\\"README.md\\\"}\"}}]}}]}\n\n",
            "data: [DONE]\n\n"
        );
        let mut deltas = Vec::new();
        let message = collect_openai_sse_message_from_reader(
            std::io::Cursor::new(raw_sse.as_bytes()),
            "unit-test",
            &mut |chunk| deltas.push(chunk),
        )
        .expect("存在原生 tool_calls 时必须成功");

        assert_eq!(message.output_text, "准备检查。\n");
        assert_eq!(message.tool_calls.len(), 1);
        assert_eq!(message.tool_calls[0].call_id.as_deref(), Some("call_native_1"));
        assert_eq!(message.tool_calls[0].name, "Read");
        assert_eq!(message.tool_calls[0].arguments, json!({"path": "README.md"}));
    }

    #[test]
    fn sse_stream_preserves_trailing_plain_angle_bracket_on_finish() {
        let raw_sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"x \"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"<\"}}]}\n\n",
            "data: [DONE]\n\n"
        );
        let mut deltas = Vec::new();
        let message = collect_openai_sse_message_from_reader(
            std::io::Cursor::new(raw_sse.as_bytes()),
            "unit-test",
            &mut |chunk| deltas.push(chunk),
        )
        .expect("普通末尾尖括号不得丢失");

        assert_eq!(message.output_text, "x <");
        assert_eq!(
            deltas,
            vec![
                ProviderStreamChunk::Text("x ".to_string()),
                ProviderStreamChunk::Text("<".to_string()),
            ]
        );
    }

    #[test]
    fn sync_response_and_decision_strip_dsml_and_recover_tool_calls() {
        let req = test_provider_request();
        let dsml = concat!(
            "<｜DSML｜function_calls>\n",
            "<｜DSML｜invoke name=\"Run\">\n",
            "<｜DSML｜parameter name=\"command\" string=\"true\">git status</｜DSML｜parameter>\n",
            "</｜DSML｜invoke>\n",
            "</｜DSML｜function_calls>"
        );
        let message = json!({
            "role": "assistant",
            "content": dsml,
            "reasoning_content": "run git status"
        });
        let payload = json!({
            "choices": [{"message": message.clone()}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 20, "total_tokens": 30}
        });

        let resp = parse_openai_sync_response(&req, &payload, &message, "test-sync")
            .expect("sync response 必须成功还原 DSML");
        assert!(resp.output_text.is_empty());
        assert_eq!(resp.tool_calls.len(), 1);
        assert_eq!(resp.tool_calls[0].name, "Run");
        assert_eq!(resp.tool_calls[0].arguments, json!({"command": "git status"}));
        let assistant_msg = resp.assistant_message.expect("assistant_message 必须存在");
        assert!(
            assistant_msg["content"].is_null(),
            "重建后的 assistant_message.content 不得残留 DSML 原文: {assistant_msg}"
        );
        assert_eq!(assistant_msg["tool_calls"][0]["function"]["name"], "Run");

        let decision = parse_openai_sync_decision(&req, &payload, &message)
            .expect("sync decision 必须成功还原 DSML");
        assert!(decision.output_text.is_empty());
        assert_eq!(decision.tool_calls.len(), 1);
        assert_eq!(decision.tool_calls[0].name, "Run");
    }

    #[test]
    fn sse_stream_errors_when_finish_reason_is_length() {
        let raw_sse = "data: {\"choices\":[{\"delta\":{\"content\":\"{\\\"pass\\\":\"},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n";
        let err = collect_openai_sse_message_from_reader(
            std::io::Cursor::new(raw_sse.as_bytes()),
            "unit-test",
            &mut |_| {},
        )
        .expect_err("finish_reason=length 必须显式报截断错误");
        assert!(err.contains("输出被截断"), "错误文案必须指明截断: {err}");
    }

    #[test]
    fn sse_stream_errors_on_eof_without_done_or_finish_reason() {
        let raw_sse = "data: {\"choices\":[{\"delta\":{\"content\":\"{\\\"pass\\\":\"}}]}\n\n";
        let err = collect_openai_sse_message_from_reader(
            std::io::Cursor::new(raw_sse.as_bytes()),
            "unit-test",
            &mut |_| {},
        )
        .expect_err("缺少 [DONE] 且无 finish_reason 的 EOF 必须报提前结束");
        assert!(err.contains("提前结束"), "错误文案必须指明流提前结束: {err}");
    }

    #[test]
    fn sse_stream_accepts_finish_reason_terminal_without_done_sentinel() {
        let raw_sse = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n";
        let message = collect_openai_sse_message_from_reader(
            std::io::Cursor::new(raw_sse.as_bytes()),
            "unit-test",
            &mut |_| {},
        )
        .expect("finish_reason=stop 即正常终态，缺 [DONE] 不得误报");
        assert_eq!(message.output_text, "ok");
    }
}

#[cfg(test)]
#[path = "openai_sse_diag_tests.rs"]
mod openai_sse_diag_tests;
