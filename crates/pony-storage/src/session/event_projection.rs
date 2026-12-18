//! Phase 2：统一事件投影引擎（`NativeTranscriptProjectionState` + `derive_session_projections`）。
//!
//! 职责：从单一 append-only `TurnEvent` 事件流无损派生：
//! - `history`: 面向 UI / 上下文兜底的 `Vec<TurnHistoryMessage>`（复用 `HistoryProjectionState`）
//! - `provider_native_transcript`: 面向多跳工具续跑的 `Vec<Value>`（优先使用 `protocol_replay_state`）
//! - `hook_trace_records`: Hook 执行轨迹
//!
//! 对未闭合轮次（崩溃残留），在内存中自动调用 `repair::with_virtual_closures`，
//! 保证只读观察与写打开/续跑看到完全一致的闭合视图。
//!
//! 元组约定：传入的 `events: &[(u64, String, TurnEvent)]` 中 `.1` 为 `branch_id`（与 SQLite 读取端一致），
//! 所有 `turn_id` 判定一律通过 `event.turn_id()` 获取，严禁混淆 `.1` 与 `turn_id`。

use std::collections::HashSet;

use pony_protocol::hooks::HookTraceRecord;
use pony_protocol::session_types::{
    HistoryNodeKind, SessionState, TurnHistoryMessage, DISPLAY_HISTORY_EMERGENCY_LIMIT,
    HISTORY_EMERGENCY_LIMIT,
};
use pony_protocol::turn_event::{ToolRecoveryCode, TurnEvent};
use serde_json::{json, Value};

use crate::projection::{HistoryProjectionState, Projection};
use crate::session::repair::{open_turn_ids_with_seqs, with_virtual_closures};

/// 从事件流派生出的完整会话投影集合。
#[derive(Debug, Default)]
pub struct DerivedSessionProjections {
    pub history: Vec<TurnHistoryMessage>,
    pub provider_native_transcript: Vec<Value>,
    pub hook_trace_records: Vec<HookTraceRecord>,
    /// 内存虚拟闭合后补齐的闭合事件条数（>0 表示原事件流存在崩溃未闭合轮次）。
    pub synthesized_closer_count: usize,
}

/// 将 `TurnEvent` 流投影为 Provider 原生 transcript 消息列表（保留每条消息的 `seq` 以正确处理 `HistorySquash`）。
#[derive(Debug, Default)]
pub struct NativeTranscriptProjectionState {
    /// `(seq, is_runtime_reminder, message)`：用于 `HistorySquash` 丢弃失去对应 `UserMessage` 的孤儿提醒。
    messages: Vec<(u64, bool, Value)>,
}

impl NativeTranscriptProjectionState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn apply(&mut self, seq: u64, event: &TurnEvent) {
        match event {
            TurnEvent::HistorySquash {
                base_seq,
                summary_message,
            } => {
                // 只丢弃 `<= base_seq` 的旧消息，保留压缩边界之后的最近窗口。
                self.messages.retain(|(msg_seq, _, _)| *msg_seq > *base_seq);
                // 若被压掉的末轮没有 assistant 回复，`base_seq` 可能落在 UserMessage 上而留下
                // 紧随其后的孤儿 RuntimeReminder；在插入摘要前清除前导孤儿提醒。
                while self.messages.first().is_some_and(|(_, is_reminder, _)| *is_reminder) {
                    self.messages.remove(0);
                }
                if !summary_message.trim().is_empty() {
                    // 与 `compact_native_transcript_with_summary` 和 `HistoryProjectionState` 同口径：
                    // 摘要以 `role: "user"` 插入首位（避免 Anthropic/Gemini 拒绝 messages[] 中的 system）。
                    self.messages.insert(
                        0,
                        (
                            seq,
                            false,
                            json!({
                                "role": "user",
                                "content": summary_message,
                            }),
                        ),
                    );
                }
            }
            TurnEvent::UserMessage { text, role, .. } => {
                if text.trim().is_empty() {
                    return;
                }
                self.messages.push((
                    seq,
                    false,
                    json!({
                        "role": role.as_deref().unwrap_or("user"),
                        "content": text,
                    }),
                ));
            }
            TurnEvent::RuntimeReminder { text, .. } => {
                if text.trim().is_empty() {
                    return;
                }
                self.messages.push((
                    seq,
                    true,
                    json!({
                        "role": "user",
                        "content": text,
                    }),
                ));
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
                    self.messages.push((seq, false, native.clone()));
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
                self.messages.push((seq, false, Value::Object(msg)));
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
                // 优先输出结构化恢复码前缀，其次非空 result，再次 error。
                let content = if let Some(code) = recovery_code {
                    let prefix = match code {
                        ToolRecoveryCode::ToolOutcomeUnknown => "TOOL_OUTCOME_UNKNOWN",
                        ToolRecoveryCode::ToolNotStarted => "TOOL_NOT_STARTED",
                    };
                    match error.as_deref().filter(|s| !s.is_empty()) {
                        Some(detail) => format!("{prefix}: {detail}"),
                        None => prefix.to_string(),
                    }
                } else if let Some(out) = result.as_deref().filter(|s| !s.is_empty()) {
                    out.to_string()
                } else if let Some(err) = error.as_deref().filter(|s| !s.is_empty()) {
                    err.to_string()
                } else {
                    result.as_deref().unwrap_or_default().to_owned()
                };
                self.messages.push((
                    seq,
                    false,
                    json!({
                        "role": "tool",
                        "tool_call_id": call_id,
                        "content": content,
                    }),
                ));
            }
            _ => {}
        }
    }

    pub fn into_messages(self) -> Vec<Value> {
        self.messages.into_iter().map(|(_, _, value)| value).collect()
    }
}

