//! B-CTX-LOAD：`SessionStore` 的轮次原子提交、事件物化与分支头解析。
//!
//! 独立成文件的原因：`session/store.rs` 已触及 `scripts/file-size-baseline.json` 的
//! 行数上限。模块声明位于 `store.rs` 顶部 `#[path = "turn_commit.rs"] mod turn_commit;`。

use super::{
    Arc, DEFAULT_HISTORY_BRANCH_ID, DEFAULT_HISTORY_LIMIT, DEFAULT_SESSION_ID,
    HISTORY_EMERGENCY_LIMIT, HistoryCursorMode, HistoryMessageKind, HistoryNodeKind,
    PersistCommand, PersistCommandOutcome, SeparateTraceTableMode, SessionAttachment,
    SessionBackendMutationResult, SessionError, SessionMetaPatch, SessionSnapshot, SessionState,
    SessionStore, SessionTraceMutation, TraceMigrationState, TraceTerminalPatch,
    TurnHistoryMessage, TurnTraceRecord, Value, collect_trace_union,
    commit_history_node_from_live_state, ensure_history_graph, now_timestamp_ms,
    prepare_session_for_new_turn, refresh_session_metadata, report_index_deferred,
    session_is_persistable, session_state_for_backend, trace_action_from_mutation,
};
use crate::session::{fold, history, host_resume};
use crate::projection_timeline::ui_system_display_for_user_row;
use pony_protocol::session_types::DISPLAY_HISTORY_EMERGENCY_LIMIT;
use pony_protocol::turn_event::TurnEvent;

type MaterializedTurnMessages = (Option<String>, Option<(String, Option<String>)>);

/// 事件物化的单轮内容（user 文本 / assistant 文本+推理 / additive `display_text`）。
struct ResolvedTurnContents {
    user: Option<String>,
    assistant: Option<(String, Option<String>)>,
    display_text: Option<String>,
}

/// 从事件流中按指定 `expected_turn_id`（精确隔离）或最近一个带归属的 turn 物化消息文本。
///
/// 返回 `Option<MaterializedTurnMessages>`：
/// - 当 `expected_turn_id = Some(tid)`（非空）时，**只物化 `event.turn_id() == Some(tid)` 的事件**；
///   若新事件中没有匹配 `tid` 的消息，返回 `None` 让调用方使用自身参数回退（绝不跨 turn 错拿）。
/// - 当 `expected_turn_id = None` 时，保留「取 `seq >= min_watermark` 最后一个带归属事件之 `turn_id`」口径。
pub(in crate::session) fn materialize_turn_messages(
    events: &[(u64, String, TurnEvent)],
    min_watermark: u64,
    expected_turn_id: Option<&str>,
) -> Option<MaterializedTurnMessages> {
    let fresh_events: Vec<&(u64, String, TurnEvent)> = events
        .iter()
        .filter(|(seq, _, _)| *seq >= min_watermark)
        .collect();
    if fresh_events.is_empty() {
        return None;
    }
    let target_turn_id = match expected_turn_id.filter(|tid| !tid.trim().is_empty()) {
        Some(tid) => tid.to_string(),
        None => fresh_events
            .iter()
            .rev()
            .find_map(|(_, _, event)| event.turn_id().map(str::to_string))?,
    };
    let mut matched = false;
    let mut user_text: Option<String> = None;
    let mut assistant: Option<(String, Option<String>)> = None;
    for (_, _, event) in fresh_events {
        if event.turn_id() != Some(target_turn_id.as_str()) {
            continue;
        }
        matched = true;
        match event {
            TurnEvent::UserMessage { text, .. } => {
                user_text = Some(text.clone());
            }
            TurnEvent::AssistantMessage {
                text,
                reasoning_content,
                tool_calls,
                interrupted,
                ..
            } if tool_calls.is_empty() && *interrupted != Some(true) => {
                assistant = Some((text.clone(), reasoning_content.clone()));
            }
            _ => {}
        }
    }
    if !matched {
        return None;
    }
    Some((user_text, assistant))
}

/// 按 turn 物化 `UserMessage.display_text`（additive；只取非空白值，旧日志 ⇒ None）。
/// 目标轮次口径与 [`materialize_turn_messages`] 完全一致（精确 `turn_id` 隔离）。
fn materialize_turn_display_text(
    events: &[(u64, String, TurnEvent)],
    min_watermark: u64,
    expected_turn_id: Option<&str>,
) -> Option<String> {
    let fresh_events: Vec<&(u64, String, TurnEvent)> = events
        .iter()
        .filter(|(seq, _, _)| *seq >= min_watermark)
        .collect();
    if fresh_events.is_empty() {
        return None;
    }
    let target_turn_id = match expected_turn_id.filter(|tid| !tid.trim().is_empty()) {
        Some(tid) => tid.to_string(),
        None => fresh_events
            .iter()
            .rev()
            .find_map(|(_, _, event)| event.turn_id().map(str::to_string))?,
    };
    fresh_events
        .iter()
        .rev()
        .filter(|(_, _, event)| event.turn_id() == Some(target_turn_id.as_str()))
        .find_map(|(_, _, event)| match event {
            TurnEvent::UserMessage { display_text, .. } => display_text
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string),
            _ => None,
        })
}

/// 兼容旧签名的包装：无 `expected_turn_id` 时取最近一个带归属事件的 turn。
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "legacy compat wrapper covered by session tests")
)]
pub(in crate::session) fn materialize_last_turn_messages(
    events: &[(u64, String, TurnEvent)],
    min_watermark: u64,
) -> Option<MaterializedTurnMessages> {
    materialize_turn_messages(events, min_watermark, None)
}

/// 解析主分支（`main`）应当指向的 `head_node_id`。
///
/// 不变量：
/// 1. 若 `main` 分支当前 `head_node_id` 指向一个存在于 `main` 分支且**不是** `TurnRewound` 的节点，
///    保留它（尊重显式 `checkout_history_node` 截断，也兼容存量 `TurnCancelled` 撤回夹具）。
/// 2. 若 `head_node_id` 缺失、悬空或指向 `TurnRewound`，回扫 `main` 分支最后一个
///    非 `TurnRewound` 节点（包含活跃的 `TurnCancelled` 失败/取消轮次）。
pub(super) fn resolve_main_branch_head(session: &SessionState) -> Option<String> {
    if let Some(existing_head) = session
        .history_branches
        .iter()
        .find(|branch| branch.branch_id == DEFAULT_HISTORY_BRANCH_ID)
        .and_then(|branch| branch.head_node_id.as_deref())
    {
        if session.history_nodes.iter().any(|node| {
            node.node_id == existing_head
                && node.branch_id == DEFAULT_HISTORY_BRANCH_ID
                && !matches!(node.kind, HistoryNodeKind::TurnRewound)
        }) {
            return Some(existing_head.to_string());
        }
    }
    session
        .history_nodes
        .iter()
        .rev()
        .find(|node| {
            node.branch_id == DEFAULT_HISTORY_BRANCH_ID
                && !matches!(node.kind, HistoryNodeKind::TurnRewound)
        })
        .map(|node| node.node_id.clone())
}

