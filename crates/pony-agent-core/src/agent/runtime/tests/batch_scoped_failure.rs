use super::*;
use crate::agent::runtime::failure_gate::{resolve_same_tool_failure_limits, StreakMode};

struct PathScopedReadExecutor {
    ok_path: String,
    error_code: String,
}

impl PathScopedReadExecutor {
    fn exploratory(ok_path: &str) -> Self {
        Self {
            ok_path: ok_path.to_string(),
            error_code: "invalid_path".to_string(),
        }
    }

    fn blocking(ok_path: &str, error_code: &str) -> Self {
        Self {
            ok_path: ok_path.to_string(),
            error_code: error_code.to_string(),
        }
    }
}

impl crate::agent::tools::ToolExecutor for PathScopedReadExecutor {
    fn execute(&self, call: &ToolCall) -> crate::agent::tools::ToolResult {
        if call.name == "List" {
            return crate::agent::tools::ToolResult {
                tool_name: call.name.clone(),
                status: "ok".to_string(),
                output: json!({
                    "ok": true,
                    "entries": ["existing.go", "README.md"]
                })
                .to_string(),
                duration_ms: 1,
                images: Vec::new(),
            };
        }
        let path = call
            .arguments
            .get("path")
            .and_then(|value| value.as_str())
            .unwrap_or("");
        if path == self.ok_path {
            return crate::agent::tools::ToolResult {
                tool_name: call.name.clone(),
                status: "ok".to_string(),
                output: json!({
                    "ok": true,
                    "path": path,
                    "content": "recovered content"
                })
                .to_string(),
                duration_ms: 1,
                images: Vec::new(),
            };
        }
        crate::agent::tools::ToolResult {
            tool_name: call.name.clone(),
            status: "error".to_string(),
            output: json!({
                "ok": false,
                "tool": call.name,
                "error": {
                    "code": self.error_code,
                    "kind": self.error_code,
                    "message": format!("无法解析路径 {path}：{}", self.error_code)
                }
            })
            .to_string(),
            duration_ms: 1,
            images: Vec::new(),
        }
    }
}

fn failing_tool_signal(tool: &str, path: &str, code: &str) -> Option<(String, String, String)> {
    let call = ToolCall {
        call_id: None,
        name: tool.to_string(),
        arguments: json!({ "path": path }),
        plan: None,
    };
    let result = ToolResult {
        tool_name: tool.to_string(),
        status: "error".to_string(),
        output: json!({
            "ok": false,
            "error": {
                "code": code,
                "kind": code,
                "message": format!("{code} on {path}")
            }
        })
        .to_string(),
        duration_ms: 1,
        images: Vec::new(),
    };
    tool_failure_signal(&call, &result)
}

fn failing_read_signal(path: &str) -> Option<(String, String, String)> {
    failing_tool_signal("Read", path, "invalid_path")
}

#[test]
fn tracker_batch_counts_same_tool_failures_at_most_once_per_batch() {
    let mut tracker = ConsecutiveFailureTracker::new();

    tracker.begin_batch();
    for path in ["a.go", "b.go", "SKILL.md", "adr.md"] {
        assert_eq!(tracker.record(failing_read_signal(path)), 1);
    }
    tracker.finish_batch();
    assert_eq!(tracker.same_tool_count(), 1);
    assert_eq!(tracker.same_tool_name(), Some("Read"));
    assert_eq!(tracker.streak_mode(), StreakMode::PureExploratory);

    for expected in 2..=4 {
        tracker.begin_batch();
        tracker.record(failing_read_signal(&format!("hop-{expected}-a.go")));
        tracker.record(failing_read_signal(&format!("hop-{expected}-b.go")));
        tracker.finish_batch();
        assert_eq!(tracker.same_tool_count(), expected);
    }

    tracker.begin_batch();
    tracker.record(failing_read_signal("still-missing.go"));
    assert_eq!(tracker.record(None), 0);
    tracker.finish_batch();
    assert_eq!(tracker.same_tool_count(), 0);
    assert_eq!(tracker.same_tool_name(), None);

    tracker.begin_batch();
    tracker.record(failing_read_signal("tail-a.go"));
    tracker.record(failing_read_signal("tail-b.go"));
    tracker.finish_batch();
    assert_eq!(tracker.same_tool_count(), 1);
}

