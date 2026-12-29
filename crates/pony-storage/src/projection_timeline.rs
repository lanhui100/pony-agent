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
use crate::session::{HistoryBranch, HistoryMessageKind, HistoryNode, TurnHistoryMessage};
use pony_protocol::session_types::DISPLAY_HISTORY_EMERGENCY_LIMIT;
use pony_protocol::turn_event::TurnEvent;

/// 后台结算通知（子智能体/队友/作业）消息的**唯一 header 前缀**（durable 文本契约）。
///
/// 真源落在 `pony-storage`（storage 不依赖 core，core 以
/// `agent::orchestration::SUBAGENT_SETTLEMENT_HEADER` re-export 同一常量）；UI 时间线/
/// 桌面投影/标题派生共用本常量判定，禁止复制第二份字面量。
pub const SUBAGENT_SETTLEMENT_HEADER: &str = "[子智能体结算通知]";
/// 旧名兼容别名（值与 [`SUBAGENT_SETTLEMENT_HEADER`] 逐字相同）。
pub const LEGACY_SETTLEMENT_DETAIL_PREFIX: &str = SUBAGENT_SETTLEMENT_HEADER;
/// 旧日志结算行在 UI 时间线的占位通告（不含详情与输出摘要，fail-soft）。
pub const LEGACY_SETTLEMENT_NOTICE_TEXT: &str = "── 后台任务已结算（旧日志未保存摘要） ──";
/// 结算通知主题行特征（`format_subagent_settlement_message` 固定输出
/// `以下…，请根据结果继续处理或汇总：`）。与首行 header 共同构成结构签名（R9），避免真实
/// 用户消息恰好以 header 开头时被误改写/丢弃；core `is_settlement_notification_text` 共用本判据。
pub const SUBAGENT_SETTLEMENT_BODY_SIGNATURE: &str = "请根据结果继续处理或汇总：";

/// R14：逐行扫描结算通知结构签名块（首行 == `SUBAGENT_SETTLEMENT_HEADER` 且其后的正文块
/// 含 [`SUBAGENT_SETTLEMENT_BODY_SIGNATURE`]），返回到文末的块视图。**不再按 `\n\n` 等
/// 分隔符切分自由文本**：mailbox 消息正文可含空行，任何按首个空行切分的做法都会错位。
/// core / storage / TUI / 桌面 / 标题共用本 helper（唯一结构判据）。
pub fn settlement_notification_block(text: &str) -> Option<&str> {
    let mut offset = 0usize;
    for line in text.split_inclusive('\n') {
        if line.trim_end() == SUBAGENT_SETTLEMENT_HEADER {
            let block = text[offset..].trim_end();
            if block.contains(SUBAGENT_SETTLEMENT_BODY_SIGNATURE) {
                return Some(block);
            }
        }
        offset += line.len();
    }
    None
}

/// 一段模型面/历史面文本是否为「结算通知详情」（R14：逐行扫描结构签名块；mailbox 前缀行可
/// 出现在块前，块自身首行必须恰为 [`SUBAGENT_SETTLEMENT_HEADER`] 且正文含主题行特征）。
/// 与 core `turn_events::settlement_display_text` 同口径（存储/桌面/标题共用的唯一判据）。
pub fn is_settlement_notification_text(text: &str) -> bool {
    settlement_notification_block(text).is_some()
}

/// 单行 user 消息的 UI 展示覆盖判定：`Some(content)` ⇒ UI 时间线用 `role = "system"` + content。
///
/// - `display_text` 非空白（新日志，结算唤醒轮摘要）⇒ 摘要；
/// - `display_text` 缺省/空白且正文（剥离 mailbox 前缀后）以结算通知头开头（旧日志）⇒ 固定占位通告；
/// - 其余 `None`（普通用户消息按现状回落 `role = "user"`）。
pub fn ui_system_display_for_user_row(text: &str, display_text: Option<&str>) -> Option<String> {
    if let Some(summary) = display_text.map(str::trim).filter(|value| !value.is_empty()) {
        return Some(summary.to_string());
    }
    if is_settlement_notification_text(text) {
        return Some(LEGACY_SETTLEMENT_NOTICE_TEXT.to_string());
    }
    None
}

/// 把模型面历史行收敛为 UI 展示行：旧日志结算详情行（`role = "user"` 且正文以结算
/// 通知头开头）⇒ `role = "system"` 固定占位通告；其余行原样保留。
pub(crate) fn ui_display_row_from_stored_history(
    message: &TurnHistoryMessage,
) -> TurnHistoryMessage {
    if message.role == "user" {
        if let Some(content) = ui_system_display_for_user_row(&message.content, None) {
            return TurnHistoryMessage {
                role: "system".to_string(),
                content,
                ..message.clone()
            };
        }
    }
    message.clone()
}

