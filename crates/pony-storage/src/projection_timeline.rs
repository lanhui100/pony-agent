//! UI 时间线投影（双投影分离：Model Surface vs UI Timeline）。
//!
//! - **Model Surface**（`HistoryProjectionState`）：消费 `TurnEvent::HistorySquash` 时按
//!   表面位置（surface-position span）裁剪至 `base_seq` 并在头部注入 `CompactionCheckpoint`
//!   摘要，保证模型只看到压缩后的有效窗口。
//! - **UI Timeline**（[`UiTimelineProjectionState`]）：消费同一份 append-only 事件流，
//!   在 `TurnEvent::HistorySquash` 时**不删除** `base_seq` 及之前的历史消息，而是在
//!   `base_seq` 对应的表面位置之后原位插入一条 `HistoryMessageKind::CompactionCheckpoint`
//!   分隔节点，使 TUI/桌面端在同一个会话中保留完整前文，仅在中间展示「会话已压缩」标记。

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::projection::{
    fold_all, fold_all_with_branches, fold_all_with_dag, HistoryProjectionState, Projection,
};
use crate::session::dedupe_user_messages_by_turn;
use crate::session::{HistoryBranch, HistoryMessageKind, HistoryNode, TurnHistoryMessage};
use pony_protocol::turn_event::TurnEvent;

/// UI 时间线投影状态（保留压缩前消息 + 原位插入压缩检查点）。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct UiTimelineProjectionState {
    /// 完整 UI 时间线消息（含原位插入的 `CompactionCheckpoint`）。
    messages: Vec<(u64, TurnHistoryMessage)>,
    /// 同步镜像的 Model Surface 投影（复用全部非 squash 折叠与失败轮检查点合成）。
    shadow: HistoryProjectionState,
    /// 模型表面替换代数（每次 `HistorySquash` 单调 +1）。
    #[serde(default)]
    replace_generation: u64,
}

impl UiTimelineProjectionState {
    /// 返回完整 UI 时间线消息列表。
    pub fn messages(&self) -> Vec<TurnHistoryMessage> {
        self.messages
            .iter()
            .map(|(_, message)| message.clone())
            .collect()
    }

    /// 返回带事件 seq 的只读时间线视图。
    pub fn messages_with_seq(&self) -> &[(u64, TurnHistoryMessage)] {
        &self.messages
    }

    /// 返回当前模型表面替换代数（0 表示尚未压缩）。
    pub fn replace_generation(&self) -> u64 {
        self.replace_generation
    }
}

/// 按表面位置（surface-position span）定位 `base_seq` 所在索引：
/// 1. 优先精确命中 `msg_seq == base_seq`（支持二次压缩以旧检查点 seq 或任意保留消息 seq 为边界）；
/// 2. 否则退化到最后一个非检查点且 `msg_seq <= base_seq` 的真实消息位置（避免高 seq 旧检查点污染数值比较）。
pub(crate) fn locate_squash_cut_index(
    messages: &[(u64, TurnHistoryMessage)],
    base_seq: u64,
) -> Option<usize> {
    messages
        .iter()
        .rposition(|(msg_seq, _)| *msg_seq == base_seq)
        .or_else(|| {
            messages
                .iter()
                .rposition(|(msg_seq, msg)| !msg.is_compaction_checkpoint() && *msg_seq <= base_seq)
        })
}

impl Projection<UiTimelineProjectionState> for UiTimelineProjectionState {
    fn init() -> UiTimelineProjectionState {
        UiTimelineProjectionState {
            messages: Vec::new(),
            // shadow 不做窗口截断，确保非 squash 事件只追加或就地更新末条，
            // 从而与 `messages` 保持 1:1 增量同步。
            shadow: HistoryProjectionState::with_limit(usize::MAX),
            replace_generation: 0,
        }
    }

    fn apply(state: &mut UiTimelineProjectionState, seq: u64, event: &TurnEvent) {
        if let TurnEvent::HistorySquash {
            base_seq,
            summary_message,
        } = event
        {
            state.replace_generation = state.replace_generation.saturating_add(1);
            // 同步更新 shadow（清理 pending 并同步模型表面边界），但不清空 UI 时间线前文。
            HistoryProjectionState::apply(&mut state.shadow, seq, event);

            // 按表面位置（surface-position span）定位插入点，防止多次压缩后非单调 seq 导致落位错乱。
            let insert_pos =
                locate_squash_cut_index(&state.messages, *base_seq).map_or(0, |idx| idx + 1);
            state.messages.insert(
                insert_pos,
                (
                    seq,
                    TurnHistoryMessage {
                        role: "user".to_string(),
                        content: summary_message.clone(),
                        kind: Some(HistoryMessageKind::CompactionCheckpoint),
                        ..Default::default()
                    },
                ),
            );
            return;
        }

        let before_len = state.shadow.messages_with_seq().len();
        HistoryProjectionState::apply(&mut state.shadow, seq, event);
        let after = state.shadow.messages_with_seq();

        if after.len() > before_len {
            for entry in &after[before_len..] {
                state.messages.push(entry.clone());
            }
        } else if let Some((last_seq, last_msg)) = after.last() {
            // TurnEnd 等事件可能就地更新末条 assistant 消息的 status / kind；
            // 显式跳过检查点，防止任何同 seq 情况误覆写检查点。
            if let Some((_, target)) = state
                .messages
                .iter_mut()
                .rev()
                .find(|(msg_seq, msg)| msg_seq == last_seq && !msg.is_compaction_checkpoint())
            {
                *target = last_msg.clone();
            }
        }
    }
}