impl SessionStore {
    /// 原子写入一轮历史（user/assistant + native transcript + 可选 `TurnTraceRecord` + `HistoryNode`）。
    ///
    /// - 写入前先 `ensure_session_hydrated` 再判 `history_contains_turn` 幂等，避免未水合时误放行或覆盖；
    /// - 事件源物化按 `turn_id` 精确隔离，防止滞后轮次偷走下一轮的 `UserMessage`；
    /// - 当提供 `trace` 时，在 `commit_history_node_from_live_state` 前写入 `turn_trace_history`
    ///   并把 `PersistCommand::AppendTrace` 放进同一 `persist_commands_batch` 事务，使节点
    ///   `turn_trace_refs` 与 trace 表严格同源同提交。
    fn resolve_turn_event_contents(
        &self,
        session_key: &str,
        turn_id: Option<&str>,
    ) -> Result<ResolvedTurnContents, SessionError> {
        let current_watermark = self
            .sessions
            .get(session_key)
            .map_or(0, |s| s.event_watermark);
        if !self.backend.supports_turn_events() {
            return Ok(ResolvedTurnContents {
                user: None,
                assistant: None,
                display_text: None,
            });
        }
        match self.event_flush.as_ref().map_or(Ok(0), |flush| flush(session_key)) {
            Ok(_) => match self.load_turn_events_checked(session_key, None) {
                Ok(events) => {
                    if let Some(materialized) =
                        materialize_turn_messages(&events, current_watermark, turn_id)
                    {
                        let display_text =
                            materialize_turn_display_text(&events, current_watermark, turn_id);
                        Ok(ResolvedTurnContents {
                            user: materialized.0,
                            assistant: materialized.1,
                            display_text,
                        })
                    } else {
                        eprintln!(
                            "[pony-agent][session] append_turn: no turn-scoped events for session={session_key} (direct store usage?), falling back to caller text"
                        );
                        Ok(ResolvedTurnContents {
                            user: None,
                            assistant: None,
                            display_text: None,
                        })
                    }
                }
                Err(error) => Err(SessionError::EventStreamDegraded(format!(
                    "[pony-agent][session] append_turn materialization: event read failed: {error}"
                ))),
            },
            Err(error) => {
                eprintln!(
                    "[pony-agent][session] append_turn: buffered event flush failed ({error}); falling back to caller text"
                );
                Ok(ResolvedTurnContents {
                    user: None,
                    assistant: None,
                    display_text: None,
                })
            }
        }
    }

    /// R10：失败轮收口专用事件解析——按精确 `turn_id` 隔离（不看轮次水位，避免同步失败时
    /// 水位已推进导致本轮 `turn:started`/`user/message` 被 `seq >= watermark` 过滤掉）。
    fn resolve_turn_event_contents_for_turn(
        &self,
        session_key: &str,
        turn_id: &str,
    ) -> Result<ResolvedTurnContents, SessionError> {
        if !self.backend.supports_turn_events() {
            return Ok(ResolvedTurnContents {
                user: None,
                assistant: None,
                display_text: None,
            });
        }
        match self.event_flush.as_ref().map_or(Ok(0), |flush| flush(session_key)) {
            Ok(_) => match self.load_turn_events_checked(session_key, None) {
                Ok(events) => {
                    let materialized = materialize_turn_messages(&events, 0, Some(turn_id));
                    let display_text = materialize_turn_display_text(&events, 0, Some(turn_id));
                    Ok(ResolvedTurnContents {
                        user: materialized.and_then(|(user, _assistant)| user),
                        assistant: None,
                        display_text,
                    })
                }
                Err(error) => Err(SessionError::EventStreamDegraded(format!(
                    "[pony-agent][session] append_failed_turn materialization: event read failed: {error}"
                ))),
            },
            Err(error) => {
                eprintln!(
                    "[pony-agent][session] append_failed_turn: buffered event flush failed ({error}); falling back to caller text"
                );
                Ok(ResolvedTurnContents {
                    user: None,
                    assistant: None,
                    display_text: None,
                })
            }
        }
    }