#[test]
fn tracker_mixed_batch_severity_lattice_and_monotonic_blocking_latch() {
    let mut tracker = ConsecutiveFailureTracker::new();

    tracker.begin_batch();
    tracker.record(failing_read_signal("a.go"));
    tracker.record(failing_read_signal("b.go"));
    tracker.record(failing_read_signal("c.go"));
    tracker.record(failing_tool_signal("Read", "secret.go", "permission_denied"));
    tracker.finish_batch();
    assert_eq!(tracker.same_tool_count(), 1);
    assert_eq!(tracker.streak_mode(), StreakMode::Blocking);

    let mut tracker2 = ConsecutiveFailureTracker::new();
    for path in ["e1.go", "e2.go"] {
        tracker2.begin_batch();
        tracker2.record(failing_read_signal(path));
        tracker2.finish_batch();
        assert_eq!(tracker2.streak_mode(), StreakMode::PureExploratory);
    }
    tracker2.begin_batch();
    tracker2.record(failing_tool_signal("Read", "denied.go", "sandbox_denied"));
    tracker2.finish_batch();
    assert_eq!(tracker2.same_tool_count(), 3);
    assert_eq!(tracker2.streak_mode(), StreakMode::Blocking);
    tracker2.begin_batch();
    tracker2.record(failing_read_signal("e4.go"));
    tracker2.finish_batch();
    assert_eq!(tracker2.same_tool_count(), 4);
    assert_eq!(tracker2.streak_mode(), StreakMode::Blocking);

    let mut tracker3 = ConsecutiveFailureTracker::new();
    tracker3.begin_batch();
    tracker3.record(failing_read_signal("p1.go"));
    tracker3.finish_batch();
    assert_eq!(tracker3.same_tool_count(), 1);

    tracker3.begin_batch();
    tracker3.record(failing_read_signal("p2.go"));
    tracker3.record(failing_tool_signal("Run", "grep nope", "non_zero_exit"));
    tracker3.finish_batch();
    assert_eq!(tracker3.same_tool_name(), Some("Read"));
    assert_eq!(tracker3.same_tool_count(), 2);

    tracker3.begin_batch();
    tracker3.record(failing_tool_signal("Run", "grep still-nope", "non_zero_exit"));
    tracker3.finish_batch();
    assert_eq!(tracker3.same_tool_count(), 0);
    assert_eq!(tracker3.same_tool_name(), None);
}

#[test]
fn tracker_mixed_batch_higher_severity_dominates_even_when_exploratory_follows_blocking() {
    let mut tracker = ConsecutiveFailureTracker::new();
    tracker.begin_batch();
    tracker.record(failing_tool_signal("Write", "x.go", "permission_denied"));
    tracker.record(failing_read_signal("miss.go"));
    tracker.finish_batch();
    assert_eq!(tracker.same_tool_name(), Some("Write"));
    assert_eq!(tracker.same_tool_count(), 1);
    assert_eq!(tracker.streak_mode(), StreakMode::Blocking);
    assert_eq!(tracker.last_error_code(), Some("permission_denied"));

    let mut tracker2 = ConsecutiveFailureTracker::new();
    tracker2.begin_batch();
    tracker2.record(failing_tool_signal("Read", "secret.go", "permission_denied"));
    tracker2.record(failing_read_signal("miss.go"));
    tracker2.finish_batch();
    assert_eq!(tracker2.same_tool_name(), Some("Read"));
    assert_eq!(tracker2.streak_mode(), StreakMode::Blocking);
    assert_eq!(tracker2.last_error_code(), Some("permission_denied"));
}