/// 从单分支事件流重建 UI 时间线与替换代数（复用 B222 按 `turn_id` 幂等去重口径）。
pub fn display_history_from_turn_events(
    events: &[(u64, TurnEvent)],
) -> (Vec<TurnHistoryMessage>, u64) {
    let state = fold_all::<_, UiTimelineProjectionState>(events);
    (
        dedupe_user_messages_by_turn(state.messages()),
        state.replace_generation(),
    )
}

/// 从多分支事件流按血缘重建 UI 时间线与替换代数（复用 B222 去重口径）。
#[expect(clippy::implicit_hasher, reason = "internal branch lookup map uses default std HashMap")]
pub fn display_history_from_turn_events_with_branches(
    events: &[(u64, String, TurnEvent)],
    initial_branch: &str,
    node_branch: &HashMap<&str, &str>,
    history_branches: &[HistoryBranch],
) -> (Vec<TurnHistoryMessage>, u64) {
    let state = fold_all_with_branches::<UiTimelineProjectionState, UiTimelineProjectionState>(
        events,
        initial_branch,
        node_branch,
        history_branches,
    );
    (
        dedupe_user_messages_by_turn(state.messages()),
        state.replace_generation(),
    )
}

/// 从多分支事件流按 Ancestor DAG 重建 UI 时间线与替换代数。
pub fn display_history_from_dag_events(
    events: &[(u64, String, TurnEvent)],
    target_node_id: &str,
    nodes: &[HistoryNode],
    branches: &[HistoryBranch],
) -> (Vec<TurnHistoryMessage>, u64) {
    let state = fold_all_with_dag::<_, UiTimelineProjectionState>(
        events,
        target_node_id,
        nodes,
        branches,
    );
    (
        dedupe_user_messages_by_turn(state.messages()),
        state.replace_generation(),
    )
}

/// 单分支事件流同时重建 Model Surface (`history`)、UI Timeline (`display_history`) 与替换代数。
pub fn rebuild_single_history_and_timeline(
    events: &[(u64, TurnEvent)],
) -> (Vec<TurnHistoryMessage>, Vec<TurnHistoryMessage>, u64) {
    let history = crate::session::history_from_turn_events(events);
    let (timeline, replace_gen) = display_history_from_turn_events(events);
    (history, timeline, replace_gen)
}