    fn prepare_trace_for_commit(
        &self,
        session_key: &str,
        trace: Option<TurnTraceRecord>,
    ) -> Option<TurnTraceRecord> {
        let mut trace_item = trace.map(|mut t| {
            t.updated_at = now_timestamp_ms();
            t.derive_usage_provenance_from_calls();
            t.build_context_observation = None;
            t
        })?;
        if trace_item.build_context_observation_ref.is_none() && self.backend.supports_turn_events()
        {
            let prefix = format!("bco:{}:", trace_item.turn_id);
            if let Some(reference) = self
                .backend
                .load_observation_refs(session_key)
                .into_iter()
                .find(|item| item.starts_with(&prefix))
            {
                trace_item.build_context_observation_ref = Some(reference);
            }
        }
        Some(trace_item)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "batches all staged turn state fields into one PersistCommand transaction"
    )]
    fn persist_staged_turn_commands(
        &self,
        session_key: &str,
        before_state: &SessionState,
        staged_session: &SessionState,
        history_len_before: usize,
        transcript_delta: &[Value],
        appended_user: Option<TurnHistoryMessage>,
        appended_assistant: Option<TurnHistoryMessage>,
        appended_trace: Option<(TurnTraceRecord, usize)>,
        meta_patch: Option<SessionMetaPatch>,
    ) -> Result<(), SessionError> {
        let latest_node = staged_session.history_nodes.last().cloned();
        let latest_cursor = staged_session.history_cursor.clone();
        if !self.backend.supports_turn_events() {
            self.save_session_state_to_backend(session_key, staged_session);
            return Ok(());
        }
        let mut commands = Vec::new();
        fold::append_transcript_command(&mut commands, session_key, transcript_delta);
        fold::append_memory_command_if_changed(
            &mut commands,
            session_key,
            before_state,
            staged_session,
        );
        for (ordinal, message) in [
            (history_len_before, appended_user),
            (history_len_before + 1, appended_assistant),
        ] {
            let Some(message) = message else { continue };
            commands.push(PersistCommand::AppendMessage {
                epoch: 1,
                session_id: session_key.to_string(),
                message,
                ordinal,
            });
        }
        if let Some((trace_item, trace_order)) = appended_trace {
            commands.push(PersistCommand::AppendTrace {
                epoch: 1,
                session_id: session_key.to_string(),
                trace: trace_item,
                trace_order,
            });
        }
        if let Some(meta_patch) = meta_patch {
            commands.push(PersistCommand::UpdateSessionMeta {
                epoch: 1,
                session_id: session_key.to_string(),
                meta_patch,
            });
        }
        if let Some(node) = latest_node {
            commands.push(PersistCommand::UpdateHistoryNode {
                epoch: 1,
                session_id: session_key.to_string(),
                node,
            });
        }
        commands.push(PersistCommand::UpdateCursor {
            epoch: 1,
            session_id: session_key.to_string(),
            cursor: latest_cursor,
        });
        for branch in &staged_session.history_branches {
            commands.push(PersistCommand::UpdateBranch {
                epoch: 1,
                session_id: session_key.to_string(),
                branch: branch.clone(),
            });
        }
        let outcome = self.backend.persist_commands_batch(commands);
        if matches!(outcome, PersistCommandOutcome::WriterBusy) {
            return Err(SessionError::SessionWriterBusy {
                session_id: session_key.to_string(),
            });
        }
        if matches!(
            outcome,
            PersistCommandOutcome::Failed | PersistCommandOutcome::StaleEpoch
        ) {
            return Err(SessionError::BackendFailure(format!(
                "append_turn batch persist failed: {outcome:?}"
            )));
        }
        if !report_index_deferred(session_key, &outcome) {
            self.save_session_state_to_backend(session_key, staged_session);
        }
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "fallible turn commit mirrors append_turn_with_kind_and_trace signature"
    )]
    pub fn append_turn_with_kind_and_trace_fallible(
        &mut self,
        session_id: Option<&str>,
        user_message: &str,
        assistant_message: &str,
        provider_native_transcript: Option<Vec<Value>>,
        attachments: Vec<SessionAttachment>,
        kind: Option<HistoryMessageKind>,
        turn_id: Option<&str>,
        trace: Option<TurnTraceRecord>,
    ) -> Result<SessionSnapshot, SessionError> {
        let session_key = session_id.unwrap_or(DEFAULT_SESSION_ID).to_string();
        self.ensure_session_hydrated(&session_key);
        let history = self.sessions.get(&session_key).map(|s| s.history.as_slice());
        if history::history_contains_turn(history, turn_id) {
            if let Some(prepared) = self.prepare_trace_for_commit(&session_key, trace) {
                return Ok(self.record_turn_trace(session_id, prepared));
            }
            return Ok(self.snapshot_for_session(&session_key));
        }

        let resolved = self.resolve_turn_event_contents(&session_key, turn_id)?;
        let ResolvedTurnContents {
            user: event_user,
            assistant: event_assistant,
            display_text: event_display_text,
        } = resolved;
        let user_content = event_user.unwrap_or_else(|| user_message.to_string());
        let (assistant_content, assistant_reasoning) =
            history::close_out_assistant_contents(kind, event_assistant, assistant_message);
        let assistant_content = pony_protocol::dsml::strip_dsml_protocol_text(&assistant_content);
        let assistant_reasoning = assistant_reasoning
            .as_deref()
            .map(pony_protocol::dsml::strip_dsml_protocol_text);
        let memory_write_hook_executor = Arc::clone(&self.memory_write_hook_executor);
        let prepared_trace = self.prepare_trace_for_commit(&session_key, trace);

        let before_state = self.ensure_session(&session_key).clone();
        let mut staged_session = before_state.clone();
        let transcript_delta: Vec<Value> = provider_native_transcript.clone().unwrap_or_default();
        let node_kind = match kind {
            Some(_) => HistoryNodeKind::TurnCancelled,
            None => HistoryNodeKind::TurnCommitted,
        };
        let mut appended_trace: Option<(TurnTraceRecord, usize)> = None;
        ensure_history_graph(&mut staged_session);
        if kind.is_some() {
            if let Some(branch_head) = staged_session.history_cursor.branch_head_node_id.clone() {
                staged_session.history_cursor.visible_node_id = Some(branch_head);
            }
            staged_session.history_cursor.mode = HistoryCursorMode::Live;
        } else {
            prepare_session_for_new_turn(&mut staged_session);
        }
        let history_len_before = staged_session.history.len();
        let user_entry = TurnHistoryMessage {
            role: host_resume::user_history_role(&user_content).to_string(),
            content: user_content,
            attachments,
            turn_id: turn_id.map(str::to_string),
            ..Default::default()
        };
        let assistant_entry = TurnHistoryMessage {
            role: "assistant".to_string(),
            content: assistant_content,
            attachments: Vec::new(),
            reasoning_content: assistant_reasoning,
            kind,
            turn_id: turn_id.map(str::to_string),
            ..Default::default()
        };
        let display_user_entry = match ui_system_display_for_user_row(
            &user_entry.content,
            event_display_text.as_deref(),
        ) {
            Some(system_content) => TurnHistoryMessage {
                role: "system".to_string(),
                content: system_content,
                ..user_entry.clone()
            },
            None => user_entry.clone(),
        };
        if !staged_session.display_history.is_empty() {
            staged_session.display_history.push(display_user_entry);
            staged_session.display_history.push(assistant_entry.clone());
            if staged_session.display_history.len() > DISPLAY_HISTORY_EMERGENCY_LIMIT {
                let keep_from =
                    staged_session.display_history.len() - DISPLAY_HISTORY_EMERGENCY_LIMIT;
                staged_session.display_history.drain(..keep_from);
            }
        } else if display_user_entry.role == "system" {
            // 首次出现结算展示行：激活 UI 时间线（以模型面 `history` 为底，旧日志结算行
            // 同口径收敛为 system 占位通告），不改模型面 `history`（C2）。
            staged_session.display_history = staged_session
                .history
                .iter()
                .map(crate::projection_timeline::ui_display_row_from_stored_history)
                .collect();
            staged_session.display_history.push(display_user_entry);
            staged_session.display_history.push(assistant_entry.clone());
            if staged_session.display_history.len() > DISPLAY_HISTORY_EMERGENCY_LIMIT {
                let keep_from =
                    staged_session.display_history.len() - DISPLAY_HISTORY_EMERGENCY_LIMIT;
                staged_session.display_history.drain(..keep_from);
            }
        }
        staged_session.history.push(user_entry);
        staged_session.history.push(assistant_entry);
        if staged_session.history.len() > HISTORY_EMERGENCY_LIMIT {
            let keep_from = staged_session.history.len() - HISTORY_EMERGENCY_LIMIT;
            staged_session.history.drain(..keep_from);
        }
        if let Some(messages) = provider_native_transcript {
            staged_session.provider_native_transcript.extend(messages);
        }
        if let Some(trace_item) = prepared_trace {
            if let Some(existing) = staged_session
                .turn_trace_history
                .iter_mut()
                .find(|item| item.turn_id == trace_item.turn_id)
            {
                *existing = trace_item.clone();
            } else {
                staged_session.turn_trace_history.push(trace_item.clone());
            }
            if staged_session.turn_trace_history.len() > DEFAULT_HISTORY_LIMIT {
                let keep_from = staged_session.turn_trace_history.len() - DEFAULT_HISTORY_LIMIT;
                staged_session.turn_trace_history =
                    staged_session.turn_trace_history[keep_from..].to_vec();
            }
            let trace_order = staged_session
                .turn_trace_history
                .iter()
                .position(|item| item.turn_id == trace_item.turn_id)
                .unwrap_or(staged_session.turn_trace_history.len().saturating_sub(1));
            appended_trace = Some((trace_item, trace_order));
        }
        // 旧会话级 long_term_memory 停写：保留存储/协议兼容壳与 replay_long_term_memory，
        // 停止每轮从用户消息做硬编码关键词提取写入。
        let _ = (user_message, &memory_write_hook_executor);
        refresh_session_metadata(&mut staged_session, true);
        commit_history_node_from_live_state(&mut staged_session, node_kind, None);
        let window_start = history_len_before.min(staged_session.history.len());
        let appended_user = staged_session.history.get(window_start).cloned();
        let appended_assistant = staged_session.history.get(window_start + 1).cloned();
        let meta_patch = Some(SessionMetaPatch {
            title: Some(staged_session.title.clone()),
            title_override: Some(staged_session.title_override.clone()),
            archived: Some(staged_session.archived),
            summary: Some(staged_session.summary.clone()),
            turn_count: Some(staged_session.turn_count),
            last_referenced_file: staged_session.last_referenced_file.clone(),
            updated_at_ms: Some(staged_session.updated_at_ms),
        });
        self.persist_staged_turn_commands(
            &session_key,
            &before_state,
            &staged_session,
            history_len_before,
            &transcript_delta,
            appended_user,
            appended_assistant,
            appended_trace,
            meta_patch,
        )?;
        self.sessions.insert(session_key.clone(), staged_session);
        self.refresh_attachment_catalog();
        Ok(self.snapshot_for_session(&session_key))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "preserves public SessionStore::append_turn_with_kind_and_trace signature"
    )]
    pub fn append_turn_with_kind_and_trace(
        &mut self,
        session_id: Option<&str>,
        user_message: &str,
        assistant_message: &str,
        provider_native_transcript: Option<Vec<Value>>,
        attachments: Vec<SessionAttachment>,
        kind: Option<HistoryMessageKind>,
        turn_id: Option<&str>,
        trace: Option<TurnTraceRecord>,
    ) -> SessionSnapshot {
        match self.append_turn_with_kind_and_trace_fallible(
            session_id,
            user_message,
            assistant_message,
            provider_native_transcript,
            attachments,
            kind,
            turn_id,
            trace,
        ) {
            Ok(snapshot) => snapshot,
            Err(e) => {
                eprintln!("[pony-agent][session] append_turn_with_kind_and_trace error: {e}");
                self.snapshot_for_session(session_id.unwrap_or(DEFAULT_SESSION_ID))
            }
        }
    }

    pub(super) fn persist_session_and_trace_change_impl(
        &mut self,
        session_id: &str,
        mutation: SessionTraceMutation,
    ) {
        let Some(session) = self.sessions.get(session_id) else {
            return;
        };
        let prepared = session_state_for_backend(session, self.backend.trace_storage_mode());
        let is_authoritative = matches!(
            prepared.trace_migration_state,
            TraceMigrationState::TraceTableAuthoritative
        );
        let use_command_stream =
            self.backend.supports_turn_events() && session_is_persistable(session);
        let effective_mutation = if (is_authoritative || self.backend.supports_turn_events())
            && matches!(mutation, SessionTraceMutation::ReplaceAll { .. })
        {
            SessionTraceMutation::ReplaceAll {
                traces: collect_trace_union(session),
            }
        } else {
            mutation.clone()
        };

        if use_command_stream {
            match &effective_mutation {
                SessionTraceMutation::UpsertOne { trace, trace_order } => {
                    let append_cmd = PersistCommand::AppendTrace {
                        epoch: 1,
                        session_id: session_id.to_string(),
                        trace: trace.clone(),
                        trace_order: *trace_order,
                    };
                    let synced_node = session
                        .history_nodes
                        .last()
                        .filter(|node| node.turn_id.as_deref() == Some(trace.turn_id.as_str()))
                        .cloned();
                    let outcome = if let Some(node) = synced_node {
                        self.backend.persist_commands_batch(vec![
                            append_cmd,
                            PersistCommand::UpdateHistoryNode {
                                epoch: 1,
                                session_id: session_id.to_string(),
                                node,
                            },
                        ])
                    } else {
                        self.backend.persist_command(append_cmd)
                    };
                    if matches!(outcome, PersistCommandOutcome::Succeeded) {
                        if is_authoritative {
                            return;
                        }
                    } else {
                        report_index_deferred(session_id, &outcome);
                    }
                }
                SessionTraceMutation::UpdateTerminalEvent {
                    turn_id,
                    event_id,
                    event_type,
                    event_version,
                    sequence,
                    emitted_at_ms,
                    updated_at,
                    event_watermark,
                } => {
                    let outcome = self.backend.persist_command(PersistCommand::UpdateTraceTerminal {
                        epoch: 1,
                        session_id: session_id.to_string(),
                        turn_id: turn_id.clone(),
                        terminal_patch: TraceTerminalPatch {
                            event_id: event_id.clone(),
                            event_type: event_type.clone(),
                            event_version: event_version.clone(),
                            sequence: *sequence,
                            emitted_at_ms: *emitted_at_ms,
                            updated_at: *updated_at,
                            phase: None,
                            event_watermark: *event_watermark,
                        },
                    });
                    if matches!(outcome, PersistCommandOutcome::Succeeded) {
                        if is_authoritative {
                            return;
                        }
                    } else {
                        report_index_deferred(session_id, &outcome);
                    }
                }
                SessionTraceMutation::AppendHookRecords {
                    turn_id,
                    hook_trace_records,
                    updated_at,
                } => {
                    let outcome = self.backend.persist_command(PersistCommand::AppendHookRecords {
                        epoch: 1,
                        session_id: session_id.to_string(),
                        turn_id: turn_id.clone(),
                        hook_trace_records: hook_trace_records.clone(),
                        updated_at: *updated_at,
                    });
                    if matches!(outcome, PersistCommandOutcome::Succeeded) {
                        if is_authoritative {
                            return;
                        }
                    } else {
                        report_index_deferred(session_id, &outcome);
                    }
                }
                SessionTraceMutation::ReplaceAll { .. } => {
                    let outcome = fold::persist_graph_projection_commands(
                        self.backend.as_ref(),
                        session_id,
                        session,
                        &effective_mutation,
                    );
                    if matches!(outcome, PersistCommandOutcome::Succeeded) {
                        if is_authoritative {
                            return;
                        }
                    } else {
                        report_index_deferred(session_id, &outcome);
                    }
                }
            }
        }

        let result = if session_is_persistable(session) {
            self.backend.persist_session_with_trace_mutation(
                session_id,
                &prepared,
                effective_mutation,
            )
        } else {
            SessionBackendMutationResult::Unsupported
        };

        if matches!(result, SessionBackendMutationResult::Succeeded) {
            if matches!(
                self.backend.trace_storage_mode(),
                SeparateTraceTableMode::WriteSeparate
            ) {
                if let Some(session) = self.sessions.get_mut(session_id) {
                    session.trace_migration_state = match session.trace_migration_state {
                        TraceMigrationState::LegacyBlob | TraceMigrationState::DualWrite => {
                            TraceMigrationState::DualWrite
                        }
                        TraceMigrationState::TraceTableAuthoritative => {
                            TraceMigrationState::TraceTableAuthoritative
                        }
                    };
                }
            }
            self.note_version_from_backend(session_id);
            return;
        }

        if matches!(result, SessionBackendMutationResult::NotFound)
            && matches!(
                prepared.trace_migration_state,
                TraceMigrationState::TraceTableAuthoritative
            )
        {
            let replace_all = SessionTraceMutation::ReplaceAll {
                traces: collect_trace_union(session),
            };
            if matches!(
                self.backend.persist_session_with_trace_mutation(
                    session_id,
                    &prepared,
                    replace_all
                ),
                SessionBackendMutationResult::Succeeded
            ) {
                self.note_version_from_backend(session_id);
                return;
            }
        }

        if matches!(result, SessionBackendMutationResult::Failed) {
            eprintln!(
                "[pony-agent][session] persist_session_and_trace_change backend write failed for session {session_id}; falling back to separate blob+table writes"
            );
        }

        self.persist_trace_change(session_id, trace_action_from_mutation(mutation));
        self.save_session_to_backend(session_id);
    }
}