#[test]
fn failure_gate_and_convergence_reminders_coexist_cleanly_on_json_tool_result() {
    let mut results = vec![ToolResult {
        tool_name: "Read".to_string(),
        status: "error".to_string(),
        output: json!({
            "ok": false,
            "error": { "code": "invalid_path", "message": "not found" }
        })
        .to_string(),
        duration_ms: 1,
        images: Vec::new(),
    }];
    crate::agent::runtime::convergence_reminder::attach_reminder_to_last_result_with_key(
        &mut results,
        "failureGateReminder",
        "<system-reminder>failure gate advisory</system-reminder>",
    );
    crate::agent::runtime::convergence_reminder::attach_reminder_to_last_result_with_key(
        &mut results,
        "convergenceReminder",
        "<system-reminder>convergence advisory</system-reminder>",
    );
    let parsed: Value = serde_json::from_str(&results[0].output).expect("valid JSON preserved");
    assert_eq!(
        parsed["failureGateReminder"],
        "<system-reminder>failure gate advisory</system-reminder>"
    );
    assert_eq!(
        parsed["convergenceReminder"],
        "<system-reminder>convergence advisory</system-reminder>"
    );
    assert!(
        parsed.get("summary").is_none(),
        "JSON ToolResult must not duplicate reminders into synthetic summary.text"
    );
}

#[test]
fn resolve_same_tool_failure_limits_honors_override_and_scales_exploratory() {
    {
        let _limit = SameToolFailureOverrideGuard::set(4);
        let exp = resolve_same_tool_failure_limits(None, None, None, StreakMode::PureExploratory);
        let blk = resolve_same_tool_failure_limits(None, None, None, StreakMode::Blocking);
        assert_eq!(exp.effective_limit, 4);
        assert_eq!(exp.soft_threshold, Some(3));
        assert_eq!(blk.effective_limit, 4);
        assert_eq!(blk.soft_threshold, Some(3));
    }

    let _no_override = SameToolFailureOverrideGuard::set(0);
    let std_exp = resolve_same_tool_failure_limits(
        None,
        None,
        Some(pony_protocol::harness_mode::HarnessMode::Standard),
        StreakMode::PureExploratory,
    );
    let std_blk = resolve_same_tool_failure_limits(
        None,
        None,
        Some(pony_protocol::harness_mode::HarnessMode::Standard),
        StreakMode::Blocking,
    );
    assert_eq!(std_blk.effective_limit, 4);
    assert_eq!(std_exp.effective_limit, 8);
    assert_eq!(std_exp.soft_threshold, Some(3));

    let min_exp = resolve_same_tool_failure_limits(
        None,
        None,
        Some(pony_protocol::harness_mode::HarnessMode::Minimal),
        StreakMode::PureExploratory,
    );
    assert_eq!(min_exp.effective_limit, 16);
    assert_eq!(min_exp.soft_threshold, Some(3));
}

#[test]
fn sync_single_batch_four_distinct_read_failures_do_not_abort_and_recover() {
    let _limit = SameToolFailureOverrideGuard::set(4);
    let server = MockHttpServer::start(vec![
        json_response(decision_tool_calls_batch(&[
            ("Read", json!({ "path": "backend/internal/model/service_token.go" })),
            ("Read", json!({ "path": "backend/internal/api/service_tokens.go" })),
            ("Read", json!({ "path": ".agents/skills/huhu-demands-bot/SKILL.md" })),
            ("Read", json!({ "path": ".agents/notes/2026-12-22-bot-req.md" })),
        ])),
        json_response(decision_tool_call(
            "Read",
            json!({ "path": "existing.go" }),
        )),
        json_completion("已切到正确路径并完成排查。"),
    ]);
    let runtime = build_runtime_for_test_with_tool_executor(
        test_provider_selection(server.base_url.clone()),
        Box::new(PathScopedReadExecutor::exploratory("existing.go")),
    );

    let result = runtime.run_turn(parallel_batch_turn_input(
        "检查四个候选路径",
        "sync-single-batch-4-read-failures",
    ));
    let requests = server.finish();

    assert_eq!(result.phase, "ready");
    assert_eq!(result.assistant_message, "已切到正确路径并完成排查。");
    assert_eq!(requests.len(), 3);
}

