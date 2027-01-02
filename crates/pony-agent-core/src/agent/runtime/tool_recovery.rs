use super::{json, ProviderRequest, Value, ToolTurnHopRecord, ToolCall, BuildContextObservation, RecoveredToolFollowup, provider_followup_with_mode, ProviderLatencyKind, provider_native_assistant_message_with_reasoning_value, provider_native_assistant_message_with_reasoning, build_provider_call_cache_record, ProviderRequestKind, ProviderCallRetryMeta, ExecutionControlRegistry, TurnEventSink, Rc, Cell, Instant, RefCell, StreamReasoningBatcher, provider_followup_stream_with_mode, ProviderStreamChunk, emit_lightweight_delta, preview_text, ProviderResponse, TokenUsage, provider_native_user_message, ProviderEventMeta, TurnToolActivity, AgentRuntime, ProviderManager, runtime_log, provider_native_tool_results_messages_for_protocol, provider_native_assistant_tool_calls_message_for_protocol};
// F3：读线程侧的 delta 时间窗聚合器（定义在 `runtime::turn_stream`，两条流式路径共用
// 同一实现，避免节流口径二次演化）。
use super::stream_support::StreamDeltaCoalescer;
// D1-1（ADR 0123 补充 r2）：中断注记的**单一真源**在 `agent::session::store`——
// 与 `is_interrupt_placeholder_text` 的整句判据共用同一字面量，本模块不再保留私有副本。
use crate::agent::session::{UPSTREAM_INTERRUPTED_NOTE, USER_CANCELLED_NOTE};

#[expect(clippy::too_many_arguments, reason = "explicit parameter list preserves stable internal/public call-site contract")]
pub(super) fn recover_tool_followup_completion<P: crate::agent::provider::ProviderClient>(
    provider: &P,
    planning_request: &ProviderRequest,
    accumulated_messages: &mut Vec<Value>,
    hop_records: &[ToolTurnHopRecord],
    blocked_tool_call: &ToolCall,
    blocked_assistant_message: Option<&Value>,
    recovery_reason: &str,
    context_observation: &BuildContextObservation,
) -> RecoveredToolFollowup {
    let recovery_request = build_tool_followup_recovery_request(planning_request);
    let synthetic_tool_result =
        build_tool_followup_recovery_tool_result(blocked_tool_call, hop_records, recovery_reason);
    // F2（重试窗口纯净）：账本起点即 per-call 计时起点；重试/退避在
    // `provider_followup_with_mode` 内部（followup 作用域还会切 20s/40s 限流退避），
    // 不共源就会被算进 dur。
    let started_at = crate::agent::retry::begin_provider_attempt_window();
    let mut response = provider_followup_with_mode(
        provider,
        &recovery_request,
        &[],
        accumulated_messages,
        blocked_assistant_message,
        blocked_tool_call,
        &synthetic_tool_result,
        crate::agent::turn_flow::LlmRequestMode::ToolRecovery,
    )
    .unwrap_or_else(|error| {
        build_local_tool_followup_recovery_response(&synthetic_tool_result, hop_records, &error)
    });
    // 同步恢复调用无首包观测（`BufferedResponse`）⇒ 只结算 dur，不伪造 ttft。
    // wave-acp-delegate C5.1：账本（window）整体保留，重试元数据随记录落盘。
    let pure_call_window = crate::agent::retry::take_pure_call_window(started_at, None);
    let duration_ms = pure_call_window.duration_ms;
    let provider_source_snapshot = response.provider_source.clone();
    let provider_mode_snapshot = response.provider_mode.clone();
    let token_usage_snapshot = response.token_usage.clone();
    let latency_kind = if response.provider_source == "provider_followup_sync" {
        ProviderLatencyKind::BufferedResponse
    } else {
        ProviderLatencyKind::Unknown
    };

    if response.tool_call.is_some() {
        response.fallback_reason = merge_fallback_reason(
            response.fallback_reason.clone(),
            Some("tool_followup_recovery_dropped_redundant_tool_call".to_string()),
        );
        response.tool_call = None;
        // 兜底：若模型未产出可读文本，注入本地总结（避免"拦截后零产出"）
        if response.output_text.trim().is_empty() {
            response.output_text = build_local_recovery_fallback_text(&synthetic_tool_result, hop_records);
        }
        response.assistant_message = Some(match response.reasoning_content_value.as_ref() {
            Some(reasoning_value) => provider_native_assistant_message_with_reasoning_value(
                &response.output_text,
                Some(reasoning_value),
            ),
            None => provider_native_assistant_message_with_reasoning(
                &response.output_text,
                response.reasoning_content.as_deref(),
            ),
        });
    }

    RecoveredToolFollowup {
        response,
        provider_call_record: build_provider_call_cache_record(
            ProviderRequestKind::ToolFollowup,
            Some(provider_source_snapshot.as_str()),
            Some(provider_mode_snapshot.as_str()),
            // wave-54 C4：恢复路径无协议信息（ProviderResponse 不带 protocol_label）⇒
            // 不臆造口径，按非 anthropic 规则（input 已含缓存命中）。
            None, Some(provider.model()), // 归因：恢复调用即当前 provider 生效模型。
            token_usage_snapshot.as_ref(),
            None,
            Some(duration_ms),
            latency_kind,
            Some(context_observation),
            ProviderCallRetryMeta::from_window(pure_call_window.window.as_ref()),
        ),
    }
}


pub(super) enum StreamToolRecoveryOutcome {
    Recovered(Box<RecoveredToolFollowup>),
    Cancelled { partial_text: String },
}

fn is_recovery_stream_cancelled(
    control: &ExecutionControlRegistry,
    turn_id: &str,
    error: Option<&str>,
) -> bool {
    super::turn_runner::should_cancel_turn(control, turn_id)
        || error.is_some_and(|e| {
            e.starts_with(crate::agent::provider::ProviderStreamGuard::CANCELLED_ERROR_CODE)
        })
}