pub(super) fn emit_session_event(
    persist: Option<&Arc<pony_protocol::turn_stream_types::EventPersistFn>>,
    session_id: &str,
    turn_id: &str,
    event: pony_protocol::turn_event::TurnEvent,
) {
    if let Some(persist) = persist {
        persist(session_id, turn_id, event, false);
    }
}

impl SessionStore {
    /// 显式注入事件持久化与 flush 通道（由 HostControlPlaneBuilder 构造期绑定）。
    pub fn set_event_channels(
        &mut self,
        persist: Option<Arc<pony_protocol::turn_stream_types::EventPersistFn>>,
        flush: Option<Arc<pony_protocol::turn_stream_types::EventFlushFn>>,
    ) {
        self.event_persist = persist;
        self.event_flush = flush;
    }

    pub fn set_event_persist(
        &mut self,
        persist: Option<Arc<pony_protocol::turn_stream_types::EventPersistFn>>,
    ) {
        self.event_persist = persist;
    }

    pub fn set_event_flush(
        &mut self,
        flush: Option<Arc<pony_protocol::turn_stream_types::EventFlushFn>>,
    ) {
        self.event_flush = flush;
    }

    /// 失败轮收口写入（同步失败/取消路径）：R10 按 `turn_id` 从事件物化模型面详情与
    /// `display_text`，`history` 保真详情（C2）；`display_history` 按同一 display/system 映射
    /// （事件带 `display_text` 时按 append_turn 口径激活/追加 system 摘要行；旧日志结构签名
    /// 仅在已激活展示面时映射为占位通告，不改变 history-only 夹具的空展示面）。
    pub fn append_failed_turn_fallible(
        &mut self,
        session_id: Option<&str>,
        user_message: &str,
        assistant_message: &str,
        mut trace: TurnTraceRecord,
    ) -> Result<SessionSnapshot, SessionError> {
        let session_key = session_id.unwrap_or(DEFAULT_SESSION_ID).to_string();
        // A1：本路径同批写 trace + 历史，轮次身份直接取自 trace 行——历史消息必须同样
        // 携带 `turn_id`，否则 `turn_outcome_persisted` 的历史腿会误判「未持久化」而重复写。
        let turn_id = Some(trace.turn_id.clone());
        let resolved = match self.resolve_turn_event_contents_for_turn(&session_key, &trace.turn_id) {
            Ok(resolved) => resolved,
            Err(error) => {
                eprintln!(
                    "[pony-agent][session] append_failed_turn materialization degraded for session={session_key}: {error}"
                );
                ResolvedTurnContents {
                    user: None,
                    assistant: None,
                    display_text: None,
                }
            }
        };
        let had_event_materialization = resolved.user.is_some();
        let user_content = resolved.user.unwrap_or_else(|| user_message.to_string());
        let event_display_text = resolved.display_text;
        let mut staged_session = self.ensure_session(&session_key).clone();
        {
            ensure_history_graph(&mut staged_session);
            prepare_session_for_new_turn(&mut staged_session);
            let u_msg = TurnHistoryMessage {
                role: host_resume::user_history_role(&user_content).to_string(),
                content: user_content,
                attachments: Vec::new(),
                turn_id: turn_id.clone(),
                ..Default::default()
            };
            let a_msg = TurnHistoryMessage {
                role: "assistant".to_string(),
                content: assistant_message.to_string(),
                attachments: Vec::new(),
                turn_id,
                ..Default::default()
            };
            let display_user_entry = match ui_system_display_for_user_row(
                &u_msg.content,
                event_display_text.as_deref(),
            ) {
                Some(system_content) => TurnHistoryMessage {
                    role: "system".to_string(),
                    content: system_content,
                    ..u_msg.clone()
                },
                None => u_msg.clone(),
            };
            let event_has_display = event_display_text
                .as_deref()
                .is_some_and(|value| !value.trim().is_empty());
            let should_activate_display = staged_session.display_history.is_empty()
                && display_user_entry.role == "system"
                && (event_has_display || had_event_materialization);
            if !staged_session.display_history.is_empty() || should_activate_display {
                if should_activate_display {
                    staged_session.display_history = staged_session
                        .history
                        .iter()
                        .map(crate::projection_timeline::ui_display_row_from_stored_history)
                        .collect();
                }
                staged_session.display_history.push(display_user_entry);
                staged_session.display_history.push(a_msg.clone());
                if staged_session.display_history.len() > DISPLAY_HISTORY_EMERGENCY_LIMIT {
                    let keep_from =
                        staged_session.display_history.len() - DISPLAY_HISTORY_EMERGENCY_LIMIT;
                    staged_session.display_history.drain(..keep_from);
                }
            }
            staged_session.history.push(u_msg);
            staged_session.history.push(a_msg);
            trace.updated_at = now_timestamp_ms();
            // wave-54 C3/C4：失败轮同样由 per-call 记录派生 provenance（与 live/fold 同口径）。
            trace.derive_usage_provenance_from_calls();
            if let Some(existing) = staged_session
                .turn_trace_history
                .iter_mut()
                .find(|item| item.turn_id == trace.turn_id)
            {
                *existing = trace;
            } else {
                staged_session.turn_trace_history.push(trace);
            }
            if staged_session.history.len() > HISTORY_EMERGENCY_LIMIT {
                let keep_from = staged_session.history.len() - HISTORY_EMERGENCY_LIMIT;
                staged_session.history.drain(..keep_from);
            }
            if staged_session.turn_trace_history.len() > DEFAULT_HISTORY_LIMIT {
                let keep_from = staged_session.turn_trace_history.len() - DEFAULT_HISTORY_LIMIT;
                staged_session.turn_trace_history =
                    staged_session.turn_trace_history[keep_from..].to_vec();
            }
            refresh_session_metadata(&mut staged_session, true);
            commit_history_node_from_live_state(
                &mut staged_session,
                super::classify_turn_node_kind(assistant_message),
                None,
            );
        }
        self.sessions.insert(session_key.clone(), staged_session.clone());
        let mutation = SessionTraceMutation::ReplaceAll {
            traces: staged_session.turn_trace_history.clone(),
        };
        self.save_session_state_to_backend(&session_key, &staged_session);
        // ADR 0107 P0.1 / R6：索引失败（含 `LogPersisted`）在此打 `index_deferred` 告警。
        self.persist_session_and_trace_change(&session_key, mutation);
        Ok(self.snapshot_for_session(&session_key))
    }

