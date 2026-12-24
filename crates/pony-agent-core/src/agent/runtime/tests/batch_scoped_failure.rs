use super::*;

struct PathScopedReadExecutor {
    ok_path: String,
}

impl crate::agent::tools::ToolExecutor for PathScopedReadExecutor {
    fn execute(&self, call: &ToolCall) -> crate::agent::tools::ToolResult {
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
            };
        }
        crate::agent::tools::ToolResult {
            tool_name: call.name.clone(),
            status: "error".to_string(),
            output: json!({
                "ok": false,
                "tool": call.name,
                "error": {
                    "code": "invalid_path",
                    "kind": "invalid_path",
                    "message": format!("无法解析路径 {path}：No such file or directory (os error 2)")
                }
            })
            .to_string(),
            duration_ms: 1,
        }
    }
}

fn failing_read_signal(path: &str) -> Option<(String, String, String)> {
    let call = ToolCall {
        call_id: None,
        name: "Read".to_string(),
        arguments: json!({ "path": path }),
        plan: None,
    };
    let result = ToolResult {
        tool_name: "Read".to_string(),
        status: "error".to_string(),
        output: json!({
            "ok": false,
            "error": {
                "code": "invalid_path",
                "kind": "invalid_path",
                "message": "No such file or directory"
            }
        })
        .to_string(),
        duration_ms: 1,
    };
    tool_failure_signal(&call, &result)
}

#[test]
fn tracker_batch_counts_same_tool_failures_at_most_once_per_batch() {
    let mut tracker = ConsecutiveFailureTracker::new();

    // 单批 4 个不同路径的 Read 失败：批内最多计 +1，不直接打满 4 次阈值。
    tracker.begin_batch();
    for path in ["a.go", "b.go", "SKILL.md", "adr.md"] {
        assert_eq!(tracker.record(failing_read_signal(path)), 1);
        assert_eq!(tracker.same_tool_count(), 1);
    }
    assert_eq!(tracker.same_tool_name(), Some("Read"));

    // 跨批连续失败仍逐批递增，满 4 批触发 P1-3 熔断阈值。
    for expected in 2..=4 {
        tracker.begin_batch();
        tracker.record(failing_read_signal(&format!("hop-{expected}-a.go")));
        tracker.record(failing_read_signal(&format!("hop-{expected}-b.go")));
        assert_eq!(tracker.same_tool_count(), expected);
    }

    // 批内先失败后成功：成功清空连续失败计数。
    tracker.begin_batch();
    tracker.record(failing_read_signal("still-missing.go"));
    assert_eq!(tracker.same_tool_count(), 5);
    assert_eq!(tracker.record(None), 0);
    assert_eq!(tracker.same_tool_count(), 0);
    assert_eq!(tracker.same_tool_name(), None);

    // 成功后再失败：重新从 1 开始计，且本批后续失败仍保持为 1。
    tracker.record(failing_read_signal("tail-a.go"));
    tracker.record(failing_read_signal("tail-b.go"));
    assert_eq!(tracker.same_tool_count(), 1);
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
        Box::new(PathScopedReadExecutor {
            ok_path: "existing.go".to_string(),
        }),
    );

    let result = runtime.run_turn(parallel_batch_turn_input(
        "检查服务令牌权限实现",
        "sync-single-batch-4-read-failures",
    ));
    let requests = server.finish();

    assert_eq!(result.phase, "ready", "单批 4 个不同路径 Read 失败不应误触熔断：{}", result.assistant_message);
    assert_eq!(requests.len(), 3, "应完成批报错回传、第二跳恢复与最终作答");
    assert!(result.assistant_message.contains("完成排查"));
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
        sse_completion("发现这些文件不在当前分支，已基于远端提交完成定位。"),
    ]);
    let runtime = build_runtime_for_test_with_tool_executor(
        test_provider_selection(server.base_url.clone()),
        Box::new(PathScopedReadExecutor {
            ok_path: "existing.go".to_string(),
        }),
    );
    let sink = RecordingTurnEventSink::new();
    let control = ExecutionControlRegistry::new();
    let turn_id = "turn-stream-single-batch-4-read-failures".to_string();
    control.register_turn(&turn_id, Some("stream-single-batch-4-read-failures"), None);
    runtime.start_turn_stream_with_control(
        &sink,
        &control,
        turn_id,
        parallel_batch_turn_input("检查呼呼机器人令牌作用域", "stream-single-batch-4-read-failures"),
    );
    let requests = server.finish();
    let events = sink.events.borrow();

    assert_eq!(requests.len(), 2, "流式单批 4 次 Read 失败后必须回传模型继续第 2 跳");
    assert!(
        events.iter().any(|(name, _)| name == "turn:completed"),
        "单批 4 次 Read 失败不应触发 turn:failed，实际事件：{:?}",
        events.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>()
    );
    assert!(
        !events.iter().any(|(name, _)| name == "turn:failed"),
        "不得产生误熔断 turn:failed 事件"
    );
    assert!(
        requests[1].contains("invalid_path"),
        "第 2 跳请求必须携带批内报错回传给模型"
    );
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
        Box::new(PathScopedReadExecutor {
            ok_path: "never.go".to_string(),
        }),
    );
    let sink = RecordingTurnEventSink::new();
    let control = ExecutionControlRegistry::new();
    let turn_id = "turn-stream-4-consecutive-hops-fail".to_string();
    control.register_turn(&turn_id, Some("stream-4-consecutive-hops-fail"), None);
    runtime.start_turn_stream_with_control(
        &sink,
        &control,
        turn_id,
        parallel_batch_turn_input("反复读不存在文件", "stream-4-consecutive-hops-fail"),
    );
    let requests = server.finish();
    let events = sink.events.borrow();

    assert_eq!(requests.len(), 4, "跨 4 批连续失败必须在第 4 批结束后熔断，不得发第 5 跳");
    let failed_event = events.iter().find(|(name, _)| name == "turn:failed");
    let (_, payload) = failed_event.expect("跨 4 批同工具连续失败应触发 turn:failed");
    let err_text = payload.error.as_deref().unwrap_or("");
    assert!(
        err_text.contains("Read") && err_text.contains("miss-4.go"),
        "turn:failed 必须包含工具名与末次报错上下文，实际：{err_text}"
    );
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
        Box::new(PathScopedReadExecutor {
            ok_path: "existing.go".to_string(),
        }),
    );

    let result = runtime.run_turn(parallel_batch_turn_input(
        "第 4 跳批内恢复",
        "sync-4th-hop-mixed-batch-recover",
    ));
    let requests = server.finish();

    assert_eq!(result.phase, "ready", "第 4 跳批内有成功调用时应清零计数并恢复：{}", result.assistant_message);
    assert_eq!(requests.len(), 5);
}

