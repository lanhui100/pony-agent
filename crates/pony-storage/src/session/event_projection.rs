//! Phase 2：统一事件投影引擎（`NativeTranscriptProjectionState` + `derive_session_projections`）。
//!
//! 职责：从单一 append-only `TurnEvent` 事件流无损派生：
//! - `history`: 面向 UI / 上下文兜底的 `Vec<TurnHistoryMessage>`（复用 `HistoryProjectionState`）
//! - `provider_native_transcript`: 面向多跳工具续跑的 `Vec<Value>`（优先使用 `protocol_replay_state`）
//! - `hook_trace_records`: Hook 执行轨迹
//!
//! 对未闭合轮次（崩溃残留），在内存中自动调用 `repair::with_virtual_closures`，
//! 保证只读观察与写打开/续跑看到完全一致的闭合视图。

use pony_protocol::hooks::HookTraceRecord;
use pony_protocol::session_types::TurnHistoryMessage;
use pony_protocol::turn_event::{ToolRecoveryCode, TurnEvent};
use serde_json::{json, Value};

use crate::projection::{HistoryProjectionState, Projection};
use crate::session::repair::with_virtual_closures;

/// 从事件流派生出的完整会话投影集合。
#[derive(Debug, Default)]
pub struct DerivedSessionProjections {
    pub history: Vec<TurnHistoryMessage>,
    pub provider_native_transcript: Vec<Value>,
    pub hook_trace_records: Vec<HookTraceRecord>,
    /// 内存虚拟闭合后补齐的闭合事件条数（>0 表示原事件流存在崩溃未闭合轮次）。
    pub synthesized_closer_count: usize,
}

/// 将 `TurnEvent` 流投影为 Provider 原生 transcript 消息列表。
#[derive(Debug, Default)]
pub struct NativeTranscriptProjectionState {
    messages: Vec<Value>,
}

impl NativeTranscriptProjectionState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn apply(&mut self, event: &TurnEvent) {
        match event {
            TurnEvent::HistorySquash {
                summary_message, ..
            } => {
                self.messages.clear();
                if !summary_message.trim().is_empty() {
                    self.messages.push(json!({
                        "role": "system",
                        "content": summary_message,
                    }));
                }
            }
            TurnEvent::UserMessage { text, role, .. } => {
                if text.trim().is_empty() {
                    return;
                }
                self.messages.push(json!({
                    "role": role.as_deref().unwrap_or("user"),
                    "content": text,
                }));
            }
            TurnEvent::AssistantMessage {
                text,
                reasoning_content,
                tool_calls,
                interrupted,
                protocol_replay_state,
                ..
            } => {
                // 若携带原生回放载体，逐字原样回放（无损保真）。
                if let Some(native) = protocol_replay_state {
                    self.messages.push(native.clone());
                    return;
                }
                if tool_calls.is_empty()
                    && text.trim().is_empty()
                    && reasoning_content
                        .as_deref()
                        .is_none_or(|r| r.trim().is_empty())
                {
                    return;
                }
                let mut msg = serde_json::Map::new();
                msg.insert("role".to_string(), json!("assistant"));
                msg.insert("content".to_string(), json!(text));
                if let Some(reasoning) = reasoning_content {
                    if !reasoning.is_empty() {
                        msg.insert("reasoning_content".to_string(), json!(reasoning));
                    }
                }
                if !tool_calls.is_empty() {
                    let calls: Vec<Value> = tool_calls
                        .iter()
                        .map(|call| {
                            json!({
                                "id": call.call_id,
                                "type": "function",
                                "function": {
                                    "name": call.name,
                                    "arguments": call.arguments,
                                }
                            })
                        })
                        .collect();
                    msg.insert("tool_calls".to_string(), Value::Array(calls));
                }
                if *interrupted == Some(true) {
                    msg.insert("interrupted".to_string(), json!(true));
                }
                self.messages.push(Value::Object(msg));
            }
            TurnEvent::ToolResult {
                call_id,
                result,
                error,
                recovery_code,
                parent_activity_id,
                ..
            } => {
                // ACP 子活动不进入顶层 provider_native_transcript。
                if parent_activity_id.is_some() || call_id.is_empty() {
                    return;
                }
                let content = if let Some(out) = result {
                    out.clone()
                } else if let Some(err) = error {
                    err.clone()
                } else {
                    match recovery_code {
                        Some(ToolRecoveryCode::ToolOutcomeUnknown) => {
                            "TOOL_OUTCOME_UNKNOWN: process interrupted before tool result was persisted".to_string()
                        }
                        Some(ToolRecoveryCode::ToolNotStarted) => {
                            "TOOL_NOT_STARTED: process interrupted before tool dispatch".to_string()
                        }
                        None => String::new(),
                    }
                };
                self.messages.push(json!({
                    "role": "tool",
                    "tool_call_id": call_id,
                    "content": content,
                }));
            }
            _ => {}
        }
    }

    pub fn into_messages(self) -> Vec<Value> {
        self.messages
    }
}

