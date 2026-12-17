//! Phase 3：单轨 `TurnEvent` 日志真源的 v1 → v2 迁移与兼容桥。
//!
//! 职责边界：
//! - 判定某段 `TurnEvent` 流是否仍停留在 v1（缺少 `UserMessage.role` / `AssistantMessage.tool_calls` 等
//!   Phase 1 新增的完整保真字段，或存量会话完全没有事件流）；
//! - 仅在存量会话**完全没有**原始过程事件流时，将既有 `SessionState.history` 幂等合成规范化的
//!   v2 `TurnEvent` 序列（绝不覆盖真实的过程事件流）；
//! - 为 Phase 4 清理双轨冗余快照命令提供可验证的等价回归基线。

use pony_protocol::session_types::{SessionState, TurnHistoryMessage, MessageStatus};
use pony_protocol::turn_event::{TurnEndReason, TurnEvent};

/// Phase 1/2/3 单轨事件流真源的 schema 版本号。
pub const SESSION_EVENT_SCHEMA_V2: u32 = 2;

/// 判定一段事件流是否为旧版 v1 形态（需要兼容路径兜底或按需补齐）。
///
/// - 空事件流视为无事件（需配合 `SessionState.history` 判断是否需要合成迁移）；
/// - 非空事件流中若任意 `UserMessage` 缺省 `role`，视为 v1 写入产物。
pub fn is_legacy_v1_event_stream(events: &[(u64, String, TurnEvent)]) -> bool {
    if events.is_empty() {
        return true;
    }
    events.iter().any(|(_, _, event)| match event {
        TurnEvent::UserMessage { role, .. } => role.is_none(),
        _ => false,
    })
}

/// 将旧版 `SessionState.history` 确定性地合成为规范化的 v2 `TurnEvent` 序列。
///
/// 设计约束：
/// 1. 严格单调递增 `seq`（0-based）；
/// 2. 所有用户/宿主消息显式写入 `role: Some(...)`，确保与 `derive_session_projections` 往返无损；
/// 3. 每个打开的 `turn_id` 在切换或流尾自动补齐配对的 `TurnEnd`，不留下悬空轮次；
/// 4. 纯函数、不读时钟、不访问磁盘或数据库。
pub fn synthesize_v2_events_from_history(
    history: &[TurnHistoryMessage],
    branch_id: &str,
) -> Vec<(u64, String, TurnEvent)> {
    let mut out: Vec<(u64, String, TurnEvent)> = Vec::new();
    let mut next_seq: u64 = 0;
    let mut open_turn: Option<(String, TurnEndReason)> = None;
    let mut synthetic_turn_idx: u64 = 0;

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
        let turn_id = msg.turn_id.clone().unwrap_or_else(|| {
            if msg.role == "assistant" {
                if let Some((ref current, _)) = open_turn {
                    return current.clone();
                }
            }
            synthetic_turn_idx += 1;
            format!("migrated-turn-{synthetic_turn_idx}")
        });

        let switching_turn = open_turn
            .as_ref()
            .map(|(cur, _)| cur != &turn_id)
            .unwrap_or(true);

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
            let interrupted = None;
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
                    interrupted,
                    protocol_replay_state: None,
                },
            ));
            next_seq = next_seq.saturating_add(1);
            if let Some((_, ref mut cur_reason)) = open_turn {
                *cur_reason = reason;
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
/// - 否则使用活动分支（缺省 `"main"`）合成规范化 v2 `TurnEvent` 序列。
pub fn upgrade_legacy_v1_session_state(
    state: &SessionState,
    existing_events: &[(u64, String, TurnEvent)],
) -> Option<Vec<(u64, String, TurnEvent)>> {
    if !existing_events.is_empty() || state.history.is_empty() {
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
        assert!(!is_legacy_v1_event_stream(&events));

        // 严格单调递增 seq 且保留分支标签。
        for (idx, (seq, branch, _)) in events.iter().enumerate() {
            assert_eq!(*seq, idx as u64);
            assert_eq!(branch, "main");
        }

        // 往返 derive_session_projections 无合成闭合事件且角色/内容完全一致。
        let derived = derive_session_projections(&events);
        assert_eq!(derived.synthesized_closer_count, 0);
        assert_eq!(derived.history.len(), 2);
        assert_eq!(derived.history[0].role, "user");
        assert_eq!(derived.history[0].content, "hello");
        assert_eq!(derived.history[1].role, "assistant");
        assert_eq!(derived.history[1].content, "hi there");
    }

    #[test]
    fn never_overwrites_existing_process_events() {
        let history = vec![TurnHistoryMessage {
            role: "user".into(),
            content: "legacy".into(),
            turn_id: Some("t1".into()),
            ..Default::default()
        }];
        let state = sample_state(history);
        let existing = vec![(
            0,
            "main".into(),
            TurnEvent::UserMessage {
                turn_id: "t1".into(),
                text: "live".into(),
                role: Some("user".into()),
                attachments: Vec::new(),
            },
        )];
        assert!(upgrade_legacy_v1_session_state(&state, &existing).is_none());
    }

    #[test]
    fn detects_v1_event_stream_missing_user_role() {
        let v1 = vec![(
            0,
            "main".into(),
            TurnEvent::UserMessage {
                turn_id: "t1".into(),
                text: "hi".into(),
                role: None,
                attachments: Vec::new(),
            },
        )];
        assert!(is_legacy_v1_event_stream(&v1));
    }
}