/// 判定会话是否被显式撤回至空根节点（禁止事件投影把已撤回的历史复活）。
pub fn is_rewound_to_empty_root(state: &SessionState) -> bool {
    state
        .history_cursor
        .visible_node_id
        .as_deref()
        .and_then(|vid| state.history_nodes.iter().find(|n| n.node_id == vid))
        .is_some_and(|node| {
            matches!(node.kind, HistoryNodeKind::Checkpoint)
                && node.turn_count == 0
                && node.event_seq_range.is_none()
        })
        && state.history_nodes.iter().any(|node| {
            matches!(node.kind, HistoryNodeKind::TurnRewound) || node.turn_count > 0
        })
}

/// 统一投影入口：先对事件流执行内存虚拟闭合，再一次派生 `history` /
/// `provider_native_transcript` / `hook_trace_records`。
pub fn derive_session_projections(
    events: &[(u64, String, TurnEvent)],
) -> DerivedSessionProjections {
    let closed = with_virtual_closures(events);
    let synthesized_closer_count = closed.len().saturating_sub(events.len());

    let mut history_state = HistoryProjectionState::with_limit(HISTORY_EMERGENCY_LIMIT);
    let mut native_state = NativeTranscriptProjectionState::new();
    let mut hook_trace_records = Vec::new();

    for (seq, _branch_id, event) in &closed {
        HistoryProjectionState::apply(&mut history_state, *seq, event);
        native_state.apply(*seq, event);
        if let TurnEvent::HookRecorded { records, .. } = event {
            hook_trace_records.extend(records.iter().cloned());
        }
    }

    DerivedSessionProjections {
        history: history_state.messages(),
        provider_native_transcript: native_state.into_messages(),
        hook_trace_records,
        synthesized_closer_count,
    }
}

/// 计算活动分支及其祖先分支集合；若无活动分支元数据则返回 `None`（不做过滤）。
fn active_branch_lineage<'a>(state: &'a SessionState) -> Option<HashSet<&'a str>> {
    let active = state.history_cursor.active_branch_id.as_deref()?;
    let mut allowed: HashSet<&'a str> = HashSet::new();
    let mut current = Some(active);
    let mut guard = 0usize;
    while let Some(bid) = current {
        if guard > state.history_branches.len().saturating_add(1) || !allowed.insert(bid) {
            break;
        }
        guard += 1;
        current = state
            .history_branches
            .iter()
            .find(|b| b.branch_id == bid)
            .and_then(|b| b.forked_from_branch_id.as_deref());
    }
    Some(allowed)
}

fn assistant_tool_call_ids(msg: &Value) -> Vec<&str> {
    if msg.get("role").and_then(|v| v.as_str()) != Some("assistant") {
        return Vec::new();
    }
    msg.get("tool_calls")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|tc| tc.get("id").and_then(|v| v.as_str()))
                .collect()
        })
        .unwrap_or_default()
}

