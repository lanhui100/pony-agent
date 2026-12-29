//! turn 级事件的构造收口（`turn:started` / `turn:hop_complete`）。
//!
//! 三处内联 `emit_stream_event(...)` 调用（25 个位置参数）收敛成带类型的窄接口，
//! 供 `turn_stream` / `turn_sync` 共用。行为与内联调用**逐字等价**：字段顺序、
//! `Some/None` 分布、求值顺序与副作用一致（唯一变化是 usage 拆分在收口函数内计算，
//! `token_usage_parts` 为纯函数）。

use super::{TurnEventSink, ProviderEventMeta, BuildContextObservation, TurnTraceStep, Value, build_stream_started_trace_timeline, TokenUsage, ProviderCallCacheRecord, token_usage_parts, emit_stream_event};

/// 结算唤醒轮的展示摘要判定（C6：只认「模型面文本是结算通知、展示文案与之不同
/// 且非空白」——`/skill:` 手势、桌面附件轮、goal 续轮等一律不写 `display_text`）。
fn settlement_display_text(user_message: &str, display_message: &str) -> Option<String> {
    // R14：判定不依赖 mailbox 分隔符/空行切分——逐行扫描结构签名块（与 storage 共用
    // `settlement_notification_block`）；模型面原文不改写（C2）。
    let summary = display_message.trim();
    if summary.is_empty() {
        return None;
    }
    let block = crate::agent::orchestration::settlement_notification_block(user_message)?;
    if summary == block {
        return None;
    }
    Some(summary.to_string())
}

/// 流式入口的 `turn:started`（`start_turn_stream_with_control_and_facts` 的发射点）。
#[expect(clippy::too_many_arguments, reason = "保持既有内部调用签名以维持跨模块契约")]
pub(super) fn emit_stream_turn_started<S: TurnEventSink>(
    sink: &S,
    turn_id: String,
    user_message: String,
    display_message: &str,
    provider_meta: &ProviderEventMeta,
    build_context_observation: BuildContextObservation,
    start_trace_steps: Vec<TurnTraceStep>,
    session_id: Option<String>,
    post_user_native_tail: &[Value],
) {
    let trace_timeline = build_stream_started_trace_timeline(
        user_message.as_str(),
        provider_meta,
        &build_context_observation,
    );
    let turn_id_for_reminder = turn_id.clone();
    let session_id_for_reminder = session_id.clone();
    let display_text = settlement_display_text(&user_message, display_message);
    crate::agent::turn_flow::emit_stream_event_with_step(
        sink,
        "turn:started",
        turn_id,
        "started",
        Some("calling_model"),
        Some(user_message),
        None,
        Some(provider_meta),
        None,
        None,
        None,
        Some(build_context_observation),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        Some(start_trace_steps),
        Some(trace_timeline),
        None,
        None,
        None,
        None,
        session_id,
        None,
        display_text,
    );
    emit_runtime_reminders(session_id_for_reminder.as_deref(), &turn_id_for_reminder, post_user_native_tail);
}

/// 将本轮 `User_N` 之后的易变尾部消息（`<system-reminder>` / 技能尾注）以 `TurnEvent::RuntimeReminder`
/// 落入事件流，保证事件投影重建的 `provider_native_transcript` 与在线请求逐字节一致，且不污染 UI 历史。
pub(super) fn emit_runtime_reminders(
    session_id: Option<&str>,
    turn_id: &str,
    post_user_native_tail: &[Value],
) {
    let sid = session_id.unwrap_or("");
    for msg in post_user_native_tail {
        if let Some(text) = msg.get("content").and_then(Value::as_str).filter(|t| !t.trim().is_empty()) {
            crate::agent::turn_flow::dispatch_event_persist(
                sid,
                turn_id,
                crate::agent::turn_event::TurnEvent::RuntimeReminder {
                    turn_id: turn_id.to_string(),
                    text: text.to_string(),
                },
                false,
            );
        }
    }
}

/// 溢出救援重建 `PreparedTurn` 后，若新产生了此前未发射的 `post_user_native_tail`（例如原本被去重的
/// `<system-reminder>` 在 squash 后重新发出），补发 `TurnEvent::RuntimeReminder` 以保持事件流与快照一致。
pub(super) fn emit_added_runtime_reminders(
    session_id: Option<&str>,
    turn_id: &str,
    previous_tail: &[Value],
    current_tail: &[Value],
) {
    let added: Vec<Value> = current_tail
        .iter()
        .filter(|msg| !previous_tail.contains(*msg))
        .cloned()
        .collect();
    if !added.is_empty() {
        emit_runtime_reminders(session_id, turn_id, &added);
    }
}

/// 同步入口的 `turn:started`（`run_turn_inner` 的发射点；无 trace timeline / trace steps）。
pub(super) fn emit_sync_turn_started(
    turn_id: String,
    user_message: String,
    display_message: &str,
    provider_meta: &ProviderEventMeta,
    build_context_observation: BuildContextObservation,
    session_id: Option<String>,
    post_user_native_tail: &[Value],
) {
    let sync_sink = crate::agent::turn_flow::NoopTurnEventSink;
    let turn_id_for_reminder = turn_id.clone();
    let session_id_for_reminder = session_id.clone();
    let display_text = settlement_display_text(&user_message, display_message);
    crate::agent::turn_flow::emit_stream_event_with_step(
        &sync_sink,
        "turn:started",
        turn_id,
        "started",
        Some("calling_model"),
        Some(user_message),
        None,
        Some(provider_meta),
        None,
        None,
        None,
        Some(build_context_observation),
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
        None,
        None,
        None,
        session_id,
        None,
        display_text,
    );
    emit_runtime_reminders(session_id_for_reminder.as_deref(), &turn_id_for_reminder, post_user_native_tail);
}

/// 流式 hop 的 `turn:hop_complete`（`handle_stream_tool_turn` 的发射点）。
///
/// Wave-15 R1（契约 §7.10）：hop_complete 携带本次已完成调用的 per-call 记录
/// （有序前缀）。push / merge / emit 属同一迭代——刚 push 的记录就是本次已完成调用，
/// 末条即最新；既有累加字段语义不变。
#[expect(clippy::too_many_arguments, reason = "保持既有内部调用签名以维持跨模块契约")]
pub(super) fn emit_stream_hop_complete<S: TurnEventSink>(
    sink: &S,
    turn_id: &str,
    provider_meta: &ProviderEventMeta,
    provider_source: &str,
    provider_mode: &str,
    token_usage: Option<&TokenUsage>,
    first_token_latency_ms: Option<u64>,
    turn_duration_ms: u64,
    provider_call_records: Vec<ProviderCallCacheRecord>,
    session_id: Option<String>,
) {
    let (input_tokens, cache_hit_input_tokens, reasoning_tokens, output_tokens, total_tokens) =
        token_usage_parts(token_usage);
    emit_stream_event(
        sink,
        "turn:hop_complete",
        turn_id.to_string(),
        "hop_complete",
        Some("streaming_response"),
        None,
        None,
        Some(provider_meta),
        Some(provider_source.to_string()),
        Some(provider_mode.to_string()),
        None,
        None,
        input_tokens,
        cache_hit_input_tokens,
        reasoning_tokens,
        output_tokens,
        total_tokens,
        first_token_latency_ms,
        Some(turn_duration_ms),
        None,
        None,
        None,
        Some(provider_call_records),
        None,
        None,
        session_id,
    );
}