#[expect(clippy::too_many_arguments, reason = "保持既有内部调用签名以维持跨模块契约")]
#[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
#[expect(clippy::cast_possible_truncation, reason = "领域数值范围受限（时间戳/长度/终端坐标），截断转换在契约边界内安全")]
pub(super) fn recover_tool_followup_completion_stream<P: crate::agent::provider::ProviderClient>(
    sink: &impl TurnEventSink, control: &ExecutionControlRegistry, provider: &P,
    planning_request: &ProviderRequest, accumulated_messages: &mut Vec<Value>,
    hop_records: &[ToolTurnHopRecord], blocked_tool_call: &ToolCall,
    blocked_assistant_message: Option<&Value>, recovery_reason: &str,
    context_observation: &BuildContextObservation, turn_id: &str, session_id: Option<String>,
    first_token_latency: &Rc<Cell<Option<u64>>>, turn_started_at: &Instant,
) -> StreamToolRecoveryOutcome {
    if is_recovery_stream_cancelled(control, turn_id, None) {
        return StreamToolRecoveryOutcome::Cancelled { partial_text: String::new() };
    }
    let recovery_request = build_tool_followup_recovery_request(planning_request);
    let synthetic_tool_result =
        build_tool_followup_recovery_tool_result(blocked_tool_call, hop_records, recovery_reason);
    // F2（重试窗口纯净）：账本起点即 per-call 计时起点（同上，同步恢复路径）。
    let started_at = crate::agent::retry::begin_provider_attempt_window();
    let started_at_for_emit = started_at;
    let call_first_token_latency = Rc::new(Cell::new(None));
    let call_first_token_latency_for_emit = Rc::clone(&call_first_token_latency);
    let first_token_latency_for_emit = Rc::clone(first_token_latency);
    let reasoning_batcher = Rc::new(RefCell::new(StreamReasoningBatcher::default()));
    let reasoning_batcher_for_emit = Rc::clone(&reasoning_batcher);
    let turn_id_for_emit = turn_id.to_string();
    let session_id_for_emit = session_id.clone();
    let turn_started_at_for_latency = *turn_started_at;
    let emitted_text_ref = Rc::new(RefCell::new(String::new()));
    let emitted_reasoning_chars_ref = Rc::new(Cell::new(0usize));
    let emitted_text_for_emit = Rc::clone(&emitted_text_ref);
    let emitted_reasoning_chars_for_emit = Rc::clone(&emitted_reasoning_chars_ref);
    // F3：读线程侧的时间窗聚合器（替代旧的 `last_emit` + 内联 sleep 节流）。
    let delta_coalescer = Rc::new(RefCell::new(StreamDeltaCoalescer::new()));
    let delta_coalescer_for_emit = Rc::clone(&delta_coalescer);

    let mut response = match provider_followup_stream_with_mode(
        provider,
        &recovery_request,
        &[],
        accumulated_messages,
        blocked_assistant_message,
        blocked_tool_call,
        &synthetic_tool_result,
        move |delta| {
            // ADR 0055 P0-2：首包时点信号（StreamStart）不承载内容，也**不参与** UI 首字延迟口径——
            // 此处提前返回，UI 的 `first_token_latency` 语义仍是「首个内容增量」；trace span 侧
            // 的 `llm.call.ttft_ms` 由 `turn_flow` 的独立 `on_delta` 采集，不受本处影响。
            if matches!(delta, ProviderStreamChunk::StreamStart) {
                return;
            }
            // 单次时钟采样：保证 call TTFT ≤ turn TTFT 的数学不变式，
            // 避免两次独立 elapsed() 采样点漂移导致的时序反转 flake。
            let latency = if call_first_token_latency_for_emit.get().is_none()
                || first_token_latency_for_emit.get().is_none()
            {
                let now = Instant::now();
                let mut latency: Option<u64> = None;
                if call_first_token_latency_for_emit.get().is_none() {
                    let value = now.duration_since(started_at_for_emit).as_millis() as u64;
                    call_first_token_latency_for_emit.set(Some(value));
                }
                if first_token_latency_for_emit.get().is_none() {
                    let value = now
                        .duration_since(turn_started_at_for_latency)
                        .as_millis() as u64;
                    first_token_latency_for_emit.set(Some(value));
                    latency = Some(value);
                }
                latency
            } else {
                None
            };
            match delta {
                ProviderStreamChunk::StreamStart => {
                    // ADR 0055 P0-2：首包时点信号，无内容（已在闭包入口提前返回，此臂仅为穷尽性）。
                }
                ProviderStreamChunk::Text(text) => {
                    if let Some(reasoning) = reasoning_batcher_for_emit.borrow_mut().flush() {
                        delta_coalescer_for_emit.borrow_mut().push(
                            None,
                            Some(reasoning),
                            latency,
                        );
                    }
                    emitted_text_for_emit.borrow_mut().push_str(&text);
                    delta_coalescer_for_emit
                        .borrow_mut()
                        .push(Some(text), None, latency);
                }
                ProviderStreamChunk::Reasoning(reasoning) => {
                    if let Some(buffered_reasoning) =
                        reasoning_batcher_for_emit.borrow_mut().push(reasoning)
                    {
                        delta_coalescer_for_emit.borrow_mut().push(
                            None,
                            Some(buffered_reasoning),
                            latency,
                        );
                    }
                }
            }
            // F3（I1/I3）：只做一次时间戳比较；窗口内的内容留在 pending，
            // **不 sleep、不等客户端消费**。`sink.emit` 内联且契约=非阻塞投递
            // （慢 sink 会串进读循环，属已知限制，见 `turn_stream.rs` 文件头）。
            let now = turn_started_at_for_latency.elapsed().as_millis() as u64;
            let due = delta_coalescer_for_emit.borrow_mut().take_if_due(now);
            if let Some(batch) = due {
                for frame in batch.into_frames().into_iter().flatten() {
                    if let Some(reasoning) = frame.reasoning.as_ref() {
                        emitted_reasoning_chars_for_emit.set(
                            emitted_reasoning_chars_for_emit
                                .get()
                                .saturating_add(reasoning.chars().count()),
                        );
                    }
                    emit_lightweight_delta(
                        sink,
                        &turn_id_for_emit,
                        frame.text,
                        frame.reasoning,
                        frame.latency_ms,
                        session_id_for_emit.clone(),
                    );
                }
            }
        },
        crate::agent::turn_flow::LlmRequestMode::ToolRecovery,
    ) {
        Ok(resp) if !is_recovery_stream_cancelled(control, turn_id, None) => resp,
        Ok(_) => { let _ = delta_coalescer.borrow_mut().flush(0); return StreamToolRecoveryOutcome::Cancelled { partial_text: emitted_text_ref.borrow().clone() }; }
        Err(err) if is_recovery_stream_cancelled(control, turn_id, Some(&err)) => { let _ = delta_coalescer.borrow_mut().flush(0); return StreamToolRecoveryOutcome::Cancelled { partial_text: emitted_text_ref.borrow().clone() }; }
        Err(err) => build_local_tool_followup_recovery_response(&synthetic_tool_result, hop_records, &err),
    };

    if let Some(buffered_reasoning) = reasoning_batcher.borrow_mut().flush() {
        delta_coalescer
            .borrow_mut()
            .push(None, Some(buffered_reasoning), None);
    }
    // F3（I2）：收尾**无条件**把 pending 发完——允许合并，禁止丢最终帧。
    let tail_now = turn_started_at_for_latency.elapsed().as_millis() as u64;
    let tail_batch = delta_coalescer.borrow_mut().flush(tail_now);
    if let Some(batch) = tail_batch {
        for frame in batch.into_frames().into_iter().flatten() {
            if let Some(reasoning) = frame.reasoning.as_ref() {
                emitted_reasoning_chars_ref.set(
                    emitted_reasoning_chars_ref
                        .get()
                        .saturating_add(reasoning.chars().count()),
                );
            }
            emit_lightweight_delta(
                sink,
                turn_id,
                frame.text,
                frame.reasoning,
                frame.latency_ms,
                session_id.clone(),
            );
        }
    }

    let emitted_text = emitted_text_ref.borrow().clone();
    let emitted_reasoning_chars = emitted_reasoning_chars_ref.get();
    if emitted_reasoning_chars == 0 {
        if let Some(reasoning_content) = response.reasoning_content.clone() {
            emit_lightweight_delta(
                sink,
                turn_id,
                None,
                Some(reasoning_content),
                None,
                session_id.clone(),
            );
        }
    }
    if !response.output_text.is_empty() {
        let missing_text = if emitted_text.is_empty() {
            Some(response.output_text.clone())
        } else {
            response
                .output_text
                .strip_prefix(&emitted_text)
                .filter(|suffix| !suffix.is_empty())
                .map(str::to_string)
        };
        if let Some(text) = missing_text {
            emit_lightweight_delta(sink, turn_id, Some(text), None, None, session_id);
        }
    }

    // F2：per-call (dur, ttft) 收敛到「最后一次成功 attempt」；失败尝试/退避只留痕在账本里。
    let pure_call_window =
        crate::agent::retry::take_pure_call_window(started_at, call_first_token_latency.get());
    let duration_ms = pure_call_window.duration_ms;
    let provider_source_snapshot = response.provider_source.clone();
    let provider_mode_snapshot = response.provider_mode.clone();
    let token_usage_snapshot = response.token_usage.clone();
    let latency_kind = match response.provider_source.as_str() {
        "provider_followup_stream" => ProviderLatencyKind::ProviderStream,
        "provider_followup_sync" | "provider_followup_stream_sync_fallback" => {
            ProviderLatencyKind::BufferedResponse
        }
        _ => ProviderLatencyKind::Unknown,
    };

    if response.tool_call.is_some() {
        response.fallback_reason = merge_fallback_reason(
            response.fallback_reason.clone(),
            Some("tool_followup_recovery_dropped_redundant_tool_call".to_string()),
        );
        response.tool_call = None;
        // 兜底：若模型未产出可读文本，注入本地总结（避免"拦截后零产出"）
        if response.output_text.trim().is_empty() {
            response.output_text = build_local_recovery_fallback_text(&synthetic_tool_result, hop_records);
        }
        response.assistant_message = Some(match response.reasoning_content_value.as_ref() {
            Some(reasoning_value) => provider_native_assistant_message_with_reasoning_value(
                &response.output_text,
                Some(reasoning_value),
            ),
            None => provider_native_assistant_message_with_reasoning(
                &response.output_text,
                response.reasoning_content.as_deref(),
            ),
        });
    }

    StreamToolRecoveryOutcome::Recovered(Box::new(RecoveredToolFollowup {
        response,
        provider_call_record: build_provider_call_cache_record(
            ProviderRequestKind::ToolFollowup,
            Some(provider_source_snapshot.as_str()),
            Some(provider_mode_snapshot.as_str()),
            // wave-54 C4：恢复路径无协议信息（ProviderResponse 不带 protocol_label）⇒
            // 不臆造口径，按非 anthropic 规则（input 已含缓存命中）。
            None, Some(provider.model()), // 归因：恢复调用即当前 provider 生效模型。
            token_usage_snapshot.as_ref(),
            if latency_kind == ProviderLatencyKind::ProviderStream {
                pure_call_window.first_token_latency_ms
            } else {
                None
            },
            Some(duration_ms),
            latency_kind,
            Some(context_observation),
            ProviderCallRetryMeta::from_window(pure_call_window.window.as_ref()),
        ),
    }))
}


