//! 中断轮次清理（C9 片段闭合）的回归用例（从 `runtime/tests.rs` 外移，避开单文件规模棘轮）。
//!
//! 断言口径：被取消/中断的轮次必须留下可序列化的闭合片段——承载正文保留、工具结果闭合、
//! 且不留下未闭合的 tool_call（否则下一轮请求会被上游拒）。

use super::*;
use std::sync::Mutex;

#[derive(Default)]
struct CaptureSink {
    events: Mutex<Vec<String>>,
}

impl CaptureSink {
    fn events(&self) -> Vec<String> {
        self.events.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl crate::agent::turn_flow::TurnEventSink for CaptureSink {
    fn emit(
        &self,
        event_name: &str,
        _payload: pony_protocol::turn_stream_types::TurnStreamEvent,
    ) {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(event_name.to_string());
    }
}

#[test]
fn persist_cancelled_turn_outcome_writes_closed_structure_to_history_and_transcript() {
    use crate::agent::session::interrupted_turn::{
        pending_tool_result_note, PendingToolCall, INTERRUPTED_PENDING_NOTE_PREFIX,
        INTERRUPTED_RESULT_SECTION_HEADER,
    };

    crate::agent::runtime_helper::TestRuntimeGuard::leak();
    let runtime = build_runtime_for_test(test_provider_selection("http://127.0.0.1:1".to_string()));
    let session_id = "c9-close-out-session";
    let activity = |name: &str, result: &str| TurnToolActivity {
        id: format!("activity-{name}"),
        name: name.to_string(),
        canonical_tool_name: None,
        display_name_zh: None,
        status: "done".to_string(),
        description: format!("{name} 已完成"),
        arguments_text: None,
        result_text: Some(result.to_string()),
        duration_seconds: None,
        parent_activity_id: None,
        artifacts: None,
        error: None,
        capability_invocation: None,
    };

    let _ = runtime.persist_cancelled_turn_outcome(
        Some(session_id),
        Some("turn-c9"),
        "第一轮：重启 staging 服务并确认端口释放",
        None,
        Vec::new(),
        None,
        "我先看了 8080 端口占用。",
        vec![
            activity("Read", "C9_RESULT_READ 配置里 port=8080"),
            activity("Bash", "C9_RESULT_BASH systemctl restart staging 已执行"),
        ],
        vec![PendingToolCall {
            name: "Write".to_string(),
        }],
        None,
    );

    let snapshot = runtime.load_session_snapshot(Some(session_id));
    let assistant = snapshot
        .history
        .iter()
        .rev()
        .find(|message| message.role == "assistant")
        .expect("C9：取消轮必须落一条 assistant 承载行");

    // 1) 承载正文：既有检查点头 + 已交付正文 + 结果段 + 未开始事实段
    assert!(
        assistant.content.starts_with("[中断轮次检查点]"),
        "C9：必须复用既有检查点头，实际 = {:?}",
        assistant.content
    );
    assert!(
        assistant.content.contains("我先看了 8080 端口占用。"),
        "C9：已交付正文必须保留，实际 = {:?}",
        assistant.content
    );
    assert!(
        assistant.content.contains(INTERRUPTED_RESULT_SECTION_HEADER),
        "C9：必须含结果段标题，实际 = {:?}",
        assistant.content
    );
    assert!(
        assistant.content.contains("C9_RESULT_READ 配置里 port=8080")
            && assistant.content
                .contains("C9_RESULT_BASH systemctl restart staging 已执行"),
        "C9：每条已闭合结果都必须进承载正文，实际 = {:?}",
        assistant.content
    );
    assert!(
        assistant.content.contains(INTERRUPTED_PENDING_NOTE_PREFIX)
            && assistant.content.contains("Write"),
        "C9：未开始调用必须带事实注记并点名工具，实际 = {:?}",
        assistant.content
    );

    // 2) native transcript：严格成对闭合（补齐优先于截断），且携带真实结果与悬空注记
    let transcript = &snapshot.provider_native_transcript;
    assert!(
        !transcript.is_empty(),
        "C9：取消轮必须写入 native 闭合片段，实际为空"
    );
    assert!(
        !crate::agent::tool_pruner::needs_tool_roundtrip_repair(transcript),
        "C9：闭合片段不得留下未闭合的 tool_call，实际 = {transcript:?}"
    );
    let serialized = serde_json::to_string(transcript).expect("C9：闭合片段必须可序列化");
    assert!(
        serialized.contains("C9_RESULT_READ 配置里 port=8080")
            && serialized.contains("C9_RESULT_BASH systemctl restart staging 已执行"),
        "C9：闭合片段必须携带真实工具结果，实际 = {serialized}"
    );
    assert!(
        serialized.contains(&pending_tool_result_note("Write")),
        "C9：悬空调用必须以结果未知的 error 结果闭合，实际 = {serialized}"
    );
    assert!(
        transcript.first().and_then(|m| m.get("role")).and_then(Value::as_str) == Some("user")
            && transcript
                .first()
                .and_then(|m| m.get("content"))
                .and_then(Value::as_str)
                == Some("第一轮：重启 staging 服务并确认端口释放"),
        "合成闭合片段必须保留本轮 user 边界，实际首条 = {:?}",
        transcript.first()
    );
}

#[test]
fn cancelled_turn_synthetic_transcript_preserves_user_boundary_across_continue_turn() {
    crate::agent::runtime_helper::TestRuntimeGuard::leak();
    let runtime = build_runtime_for_test(test_provider_selection("http://127.0.0.1:1".to_string()));
    let session_id = "turn12-13-rollback-user-boundary";

    // Turn 11：已完成的旧任务（OAuth 白名单排查）
    let _ = runtime.persist_completed_turn_outcome(
        Some(session_id),
        Some("turn-11"),
        "排查 /oauth/authorize 400 白名单错误",
        "已确认白名单缺失，旧任务告一段落。",
        "test-openai",
        "live",
        None,
        Some(vec![
            serde_json::json!({"role": "user", "content": "排查 /oauth/authorize 400 白名单错误"}),
            serde_json::json!({"role": "assistant", "content": "已确认白名单缺失，旧任务告一段落。"}),
        ]),
        Vec::new(),
        None,
        &[],
        None,
    );

    // Turn 12：新任务在长工具执行中被取消（模拟无 legacy_transcript 的合成收口）
    let _ = runtime.persist_cancelled_turn_outcome(
        Some(session_id),
        Some("turn-12"),
        "安装并测试 Windows-MCP 本地补丁",
        None,
        Vec::new(),
        None,
        "已定位到 Windows-MCP 目录并开始运行测试。",
        vec![TurnToolActivity {
            id: "act-run-1".to_string(),
            name: "Run".to_string(),
            canonical_tool_name: None,
            display_name_zh: None,
            status: "done".to_string(),
            description: "应用本地补丁".to_string(),
            arguments_text: None,
            result_text: Some("PATCH_APPLIED_WIN_MCP_OK".to_string()),
            duration_seconds: None,
            parent_activity_id: None,
            artifacts: None,
            error: None,
            capability_invocation: None,
        }],
        Vec::new(),
        None,
    );

    let snapshot = runtime.load_session_snapshot(Some(session_id));
    let user_roles: Vec<&str> = snapshot
        .provider_native_transcript
        .iter()
        .filter(|msg| msg.get("role").and_then(Value::as_str) == Some("user"))
        .filter_map(|msg| msg.get("content").and_then(Value::as_str))
        .collect();
    assert_eq!(
        user_roles,
        vec![
            "排查 /oauth/authorize 400 白名单错误",
            "安装并测试 Windows-MCP 本地补丁",
        ],
        "Turn 12 的合成 transcript 必须携带独立 user 边界，不得粘连到 Turn 11"
    );

    // Turn 13 发送「继续」时的上下文对齐必须保留 Turn 12 而不是回滚到 Turn 11
    let aligned = crate::agent::context_window::load_native_transcript_messages(
        &snapshot.provider_native_transcript,
        &snapshot.history,
    );
    let serialized = serde_json::to_string(&aligned).expect("serialize aligned");
    assert!(
        serialized.contains("安装并测试 Windows-MCP 本地补丁")
            && serialized.contains("PATCH_APPLIED_WIN_MCP_OK"),
        "Turn 13 继续时必须看到 Turn 12 原话与工具进度，实际 = {serialized}"
    );
}

#[test]
fn inband_cancel_upgrades_supervisor_synthetic_turn_without_duplicate_history_or_event() {
    crate::agent::runtime_helper::TestRuntimeGuard::leak();
    let runtime = build_runtime_for_test(test_provider_selection("http://127.0.0.1:1".to_string()));
    let control = ExecutionControlRegistry::new();
    let session_id = "turn12-supervisor-upgrade";
    let turn_id = "turn-12-upgrade";

    // Turn 11：历史已完成轮次
    let _ = runtime.persist_completed_turn_outcome(
        Some(session_id),
        Some("turn-11"),
        "继续",
        "上一轮已完成 OAuth 排查。",
        "test-openai",
        "live",
        None,
        Some(vec![
            serde_json::json!({"role": "user", "content": "继续"}),
            serde_json::json!({"role": "assistant", "content": "上一轮已完成 OAuth 排查。"}),
        ]),
        Vec::new(),
        None,
        &[],
        None,
    );

    // 模拟 C5 监督者先抢占终态并落盘合成版 Turn 12
    control.register_turn(turn_id, Some(session_id), None);
    control.update(turn_id, |checkpoint| {
        checkpoint.phase = "cancelled".to_string();
        checkpoint.status = "cancelled".to_string();
        checkpoint.stop_reason = Some("user".to_string());
    });
    let _ = runtime.persist_cancelled_turn_outcome(
        Some(session_id),
        Some(turn_id),
        "继续",
        None,
        Vec::new(),
        None,
        "监督者快照文本",
        vec![TurnToolActivity {
            id: "sup-1".to_string(),
            name: "Run".to_string(),
            canonical_tool_name: None,
            display_name_zh: None,
            status: "done".to_string(),
            description: "执行补丁".to_string(),
            arguments_text: None,
            result_text: Some("SUPERVISOR_TRUNCATED_SUMMARY".to_string()),
            duration_seconds: None,
            parent_activity_id: None,
            artifacts: None,
            error: None,
            capability_invocation: None,
        }],
        Vec::new(),
        None,
    );

    // 随后 in-band worker 带着真实 hop_records 返回并调用 cancel_stream_turn
    let real_transcript = vec![
        serde_json::json!({"role": "user", "content": "继续"}),
        serde_json::json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "id": "call_real_hop_32",
                "type": "function",
                "function": {"name": "Run", "arguments": "{\"cmd\":\"pytest -q\"}"}
            }]
        }),
        serde_json::json!({
            "role": "tool",
            "tool_call_id": "call_real_hop_32",
            "content": "REAL_HOP_32_FULL_OUTPUT_ALL_PASSED"
        }),
        serde_json::json!({
            "role": "assistant",
            "content": crate::agent::session::UPSTREAM_INTERRUPTED_NOTE
        }),
    ];
    let sink = CaptureSink::default();
    runtime.cancel_stream_turn(
        &sink,
        &control,
        turn_id,
        Some(session_id),
        "继续",
        &[],
        None,
        Vec::new(),
        Vec::new(),
        None,
        Some(512_000),
        None,
        "真实 worker 已跑完 32 步工具。",
        Some(real_transcript),
        Vec::new(),
    );

    // 1) 绝不发射第二条 turn:cancelled
    assert!(
        sink.events().is_empty(),
        "监督者已发终态后，in-band 升级不得再派发任何事件: {:?}",
        sink.events()
    );

    // 2) history 恰好 4 条（Turn 11 + Turn 12，绝不重复追加 Turn 12）
    let snapshot = runtime.load_session_snapshot(Some(session_id));
    assert_eq!(snapshot.history.len(), 4, "history={:?}", snapshot.history);
    assert!(
        snapshot.history[3].content.contains("真实 worker 已跑完 32 步工具。"),
        "Turn 12 assistant 检查点应升级为 in-band 文本: {:?}",
        snapshot.history[3].content
    );

    // 3) provider_native_transcript 保留 Turn 11，且 Turn 12 已从合成版升级为真实 hop_records
    let serialized = serde_json::to_string(&snapshot.provider_native_transcript)
        .expect("serialize upgraded transcript");
    assert!(
        serialized.contains("上一轮已完成 OAuth 排查。"),
        "不得误截 Turn 11：{serialized}"
    );
    assert!(
        serialized.contains("call_real_hop_32")
            && serialized.contains("REAL_HOP_32_FULL_OUTPUT_ALL_PASSED"),
        "Turn 12 必须升级为真实 hop_records：{serialized}"
    );
    assert!(
        !serialized.contains("interrupted_step_"),
        "Turn 12 旧合成占位调用应被真实 hop_records 替换：{serialized}"
    );
}

