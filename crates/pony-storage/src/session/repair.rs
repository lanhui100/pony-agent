//! Phase 2：中断轮次自愈闭合器（对齐 DSH `interruptedTurnClosers`）。
//!
//! 唯一真源：会话事件流（`TurnEvent`）。
//! 当进程在轮次中途突然终止时，事件日志尾部可能停留在一个未收到 `TurnEnd` 的打开轮次。
//! 本模块提供纯函数、幂等、可同时用于：
//! - **写打开/续跑**：把返回的闭合事件真实追加落盘（持久化真源）；
//! - **只读观察**：在内存中拼接虚拟闭合事件，不修改磁盘。
//!
//! 闭合规则（与 DSH `packages/session/session/src/repair.ts` 严格对齐）：
//! 1. 已派发（存在 `ToolCall`）但无 `ToolResult` 的 `(step, call_id)`
//!    → 补写 `ToolResult { recovery_code: Some(ToolOutcomeUnknown), status: Some("error"), .. }`
//! 2. 助手已宣告（存在于 `AssistantMessage.tool_calls`）但既未派发也未返回的 `(step, call_id)`
//!    → 补写 `ToolResult { recovery_code: Some(ToolNotStarted), status: Some("error"), .. }`
//! 3. 最后一个打开的 `step` 若未见 `StepEnd`
//!    → 补写 `StepEnd { turn_id, step }`
//! 4. 补写合成 `TurnEnd { turn_id, reason: TurnEndReason::Interrupted, .. }`
//!
//! 幂等性：对已闭合（含已运行过一次本函数）的事件流再次调用必然返回空 `Vec`。
//! 压缩边界：`HistorySquash { base_seq, .. }` 之前的未闭合轮次被视为已压缩丢弃，不再补写或复活。

use std::collections::{BTreeMap, HashSet};

use pony_protocol::turn_event::{ToolRecoveryCode, TurnEndReason, TurnEvent};

type CallKey = (u32, String);

#[derive(Default)]
struct OpenTurnState {
    turn_id: String,
    /// 该轮次最新事件的序号（供 `HistorySquash { base_seq }` 裁剪判定）。
    last_seq: u64,
    /// 当前活跃 step（来自最新 `StepStart` / `AssistantMessage` / `ToolCall`）。
    last_step: u32,
    /// 是否存在尚未配对 `StepEnd` 的 `StepStart`。
    step_open: bool,
    /// 已在 `AssistantMessage.tool_calls` 中宣告的 `(step, call_id, name)`（保持出现顺序）。
    declared_calls: Vec<(u32, String, String)>,
    declared_keys: HashSet<CallKey>,
    /// 已派发 `ToolCall` 的 `(step, call_id, name)`（保持出现顺序）。
    dispatched_calls: Vec<(u32, String, String)>,
    dispatched_keys: HashSet<CallKey>,
    /// 已有 `ToolResult` 的 `(step, call_id)` 集合。
    completed_keys: HashSet<CallKey>,
    /// 是否已见过实质内容或执行活动（非空用户输入/附件、步骤、助手输出或工具事件）。
    has_activity: bool,
    /// 是否已见过 `TurnEnd`。
    ended: bool,
}

impl OpenTurnState {
    fn new(turn_id: String, seq: u64) -> Self {
        Self {
            turn_id,
            last_seq: seq,
            ..Self::default()
        }
    }

    fn note_seq(&mut self, seq: u64) {
        if seq >= self.last_seq {
            self.last_seq = seq;
        }
    }

    fn note_step(&mut self, step: u32) {
        if step >= self.last_step {
            self.last_step = step;
        }
    }

