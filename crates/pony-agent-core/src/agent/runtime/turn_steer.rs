//! 运行中轮内插队（mid-turn steer）辅助逻辑。
//! 独立成模块以保持 `turn_stream.rs` 行数与嵌套深度符合门禁基线。

use pony_protocol::provider_types::{ProviderMessage, ProviderRequest, ProviderRole};
use pony_protocol::tool_contract::ToolResult;
use pony_tools::execution_control::ExecutionControlRegistry;
use serde_json::{json, Value};

/// 将轮内插队消息合并进首跳 `ProviderRequest`（同时保证 Anthropic/OpenAI/Responses 角色交替合法，
/// 绝不产生连续两条 `role: "user"`）。
pub(super) fn apply_steers_to_provider_request(req: &mut ProviderRequest, steers: &[String]) {
    if steers.is_empty() {
        return;
    }
    let joined = steers.join("\n");
    let suffix = format!("\n\n[用户补充/新指令]\n{joined}");

    if let Some(last_user) = req
        .input
        .iter_mut()
        .rev()
        .find(|m| matches!(m.role, ProviderRole::User))
    {
        last_user.content.push_str(&suffix);
    } else {
        req.input.push(ProviderMessage::user(format!(
            "[用户补充/新指令]\n{joined}"
        )));
    }

    if let Some(last_native_user) = req
        .native_messages
        .iter_mut()
        .rev()
        .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))
    {
        match last_native_user.get_mut("content") {
            Some(Value::String(s)) => s.push_str(&suffix),
            Some(Value::Array(arr)) => {
                arr.push(json!({ "type": "text", "text": format!("[用户补充/新指令]\n{joined}") }));
            }
            _ => {}
        }
    }
}

/// 将轮内插队消息附着到工具结果尾部：若原 `output` 为合法 JSON 对象，则在 JSON 内部注入
/// `midTurnUserSteer` 与 `summary.text` 以保持 JSON 合法性；否则按纯文本追加。
pub(super) fn append_steers_to_tool_results(results: &mut [ToolResult], steers: &[String]) {
    if steers.is_empty() {
        return;
    }
    let joined = steers.join("\n");
    let directive = format!(
        "[用户运行中发来新消息 / Mid-turn Steer]\n{joined}\n[指示] 请立即结合上述用户新消息决定后续行动：若为补充信息，请吸收并继续；若为更改方向，请立即转向并在存在冲突的后台作业时调用 `job_kill` 终止。"
    );
    let Some(last) = results.last_mut() else {
        return;
    };
    if let Ok(Value::Object(mut map)) = serde_json::from_str::<Value>(&last.output) {
        map.insert("midTurnUserSteer".to_string(), Value::String(joined));
        if let Some(Value::Object(summary)) = map.get_mut("summary") {
            if let Some(Value::String(text)) = summary.get_mut("text") {
                text.push_str("\n\n");
                text.push_str(&directive);
            } else {
                summary.insert("text".to_string(), Value::String(directive.clone()));
            }
        } else {
            map.insert("summary".to_string(), json!({ "text": directive }));
        }
        if let Ok(serialized) = serde_json::to_string(&Value::Object(map)) {
            last.output = serialized;
            return;
        }
    }
    last.output.push_str("\n\n");
    last.output.push_str(&directive);
}

/// 将消费到的 steer 消息记录到本轮持久化展示消息与 checkpoint，确保刷新/重开与下一轮上下文均不丢失。
pub(super) fn record_persisted_steers(
    persisted_display: &mut String,
    control: &ExecutionControlRegistry,
    turn_id: &str,
    steers: &[String],
) {
    if steers.is_empty() {
        return;
    }
    let joined = steers.join("\n");
    persisted_display.push_str("\n\n[用户补充]\n");
    persisted_display.push_str(&joined);
    control.set_turn_user_message(turn_id, persisted_display.clone());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_steers_merges_into_last_native_user_without_consecutive_user_roles() {
        let mut req = ProviderRequest {
            model: "claude-sonnet".to_string(),
            input: vec![ProviderMessage::user("原始问题")],
            images: Vec::new(),
            native_messages: vec![
                json!({"role": "user", "content": "第一轮"}),
                json!({"role": "assistant", "content": "收到"}),
                json!({"role": "user", "content": "原始问题"}),
            ],
            observation: pony_protocol::provider_types::ProviderRequestObservation::default(),
            temperature: 0.0,
            max_output_tokens: 1024,
        };
        apply_steers_to_provider_request(&mut req, &["顺便补一条约束".to_string()]);
        assert_eq!(req.native_messages.len(), 3, "不得产生连续两个 user 消息");
        assert!(req.native_messages[2]["content"].as_str().unwrap().contains("顺便补一条约束"));
        assert!(req.input[0].content.contains("顺便补一条约束"));
    }

    #[test]
    fn append_steers_preserves_valid_json_in_tool_result_output() {
        let mut results = vec![ToolResult {
            tool_name: "workspace_run_command".to_string(),
            status: "ok".to_string(),
            output: json!({"ok": true, "promoted": true, "jobId": "job-1", "summary": {"text": "已转后台"}}).to_string(),
            duration_ms: 80,
        }];
        append_steers_to_tool_results(&mut results, &["不用跑了直接改配置".to_string()]);
        let parsed: Value = serde_json::from_str(&results[0].output).expect("output 必须保持合法 JSON");
        assert_eq!(parsed["midTurnUserSteer"], json!("不用跑了直接改配置"));
        assert!(parsed["summary"]["text"].as_str().unwrap().contains("不用跑了直接改配置"));
    }
}
