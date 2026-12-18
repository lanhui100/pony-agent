//! Phase 3：单轨 `TurnEvent` 投影的存量历史合成与兼容桥。
//!
//! 与 [`super::log_migrate`] 的分工：
//! - `log_migrate` 负责将旧 blob `SessionState` 合成为 `PersistCommand` 日志流（含 provenance 与 parity 校验）；
//! - 本模块负责在**完全没有**原始 `TurnEvent` 流的存量会话上，将 `SessionState.history` 确定性地
//!   合成为规范化 `TurnEvent` 序列（继续遵循唯一权威的 `pony_protocol::turn_event::EVENT_SCHEMA_VERSION`）。
//! - 对于非空旧事件流（例如缺省 `UserMessage.role: None`），读路径通过
//!   `role.as_deref().unwrap_or("user")` 直接兼容，**绝不重写**既有过程事件流。

use pony_protocol::session_types::{MessageStatus, SessionState, TurnHistoryMessage};
use pony_protocol::turn_event::{TurnEndReason, TurnEvent};

/// 判断某个会话是否需要从 `SessionState.history` 合成事件流。
///
/// 仅当 `events` 为空且 `history` 非空时返回 `true`；非空事件流（包括缺省 `role: None` 的
/// 旧版 `UserMessage`）保持原样，由读路径兼容处理。
pub fn needs_history_synthesis(
    events: &[(u64, String, TurnEvent)],
    history: &[TurnHistoryMessage],
) -> bool {
    events.is_empty() && !history.is_empty()
}

/// 将旧版 `SessionState.history` 确定性地合成为规范化 `TurnEvent` 序列。
///
/// 设计约束：
/// 1. 严格单调递增 `seq`（0-based，饱和自增）；
/// 2. 所有非 `assistant` 消息显式写入 `role: Some(...)`，与 `HistoryProjectionState` /
///    `NativeTranscriptProjectionState` 往返一致；
/// 3. 每个打开的 `turn_id` 在切换或流尾自动补齐配对的 `TurnEnd`，不留下悬空轮次；
/// 4. 若同一 `turn_id` 内出现 `MessageStatus::Error` 的助手消息且其后仍有消息，立即用
///    `TurnEnd(Error)` 闭合该错误消息，防止后续消息覆盖其错误状态；
/// 5. 纯函数、不读时钟、不访问磁盘或数据库。
pub fn synthesize_v2_events_from_history(
    history: &[TurnHistoryMessage],
    branch_id: &str,
) -> Vec<(u64, String, TurnEvent)> {
    let mut out: Vec<(u64, String, TurnEvent)> = Vec::new();
    let mut next_seq: u64 = 0;
    let mut open_turn: Option<(String, TurnEndReason)> = None;
    let mut synthetic_turn_idx: u64 = 0;
    let mut closed_error_turn: Option<String> = None;

    let close_turn = |out: &mut Vec<(u64, String, TurnEvent)>,
                      next_seq: &mut u64,
                      open: Option<(String, TurnEndReason)>| {
        if let Some((turn_id, reason)) = open {
            out.push((
                *next_seq,
                branch_id.to_string(),
                TurnEvent::TurnEnd {
                    turn_id,
                    reason,
                    turn_duration_ms: None,
                    error: None,
                    stop_reason: None,
                    failure_code: None,
                },
            ));
            *next_seq = next_seq.saturating_add(1);
        }
    };

    for msg in history {
        let mut turn_id = msg.turn_id.clone().unwrap_or_else(|| {
            if msg.role == "assistant" && closed_error_turn.is_none() {
                if let Some((ref current, _)) = open_turn {
                    return current.clone();
                }
            }
            synthetic_turn_idx = synthetic_turn_idx.saturating_add(1);
            format!("migrated-turn-{synthetic_turn_idx}")
        });

        if let Some(err_tid) = closed_error_turn.take() {
            if turn_id == err_tid {
                synthetic_turn_idx = synthetic_turn_idx.saturating_add(1);
                turn_id = format!("{turn_id}-cont-{synthetic_turn_idx}");
            }
        }

        let switching_turn = open_turn
            .as_ref()
            .is_none_or(|(cur, _)| cur != &turn_id);

        if switching_turn {
            close_turn(&mut out, &mut next_seq, open_turn.take());
            out.push((
                next_seq,
                branch_id.to_string(),
                TurnEvent::TurnStart {
                    turn_id: turn_id.clone(),
                },
            ));
            next_seq = next_seq.saturating_add(1);
            open_turn = Some((turn_id.clone(), TurnEndReason::Completed));
        }

        if msg.role == "assistant" {
            let reason = match msg.status {
                Some(MessageStatus::Error) => TurnEndReason::Error,
                _ => TurnEndReason::Completed,
            };
            // 迁移的是已落盘的历史消息，保持 interrupted = None，避免投影器将其视为流式中间态丢弃。
            out.push((
                next_seq,
                branch_id.to_string(),
                TurnEvent::AssistantMessage {
                    turn_id: turn_id.clone(),
                    step: 0,
                    text: msg.content.clone(),
                    reasoning_content: None,
                    usage: None,
                    chunk_missing: None,
                    tool_calls: Vec::new(),
                    interrupted: None,
                    protocol_replay_state: None,
                },
            ));
            next_seq = next_seq.saturating_add(1);
            if let Some((_, ref mut cur_reason)) = open_turn {
                *cur_reason = reason.clone();
            }
            if matches!(reason, TurnEndReason::Error) {
                close_turn(&mut out, &mut next_seq, open_turn.take());
                closed_error_turn = Some(turn_id.clone());
            }
        } else {
            out.push((
                next_seq,
                branch_id.to_string(),
                TurnEvent::UserMessage {
                    turn_id: turn_id.clone(),
                    text: msg.content.clone(),
                    role: Some(msg.role.clone()),
                    attachments: msg.attachments.clone(),
                    display_text: None,
                },
            ));
            next_seq = next_seq.saturating_add(1);
        }
    }

    close_turn(&mut out, &mut next_seq, open_turn.take());
    out
}

