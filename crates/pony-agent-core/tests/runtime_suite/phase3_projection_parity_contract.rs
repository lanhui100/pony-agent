//! Phase 3 Stage 3：CLI / TUI / Desktop 同源事件流投影一致性契约测试（PR CI，零 Token）。
//!
//! 锁定同一份 `TurnEvent` 事件流在四类消费投影之间零漂移：
//! - `HistoryProjectionState`（CLI/TUI 实时会话历史视图）
//! - `TraceProjectionState`（观测/时间线轨迹视图）
//! - `MetricsProjectionState`（状态栏/监控 Token 与缓存四桶统计）
//! - `derive_session_projections`（Desktop/SQLite 持久化恢复与 Provider 原生 transcript）

use pony_agent_core::agent::projection::{
    fold_all, HistoryProjectionState, MetricsProjectionState, Projection, TraceProjectionState,
};
use pony_protocol::provider_types::TokenUsage;
use pony_protocol::telemetry::{ProviderLatencyKind, ProviderRequestKind};
use pony_protocol::turn_event::{SerializedToolCall, TurnEndReason, TurnEvent};
use pony_storage::session::event_projection::derive_session_projections;

fn sample_multi_hop_stream() -> Vec<(u64, TurnEvent)> {
    vec![
        (
            1,
            TurnEvent::TurnStart {
                turn_id: "turn-parity-1".into(),
            },
        ),
        (
            2,
            TurnEvent::UserMessage {
                turn_id: "turn-parity-1".into(),
                text: "检查 Cargo.toml 版本号".into(),
                attachments: vec![],
                role: None,
                display_text: None,
            },
        ),
        (
            3,
            TurnEvent::RuntimeReminder {
                turn_id: "turn-parity-1".into(),
                text: "<system-reminder>\ncwd=/tmp/demo\n</system-reminder>".into(),
            },
        ),
        (
            4,
            TurnEvent::ProviderUsage {
                turn_id: "turn-parity-1".into(),
                step: 0,
                request_kind: ProviderRequestKind::InitialRequest,
                usage: TokenUsage {
                    input_tokens: Some(1000),
                    output_tokens: Some(80),
                    cache_hit_input_tokens: Some(400),
                    cache_creation_input_tokens: Some(0),
                    ..Default::default()
                },
                cache_hit_input_tokens: Some(400),
                cache_miss_input_tokens: Some(600),
                prefix_mutation_reasons: vec![],
                first_token_latency_ms: Some(120),
                turn_duration_ms: Some(300),
                latency_kind: ProviderLatencyKind::ProviderStream,
                provider: "deepseek".into(),
                model: "deepseek-free".into(),
                attempts: None,
                failed_attempt_ms: None,
                prelude_ms: None,
            },
        ),
        (
            5,
            TurnEvent::AssistantMessage {
                turn_id: "turn-parity-1".into(),
                step: 0,
                text: String::new(),
                reasoning_content: None,
                // 故意携带 usage，验证 MetricsProjection 不发生双计数
                usage: Some(TokenUsage {
                    input_tokens: Some(1000),
                    output_tokens: Some(80),
                    ..Default::default()
                }),
                chunk_missing: None,
                tool_calls: vec![SerializedToolCall {
                    call_id: "call_read_1".into(),
                    name: "Read".into(),
                    arguments: r#"{"path":"Cargo.toml"}"#.into(),
                }],
                interrupted: None,
                protocol_replay_state: None,
            },
        ),
        (
            6,
            TurnEvent::ToolCall {
                turn_id: "turn-parity-1".into(),
                step: 1,
                call_id: "call_read_1".into(),
                name: "Read".into(),
                arguments: r#"{"path":"Cargo.toml"}"#.into(),
                started_at_ms: Some(1000),
                description: Some("Read Cargo.toml".into()),
                parent_activity_id: None,
            },
        ),
        (
            7,
            TurnEvent::ToolResult {
                turn_id: "turn-parity-1".into(),
                step: 2,
                call_id: "call_read_1".into(),
                result: Some(r#"version = "0.1.211""#.into()),
                error: None,
                status: Some("done".into()),
                duration_ms: Some(45),
                artifacts: None,
                capability_invocation: None,
                parent_activity_id: None,
                recovery_code: None,
            },
        ),
        (
            8,
            TurnEvent::ProviderUsage {
                turn_id: "turn-parity-1".into(),
                step: 1,
                request_kind: ProviderRequestKind::ToolFollowup,
                usage: TokenUsage {
                    input_tokens: Some(1200),
                    output_tokens: Some(50),
                    cache_hit_input_tokens: Some(950),
                    cache_creation_input_tokens: Some(0),
                    ..Default::default()
                },
                cache_hit_input_tokens: Some(950),
                cache_miss_input_tokens: Some(250),
                prefix_mutation_reasons: vec![],
                first_token_latency_ms: Some(90),
                turn_duration_ms: Some(400),
                latency_kind: ProviderLatencyKind::ProviderStream,
                provider: "deepseek".into(),
                model: "deepseek-free".into(),
                attempts: None,
                failed_attempt_ms: None,
                prelude_ms: None,
            },
        ),
        (
            9,
            TurnEvent::AssistantChunk {
                turn_id: "turn-parity-1".into(),
                step: 1,
                text: "版本号为 0.1.211。".into(),
            },
        ),
        (
            10,
            TurnEvent::AssistantMessage {
                turn_id: "turn-parity-1".into(),
                step: 1,
                text: "版本号为 0.1.211。".into(),
                reasoning_content: None,
                usage: Some(TokenUsage {
                    input_tokens: Some(1200),
                    output_tokens: Some(50),
                    ..Default::default()
                }),
                chunk_missing: None,
                tool_calls: vec![],
                interrupted: None,
                protocol_replay_state: None,
            },
        ),
        (
            11,
            TurnEvent::TurnEnd {
                turn_id: "turn-parity-1".into(),
                reason: TurnEndReason::Completed,
                turn_duration_ms: Some(850),
                error: None,
                stop_reason: None,
                failure_code: None,
            },
        ),
    ]
}

fn with_main_branch(events: &[(u64, TurnEvent)]) -> Vec<(u64, String, TurnEvent)> {
    events
        .iter()
        .map(|(seq, ev)| (*seq, "main".to_string(), ev.clone()))
        .collect()
}

#[test]
fn phase3_parity_multi_hop_turn_agrees_across_history_trace_metrics_and_storage() {
    let events = sample_multi_hop_stream();
    let branched = with_main_branch(&events);

    let history_state: HistoryProjectionState =
        fold_all::<HistoryProjectionState, HistoryProjectionState>(&events);
    let trace_state: TraceProjectionState =
        fold_all::<TraceProjectionState, TraceProjectionState>(&events);
    let metrics_state: MetricsProjectionState =
        fold_all::<MetricsProjectionState, MetricsProjectionState>(&events);
    let derived = derive_session_projections(&branched);

    // 1) HistoryProjectionState（CLI/TUI）与 derive_session_projections（Desktop/Storage）历史完全一致
    let live_msgs = history_state.messages();
    assert_eq!(live_msgs.len(), derived.history.len());
    assert_eq!(live_msgs.len(), 2, "UI history should have user + final assistant only");
    for (a, b) in live_msgs.iter().zip(derived.history.iter()) {
        assert_eq!(a.role, b.role);
        assert_eq!(a.content, b.content);
    }
    assert_eq!(live_msgs[1].content, "版本号为 0.1.211。");
    assert!(
        !live_msgs
            .iter()
            .any(|m| m.content.contains("<system-reminder>")),
        "RuntimeReminder must never leak into UI history"
    );

    // 2) Provider 原生 transcript 完整保留 [user, reminder, assistant(tool_calls), tool, assistant]
    assert_eq!(derived.synthesized_closer_count, 0);
    assert_eq!(derived.provider_native_transcript.len(), 5);
    assert_eq!(derived.provider_native_transcript[0]["role"], "user");
    assert_eq!(derived.provider_native_transcript[1]["role"], "user");
    assert!(derived.provider_native_transcript[1]["content"]
        .as_str()
        .unwrap_or("")
        .contains("<system-reminder>"));
    assert_eq!(derived.provider_native_transcript[2]["role"], "assistant");
    assert_eq!(
        derived.provider_native_transcript[2]["tool_calls"][0]["function"]["name"],
        "Read"
    );
    assert_eq!(derived.provider_native_transcript[3]["role"], "tool");
    assert_eq!(derived.provider_native_transcript[3]["tool_call_id"], "call_read_1");
    assert_eq!(derived.provider_native_transcript[4]["role"], "assistant");
    assert_eq!(
        derived.provider_native_transcript[4]["content"],
        "版本号为 0.1.211。"
    );

    // 3) TraceProjectionState 轨迹记录与 TurnEnd / 工具调用一致
    let trace = trace_state
        .trace_for_turn("turn-parity-1")
        .expect("trace record for turn-parity-1 must exist");
    assert_eq!(trace.turn_duration_ms, Some(850));
    assert_eq!(trace.phase, "completed");
    assert_eq!(trace.tool_activities.len(), 1);
    assert_eq!(trace.tool_activities[0].name, "Read");
    assert_eq!(trace.input_tokens, Some(2200));
    assert_eq!(trace.cache_hit_input_tokens, Some(1350));
    assert_eq!(trace.output_tokens, Some(130));

    // 4) MetricsProjectionState 四桶汇总无双计数，且与两跳 ProviderUsage 精确吻合
    let totals = metrics_state.totals();
    // step0: uncached=600, cache_read=400, output=80
    // step1: uncached=250, cache_read=950, output=50
    assert_eq!(totals.uncached_input, 850);
    assert_eq!(totals.cache_read, 1350);
    assert_eq!(totals.output, 130);
    let turn_agg = metrics_state
        .by_turn
        .get("turn-parity-1")
        .expect("per-turn aggregate must exist");
    assert_eq!(turn_agg.input_tokens, 2200);
    assert_eq!(turn_agg.output_tokens, 130);
    assert_eq!(turn_agg.cache_hit_input_tokens, 1350);
    // first_token_latency_ms 应保持 first-wins（step0 = 120ms，不被 step1 = 90ms 覆盖）
    assert_eq!(turn_agg.first_token_latency_ms, Some(120));
}

#[test]
fn phase3_parity_incremental_streaming_equals_batch_replay_and_is_idempotent() {
    let events = sample_multi_hop_stream();

    // 批量折叠（模拟 Desktop/Storage 重载回放）
    let batch_hist: HistoryProjectionState =
        fold_all::<HistoryProjectionState, HistoryProjectionState>(&events);
    let batch_trace: TraceProjectionState =
        fold_all::<TraceProjectionState, TraceProjectionState>(&events);
    let batch_metrics: MetricsProjectionState =
        fold_all::<MetricsProjectionState, MetricsProjectionState>(&events);

    // 逐事件流式增量应用（模拟 CLI/TUI 实时消费）
    let mut inc_hist = HistoryProjectionState::init();
    let mut inc_trace = TraceProjectionState::init();
    let mut inc_metrics = MetricsProjectionState::init();
    for (seq, ev) in &events {
        HistoryProjectionState::apply(&mut inc_hist, *seq, ev);
        TraceProjectionState::apply(&mut inc_trace, *seq, ev);
        MetricsProjectionState::apply(&mut inc_metrics, *seq, ev);
    }

    assert_eq!(
        serde_json::to_value(batch_hist.messages()).unwrap(),
        serde_json::to_value(inc_hist.messages()).unwrap()
    );
    assert_eq!(
        batch_trace.trace_for_turn("turn-parity-1").map(|t| t.turn_duration_ms),
        inc_trace.trace_for_turn("turn-parity-1").map(|t| t.turn_duration_ms)
    );
    assert_eq!(batch_metrics.totals(), inc_metrics.totals());

    // 同 seq 重复重放对 MetricsProjection / TraceProjection 必须幂等（水位保护）
    let metrics_before = inc_metrics.totals();
    for (seq, ev) in &events {
        TraceProjectionState::apply(&mut inc_trace, *seq, ev);
        MetricsProjectionState::apply(&mut inc_metrics, *seq, ev);
    }
    assert_eq!(
        inc_metrics.totals(),
        metrics_before,
        "replaying duplicate seq must not double-count tokens"
    );
}

#[test]
fn phase3_parity_unclosed_crash_and_failed_turn_recovery_stay_aligned() {
    // A) 崩溃未闭合轮：已发出 ToolCall 但无 ToolResult 与 TurnEnd
    let crashed = vec![
        (
            1,
            "main".to_string(),
            TurnEvent::TurnStart {
                turn_id: "turn-crash-1".into(),
            },
        ),
        (
            2,
            "main".to_string(),
            TurnEvent::UserMessage {
                turn_id: "turn-crash-1".into(),
                text: "运行测试".into(),
                attachments: vec![],
                role: None,
                display_text: None,
            },
        ),
        (
            3,
            "main".to_string(),
            TurnEvent::AssistantMessage {
                turn_id: "turn-crash-1".into(),
                step: 0,
                text: String::new(),
                reasoning_content: None,
                usage: None,
                chunk_missing: None,
                tool_calls: vec![SerializedToolCall {
                    call_id: "call_bash_crash".into(),
                    name: "Run".into(),
                    arguments: r#"{"command":"cargo test"}"#.into(),
                }],
                interrupted: None,
                protocol_replay_state: None,
            },
        ),
        (
            4,
            "main".to_string(),
            TurnEvent::ToolCall {
                turn_id: "turn-crash-1".into(),
                step: 1,
                call_id: "call_bash_crash".into(),
                name: "Run".into(),
                arguments: r#"{"command":"cargo test"}"#.into(),
                started_at_ms: Some(2000),
                description: Some("cargo test".into()),
                parent_activity_id: None,
            },
        ),
    ];

    let derived_crash = derive_session_projections(&crashed);
    assert!(
        derived_crash.synthesized_closer_count > 0,
        "unclosed turn must synthesize virtual closure"
    );
    let tool_msg = derived_crash
        .provider_native_transcript
        .iter()
        .find(|m| m["role"] == "tool" && m["tool_call_id"] == "call_bash_crash")
        .expect("synthesized tool recovery message must exist");
    assert!(
        tool_msg["content"]
            .as_str()
            .unwrap_or("")
            .starts_with("TOOL_OUTCOME_UNKNOWN"),
        "expected TOOL_OUTCOME_UNKNOWN prefix, got {:?}",
        tool_msg["content"]
    );

    // B) 显式失败轮（TurnEnd::Error）：CLI/TUI HistoryProjection 与 Storage derive_session_projections 检查点完全一致
    let failed = vec![
        (
            1,
            TurnEvent::TurnStart {
                turn_id: "turn-fail-1".into(),
            },
        ),
        (
            2,
            TurnEvent::UserMessage {
                turn_id: "turn-fail-1".into(),
                text: "分析日志".into(),
                attachments: vec![],
                role: None,
                display_text: None,
            },
        ),
        (
            3,
            TurnEvent::AssistantChunk {
                turn_id: "turn-fail-1".into(),
                step: 0,
                text: "正在分析前 10 行...".into(),
            },
        ),
        (
            4,
            TurnEvent::TurnEnd {
                turn_id: "turn-fail-1".into(),
                reason: TurnEndReason::Error,
                turn_duration_ms: Some(320),
                error: Some("upstream timeout".into()),
                stop_reason: None,
                failure_code: Some("timeout".into()),
            },
        ),
    ];

    let live_fail: HistoryProjectionState =
        fold_all::<HistoryProjectionState, HistoryProjectionState>(&failed);
    let derived_fail = derive_session_projections(&with_main_branch(&failed));
    let live_fail_msgs = live_fail.messages();
    assert_eq!(live_fail_msgs.len(), derived_fail.history.len());
    for (a, b) in live_fail_msgs.iter().zip(derived_fail.history.iter()) {
        assert_eq!(a.role, b.role);
        assert_eq!(a.content, b.content);
    }
}

#[test]
fn phase3_parity_history_squash_aligns_ui_history_and_native_transcript() {
    let events = vec![
        (
            1,
            TurnEvent::TurnStart {
                turn_id: "t-old".into(),
            },
        ),
        (
            2,
            TurnEvent::UserMessage {
                turn_id: "t-old".into(),
                text: "旧问题".into(),
                attachments: vec![],
                role: None,
                display_text: None,
            },
        ),
        (
            3,
            TurnEvent::RuntimeReminder {
                turn_id: "t-old".into(),
                text: "<system-reminder>old-env</system-reminder>".into(),
            },
        ),
        (
            4,
            TurnEvent::HistorySquash {
                base_seq: 2,
                summary_message: "[压缩摘要] 已完成前期分析".into(),
            },
        ),
        (
            5,
            TurnEvent::TurnStart {
                turn_id: "t-new".into(),
            },
        ),
        (
            6,
            TurnEvent::UserMessage {
                turn_id: "t-new".into(),
                text: "继续下一步".into(),
                attachments: vec![],
                role: None,
                display_text: None,
            },
        ),
        (
            7,
            TurnEvent::AssistantMessage {
                turn_id: "t-new".into(),
                step: 0,
                text: "好的，继续执行。".into(),
                reasoning_content: None,
                usage: None,
                chunk_missing: None,
                tool_calls: vec![],
                interrupted: None,
                protocol_replay_state: None,
            },
        ),
        (
            8,
            TurnEvent::TurnEnd {
                turn_id: "t-new".into(),
                reason: TurnEndReason::Completed,
                turn_duration_ms: Some(150),
                error: None,
                stop_reason: None,
                failure_code: None,
            },
        ),
    ];

    let live_hist: HistoryProjectionState =
        fold_all::<HistoryProjectionState, HistoryProjectionState>(&events);
    let derived = derive_session_projections(&with_main_branch(&events));

    assert_eq!(live_hist.replace_generation(), 1);
    assert_eq!(live_hist.messages().len(), derived.history.len());
    for (a, b) in live_hist.messages().iter().zip(derived.history.iter()) {
        assert_eq!(a.role, b.role);
        assert_eq!(a.content, b.content);
    }
    // 孤儿 RuntimeReminder（seq=3）应被清除，native transcript 首位是压缩摘要
    assert_eq!(
        derived.provider_native_transcript[0]["content"],
        "[压缩摘要] 已完成前期分析"
    );
    assert!(
        !derived
            .provider_native_transcript
            .iter()
            .any(|m| m["content"].as_str().unwrap_or("").contains("old-env")),
        "orphan RuntimeReminder after squash must be dropped"
    );
}
