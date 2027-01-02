//! 运行中轮内插队（mid-turn steer）辅助逻辑。
//! 独立成模块以保持 `turn_stream.rs` 行数与嵌套深度符合门禁基线。

use pony_protocol::provider_types::{ProviderMessage, ProviderRequest, ProviderRole};
use pony_protocol::tool_contract::ToolResult;
use pony_protocol::turn_stream_types::{TurnEventSink, TurnStreamEvent};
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
        .find(|m| pony_protocol::tool_pruner::is_real_native_user_message(m))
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

/// 将后台子智能体/队友结算摘要附着到工具结果尾部（步边界软注入）。
///
/// 与人类硬插队不同：不置位 `steer_signal`、不打断正在执行的工具、不污染用户消息气泡。
pub(super) fn append_settlement_to_tool_results(results: &mut [ToolResult], settlement_message: &str) {
    let trimmed = settlement_message.trim();
    if trimmed.is_empty() {
        return;
    }
    let directive = format!(
        "{trimmed}\n[系统提示] 上述后台任务刚刚结束，请结合结果继续当前工作或向用户汇总。"
    );
    let Some(last) = results.last_mut() else {
        return;
    };
    if let Ok(Value::Object(mut map)) = serde_json::from_str::<Value>(&last.output) {
        match map.get_mut("subagentSettlements") {
            Some(Value::String(existing)) if !existing.is_empty() => {
                existing.push_str("\n\n");
                existing.push_str(trimmed);
            }
            _ => {
                map.insert(
                    "subagentSettlements".to_string(),
                    Value::String(trimmed.to_string()),
                );
            }
        }
        match map.get_mut("summary") {
            Some(Value::Object(summary)) => {
                if let Some(Value::String(text)) = summary.get_mut("text") {
                    text.push_str("\n\n");
                    text.push_str(&directive);
                } else {
                    summary.insert("text".to_string(), Value::String(directive.clone()));
                }
            }
            None => {
                map.insert("summary".to_string(), json!({ "text": directive }));
            }
            // 若原工具输出把 `summary` 设为非对象值（字符串/null 等），绝不覆盖原字段
            Some(_) => {}
        }
        if let Ok(serialized) = serde_json::to_string(&Value::Object(map)) {
            last.output = serialized;
            return;
        }
    }
    last.output.push_str("\n\n");
    last.output.push_str(&directive);
}

/// 在工具批次结束后、发起 `ToolFollowup` 前消费待处理的后台子智能体结算通知：
/// 1) 拼入本跳工具结果尾部，让主会话下一跳立即感知；
/// 2) 向前端发射 `"turn:subagent_settled"`（携带面向用户的时间线文案），不污染用户消息气泡。
pub(super) fn drain_and_apply_subagent_settlements_to_tool_results(
    sink: &impl TurnEventSink,
    control: &ExecutionControlRegistry,
    session_id: Option<&str>,
    turn_id: &str,
    results: &mut [ToolResult],
) -> usize {
    if results.is_empty() || control.is_stop_requested(turn_id) {
        return 0;
    }
    let Some(sid) = session_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return 0;
    };
    let notices = crate::agent::orchestration::drain_subagent_settlements_for_session(sid);
    if notices.is_empty() {
        return 0;
    }
    let model_message = crate::agent::orchestration::format_subagent_settlement_message(&notices);
    append_settlement_to_tool_results(results, &model_message);
    let display_text = crate::agent::orchestration::format_settlement_timeline_label(&notices);
    sink.emit(
        "turn:subagent_settled",
        TurnStreamEvent {
            event_id: None,
            session_id: Some(sid.to_string()),
            turn_id: turn_id.to_string(),
            trace_id: crate::agent::otel::exported_trace_id(),
            cost_usd: None,
            kind: "subagent_settled".to_string(),
            event_type: None,
            event_version: None,
            sequence: None,
            emitted_at_ms: None,
            phase: Some("subagent_settled".to_string()),
            text: Some(display_text),
            reasoning_content: None,
            error: None,
            provider_requested_name: None,
            provider_name: None,
            provider_protocol: None,
            provider_model: None,
            provider_source: None,
            provider_mode: None,
            fallback_reason: None,
            build_context_observation: None,
            input_tokens: None,
            cache_hit_input_tokens: None,
            reasoning_tokens: None,
            output_tokens: None,
            total_tokens: None,
            first_token_latency_ms: None,
            turn_duration_ms: None,
            trace_steps: None,
            trace_timeline: None,
            tool_activities: None,
            provider_call_records: None,
            hook_trace_records: None,
            session_summary: None,
            step: None,
            stop_reason: None,
            metrics: None,
            error_class: None,
            attention_tier: Some(crate::agent::attention::EventAttentionTier::Milestone),
            decision_summary: None,
            display_text: None,
        },
    );
    notices.len()
}