/// 只有模型面 `history` 的载体（会话日志 fold / 节点快照）物化 UI 时间线：含结算通知
/// 详情行时按同一展示覆盖口径收敛为 system 占位通告；否则 `None`（调用方保持
/// `display_history` 为空，继续走 `ui_timeline()` 的 history 回退）。
pub fn display_history_materialized_from_stored_history(
    history: &[TurnHistoryMessage],
) -> Option<Vec<TurnHistoryMessage>> {
    let has_settlement_row = history
        .iter()
        .any(|message| message.role == "user" && is_settlement_notification_text(&message.content));
    if !has_settlement_row {
        return None;
    }
    let mut rows: Vec<TurnHistoryMessage> = history
        .iter()
        .map(ui_display_row_from_stored_history)
        .collect();
    truncate_display_history_tail(&mut rows);
    Some(rows)
}

fn ui_system_display_for_event(event: &TurnEvent) -> Option<String> {
    let TurnEvent::UserMessage {
        text,
        display_text,
        role,
        ..
    } = event
    else {
        return None;
    };
    if role.as_deref().is_some_and(|role| role != "user") {
        return None;
    }
    ui_system_display_for_user_row(text, display_text.as_deref())
}

/// 模型面历史是否含结算通知详情 user 行（同展示覆盖鲁棒判据）。
pub(crate) fn history_contains_settlement_detail(history: &[TurnHistoryMessage]) -> bool {
    history
        .iter()
        .any(|message| message.role == "user" && is_settlement_notification_text(&message.content))
}

/// `display_history` 是否含旧日志结算占位通告行（R13：日志 fold 先填占位后仍需事件重建）。
pub(crate) fn display_history_has_legacy_settlement_placeholder(
    display_history: &[TurnHistoryMessage],
) -> bool {
    display_history.iter().any(|message| {
        message.role == "system" && message.content == LEGACY_SETTLEMENT_NOTICE_TEXT
    })
}

/// 会话是否需要由 `turn_events` 重建双投影（R13 扩展）：
/// - 历史空；
/// - `display_history` 空且模型面历史含压缩检查点；
/// - 模型面历史含结算通知详情行，且 `display_history` 为空 **或含旧日志占位通告行**
///   （后者由 fold 先行物化占位，仍需事件重建用真实 `display_text` 摘要覆盖；无事件时
///   重建循环直接跳过，占位通告保留）。
pub(crate) fn session_needs_history_rebuild(
    state: &pony_protocol::session_types::SessionState,
) -> bool {
    if state.history.is_empty() {
        return true;
    }
    if state.display_history.is_empty()
        && state.history.iter().any(TurnHistoryMessage::is_compaction_checkpoint)
    {
        return true;
    }
    history_contains_settlement_detail(&state.history)
        && (state.display_history.is_empty()
            || display_history_has_legacy_settlement_placeholder(&state.display_history))
}

/// R7/R8：按事件流收集每轮**最后一条非空** `UserMessage.display_text`（与正文 last-wins 同口径）。
pub(crate) fn display_texts_by_turn_from_events(
    events: &[(u64, String, TurnEvent)],
) -> HashMap<String, String> {
    let mut by_turn: HashMap<String, String> = HashMap::new();
    for (_, _, event) in events {
        if let TurnEvent::UserMessage {
            turn_id,
            display_text,
            ..
        } = event
        {
            if let Some(text) = display_text
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                by_turn.insert(turn_id.clone(), text.to_string());
            }
        }
    }
    by_turn
}

fn truncate_display_history_tail(rows: &mut Vec<TurnHistoryMessage>) {
    if rows.len() > DISPLAY_HISTORY_EMERGENCY_LIMIT {
        let keep_from = rows.len() - DISPLAY_HISTORY_EMERGENCY_LIMIT;
        rows.drain(..keep_from);
    }
}

/// R7：以有界模型面 `history` 为底物化 UI 时间线（与 `history` 1:1、天然 bounded、rewind-safe）：
/// 按 `turn_id` 取该轮 `display_text` 摘要，缺省时按结算通知结构签名兜底，把对应用户行改写为
/// system 展示行；结果按 `DISPLAY_HISTORY_EMERGENCY_LIMIT` 截断（保留尾部）。
fn bounded_display_history_from_history(
    history: &[TurnHistoryMessage],
    display_texts: &HashMap<String, String>,
) -> Vec<TurnHistoryMessage> {
    let mut rows: Vec<TurnHistoryMessage> = history
        .iter()
        .map(|message| {
            if message.role != "user" {
                return message.clone();
            }
            let display_text = message
                .turn_id
                .as_deref()
                .and_then(|turn_id| display_texts.get(turn_id).map(String::as_str));
            match ui_system_display_for_user_row(&message.content, display_text) {
                Some(content) => TurnHistoryMessage {
                    role: "system".to_string(),
                    content,
                    ..message.clone()
                },
                None => message.clone(),
            }
        })
        .collect();
    truncate_display_history_tail(&mut rows);
    rows
}