/// 构建「冗余/超限工具调用恢复」请求。
///
/// 关键不变量：**`native_messages` 必须原样保留** planning_request 的完整 transcript
/// （system 前缀 / 技能 / 记忆 / 历史对话 / 本轮用户输入）。被阻断的 assistant tool_call
/// 与合成 tool result 由调用方通过 `accumulated_messages` 追加在尾部，与正常 follow-up
/// 的拼装路径一致。
///
/// 历史缺陷（trace `38590d52…` 实证）：旧实现把 `native_messages` 整体替换为
/// `[当前 user_message] + 本轮 hops`；而 native 流程下 provider 直接把该字段当 messages
/// （`provider::openai_request_messages`）⇒ 末轮回答丢失 system prompt 与全部历史，
/// 实测 input 18896 → 2311、cache_read=0。
pub(super) fn build_tool_followup_recovery_request(
    planning_request: &ProviderRequest,
) -> ProviderRequest {
    let mut request = planning_request.clone();
    let cache_key = planning_request.observation.prompt_cache_key.clone();
    let stable_prefix_text = planning_request.observation.stable_prefix_text.clone();
    request.observation = pony_protocol::provider_types::ProviderRequestObservation::default();
    request.observation.prompt_cache_key = cache_key;
    request.observation.stable_prefix_text = stable_prefix_text;
    request
}