#[test]
fn stream_single_batch_four_distinct_read_failures_do_not_abort_and_recover() {
    let _limit = SameToolFailureOverrideGuard::set(4);
    let server = MockHttpServer::start(vec![
        sse_decision_tool_calls_batch(&[
            ("Read", json!({ "path": "backend/internal/model/service_token.go" })),
            ("Read", json!({ "path": "backend/internal/api/service_tokens.go" })),
            ("Read", json!({ "path": ".agents/skills/huhu-demands-bot/SKILL.md" })),
            ("Read", json!({ "path": ".agents/notes/2026-12-22-bot-req.md" })),
        ]),
        sse_completion("这四个路径在当前分支均不存在，建议先确认分支与目录结构。"),
    ]);
    let runtime = build_runtime_for_test_with_tool_executor(
        test_provider_selection(server.base_url.clone()),
        Box::new(PathScopedReadExecutor::exploratory("existing.go")),
    );
    let sink = RecordingTurnEventSink::new();
    let control = ExecutionControlRegistry::new();
    let turn_id = "turn-stream-single-batch-4-read-failures".to_string();
    control.register_turn(&turn_id, Some("stream-single-batch-4-read-failures"), None);
    runtime.start_turn_stream_with_control(
        &sink,
        &control,
        turn_id,
        parallel_batch_turn_input("检查四个候选路径", "stream-single-batch-4-read-failures"),
    );
    let requests = server.finish();
    let events = sink.events.borrow();

    assert!(events.iter().all(|(name, _)| name != "turn:failed"));
    assert!(events.iter().any(|(name, _)| name == "turn:completed"));
    assert_eq!(requests.len(), 2);
    assert!(requests[1].contains("service_token.go") && requests[1].contains("invalid_path"));
}

#[test]
fn stream_four_consecutive_failing_batches_still_trip_same_tool_gate() {
    let _limit = SameToolFailureOverrideGuard::set(4);
    let server = MockHttpServer::start(vec![
        sse_decision_tool_calls_batch(&[("Read", json!({ "path": "miss-1.go" }))]),
        sse_decision_tool_calls_batch(&[("Read", json!({ "path": "miss-2.go" }))]),
        sse_decision_tool_calls_batch(&[("Read", json!({ "path": "miss-3.go" }))]),
        sse_decision_tool_calls_batch(&[("Read", json!({ "path": "miss-4.go" }))]),
        sse_completion("不应到达第 5 跳"),
    ]);
    let runtime = build_runtime_for_test_with_tool_executor(
        test_provider_selection(server.base_url.clone()),
        Box::new(PathScopedReadExecutor::blocking("never.go", "permission_denied")),
    );
    let sink = RecordingTurnEventSink::new();
    let control = ExecutionControlRegistry::new();
    let turn_id = "turn-stream-4-consecutive-hops-fail".to_string();
    control.register_turn(&turn_id, Some("stream-4-consecutive-hops-fail"), None);
    runtime.start_turn_stream_with_control(
        &sink,
        &control,
        turn_id,
        parallel_batch_turn_input("反复遭遇权限拒绝", "stream-4-consecutive-hops-fail"),
    );
    let requests = server.finish();
    let events = sink.events.borrow();

    assert_eq!(requests.len(), 4);
    assert!(
        requests[3].contains("failureGateReminder")
            && requests[3].contains("Repeated Tool Failure Warning"),
        "第 3 批阻塞失败后应注入阻塞级警告提醒"
    );
    let (_, payload) = events
        .iter()
        .find(|(name, _)| name == "turn:failed")
        .expect("阻塞类跨 4 批同工具连续失败应触发 turn:failed");
    let err_text = payload.error.as_deref().unwrap_or("");
    assert!(err_text.contains("Read") && err_text.contains("miss-4.go"));
}