/// R7：压缩路径保留压缩前前文的事件全量时间线时，必须剔除同分支 `TurnRewound` 轮次
/// （避免已撤回轮次在 UI 复活），并按展示上限截断（避免长会话每次装载读放大）。
fn trim_rebuilt_timeline_for_rewinds(
    nodes: &[HistoryNode],
    timeline: Vec<TurnHistoryMessage>,
) -> Vec<TurnHistoryMessage> {
    let rewound_turns: std::collections::HashSet<&str> = nodes
        .iter()
        .filter(|node| matches!(node.kind, crate::session::HistoryNodeKind::TurnRewound))
        .filter_map(|node| node.turn_id.as_deref())
        .collect();
    let mut rows: Vec<TurnHistoryMessage> = timeline
        .into_iter()
        .filter(|message| match message.turn_id.as_deref() {
            Some(turn_id) => !rewound_turns.contains(turn_id),
            None => true,
        })
        .collect();
    truncate_display_history_tail(&mut rows);
    rows
}

/// 事件重建结果落到会话双投影：模型面仅在空时回填；展示面按替换代数物化，
/// 且**不得缩短已有 UI 时间线**（R6：事件流可能只是已有展示面的子集）。
///
/// R7：无压缩时不再用未裁剪的事件全量 timeline 覆盖展示面（会复活 rewind 轮次且无界），改用
/// 基于有界 `state.history` 的行级展示映射；仅压缩（`replace_gen > 0`）保留事件时间线以维持
/// 压缩前前文，并剔除 `TurnRewound` 轮次 + 截断展示上限。
pub(crate) fn apply_rebuilt_history_and_timeline(
    state: &mut pony_protocol::session_types::SessionState,
    history: Vec<TurnHistoryMessage>,
    timeline: Vec<TurnHistoryMessage>,
    replace_gen: u64,
    display_texts: &HashMap<String, String>,
) {
    if state.history.is_empty() {
        state.history = history;
    }
    state.replace_generation = state.replace_generation.max(replace_gen);
    let candidate = if replace_gen > 0 {
        trim_rebuilt_timeline_for_rewinds(&state.history_nodes, timeline)
    } else {
        bounded_display_history_from_history(&state.history, display_texts)
    };
    let overrides = replace_gen > 0 || candidate.iter().any(|message| message.role == "system");
    let existing_has_legacy_placeholder =
        display_history_has_legacy_settlement_placeholder(&state.display_history);
    // R13：占位→真实摘要（即便长度变化）不得被 no-shorten 守卫拦截；仅当现有展示面更长
    // 且不含旧日志占位通告（真实 UI 时间线）时保守保留。
    let keeps_existing_timeline = !state.display_history.is_empty()
        && candidate.len() < state.display_history.len()
        && !existing_has_legacy_placeholder;
    if overrides && !keeps_existing_timeline {
        state.display_history = candidate;
    }
}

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
        let system_display = ui_system_display_for_event(event);
        HistoryProjectionState::apply(&mut state.shadow, seq, event);
        let after = state.shadow.messages_with_seq();

        if after.len() > before_len {
            for (entry_seq, message) in &after[before_len..] {
                let mut ui_entry = message.clone();
                if let Some(content) = &system_display {
                    if ui_entry.role == "user" {
                        ui_entry.role = "system".to_string();
                        ui_entry.content.clone_from(content);
                    }
                }
                state.messages.push((*entry_seq, ui_entry));
            }
        } else if let Some((last_seq, last_msg)) = after.last() {
            // 仅 assistant 行允许被非追加事件就地更新（TurnEnd 状态回填）；user 行在 UI
            // 时间线可能已收敛为 system 摘要行，不得被 shadow 的原文覆盖。
            if last_msg.role == "assistant" {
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
}

fn display_slot_priority(message: &TurnHistoryMessage) -> u8 {
    if message.role != "system" {
        return 0;
    }
    if message.content == LEGACY_SETTLEMENT_NOTICE_TEXT {
        1
    } else {
        2
    }
}

/// R15②：事件派生 UI 时间线的同轮 user 槽去重（1:1 不变），摘要口径与 R8 写路径 /
/// [`display_texts_by_turn_from_events`] 的「最后一条非空 `display_text` 胜出」对齐：
/// - 同一 `turn_id` 的 user/system 槽只保留一条（首槽位序不变，与模型面 `history` 对齐）；
/// - 真实 summary system 行 > 旧日志占位 system 行 > 普通 user 行；同优先级后者胜出；
/// - 模型面 `history` 由 `dedupe_user_messages_by_turn` 同样 last-wins 去重（首槽位序）；
///   本函数额外对 UI 展示 system 槽加权，避免缺摘要的重复事件抹掉已有真实摘要。
fn dedupe_display_slots_by_turn(messages: Vec<TurnHistoryMessage>) -> Vec<TurnHistoryMessage> {
    let mut slot_index_by_turn: HashMap<String, usize> = HashMap::new();
    let mut kept: Vec<TurnHistoryMessage> = Vec::with_capacity(messages.len());
    for message in messages {
        let is_slot = message.role == "user" || message.role == "system";
        if is_slot {
            if let Some(turn_id) = message.turn_id.as_deref() {
                if let Some(&idx) = slot_index_by_turn.get(turn_id) {
                    if display_slot_priority(&message) >= display_slot_priority(&kept[idx]) {
                        kept[idx] = message;
                    }
                    continue;
                }
                slot_index_by_turn.insert(turn_id.to_string(), kept.len());
            }
        }
        kept.push(message);
    }
    kept
}

/// 从单分支事件流重建 UI 时间线与替换代数（R15②：同轮展示槽按 last-wins 摘要去重）。
pub fn display_history_from_turn_events(
    events: &[(u64, TurnEvent)],
) -> (Vec<TurnHistoryMessage>, u64) {
    let state = fold_all::<_, UiTimelineProjectionState>(events);
    (
        dedupe_display_slots_by_turn(state.messages()),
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
        dedupe_display_slots_by_turn(state.messages()),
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
        dedupe_display_slots_by_turn(state.messages()),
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

    #[test]
    fn r9_settlement_signature_requires_header_line_and_body_signature() {
        let header_only = format!("{SUBAGENT_SETTLEMENT_HEADER}\n普通用户正文");
        assert!(!is_settlement_notification_text(&header_only));
        assert!(ui_system_display_for_user_row(&header_only, None).is_none());
        let detail = format!(
            "{SUBAGENT_SETTLEMENT_HEADER}\n以下后台子智能体已结束，请根据结果继续处理或汇总：\n- x"
        );
        assert!(is_settlement_notification_text(&detail));
    }

    #[test]
    fn r7_bounded_display_mapping_is_one_to_one_and_rewind_trimmed() {
        let detail = format!(
            "{SUBAGENT_SETTLEMENT_HEADER}\n以下后台子智能体已结束，请根据结果继续处理或汇总：\n- x"
        );
        let history = vec![
            TurnHistoryMessage {
                role: "user".to_string(),
                content: detail,
                turn_id: Some("t1".to_string()),
                ..Default::default()
            },
            TurnHistoryMessage {
                role: "assistant".to_string(),
                content: "done".to_string(),
                turn_id: Some("t1".to_string()),
                ..Default::default()
            },
        ];
        let mut texts = HashMap::new();
        texts.insert("t1".to_string(), "摘要".to_string());
        let mapped = bounded_display_history_from_history(&history, &texts);
        assert_eq!(mapped.len(), 2);
        assert_eq!(mapped[0].role, "system");
        assert_eq!(mapped[0].content, "摘要");
        assert_eq!(mapped[1].role, "assistant");

        let big = vec![
            TurnHistoryMessage {
                role: "user".to_string(),
                content: "hi".to_string(),
                ..Default::default()
            };
            DISPLAY_HISTORY_EMERGENCY_LIMIT + 10
        ];
        assert_eq!(
            bounded_display_history_from_history(&big, &HashMap::new()).len(),
            DISPLAY_HISTORY_EMERGENCY_LIMIT
        );

        let rewound = HistoryNode {
            kind: crate::session::HistoryNodeKind::TurnRewound,
            turn_id: Some("t0".to_string()),
            ..Default::default()
        };
        let timeline = vec![
            TurnHistoryMessage {
                role: "user".to_string(),
                content: "old".to_string(),
                turn_id: Some("t0".to_string()),
                ..Default::default()
            },
            TurnHistoryMessage {
                role: "user".to_string(),
                content: "live".to_string(),
                turn_id: Some("t1".to_string()),
                ..Default::default()
            },
        ];
        let trimmed = trim_rebuilt_timeline_for_rewinds(&[rewound], timeline);
        assert_eq!(trimmed.len(), 1);
        assert_eq!(trimmed[0].turn_id.as_deref(), Some("t1"));
    }
}
