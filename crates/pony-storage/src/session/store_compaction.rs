// store_compaction: 上下文压缩的**唯一写入口**（`SessionStore::commit_compaction`）。
//
// 单独成文件的两个理由：
// 1. `store.rs` 有 file-size 基线（净值不得增长），压缩提交是一段成规模的新逻辑；
// 2. 语义内聚：一次压缩 = 一条 append-only 日志命令（`CompactHistory`）+ 一次 blob 落盘，
//    与「每轮追加」的 `append_turn` 是两条**不同写语义**，混在一个巨文件里更容易走偏。

use super::super::backend::{PersistCommand, PersistCommandOutcome};
use super::super::types::{
    HistoryMessageKind, HistoryNodeKind, SessionState, TurnHistoryMessage,
    DEFAULT_HISTORY_BRANCH_ID, DEFAULT_SESSION_ID, DISPLAY_HISTORY_EMERGENCY_LIMIT,
};
use super::super::SessionStore;
use super::{commit_history_node_from_live_state, refresh_session_metadata};
use pony_protocol::estimate::derive_squash_base_seq;
use crate::projection::{fold_all_with_branches, HistoryProjectionState};
use pony_protocol::turn_event::TurnEvent;
use serde_json::Value;
use std::collections::HashMap;

impl SessionStore {
    /// 上下文压缩提交（**唯一写入口**：自动压缩与 `/compact` 都走这里）。
    ///
    /// 一次压缩 = 一条 append-only 日志命令（`CompactHistory`）+ 一次 blob 落盘：
    /// - 命令携带**压缩后的可见节点快照**（会话历史的可见视图由它派生）与**整份替换的
    ///   原生 transcript**；装载以日志为真源，不落这条命令 ⇒ 重启后压缩结果被日志里的
    ///   旧历史覆盖（「压缩了，但重启就回到未压缩」）；
    /// - 内存与 blob 同步改写，保证进程内视图与重启后视图一致。
    ///
    /// 落盘失败只降级告警（与其它热路径写盘一致）：压缩不是回合正确性的前置条件。
    pub fn commit_compaction(
        &mut self,
        session_id: Option<&str>,
        compacted_history: Vec<TurnHistoryMessage>,
        compacted_transcript: Vec<Value>,
        summary_message: String,
    ) {
        let session_key = session_id.unwrap_or(DEFAULT_SESSION_ID).to_string();
        let mut staged = self.ensure_session(&session_key).clone();
        if summary_message.trim().is_empty() {
            // 遗留无摘要替换入口（replace_session_history）：不写入 HistorySquash，
            // 同步清空旧 display_history，避免 UI 时间线与替换后的 history 脱节。
            staged.display_history.clear();
        } else {
            staged.replace_generation = staged.replace_generation.saturating_add(1);
            if let Some(updated_timeline) = merge_compaction_into_display_history(
                &staged.history,
                &staged.display_history,
                &compacted_history,
                &summary_message,
            ) {
                staged.display_history = updated_timeline;
            }
        }
        staged.history = compacted_history;
        staged.provider_native_transcript = compacted_transcript.clone();
        staged.last_compacted_trace_turn_id = staged
            .turn_trace_history
            .last()
            .map(|trace| trace.turn_id.clone());
        refresh_session_metadata(&mut staged, true);
        commit_history_node_from_live_state(&mut staged, HistoryNodeKind::TurnCommitted, None);
        let summary_for_event = summary_message.clone();
        if self.backend.supports_turn_events() {
            if let Some(node) = staged.history_nodes.last().cloned() {
                let commands = vec![
                    PersistCommand::CompactHistory {
                        epoch: 1,
                        session_id: session_key.clone(),
                        node,
                        transcript: compacted_transcript,
                        summary_message,
                    },
                    PersistCommand::UpdateCursor {
                        epoch: 1,
                        session_id: session_key.clone(),
                        cursor: staged.history_cursor.clone(),
                    },
                ];
                let outcome = self.backend.persist_commands_batch(commands);
                if !matches!(
                    outcome,
                    PersistCommandOutcome::Succeeded | PersistCommandOutcome::LogPersisted
                ) {
                    eprintln!(
                        "[pony-agent][session] compaction log persist failed: {outcome:?}; \
                         falling back to blob (索引滞后将由重建补齐)"
                    );
                }
            }
            // ①压缩必须**可重放**：边界与摘要同时进事件日志（见方法文档）。
            self.append_compaction_squash_event(&session_key, &staged, &summary_for_event);
        }
        self.sessions.insert(session_key.clone(), staged);
        let persisted = self.sessions.get(&session_key).cloned();
        if let Some(persisted) = persisted {
            self.save_session_state_to_backend(&session_key, &persisted);
        }
    }