    fn close_events(&self) -> Vec<TurnEvent> {
        if self.ended || !self.has_activity {
            return Vec::new();
        }
        let mut closers = Vec::new();
        let mut closed_keys: HashSet<CallKey> = self.completed_keys.clone();

        // 1. 已派发但未返回的调用 → TOOL_OUTCOME_UNKNOWN
        for (step, call_id, name) in &self.dispatched_calls {
            let key = (*step, call_id.clone());
            if closed_keys.contains(&key) {
                continue;
            }
            closed_keys.insert(key);
            closers.push(TurnEvent::ToolResult {
                turn_id: self.turn_id.clone(),
                step: *step,
                call_id: call_id.clone(),
                result: None,
                error: Some(format!(
                    "Tool '{name}' outcome unknown: process interrupted before result was persisted"
                )),
                status: Some("error".to_string()),
                duration_ms: None,
                artifacts: None,
                capability_invocation: None,
                parent_activity_id: None,
                recovery_code: Some(ToolRecoveryCode::ToolOutcomeUnknown),
            });
        }

        // 2. 已宣告但从未派发的调用 → TOOL_NOT_STARTED
        for (step, call_id, name) in &self.declared_calls {
            let key = (*step, call_id.clone());
            if self.dispatched_keys.contains(&key) || closed_keys.contains(&key) {
                continue;
            }
            closed_keys.insert(key);
            closers.push(TurnEvent::ToolResult {
                turn_id: self.turn_id.clone(),
                step: *step,
                call_id: call_id.clone(),
                result: None,
                error: Some(format!(
                    "Tool '{name}' was not started: process interrupted before dispatch"
                )),
                status: Some("error".to_string()),
                duration_ms: None,
                artifacts: None,
                capability_invocation: None,
                parent_activity_id: None,
                recovery_code: Some(ToolRecoveryCode::ToolNotStarted),
            });
        }

        // 3. 若当前 step 仍打开，补写 StepEnd
        if self.step_open {
            closers.push(TurnEvent::StepEnd {
                turn_id: self.turn_id.clone(),
                step: self.last_step,
            });
        }

        // 4. 补写合成 TurnEnd(Interrupted)
        closers.push(TurnEvent::TurnEnd {
            turn_id: self.turn_id.clone(),
            reason: TurnEndReason::Interrupted,
            turn_duration_ms: None,
            error: Some("process_interrupted".to_string()),
            stop_reason: Some("watchdog".to_string()),
            failure_code: None,
        });

        closers
    }
}

/// 序号感知版本：扫描 `(seq, event)` 序列，返回所有未被 `HistorySquash` 压缩且未闭合的轮次闭合事件。
pub fn interrupted_turn_closers_with_seqs(events: &[(u64, &TurnEvent)]) -> Vec<TurnEvent> {
    let mut order: Vec<String> = Vec::new();
    let mut states: BTreeMap<String, OpenTurnState> = BTreeMap::new();

    for &(seq, event) in events {
        // 压缩事件：丢弃 `last_seq <= base_seq` 的所有打开轮次，绝不复活已压缩的历史。
        if let TurnEvent::HistorySquash { base_seq, .. } = event {
            states.retain(|_, state| state.ended || state.last_seq > *base_seq);
            order.retain(|tid| states.contains_key(tid));
            continue;
        }
        let Some(turn_id) = event.turn_id() else {
            continue;
        };
        if turn_id.is_empty() {
            continue;
        }
        if !states.contains_key(turn_id) {
            order.push(turn_id.to_string());
            states.insert(
                turn_id.to_string(),
                OpenTurnState::new(turn_id.to_string(), seq),
            );
        }
        let state = states.get_mut(turn_id).expect("inserted above");
        state.note_seq(seq);
        match event {
            TurnEvent::UserMessage {
                text, attachments, ..
            } => {
                if !text.trim().is_empty() || !attachments.is_empty() {
                    state.has_activity = true;
                }
            }
            TurnEvent::StepStart { step, .. } => {
                state.has_activity = true;
                state.note_step(*step);
                state.step_open = true;
            }
            TurnEvent::AssistantChunk { .. } => {
                state.has_activity = true;
            }
            TurnEvent::StepEnd { step, .. } => {
                if *step >= state.last_step {
                    state.last_step = *step;
                    state.step_open = false;
                }
            }
            TurnEvent::AssistantMessage {
                step, tool_calls, ..
            } => {
                state.has_activity = true;
                state.note_step(*step);
                for call in tool_calls {
                    let key = (*step, call.call_id.clone());
                    if !call.call_id.is_empty() && state.declared_keys.insert(key) {
                        state
                            .declared_calls
                            .push((*step, call.call_id.clone(), call.name.clone()));
                    }
                }
            }
            TurnEvent::ToolCall {
                step,
                call_id,
                name,
                parent_activity_id,
                ..
            } => {
                // ACP 子活动不作为顶层悬空工具调用参与闭合。
                if parent_activity_id.is_some() {
                    continue;
                }
                state.has_activity = true;
                state.note_step(*step);
                let key = (*step, call_id.clone());
                if !call_id.is_empty() && state.dispatched_keys.insert(key) {
                    state
                        .dispatched_calls
                        .push((*step, call_id.clone(), name.clone()));
                }
            }
            TurnEvent::ToolResult { step, call_id, .. } => {
                state.has_activity = true;
                if !call_id.is_empty() {
                    state.completed_keys.insert((*step, call_id.clone()));
                }
            }
            TurnEvent::TurnEnd { .. } => {
                state.ended = true;
                state.step_open = false;
            }
            _ => {}
        }
    }

    let mut out = Vec::new();
    for turn_id in order {
        if let Some(state) = states.get(&turn_id) {
            if !state.ended {
                out.extend(state.close_events());
            }
        }
    }
    out
}