#[test]
fn gated_failed_dispatch_persists_turn_when_terminal_already_claimed_without_history() {
    crate::agent::runtime_helper::TestRuntimeGuard::leak();
    let runtime = build_runtime_for_test(test_provider_selection("http://127.0.0.1:1".to_string()));
    let control = ExecutionControlRegistry::new();
    let session_id = "turn12-gated-fail-persist";
    let turn_id = "turn-12-gated-fail";

    // 模拟外部已抢占终态为 failed，但尚未写 history
    control.register_turn(turn_id, Some(session_id), None);
    control.update(turn_id, |checkpoint| {
        checkpoint.phase = "failed".to_string();
        checkpoint.status = "failed".to_string();
    });

    let real_transcript = vec![
        serde_json::json!({"role": "user", "content": "修复 Windows-MCP 启动超时"}),
        serde_json::json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "id": "call_fail_hop_1",
                "type": "function",
                "function": {"name": "Run", "arguments": "{\"cmd\":\"check\"}"}
            }]
        }),
        serde_json::json!({
            "role": "tool",
            "tool_call_id": "call_fail_hop_1",
            "content": "DIAGNOSTIC_LOG_CAPTURED"
        }),
    ];
    let sink = CaptureSink::default();
    runtime.fail_stream_turn_gated_dispatch(
        &sink,
        &control,
        Some(session_id),
        turn_id,
        "修复 Windows-MCP 启动超时",
        None,
        None,
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        None,
        Some(240_000),
        1,
        "tool_failed".to_string(),
        Some("已捕获诊断日志".to_string()),
        Some(real_transcript),
    );

    assert!(
        sink.events().is_empty(),
        "未抢到终态权时不得派发第二条 turn:failed: {:?}",
        sink.events()
    );
    let snapshot = runtime.load_session_snapshot(Some(session_id));
    assert_eq!(snapshot.history.len(), 2, "应补齐 Turn 12 历史: {:?}", snapshot.history);
    assert_eq!(snapshot.history[0].content, "修复 Windows-MCP 启动超时");
    let serialized = serde_json::to_string(&snapshot.provider_native_transcript)
        .expect("serialize transcript");
    assert!(
        serialized.contains("call_fail_hop_1") && serialized.contains("DIAGNOSTIC_LOG_CAPTURED"),
        "应补齐真实 native transcript: {serialized}"
    );
}