/// R6：open-turn 合并只写 `history` 会让活跃 `display_history` 会话看不到新合并轮次。
/// `display_history` 非空时按同一展示覆盖口径（`UiTimelineProjectionState`）派生这些
/// 事件的 UI 行并补齐（按 `turn_id` 幂等，不重复追加已在展示面的轮次）。
fn sync_display_history_with_open_turns(
    display_history: &mut Vec<TurnHistoryMessage>,
    events: &[(u64, String, TurnEvent)],
) {
    if display_history.is_empty() || events.is_empty() {
        return;
    }
    let existing_turns: HashSet<String> = display_history
        .iter()
        .filter_map(|message| message.turn_id.clone())
        .collect();
    // R15①：与 `derive_session_projections` 同输入——先补虚拟闭合，崩溃残留轮次的
    // 合成 assistant 终态检查点才会与 history 侧 1:1 出现在展示面。
    let virtualized = crate::session::repair::with_virtual_closures(events);
    let seq_events: Vec<(u64, TurnEvent)> = virtualized
        .iter()
        .map(|(seq, _branch_id, event)| (*seq, event.clone()))
        .collect();
    let (ui_rows, _replace_gen) =
        crate::projection_timeline::display_history_from_turn_events(&seq_events);
    if ui_rows.is_empty() {
        return;
    }
    for row in ui_rows {
        let already_shown = row
            .turn_id
            .as_ref()
            .is_some_and(|turn_id| existing_turns.contains(turn_id));
        if !already_shown {
            display_history.push(row);
        }
    }
    if display_history.len() > DISPLAY_HISTORY_EMERGENCY_LIMIT {
        let drop_n = display_history.len() - DISPLAY_HISTORY_EMERGENCY_LIMIT;
        display_history.drain(..drop_n);
    }
}