/// 扫描无序号事件流，返回所有未闭合轮次所需的合成闭合事件（按 turn 首次出现顺序）。
///
/// 对已完整闭合的事件流返回空 `Vec`（完全幂等）。
pub fn interrupted_turn_closers(events: &[TurnEvent]) -> Vec<TurnEvent> {
    let indexed: Vec<(u64, &TurnEvent)> = events
        .iter()
        .enumerate()
        .map(|(i, e)| (u64::try_from(i).unwrap_or(u64::MAX), e))
        .collect();
    interrupted_turn_closers_with_seqs(&indexed)
}

/// 只读虚拟闭合：复制事件流并在尾部追加内存中合成的闭合事件（不落盘）。
///
/// 保持输入元组的 `.1` 标签（SQLite 读取端传入的是 `branch_id`，不得覆写为 `turn_id`）。
pub fn with_virtual_closures(
    events: &[(u64, String, TurnEvent)],
) -> Vec<(u64, String, TurnEvent)> {
    let indexed: Vec<(u64, &TurnEvent)> = events.iter().map(|(seq, _, e)| (*seq, e)).collect();
    let closers = interrupted_turn_closers_with_seqs(&indexed);
    if closers.is_empty() {
        return events.to_vec();
    }
    let mut branch_by_turn: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
    for (_, tag, event) in events {
        if let Some(tid) = event.turn_id() {
            if !tag.is_empty() {
                branch_by_turn.entry(tid).or_insert(tag.as_str());
            }
        }
    }
    let mut result = events.to_vec();
    let mut next_seq = events
        .iter()
        .map(|(seq, _, _)| *seq)
        .max()
        .map_or(0, |s| s.saturating_add(1));
    for event in closers {
        let tag = event
            .turn_id()
            .and_then(|tid| branch_by_turn.get(tid).copied())
            .unwrap_or("")
            .to_string();
        result.push((next_seq, tag, event));
        next_seq = next_seq.saturating_add(1);
    }
    result
}

/// 返回带序号事件流中未闭合（且未被 `HistorySquash` 压缩）轮次的 `turn_id` 列表。
pub fn open_turn_ids_with_seqs(events: &[(u64, String, TurnEvent)]) -> Vec<String> {
    let indexed: Vec<(u64, &TurnEvent)> = events.iter().map(|(seq, _, e)| (*seq, e)).collect();
    let mut ids = Vec::new();
    let mut seen = HashSet::new();
    for closer in interrupted_turn_closers_with_seqs(&indexed) {
        if let TurnEvent::TurnEnd { turn_id, .. } = closer {
            if seen.insert(turn_id.clone()) {
                ids.push(turn_id);
            }
        }
    }
    ids
}

/// 返回未闭合轮次的 `turn_id` 列表（按首次出现顺序）。
pub fn open_turn_ids(events: &[TurnEvent]) -> Vec<String> {
    let mut ids = Vec::new();
    let mut seen = HashSet::new();
    for closer in interrupted_turn_closers(events) {
        if let TurnEvent::TurnEnd { turn_id, .. } = closer {
            if seen.insert(turn_id.clone()) {
                ids.push(turn_id);
            }
        }
    }
    ids
}