#[test]
fn gated_failed_dispatch_respects_winning_cancelled_terminal_when_persisting() {
    crate::agent::runtime_helper::TestRuntimeGuard::leak();
    let runtime = build_runtime_for_test(test_provider_selection("http://127.0.0.1:1".to_string()));
    let control = ExecutionControlRegistry::new();
    let session_id = "turn12-cancelled-beats-failed";
    let turn_id = "turn-12-cancel-won";

    // 模拟 cancel_stream_turn 已先抢占终态为 cancelled，但尚未写 history
    control.register_turn(turn_id, Some(session_id), None);
    control.update(turn_id, |checkpoint| {
        checkpoint.phase = "cancelled".to_string();
        checkpoint.status = "cancelled".to_string();
    });

    let sink = CaptureSink::default();
    runtime.fail_stream_turn_gated_dispatch(
        &sink,
        &control,
        Some(session_id),
        turn_id,
        "执行取消后工具报错",
        None,
        None,
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        None,
        Some(5_000),
        1,
        "tool_failed".to_string(),
        Some("已取消前的输出".to_string()),
        None,
    );

    assert!(sink.events().is_empty());
    let snapshot = runtime.load_session_snapshot(Some(session_id));
    assert_eq!(snapshot.history.len(), 2);
    assert_eq!(
        snapshot.history[1].kind,
        Some(crate::agent::session::HistoryMessageKind::Cancelled),
        "已获胜终态为 cancelled 时，补写历史不得篡改为 Error"
    );
    let trace = snapshot
        .turn_trace_history
        .iter()
        .find(|t| t.turn_id == turn_id)
        .expect("trace exists");
    assert_eq!(trace.phase, "cancelled", "trace phase 应与已获胜终态一致");
}