    /// 为 `fork_from` 子代理新会话预灌注来自源会话的前缀（`history` + `provider_native_transcript`）。
    /// 仅当目标会话尚无历史与原生 transcript 时生效（幂等、绝不覆盖既有会话）。
    pub fn seed_forked_session_prefix(
        &mut self,
        target_session_id: &str,
        workspace_id: Option<&str>,
        history: Vec<TurnHistoryMessage>,
        provider_native_transcript: Vec<Value>,
    ) {
        let session_key = target_session_id.trim();
        if session_key.is_empty() || (history.is_empty() && provider_native_transcript.is_empty()) {
            return;
        }
        let mut staged = self.ensure_session(session_key).clone();
        if !staged.history.is_empty() || !staged.provider_native_transcript.is_empty() {
            return;
        }
        if staged.workspace_id.is_none() {
            staged.workspace_id = workspace_id.map(str::to_string);
        }
        staged.history.clone_from(&history);
        staged.provider_native_transcript.clone_from(&provider_native_transcript);
        refresh_session_metadata(&mut staged, true);
        commit_history_node_from_live_state(&mut staged, HistoryNodeKind::TurnCommitted, None);
        if self.backend.supports_turn_events() {
            let mut commands = Vec::new();
            if !history.is_empty() {
                commands.push(PersistCommand::ReplaceHistory {
                    epoch: 1,
                    session_id: session_key.to_string(),
                    messages: history,
                });
            }
            if !provider_native_transcript.is_empty() {
                commands.push(PersistCommand::AppendProviderTranscript {
                    epoch: 1,
                    session_id: session_key.to_string(),
                    messages: provider_native_transcript,
                });
            }
            if let Some(node) = staged.history_nodes.last().cloned() {
                commands.push(PersistCommand::UpdateHistoryNode {
                    epoch: 1,
                    session_id: session_key.to_string(),
                    node,
                });
            }
            commands.push(PersistCommand::UpdateCursor {
                epoch: 1,
                session_id: session_key.to_string(),
                cursor: staged.history_cursor.clone(),
            });
            let _ = self.backend.persist_commands_batch(commands);
        }
        self.sessions.insert(session_key.to_string(), staged.clone());
        self.save_session_state_to_backend(session_key, &staged);
    }

    /// ①压缩可重放：把「压缩边界 + 摘要」落成一条 append-only 的 `history/squash` 事件。
    ///
    /// 只写 blob/索引时，「压到哪」只有派生视图知道，事件日志不知道。一旦索引投影丢失
    /// （自愈路径「投影空 → 按事件重建历史」），折叠就会把被压缩的旧轮次整段复活——压缩
    /// 等于白做，且上下文会被顶回预算上限。事件化后重放与进程内视图同口径
    /// （对齐 dsh 的 `compaction/summary` 落日志 + `surfaceOp:replace`）。
    fn append_compaction_squash_event(
        &self,
        session_key: &str,
        state: &SessionState,
        summary_message: &str,
    ) {
        if summary_message.trim().is_empty() {
            // 旧入口 `replace_session_history` 不带摘要：没有摘要就没有「压缩语义」，
            // 不写空摘要事件（空摘要注入会污染历史）。
            return;
        }
        // 入参契约：压缩后历史的第一条就是摘要本身，其余为保留窗口（与 UI 合入同源口径）。
        let retained_start = compacted_retained_start(&state.history, summary_message);
        let retained = state.history.get(retained_start..).unwrap_or(&[]);
        let folded = self.folded_history_records(session_key, state);
        let base_seq = derive_squash_base_seq(&folded, retained);
        let branch_id = state
            .history_cursor
            .active_branch_id
            .clone()
            .unwrap_or_else(|| DEFAULT_HISTORY_BRANCH_ID.to_string());
        let persisted = self.persist_events(
            session_key,
            "compaction",
            &branch_id,
            vec![TurnEvent::HistorySquash {
                base_seq,
                summary_message: summary_message.to_string(),
            }],
        );
        if !persisted {
            eprintln!(
                "[pony-agent][session] compaction squash event persist failed: \
                 session={session_key} base_seq={base_seq} —— 重启后按事件重建可能复活被压缩历史"
            );
        }
    }