#[cfg(test)]
mod tests {
    use super::*;
    use pony_protocol::turn_event::SerializedToolCall;

    #[test]
    fn closes_dispatched_as_unknown_and_declared_as_not_started_and_is_idempotent() {
        let events = vec![
            TurnEvent::TurnStart {
                turn_id: "t1".into(),
            },
            TurnEvent::UserMessage {
                turn_id: "t1".into(),
                text: "run tools".into(),
                attachments: Vec::new(),
                role: None,
                display_text: None,
            },
            TurnEvent::StepStart {
                turn_id: "t1".into(),
                step: 0,
                first_token_latency_ms: None,
            },
            TurnEvent::AssistantMessage {
                turn_id: "t1".into(),
                step: 0,
                text: "calling two tools".into(),
                reasoning_content: None,
                usage: None,
                chunk_missing: None,
                tool_calls: vec![
                    SerializedToolCall {
                        call_id: "c1".into(),
                        name: "bash".into(),
                        arguments: "{}".into(),
                    },
                    SerializedToolCall {
                        call_id: "c2".into(),
                        name: "write_file".into(),
                        arguments: "{}".into(),
                    },
                ],
                interrupted: None,
                protocol_replay_state: None,
            },
            TurnEvent::ToolCall {
                turn_id: "t1".into(),
                step: 0,
                call_id: "c1".into(),
                name: "bash".into(),
                arguments: "{}".into(),
                started_at_ms: Some(100),
                description: None,
                parent_activity_id: None,
            },
        ];

        let closers = interrupted_turn_closers(&events);
        assert_eq!(closers.len(), 4);
        assert!(matches!(
            &closers[0],
            TurnEvent::ToolResult {
                call_id,
                recovery_code: Some(ToolRecoveryCode::ToolOutcomeUnknown),
                status: Some(s),
                ..
            } if call_id == "c1" && s == "error"
        ));
        assert!(matches!(
            &closers[1],
            TurnEvent::ToolResult {
                call_id,
                recovery_code: Some(ToolRecoveryCode::ToolNotStarted),
                status: Some(s),
                ..
            } if call_id == "c2" && s == "error"
        ));
        assert!(matches!(
            &closers[2],
            TurnEvent::StepEnd { turn_id, step: 0 } if turn_id == "t1"
        ));
        assert!(matches!(
            &closers[3],
            TurnEvent::TurnEnd {
                turn_id,
                reason: TurnEndReason::Interrupted,
                ..
            } if turn_id == "t1"
        ));

        let mut closed = events;
        closed.extend(closers);
        assert!(interrupted_turn_closers(&closed).is_empty());
    }

    #[test]
    fn duplicate_call_id_across_steps_still_closes_later_unanswered_call() {
        let events = vec![
            TurnEvent::ToolCall {
                turn_id: "t1".into(),
                step: 0,
                call_id: "call_0".into(),
                name: "bash".into(),
                arguments: "{}".into(),
                started_at_ms: Some(1),
                description: None,
                parent_activity_id: None,
            },
            TurnEvent::ToolResult {
                turn_id: "t1".into(),
                step: 0,
                call_id: "call_0".into(),
                result: Some("ok".into()),
                error: None,
                status: Some("ok".into()),
                duration_ms: Some(5),
                artifacts: None,
                capability_invocation: None,
                parent_activity_id: None,
                recovery_code: None,
            },
            TurnEvent::ToolCall {
                turn_id: "t1".into(),
                step: 1,
                call_id: "call_0".into(),
                name: "bash".into(),
                arguments: "{}".into(),
                started_at_ms: Some(2),
                description: None,
                parent_activity_id: None,
            },
        ];
        let closers = interrupted_turn_closers(&events);
        assert_eq!(closers.len(), 2);
        assert!(matches!(
            &closers[0],
            TurnEvent::ToolResult {
                step: 1,
                call_id,
                recovery_code: Some(ToolRecoveryCode::ToolOutcomeUnknown),
                ..
            } if call_id == "call_0"
        ));
    }