#[test]
fn sync_exploratory_streak_injects_soft_reminder_and_recovers_gracefully_on_repeat() {
    let _limit = SameToolFailureOverrideGuard::set(4);
    let server = MockHttpServer::start(vec![
        json_response(decision_tool_call("Read", json!({ "path": "miss-1.go" }))),
        json_response(decision_tool_call("Read", json!({ "path": "miss-2.go" }))),
        json_response(decision_tool_call("Read", json!({ "path": "miss-3.go" }))),
        json_response(decision_tool_call("Read", json!({ "path": "miss-4.go" }))),
        json_response(decision_tool_call("Read", json!({ "path": "miss-5.go" }))),
        json_completion("经核查 miss-1.go 至 miss-4.go 均不存在，已按恢复路径总结。"),
    ]);
    let runtime = build_runtime_for_test_with_tool_executor(
        test_provider_selection(server.base_url.clone()),
        Box::new(PathScopedReadExecutor::exploratory("never.go")),
    );

    let result = runtime.run_turn(parallel_batch_turn_input(
        "探索不存在的文件",
        "sync-exploratory-recovery",
    ));
    let requests = server.finish();

    assert_eq!(result.phase, "ready");
    assert_eq!(result.assistant_message, "经核查 miss-1.go 至 miss-4.go 均不存在，已按恢复路径总结。");
    assert_eq!(requests.len(), 6);
    assert!(requests[3].contains("Repeated Tool Failure Advisory"));
    assert!(requests[4].contains("Exploratory Tool Failure Cap Reached"));
    assert!(requests[5].contains("blocked_redundant_followup"));
    let recovery_body: Value = serde_json::from_str(&requests[5]).expect("recovery body json");
    assert!(
        recovery_body.get("tools").is_none()
            || recovery_body["tools"].as_array().is_some_and(Vec::is_empty)
    );
    assert!(result
        .fallback_reason
        .as_deref()
        .is_some_and(|r| r.contains("same_tool_exploratory_recovery")));
}

#[test]
fn sync_exploratory_cap_allows_pivot_to_different_tool_and_completes() {
    let _limit = SameToolFailureOverrideGuard::set(4);
    let server = MockHttpServer::start(vec![
        json_response(decision_tool_call("Read", json!({ "path": "miss-1.go" }))),
        json_response(decision_tool_call("Read", json!({ "path": "miss-2.go" }))),
        json_response(decision_tool_call("Read", json!({ "path": "miss-3.go" }))),
        json_response(decision_tool_call("Read", json!({ "path": "miss-4.go" }))),
        json_response(decision_tool_call("List", json!({ "path": "." }))),
        json_completion("改用 List 确认目录中仅有 existing.go 与 README.md。"),
    ]);
    let runtime = build_runtime_for_test_with_tool_executor(
        test_provider_selection(server.base_url.clone()),
        Box::new(PathScopedReadExecutor::exploratory("existing.go")),
    );

    let result = runtime.run_turn(parallel_batch_turn_input(
        "探索失败后切换工具",
        "sync-exploratory-pivot",
    ));
    let requests = server.finish();

    assert_eq!(result.phase, "ready");
    assert_eq!(result.assistant_message, "改用 List 确认目录中仅有 existing.go 与 README.md。");
    assert_eq!(requests.len(), 6);
    assert!(!requests[5].contains("blocked_redundant_followup"));
}