    /// 折叠当前事件流并保留 seq（压缩边界推导的唯一数据源）。
    ///
    /// 复用 `fold_all_with_branches` 的血缘判据：压缩对象是**活动分支**的历史，
    /// 拿全分支事件推导边界会把被放弃 fork 的轮次算进来（边界落错位置）。
    fn folded_history_records(
        &self,
        session_key: &str,
        state: &SessionState,
    ) -> Vec<(u64, TurnHistoryMessage)> {
        let events = self.load_turn_events(session_key, None);
        if events.is_empty() {
            return Vec::new();
        }
        let initial_branch = state
            .history_cursor
            .active_branch_id
            .clone()
            .unwrap_or_else(|| DEFAULT_HISTORY_BRANCH_ID.to_string());
        let node_branch: HashMap<&str, &str> = state
            .history_nodes
            .iter()
            .map(|node| (node.node_id.as_str(), node.branch_id.as_str()))
            .collect();
        let projected = fold_all_with_branches::<HistoryProjectionState, HistoryProjectionState>(
            &events,
            &initial_branch,
            &node_branch,
            &state.history_branches,
        );
        projected.messages_with_seq().to_vec()
    }

    /// 仅替换文本历史（**历史遗留入口**；生产压缩一律走 [`Self::commit_compaction`]）。
    ///
    /// 保留它是为了让「只改历史、不动 transcript」的集成测试仍能表达原语义；实现委托到
    /// 压缩写入口，因此两者共享同一条写路径（不会出现「一个落日志、一个只写 blob」）。
    pub fn replace_session_history(
        &mut self,
        session_id: Option<&str>,
        new_history: Vec<TurnHistoryMessage>,
    ) {
        let transcript = self
            .snapshot_at_readonly(session_id, None, &[])
            .provider_native_transcript;
        self.commit_compaction(session_id, new_history, transcript, String::new());
    }
}

/// 将一次压缩合入 UI 时间线（双投影分离）：
/// - 保留压缩前的全部历史消息（不清空会话视图）；
/// - 在被压缩区间与保留窗口的边界处原位插入 `CompactionCheckpoint` 节点；
/// - 仅当 `summary_message` 非空时激活（兼容无摘要的 `replace_session_history` 测试入口）。
///
/// 统一计算压缩后 `history` 中保留窗口的起始下标（跳过首条摘要检查点）。
fn compacted_retained_start(
    compacted_history: &[TurnHistoryMessage],
    summary_message: &str,
) -> usize {
    usize::from(compacted_history.first().is_some_and(|message| {
        message.content == summary_message || message.is_compaction_checkpoint()
    }))
}

fn merge_compaction_into_display_history(
    previous_history: &[TurnHistoryMessage],
    previous_display: &[TurnHistoryMessage],
    compacted_history: &[TurnHistoryMessage],
    summary_message: &str,
) -> Option<Vec<TurnHistoryMessage>> {
    if summary_message.trim().is_empty() {
        return None;
    }
    let mut timeline = if previous_display.is_empty() {
        previous_history
            .iter()
            .map(crate::projection_timeline::ui_display_row_from_stored_history)
            .collect()
    } else {
        previous_display.to_vec()
    };
    let retained_start = compacted_retained_start(compacted_history, summary_message);
    let retained = compacted_history.get(retained_start..).unwrap_or(&[]);
    let mut checkpoint = compacted_history
        .first()
        .filter(|_| retained_start == 1)
        .cloned()
        .unwrap_or_else(|| TurnHistoryMessage {
            role: "user".to_string(),
            content: summary_message.to_string(),
            ..Default::default()
        });
    checkpoint.kind = Some(HistoryMessageKind::CompactionCheckpoint);

    if timeline.len() < retained.len() {
        let mut rebuilt = Vec::with_capacity(1 + retained.len());
        rebuilt.push(checkpoint);
        rebuilt.extend_from_slice(retained);
        return Some(rebuilt);
    }

    // 保证插入点不早于最后一个已有检查点，避免多次压缩顺序倒置。
    let min_insert = timeline
        .iter()
        .rposition(TurnHistoryMessage::is_compaction_checkpoint)
        .map_or(0, |idx| idx + 1);
    let insert_at = timeline.len().saturating_sub(retained.len()).max(min_insert);
    timeline.insert(insert_at, checkpoint);
    if timeline.len() > DISPLAY_HISTORY_EMERGENCY_LIMIT {
        let keep_from = timeline.len() - DISPLAY_HISTORY_EMERGENCY_LIMIT;
        timeline.drain(..keep_from);
    }
    Some(timeline)
}