#[test]
fn tracker_batch_keeps_gate1_identical_repeats_and_resets_on_non_zero_exit_or_tool_switch() {
    let mut tracker = ConsecutiveFailureTracker::new();

    // 单批内 3 次完全相同入参失败：Gate 1 三元组指纹闸仍逐次累加到 3，不受批去重影响。
    tracker.begin_batch();
    assert_eq!(tracker.record(failing_read_signal("same.go")), 1);
    assert_eq!(tracker.record(failing_read_signal("same.go")), 2);
    assert_eq!(tracker.record(failing_read_signal("same.go")), 3);
    assert_eq!(tracker.same_tool_count(), 1);

    // 批内 [Fail(Read), non_zero_exit(Run), Fail(Read)]：non_zero_exit 清零计数。
    tracker.begin_batch();
    tracker.record(failing_read_signal("a.go"));
    let run_call = ToolCall {
        call_id: None,
        name: "Run".to_string(),
        arguments: json!({ "command": "grep nope file.txt" }),
        plan: None,
    };
    let run_non_zero = ToolResult {
        tool_name: "Run".to_string(),
        status: "error".to_string(),
        output: json!({
            "ok": false,
            "exitCode": 1,
            "error": { "code": "non_zero_exit", "kind": "non_zero_exit", "message": "exit 1" }
        })
        .to_string(),
        duration_ms: 1,
    };
    tracker.record(tool_failure_signal(&run_call, &run_non_zero));
    assert_eq!(tracker.same_tool_count(), 0);
    tracker.record(failing_read_signal("b.go"));
    assert_eq!(tracker.same_tool_count(), 1);

    // 批内切换工具 [Fail(Read), Fail(Write), Fail(Read)]：切换打断连续序列，最终保持 1。
    tracker.begin_batch();
    let write_call = ToolCall {
        call_id: None,
        name: "Write".to_string(),
        arguments: json!({ "path": "x.go" }),
        plan: None,
    };
    let write_err = ToolResult {
        tool_name: "Write".to_string(),
        status: "error".to_string(),
        output: json!({
            "ok": false,
            "error": { "code": "permission_denied", "kind": "permission_denied", "message": "denied" }
        })
        .to_string(),
        duration_ms: 1,
    };
    tracker.record(failing_read_signal("c.go"));
    tracker.record(tool_failure_signal(&write_call, &write_err));
    assert_eq!(tracker.same_tool_name(), Some("Write"));
    assert_eq!(tracker.same_tool_count(), 1);
    tracker.record(failing_read_signal("d.go"));
    assert_eq!(tracker.same_tool_name(), Some("Read"));
    assert_eq!(tracker.same_tool_count(), 1);
}
