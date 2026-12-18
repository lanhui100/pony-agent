//! Phase 1：单步过程事件发射辅助（工具派发前落盘 `AssistantMessage`、取消中断前缀）。
//!
//! 独立成窄模块，避免拉高 `turn_stream.rs` / `turn_sync.rs` 的文件行数基线。

use crate::agent::tools::ToolCall;
use crate::agent::turn_event::{SerializedToolCall, TurnEvent};
use crate::agent::turn_flow::dispatch_event_persist;
use pony_protocol::telemetry::canonical_tool_call_id;
use serde_json::Value;

/// 将运行时工具调用列表转为可序列化事件载荷（复用 `canonical_tool_call_id`，
/// 确保与 `ToolCall`/`ToolResult` 事件中的 `activity.id` 完全对齐）。
pub(crate) fn serialize_tool_calls(calls: &[ToolCall]) -> Vec<SerializedToolCall> {
    calls
        .iter()
        .map(|call| {
            let call_id = canonical_tool_call_id(call);
            let arguments = match &call.arguments {
                Value::String(raw) => raw.clone(),
                other => serde_json::to_string(other).unwrap_or_default(),
            };
            SerializedToolCall {
                call_id,
                name: call.name.clone(),
                arguments,
            }
        })
        .collect()
}

/// 在工具派发前落盘本步 `TurnEvent::AssistantMessage`（含 `tool_calls` 与原生回放载体）。
///
/// 由 `event_buffer` 的检查点屏障立即增量 flush，确保进程在工具执行中崩溃时，
/// 事件日志已完整记录模型在本步产出的正文、思考与宣告的工具调用列表。
pub(crate) fn emit_step_assistant_message(
    session_id: Option<&str>,
    turn_id: &str,
    step: u32,
    text: &str,
    reasoning_content: Option<&str>,
    tool_calls: &[ToolCall],
    protocol_replay_state: Option<&Value>,
) {
    let serialized = serialize_tool_calls(tool_calls);
    if serialized.is_empty() && text.is_empty() && reasoning_content.is_none() {
        return;
    }
    let event = TurnEvent::AssistantMessage {
        turn_id: turn_id.to_string(),
        step,
        text: text.to_string(),
        reasoning_content: reasoning_content.map(ToString::to_string),
        usage: None,
        chunk_missing: None,
        tool_calls: serialized,
        interrupted: None,
        protocol_replay_state: protocol_replay_state.cloned(),
    };
    dispatch_event_persist(session_id.unwrap_or(""), turn_id, event, false);
}

/// 在流式生成被取消/中断时，将已送达的前缀落盘为 `interrupted: Some(true)` 的助手消息。
pub(crate) fn emit_interrupted_assistant_message(
    session_id: Option<&str>,
    turn_id: &str,
    step: u32,
    text: &str,
    reasoning_content: Option<&str>,
) {
    if text.trim().is_empty() && reasoning_content.is_none_or(|r| r.trim().is_empty()) {
        return;
    }
    let event = TurnEvent::AssistantMessage {
        turn_id: turn_id.to_string(),
        step,
        text: text.to_string(),
        reasoning_content: reasoning_content.map(ToString::to_string),
        usage: None,
        chunk_missing: None,
        tool_calls: Vec::new(),
        interrupted: Some(true),
        protocol_replay_state: None,
    };
    dispatch_event_persist(session_id.unwrap_or(""), turn_id, event, false);
}

#[cfg(test)]
mod tests {
    use super::*;
    use pony_protocol::telemetry::{DefaultTurnTelemetryBuilder, TurnTelemetryBuilder};

    #[test]
    fn serialize_tool_calls_matches_telemetry_activity_id_when_call_id_missing_or_blank() {
        let calls = vec![
            ToolCall {
                name: "fs.read_file".into(),
                arguments: serde_json::json!({"path": "a.rs"}),
                call_id: None,
                plan: None,
            },
            ToolCall {
                name: "shell.exec".into(),
                arguments: serde_json::json!({"cmd": "ls"}),
                call_id: Some("   ".into()),
                plan: None,
            },
            ToolCall {
                name: "grep".into(),
                arguments: serde_json::json!({"q": "foo"}),
                call_id: Some("call_explicit_1".into()),
                plan: None,
            },
        ];

        let serialized = serialize_tool_calls(&calls);
        assert_eq!(serialized.len(), calls.len());

        let builder = DefaultTurnTelemetryBuilder;
        for (call, ser) in calls.iter().zip(serialized.iter()) {
            let activities = builder.tool_activities_running(call);
            assert_eq!(
                ser.call_id, activities[0].id,
                "AssistantMessage.tool_calls[].call_id must match ToolCall/ToolResult activity.id"
            );
        }
        assert_eq!(serialized[0].call_id, "tool-fs-read_file");
        assert_eq!(serialized[1].call_id, "tool-shell-exec");
        assert_eq!(serialized[2].call_id, "call_explicit_1");
    }

    #[test]
    fn duplicate_same_name_missing_call_id_batch_stays_unique_through_telemetry_and_repair() {
        let mut calls = vec![
            ToolCall {
                name: "fs.read_file".into(),
                arguments: serde_json::json!({"path": "a.rs"}),
                call_id: None,
                plan: None,
            },
            ToolCall {
                name: "fs.read_file".into(),
                arguments: serde_json::json!({"path": "b.rs"}),
                call_id: Some("   ".into()),
                plan: None,
            },
        ];
        pony_protocol::telemetry::assign_missing_tool_call_ids(&mut calls);

        let serialized = serialize_tool_calls(&calls);
        assert_eq!(serialized[0].call_id, "tool-fs-read_file-1");
        assert_eq!(serialized[1].call_id, "tool-fs-read_file-2");

        let builder = DefaultTurnTelemetryBuilder;
        let act0 = builder.tool_activities_running(&calls[0]);
        let act1 = builder.tool_activities_running(&calls[1]);
        assert_eq!(act0[0].id, serialized[0].call_id);
        assert_eq!(act1[0].id, serialized[1].call_id);

        // 模拟第 1 次同名调用已完成、第 2 次尚未派发时崩溃：repair 必须为第 2 次补 ToolNotStarted。
        let events = vec![
            TurnEvent::AssistantMessage {
                turn_id: "t-dup".into(),
                step: 0,
                text: String::new(),
                reasoning_content: None,
                usage: None,
                chunk_missing: None,
                tool_calls: serialized,
                interrupted: None,
                protocol_replay_state: None,
            },
            TurnEvent::ToolCall {
                turn_id: "t-dup".into(),
                step: 0,
                call_id: act0[0].id.clone(),
                name: calls[0].name.clone(),
                arguments: "{}".into(),
                started_at_ms: Some(1),
                description: None,
                parent_activity_id: None,
            },
            TurnEvent::ToolResult {
                turn_id: "t-dup".into(),
                step: 0,
                call_id: act0[0].id.clone(),
                result: Some("ok".into()),
                error: None,
                status: Some("ok".into()),
                duration_ms: Some(1),
                artifacts: None,
                capability_invocation: None,
                parent_activity_id: None,
                recovery_code: None,
            },
        ];
        let closers = pony_storage::session::repair::interrupted_turn_closers(&events);
        assert!(closers.iter().any(|ev| matches!(
            ev,
            TurnEvent::ToolResult {
                call_id,
                recovery_code: Some(pony_protocol::turn_event::ToolRecoveryCode::ToolNotStarted),
                ..
            } if call_id == "tool-fs-read_file-2"
        )));
    }
}