    /// 检查 `turn_id` 是否已落盘到会话 `history` 中（供持写锁路径做原子去重，避免读锁-写锁 TOCTOU）。
    pub fn has_turn_in_history(&self, session_id: Option<&str>, turn_id: &str) -> bool {
        let session_key = session_id.unwrap_or(DEFAULT_SESSION_ID);
        let Some(session) = self.sessions.get(session_key) else {
            return false;
        };
        session
            .history
            .iter()
            .any(|message| message.turn_id.as_deref() == Some(turn_id))
    }

    /// 当 C5 监督者或 watchdog 先行落盘了合成版中断轮次，而后台 worker 随后带着真实
    /// `hop_records` 返回时，原地升级尾部该 `turn_id` 的历史助手检查点、native transcript
    /// 与 trace，绝不重复追加历史轮次、不新增重复历史节点、也不触发第二条终态事件。
    pub fn upgrade_trailing_interrupted_turn_with_trace(
        &mut self,
        session_id: Option<&str>,
        turn_id: &str,
        user_message: &str,
        assistant_message: &str,
        provider_native_transcript: Vec<Value>,
        trace: Option<TurnTraceRecord>,
    ) -> bool {
        if provider_native_transcript.is_empty() || turn_id.trim().is_empty() {
            return false;
        }
        let session_key = session_id.unwrap_or(DEFAULT_SESSION_ID).to_string();
        let Some(existing) = self.sessions.get(&session_key) else {
            return false;
        };
        if existing.history.len() < 2 {
            return false;
        }
        let last_idx = existing.history.len() - 1;
        let prev_idx = last_idx - 1;
        let trailing_matches = existing.history[prev_idx].turn_id.as_deref() == Some(turn_id)
            && existing.history[last_idx].turn_id.as_deref() == Some(turn_id)
            && existing.history[last_idx].role == "assistant"
            && matches!(
                existing.history[last_idx].kind,
                Some(HistoryMessageKind::Cancelled | HistoryMessageKind::Error)
            );
        if !trailing_matches {
            return false;
        }

        let mut staged = existing.clone();
        if !apply_upgraded_transcript_tail(
            &mut staged,
            prev_idx,
            user_message,
            provider_native_transcript,
        ) {
            return false;
        }

        let clean_assistant = pony_protocol::dsml::strip_dsml_protocol_text(assistant_message);
        if !clean_assistant.trim().is_empty() {
            staged.history[last_idx].content.clone_from(&clean_assistant);
            if let Some(display_last) = staged.display_history.last_mut() {
                if display_last.role == "assistant"
                    && display_last.turn_id.as_deref() == Some(turn_id)
                {
                    display_last.content = clean_assistant;
                }
            }
        }

        let upserted_trace = upsert_upgraded_turn_trace(
            &mut staged,
            self.prepare_trace_for_commit(&session_key, trace),
        );

        refresh_session_metadata(&mut staged, true);
        if !update_trailing_cancelled_history_node_in_place(&mut staged, turn_id) {
            commit_history_node_from_live_state(&mut staged, HistoryNodeKind::TurnCancelled, None);
        }

        if self.backend.supports_turn_events() && session_is_persistable(&staged) {
            if let Some(node) = staged.history_nodes.last().cloned() {
                let mut commands = vec![
                    PersistCommand::CompactHistory {
                        epoch: 1,
                        session_id: session_key.clone(),
                        node,
                        transcript: staged.provider_native_transcript.clone(),
                        summary_message: String::new(),
                    },
                    PersistCommand::UpdateCursor {
                        epoch: 1,
                        session_id: session_key.clone(),
                        cursor: staged.history_cursor.clone(),
                    },
                    PersistCommand::ReplaceHistory {
                        epoch: 1,
                        session_id: session_key.clone(),
                        messages: staged.history.clone(),
                    },
                    PersistCommand::UpdateSessionMeta {
                        epoch: 1,
                        session_id: session_key.clone(),
                        meta_patch: SessionMetaPatch {
                            title: Some(staged.title.clone()),
                            title_override: Some(staged.title_override.clone()),
                            archived: Some(staged.archived),
                            summary: Some(staged.summary.clone()),
                            turn_count: Some(staged.turn_count),
                            last_referenced_file: staged.last_referenced_file.clone(),
                            updated_at_ms: Some(staged.updated_at_ms),
                        },
                    },
                ];
                if let Some((trace_item, trace_order)) = upserted_trace {
                    commands.push(PersistCommand::AppendTrace {
                        epoch: 1,
                        session_id: session_key.clone(),
                        trace: trace_item,
                        trace_order,
                    });
                }
                let outcome = self.backend.persist_commands_batch(commands);
                if !matches!(outcome, PersistCommandOutcome::Succeeded) {
                    report_index_deferred(&session_key, &outcome);
                }
            }
        } else {
            self.save_session_state_to_backend(&session_key, &staged);
        }

        self.sessions.insert(session_key, staged);
        true
    }
}