/// 统一投影入口：先对事件流执行内存虚拟闭合，再一次派生 `history` /
/// `provider_native_transcript` / `hook_trace_records`。
pub fn derive_session_projections(
    events: &[(u64, String, TurnEvent)],
) -> DerivedSessionProjections {
    let closed = with_virtual_closures(events);
    let synthesized_closer_count = closed.len().saturating_sub(events.len());

    let mut history_state = HistoryProjectionState::with_limit(pony_protocol::session_types::HISTORY_EMERGENCY_LIMIT);
    let mut native_state = NativeTranscriptProjectionState::new();
    let mut hook_trace_records = Vec::new();

    for (seq, _turn_id, event) in &closed {
        HistoryProjectionState::apply(&mut history_state, *seq, event);
        native_state.apply(event);
        if let TurnEvent::HookRecorded { records, .. } = event {
            hook_trace_records.extend(records.iter().cloned());
        }
    }

    DerivedSessionProjections {
        history: history_state.messages().to_vec(),
        provider_native_transcript: native_state.into_messages(),
        hook_trace_records,
        synthesized_closer_count,
    }
}


/// 将事件流中**尚未落入快照且未闭合**的轮次（崩溃残留）虚拟闭合后合并进 `SessionState`。
///
/// 与 `rebuild_history_from_turn_events_when_projection_empty` 不同，本函数**不要求**
/// `state.history` 为空——即使会话已有 ≥1 个已完成轮次，崩溃中的最新一轮也会从事件真源
/// 完整恢复（已派发未返回 → `TOOL_OUTCOME_UNKNOWN`，已宣告未派发 → `TOOL_NOT_STARTED`，
/// 补写 `StepEnd` + `TurnEnd(Interrupted)`），绝不丢失已完成步骤。
///
/// 返回补齐的闭合事件数（`0` 表示无未闭合轮次需要恢复）。
pub fn merge_open_turn_projections_from_events(
    state: &mut pony_protocol::session_types::SessionState,
    events: &[(u64, String, TurnEvent)],
) -> usize {
    if events.is_empty() {
        return 0;
    }
    let raw_events: Vec<TurnEvent> = events.iter().map(|(_, _, e)| e.clone()).collect();
    let open_ids: std::collections::HashSet<String> =
        crate::session::repair::open_turn_ids(&raw_events)
            .into_iter()
            .collect();
    if open_ids.is_empty() {
        return 0;
    }
    let existing_turns: std::collections::HashSet<&str> = state
        .history
        .iter()
        .filter_map(|msg| msg.turn_id.as_deref())
        .collect();
    let missing_open: Vec<(u64, String, TurnEvent)> = events
        .iter()
        .filter(|(_, tid, _)| open_ids.contains(tid) && !existing_turns.contains(tid.as_str()))
        .cloned()
        .collect();
    if missing_open.is_empty() {
        return 0;
    }
    let derived = derive_session_projections(&missing_open);
    if derived.history.is_empty() && derived.provider_native_transcript.is_empty() {
        return 0;
    }
    state.history.extend(derived.history);
    state
        .provider_native_transcript
        .extend(derived.provider_native_transcript);
    derived.synthesized_closer_count
}