/// 多分支事件流按血缘同时重建 Model Surface (`history`)、UI Timeline (`display_history`) 与替换代数。
#[expect(clippy::implicit_hasher, reason = "internal branch lookup map uses default std HashMap")]
pub fn rebuild_branch_history_and_timeline(
    events: &[(u64, String, TurnEvent)],
    initial_branch: &str,
    node_branch: &HashMap<&str, &str>,
    history_branches: &[HistoryBranch],
) -> (Vec<TurnHistoryMessage>, Vec<TurnHistoryMessage>, u64) {
    let history = crate::session::history_from_branch_events(
        events,
        initial_branch,
        node_branch,
        history_branches,
    );
    let (timeline, replace_gen) = display_history_from_turn_events_with_branches(
        events,
        initial_branch,
        node_branch,
        history_branches,
    );
    (history, timeline, replace_gen)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pony_protocol::turn_event::TurnEndReason;

    fn seq_events(events: Vec<TurnEvent>) -> Vec<(u64, TurnEvent)> {
        events
            .into_iter()
            .enumerate()
            .map(|(idx, event)| ((idx as u64) + 1, event))
            .collect()
    }

    #[test]
    fn ui_timeline_preserves_pre_compaction_messages_and_inserts_checkpoint() {
        let events = seq_events(vec![
            TurnEvent::UserMessage {
                turn_id: "t1".to_string(),
                text: "旧问题".to_string(),
                attachments: Vec::new(),
                role: None,
                display_text: None,
            },
            TurnEvent::AssistantMessage {
                turn_id: "t1".to_string(),
                step: 0,
                text: "旧回答".to_string(),
                reasoning_content: None,
                usage: None,
                chunk_missing: None,
                tool_calls: Vec::new(),
                interrupted: None,
                protocol_replay_state: None,
            },
            TurnEvent::UserMessage {
                turn_id: "t2".to_string(),
                text: "保留问题".to_string(),
                attachments: Vec::new(),
                role: None,
                display_text: None,
            },
            TurnEvent::HistorySquash {
                // 1-based seq: t1 user=1, t1 assistant=2, t2 user=3
                base_seq: 2,
                summary_message: "摘要内容".to_string(),
            },
            TurnEvent::AssistantMessage {
                turn_id: "t2".to_string(),
                step: 0,
                text: "保留回答".to_string(),
                reasoning_content: None,
                usage: None,
                chunk_missing: None,
                tool_calls: Vec::new(),
                interrupted: None,
                protocol_replay_state: None,
            },
        ]);

        let (timeline, gen) = display_history_from_turn_events(&events);
        assert_eq!(gen, 1);
        let contents: Vec<&str> = timeline.iter().map(|m| m.content.as_str()).collect();
        assert_eq!(
            contents,
            vec!["旧问题", "旧回答", "摘要内容", "保留问题", "保留回答"]
        );
        assert_eq!(
            timeline[2].kind,
            Some(HistoryMessageKind::CompactionCheckpoint)
        );

        let model = fold_all::<_, HistoryProjectionState>(&events);
        assert_eq!(model.replace_generation(), 1);
        let model_msgs = model.messages();
        let model_contents: Vec<&str> = model_msgs.iter().map(|m| m.content.as_str()).collect();
        assert_eq!(model_contents, vec!["摘要内容", "保留问题", "保留回答"]);
        assert_eq!(
            model_msgs[0].kind,
            Some(HistoryMessageKind::CompactionCheckpoint)
        );
    }

    /// P0-3 回归：带保留窗口的连续两次压缩（压缩 [S1, u2] 保留 [a2]，base_seq = u2_seq < S1_seq）。
    /// Model Surface 绝不泄露旧 S1，UI Timeline 精确落位在 u2 与 a2 之间。
    #[test]
    fn sequential_compactions_with_retained_window_do_not_leak_old_summary() {
        let events = vec![
            (
                1,
                TurnEvent::UserMessage {
                    turn_id: "t1".to_string(),
                    text: "u1".to_string(),
                    attachments: Vec::new(),
                    role: None,
                    display_text: None,
                },
            ),
            (
                2,
                TurnEvent::AssistantMessage {
                    turn_id: "t1".to_string(),
                    step: 0,
                    text: "a1".to_string(),
                    reasoning_content: None,
                    usage: None,
                    chunk_missing: None,
                    tool_calls: Vec::new(),
                    interrupted: None,
                    protocol_replay_state: None,
                },
            ),
            (
                3,
                TurnEvent::UserMessage {
                    turn_id: "t2".to_string(),
                    text: "u2".to_string(),
                    attachments: Vec::new(),
                    role: None,
                    display_text: None,
                },
            ),
            (
                4,
                TurnEvent::AssistantMessage {
                    turn_id: "t2".to_string(),
                    step: 0,
                    text: "a2".to_string(),
                    reasoning_content: None,
                    usage: None,
                    chunk_missing: None,
                    tool_calls: Vec::new(),
                    interrupted: None,
                    protocol_replay_state: None,
                },
            ),
            // 第一次压缩：压缩 [u1, a1]，保留 [u2, a2] ⇒ S1 seq = 5 > u2 seq = 3
            (
                5,
                TurnEvent::HistorySquash {
                    base_seq: 2,
                    summary_message: "S1".to_string(),
                },
            ),
            // 第二次压缩：压缩 [S1, u2]，保留 [a2] ⇒ base_seq = 3 (< S1 seq 5!)
            (
                6,
                TurnEvent::HistorySquash {
                    base_seq: 3,
                    summary_message: "S2".to_string(),
                },
            ),
        ];

        let model = fold_all::<_, HistoryProjectionState>(&events);
        assert_eq!(model.replace_generation(), 2);
        let model_msgs = model.messages();
        let model_contents: Vec<&str> = model_msgs.iter().map(|m| m.content.as_str()).collect();
        assert_eq!(
            model_contents,
            vec!["S2", "a2"],
            "二次压缩不得因 S1 seq(5) > base_seq(3) 泄露旧摘要 S1"
        );

        let (timeline, gen) = display_history_from_turn_events(&events);
        assert_eq!(gen, 2);
        let ui_contents: Vec<&str> = timeline.iter().map(|m| m.content.as_str()).collect();
        assert_eq!(ui_contents, vec!["u1", "a1", "S1", "u2", "S2", "a2"]);
    }

    /// P0-3 回归：二次压缩仅压旧摘要 [S1]、保留 [u2, a2]（base_seq = S1_seq = 5 > a2_seq = 4）。
    /// Model Surface 绝不误删保留窗口 [u2, a2]，UI Timeline 精确落位在 S1 之后、u2 之前。
    #[test]
    fn sequential_compaction_targeting_prior_checkpoint_preserves_retained_window() {
        let events = vec![
            (
                1,
                TurnEvent::UserMessage {
                    turn_id: "t1".to_string(),
                    text: "u1".to_string(),
                    attachments: Vec::new(),
                    role: None,
                    display_text: None,
                },
            ),
            (
                2,
                TurnEvent::AssistantMessage {
                    turn_id: "t1".to_string(),
                    step: 0,
                    text: "a1".to_string(),
                    reasoning_content: None,
                    usage: None,
                    chunk_missing: None,
                    tool_calls: Vec::new(),
                    interrupted: None,
                    protocol_replay_state: None,
                },
            ),
            (
                3,
                TurnEvent::UserMessage {
                    turn_id: "t2".to_string(),
                    text: "u2".to_string(),
                    attachments: Vec::new(),
                    role: None,
                    display_text: None,
                },
            ),
            (
                4,
                TurnEvent::AssistantMessage {
                    turn_id: "t2".to_string(),
                    step: 0,
                    text: "a2".to_string(),
                    reasoning_content: None,
                    usage: None,
                    chunk_missing: None,
                    tool_calls: Vec::new(),
                    interrupted: None,
                    protocol_replay_state: None,
                },
            ),
            (
                5,
                TurnEvent::HistorySquash {
                    base_seq: 2,
                    summary_message: "S1".to_string(),
                },
            ),
            (
                6,
                TurnEvent::HistorySquash {
                    base_seq: 5,
                    summary_message: "S2".to_string(),
                },
            ),
        ];

        let model = fold_all::<_, HistoryProjectionState>(&events);
        let model_msgs = model.messages();
        let model_contents: Vec<&str> = model_msgs.iter().map(|m| m.content.as_str()).collect();
        assert_eq!(
            model_contents,
            vec!["S2", "u2", "a2"],
            "base_seq 指向旧检查点时不得误删保留窗口 [u2, a2]"
        );

        let (timeline, _) = display_history_from_turn_events(&events);
        let ui_contents: Vec<&str> = timeline.iter().map(|m| m.content.as_str()).collect();
        assert_eq!(ui_contents, vec!["u1", "a1", "S1", "S2", "u2", "a2"]);
    }

    #[test]
    fn ui_timeline_supports_multiple_compactions_and_failed_turn_status() {
        let events = seq_events(vec![
            TurnEvent::UserMessage {
                turn_id: "t1".to_string(),
                text: "第一问".to_string(),
                attachments: Vec::new(),
                role: None,
                display_text: None,
            },
            TurnEvent::AssistantMessage {
                turn_id: "t1".to_string(),
                step: 0,
                text: "第一答".to_string(),
                reasoning_content: None,
                usage: None,
                chunk_missing: None,
                tool_calls: Vec::new(),
                interrupted: None,
                protocol_replay_state: None,
            },
            TurnEvent::TurnEnd {
                turn_id: "t1".to_string(),
                reason: TurnEndReason::Completed,
                turn_duration_ms: None,
                error: None,
                stop_reason: None,
                failure_code: None,
            },
            TurnEvent::HistorySquash {
                base_seq: 2,
                summary_message: "第一次摘要".to_string(),
            },
            TurnEvent::UserMessage {
                turn_id: "t2".to_string(),
                text: "第二问".to_string(),
                attachments: Vec::new(),
                role: None,
                display_text: None,
            },
            TurnEvent::AssistantMessage {
                turn_id: "t2".to_string(),
                step: 0,
                text: "第二答".to_string(),
                reasoning_content: None,
                usage: None,
                chunk_missing: None,
                tool_calls: Vec::new(),
                interrupted: None,
                protocol_replay_state: None,
            },
            TurnEvent::HistorySquash {
                base_seq: 6,
                summary_message: "第二次摘要".to_string(),
            },
        ]);

        let (timeline, gen) = display_history_from_turn_events(&events);
        assert_eq!(gen, 2);
        let contents: Vec<&str> = timeline.iter().map(|m| m.content.as_str()).collect();
        assert_eq!(
            contents,
            vec!["第一问", "第一答", "第一次摘要", "第二问", "第二答", "第二次摘要"]
        );
        assert_eq!(
            timeline[2].kind,
            Some(HistoryMessageKind::CompactionCheckpoint)
        );
        assert_eq!(
            timeline[5].kind,
            Some(HistoryMessageKind::CompactionCheckpoint)
        );
    }
}
