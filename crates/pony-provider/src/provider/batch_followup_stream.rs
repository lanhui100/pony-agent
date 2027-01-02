use super::{
    normalize_openai_messages, openai_followup_messages_for_tool_results_with_vision,
    openai_messages_with_tool_result_with_vision, preview_text, provider_log,
    provider_native_assistant_message_with_reasoning_value,
    provider_native_assistant_tool_call_message_with_reasoning_value,
    provider_native_assistant_tool_calls_message_with_reasoning_value,
    retry_provider_followup_stream_timeout_with_policy, text_if_present, ProviderManager,
    ProviderProtocol, ProviderRequest, ProviderResponse, ProviderStreamChunk, ProviderStreamGuard,
};
use pony_protocol::tool_contract::{ToolCall, ToolDefinition, ToolResult};
use serde_json::Value;

impl ProviderManager {
    pub(super) fn sanitize_tool_result<'a>(
        &self,
        tool_result: &'a ToolResult,
    ) -> std::borrow::Cow<'a, ToolResult> {
        if !self.supports_image_input() && !tool_result.images.is_empty() {
            provider_log(format!(
                "warn: non-vision model {} received {} tool_result images; stripping for safety",
                self.model(),
                tool_result.images.len()
            ));
            let mut stripped = tool_result.clone();
            stripped.images.clear();
            std::borrow::Cow::Owned(stripped)
        } else {
            std::borrow::Cow::Borrowed(tool_result)
        }
    }

    pub(super) fn sanitize_tool_results<'a>(
        &self,
        results: &'a [ToolResult],
    ) -> std::borrow::Cow<'a, [ToolResult]> {
        if !self.supports_image_input() && results.iter().any(|r| !r.images.is_empty()) {
            let count: usize = results.iter().map(|r| r.images.len()).sum();
            provider_log(format!(
                "warn: non-vision model {} received {} batch tool_result images; stripping for safety",
                self.model(),
                count
            ));
            let stripped: Vec<ToolResult> = results
                .iter()
                .map(|r| {
                    let mut c = r.clone();
                    c.images.clear();
                    c
                })
                .collect();
            std::borrow::Cow::Owned(stripped)
        } else {
            std::borrow::Cow::Borrowed(results)
        }
    }

    /// D2/2026-11-27 修订：批量工具结果 followup（流式入口）。
    ///
    /// 分派顺序：
    /// 1) 长度不匹配 / 空集合 ⇒ 立刻 `Err`（零 HTTP）；
    /// 2) `calls.len() == 1` ⇒ 逐字委派既有 1:1 流式入口；
    /// 3) `!supports_streaming` ⇒ 走同步 `continue_with_tool_results` 并整段回放；
    /// 4) `supports_streaming && N > 1` ⇒ 走真流式 SSE 通道（不回退 45s 同步通道）。
    #[expect(
        clippy::too_many_arguments,
        reason = "沿用 provider tool followup 既有签名形状"
    )]
    pub fn continue_with_tool_results_stream<F>(
        &self,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
        accumulated_messages: &mut Vec<Value>,
        assistant_message: Option<&Value>,
        calls: &[ToolCall],
        results: &[ToolResult],
        on_delta: F,
    ) -> Result<ProviderResponse, String>
    where
        F: FnMut(ProviderStreamChunk),
    {
        self.continue_with_tool_results_stream_bounded(
            &ProviderStreamGuard::without_cancel(),
            request,
            tools,
            accumulated_messages,
            assistant_message,
            calls,
            results,
            on_delta,
        )
    }

    /// 带取消守卫的批量工具结果流式 followup 入口。
    #[expect(
        clippy::too_many_arguments,
        reason = "沿用 provider tool followup 既有签名形状"
    )]
    pub fn continue_with_tool_results_stream_bounded<F>(
        &self,
        guard: &ProviderStreamGuard<'_>,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
        accumulated_messages: &mut Vec<Value>,
        assistant_message: Option<&Value>,
        calls: &[ToolCall],
        results: &[ToolResult],
        mut on_delta: F,
    ) -> Result<ProviderResponse, String>
    where
        F: FnMut(ProviderStreamChunk),
    {
        if calls.len() != results.len() {
            return Err(format!(
                "tool_calls/tool_results length mismatch: calls={} results={}",
                calls.len(),
                results.len()
            ));
        }
        if calls.is_empty() {
            return Err("tool_calls/tool_results must not be empty".to_string());
        }
        if calls.len() == 1 {
            return self.continue_with_tool_result_stream_bounded(
                guard,
                request,
                tools,
                accumulated_messages,
                assistant_message,
                &calls[0],
                &results[0],
                on_delta,
            );
        }

        let request_cow = self.sanitize_request(request);
        let request = request_cow.as_ref();
        let results_cow = self.sanitize_tool_results(results);
        let results = results_cow.as_ref();
        if !self.config.capabilities.supports_streaming {
            let response = match self.continue_with_tool_results(
                request,
                tools,
                accumulated_messages,
                assistant_message,
                calls,
                results,
            ) {
                Ok(response) => response,
                Err(error) => {
                    let cancelled = guard.cancel_requested()
                        || error.starts_with(ProviderStreamGuard::CANCELLED_ERROR_CODE);
                    let emitted_visible = false;
                    if !cancelled && !emitted_visible {
                        self.maybe_log_deferred_stream_failover(
                            "continue_with_tool_results_stream_bounded",
                            &error,
                        );
                    }
                    return Err(error);
                }
            };
            replay_sync_response_as_deltas(&response, &mut on_delta);
            return Ok(response);
        }

        self.dispatch_followup_stream_bounded(
            guard,
            request,
            tools,
            accumulated_messages,
            assistant_message,
            calls,
            results,
            on_delta,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "沿用 provider tool followup 既有签名形状"
    )]
    pub(super) fn dispatch_followup_stream_bounded<F>(
        &self,
        guard: &ProviderStreamGuard<'_>,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
        accumulated_messages: &mut Vec<Value>,
        assistant_message: Option<&Value>,
        calls: &[ToolCall],
        results: &[ToolResult],
        mut on_delta: F,
    ) -> Result<ProviderResponse, String>
    where
        F: FnMut(ProviderStreamChunk),
    {
        // 会话级粘性路由（流式工具跟进）：保持同回合内与 decide 一致的目标模型。
        if let Some((cache_key, pinned)) = self.pinned_session_target(request) {
            let base_messages = accumulated_messages.clone();
            let (hop_manager, hop_request) = self.build_failover_hop(&pinned, request, None);
            let mut saw_visible = false;
            let (sticky_res, raw_error) = hop_manager.dispatch_followup_stream_bounded_inner(
                guard,
                &hop_request,
                tools,
                accumulated_messages,
                assistant_message,
                calls,
                results,
                |chunk| {
                    if matches!(chunk, ProviderStreamChunk::Text(_)) {
                        saw_visible = true;
                    }
                    on_delta(chunk);
                },
            );
            match sticky_res {
                Ok(response) => {
                    self.cooldown_registry()
                        .pin_session_failover(cache_key, &self.config, &pinned);
                    return Ok(response);
                }
                Err(err) => {
                    let cancelled = guard.cancel_requested()
                        || err.starts_with(ProviderStreamGuard::CANCELLED_ERROR_CODE);
                    if cancelled {
                        return Err(err);
                    }
                    self.cooldown_registry()
                        .clear_session_failover(cache_key, &self.config);
                    let verdict_source = raw_error.as_deref().unwrap_or(err.as_str());
                    if saw_visible || !crate::retry::failover_eligible(verdict_source) {
                        return Err(err);
                    }
                    *accumulated_messages = base_messages;
                }
            }
        }
        self.dispatch_followup_stream_bounded_inner(
            guard,
            request,
            tools,
            accumulated_messages,
            assistant_message,
            calls,
            results,
            on_delta,
        )
        .0
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "沿用 provider tool followup 既有签名形状"
    )]
    fn dispatch_followup_stream_bounded_inner<F>(
        &self,
        guard: &ProviderStreamGuard<'_>,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
        accumulated_messages: &mut Vec<Value>,
        assistant_message: Option<&Value>,
        calls: &[ToolCall],
        results: &[ToolResult],
        mut on_delta: F,
    ) -> (Result<ProviderResponse, String>, Option<String>)
    where
        F: FnMut(ProviderStreamChunk),
    {
        if calls.len() == 1 && results.len() == 1 {
            let tool_call = &calls[0];
            let tool_result = &results[0];
            provider_log(format!(
                "followup:start mode=stream requested={} provider={} protocol={} model={} tool={} tool_status={} tool_output_preview={} ",
                self.config.requested_name,
                self.config.provider_name,
                self.protocol_label(),
                request.model,
                tool_call.name,
                tool_result.status,
                preview_text(&tool_result.output, 160)
            ));
        } else {
            provider_log(format!(
                "followup:start mode=stream requested={} provider={} protocol={} model={} calls={} ",
                self.config.requested_name,
                self.config.provider_name,
                self.protocol_label(),
                request.model,
                calls.len()
            ));
        }
        if self.config.api_key.is_none() {
            let error = format!(
                "provider {} missing API key; please save a key in the model config page (field: {}).",
                self.config.provider_name, self.config.api_key_env_var
            );
            provider_log(format!("followup:error {error}"));
            return (Err(error), None);
        }

        let entry = if calls.len() == 1 && results.len() == 1 {
            "continue_with_tool_result_stream_bounded"
        } else {
            "continue_with_tool_results_stream_bounded"
        };
        let mut raw_error: Option<String> = None;
        // 跨 attempt / 跨协议累计：一旦发出可见 Text 增量即置位，既禁止自动重试重复上屏，
        // 也表明流式安全已永久禁止换手（不再误报为「换手已推迟」）。
        let emitted_visible = std::cell::Cell::new(false);
        let result = match self.config.protocol {
            ProviderProtocol::OpenAiCompletions | ProviderProtocol::OpenAiResponses => {
                // 流式断流/超时等网络瞬态错误允许退避重试；仅在用户显式取消或发出可见文本后放弃。
                let on_delta_cell = std::cell::RefCell::new(on_delta);
                // PA-174 F1 的**流式对偶**：每次尝试前重置为入口时的 pristine 快照，
                // 避免重试向 `accumulated_messages` 尾部重复追加 `assistant + tool`。
                let base_messages = accumulated_messages.clone();
                retry_provider_followup_stream_timeout_with_policy(
                    "followup_stream",
                    &self.policy,
                    || {
                        accumulated_messages.clone_from(&base_messages);
                        let mut delta_sink = on_delta_cell.borrow_mut();
                        let mut record_visible = |chunk: ProviderStreamChunk| {
                            if matches!(chunk, ProviderStreamChunk::Text(_)) {
                                emitted_visible.set(true);
                            }
                            delta_sink(chunk);
                        };
                        let outcome = match self.config.protocol {
                            ProviderProtocol::OpenAiResponses => self
                                .send_responses_tool_followup_stream_request(
                                    guard,
                                    request,
                                    tools,
                                    accumulated_messages,
                                    assistant_message,
                                    calls,
                                    results,
                                    &mut record_visible,
                                ),
                            _ => self.send_openai_tool_followup_stream_request(
                                guard,
                                request,
                                tools,
                                accumulated_messages,
                                assistant_message,
                                calls,
                                results,
                                &mut record_visible,
                            ),
                        };
                        if let Err(error) = &outcome {
                            raw_error = Some(error.clone());
                        }
                        outcome
                    },
                    &|| guard.cancel_requested() || emitted_visible.get(),
                )
            }
            ProviderProtocol::AnthropicMessages => {
                let mut record_visible = |chunk: ProviderStreamChunk| {
                    if matches!(chunk, ProviderStreamChunk::Text(_)) {
                        emitted_visible.set(true);
                    }
                    on_delta(chunk);
                };
                self.send_anthropic_tool_followup_stream_request(
                    guard,
                    request,
                    tools,
                    accumulated_messages,
                    assistant_message,
                    calls,
                    results,
                    &mut record_visible,
                )
            }
        };
        if let Err(error) = &result {
            let cancelled = guard.cancel_requested()
                || error.starts_with(ProviderStreamGuard::CANCELLED_ERROR_CODE);
            if !cancelled && !emitted_visible.get() {
                let verdict_source = raw_error.as_deref().unwrap_or(error.as_str());
                self.maybe_log_deferred_stream_failover(entry, verdict_source);
            }
        }
        (result, raw_error)
    }
}

