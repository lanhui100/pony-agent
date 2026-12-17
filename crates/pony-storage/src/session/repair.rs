//! Phase 2：中断轮次自愈闭合器（对齐 DSH `interruptedTurnClosers`）。
//!
//! 唯一真源：会话事件流（`TurnEvent`）。
//! 当进程在轮次中途突然终止时，事件日志尾部可能停留在一个未收到 `TurnEnd` 的打开轮次。
//! 本模块提供纯函数、幂等、可同时用于：
//! - **写打开/续跑**：把返回的闭合事件真实追加落盘（持久化真源）；
//! - **只读观察**：在内存中拼接虚拟闭合事件，不修改磁盘。
//!
//! 闭合规则（与 DSH `packages/session/session/src/repair.ts` 严格对齐）：
//! 1. 已派发（存在 `ToolCall`）但无 `ToolResult` 的 `call_id`
//!    → 补写 `ToolResult { recovery_code: Some(ToolOutcomeUnknown), status: Some("error"), .. }`
//! 2. 助手已宣告（存在于 `AssistantMessage.tool_calls`）但既未派发也未返回的 `call_id`
//!    → 补写 `ToolResult { recovery_code: Some(ToolNotStarted), status: Some("error"), .. }`
//! 3. 最后一个打开的 `step` 若未见 `StepEnd`
//!    → 补写 `StepEnd { turn_id, step }`
//! 4. 补写合成 `TurnEnd { turn_id, reason: TurnEndReason::Interrupted, .. }`
//!
//! 幂等性：对已闭合（含已运行过一次本函数）的事件流再次调用必然返回空 `Vec`。

use std::collections::{BTreeMap, HashSet};

use pony_protocol::turn_event::{TurnEndReason, TurnEvent, ToolRecoveryCode};

#[derive(Default)]
struct OpenTurnState {
    turn_id: String,
    /// 当前活跃 step（来自最新 `StepStart` / `AssistantMessage` / `ToolCall`）。
    last_step: u32,
    /// 是否存在尚未配对 `StepEnd` 的 `StepStart`。
    step_open: bool,
    /// 已在 `AssistantMessage.tool_calls` 中宣告的 `(step, call_id, name)`（保持出现顺序）。
    declared_calls: Vec<(u32, String, String)>,
    declared_ids: HashSet<String>,
    /// 已派发 `ToolCall` 的 `(step, call_id, name)`（保持出现顺序）。
    dispatched_calls: Vec<(u32, String, String)>,
    dispatched_ids: HashSet<String>,
    /// 已有 `ToolResult` 的 `call_id` 集合。
    completed_ids: HashSet<String>,
    /// 是否已见过 `TurnEnd`。
    ended: bool,
}

impl OpenTurnState {
    fn new(turn_id: String) -> Self {
        Self {
            turn_id,
            ..Self::default()
        }
    }

    fn note_step(&mut self, step: u32) {
        if step >= self.last_step {
            self.last_step = step;
        }
    }

    fn close_events(&self) -> Vec<TurnEvent> {
        if self.ended {
            return Vec::new();
        }
        let mut closers = Vec::new();
        let mut closed_ids: HashSet<&str> = self.completed_ids.iter().map(String::as_str).collect();

        // 1. 已派发但未返回的调用 → TOOL_OUTCOME_UNKNOWN
        for (step, call_id, name) in &self.dispatched_calls {
            if closed_ids.contains(call_id.as_str()) {
                continue;
            }
            closed_ids.insert(call_id.as_str());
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
            if self.dispatched_ids.contains(call_id.as_str())
                || closed_ids.contains(call_id.as_str())
            {
                continue;
            }
            closed_ids.insert(call_id.as_str());
            closers.push(TurnEvent::ToolResult {
                turn_id: self.turn_id.clone(),
                step: *step,
                call_id: call_id.as_str().to_string(),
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

/// 扫描事件流，返回所有未闭合轮次所需的合成闭合事件（按 turn 首次出现顺序）。
///
/// 对已完整闭合的事件流返回空 `Vec`（完全幂等）。
pub fn interrupted_turn_closers(events: &[TurnEvent]) -> Vec<TurnEvent> {
    let mut order: Vec<String> = Vec::new();
    let mut states: BTreeMap<String, OpenTurnState> = BTreeMap::new();

    for event in events {
        let Some(turn_id) = event.turn_id() else {
            continue;
        };
        if turn_id.is_empty() {
            continue;
        }
        if !states.contains_key(turn_id) {
            order.push(turn_id.to_string());
            states.insert(turn_id.to_string(), OpenTurnState::new(turn_id.to_string()));
        }
        let state = states.get_mut(turn_id).expect("inserted above");
        match event {
            TurnEvent::TurnStart { .. } | TurnEvent::UserMessage { .. } => {}
            TurnEvent::StepStart { step, .. } => {
                state.note_step(*step);
                state.step_open = true;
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
                state.note_step(*step);
                for call in tool_calls {
                    if !call.call_id.is_empty() && state.declared_ids.insert(call.call_id.clone()) {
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
                state.note_step(*step);
                if !call_id.is_empty() && state.dispatched_ids.insert(call_id.clone()) {
                    state
                        .dispatched_calls
                        .push((*step, call_id.clone(), name.clone()));
                }
            }
            TurnEvent::ToolResult { call_id, .. } => {
                if !call_id.is_empty() {
                    state.completed_ids.insert(call_id.clone());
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

/// 只读虚拟闭合：复制事件流并在尾部追加内存中合成的闭合事件（不落盘）。
pub fn with_virtual_closures(
    events: &[(u64, String, TurnEvent)],
) -> Vec<(u64, String, TurnEvent)> {
    let raw: Vec<TurnEvent> = events.iter().map(|(_, _, e)| e.clone()).collect();
    let closers = interrupted_turn_closers(&raw);
    if closers.is_empty() {
        return events.to_vec();
    }
    let mut result = events.to_vec();
    let mut next_seq = events.last().map(|(seq, _, _)| seq + 1).unwrap_or(0);
    for event in closers {
        let turn_id = event.turn_id().unwrap_or_default().to_string();
        result.push((next_seq, turn_id, event));
        next_seq += 1;
    }
    result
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
            // 仅 c1 已派发但未返回；c2 尚未派发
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

        // 幂等性：拼接闭合事件后再次调用必须返回空
        let mut closed = events;
        closed.extend(closers);
        assert!(interrupted_turn_closers(&closed).is_empty());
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
    fn with_virtual_closures_assigns_monotonic_seqs() {
        let events = vec![
            (
                10,
                "t2".to_string(),
                TurnEvent::UserMessage {
                    turn_id: "t2".into(),
                    text: "hello".into(),
                    attachments: Vec::new(),
                    role: None,
                },
            ),
            (
                11,
                "t2".to_string(),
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
        assert!(matches!(closed[2].2, TurnEvent::StepEnd { step: 0, .. }));
        assert!(matches!(
            closed[3].2,
            TurnEvent::TurnEnd {
                reason: TurnEndReason::Interrupted,
                ..
            }
        ));
    }
}