/// 同步 turn 路径在步边界消费待处理的后台子智能体/队友/作业结算通知（无流式事件 sink）。
/// 与流式路径 [`drain_and_apply_subagent_settlements_to_tool_results`] 共用同一队列与格式化真源，
/// 确保 CLI / 非流式 / 子智能体同步执行路径也能在下一跳 `ToolFollowup` 立即感知后台任务结束。
pub(super) fn drain_and_apply_subagent_settlements_to_tool_results_sync(
    session_id: Option<&str>,
    results: &mut [ToolResult],
) -> usize {
    if results.is_empty() {
        return 0;
    }
    let Some(sid) = session_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return 0;
    };
    let notices = crate::agent::orchestration::drain_subagent_settlements_for_session(sid);
    if notices.is_empty() {
        return 0;
    }
    let model_message = crate::agent::orchestration::format_subagent_settlement_message(&notices);
    append_settlement_to_tool_results(results, &model_message);
    notices.len()
}

/// 将步边界（`empty_search_guard` / `steer` / `subagent_settlement` / `convergence_reminder`）
/// 原地改写后的 `executed_results` 同步回写到 `hop_records` 尾部对应批，保证轮内 `accumulated_messages`
/// 与跨轮落盘的 `provider_native_transcript` 逐字节一致（防 KV-Cache 前缀分叉）。
pub(super) fn sync_batch_tool_results_to_hop_records(
    hop_records: &mut [super::types::ToolTurnHopRecord],
    executed_calls: &[crate::agent::tools::ToolCall],
    executed_results: &[crate::agent::tools::ToolResult],
) {
    let count = executed_calls.len().min(executed_results.len());
    if count == 0 || hop_records.len() < count {
        return;
    }
    let start = hop_records.len() - count;
    for i in 0..count {
        let hop = &mut hop_records[start + i];
        let call = &executed_calls[i];
        let id_matches = match (hop.tool_call.call_id.as_deref(), call.call_id.as_deref()) {
            (Some(a), Some(b)) => a == b,
            (None, None) => hop.tool_call.name == call.name,
            _ => false,
        };
        if id_matches {
            hop.tool_result = executed_results[i].clone();
        }
    }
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
            images: Vec::new(),
        }];
        append_steers_to_tool_results(&mut results, &["不用跑了直接改配置".to_string()]);
        let parsed: Value = serde_json::from_str(&results[0].output).expect("output 必须保持合法 JSON");
        assert_eq!(parsed["midTurnUserSteer"], json!("不用跑了直接改配置"));
        assert!(parsed["summary"]["text"].as_str().unwrap().contains("不用跑了直接改配置"));
    }

    #[test]
    fn drain_and_apply_subagent_settlements_injects_json_and_emits_user_facing_timeline_event() {
        use std::sync::Mutex;
        struct CaptureSink(Mutex<Vec<(String, TurnStreamEvent)>>);
        impl TurnEventSink for CaptureSink {
            fn emit(&self, name: &str, payload: TurnStreamEvent) {
                self.0.lock().unwrap().push((name.to_string(), payload));
            }
        }

        let sid = format!("sess-steer-settle-{}", uuid::Uuid::new_v4());
        crate::agent::orchestration::record_subagent_settlement(
            crate::agent::orchestration::SubagentSettlementNotice {
                parent_session_id: sid.clone(),
                subagent_id: "sub-review-1".to_string(),
                description: "代码审查".to_string(),
                stop_reason: "completed".to_string(),
                output_preview: Some("已确认无阻塞问题".to_string()),
                error: None,
                settled_at_ms: 1_700_000_000_000,
                actor_kind: None,
            },
        );

        let sink = CaptureSink(Mutex::new(Vec::new()));
        let mut results = vec![ToolResult {
            tool_name: "read_file".to_string(),
            status: "ok".to_string(),
            output: r#"{"ok":true,"summary":{"text":"读取成功"}}"#.to_string(),
            duration_ms: 12,
            images: Vec::new(),
        }];

        let control = ExecutionControlRegistry::new();
        let count = drain_and_apply_subagent_settlements_to_tool_results(
            &sink,
            &control,
            Some(&sid),
            "turn-1",
            &mut results,
        );
        assert_eq!(count, 1);

        let parsed: Value = serde_json::from_str(&results[0].output).expect("must remain valid JSON");
        assert!(parsed["subagentSettlements"].as_str().unwrap().contains("代码审查"));
        assert!(parsed["summary"]["text"].as_str().unwrap().contains("已确认无阻塞问题"));

        let events = sink.0.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, "turn:subagent_settled");
        let display = events[0].1.text.as_deref().unwrap();
        assert_eq!(display, "✓\u{fe0e} 子智能体「代码审查」任务完成，已报告 lead");
        assert!(!display.contains("sub-review-1"), "用户向时间线不得暴露内部 ID");
        assert!(!display.contains("注入"), "用户向时间线不得含工程术语");

        assert_eq!(
            drain_and_apply_subagent_settlements_to_tool_results(&sink, &control, Some(&sid), "turn-1", &mut results),
            0
        );
    }

    #[test]
    fn drain_skips_when_results_empty_or_stop_requested_without_losing_notices() {
        use std::sync::Mutex;
        struct CaptureSink(Mutex<Vec<String>>);
        impl TurnEventSink for CaptureSink {
            fn emit(&self, name: &str, _payload: TurnStreamEvent) {
                self.0.lock().unwrap().push(name.to_string());
            }
        }
        let sid = format!("sess-guard-{}", uuid::Uuid::new_v4());
        crate::agent::orchestration::record_subagent_settlement(
            crate::agent::orchestration::SubagentSettlementNotice {
                parent_session_id: sid.clone(),
                subagent_id: "sub-keep-1".to_string(),
                description: "回归测试".to_string(),
                stop_reason: "completed".to_string(),
                output_preview: Some("全部通过".to_string()),
                error: None,
                settled_at_ms: 1,
                actor_kind: None,
            },
        );
        let sink = CaptureSink(Mutex::new(Vec::new()));
        let control = ExecutionControlRegistry::new();

        // 1) results 为空时不得消费队列，也不得发事件
        let mut empty_results: Vec<ToolResult> = Vec::new();
        assert_eq!(
            drain_and_apply_subagent_settlements_to_tool_results(
                &sink,
                &control,
                Some(&sid),
                "turn-stop-test",
                &mut empty_results,
            ),
            0
        );
        assert!(sink.0.lock().unwrap().is_empty());

        // 2) stop_requested 为真时同样不得消费队列
        control.register_turn("turn-stop-test", Some(&sid), None);
        control.request_stop("turn-stop-test", pony_tools::stop_escalation::StopReason::User);
        let mut non_empty = vec![ToolResult {
            tool_name: "read_file".to_string(),
            status: "ok".to_string(),
            output: "plain text output".to_string(),
            duration_ms: 5,
            images: Vec::new(),
        }];
        assert_eq!(
            drain_and_apply_subagent_settlements_to_tool_results(
                &sink,
                &control,
                Some(&sid),
                "turn-stop-test",
                &mut non_empty,
            ),
            0
        );
        assert!(sink.0.lock().unwrap().is_empty());

        // 3) 通知仍安全留在队列中，后续正常 turn 可消费并追加到纯文本输出
        assert_eq!(
            drain_and_apply_subagent_settlements_to_tool_results(
                &sink,
                &control,
                Some(&sid),
                "turn-normal",
                &mut non_empty,
            ),
            1
        );
        assert!(non_empty[0].output.contains("plain text output"));
        assert!(non_empty[0].output.contains("回归测试"));
        assert_eq!(sink.0.lock().unwrap().len(), 1);
    }

    #[test]
    fn append_settlement_preserves_non_object_json_summary_and_partial_budget_clip() {
        let mut results = vec![ToolResult {
            tool_name: "custom".to_string(),
            status: "ok".to_string(),
            output: r#"{"summary":"raw-string-summary"}"#.to_string(),
            duration_ms: 1,
            images: Vec::new(),
        }];
        append_settlement_to_tool_results(&mut results, "[子智能体结算通知]\n- sub-1");
        let parsed: Value = serde_json::from_str(&results[0].output).expect("valid json");
        assert_eq!(parsed["summary"], "raw-string-summary", "不得覆盖非对象 summary");
        assert!(parsed["subagentSettlements"].as_str().unwrap().contains("sub-1"));

        use crate::agent::orchestration::{
            format_settlement_timeline_label, format_subagent_settlement_message,
            settlement_notices_need_lead_wakeup, SubagentSettlementNotice,
        };
        let mk = |id: &str, desc: &str, stop_reason: &str, preview: Option<String>| {
            SubagentSettlementNotice {
                parent_session_id: "s".to_string(),
                subagent_id: id.to_string(),
                description: desc.to_string(),
                stop_reason: stop_reason.to_string(),
                output_preview: preview,
                error: None,
                settled_at_ms: 1,
                actor_kind: None,
            }
        };
        // 部分截断分支：5 * 2200 = 11000，第 6 条剩 1000 字触发 12000 批次上限部分截断
        let p2200 = "汉".repeat(2_200);
        let partial_batch: Vec<_> = (0..6)
            .map(|i| mk(&format!("p-{i}"), &format!("任务{i}"), "completed", Some(p2200.clone())))
            .collect();
        let msg = format_subagent_settlement_message(&partial_batch);
        assert!(msg.contains("…（已按本批上限截断）"));

        // 空切片 / 空描述 / 多行描述 / UTF-8 超长截断 / 混合状态分支
        assert_eq!(format_settlement_timeline_label(&[]), "");
        assert!(!settlement_notices_need_lead_wakeup(&[]));
        assert!(settlement_notices_need_lead_wakeup(&[mk("a", "x", "timeout", None)]));
        assert!(settlement_notices_need_lead_wakeup(&[mk("a", "x", "failed", None)]));
        assert_eq!(
            format_settlement_timeline_label(&[mk("a", "  
  ", "waiting_approval", None)]),
            "‖ 子智能体「后台任务」等待你的审批"
        );
        assert_eq!(
            format_settlement_timeline_label(&[mk("teammate-dev", "前端审查", "completed", None)]),
            "✓\u{fe0e} 队友「前端审查」任务完成，已报告 lead"
        );
        let long_desc = "非常长的中文后台任务描述信息".repeat(4);
        let long_label = format_settlement_timeline_label(&[mk("a", &long_desc, "failed", None)]);
        assert!(long_label.starts_with("✘ 子智能体「") && long_label.contains("…"));
        let mixed_cancel = format_settlement_timeline_label(&[
            mk("a", "审查", "completed", None),
            mk("b", "构建", "cancelled", None),
        ]);
        assert!(mixed_cancel.contains("含已取消"));
        let all_cancel = format_settlement_timeline_label(&[
            mk("a", "审查", "cancelled", None),
            mk("b", "构建", "cancelled", None),
        ]);
        assert!(all_cancel.starts_with("○ 2 个子智能体已取消"));
        let has_err = format_settlement_timeline_label(&[
            mk("a", "审查", "completed", None),
            mk("b", "构建", "failed", None),
        ]);
        assert!(has_err.contains("含异常"));
        let has_appr = format_settlement_timeline_label(&[
            mk("a", "审查", "completed", None),
            mk("b", "部署", "waiting_approval", None),
        ]);
        assert!(has_appr.contains("部分等待你的审批"));
        assert_eq!(
            format_settlement_timeline_label(&[mk("TEAM-Dev", "接口联调", "completed", None)]),
            "✓\u{fe0e} 队友「接口联调」任务完成，已报告 lead"
        );
        let all_tm = format_settlement_timeline_label(&[
            mk("team-a", "前端", "completed", None),
            mk("team-b", "后端", "completed", None),
        ]);
        assert!(all_tm.starts_with("✓\u{fe0e} 2 名队友任务完成"));
        let mixed_kind = format_settlement_timeline_label(&[
            mk("sub-1", "审查", "completed", None),
            mk("team-a", "联调", "completed", None),
        ]);
        assert!(mixed_kind.starts_with("✓\u{fe0e} 2 个子智能体/队友任务完成"));
        let all_appr = format_settlement_timeline_label(&[
            mk("a", "部署1", "waiting_approval", None),
            mk("b", "部署2", "waiting_approval", None),
        ]);
        assert!(all_appr.starts_with("‖ 2 个子智能体等待你的审批"));
        let err_and_appr = format_settlement_timeline_label(&[
            mk("a", "构建", "failed", None),
            mk("b", "部署", "waiting_approval", None),
        ]);
        assert!(err_and_appr.contains("含异常及待审批"));
        let tm_msg = format_subagent_settlement_message(&[mk("team-a", "前端", "completed", None)]);
        assert!(tm_msg.contains("以下队友任务已结束"));
    }

    #[test]
    fn format_settlement_timeline_label_and_batch_budget_cap() {
        use crate::agent::orchestration::{
            format_settlement_timeline_label, format_subagent_settlement_message,
            settlement_notices_need_lead_wakeup, SubagentSettlementNotice,
        };
        let mk = |id: &str, desc: &str, stop_reason: &str, preview: Option<String>| {
            SubagentSettlementNotice {
                parent_session_id: "s".to_string(),
                subagent_id: id.to_string(),
                description: desc.to_string(),
                stop_reason: stop_reason.to_string(),
                output_preview: preview,
                error: None,
                settled_at_ms: 1,
                actor_kind: None,
            }
        };
        assert_eq!(
            format_settlement_timeline_label(&[mk("a", "单测验证", "timeout", None)]),
            "✘ 子智能体「单测验证」任务超时，已报告 lead"
        );
        assert_eq!(
            format_settlement_timeline_label(&[mk("a", "代码审查", "cancelled", None)]),
            "○ 子智能体「代码审查」已取消"
        );
        assert!(!settlement_notices_need_lead_wakeup(&[
            mk("a", "代码审查", "cancelled", None),
            mk("b", "部署脚本", "waiting_approval", None),
        ]));
        assert!(settlement_notices_need_lead_wakeup(&[
            mk("a", "代码审查", "cancelled", None),
            mk("b", "单测验证", "completed", None),
        ]));

        let big_preview = "测".repeat(2_400);
        let batch: Vec<_> = (0..8)
            .map(|i| mk(&format!("sub-{i}"), &format!("任务{i}"), "completed", Some(big_preview.clone())))
            .collect();
        let label = format_settlement_timeline_label(&batch);
        assert!(label.contains("8 个子智能体任务完成"));
        assert!(label.contains("等"));
        let model_msg = format_subagent_settlement_message(&batch);
        assert!(model_msg.contains("已达本批摘要上限"));
        assert!(model_msg.contains("sub-7"), "所有子任务条目标题仍应保留");
    }

    #[test]
    fn drain_and_apply_subagent_settlements_to_tool_results_sync_injects_and_is_idempotent() {
        use crate::agent::orchestration::{
            record_subagent_settlement, SettlementActorKind, SubagentSettlementNotice,
        };
        let sid = format!("sync-settlement-test-{}", uuid::Uuid::new_v4());
        record_subagent_settlement(SubagentSettlementNotice {
            parent_session_id: sid.clone(),
            subagent_id: "job:sync-job-99".to_string(),
            description: "同步路径后台编译".to_string(),
            stop_reason: "completed".to_string(),
            output_preview: Some("Finished release target".to_string()),
            error: None,
            settled_at_ms: 42,
            actor_kind: Some(SettlementActorKind::Job),
        });

        let mut results = vec![ToolResult {
            tool_name: "workspace_run_command".to_string(),
            status: "ok".to_string(),
            output: json!({"ok": true, "summary": {"text": "前序命令完成"}}).to_string(),
            duration_ms: 12,
            images: Vec::new(),
        }];
        let drained = drain_and_apply_subagent_settlements_to_tool_results_sync(
            Some(&sid),
            &mut results,
        );
        assert_eq!(drained, 1, "同步路径应消费 1 条后台作业结算通知");
        let parsed: Value = serde_json::from_str(&results[0].output).expect("output 必须保持合法 JSON");
        let settlements = parsed["subagentSettlements"].as_str().unwrap_or("");
        assert!(settlements.contains("sync-job-99"));
        assert!(settlements.contains("Finished release target"));
        assert!(
            parsed["summary"]["text"]
                .as_str()
                .unwrap_or("")
                .contains("上述后台任务刚刚结束")
        );

        let drained_again = drain_and_apply_subagent_settlements_to_tool_results_sync(
            Some(&sid),
            &mut results,
        );
        assert_eq!(drained_again, 0, "二次消费必须幂等返回 0");

        // 空结果或缺失 session_id 不得提前消费队列；纯文本 ToolResult 走尾部追加兜底
        record_subagent_settlement(SubagentSettlementNotice {
            parent_session_id: sid.clone(),
            subagent_id: "job:sync-job-plain".to_string(),
            description: "纯文本回退测试".to_string(),
            stop_reason: "failed".to_string(),
            output_preview: None,
            error: Some("exit_code=2".to_string()),
            settled_at_ms: 43,
            actor_kind: Some(SettlementActorKind::Job),
        });
        let mut empty_results: Vec<ToolResult> = Vec::new();
        assert_eq!(
            drain_and_apply_subagent_settlements_to_tool_results_sync(Some(&sid), &mut empty_results),
            0,
            "空工具结果集不得消费结算"
        );
        assert_eq!(
            drain_and_apply_subagent_settlements_to_tool_results_sync(None, &mut results),
            0,
            "缺少 session_id 不得消费结算"
        );
        let mut plain_results = vec![ToolResult {
            tool_name: "read_file".to_string(),
            status: "ok".to_string(),
            output: "plain text output".to_string(),
            duration_ms: 5,
            images: Vec::new(),
        }];
        let drained_plain = drain_and_apply_subagent_settlements_to_tool_results_sync(
            Some(&sid),
            &mut plain_results,
        );
        assert_eq!(drained_plain, 1);
        assert!(plain_results[0].output.contains("plain text output"));
        assert!(plain_results[0].output.contains("sync-job-plain"));
        assert!(plain_results[0].output.contains("上述后台任务刚刚结束"));
    }
}