/// 将事件流中**尚未落入快照、未被撤回、位于活动分支血缘且未闭合**的轮次（崩溃残留）虚拟闭合后合并进 `SessionState`。
///
/// 返回补齐的闭合事件数（`0` 表示无未闭合轮次需要恢复）。
pub fn merge_open_turn_projections_from_events(
    state: &mut SessionState,
    events: &[(u64, String, TurnEvent)],
) -> usize {
    if events.is_empty() || is_rewound_to_empty_root(state) {
        return 0;
    }
    // 与 rebuild_history_from_turn_events_when_projection_empty 对齐（PA-174 B1）：
    // 有分支元数据但 active_branch 不在分支表内 ⇒ 血缘不可判定，宁可不合并。
    if let Some(active) = state.history_cursor.active_branch_id.as_deref() {
        if !state.history_branches.is_empty()
            && !state.history_branches.iter().any(|b| b.branch_id == active)
        {
            return 0;
        }
    }
    let allowed_branches = active_branch_lineage(state);
    // 无血缘元数据且事件流存在多个非空 branch_id ⇒ 无法判定活动分支，绝不合并全分支。
    if allowed_branches.is_none() {
        let distinct: HashSet<&str> = events
            .iter()
            .map(|(_, branch_id, _)| branch_id.as_str())
            .filter(|branch_id| !branch_id.is_empty())
            .collect();
        if distinct.len() > 1 {
            return 0;
        }
    }
    let lineage_events: Vec<(u64, String, TurnEvent)> = events
        .iter()
        .filter(|(_, branch_id, _)| {
            if branch_id.is_empty() {
                return true;
            }
            match &allowed_branches {
                Some(allowed) => allowed.contains(branch_id.as_str()),
                None => true,
            }
        })
        .cloned()
        .collect();
    if lineage_events.is_empty() {
        return 0;
    }

    let open_ids: HashSet<String> = open_turn_ids_with_seqs(&lineage_events).into_iter().collect();
    if open_ids.is_empty() {
        return 0;
    }
    // 排除已落入 history 的轮次与已被标记为 TurnRewound 的撤回轮次。
    let existing_turns: HashSet<&str> = state
        .history
        .iter()
        .filter_map(|msg| msg.turn_id.as_deref())
        .collect();
    let rewound_turns: HashSet<&str> = state
        .history_nodes
        .iter()
        .filter(|node| matches!(node.kind, HistoryNodeKind::TurnRewound))
        .filter_map(|node| node.turn_id.as_deref())
        .collect();

    let missing_open: Vec<(u64, String, TurnEvent)> = lineage_events
        .iter()
        .filter(|(_, _, event)| {
            let Some(tid) = event.turn_id() else {
                return false;
            };
            open_ids.contains(tid)
                && !existing_turns.contains(tid)
                && !rewound_turns.contains(tid)
        })
        .cloned()
        .collect();
    if missing_open.is_empty() {
        return 0;
    }

    let derived = derive_session_projections(&missing_open);
    if derived.history.is_empty() && derived.provider_native_transcript.is_empty() {
        return 0;
    }

    // 存量/压缩快照的保留窗口可能缺省 turn_id；仅当 state.history 尾部存在与 derived.history
    // 顺序、长度、role、content 完全一致且 turn_id 均为空的连续后缀时，跳过重复追加 history
    //（避免误伤重复短消息，且仍继续执行下方 provider_native_transcript 的幂等合并）。
    let suffix_already_present = !derived.history.is_empty()
        && state.history.len() >= derived.history.len()
        && state.history[state.history.len() - derived.history.len()..]
            .iter()
            .zip(derived.history.iter())
            .all(|(em, dm)| em.turn_id.is_none() && em.role == dm.role && em.content == dm.content);
    if !suffix_already_present {
        state.history.extend(derived.history);
        if state.history.len() > HISTORY_EMERGENCY_LIMIT {
            let drop_n = state.history.len() - HISTORY_EMERGENCY_LIMIT;
            state.history.drain(..drop_n);
        }
    }
    // R6：display_history 非空（活跃 UI 时间线）时同步补齐本轮 open-turn 的展示行。
    if !state.display_history.is_empty() {
        sync_display_history_with_open_turns(&mut state.display_history, &missing_open);
    }

    // 成组幂等去重：防止无 UserMessage 的打开轮次在多阶段装载时重复追加 assistant(tool_calls) 或制造悬空调用。
    let pre_existing_tool_call_ids: HashSet<String> = state
        .provider_native_transcript
        .iter()
        .filter_map(|msg| {
            msg.get("tool_call_id")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        })
        .collect();
    let pre_existing_assistant_call_ids: HashSet<String> = state
        .provider_native_transcript
        .iter()
        .flat_map(|msg| assistant_tool_call_ids(msg))
        .map(str::to_string)
        .collect();
    let mut kept_assistant_call_ids: HashSet<String> = HashSet::new();
    for msg in derived.provider_native_transcript {
        let call_ids = assistant_tool_call_ids(&msg);
        if !call_ids.is_empty() {
            if call_ids
                .iter()
                .all(|id| pre_existing_assistant_call_ids.contains(*id) || pre_existing_tool_call_ids.contains(*id))
            {
                continue;
            }
            for id in call_ids {
                kept_assistant_call_ids.insert(id.to_string());
            }
            state.provider_native_transcript.push(msg);
            continue;
        }
        if let Some(id) = msg.get("tool_call_id").and_then(|v| v.as_str()) {
            if pre_existing_tool_call_ids.contains(id) && !kept_assistant_call_ids.contains(id) {
                continue;
            }
        }
        state.provider_native_transcript.push(msg);
    }
    derived.synthesized_closer_count
}