#[test]
fn stream_exploratory_cap_multi_call_batch_intercepts_and_recovers_cleanly() {
    let _limit = SameToolFailureOverrideGuard::set(4);
    let server = MockHttpServer::start(vec![
        sse_decision_tool_calls_batch(&[("Read", json!({ "path": "miss-1.go" }))]),
        sse_decision_tool_calls_batch(&[("Read", json!({ "path": "miss-2.go" }))]),
        sse_decision_tool_calls_batch(&[("Read", json!({ "path": "miss-3.go" }))]),
        sse_decision_tool_calls_batch(&[("Read", json!({ "path": "miss-4.go" }))]),
        sse_decision_tool_calls_batch(&[
            ("List", json!({ "path": "." })),
            ("Read", json!({ "path": "miss-5.go" })),
        ]),
        sse_completion("已通过流式恢复路径收敛：4 次探测均未命中目标文件。"),
    ]);
    let runtime = build_runtime_for_test_with_tool_executor(
        test_provider_selection(server.base_url.clone()),
        Box::new(PathScopedReadExecutor::exploratory("never.go")),
    );
    let sink = RecordingTurnEventSink::new();
    let control = ExecutionControlRegistry::new();
    let turn_id = "turn-stream-exploratory-multi-call-recovery".to_string();
    control.register_turn(&turn_id, Some("stream-exploratory-multi-call-recovery"), None);
    runtime.start_turn_stream_with_control(
        &sink,
        &control,
        turn_id,
        parallel_batch_turn_input("流式多调用探索恢复", "stream-exploratory-multi-call-recovery"),
    );
    let requests = server.finish();
    let events = sink.events.borrow();

    assert_eq!(requests.len(), 6);
    assert!(events.iter().all(|(name, _)| name != "turn:failed"));
    assert!(events.iter().any(|(name, _)| name == "turn:completed"));
    let rec_json: Value = serde_json::from_str(&requests[5]).expect("recovery request json");
    let msgs = rec_json["messages"].as_array().expect("messages array");
    let last_tool = msgs.last().expect("trailing tool message");
    assert_eq!(last_tool["role"], "tool");
    let prev_assistant = &msgs[msgs.len() - 2];
    assert_eq!(prev_assistant["role"], "assistant");
    let tool_calls = prev_assistant["tool_calls"]
        .as_array()
        .expect("synthesized 1:1 assistant tool_calls");
    assert_eq!(tool_calls.len(), 1);
    assert_eq!(tool_calls[0]["id"], last_tool["tool_call_id"]);
    assert_eq!(tool_calls[0]["function"]["name"], "Read");
}

#[test]
fn sync_fourth_hop_mixed_fail_then_success_batch_recovers() {
    let _limit = SameToolFailureOverrideGuard::set(4);
    let server = MockHttpServer::start(vec![
        json_response(decision_tool_call("Read", json!({ "path": "miss-1.go" }))),
        json_response(decision_tool_call("Read", json!({ "path": "miss-2.go" }))),
        json_response(decision_tool_call("Read", json!({ "path": "miss-3.go" }))),
        json_response(decision_tool_calls_batch(&[
            ("Read", json!({ "path": "miss-4.go" })),
            ("Read", json!({ "path": "existing.go" })),
        ])),
        json_completion("第 4 跳批内成功读取，未误熔断。"),
    ]);
    let runtime = build_runtime_for_test_with_tool_executor(
        test_provider_selection(server.base_url.clone()),
        Box::new(PathScopedReadExecutor::blocking("existing.go", "permission_denied")),
    );

    let result = runtime.run_turn(parallel_batch_turn_input(
        "第 4 跳批内恢复",
        "sync-4th-hop-mixed-batch-recover",
    ));
    let requests = server.finish();

    assert_eq!(result.phase, "ready");
    assert_eq!(requests.len(), 5);
}

#[test]
fn tracker_batch_keeps_gate1_identical_repeats_and_resets_on_non_zero_exit_or_tool_switch() {
    let mut tracker = ConsecutiveFailureTracker::new();

    tracker.begin_batch();
    assert_eq!(tracker.record(failing_read_signal("same.go")), 1);
    assert_eq!(tracker.record(failing_read_signal("same.go")), 2);
    assert_eq!(tracker.record(failing_read_signal("same.go")), 3);
    tracker.finish_batch();
    assert_eq!(tracker.same_tool_count(), 1);

    tracker.begin_batch();
    tracker.record(failing_read_signal("a.go"));
    tracker.record(failing_tool_signal("Run", "grep nope", "non_zero_exit"));
    tracker.record(failing_read_signal("b.go"));
    tracker.finish_batch();
    assert_eq!(tracker.same_tool_name(), Some("Read"));
    assert_eq!(tracker.same_tool_count(), 2);

    tracker.begin_batch();
    tracker.record(failing_read_signal("c.go"));
    tracker.record(failing_tool_signal("Write", "x.go", "permission_denied"));
    tracker.finish_batch();
    assert_eq!(tracker.same_tool_name(), Some("Write"));
    assert_eq!(tracker.same_tool_count(), 1);
    assert_eq!(tracker.streak_mode(), StreakMode::Blocking);
}