#[cfg(test)]
mod dual_projection_tests {
    use super::*;

    fn msg(role: &str, content: &str) -> TurnHistoryMessage {
        TurnHistoryMessage {
            role: role.to_string(),
            content: content.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn merge_compaction_preserves_pre_compaction_history_and_inserts_checkpoint() {
        let prev = vec![
            msg("user", "u1"),
            msg("assistant", "a1"),
            msg("user", "u2"),
            msg("assistant", "a2"),
        ];
        let summary = "The following is a compressed summary of earlier conversation\n<session_summary>s1</session_summary>";
        let compacted = vec![
            TurnHistoryMessage {
                role: "user".to_string(),
                content: summary.to_string(),
                kind: Some(HistoryMessageKind::CompactionCheckpoint),
                ..Default::default()
            },
            msg("user", "u2"),
            msg("assistant", "a2"),
        ];

        let timeline =
            merge_compaction_into_display_history(&prev, &[], &compacted, summary).unwrap();
        let contents: Vec<&str> = timeline.iter().map(|m| m.content.as_str()).collect();
        assert_eq!(contents, vec!["u1", "a1", summary, "u2", "a2"]);
        assert_eq!(
            timeline[2].kind,
            Some(HistoryMessageKind::CompactionCheckpoint)
        );
    }

    #[test]
    fn merge_compaction_supports_chained_compactions_without_losing_earlier_turns() {
        let prev_display = vec![
            msg("user", "u1"),
            msg("assistant", "a1"),
            TurnHistoryMessage {
                role: "user".to_string(),
                content: "s1".to_string(),
                kind: Some(HistoryMessageKind::CompactionCheckpoint),
                ..Default::default()
            },
            msg("user", "u2"),
            msg("assistant", "a2"),
            msg("user", "u3"),
            msg("assistant", "a3"),
        ];
        let compacted = vec![
            TurnHistoryMessage {
                role: "user".to_string(),
                content: "s2".to_string(),
                kind: Some(HistoryMessageKind::CompactionCheckpoint),
                ..Default::default()
            },
            msg("user", "u3"),
            msg("assistant", "a3"),
        ];

        let timeline =
            merge_compaction_into_display_history(&[], &prev_display, &compacted, "s2").unwrap();
        let contents: Vec<&str> = timeline.iter().map(|m| m.content.as_str()).collect();
        assert_eq!(
            contents,
            vec!["u1", "a1", "s1", "u2", "a2", "s2", "u3", "a3"]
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
    fn merge_compaction_skips_empty_summary() {
        let prev = vec![msg("user", "u1"), msg("assistant", "a1")];
        assert!(merge_compaction_into_display_history(&prev, &[], &prev, "").is_none());
    }

    #[test]
    fn merge_compaction_handles_retained_longer_than_timeline() {
        let compacted = vec![
            TurnHistoryMessage {
                role: "user".to_string(),
                content: "s1".to_string(),
                kind: Some(HistoryMessageKind::CompactionCheckpoint),
                ..Default::default()
            },
            msg("user", "u2"),
            msg("assistant", "a2"),
        ];
        let timeline =
            merge_compaction_into_display_history(&[], &[], &compacted, "s1").unwrap();
        let contents: Vec<&str> = timeline.iter().map(|m| m.content.as_str()).collect();
        assert_eq!(contents, vec!["s1", "u2", "a2"]);
    }

    #[test]
    fn enrich_history_from_traces_skips_compaction_checkpoint_without_shifting_pairs() {
        use crate::session::store::enrich_history_from_traces;
        use pony_protocol::session_types::TurnTraceRecord;

        let mut timeline = vec![
            msg("user", "u1"),
            msg("assistant", "a1"),
            TurnHistoryMessage {
                role: "user".to_string(),
                content: "s1".to_string(),
                kind: Some(HistoryMessageKind::CompactionCheckpoint),
                ..Default::default()
            },
            msg("user", "u2"),
            msg("assistant", "a2"),
        ];
        let traces = vec![
            TurnTraceRecord {
                turn_id: "turn-1".to_string(),
                phase: "completed".to_string(),
                ..Default::default()
            },
            TurnTraceRecord {
                turn_id: "turn-2".to_string(),
                phase: "completed".to_string(),
                ..Default::default()
            },
        ];

        enrich_history_from_traces(&mut timeline, &traces);
        assert_eq!(timeline[0].turn_id.as_deref(), Some("turn-1"));
        assert_eq!(timeline[1].turn_id.as_deref(), Some("turn-1"));
        assert_eq!(timeline[2].turn_id, None, "CompactionCheckpoint 不得被写入 turn_id");
        assert_eq!(timeline[3].turn_id.as_deref(), Some("turn-2"));
        assert_eq!(timeline[4].turn_id.as_deref(), Some("turn-2"));
    }

    #[test]
    fn seed_forked_session_prefix_persists_across_reload_and_is_idempotent() {
        let dir = std::env::temp_dir().join(format!("pony-seed-fork-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let db_path = dir.join("sessions.db");
        let mut store = SessionStore::open_lazy_at(&db_path);
        let history = vec![
            TurnHistoryMessage {
                role: "user".to_string(),
                content: "investigate latency".to_string(),
                ..TurnHistoryMessage::default()
            },
            TurnHistoryMessage {
                role: "assistant".to_string(),
                content: "found root cause".to_string(),
                ..TurnHistoryMessage::default()
            },
        ];
        let native = vec![
            serde_json::json!({"role": "user", "content": "investigate latency"}),
            serde_json::json!({"role": "assistant", "content": "found root cause"}),
        ];

        // 空输入为 no-op
        store.seed_forked_session_prefix("subagent-empty", Some("ws-1"), Vec::new(), Vec::new());
        assert!(store.get_session("subagent-empty").is_none());

        // 首次灌注写入 history + provider_native_transcript + workspace_id + 事件日志
        store.seed_forked_session_prefix("subagent-fork-1", Some("ws-1"), history.clone(), native.clone());
        let seeded = store.get_session("subagent-fork-1").expect("seeded session");
        assert_eq!(seeded.workspace_id.as_deref(), Some("ws-1"));
        assert_eq!(seeded.history.len(), 2);
        assert_eq!(seeded.provider_native_transcript, native);
        assert!(!seeded.history_nodes.is_empty());

        // 二次调用幂等，不覆盖已有前缀
        store.seed_forked_session_prefix(
            "subagent-fork-1",
            Some("ws-other"),
            vec![TurnHistoryMessage {
                role: "user".to_string(),
                content: "overwrite".to_string(),
                ..TurnHistoryMessage::default()
            }],
            vec![serde_json::json!({"role": "user", "content": "overwrite"})],
        );
        let after_noop = store.get_session("subagent-fork-1").expect("after noop");
        assert_eq!(after_noop.workspace_id.as_deref(), Some("ws-1"));
        assert_eq!(after_noop.provider_native_transcript, native);

        // 重启重载后，即使走事件日志/SQLite 投影，前缀仍完整保留
        drop(store);
        let mut reopened = SessionStore::open_lazy_at(&db_path);
        assert!(reopened.hydrate_session("subagent-fork-1"), "sparse reload should hydrate seeded fork");
        let reloaded = reopened.get_session("subagent-fork-1").expect("reloaded session");
        assert_eq!(reloaded.workspace_id.as_deref(), Some("ws-1"));
        assert_eq!(reloaded.history.len(), 2);
        assert_eq!(reloaded.provider_native_transcript, native);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