/// 幂等升级入口：
/// - 若 `existing_events` **非空**，绝不覆盖原始过程事件流，返回 `None`；
/// - 若 `state.history` 为空，无需合成，返回 `None`；
/// - 否则使用活动分支（缺省 `"main"`）合成规范化 `TurnEvent` 序列。
pub fn upgrade_legacy_v1_session_state(
    state: &SessionState,
    existing_events: &[(u64, String, TurnEvent)],
) -> Option<Vec<(u64, String, TurnEvent)>> {
    if !needs_history_synthesis(existing_events, &state.history) {
        return None;
    }
    let branch_id = state
        .history_cursor
        .active_branch_id
        .as_deref()
        .unwrap_or("main");
    let synthesized = synthesize_v2_events_from_history(&state.history, branch_id);
    (!synthesized.is_empty()).then_some(synthesized)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::event_projection::derive_session_projections;
    use pony_protocol::session_types::HistoryCursor;

    fn sample_state(history: Vec<TurnHistoryMessage>) -> SessionState {
        SessionState {
            conversation_id: "s-mig".into(),
            title: "migrate".into(),
            summary: String::new(),
            history,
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
            turn_count: 0,
            last_referenced_file: None,
            updated_at_ms: 0,
            history_nodes: Vec::new(),
            history_branches: Vec::new(),
            history_cursor: HistoryCursor {
                active_branch_id: Some("main".into()),
                ..Default::default()
            },
            event_watermark: 0,
            last_commit_watermark: 0,
            workspace_id: None,
            title_override: None,
            archived: false,
            ai_title: None,
            last_compacted_trace_turn_id: None,
        }
    }

    #[test]
    fn synthesizes_v2_events_and_round_trips_through_projection() {
        let history = vec![
            TurnHistoryMessage {
                role: "user".into(),
                content: "hello".into(),
                turn_id: Some("t1".into()),
                ..Default::default()
            },
            TurnHistoryMessage {
                role: "assistant".into(),
                content: "hi there".into(),
                turn_id: Some("t1".into()),
                status: Some(MessageStatus::Done),
                ..Default::default()
            },
        ];
        let state = sample_state(history);
        let events = upgrade_legacy_v1_session_state(&state, &[]).expect("should synthesize");
        assert!(!needs_history_synthesis(&events, &state.history));

        for (idx, (seq, branch, _)) in events.iter().enumerate() {
            assert_eq!(*seq, idx as u64);
            assert_eq!(branch, "main");
        }

        let derived = derive_session_projections(&events);
        assert_eq!(derived.synthesized_closer_count, 0);
        assert_eq!(derived.history.len(), 2);
        assert_eq!(derived.history[0].role, "user");
        assert_eq!(derived.history[0].content, "hello");
        assert_eq!(derived.history[1].role, "assistant");
        assert_eq!(derived.history[1].content, "hi there");
    }

    #[test]
    fn preserves_host_role_on_round_trip() {
        let history = vec![TurnHistoryMessage {
            role: "host".into(),
            content: "resume now".into(),
            turn_id: Some("t-host".into()),
            ..Default::default()
        }];
        let events = synthesize_v2_events_from_history(&history, "main");
        let derived = derive_session_projections(&events);
        assert_eq!(derived.synthesized_closer_count, 0);
        assert_eq!(derived.history.len(), 1);
        assert_eq!(derived.history[0].role, "host");
        assert_eq!(derived.history[0].content, "resume now");
        assert_eq!(
            derived.provider_native_transcript[0]
                .get("role")
                .and_then(|v| v.as_str()),
            Some("host")
        );
    }

    #[test]
    fn preserves_error_status_when_followed_by_another_message_in_same_turn() {
        let history = vec![
            TurnHistoryMessage {
                role: "user".into(),
                content: "run".into(),
                turn_id: Some("t1".into()),
                ..Default::default()
            },
            TurnHistoryMessage {
                role: "assistant".into(),
                content: "boom".into(),
                turn_id: Some("t1".into()),
                status: Some(MessageStatus::Error),
                ..Default::default()
            },
            TurnHistoryMessage {
                role: "assistant".into(),
                content: "recovered".into(),
                turn_id: Some("t1".into()),
                status: Some(MessageStatus::Done),
                ..Default::default()
            },
        ];
        let events = synthesize_v2_events_from_history(&history, "main");
        let derived = derive_session_projections(&events);
        assert_eq!(derived.synthesized_closer_count, 0);
        assert_eq!(derived.history.len(), 3);
        assert_eq!(derived.history[1].content, "boom");
        assert_eq!(derived.history[1].status, Some(MessageStatus::Error));
        assert_eq!(derived.history[2].content, "recovered");
    }

    #[test]
    fn preserves_next_distinct_turn_id_after_error_turn() {
        let history = vec![
            TurnHistoryMessage {
                role: "user".into(),
                content: "q1".into(),
                turn_id: Some("t1".into()),
                ..Default::default()
            },
            TurnHistoryMessage {
                role: "assistant".into(),
                content: "boom".into(),
                turn_id: Some("t1".into()),
                status: Some(MessageStatus::Error),
                ..Default::default()
            },
            TurnHistoryMessage {
                role: "user".into(),
                content: "q2".into(),
                turn_id: Some("t2".into()),
                ..Default::default()
            },
            TurnHistoryMessage {
                role: "assistant".into(),
                content: "ok".into(),
                turn_id: Some("t2".into()),
                status: Some(MessageStatus::Done),
                ..Default::default()
            },
        ];
        let events = synthesize_v2_events_from_history(&history, "main");
        let derived = derive_session_projections(&events);
        assert_eq!(derived.synthesized_closer_count, 0);
        assert_eq!(derived.history.len(), 4);
        assert_eq!(derived.history[1].status, Some(MessageStatus::Error));
        assert_eq!(derived.history[2].turn_id.as_deref(), Some("t2"));
        assert_eq!(derived.history[3].turn_id.as_deref(), Some("t2"));
    }

    #[test]
    fn never_overwrites_existing_process_events_and_skips_empty_history() {
        let empty = sample_state(Vec::new());
        assert!(upgrade_legacy_v1_session_state(&empty, &[]).is_none());

        let state = sample_state(vec![TurnHistoryMessage {
            role: "user".into(),
            content: "legacy".into(),
            turn_id: Some("t1".into()),
            ..Default::default()
        }]);
        let existing = vec![(
            0,
            "main".into(),
            TurnEvent::UserMessage {
                turn_id: "t1".into(),
                text: "live".into(),
                role: None,
                attachments: Vec::new(),
                display_text: None,
            },
        )];
        assert!(!needs_history_synthesis(&existing, &state.history));
        assert!(upgrade_legacy_v1_session_state(&state, &existing).is_none());
    }
}