/// 判定并替换（或追加）尾部中断轮次的 `provider_native_transcript`。
/// 若尾部已属于本轮且非合成中断片段（例如已升级过），返回 `false` 保持幂等。
fn apply_upgraded_transcript_tail(
    staged: &mut SessionState,
    prev_idx: usize,
    user_message: &str,
    provider_native_transcript: Vec<Value>,
) -> bool {
    let history_user_count = staged.history.iter().filter(|msg| msg.role == "user").count();
    let transcript_user_count = staged
        .provider_native_transcript
        .iter()
        .filter(|msg| msg.get("role").and_then(Value::as_str) == Some("user"))
        .count();
    let tail_belongs_to_current_turn = transcript_user_count >= history_user_count;
    let expected_user = staged.history[prev_idx].content.trim().to_string();
    let fallback_user = user_message.trim();
    if let Some(last_user_idx) = staged
        .provider_native_transcript
        .iter()
        .rposition(|msg| msg.get("role").and_then(Value::as_str) == Some("user"))
    {
        if tail_belongs_to_current_turn {
            let transcript_user =
                extract_transcript_user_text(&staged.provider_native_transcript[last_user_idx]);
            let matches_turn_user = !transcript_user.is_empty()
                && (transcript_user == expected_user
                    || (!fallback_user.is_empty() && transcript_user == fallback_user));
            if !matches_turn_user {
                return false;
            }
            if !is_synthetic_interrupted_tail(&staged.provider_native_transcript[last_user_idx..]) {
                return false;
            }
            staged.provider_native_transcript.truncate(last_user_idx);
        }
    }
    staged
        .provider_native_transcript
        .extend(provider_native_transcript);
    true
}

fn is_synthetic_interrupted_tail(tail: &[Value]) -> bool {
    let is_synthetic_call_id = |id: &str| {
        id.starts_with("interrupted_closed_")
            || id.starts_with("interrupted_pending_")
            || id.starts_with("interrupted_step_")
    };
    let has_synthetic_call_id = tail.iter().any(|msg| {
        msg.get("tool_call_id")
            .and_then(Value::as_str)
            .is_some_and(is_synthetic_call_id)
            || msg
                .get("tool_calls")
                .and_then(Value::as_array)
                .is_some_and(|calls| {
                    calls.iter().any(|call| {
                        call.get("id")
                            .and_then(Value::as_str)
                            .is_some_and(is_synthetic_call_id)
                    })
                })
    });
    let has_real_tool_call = tail.iter().any(|msg| {
        msg.get("tool_call_id")
            .and_then(Value::as_str)
            .is_some_and(|id| !is_synthetic_call_id(id))
            || msg
                .get("tool_calls")
                .and_then(Value::as_array)
                .is_some_and(|calls| {
                    calls.iter().any(|call| {
                        call.get("id")
                            .and_then(Value::as_str)
                            .is_some_and(|id| !is_synthetic_call_id(id))
                    })
                })
    });
    let has_interrupted_note = tail.iter().any(|msg| {
        msg.get("content")
            .and_then(Value::as_str)
            .is_some_and(|text| text.contains(crate::session::UPSTREAM_INTERRUPTED_NOTE))
            || msg
                .get("reasoning_content")
                .and_then(Value::as_str)
                .is_some_and(|text| text.contains(crate::session::UPSTREAM_INTERRUPTED_NOTE))
    });
    has_synthetic_call_id || (!has_real_tool_call && has_interrupted_note)
}