pub(super) fn build_tool_followup_recovery_tool_result(
    blocked_tool_call: &ToolCall,
    hop_records: &[ToolTurnHopRecord],
    recovery_reason: &str,
) -> crate::agent::tools::ToolResult {
    let recent_results = hop_records
        .iter()
        .rev()
        .take(3)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .map(|hop| {
            json!({
                "tool": hop.tool_call.name,
                "summary": local_tool_result_summary(&hop.tool_result),
                "output_preview": preview_text(&hop.tool_result.output, 400)
            })
        })
        .collect::<Vec<_>>();
    let payload = json!({
        "status": "blocked_redundant_followup",
        "reason": recovery_reason,
        "instruction": "请不要继续申请工具；请基于当前上下文直接给出最佳答案。如果信息仍不完整，请明确缺口。",
        "recent_tool_results": recent_results
    });

    crate::agent::tools::ToolResult {
        tool_name: blocked_tool_call.name.clone(),
        status: "blocked".to_string(),
        output: serde_json::to_string_pretty(&payload)
            .unwrap_or_else(|_| recovery_reason.to_string()),
        duration_ms: 0,
        images: Vec::new(),
    }
}


/// 兜底文本：recovery 响应丢弃冗余 tool_call 后，若模型没有给出可用文本（output_text 为空），
/// 本地构造一段基于既有 hop 上下文的总结，保证用户始终获得可读产出，避免"拦截后零产出"。
pub(super) fn build_local_recovery_fallback_text(
    synthetic_tool_result: &crate::agent::tools::ToolResult,
    hop_records: &[ToolTurnHopRecord],
) -> String {
    let recent_summaries = hop_records
        .iter()
        .rev()
        .take(3)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .map(|hop| {
            format!(
                "- {}: {}",
                hop.tool_call.name,
                local_tool_result_summary(&hop.tool_result)
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let reason = synthetic_tool_result
        .output
        .lines()
        .next()
        .unwrap_or("已停止重复的工具调用")
        .to_string();
    format!(
        "已停止重复探索并进入本地收口。\n原因：{}\n\n最近已拿到的上下文：\n{}\n\n如需更精确答案，请直接基于以上内容作答，或明确指出信息缺口。",
        preview_text(&reason, 240),
        if recent_summaries.is_empty() {
            "- 暂无可复用的工具结果。".to_string()
        } else {
            recent_summaries
        }
    )
}


pub(super) fn build_local_tool_followup_recovery_response(
    synthetic_tool_result: &crate::agent::tools::ToolResult,
    hop_records: &[ToolTurnHopRecord],
    error: &str,
) -> ProviderResponse {
    let recent_summaries = hop_records
        .iter()
        .rev()
        .take(3)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .map(|hop| {
            format!(
                "- {}: {}",
                hop.tool_call.name,
                local_tool_result_summary(&hop.tool_result)
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let output_text = format!(
        "已停止重复探索并进入本地收口。\n原因：{}\n\n最近已拿到的上下文：\n{}\n\n如需更精确答案，请缩小到更具体的文件或符号。",
        preview_text(error, 240),
        if recent_summaries.is_empty() {
            "- 暂无可复用的工具结果。".to_string()
        } else {
            recent_summaries
        }
    );

    ProviderResponse {
        output_text: output_text.clone(),
        tool_calls: Vec::new(),
        tool_call: None,
        reasoning_content: None,
        reasoning_content_value: None,
        assistant_message: Some(provider_native_assistant_message_with_reasoning(
            &output_text,
            Some(&synthetic_tool_result.output),
        )),
        provider_source: "provider_followup_recovery_local_fallback".to_string(),
        provider_mode: "fallback".to_string(),
        fallback_reason: Some(format!(
            "tool_followup_recovery_failed:{}",
            preview_text(error, 180)
        )),
        token_usage: Some(TokenUsage {
            input_tokens: None,
            cache_hit_input_tokens: None,
            cache_hit_source: None,
            reasoning_tokens: None,
            output_tokens: None,
            total_tokens: None,
            // wave-54 C3：占位 usage 无来源标注（未知）。
            origin: None,
            cache_creation_input_tokens: None,
        }),
    }
}


pub(super) fn local_tool_result_summary(tool_result: &crate::agent::tools::ToolResult) -> String {
    if let Ok(value) = serde_json::from_str::<Value>(&tool_result.output) {
        if let Some(summary_text) = value
            .get("summary")
            .and_then(|summary| summary.get("text"))
            .and_then(Value::as_str)
        {
            return summary_text.to_string();
        }

        if let Some(plan_summary) = value
            .get("plan")
            .and_then(|plan| plan.get("summary"))
            .and_then(Value::as_str)
        {
            return plan_summary.to_string();
        }

        return preview_text(&value.to_string(), 240);
    }

    preview_text(&tool_result.output, 240)
}


#[expect(clippy::unnecessary_wraps, reason = "保留 Result/Option 返回契约以与同族调用点及错误处理路径一致")]
pub(super) fn native_transcript_for_tool_turn(
    protocol: &crate::agent::provider::ProviderProtocol,
    user_message: &str,
    hop_records: &[ToolTurnHopRecord],
    final_response: &ProviderResponse,
) -> Option<Vec<Value>> {
    let mut transcript = vec![provider_native_user_message(user_message)];
    append_hop_batches_to_transcript(&mut transcript, protocol, hop_records);
    transcript.push(final_assistant_message(final_response));
    Some(transcript)
}

/// 将本轮 `User_N` 之后的易变尾部消息（`<system-reminder>` / 技能尾注）插入到本轮落盘的
/// `provider_native_transcript` 索引 1 处（紧跟 `User_N`、早于首个 assistant），保证跨轮 KV Cache 前缀一致。
pub(super) fn insert_post_user_native_tail(
    transcript: Option<Vec<Value>>,
    post_user_native_tail: &[Value],
) -> Option<Vec<Value>> {
    if post_user_native_tail.is_empty() {
        return transcript;
    }
    let mut messages = transcript?;
    if messages.is_empty() {
        return Some(messages);
    }
    messages.splice(1..1, post_user_native_tail.iter().cloned());
    Some(messages)
}

/// 收口本轮落盘的 `provider_native_transcript`：先在 `User_N` 后插入 `post_user_native_tail`，
/// 再在队首前置 Ask 恢复问答对（若有）。
pub(super) fn finalize_turn_native_transcript(
    transcript: Option<Vec<Value>>,
    post_user_native_tail: &[Value],
    ask_pair: Option<&(Value, Value)>,
) -> Option<Vec<Value>> {
    prepend_ask_resume_native_pair(
        insert_post_user_native_tail(transcript, post_user_native_tail),
        ask_pair,
    )
}

/// 将本次消费的 Ask 恢复问答对 `[assistant(tool_call), tool(answer)]` 前置于本轮落盘的
/// `provider_native_transcript`（位于本轮 `user_message` 之前），使下一轮原生回放保留完整问诊轨迹。
pub(super) fn prepend_ask_resume_native_pair(
    transcript: Option<Vec<Value>>,
    ask_pair: Option<&(Value, Value)>,
) -> Option<Vec<Value>> {
    let Some((assistant_msg, tool_result_msg)) = ask_pair else {
        return transcript;
    };
    let mut messages = transcript?;
    messages.insert(0, assistant_msg.clone());
    messages.insert(1, tool_result_msg.clone());
    Some(messages)
}

/// Ask / Approval 挂起前已闭环工具往返的原生转录片段（不包含尚未得到宿主结果的 pending hop）。
pub(super) fn native_transcript_for_suspended_turn(
    protocol: &crate::agent::provider::ProviderProtocol,
    user_message: &str,
    hop_records: &[ToolTurnHopRecord],
    suspend_note: &str,
) -> Option<Vec<Value>> {
    native_transcript_with_interrupt_note(protocol, user_message, hop_records, suspend_note)
}

pub(super) struct PreSuspendHops<'a> {
    pub(super) session_id: Option<&'a str>,
    pub(super) turn_id: Option<&'a str>,
    pub(super) user_message: &'a str,
    pub(super) display_message: &'a str,
    pub(super) provider_meta: Option<&'a ProviderEventMeta>,
    pub(super) protocol: &'a crate::agent::provider::ProviderProtocol,
    pub(super) workspace_mode: Option<&'a str>,
    pub(super) partial_text: &'a str,
    pub(super) hop_records: &'a [ToolTurnHopRecord],
    pub(super) tool_activities: &'a [TurnToolActivity],
    pub(super) suspend_note: &'a str,
    pub(super) ask_resume_native_pair: Option<&'a (Value, Value)>,
    pub(super) post_user_native_tail: &'a [Value],
}

impl AgentRuntime {
    pub(super) fn persist_pre_suspend_tool_hops(&self, ctx: &PreSuspendHops<'_>) {
        let pre_suspend_hops = &ctx.hop_records[..ctx.hop_records.len().saturating_sub(1)];
        if pre_suspend_hops.is_empty() || ctx.session_id.is_none() {
            return;
        }
        let pre_suspend_activities =
            ctx.tool_activities[..ctx.tool_activities.len().saturating_sub(1)].to_vec();
        let suspend_transcript = finalize_turn_native_transcript(
            native_transcript_for_suspended_turn(
                ctx.protocol,
                ctx.user_message,
                pre_suspend_hops,
                ctx.suspend_note,
            ),
            ctx.post_user_native_tail,
            ctx.ask_resume_native_pair,
        );
        let _ = self.persist_cancelled_turn_outcome(
            ctx.session_id,
            ctx.turn_id,
            ctx.display_message,
            ctx.provider_meta,
            Vec::new(),
            ctx.workspace_mode,
            ctx.partial_text,
            pre_suspend_activities,
            Vec::new(),
            suspend_transcript,
        );
    }
}

/// 轮内多跳 Soft-Trim 预剪枝（B1795705303352）：
/// 仅当 `accumulated_messages` 估算 token 超过模型压缩高水位时才对更早 hop 的工具输出执行
/// `PruneBudget::TRANSCRIPT` 首尾修剪（保护尾部最近一跳不改写），在阈值之下保持字节级 KV Cache 命中，
/// 在接近上下文窗口或单轮多跳爆仓前提前瘦身（不涉及 512 KiB 类小字节拦截）。
pub(super) fn maybe_soft_trim_accumulated_followup_messages(
    provider: &ProviderManager,
    accumulated_messages: &mut [Value],
) {
    if accumulated_messages.len() <= 2 {
        return;
    }
    let config = crate::agent::compression::CompressionConfig::from_env();
    let Some(threshold) =
        crate::agent::compression::compression_threshold_tokens(provider, &config)
    else {
        return;
    };
    let current_tokens =
        crate::agent::compression::estimate_native_transcript_tokens(accumulated_messages);
    if current_tokens <= threshold {
        return;
    }
    let pruned = crate::agent::tool_pruner::prune_older_tool_results_in_place(
        accumulated_messages,
        2,
        crate::agent::tool_pruner::PruneBudget::TRANSCRIPT,
    );
    if pruned > 0 {
        runtime_log(format!(
            "turn:followup-soft-trim pruned_results={pruned} current_tokens={current_tokens} threshold={threshold}"
        ));
    }
}

/// 失败轮的 native transcript 片段：用户原话 + **已闭合**的工具往返 + 中断标记。
///
/// 与成功路径 [`native_transcript_for_tool_turn`] 的唯一差别是**没有最终 response**：
/// 末条 assistant 只能由「中断事实上报」构造。三条硬约束：
///
/// 1. **闭合性由构造保证**：`hop_records` 每条都是「调用 + 结果」成对记录，绝不留下孤儿
///    `tool_calls`——旧逻辑曾对不闭合往返整段清空，现经 ADR 0123 降解为状态机就地自愈；
///    但构造层仍严格保持闭合性，杜绝把脏数据推给下游自愈。
/// 2. **末条 assistant 必须补**：transcript 若以 `tool` 消息结尾，下一请求会出现
///    「tool 结果后直接接 user」的非法序列（Anthropic 直接 400）。
/// 3. **末条 assistant 附带事实性 reasoning**：写入的不是伪造的模型思考，而是**中断事实本身**
///    （下一轮模型据此知道上一轮为什么停在工具结果，同时对上游 thinking 模式协议友好）。
///
/// 无工具往返 => 返回 `None`（本轮还没产生可恢复的过程事实，交给文本层检查点承载）。
pub(super) fn native_transcript_for_failed_turn(
    protocol: &crate::agent::provider::ProviderProtocol,
    user_message: &str,
    hop_records: &[ToolTurnHopRecord],
) -> Option<Vec<Value>> {
    native_transcript_with_interrupt_note(
        protocol,
        user_message,
        hop_records,
        UPSTREAM_INTERRUPTED_NOTE,
    )
}

/// 取消轮的 native transcript 片段：与失败轮**同构**，差别只在中断事实的措辞
/// （「用户终止」而不是「上游中断」）——模型需要区分「我要不要再试」与「用户不想继续」。
///
/// 存在意义：取消轮此前不写 transcript，只能退回文本检查点把过程清单当成
/// assistant 正文塞进上下文；有本函数后 openai 家族会话的取消轮与失败轮同构，
/// 文本检查点退化为**非 native provider 的兼容载体**。
pub(super) fn native_transcript_for_cancelled_turn(
    protocol: &crate::agent::provider::ProviderProtocol,
    user_message: &str,
    hop_records: &[ToolTurnHopRecord],
) -> Option<Vec<Value>> {
    native_transcript_with_interrupt_note(
        protocol,
        user_message,
        hop_records,
        USER_CANCELLED_NOTE,
    )
}

fn native_transcript_with_interrupt_note(
    protocol: &crate::agent::provider::ProviderProtocol,
    user_message: &str,
    hop_records: &[ToolTurnHopRecord],
    interrupt_note: &str,
) -> Option<Vec<Value>> {
    if hop_records.is_empty() {
        return None;
    }
    let mut transcript = vec![provider_native_user_message(user_message)];
    append_hop_batches_to_transcript(&mut transcript, protocol, hop_records);
    transcript.push(provider_native_assistant_message_with_reasoning_value(
        interrupt_note,
        Some(&Value::String(interrupt_note.to_string())),
    ));
    Some(transcript)
}

fn hops_share_parallel_batch(prev: &ToolTurnHopRecord, curr: &ToolTurnHopRecord) -> bool {
    let (Some(prev_msg), Some(curr_msg)) = (
        prev.assistant_message.as_ref(),
        curr.assistant_message.as_ref(),
    ) else {
        return false;
    };
    if prev_msg != curr_msg {
        return false;
    }
    !(prev.tool_call.call_id.is_some() && prev.tool_call.call_id == curr.tool_call.call_id)
}

fn append_hop_batches_to_transcript(
    transcript: &mut Vec<Value>,
    protocol: &crate::agent::provider::ProviderProtocol,
    hop_records: &[ToolTurnHopRecord],
) {
    let mut start = 0usize;
    while start < hop_records.len() {
        let mut end = start + 1;
        while end < hop_records.len()
            && hops_share_parallel_batch(&hop_records[end - 1], &hop_records[end])
        {
            end += 1;
        }
        let batch = &hop_records[start..end];
        transcript.push(tool_batch_assistant_message(protocol, batch));
        let pairs: Vec<(&ToolCall, &crate::agent::tools::ToolResult)> = batch
            .iter()
            .map(|hop| (&hop.tool_call, &hop.tool_result))
            .collect();
        transcript.extend(provider_native_tool_results_messages_for_protocol(
            protocol, &pairs,
        ));
        start = end;
    }
}

fn tool_batch_assistant_message(
    protocol: &crate::agent::provider::ProviderProtocol,
    batch: &[ToolTurnHopRecord],
) -> Value {
    let first = &batch[0];
    let calls: Vec<ToolCall> = batch.iter().map(|hop| hop.tool_call.clone()).collect();
    if protocol.is_anthropic() {
        if let Some(message) = first.assistant_message.as_ref() {
            if message.get("role").and_then(Value::as_str) == Some("assistant") {
                if let Some(blocks) = message.get("content").and_then(Value::as_array) {
                    let declared_ids: Vec<&str> = blocks
                        .iter()
                        .filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"))
                        .filter_map(|block| block.get("id").and_then(Value::as_str))
                        .collect();
                    let all_executed_match = declared_ids.len() == calls.len()
                        && calls.iter().all(|call| {
                            call.call_id
                                .as_deref()
                                .is_some_and(|id| declared_ids.contains(&id))
                        });
                    if all_executed_match {
                        return message.clone();
                    }
                }
            }
        }
    }

    if !protocol.is_anthropic() && first.assistant_message.is_some() {
        return crate::agent::provider::openai_assistant_message_for_tool_results(
            first.assistant_message.as_ref(),
            &calls,
        );
    }

    let reasoning_value = first.assistant_reasoning_content_value.clone().or_else(|| {
        first
            .assistant_reasoning_content
            .as_ref()
            .map(|reasoning| Value::String(reasoning.clone()))
    });
    provider_native_assistant_tool_calls_message_for_protocol(
        protocol,
        text_if_present(&first.assistant_output_text),
        reasoning_value.as_ref(),
        &calls,
    )
}


pub(super) fn final_assistant_message(response: &ProviderResponse) -> Value {
    response.assistant_message.clone().unwrap_or_else(|| {
        match response.reasoning_content_value.as_ref() {
            Some(raw_reasoning) => provider_native_assistant_message_with_reasoning_value(
                &response.output_text,
                Some(raw_reasoning),
            ),
            None => provider_native_assistant_message_with_reasoning(
                &response.output_text,
                response.reasoning_content.as_deref(),
            ),
        }
    })
}


pub(super) fn text_if_present(text: &str) -> Option<&str> {
    if text.trim().is_empty() {
        None
    } else {
        Some(text)
    }
}


pub(super) fn merge_fallback_reason(existing: Option<String>, next: Option<String>) -> Option<String> {
    match (existing, next) {
        (Some(existing), Some(next)) if !next.trim().is_empty() && existing != next => {
            Some(format!("{existing} | {next}"))
        }
        (Some(existing), _) => Some(existing),
        (None, Some(next)) if !next.trim().is_empty() => Some(next),
        (None, _) => None,
    }
}

#[cfg(test)]
mod failed_turn_transcript_tests {
    use super::*;
    use serde_json::json;

    fn hop(call_id: &str, reasoning: Option<&str>) -> ToolTurnHopRecord {
        ToolTurnHopRecord {
            assistant_message: None,
            assistant_output_text: String::new(),
            assistant_reasoning_content: reasoning.map(str::to_string),
            assistant_reasoning_content_value: reasoning.map(|value| Value::String(value.to_string())),
            tool_call: ToolCall {
                call_id: Some(call_id.to_string()),
                name: "workspace_read_file".to_string(),
                arguments: json!({"path": "src/lib.rs"}),
                plan: None,
            },
            tool_result: crate::agent::tools::ToolResult {
                tool_name: "workspace_read_file".to_string(),
                status: "ok".to_string(),
                output: "file body".to_string(),
                duration_ms: 1,
                images: Vec::new(),
            },
        }
    }

    /// P0 门禁（真实事故 pa_01a1c4d0）：失败轮 transcript 必须**闭合**且**以带事实性 reasoning
    /// 的 assistant 收尾**，避免将未闭合工具调用或空尾游离状态留给下游协议适配层。
    #[test]
    fn failed_turn_transcript_is_closed_and_ends_with_assistant() {
        let protocols = [
            crate::agent::provider::ProviderProtocol::OpenAiCompletions,
            crate::agent::provider::ProviderProtocol::AnthropicMessages,
        ];
        for protocol in protocols {
            let hops = vec![hop("call-1", Some("thinking-1")), hop("call-2", None)];
            let transcript =
                native_transcript_for_failed_turn(&protocol, "搜索 vercel agent-desktop", &hops)
                    .expect("有工具往返就必须产出 transcript");

            // 首条是用户原话（真实指令不能被摘要/占位覆盖）。
            assert_eq!(transcript[0]["role"], "user");
            assert!(transcript[0]["content"]
                .as_str()
                .unwrap()
                .contains("vercel agent-desktop"));

            // 末条必须是 assistant，且 reasoning 非空（否则整段被 sanitize 清空）。
            let last = transcript.last().unwrap();
            assert_eq!(last["role"], "assistant");
            assert!(
                last.get("tool_calls").is_none(),
                "末条不得带 tool_calls：孤儿调用会让闭合校验失败"
            );
            let reasoning = last.get("reasoning_content").expect("必须带 reasoning_content");
            assert!(
                !serde_json::to_string(reasoning).unwrap().is_empty(),
                "reasoning_content 不得为空壳"
            );

            // 闭合性：每个声明的 tool_call id 都有且只有一条 tool 结果回应。
            // 闭合性对两种协议统一判定：OpenAI 家族用 `tool_calls[].id` + `role:"tool"`
            // 的 `tool_call_id`；Anthropic 家族用 `content[].tool_use.id` + 下一轮 user
            // 消息里的 `content[].tool_result.tool_use_id`。判据只看「声明 id 是否被回应」，
            // 不假设消息角色。
            let mut declared: Vec<String> = Vec::new();
            let mut answered: Vec<String> = Vec::new();
            for message in &transcript {
                if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
                    for call in calls {
                        declared.push(
                            call.get("id")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                        );
                    }
                }
                if let Some(id) = message.get("tool_call_id").and_then(Value::as_str) {
                    answered.push(id.to_string());
                }
                if let Some(blocks) = message.get("content").and_then(Value::as_array) {
                    for block in blocks {
                        match block.get("type").and_then(Value::as_str) {
                            Some("tool_use") => declared.push(
                                block
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_string(),
                            ),
                            Some("tool_result") => answered.push(
                                block
                                    .get("tool_use_id")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_string(),
                            ),
                            _ => {}
                        }
                    }
                }
            }
            assert_eq!(declared.len(), 2, "两条 hop 必须都声明");
            for id in &declared {
                assert!(
                    answered.contains(id),
                    "工具调用 {id} 必须配一条结果（未闭合会清空整段 transcript）"
                );
            }
        }
    }

    /// 无工具往返 ⇒ 不写 transcript（本轮还没产生可恢复的过程事实）。
    #[test]
    fn failed_turn_without_hops_writes_nothing() {
        let protocol = crate::agent::provider::ProviderProtocol::OpenAiCompletions;
        assert!(native_transcript_for_failed_turn(&protocol, "hi", &[]).is_none());
    }

    /// L1：取消轮与失败轮**结构同构**（闭合往返 + 带 reasoning 的 assistant 收尾），
    /// 差别只在中断事实的措辞——模型必须能区分「上游挂了（可重试）」与「用户不想继续」。
    #[test]
    fn cancelled_turn_transcript_keeps_failed_shape_with_its_own_note() {
        let protocol = crate::agent::provider::ProviderProtocol::OpenAiCompletions;
        let hops = vec![hop("call-1", Some("thinking-1"))];
        let cancelled = native_transcript_for_cancelled_turn(&protocol, "停一下", &hops)
            .expect("有工具往返就必须产出 transcript");
        let failed = native_transcript_for_failed_turn(&protocol, "停一下", &hops)
            .expect("有工具往返就必须产出 transcript");

        // 结构同构。
        assert_eq!(cancelled.len(), failed.len());
        let last = cancelled.last().unwrap();
        assert_eq!(last["role"], "assistant");
        assert!(
            last.get("tool_calls").is_none(),
            "末条不得带 tool_calls：孤儿调用会让闭合校验失败"
        );
        assert!(
            last.get("reasoning_content").is_some(),
            "末条必须带 reasoning_content"
        );

        // 措辞不同（同一事实的两种终态不得互相冒充）。
        let cancelled_note = cancelled.last().unwrap()["content"].as_str().unwrap();
        let failed_note = failed.last().unwrap()["content"].as_str().unwrap();
        assert_ne!(cancelled_note, failed_note);
        assert!(cancelled_note.contains("用户终止"), "实际：{cancelled_note}");
        assert!(failed_note.contains("上游调用中断"), "实际：{failed_note}");

        // 无往返 ⇒ 不写（由文本检查点兜底）。
        assert!(native_transcript_for_cancelled_turn(&protocol, "hi", &[]).is_none());
    }

    #[test]
    fn parallel_tool_batch_merges_into_single_assistant_for_openai_and_anthropic() {
        let shared_openai_assistant = json!({
            "role": "assistant",
            "content": "reading both files",
            "reasoning_content": "need a and b together",
            "tool_calls": [
                { "id": "call-a", "type": "function", "function": { "name": "workspace_read_file", "arguments": "{\"path\":\"a.rs\"}" } },
                { "id": "call-b", "type": "function", "function": { "name": "workspace_read_file", "arguments": "{\"path\":\"b.rs\"}" } }
            ]
        });
        let openai_hops = vec![
            ToolTurnHopRecord {
                assistant_message: Some(shared_openai_assistant.clone()),
                assistant_output_text: "reading both files".to_string(),
                assistant_reasoning_content: Some("need a and b together".to_string()),
                assistant_reasoning_content_value: Some(Value::String("need a and b together".to_string())),
                tool_call: ToolCall {
                    call_id: Some("call-a".to_string()),
                    name: "workspace_read_file".to_string(),
                    arguments: json!({"path": "a.rs"}),
                    plan: None,
                },
                tool_result: crate::agent::tools::ToolResult {
                    tool_name: "workspace_read_file".to_string(),
                    status: "ok".to_string(),
                    output: "A".to_string(),
                    duration_ms: 1,
                    images: Vec::new(),
                },
            },
            ToolTurnHopRecord {
                assistant_message: Some(shared_openai_assistant),
                assistant_output_text: "reading both files".to_string(),
                assistant_reasoning_content: Some("need a and b together".to_string()),
                assistant_reasoning_content_value: Some(Value::String("need a and b together".to_string())),
                tool_call: ToolCall {
                    call_id: Some("call-b".to_string()),
                    name: "workspace_read_file".to_string(),
                    arguments: json!({"path": "b.rs"}),
                    plan: None,
                },
                tool_result: crate::agent::tools::ToolResult {
                    tool_name: "workspace_read_file".to_string(),
                    status: "ok".to_string(),
                    output: "B".to_string(),
                    duration_ms: 1,
                    images: Vec::new(),
                },
            },
        ];

        let openai_transcript = native_transcript_for_failed_turn(
            &crate::agent::provider::ProviderProtocol::OpenAiCompletions,
            "check a and b",
            &openai_hops,
        )
        .unwrap();
        // user + 1 assistant(2 tool_calls) + 2 tool + 1 interrupt assistant = 5
        assert_eq!(openai_transcript.len(), 5);
        assert_eq!(openai_transcript[1]["role"], "assistant");
        assert_eq!(openai_transcript[1]["tool_calls"].as_array().unwrap().len(), 2);
        assert_eq!(openai_transcript[2]["role"], "tool");
        assert_eq!(openai_transcript[3]["role"], "tool");

        let shared_anthropic_assistant = json!({
            "role": "assistant",
            "content": [
                { "type": "thinking", "thinking": "parallel read" },
                { "type": "tool_use", "id": "tu-1", "name": "workspace_read_file", "input": {"path": "a.rs"} },
                { "type": "tool_use", "id": "tu-2", "name": "workspace_read_file", "input": {"path": "b.rs"} }
            ]
        });
        let anthropic_hops = vec![
            ToolTurnHopRecord {
                assistant_message: Some(shared_anthropic_assistant.clone()),
                tool_call: ToolCall {
                    call_id: Some("tu-1".to_string()),
                    ..openai_hops[0].tool_call.clone()
                },
                ..openai_hops[0].clone()
            },
            ToolTurnHopRecord {
                assistant_message: Some(shared_anthropic_assistant),
                tool_call: ToolCall {
                    call_id: Some("tu-2".to_string()),
                    ..openai_hops[1].tool_call.clone()
                },
                ..openai_hops[1].clone()
            },
        ];
        let anthropic_transcript = native_transcript_for_failed_turn(
            &crate::agent::provider::ProviderProtocol::AnthropicMessages,
            "check a and b",
            &anthropic_hops,
        )
        .unwrap();
        // user + 1 assistant(2 tool_use) + 1 user(2 tool_result) + 1 interrupt assistant = 4
        assert_eq!(anthropic_transcript.len(), 4);
        assert_eq!(anthropic_transcript[1]["role"], "assistant");
        assert_eq!(anthropic_transcript[2]["role"], "user");
        assert_eq!(anthropic_transcript[2]["content"].as_array().unwrap().len(), 2);
        assert_eq!(anthropic_transcript[2]["content"][0]["type"], "tool_result");
        assert_eq!(anthropic_transcript[2]["content"][1]["type"], "tool_result");
    }

    #[test]
    fn spec3_3m1_tool_recovery_request_preserves_stable_prefix_text_and_cache_key() {
        let mut planning_request = ProviderRequest {
            model: "test-model".to_string(),
            input: Vec::new(),
            images: Vec::new(),
            native_messages: Vec::new(),
            observation: pony_protocol::provider_types::ProviderRequestObservation::default(),
            temperature: 0.0,
            max_output_tokens: 1024,
        };
        planning_request.observation.stable_prefix_text = "STABLE_PREFIX_SENTINEL_3M1".to_string();
        planning_request.observation.prompt_cache_key = Some("cache-key-sentinel-3m1".to_string());
        planning_request.observation.prefix_mutation_reasons =
            vec![pony_protocol::provider_types::PrefixMutationReason::HistoryBoundaryShifted];

        let recovery = build_tool_followup_recovery_request(&planning_request);
        assert_eq!(
            recovery.observation.stable_prefix_text,
            "STABLE_PREFIX_SENTINEL_3M1"
        );
        assert_eq!(
            recovery.observation.prompt_cache_key.as_deref(),
            Some("cache-key-sentinel-3m1")
        );
        assert!(recovery.observation.prefix_mutation_reasons.is_empty());
    }
}