    #[test]
    fn history_squash_drops_prior_open_turns() {
        let e1 = TurnEvent::UserMessage {
            turn_id: "t1".into(),
            text: "old".into(),
            attachments: Vec::new(),
            role: None,
            display_text: None,
        };
        let squash = TurnEvent::HistorySquash {
            base_seq: 5,
            summary_message: "summary".into(),
        };
        let e2 = TurnEvent::UserMessage {
            turn_id: "t2".into(),
            text: "new".into(),
            attachments: Vec::new(),
            role: None,
            display_text: None,
        };
        let closers = interrupted_turn_closers_with_seqs(&[(1, &e1), (6, &squash), (7, &e2)]);
        assert_eq!(closers.len(), 1);
        assert!(matches!(
            &closers[0],
            TurnEvent::TurnEnd { turn_id, .. } if turn_id == "t2"
        ));
    }

    #[test]
    fn completed_turn_and_acp_sub_activities_produce_no_spurious_closers() {
        let events = vec![
            TurnEvent::TurnStart {
                turn_id: "t1".into(),
            },
            TurnEvent::ToolCall {
                turn_id: "t1".into(),
                step: 0,
                call_id: "acp_child".into(),
                name: "read".into(),
                arguments: "{}".into(),
                started_at_ms: None,
                description: None,
                parent_activity_id: Some("parent_call".into()),
            },
            TurnEvent::TurnEnd {
                turn_id: "t1".into(),
                reason: TurnEndReason::Completed,
                turn_duration_ms: Some(10),
                error: None,
                stop_reason: None,
                failure_code: None,
            },
        ];
        assert!(interrupted_turn_closers(&events).is_empty());
    }

    #[test]
    fn with_virtual_closures_preserves_per_turn_branch_tag_across_forks() {
        let events = vec![
            (
                1,
                "fork-a".to_string(),
                TurnEvent::UserMessage {
                    turn_id: "t-fork".into(),
                    text: "fork prompt".into(),
                    attachments: Vec::new(),
                    role: None,
                    display_text: None,
                },
            ),
            (
                2,
                "main".to_string(),
                TurnEvent::UserMessage {
                    turn_id: "t-main".into(),
                    text: "main prompt".into(),
                    attachments: Vec::new(),
                    role: None,
                    display_text: None,
                },
            ),
        ];
        let closed = with_virtual_closures(&events);
        let fork_end = closed
            .iter()
            .find(|(_, _, e)| matches!(e, TurnEvent::TurnEnd { turn_id, .. } if turn_id == "t-fork"))
            .expect("fork closer");
        let main_end = closed
            .iter()
            .find(|(_, _, e)| matches!(e, TurnEvent::TurnEnd { turn_id, .. } if turn_id == "t-main"))
            .expect("main closer");
        assert_eq!(fork_end.1, "fork-a");
        assert_eq!(main_end.1, "main");
    }

    #[test]
    fn with_virtual_closures_assigns_monotonic_seqs_and_preserves_branch_tag() {
        let events = vec![
            (
                10,
                "branch-main".to_string(),
                TurnEvent::UserMessage {
                    turn_id: "t2".into(),
                    text: "hello".into(),
                    attachments: Vec::new(),
                    role: None,
                    display_text: None,
                },
            ),
            (
                11,
                "branch-main".to_string(),
                TurnEvent::StepStart {
                    turn_id: "t2".into(),
                    step: 0,
                    first_token_latency_ms: None,
                },
            ),
        ];
        let closed = with_virtual_closures(&events);
        assert_eq!(closed.len(), 4);
        assert_eq!(closed[2].0, 12);
        assert_eq!(closed[3].0, 13);
        assert_eq!(closed[2].1, "branch-main");
        assert_eq!(closed[3].1, "branch-main");
        assert!(matches!(closed[2].2, TurnEvent::StepEnd { step: 0, .. }));
        assert!(matches!(
            closed[3].2,
            TurnEvent::TurnEnd {
                reason: TurnEndReason::Interrupted,
                ..
            }
        ));
    }

    #[test]
    fn blank_user_message_only_open_turn_produces_no_closer() {
        let events = vec![
            TurnEvent::TurnStart {
                turn_id: "t-blank".into(),
            },
            TurnEvent::UserMessage {
                turn_id: "t-blank".into(),
                text: "   ".into(),
                attachments: Vec::new(),
                role: None,
                display_text: None,
            },
        ];
        assert!(interrupted_turn_closers(&events).is_empty());
    }
}