fn upsert_upgraded_turn_trace(
    staged: &mut SessionState,
    prepared: Option<TurnTraceRecord>,
) -> Option<(TurnTraceRecord, usize)> {
    let mut trace_item = prepared?;
    if let Some(pos) = staged
        .turn_trace_history
        .iter()
        .position(|item| item.turn_id == trace_item.turn_id)
    {
        let prev = &staged.turn_trace_history[pos];
        if trace_item.event_id.is_none() {
            trace_item.event_id.clone_from(&prev.event_id);
        }
        if trace_item.event_type.is_none() {
            trace_item.event_type.clone_from(&prev.event_type);
        }
        if trace_item.event_version.is_none() {
            trace_item.event_version.clone_from(&prev.event_version);
        }
        if trace_item.sequence.is_none() {
            trace_item.sequence = prev.sequence;
        }
        if trace_item.emitted_at_ms.is_none() {
            trace_item.emitted_at_ms = prev.emitted_at_ms;
        }
        staged.turn_trace_history[pos] = trace_item.clone();
        Some((trace_item, pos))
    } else {
        staged.turn_trace_history.push(trace_item.clone());
        let pos = staged.turn_trace_history.len().saturating_sub(1);
        Some((trace_item, pos))
    }
}

fn update_trailing_cancelled_history_node_in_place(
    staged: &mut SessionState,
    turn_id: &str,
) -> bool {
    let Some(last_node) = staged.history_nodes.last_mut() else {
        return false;
    };
    if last_node.turn_id.as_deref() != Some(turn_id)
        || last_node.kind != HistoryNodeKind::TurnCancelled
    {
        return false;
    }
    last_node.summary.clone_from(&staged.summary);
    last_node.title.clone_from(&staged.title);
    last_node.history.clone_from(&staged.history);
    last_node
        .provider_native_transcript
        .clone_from(&staged.provider_native_transcript);
    last_node
        .turn_trace_history
        .clone_from(&staged.turn_trace_history);
    last_node.turn_trace_refs = Some(
        staged
            .turn_trace_history
            .iter()
            .map(|t| crate::session::TurnTraceRef {
                turn_id: t.turn_id.clone(),
                updated_at_ms: t.updated_at,
                version: None,
            })
            .collect(),
    );
    last_node.turn_count = staged.turn_count;
    last_node
        .last_referenced_file
        .clone_from(&staged.last_referenced_file);
    last_node.event_seq_range = None;
    true
}