/// `fold.rs` `Folder::finish` / `fold_targeted.rs` 专用入口：
/// - 若 `event_records` 含 `HistorySquash`，跳过合成序号比较（避免 `idx` 与真实 SQLite `base_seq` 坐标系错位），交由 SQLite 真实 `seq` 装载路径处理；
/// - 若 `state.history` 为空且非撤回至空根节点，从 `event_records` 完整派生；
/// - 若 `state.history` 非空，仅补齐事件流中尚未落快照、未撤回、位于活动分支血缘且未闭合的崩溃轮次。
pub fn apply_folded_event_projections(
    state: &mut SessionState,
    event_records: &[crate::session::fold::FoldedTurnEvent],
) {
    if event_records.is_empty() || is_rewound_to_empty_root(state) {
        return;
    }
    if event_records
        .iter()
        .any(|rec| matches!(rec.event, TurnEvent::HistorySquash { .. }))
    {
        return;
    }
    let allowed_branches = active_branch_lineage(state);
    let indexed: Vec<(u64, String, TurnEvent)> = event_records
        .iter()
        .enumerate()
        .filter(|(_, rec)| {
            if rec.branch_id.is_empty() {
                return true;
            }
            match &allowed_branches {
                Some(allowed) => allowed.contains(rec.branch_id.as_str()),
                None => true,
            }
        })
        .map(|(idx, rec)| (u64::try_from(idx).unwrap_or(u64::MAX), rec.branch_id.clone(), rec.event.clone()))
        .collect();
    if indexed.is_empty() {
        return;
    }
    if state.history.is_empty() {
        let derived = derive_session_projections(&indexed);
        if !derived.history.is_empty() {
            state.history = derived.history;
        }
        if !state.display_history.is_empty() {
            sync_display_history_with_open_turns(&mut state.display_history, &indexed);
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


/// 在 SQLite 连接中找出至少含一条未闭合轮次（缺 `turn/end`）的 `session_id` 列表。
pub fn open_turn_session_ids_sql(conn: &rusqlite::Connection) -> Vec<String> {
    let Ok(mut stmt) = conn.prepare(
        "SELECT DISTINCT s.session_id FROM turn_events s \
         WHERE s.turn_id != '' \
           AND NOT EXISTS ( \
             SELECT 1 FROM turn_events e \
             WHERE e.session_id = s.session_id \
               AND e.turn_id = s.turn_id \
               AND e.event_type = 'turn/end' \
           )",
    ) else {
        return Vec::new();
    };
    stmt.query_map([], |row| row.get::<_, String>(0))
        .map(|rows| rows.filter_map(Result::ok).collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use pony_protocol::turn_event::{SerializedToolCall, TurnEndReason};

    fn empty_state() -> SessionState {
        SessionState {
            conversation_id: "s1".into(),
            title: "t".into(),
            summary: String::new(),
            history: Vec::new(),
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
            history_cursor: Default::default(),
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
    fn derives_history_and_native_transcript_with_virtual_closure_and_recovery_prefix() {
        let events = vec![
            (
                0,
                "branch-main".to_string(),
                TurnEvent::UserMessage {
                    turn_id: "t1".into(),
                    text: "check repo".into(),
                    attachments: Vec::new(),
                    role: None,
                    display_text: None,
                },
            ),
            (
                1,
                "branch-main".to_string(),
                TurnEvent::StepStart {
                    turn_id: "t1".into(),
                    step: 0,
                    first_token_latency_ms: None,
                },
            ),
            (
                2,
                "branch-main".to_string(),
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
                "branch-main".to_string(),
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
        assert_eq!(derived.history.len(), 2);
        assert_eq!(derived.provider_native_transcript.len(), 3);
        let content = derived.provider_native_transcript[2]["content"]
            .as_str()
            .unwrap();
        assert!(
            content.starts_with("TOOL_OUTCOME_UNKNOWN:"),
            "expected structured prefix, got: {content}"
        );
    }

    #[test]
    fn native_transcript_squash_keeps_post_base_seq_messages_and_uses_user_role() {
        let mut native = NativeTranscriptProjectionState::new();
        native.apply(
            1,
            &TurnEvent::UserMessage {
                turn_id: "t1".into(),
                text: "old".into(),
                attachments: Vec::new(),
                role: None,
                display_text: None,
            },
        );
        native.apply(
            10,
            &TurnEvent::UserMessage {
                turn_id: "t2".into(),
                text: "kept".into(),
                attachments: Vec::new(),
                role: None,
                display_text: None,
            },
        );
        native.apply(
            12,
            &TurnEvent::HistorySquash {
                base_seq: 5,
                summary_message: "compacted summary".into(),
            },
        );
        let msgs = native.into_messages();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0]["role"], "user");
        assert_eq!(msgs[0]["content"], "compacted summary");
        assert_eq!(msgs[1]["content"], "kept");
    }

    #[test]
    fn recovers_crashed_turn_using_event_turn_id_even_when_tuple_tag_is_branch_id() {
        let mut state = empty_state();
        state.history.push(TurnHistoryMessage {
            role: "user".into(),
            content: "turn 1".into(),
            attachments: Vec::new(),
            turn_id: Some("t1".into()),
            status: None,
            model_name: None,
            token_count: None,
            reasoning_content: None,
            kind: None,
        });
        let events = vec![
            (
                0,
                "branch-main".to_string(),
                TurnEvent::UserMessage {
                    turn_id: "t1".into(),
                    text: "turn 1".into(),
                    attachments: Vec::new(),
                    role: None,
                    display_text: None,
                },
            ),
            (
                1,
                "branch-main".to_string(),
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
                "branch-main".to_string(),
                TurnEvent::UserMessage {
                    turn_id: "t2".into(),
                    text: "turn 2 crashed".into(),
                    attachments: Vec::new(),
                    role: None,
                    display_text: None,
                },
            ),
            (
                3,
                "branch-main".to_string(),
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
        assert_eq!(closed_count, 2);
        assert_eq!(state.history.len(), 3);
        assert_eq!(state.provider_native_transcript.len(), 3);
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
                "branch-main".to_string(),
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
                "branch-main".to_string(),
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
    fn merge_open_turn_filters_out_non_active_fork_branch() {
        let mut state = empty_state();
        state.history_cursor.active_branch_id = Some("main".into());
        state.history_branches.push(pony_protocol::session_types::HistoryBranch {
            branch_id: "main".into(),
            session_id: "s1".into(),
            base_node_id: None,
            head_node_id: None,
            forked_from_branch_id: None,
            forked_from_node_id: None,
            label: "main".into(),
            created_at_ms: 0,
            updated_at_ms: 0,
        });
        state.history_branches.push(pony_protocol::session_types::HistoryBranch {
            branch_id: "fork-a".into(),
            session_id: "s1".into(),
            base_node_id: None,
            head_node_id: None,
            forked_from_branch_id: Some("main".into()),
            forked_from_node_id: None,
            label: "fork-a".into(),
            created_at_ms: 0,
            updated_at_ms: 0,
        });
        let events = vec![(
            1,
            "fork-a".to_string(),
            TurnEvent::UserMessage {
                turn_id: "t-fork".into(),
                text: "abandoned fork prompt".into(),
                role: Some("user".into()),
                attachments: Vec::new(),
                display_text: None,
            },
        )];
        let added = merge_open_turn_projections_from_events(&mut state, &events);
        assert_eq!(added, 0);
        assert!(state.history.is_empty());
        assert!(state.provider_native_transcript.is_empty());
    }

    #[test]
    fn merge_open_turn_without_user_message_is_idempotent_with_no_dangling_tool_calls() {
        let mut state = empty_state();
        let events = vec![
            (
                1,
                "main".to_string(),
                TurnEvent::AssistantMessage {
                    turn_id: "t-orphan".into(),
                    step: 0,
                    text: "".into(),
                    reasoning_content: None,
                    usage: None,
                    chunk_missing: None,
                    tool_calls: vec![pony_protocol::turn_event::SerializedToolCall {
                        call_id: "call_1".into(),
                        name: "shell".into(),
                        arguments: r#"{"cmd":"ls"}"#.into(),
                    }],
                    interrupted: None,
                    protocol_replay_state: None,
                },
            ),
            (
                2,
                "main".to_string(),
                TurnEvent::ToolCall {
                    turn_id: "t-orphan".into(),
                    step: 0,
                    call_id: "call_1".into(),
                    name: "shell".into(),
                    arguments: r#"{"cmd":"ls"}"#.into(),
                    started_at_ms: Some(0),
                    description: None,
                    parent_activity_id: None,
                },
            ),
        ];
        let _ = merge_open_turn_projections_from_events(&mut state, &events);
        let first_len = state.provider_native_transcript.len();
        assert_eq!(first_len, 2);
        let _ = merge_open_turn_projections_from_events(&mut state, &events);
        assert_eq!(state.provider_native_transcript.len(), first_len);
        let assistant_count = state
            .provider_native_transcript
            .iter()
            .filter(|m| m.get("role").and_then(|v| v.as_str()) == Some("assistant"))
            .count();
        assert_eq!(assistant_count, 1);
    }

    #[test]
    fn apply_folded_event_projections_skips_history_squash_synthetic_seqs() {
        let mut state = empty_state();
        let records = vec![
            crate::session::fold::FoldedTurnEvent {
                turn_id: "t1".into(),
                branch_id: "main".into(),
                event: TurnEvent::UserMessage {
                    turn_id: "t1".into(),
                    text: "hello".into(),
                    role: Some("user".into()),
                    attachments: Vec::new(),
                    display_text: None,
                },
                created_at_ms: 1,
            },
            crate::session::fold::FoldedTurnEvent {
                turn_id: "".into(),
                branch_id: "main".into(),
                event: TurnEvent::HistorySquash {
                    base_seq: 500,
                    summary_message: "summary".into(),
                },
                created_at_ms: 2,
            },
        ];
        apply_folded_event_projections(&mut state, &records);
        assert!(state.history.is_empty());
        assert!(state.provider_native_transcript.is_empty());
    }

    #[test]
    fn history_squash_coexists_with_later_crashed_open_turn_without_resurrecting_old_open_turn() {
        let mut state = empty_state();
        let events = vec![
            (
                1,
                "main".to_string(),
                TurnEvent::UserMessage {
                    turn_id: "t-old-open".into(),
                    text: "old crashed".into(),
                    role: Some("user".into()),
                    attachments: Vec::new(),
                    display_text: None,
                },
            ),
            (
                2,
                "main".to_string(),
                TurnEvent::HistorySquash {
                    base_seq: 1,
                    summary_message: "compacted summary".into(),
                },
            ),
            (
                3,
                "main".to_string(),
                TurnEvent::UserMessage {
                    turn_id: "t-new-open".into(),
                    text: "new crashed".into(),
                    role: Some("user".into()),
                    attachments: Vec::new(),
                    display_text: None,
                },
            ),
            (
                4,
                "main".to_string(),
                TurnEvent::ToolCall {
                    turn_id: "t-new-open".into(),
                    step: 0,
                    call_id: "tool-shell".into(),
                    name: "shell".into(),
                    arguments: "{}".into(),
                    started_at_ms: Some(0),
                    description: None,
                    parent_activity_id: None,
                },
            ),
        ];
        let closers = merge_open_turn_projections_from_events(&mut state, &events);
        assert!(closers > 0);
        assert!(state
            .history
            .iter()
            .all(|m| m.turn_id.as_deref() != Some("t-old-open")));
        assert!(state
            .history
            .iter()
            .any(|m| m.turn_id.as_deref() == Some("t-new-open")));
        assert!(state.provider_native_transcript.iter().any(|m| {
            m.get("tool_call_id").and_then(|v| v.as_str()) == Some("tool-shell")
                && m.get("content")
                    .and_then(|v| v.as_str())
                    .is_some_and(|c| c.contains("TOOL_OUTCOME_UNKNOWN"))
        }));
    }

    #[test]
    fn merge_open_turn_without_lineage_does_not_merge_multi_branch_events() {
        let mut state = empty_state();
        let events = vec![
            (
                1,
                "main".to_string(),
                TurnEvent::UserMessage {
                    turn_id: "turn-m1".into(),
                    text: "Q1".into(),
                    attachments: Vec::new(),
                    role: None,
                    display_text: None,
                },
            ),
            (
                2,
                "fork-2".to_string(),
                TurnEvent::UserMessage {
                    turn_id: "turn-f2".into(),
                    text: "Q2".into(),
                    attachments: Vec::new(),
                    role: None,
                    display_text: None,
                },
            ),
        ];
        let closed = merge_open_turn_projections_from_events(&mut state, &events);
        assert_eq!(closed, 0);
        assert!(state.history.is_empty());
    }
    #[test]
    fn history_squash_drops_orphaned_runtime_reminder_after_base_seq() {
        let events = vec![
            (1, "main".to_string(), TurnEvent::UserMessage {
                turn_id: "t1".to_string(),
                text: "失败轮提问".to_string(),
                attachments: vec![],
                role: None,
                display_text: None,
            }),
            (2, "main".to_string(), TurnEvent::RuntimeReminder {
                turn_id: "t1".to_string(),
                text: "<system-reminder>\nenv\n</system-reminder>".to_string(),
            }),
            (3, "main".to_string(), TurnEvent::HistorySquash {
                base_seq: 1,
                summary_message: "<session_summary>old</session_summary>".to_string(),
            }),
            (4, "main".to_string(), TurnEvent::UserMessage {
                turn_id: "t2".to_string(),
                text: "新轮提问".to_string(),
                attachments: vec![],
                role: None,
                display_text: None,
            }),
        ];
        let derived = derive_session_projections(&events);
        assert_eq!(derived.provider_native_transcript.len(), 2);
        assert_eq!(
            derived.provider_native_transcript[0]["content"],
            "<session_summary>old</session_summary>"
        );
        assert_eq!(derived.provider_native_transcript[1]["content"], "新轮提问");
    }

}
