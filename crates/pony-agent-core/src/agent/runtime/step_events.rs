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
}