/// 将非流式回填响应按 `reasoning -> text` 顺序回放为增量事件（用于 `!supports_streaming` 分支）。
pub(super) fn replay_sync_response_as_deltas<F>(response: &ProviderResponse, on_delta: &mut F)
where
    F: FnMut(ProviderStreamChunk),
{
    if let Some(reasoning_content) = response.reasoning_content.clone() {
        on_delta(ProviderStreamChunk::Reasoning(reasoning_content));
    }
    on_delta(ProviderStreamChunk::Text(response.output_text.clone()));
}

/// 为 OpenAI 流式 followup（1:1 与批量共用）构造标准化消息转录并更新 `accumulated_messages`。
#[expect(clippy::fn_params_excessive_bools, reason = "image inclusion toggle")]
pub(super) fn build_openai_followup_stream_messages(
    request: &ProviderRequest,
    accumulated_messages: &mut Vec<Value>,
    assistant_message: Option<&Value>,
    calls: &[ToolCall],
    results: &[ToolResult],
    supports_image_input: bool,
) -> Result<Vec<Value>, String> {
    if calls.len() == 1 && results.len() == 1 {
        Ok(normalize_openai_messages(openai_messages_with_tool_result_with_vision(
            request,
            accumulated_messages,
            assistant_message,
            &calls[0],
            &results[0],
            supports_image_input,
        )))
    } else {
        openai_followup_messages_for_tool_results_with_vision(
            request,
            accumulated_messages,
            assistant_message,
            calls,
            results,
            supports_image_input,
        )
    }
}

/// 按流式响应中的完整 `tool_calls` 列表（无则回落单值）构造 OpenAI native assistant 消息。
pub(super) fn build_openai_stream_assistant_message(
    output_text: &str,
    reasoning_content_value: Option<&Value>,
    tool_call: Option<&ToolCall>,
    tool_calls: &[ToolCall],
) -> Value {
    if !tool_calls.is_empty() {
        provider_native_assistant_tool_calls_message_with_reasoning_value(
            text_if_present(output_text),
            reasoning_content_value,
            tool_calls,
        )
    } else if let Some(call) = tool_call {
        provider_native_assistant_tool_call_message_with_reasoning_value(
            text_if_present(output_text),
            reasoning_content_value,
            call,
        )
    } else {
        provider_native_assistant_message_with_reasoning_value(output_text, reasoning_content_value)
    }
}