/// 从 native transcript 的 user 消息中提取归一化文本，兼容纯字符串与多模态内容数组。
fn extract_transcript_user_text(msg: &Value) -> String {
    match msg.get("content") {
        Some(Value::String(text)) => text.trim().to_string(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| {
                part.get("text")
                    .and_then(Value::as_str)
                    .or_else(|| part.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

#[cfg(test)]
mod phase1_materialize_tests {
    use super::*;
    use pony_protocol::turn_event::{SerializedToolCall, TurnEvent};

    #[test]
    fn materialize_ignores_intermediate_tool_call_and_interrupted_assistant_messages() {
        let events = vec![
            (0, "t1".to_string(), TurnEvent::UserMessage {
                turn_id: "t1".into(), text: "check file".into(), attachments: Vec::new(), role: None,
                display_text: None,
            }),
            (1, "t1".to_string(), TurnEvent::AssistantMessage {
                turn_id: "t1".into(), step: 0, text: "let me inspect".into(), reasoning_content: None,
                usage: None, chunk_missing: None,
                tool_calls: vec![SerializedToolCall {
                    call_id: "c1".into(), name: "read_file".into(), arguments: "{}".into(),
                }],
                interrupted: None, protocol_replay_state: None,
            }),
            (2, "t1".to_string(), TurnEvent::AssistantMessage {
                turn_id: "t1".into(), step: 1, text: "partial".into(), reasoning_content: None,
                usage: None, chunk_missing: None, tool_calls: Vec::new(),
                interrupted: Some(true), protocol_replay_state: None,
            }),
        ];
        let (user, assistant) = materialize_turn_messages(&events, 0, Some("t1")).expect("matched");
        assert_eq!(user.as_deref(), Some("check file"));
        assert!(assistant.is_none(), "intermediate/interrupted assistant messages must not override final answer");
    }

    #[test]
    fn r8_display_text_materialization_is_last_non_empty_wins() {
        let events = vec![
            (0, "t1".to_string(), TurnEvent::UserMessage {
                turn_id: "t1".into(), text: "first".into(), attachments: Vec::new(), role: None,
                display_text: Some("old".into()),
            }),
            (1, "t1".to_string(), TurnEvent::UserMessage {
                turn_id: "t1".into(), text: "second".into(), attachments: Vec::new(), role: None,
                display_text: None,
            }),
            (2, "t1".to_string(), TurnEvent::UserMessage {
                turn_id: "t1".into(), text: "third".into(), attachments: Vec::new(), role: None,
                display_text: Some("new".into()),
            }),
        ];
        assert_eq!(materialize_turn_display_text(&events, 0, Some("t1")).as_deref(), Some("new"));
        assert_eq!(materialize_turn_display_text(&events[..2], 0, Some("t1")).as_deref(), Some("old"));
        let (user, _) = materialize_turn_messages(&events, 0, Some("t1")).expect("matched");
        assert_eq!(user.as_deref(), Some("third"));
    }

    #[test]
    fn upgrade_trailing_interrupted_turn_sqlite_reload_idempotent_and_no_dup_node() {
        use crate::session::backend::SeparateTraceTableMode;
        use crate::sqlite_session::SqliteSessionBackend;

        let dir = std::env::temp_dir().join(format!(
            "pony-storage-upgrade-sqlite-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let db_path = dir.join("sessions.db");
        let sid = "sess-upgrade-sqlite";

        let real_transcript = vec![
            serde_json::json!({"role": "user", "content": "继续"}),
            serde_json::json!({
                "role": "assistant",
                "content": "",
                "tool_calls": [{
                    "id": "call_real_sqlite_1",
                    "type": "function",
                    "function": {"name": "Run", "arguments": "{\"cmd\":\"pytest\"}"}
                }]
            }),
            serde_json::json!({
                "role": "tool",
                "tool_call_id": "call_real_sqlite_1",
                "content": "SQLITE_REAL_HOP_OUTPUT"
            }),
            serde_json::json!({
                "role": "assistant",
                "content": crate::session::UPSTREAM_INTERRUPTED_NOTE
            }),
        ];

        {
            let backend = Box::new(SqliteSessionBackend::new_with_trace_mode(
                db_path.clone(),
                SeparateTraceTableMode::WriteSeparate,
            ));
            let mut store = SessionStore::with_backend(backend);
            // Turn 11
            let _ = store.append_turn_with_kind_and_trace_fallible(
                Some(sid),
                "继续",
                "Turn 11 完成",
                Some(vec![
                    serde_json::json!({"role": "user", "content": "继续"}),
                    serde_json::json!({"role": "assistant", "content": "Turn 11 完成"}),
                ]),
                Vec::new(),
                None,
                Some("turn-11"),
                None,
            );
            // Turn 12 synthetic interrupted closeout
            let _ = store.append_turn_with_kind_and_trace_fallible(
                Some(sid),
                "继续",
                "[中断轮次检查点] 合成摘要",
                Some(vec![
                    serde_json::json!({"role": "user", "content": "继续"}),
                    serde_json::json!({
                        "role": "assistant",
                        "content": "",
                        "tool_calls": [{
                            "id": "interrupted_step_0",
                            "type": "function",
                            "function": {"name": "Run", "arguments": "{}"}
                        }]
                    }),
                    serde_json::json!({
                        "role": "tool",
                        "tool_call_id": "interrupted_step_0",
                        "content": "SYNTHETIC_SUMMARY"
                    }),
                    serde_json::json!({
                        "role": "assistant",
                        "content": crate::session::UPSTREAM_INTERRUPTED_NOTE
                    }),
                ]),
                Vec::new(),
                Some(HistoryMessageKind::Cancelled),
                Some("turn-12"),
                None,
            );

            // First upgrade succeeds and updates the existing Turn 12 HistoryNode in place
            let upgraded = store.upgrade_trailing_interrupted_turn_with_trace(
                Some(sid),
                "turn-12",
                "继续",
                "真实 worker 检查点文本",
                real_transcript.clone(),
                None,
            );
            assert!(upgraded, "首次原地升级应成功");
            let turn12_nodes = store
                .sessions
                .get(sid)
                .expect("session exists")
                .history_nodes
                .iter()
                .filter(|n| n.turn_id.as_deref() == Some("turn-12"))
                .count();
            assert_eq!(turn12_nodes, 1, "原地升级不得为同一 turn_id 新增第二个 HistoryNode");

            // Second upgrade is idempotent no-op (must NOT duplicate real_transcript)
            let upgraded_again = store.upgrade_trailing_interrupted_turn_with_trace(
                Some(sid),
                "turn-12",
                "继续",
                "真实 worker 检查点文本",
                real_transcript.clone(),
                None,
            );
            assert!(!upgraded_again, "重复升级必须幂等返回 false，禁止重复追加 transcript");
        }

        // Reload from SQLite and verify persistence parity
        {
            let backend = Box::new(SqliteSessionBackend::new_with_trace_mode(
                db_path,
                SeparateTraceTableMode::WriteSeparate,
            ));
            let store = SessionStore::with_backend(backend);
            let session = store.sessions.get(sid).expect("reloaded session exists");
            assert_eq!(session.history.len(), 4);
            assert_eq!(session.history[3].content, "真实 worker 检查点文本");
            let serialized = serde_json::to_string(&session.provider_native_transcript)
                .expect("serialize reloaded transcript");
            assert!(serialized.contains("Turn 11 完成"), "不得丢失 Turn 11: {serialized}");
            assert!(serialized.contains("SQLITE_REAL_HOP_OUTPUT"), "重启后应保留升级后的真实 hop: {serialized}");
            assert!(!serialized.contains("interrupted_step_"), "旧合成片段应已被替换: {serialized}");
            assert_eq!(
                serialized.matches("call_real_sqlite_1").count(),
                2,
                "call_id 只应在 tool_calls 与 tool 结果各出现 1 次（不得重复追加）: {serialized}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn upgrade_trailing_interrupted_turn_preserves_prior_synthetic_same_text_and_handles_multimodal() {
        // Case A: Turn 11 is synthetic cancelled "继续"; Turn 12 is 0-step cancelled "继续" (transcript=None).
        // Upgrading Turn 12 must NOT truncate Turn 11.
        let mut store = SessionStore::new();
        let sid_a = "sess-same-text-prior-synthetic";
        let _ = store.append_turn_with_kind_and_trace_fallible(
            Some(sid_a),
            "继续",
            "Turn 11 合成检查点",
            Some(vec![
                serde_json::json!({"role": "user", "content": "继续"}),
                serde_json::json!({
                    "role": "assistant",
                    "content": crate::session::UPSTREAM_INTERRUPTED_NOTE
                }),
            ]),
            Vec::new(),
            Some(HistoryMessageKind::Cancelled),
            Some("turn-11"),
            None,
        );
        let _ = store.append_turn_with_kind_and_trace_fallible(
            Some(sid_a),
            "继续",
            "Turn 12 0-step 检查点",
            None,
            Vec::new(),
            Some(HistoryMessageKind::Cancelled),
            Some("turn-12"),
            None,
        );
        let upgraded_a = store.upgrade_trailing_interrupted_turn_with_trace(
            Some(sid_a),
            "turn-12",
            "继续",
            "Turn 12 真实文本",
            vec![
                serde_json::json!({"role": "user", "content": "继续"}),
                serde_json::json!({"role": "assistant", "content": "Turn 12 真实结果"}),
            ],
            None,
        );
        assert!(upgraded_a);
        let user_count_a = store.sessions[sid_a]
            .provider_native_transcript
            .iter()
            .filter(|m| m.get("role").and_then(Value::as_str) == Some("user"))
            .count();
        assert_eq!(user_count_a, 2, "不得误截 Turn 11 的同名合成中断 transcript");

        // Case B: Multimodal user content array in synthetic Turn 12 is matched and replaced cleanly.
        let sid_b = "sess-multimodal-upgrade";
        let _ = store.append_turn_with_kind_and_trace_fallible(
            Some(sid_b),
            "继续",
            "合成检查点",
            Some(vec![
                serde_json::json!({
                    "role": "user",
                    "content": [
                        {"type": "text", "text": "继续"},
                        {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}
                    ]
                }),
                serde_json::json!({
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": "interrupted_step_0",
                        "type": "function",
                        "function": {"name": "Run", "arguments": "{}"}
                    }]
                }),
                serde_json::json!({
                    "role": "tool",
                    "tool_call_id": "interrupted_step_0",
                    "content": "SYNTH_MM"
                }),
            ]),
            Vec::new(),
            Some(HistoryMessageKind::Cancelled),
            Some("turn-mm"),
            None,
        );
        let upgraded_b = store.upgrade_trailing_interrupted_turn_with_trace(
            Some(sid_b),
            "turn-mm",
            "继续",
            "真实多模态升级",
            vec![
                serde_json::json!({"role": "user", "content": "继续"}),
                serde_json::json!({"role": "assistant", "content": "REAL_MM_OK"}),
            ],
            None,
        );
        assert!(upgraded_b);
        let serialized_b = serde_json::to_string(&store.sessions[sid_b].provider_native_transcript)
            .expect("serialize multimodal");
        assert!(serialized_b.contains("REAL_MM_OK"));
        assert!(!serialized_b.contains("interrupted_step_"), "多模态旧合成片段应被替换: {serialized_b}");
    }
}