/// `fold.rs` `Folder::finish` 专用入口：
/// - 若 `state.history` 为空（v2 单轨事件日志或纯事件会话），从 `event_records` 完整派生；
/// - 若 `state.history` 非空（legacy 会话已有已完成轮次），仅补齐事件流中尚未落快照且未闭合的崩溃轮次。
pub fn apply_folded_event_projections(
    state: &mut pony_protocol::session_types::SessionState,
    event_records: &[crate::session::fold::FoldedTurnEvent],
) {
    if event_records.is_empty() {
        return;
    }
    let indexed: Vec<(u64, String, TurnEvent)> = event_records
        .iter()
        .enumerate()
        .map(|(idx, rec)| (idx as u64, rec.turn_id.clone(), rec.event.clone()))
        .collect();
    if state.history.is_empty() {
        let derived = derive_session_projections(&indexed);
        if !derived.history.is_empty() {
            state.history = derived.history;
        }
        if state.provider_native_transcript.is_empty()
            && !derived.provider_native_transcript.is_empty()
        {
            state.provider_native_transcript = derived.provider_native_transcript;
        }
        if state.memory_write_hook_trace_records.is_empty()
            && !derived.hook_trace_records.is_empty()
        {
            state.memory_write_hook_trace_records = derived.hook_trace_records;
        }
    } else {
        let _ = merge_open_turn_projections_from_events(state, &indexed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pony_protocol::turn_event::{SerializedToolCall, TurnEndReason};

    #[test]
    fn derives_history_and_native_transcript_with_virtual_closure() {
        let events = vec![
            (
                0,
                "t1".to_string(),
                TurnEvent::UserMessage {
                    turn_id: "t1".into(),
                    text: "check repo".into(),
                    attachments: Vec::new(),
                    role: None,
                },
            ),
            (
                1,
                "t1".to_string(),
                TurnEvent::StepStart {
                    turn_id: "t1".into(),
                    step: 0,
                    first_token_latency_ms: None,
                },
            ),
            (
                2,
                "t1".to_string(),
                TurnEvent::AssistantMessage {
                    turn_id: "t1".into(),
                    step: 0,
                    text: "running bash".into(),
                    reasoning_content: None,
                    usage: None,
                    chunk_missing: None,
                    tool_calls: vec![SerializedToolCall {
                        call_id: "c1".into(),
                        name: "bash".into(),
                        arguments: r#"{"cmd":"ls"}"#.into(),
                    }],
                    interrupted: None,
                    protocol_replay_state: None,
                },
            ),
            (
                3,
                "t1".to_string(),
                TurnEvent::ToolCall {
                    turn_id: "t1".into(),
                    step: 0,
                    call_id: "c1".into(),
                    name: "bash".into(),
                    arguments: r#"{"cmd":"ls"}"#.into(),
                    started_at_ms: Some(10),
                    description: None,
                    parent_activity_id: None,
                },
            ),
        ];

        let derived = derive_session_projections(&events);
        assert_eq!(derived.synthesized_closer_count, 3);
        assert_eq!(derived.history.len(), 2, "user + interrupted checkpoint");
        assert_eq!(derived.history[0].role, "user");
        assert_eq!(derived.history[1].role, "assistant");

        assert_eq!(derived.provider_native_transcript.len(), 3);
        assert_eq!(derived.provider_native_transcript[0]["role"], "user");
        assert_eq!(derived.provider_native_transcript[1]["role"], "assistant");
        assert_eq!(
            derived.provider_native_transcript[1]["tool_calls"][0]["id"],
            "c1"
        );
        assert_eq!(derived.provider_native_transcript[2]["role"], "tool");
        assert_eq!(derived.provider_native_transcript[2]["tool_call_id"], "c1");
    }

    #[test]
    fn preserves_protocol_replay_state_verbatim() {
        let native = json!({
            "role": "assistant",
            "content": [{"type": "thinking", "thinking": "deep"}],
            "stop_reason": "tool_use"
        });
        let events = vec![
            (
                0,
                "t1".to_string(),
                TurnEvent::AssistantMessage {
                    turn_id: "t1".into(),
                    step: 0,
                    text: "ignored".into(),
                    reasoning_content: None,
                    usage: None,
                    chunk_missing: None,
                    tool_calls: Vec::new(),
                    interrupted: None,
                    protocol_replay_state: Some(native.clone()),
                },
            ),
            (
                1,
                "t1".to_string(),
                TurnEvent::TurnEnd {
                    turn_id: "t1".into(),
                    reason: TurnEndReason::Completed,
                    turn_duration_ms: Some(10),
                    error: None,
                    stop_reason: None,
                    failure_code: None,
                },
            ),
        ];
        let derived = derive_session_projections(&events);
        assert_eq!(derived.synthesized_closer_count, 0);
        assert_eq!(derived.provider_native_transcript, vec![native]);
    }

    #[test]
    fn recovers_crashed_turn_even_when_prior_completed_turns_exist() {
        let mut state = pony_protocol::session_types::SessionState {
            conversation_id: "s1".into(),
            title: "t".into(),
            summary: String::new(),
            history: vec![
                TurnHistoryMessage {
                    role: "user".into(),
                    content: "turn 1".into(),
                    attachments: Vec::new(),
                    turn_id: Some("t1".into()),
                    status: None,
                    model_name: None,
                    token_count: None,
                    reasoning_content: None,
                    kind: None,
                },
                TurnHistoryMessage {
                    role: "assistant".into(),
                    content: "done 1".into(),
                    attachments: Vec::new(),
                    turn_id: Some("t1".into()),
                    status: None,
                    model_name: None,
                    token_count: None,
                    reasoning_content: None,
                    kind: None,
                },
            ],
            display_history: Vec::new(),
            replace_generation: 0,
            provider_native_transcript: Vec::new(),
            turn_trace_history: Vec::new(),
            trace_migration_state: Default::default(),
            turn_trace_refs: None,
            long_term_memory_entries: Vec::new(),
            memory_write_evidence: Vec::new(),
            memory_write_hook_trace_records: Vec::new(),
            history_state_evidence: Vec::new(),
            turn_count: 1,
            last_referenced_file: None,
            updated_at_ms: 0,
            history_nodes: Vec::new(),
            history_branches: Vec::new(),
            history_cursor: Default::default(),
            event_watermark: 0,
            last_commit_watermark: 0,
            workspace_id: None,
            title_override: None,
            archived: false,
            ai_title: None,
            last_compacted_trace_turn_id: None,
        };
        let events = vec![
            (
                0,
                "t1".to_string(),
                TurnEvent::UserMessage {
                    turn_id: "t1".into(),
                    text: "turn 1".into(),
                    attachments: Vec::new(),
                    role: None,
                },
            ),
            (
                1,
                "t1".to_string(),
                TurnEvent::TurnEnd {
                    turn_id: "t1".into(),
                    reason: TurnEndReason::Completed,
                    turn_duration_ms: Some(10),
                    error: None,
                    stop_reason: None,
                    failure_code: None,
                },
            ),
            (
                2,
                "t2".to_string(),
                TurnEvent::UserMessage {
                    turn_id: "t2".into(),
                    text: "turn 2 crashed".into(),
                    attachments: Vec::new(),
                    role: None,
                },
            ),
            (
                3,
                "t2".to_string(),
                TurnEvent::AssistantMessage {
                    turn_id: "t2".into(),
                    step: 0,
                    text: "checking".into(),
                    reasoning_content: None,
                    usage: None,
                    chunk_missing: None,
                    tool_calls: vec![SerializedToolCall {
                        call_id: "call_x".into(),
                        name: "bash".into(),
                        arguments: "{}".into(),
                    }],
                    interrupted: None,
                    protocol_replay_state: None,
                },
            ),
        ];
        let closed_count = merge_open_turn_projections_from_events(&mut state, &events);
        assert_eq!(closed_count, 2, "TOOL_NOT_STARTED + TurnEnd(Interrupted)");
        assert_eq!(state.history.len(), 4, "turn 1 preserved + turn 2 recovered");
        assert_eq!(state.history[0].turn_id.as_deref(), Some("t1"));
        assert_eq!(state.history[2].turn_id.as_deref(), Some("t2"));
        assert_eq!(state.history[3].turn_id.as_deref(), Some("t2"));
        assert_eq!(state.provider_native_transcript.len(), 3);
        assert_eq!(state.provider_native_transcript[2]["role"], "tool");
    }
}
