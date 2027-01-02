use super::super::*;
use super::*;

/// wave-47 回归（PA-139 遗留 flake）：**非本用例的迟到/杂散请求绝不允许吃掉响应队列**。
///
/// 复刻真实失败形态：上一个用例 `finish()` 之后其 provider 仍在退避重试（0/500/1000/2000ms），
/// 端口被内核复用给下一个用例的 mock → 迟到请求命中新 server。修复前默认谓词恒 true，
/// 迟到请求会**合法消费一个响应槽位**，导致本用例自身请求落入「队列已耗尽」503 分支，
/// 整轮失败（本机实测 ~17% 整库 flake，两次红均为此形态：
/// `decision_stream:attempt=1..5/5 failed class=TransientRetryable … 503 Service Unavailable`）。
///
/// 本用例把该竞争**确定性**复现：先发一个「旧 token」的迟到请求，断言它被 503 且不消费队列；
/// 再发本用例自身请求，断言它仍拿到队列里的那条响应。旧实现下第一次断言即红。
#[test]
fn mock_server_rejects_foreign_request_without_consuming_queue() {
    let server = MockHttpServer::start(vec![json_completion("owned-response")]);
    let url = url::Url::parse(&server.base_url).expect("parse mock base_url");
    let host = url.host_str().expect("mock host").to_string();
    let port = url.port().expect("mock port");
    // 归属令牌必须真的落在 base_url 路径段里——这是 provider 请求行携带令牌的前提。
    assert!(
        server
            .base_url
            .ends_with(&format!("/{}", server.owner_token)),
        "owner token 必须注入 base_url 路径段，实际 base_url={}",
        server.base_url
    );
    let own_path = format!("/v1/{}/chat/completions", server.owner_token);

    // 1) 外来迟到请求：带的是**别的** server 的令牌（这里显式构造一个不同令牌）。
    let foreign = send_raw_http_request(
        &host,
        port,
        "/v1/own-other-test-999/chat/completions",
        "{\"marker\":\"foreign\"}",
    );
    assert!(
        foreign.starts_with("HTTP/1.1 503"),
        "外来请求必须被归属校验拒绝为 503，实际响应：{foreign}"
    );
    let consumed_by_foreign = server.requests.lock().unwrap().clone();
    assert!(
        consumed_by_foreign.is_empty(),
        "外来请求绝不允许消费响应队列，实际已消费：{consumed_by_foreign:?}"
    );

    // 2) 本用例自身请求：请求行带本 server 令牌 → 正常拿到队列里的响应。
    let owned = send_raw_http_request(&host, port, &own_path, "{\"marker\":\"owned\"}");
    assert!(
        owned.starts_with("HTTP/1.1 200"),
        "本用例请求必须正常服务，实际响应：{owned}"
    );
    assert!(
        owned.contains("owned-response"),
        "本用例请求必须拿到队列里的那条响应，实际响应：{owned}"
    );

    let expected = server.expected;
    let recorded = server.finish();
    assert_eq!(
        recorded.len(),
        1,
        "队列必须恰好被本用例自身请求消费一次，实际记录 {recorded:?}"
    );
    assert!(
        recorded[0].contains("owned") && !recorded[0].contains("foreign"),
        "记录的请求体必须是本用例自身请求（外来请求不得入队），实际记录 {recorded:?}"
    );
    assert_eq!(expected, 1);
}

#[test]
fn run_turn_fail_turn_policy_on_model_call_start_returns_failed_result_with_hook_evidence() {
    let server = MockHttpServer::start(vec![]);
    let mut runtime = build_runtime_for_test(test_provider_selection(server.base_url.clone()));
    runtime.set_hook_executor_for_test(Box::new(FailingHookExecutor));
    let mut descriptor = observe_hook_descriptor(
        "observe.sync-model-failturn",
        10,
        TurnHookPoint::ModelCallStart,
    );
    descriptor.default_failure_policy = HookFailurePolicy::FailTurn;
    descriptor.allowed_failure_policies =
        vec![HookFailurePolicy::Degrade, HookFailurePolicy::FailTurn];
    runtime
        .register_hook_descriptor(descriptor)
        .expect("register sync model failturn hook");

    let result = runtime.run_turn(TurnInput {
        message: "请尝试一个同步 failturn turn".to_string(),
        display_message: None,
        provider_id: None,
        model_id: None,
        reasoning_effort: None,
        workspace_mode: None,
        tool_authorization_mode: None,
        session_id: Some("sync-model-failturn".to_string()),
        node_id: None,
        history: Vec::new(),
        images: Vec::new(),
        workspace_id: None,
            harness_mode: None,
    });

    let request_bodies = server.finish();
    assert!(request_bodies.is_empty());
    assert_eq!(result.phase, "failed");
    assert_eq!(result.hook_trace_records.len(), 1);
    assert!(result.hook_trace_records[0].blocked);
    assert!(result
        .assistant_message
        .contains("observe.sync-model-failturn"));
}

#[test]
fn run_turn_fail_turn_policy_on_finalize_boundary_persists_terminal_sync_hook_evidence() {
    let server = MockHttpServer::start(vec![json_response(json!({
        "choices": [
            {
                "message": {
                    "role": "assistant",
                    "content": "finalize failturn answer"
                }
            }
        ]
    }))]);
    let mut runtime = build_runtime_for_test(test_provider_selection(server.base_url.clone()));
    runtime.set_hook_executor_for_test(Box::new(FailingHookExecutor));
    runtime
        .register_hook_descriptor(observe_hook_descriptor(
            "observe.sync-checkpoint-ok",
            10,
            TurnHookPoint::CheckpointPersistEnd,
        ))
        .expect("register sync checkpoint observe hook");
    let mut descriptor = observe_hook_descriptor(
        "observe.sync-finalize-failturn",
        20,
        TurnHookPoint::TurnFinalizeEnd,
    );
    descriptor.default_failure_policy = HookFailurePolicy::FailTurn;
    descriptor.allowed_failure_policies =
        vec![HookFailurePolicy::Degrade, HookFailurePolicy::FailTurn];
    runtime
        .register_hook_descriptor(descriptor)
        .expect("register sync finalize failturn hook");

    let result = runtime.run_turn(TurnInput {
        message: "请回答一个会在 sync finalize failturn 的问题".to_string(),
        display_message: None,
        provider_id: None,
        model_id: None,
        reasoning_effort: None,
        workspace_mode: None,
        tool_authorization_mode: None,
        session_id: Some("sync-finalize-failturn".to_string()),
        node_id: None,
        history: Vec::new(),
        images: Vec::new(),
        workspace_id: None,
            harness_mode: None,
    });

    let request_bodies = server.finish();
    assert_eq!(request_bodies.len(), 1);
    assert_eq!(result.phase, "failed");
    assert!(result
        .event_id
        .as_deref()
        .is_some_and(|value| value.starts_with("sync:sync-finalize-failturn:")));
    assert_eq!(result.event_type.as_deref(), Some("turn.failed"));
    assert_eq!(result.event_version.as_deref(), Some("turn-event-v1"));
    // PA-095：终态信封取自真实发射（started=seq1、failed=seq2）。
    assert_eq!(result.sequence, Some(2));
    assert!(result.emitted_at_ms.is_some());
    assert!(result
        .hook_trace_records
        .iter()
        .any(|record| record.hook_name == "observe.sync-checkpoint-ok"
            && record.hook_point == TurnHookPoint::CheckpointPersistEnd));
    assert!(result
        .hook_trace_records
        .iter()
        .any(
            |record| record.hook_name == "observe.sync-finalize-failturn"
                && record.hook_point == TurnHookPoint::TurnFinalizeEnd
                && record.blocked
        ));

    let snapshot = runtime.load_session_snapshot(Some("sync-finalize-failturn"));
    let trace = snapshot
        .turn_trace_history
        .last()
        .expect("persisted failed sync trace");
    assert_eq!(trace.phase, "failed");
    assert!(trace
        .event_id
        .as_deref()
        .is_some_and(|value| value.starts_with("sync:sync-finalize-failturn:")));
    assert_eq!(trace.event_type.as_deref(), Some("turn.failed"));
    assert_eq!(trace.event_version.as_deref(), Some("turn-event-v1"));
    // PA-095：trace 信封与事件流同源（终态=seq2）。
    assert_eq!(trace.sequence, Some(2));
    assert!(trace.emitted_at_ms.is_some());
    assert!(trace
        .hook_trace_records
        .iter()
        .any(|record| record.hook_name == "observe.sync-finalize-failturn" && record.blocked));
}

#[test]
fn capability_bridge_propagates_source_unavailable_from_runtime_execution_path() {
    let mut runtime =
        build_runtime_for_test(test_provider_selection("http://localhost".to_string()));
    runtime.apply_mcp_source_snapshot(crate::agent::capability_bridge::McpSourceSnapshot {
        source: crate::agent::capability_bridge::CapabilitySourceView {
            source_id: "mcp-offline".to_string(),
            source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
            display_name: "Offline MCP".to_string(),
            transport_kind: "stdio".to_string(),
            server_identity: "mcp://offline".to_string(),
            availability: crate::agent::capability_bridge::CapabilityAvailability::Unreachable,
            declared_capabilities: vec![crate::agent::capability_bridge::CapabilityKind::Tool],
            permission_profile: "host-mediated".to_string(),
            updated_at_ms: 1,
            last_ingress_observation: None,
        },
        capabilities: vec![crate::agent::capability_bridge::CapabilityView {
            capability_id: "mcp:tool:offline_search".to_string(),
            source_id: "mcp-offline".to_string(),
            source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
            kind: crate::agent::capability_bridge::CapabilityKind::Tool,
            label: "offline_search".to_string(),
            description: "Offline search".to_string(),
            invocation_mode:
                crate::agent::capability_bridge::CapabilityInvocationMode::DirectToolCall,
            input_schema_summary: "{}".to_string(),
            safety_class: "host_tool".to_string(),
            visibility: "default".to_string(),
            observability_tags: vec!["mcp".to_string(), "tool".to_string()],
            requires_approval: false,
            host_mediated: true,
            permission_scope: "workspace.read".to_string(),
        }],
    });

    let execution = runtime.execute_capability_tool_call(&ToolCall {
        call_id: Some("call_offline_search".to_string()),
        name: "offline_search".to_string(),
        arguments: json!({}),
        plan: None,
    });

    assert_eq!(
        execution.failure_kind,
        Some(CapabilityFailureKind::SourceUnavailable)
    );
    assert!(execution.tool_result.output.contains("source"));
}

#[test]
fn capability_bridge_propagates_out_of_scope_from_runtime_execution_path() {
    let runtime = build_runtime_for_test(test_provider_selection("http://localhost".to_string()));

    let execution = runtime.execute_capability_tool_call(&ToolCall {
        call_id: Some("call_out_of_scope_read".to_string()),
        name: "workspace_read_file".to_string(),
        arguments: json!({
            "path": "C:/Windows/System32/drivers/etc/hosts"
        }),
        plan: None,
    });

    assert_eq!(
        execution.failure_kind,
        Some(CapabilityFailureKind::OutOfScope)
    );
    assert!(execution
        .tool_result
        .output
        .contains("当前工作区内的相对路径"));
}

#[test]
fn capability_bridge_propagates_malformed_response_from_runtime_execution_path() {
    let mut runtime =
        build_runtime_for_test(test_provider_selection("http://localhost".to_string()));
    runtime.register_mcp_capability_for_test(crate::agent::capability_bridge::CapabilityView {
        capability_id: "mcp:tool:orphaned".to_string(),
        source_id: "mcp-missing".to_string(),
        source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
        kind: crate::agent::capability_bridge::CapabilityKind::Tool,
        label: "orphaned_tool".to_string(),
        description: "Orphaned tool".to_string(),
        invocation_mode: crate::agent::capability_bridge::CapabilityInvocationMode::DirectToolCall,
        input_schema_summary: "{}".to_string(),
        safety_class: "host_tool".to_string(),
        visibility: "default".to_string(),
        observability_tags: vec!["mcp".to_string(), "tool".to_string()],
        requires_approval: false,
        host_mediated: true,
        permission_scope: "workspace.read".to_string(),
    });
    runtime.remove_mcp_source_for_test("mcp-missing");

    let execution = runtime.execute_capability_tool_call(&ToolCall {
        call_id: Some("call_orphaned_tool".to_string()),
        name: "orphaned_tool".to_string(),
        arguments: json!({}),
        plan: None,
    });

    assert_eq!(
        execution.failure_kind,
        Some(CapabilityFailureKind::MalformedResponse)
    );
    assert!(execution.tool_result.output.contains("registry"));
}

#[test]
fn capability_bridge_propagates_partial_out_of_scope_from_runtime_execution_path() {
    let runtime = build_runtime_for_test_with_tool_executor(
        test_provider_selection("http://localhost".to_string()),
        Box::new(PartialOutOfScopeToolExecutor),
    );

    let execution = runtime.execute_capability_tool_call(&ToolCall {
        call_id: Some("call_partial_batch".to_string()),
        name: "workspace_batch".to_string(),
        arguments: json!({ "calls": [] }),
        plan: None,
    });

    assert_eq!(
        execution.failure_kind,
        Some(CapabilityFailureKind::OutOfScope)
    );
    assert_eq!(execution.tool_result.status, "ok");
    assert!(execution
        .tool_result
        .output
        .contains("\"status\":\"partial\""));
}

#[test]
fn runtime_can_build_graph_turn_handoff_from_stable_turn_artifacts() {
    let selection = test_provider_selection("http://127.0.0.1:1/v1".to_string());
    let mut runtime = build_runtime_for_test(selection);
    runtime.load_session_snapshot(Some("graph-session"));
    let result = TurnResult {
        event_id: None,
        event_type: None,
        event_version: None,
        sequence: None,
        emitted_at_ms: None,
        phase: "ready".to_string(),
        provider_requested_name: "OpenAI".to_string(),
        provider_name: "OpenAI".to_string(),
        provider_protocol: "openai".to_string(),
        provider_model: "gpt-5".to_string(),
        provider_source: "primary".to_string(),
        provider_mode: "standard".to_string(),
        fallback_reason: None,
        build_context_observation: None,
        input_tokens: None,
        cache_hit_input_tokens: None,
        reasoning_tokens: None,
        output_tokens: None,
        total_tokens: None,
        first_token_latency_ms: None,
        turn_duration_ms: None,
        user_message: "请继续处理".to_string(),
        assistant_message: "当前轮已收口。".to_string(),
        trace_steps: Vec::new(),
        trace_timeline: Vec::new(),
        tool_activities: Vec::new(),
        provider_call_records: Vec::new(),
        hook_trace_records: Vec::new(),
        session_summary: "summary".to_string(),
    };
    let checkpoint = ExecutionCheckpoint {
        contract_version: "execution-checkpoint-v1".to_string(),
        turn_id: "turn-graph".to_string(),
        session_id: Some("graph-session".to_string()),
        run_id: None,
        checkpoint_kind: "runtime_control".to_string(),
        recovery_mode: "replay_required".to_string(),
        projected_runtime_phase: "ready".to_string(),
        submission_command: None,
        resumable: false,
        replayable: false,
        status: "completed".to_string(),
        phase: "ready".to_string(),
        provider_requested_name: Some("OpenAI".to_string()),
        provider_name: Some("OpenAI".to_string()),
        provider_protocol: Some("openai".to_string()),
        provider_model: Some("gpt-5".to_string()),
        provider_source: Some("primary".to_string()),
        provider_mode: Some("standard".to_string()),
        fallback_reason: None,
        completed_hops: 0,
        max_hops: 16,
        active_tool_name: None,
        trace_steps: Vec::new(),
        tool_activities: Vec::new(),
        persisted_effect_evidence: Vec::new(),
        error: None,
        started_at_ms: 0,
        updated_at_ms: 0,
        stop_requested_at_ms: None,
        stop_reason: None,
        user_message: None,
        partial_assistant_text: None,
    };

    let handoff = runtime.build_graph_turn_handoff(
        None,
        Some("turn-graph"),
        Some("graph-session"),
        &result,
        Some(&checkpoint),
        None,
    );
    let decision = runtime.decide_graph_after_turn(
        Some("turn-graph"),
        Some("graph-session"),
        &result,
        Some(&checkpoint),
        None,
    );

    assert_eq!(handoff.turn_id.as_deref(), Some("turn-graph"));
    assert_eq!(handoff.session_id.as_deref(), Some("graph-session"));
    assert_eq!(handoff.long_term_memory_status, "empty");
    assert_eq!(handoff.provider_name, "OpenAI");
    assert_eq!(
        decision.kind,
        crate::agent::graph::GraphDecisionKind::WaitUser
    );
}

#[test]
fn turn_input_workspace_id_stamps_first_turn_and_is_idempotent() {
    // PA-079 P1-1 闭环：全新会话首轮 turn 携带 workspace_id → 盖章 → snapshot/overview 携带；
    // 第二轮不同 id 不覆盖（幂等）。
    let _rt_guard = crate::agent::runtime_helper::TestRuntimeGuard::new();
    let server = MockHttpServer::start(vec![
        json_response(
            json!({ "choices": [ { "message": { "role": "assistant", "content": "ok" } } ] }),
        ),
        json_response(
            json!({ "choices": [ { "message": { "role": "assistant", "content": "ok2" } } ] }),
        ),
    ]);
    // 三级树 stamp 纵深防御：先注册工作区，携带注册 id 的首轮才按原样盖章。
    let ws_root = { let raw = std::env::temp_dir().join(format!("pa-rt-stamp-{}", std::process::id())); raw.canonicalize().unwrap_or(raw) };
    std::fs::create_dir_all(&ws_root).unwrap();
    let mut sessions = SessionStore::memory_only();
    let registered = sessions
        .create_workspace("Proj", &ws_root.display().to_string())
        .unwrap();
    let selection = test_provider_selection(server.base_url.clone());
    let runtime = build_runtime_with_session_store(selection, sessions);

    let _ = runtime.run_turn(TurnInput {
        message: "hello".to_string(),
        display_message: None,
        provider_id: None,
        model_id: None,
        reasoning_effort: None,
        workspace_mode: None,
        tool_authorization_mode: None,
        session_id: Some("ws-session".to_string()),
        node_id: None,
        history: Vec::new(),
        images: Vec::new(),
        workspace_id: Some(registered.id.clone()),
            harness_mode: None,
    });

    let snapshot = runtime.load_session_snapshot(Some("ws-session"));
    assert_eq!(
        snapshot.workspace_id.as_deref(),
        Some(registered.id.as_str()),
        "首轮 workspace_id 应盖章到会话"
    );
    let overviews = runtime.sessions_handle().read().unwrap().list_sessions();
    let overview = overviews
        .iter()
        .find(|session| session.conversation_id == "ws-session")
        .expect("session overview exists");
    assert_eq!(overview.workspace_id.as_deref(), Some(registered.id.as_str()));

    // 第二轮不同 id → 幂等，不覆盖
    let _ = runtime.run_turn(TurnInput {
        message: "hello 2".to_string(),
        display_message: None,
        provider_id: None,
        model_id: None,
        reasoning_effort: None,
        workspace_mode: None,
        tool_authorization_mode: None,
        session_id: Some("ws-session".to_string()),
        node_id: None,
        history: Vec::new(),
        images: Vec::new(),
        workspace_id: Some("ws-proj-2".to_string()),
            harness_mode: None,
    });
    let snapshot2 = runtime.load_session_snapshot(Some("ws-session"));
    assert_eq!(
        snapshot2.workspace_id.as_deref(),
        Some(registered.id.as_str()),
        "已盖章会话的后续轮不得覆盖"
    );

    std::fs::remove_dir_all(&ws_root).ok();
    let _ = server.finish();
}

// ── consecutive tool failure stop-loss ───────────────────────────────────────────────────

#[test]
fn consecutive_failure_limit_uses_default_when_env_is_missing() {
    assert_eq!(
        parse_max_consecutive_tool_failures_per_turn(None),
        DEFAULT_MAX_CONSECUTIVE_TOOL_FAILURES_PER_TURN
    );
}

#[test]
fn consecutive_failure_limit_accepts_reasonable_env_override() {
    assert_eq!(parse_max_consecutive_tool_failures_per_turn(Some("3")), 3);
    assert_eq!(parse_max_consecutive_tool_failures_per_turn(Some("16")), 16);
}

#[test]
fn consecutive_failure_limit_rejects_invalid_env_values() {
    assert_eq!(
        parse_max_consecutive_tool_failures_per_turn(Some("0")),
        DEFAULT_MAX_CONSECUTIVE_TOOL_FAILURES_PER_TURN
    );
    assert_eq!(
        parse_max_consecutive_tool_failures_per_turn(Some("32")),
        DEFAULT_MAX_CONSECUTIVE_TOOL_FAILURES_PER_TURN
    );
    assert_eq!(
        parse_max_consecutive_tool_failures_per_turn(Some("not-a-number")),
        DEFAULT_MAX_CONSECUTIVE_TOOL_FAILURES_PER_TURN
    );
}

#[test]
fn consecutive_failure_tracker_counts_same_signal_and_resets_otherwise() {
    let mut tracker = ConsecutiveFailureTracker::new();
    let signal = Some((
        "workspace_read_file".to_string(),
        "{}".to_string(),
        "invalid_path".to_string(),
    ));
    assert_eq!(tracker.record(signal.clone()), 1);
    assert_eq!(tracker.record(signal.clone()), 2);
    assert_eq!(tracker.record(signal.clone()), 3);
    // 同一工具、相同入参、不同错误码：重新计数
    assert_eq!(
        tracker.record(Some((
            "workspace_read_file".to_string(),
            "{}".to_string(),
            "not_found".to_string()
        ))),
        1
    );
    // 同一工具、不同入参、相同错误码：重新计数（防止误伤不同命令）
    assert_eq!(
        tracker.record(Some((
            "workspace_read_file".to_string(),
            "{\"path\":\"different\"}".to_string(),
            "invalid_path".to_string()
        ))),
        1
    );
    // 成功/无法分类的结果：清零
    assert_eq!(tracker.record(None), 0);
    assert_eq!(tracker.record(signal), 1);
}

/// 契约矩阵 C5-8（item 3 端到端，AMEND-2-4 重锚）：写类成功执行 ⇒ 清空其它签名计数。
///
/// 整轮 `Read(A) → Read(A) → Edit(B, 成功) → Read(A)` → 最终作答（三次读同参；`description`
/// 不同也被签名归一化忽略）⇒ `Edit` 成功后第 3 次 `Read(A)` **不得**命中同签名重复闸。
///
/// 为什么必须换成这个序列（L3-B 变异实证）：旧序列 `Read(A) → Edit(B) → Read(A)` 在默认
/// `limit=2` 下，`Read(A)` 在被清空前只执行过 **1** 次；即便实现里**根本没有清空逻辑**，
/// 第 2 次 `Read` 也只把计数推到 2（未超上限、不熔断）⇒ 用例照样绿 = 零区分力 = 假绿。
/// 新序列先用两次同参 `Read` 把计数顶到上限（=2），再由 `Edit` 成功清空：一旦 `record_executed`
/// 的 `retain`（写类成功清空其它签名）被删/退化，第 3 次 `Read` 就是第 3 次记账 ⇒
/// `is_exhausted(_, 2)` 命中 ⇒ **少一次真实执行**（`executed_names` / `tool_activities.len()` 立刻变红）
/// 且请求体出现合成 tool result（`blocked_redundant_followup` 断言红）。
/// 注意：**请求总数不变**（命中闸时 = 3 次执行 + 1 次被拦决策 + 1 次恢复式收尾 = 5，与未命中时
/// 4 次决策 + 1 次最终作答相同），故 `requests.len()` 只锁上限，区分「是否命中闸」靠执行序断言。
#[test]
fn run_turn_write_success_clears_same_signature_counts_end_to_end() {
    // Arrange：会记录真实执行序的「永远成功」executor（反向照抄 AlwaysFailingExecutor 的写法，
    // 避免真实工具执行器受沙箱/读前写观察门约束而无法稳定让 Edit 成功）。
    struct RecordingSuccessExecutor {
        executed: Arc<Mutex<Vec<String>>>,
    }
    impl crate::agent::tools::ToolExecutor for RecordingSuccessExecutor {
        fn execute(&self, call: &ToolCall) -> crate::agent::tools::ToolResult {
            self.executed
                .lock()
                .expect("executed log poisoned")
                .push(call.name.clone());
            crate::agent::tools::ToolResult {
                tool_name: call.name.clone(),
                status: "ok".to_string(),
                output: json!({ "ok": true, "tool": call.name }).to_string(),
                duration_ms: 1,
                images: Vec::new(),
            }
        }
    }

    let final_text = "写后回读内容一致，任务完成。";
    let read_a = |description: &str| {
        json_response(decision_tool_call(
            "workspace_read_file",
            json!({ "path": "notes/a.txt", "description": description }),
        ))
    };
    let server = MockHttpServer::start(vec![
        // 同参读两次（description 不同不会改变签名）⇒ 计数顶到 limit=2。
        read_a("先读取基线"),
        read_a("再确认一次基线"),
        json_response(decision_tool_call(
            "workspace_edit_file",
            json!({
                "path": "notes/b.txt",
                "oldString": "旧内容",
                "newString": "新内容",
                "description": "落地修改"
            }),
        )),
        // 写类成功 ⇒ 清空其它签名计数 ⇒ 这次同参回读必须放行。
        read_a("写后回读校验"),
        json_completion(final_text),
    ]);
    let executed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let runtime = build_runtime_for_test_with_tool_executor(
        test_provider_selection(server.base_url.clone()),
        Box::new(RecordingSuccessExecutor {
            executed: Arc::clone(&executed),
        }),
    );

    // Act
    let result = runtime.run_turn(TurnInput {
        message: "先读两次基线，改完再回读确认".to_string(),
        display_message: None,
        provider_id: None,
        model_id: None,
        reasoning_effort: None,
        workspace_mode: None,
        tool_authorization_mode: None,
        session_id: Some("write-success-clears-duplicate-gate".to_string()),
        node_id: None,
        history: Vec::new(),
        images: Vec::new(),
        workspace_id: None,
            harness_mode: None,
    });

    // Assert
    let requests = server.finish();
    let executed_names = executed.lock().expect("executed log poisoned").clone();
    assert_eq!(result.phase, "ready");
    assert_eq!(
        result.assistant_message, final_text,
        "正常 follow-up 收尾（而非恢复式收尾）必须拿到最后一次作答"
    );
    assert_eq!(
        executed_names,
        vec![
            "workspace_read_file".to_string(),
            "workspace_read_file".to_string(),
            "workspace_edit_file".to_string(),
            "workspace_read_file".to_string(),
        ],
        "写类成功必须清空其它签名计数：写后回读（第 3 次同参 Read）必须真实执行，\
         不得被同签名重复闸拦下"
    );
    assert_eq!(
        result.tool_activities.len(),
        4,
        "四次工具调用必须全部执行（命中闸会少一次执行 ⇒ 3）"
    );
    assert_eq!(
        requests.len(),
        5,
        "4 次决策请求 + 1 次最终作答 = 5（注：命中闸同样是 5，故本断言只锁上限；区分是否命中靠上面两条执行序断言）"
    );
    assert!(
        requests
            .iter()
            .all(|body| !body.contains("blocked_redundant_followup")),
        "写后回读不得触发重复闸的恢复式收尾（任何请求体都不得含 blocked_redundant_followup）"
    );
}

#[test]
fn run_turn_resets_consecutive_failure_counter_on_success() {
    let server = MockHttpServer::start(vec![
        json_response(decision_tool_call(
            "workspace_read_file",
            json!({ "path": "Windows/System32/a", "description": "越界路径" }),
        )),
        json_response(decision_tool_call(
            "workspace_read_file",
            json!({ "path": "tauri.conf.json", "description": "正常读取" }),
        )),
        json_response(decision_tool_call(
            "workspace_read_file",
            json!({ "path": "Windows/System32/b", "description": "越界重试一" }),
        )),
        json_response(decision_tool_call(
            "workspace_read_file",
            json!({ "path": "Windows/System32/c", "description": "越界重试二" }),
        )),
        json_response(json!({
            "choices": [
                {
                    "message": {
                        "role": "assistant",
                        "content": "已按当前可用信息完成处理。",
                        "reasoning_content": "两次失败不连续，未触发止损，正常收尾。"
                    }
                }
            ]
        })),
    ]);
    let runtime = build_runtime_for_test(test_provider_selection(server.base_url.clone()));

    let result = runtime.run_turn(TurnInput {
        message: "读取文件并继续".to_string(),
        display_message: None,
        provider_id: None,
        model_id: None,
        reasoning_effort: None,
        workspace_mode: None,
        tool_authorization_mode: None,
        session_id: Some("consecutive-failure-reset".to_string()),
        node_id: None,
        history: Vec::new(),
        images: Vec::new(),
        workspace_id: None,
            harness_mode: None,
    });

    // 失败-成功-失败-失败：没有连续 3 次同信号失败，turn 正常完成。
    assert_eq!(result.phase, "ready");
    assert_eq!(result.assistant_message, "已按当前可用信息完成处理。");
    assert_eq!(result.tool_activities.len(), 4);
    let requests = server.finish();
    assert_eq!(requests.len(), 5);
}

/// C2 tracker 语义：默认 limit=2 ⇒ 前 2 次 `is_exhausted == false`，两次记账后为 true；
/// 闸点只读（连调多次不改变计数）。
#[test]
fn same_signature_tracker_allows_limit_executions_then_exhausts() {
    let signature = "workspace_read_file:{\"path\":\"tauri.conf.json\"}";
    let mut tracker = SameSignatureTracker::new();

    assert_eq!(
        tracker.occurrence_count(signature),
        0,
        "新建 tracker 的同签名计数必须为 0"
    );
    assert!(
        !tracker.is_exhausted(signature, 2),
        "零次执行不得判为耗尽"
    );

    // 第 1 次执行：放行，计数 1。
    tracker.record_executed(signature.to_string(), false);
    assert_eq!(
        tracker.occurrence_count(signature),
        1,
        "第 1 次记账后计数必须为 1"
    );
    assert!(
        !tracker.is_exhausted(signature, 2),
        "第 1 次执行后仍必须放行（第 2 次不允许被拦）"
    );

    // 第 2 次执行：放行，计数 2；此时第 3 次必须被拦。
    tracker.record_executed(signature.to_string(), false);
    assert_eq!(
        tracker.occurrence_count(signature),
        2,
        "第 2 次记账后计数必须为 2"
    );
    assert!(
        tracker.is_exhausted(signature, 2),
        "第 2 次执行后，第 3 次同参调用必须熔断"
    );

    // 只读性：闸点连调 3 次不得记账（否则恢复式收尾后的重试会把自己推高计数）。
    for probe in 0..3 {
        assert!(
            tracker.is_exhausted(signature, 2),
            "第 {probe} 次重复探测必须保持耗尽态稳定"
        );
    }
    assert_eq!(
        tracker.occurrence_count(signature),
        2,
        "is_exhausted 必须只读，连续探测不得改变计数"
    );
}

/// C2 tracker 语义：不同签名互不影响（各自独立计数、各自独立熔断）。
///
/// AMEND-2-3：`SameSignatureTracker::clear()` 已按「生产零消费者」移除（宪法常载命约 3），
/// 故本用例不再断言 `clear()`，仅保留签名隔离不变量。
#[test]
fn same_signature_tracker_isolates_signatures() {
    let read_signature = "workspace_read_file:{\"path\":\"a.txt\"}";
    let search_signature = "workspace_search_text:{\"query\":\"needle\"}";
    let mut tracker = SameSignatureTracker::new();

    tracker.record_executed(read_signature.to_string(), false);
    tracker.record_executed(read_signature.to_string(), false);
    assert!(
        tracker.is_exhausted(read_signature, 2),
        "同一签名两次记账后必须耗尽"
    );
    assert_eq!(
        tracker.occurrence_count(search_signature),
        0,
        "其它签名不得被连带计数"
    );
    assert!(
        !tracker.is_exhausted(search_signature, 2),
        "其它签名不得被连带熔断"
    );

    // 另一签名各自独立累积：只增自己的计数，不得回头影响已耗尽的签名。
    tracker.record_executed(search_signature.to_string(), false);
    assert_eq!(
        tracker.occurrence_count(search_signature),
        1,
        "其它签名必须独立累计到 1（互不影响）"
    );
    assert_eq!(
        tracker.occurrence_count(read_signature),
        2,
        "另一签名记账不得改变既有签名的计数"
    );
}

/// AMEND-1 写类清空语义：写类**成功**执行后清空**其它**签名计数，但保留自身计数。
#[test]
fn same_signature_tracker_write_success_clears_other_signatures_only() {
    let read_signature = "workspace_read_file:{\"path\":\"notes.md\"}";
    let write_signature = "workspace_edit_file:{\"path\":\"notes.md\"}";
    let mut tracker = SameSignatureTracker::new();

    // Arrange：先积累一次读类计数（模拟 Read(A) 已执行过一次）。
    tracker.record_executed(read_signature.to_string(), false);
    assert_eq!(tracker.occurrence_count(read_signature), 1);

    // Act：写类成功执行一次（模拟 Edit(B, 成功)）。
    tracker.record_executed(write_signature.to_string(), true);

    // Assert：读类计数被清空（写后回读不是冗余），写类自身计数保留为 1。
    assert_eq!(
        tracker.occurrence_count(read_signature),
        0,
        "写类成功必须清空其它签名计数（否则写后回读会被误判为重复）"
    );
    assert_eq!(
        tracker.occurrence_count(write_signature),
        1,
        "写类成功必须把自身计入 1 次"
    );

    // 再次写类成功：自身计数递增（不得把自己清掉，否则「反复写同一处」无限放行）。
    tracker.record_executed(write_signature.to_string(), true);
    assert_eq!(
        tracker.occurrence_count(write_signature),
        2,
        "写类成功不得清空自身计数，必须递增"
    );
    assert_eq!(
        tracker.occurrence_count(read_signature),
        0,
        "写类成功后已清空的其它签名不得被凭空写回"
    );
}

/// L2-AT 畸形/边界注入：同签名允许次数解析必须对非法取值**回退默认**，
/// 尤其**不得静默取 0**（0 ⇒ 每轮第一次调用后立刻熔断，等于把闸焊死）。
#[test]
fn same_signature_occurrence_limit_parse_falls_back_to_default_on_malformed_input() {
    // 默认值锁定：契约矩阵 C1 声明「允许执行 2 次、第 3 次拦」。
    assert_eq!(
        DEFAULT_MAX_SAME_SIGNATURE_OCCURRENCES_PER_TURN, 2,
        "默认允许执行次数必须是 2（前 2 次放行、第 3 次触发闸）"
    );

    // 畸形/边界注入：空、零、越界（>8）、非数字、纯空白、负数、带尾随空白。
    for raw in [
        None,
        Some(""),
        Some("0"),
        Some("9"),
        Some("abc"),
        Some("  "),
        Some("-1"),
        Some("2 "),
    ] {
        let parsed = parse_max_same_signature_occurrences_per_turn(raw);
        assert_eq!(
            parsed, DEFAULT_MAX_SAME_SIGNATURE_OCCURRENCES_PER_TURN,
            "非法/越界取值 {raw:?} 必须回退默认值"
        );
        assert_ne!(
            parsed, 0,
            "非法取值 {raw:?} 严禁静默取 0（0 = 每轮第一次调用后立即熔断）"
        );
    }

    // 合法取值必须逐字生效（下界与上界各取一个）。
    assert_eq!(
        parse_max_same_signature_occurrences_per_turn(Some("1")),
        1,
        "合法取值 1 必须生效"
    );
    assert_eq!(
        parse_max_same_signature_occurrences_per_turn(Some("8")),
        8,
        "合法取值 8（MAX_ALLOWED 上界）必须生效"
    );
    assert_eq!(
        parse_max_same_signature_occurrences_per_turn(Some(" 3 ")),
        3,
        "合法取值必须允许首尾空白"
    );
}

/// C1 getter + `#[cfg(test)]` 覆写槽：未覆写时回落默认，覆写生效、收尾后还原。
#[test]
fn same_signature_occurrence_limit_getter_honours_test_override() {
    assert_eq!(
        max_same_signature_occurrences_per_turn(),
        DEFAULT_MAX_SAME_SIGNATURE_OCCURRENCES_PER_TURN,
        "无覆写时必须回落默认值（env 未设置）"
    );

    {
        let _guard = SameSignatureOccurrenceOverrideGuard::set(5);
        assert_eq!(
            max_same_signature_occurrences_per_turn(),
            5,
            "用例覆写必须立刻生效"
        );
    }

    assert_eq!(
        max_same_signature_occurrences_per_turn(),
        DEFAULT_MAX_SAME_SIGNATURE_OCCURRENCES_PER_TURN,
        "覆写还原后必须重新回落默认值"
    );
}

/// P1-1：`llm.chat` 请求形状三键（mode / messages / system_prefix）的纯函数出口。
///
/// 语义锁定：native transcript 非空时以它为准（native 流程下 provider 直接拿它当
/// messages），否则回退分层 `input`；`system_prefix` 必须是对**同一序列**首条 role 的真实判定。
#[test]
fn llm_request_shape_reports_native_transcript_and_system_prefix() {
    let build = |native_messages: Vec<Value>, input: Vec<ProviderMessage>| ProviderRequest {
        model: "gpt-5.4".to_string(),
        input,
        images: Vec::new(),
        native_messages,
        observation: Default::default(),
        temperature: 0.0,
        max_output_tokens: 1024,
    };

    let native_full = build(
        vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": "hi"}),
        ],
        vec![ProviderMessage::user("ignored")],
    );
    assert_eq!(
        crate::agent::turn_flow::llm_request_shape(&native_full),
        (2, true),
        "native transcript 非空时必须优先于分层 input"
    );

    // 恢复请求若塌陷成「只有 user」，该指纹必须是 (n, false) —— 这是 P0 缺陷的检索键。
    let collapsed = build(vec![json!({"role": "user", "content": "hi"})], Vec::new());
    assert_eq!(
        crate::agent::turn_flow::llm_request_shape(&collapsed),
        (1, false),
        "无 system 前缀必须如实报 false"
    );

    let layered = build(
        Vec::new(),
        vec![ProviderMessage::system("sys"), ProviderMessage::user("hi")],
    );
    assert_eq!(
        crate::agent::turn_flow::llm_request_shape(&layered),
        (2, true),
        "native transcript 为空时回退分层 input 并如实判定 system 前缀"
    );
}

/// P1-1：模式标签与属性映射是同一条出口（避免「枚举改了、属性没改」的静默漂移）。
#[test]
fn llm_request_mode_labels_and_attributes_stay_in_sync() {
    assert_eq!(
        crate::agent::turn_flow::LlmRequestMode::Initial.as_str(),
        "initial"
    );
    assert_eq!(
        crate::agent::turn_flow::LlmRequestMode::ToolFollowup.as_str(),
        "tool_followup"
    );
    assert_eq!(
        crate::agent::turn_flow::LlmRequestMode::ToolRecovery.as_str(),
        "tool_recovery"
    );

    let attributes = crate::agent::otel::llm_request_shape_attributes(
        crate::agent::turn_flow::LlmRequestMode::ToolRecovery.as_str(),
        4,
        false,
        crate::agent::otel::LLM_REQUEST_TRANSPORT_STREAM,
    );
    assert_eq!(attributes.len(), 4, "{attributes:?}");
    assert_eq!(attributes[0].0, "llm.request.mode");
    assert_eq!(
        attributes[0].1,
        crate::agent::otel::AttrValue::Str("tool_recovery".to_string())
    );
    assert_eq!(attributes[1].0, "llm.request.messages");
    assert_eq!(attributes[1].1, crate::agent::otel::AttrValue::I64(4));
    assert_eq!(attributes[2].0, "llm.request.system_prefix");
    assert_eq!(attributes[2].1, crate::agent::otel::AttrValue::Bool(false));
    // r2-dim1 L3：无首包调用必须自带传输口径，否则「批量无首包」与「流式丢包」不可区分。
    assert_eq!(attributes[3].0, "llm.request.transport");
    assert_eq!(
        attributes[3].1,
        crate::agent::otel::AttrValue::Str("stream".to_string())
    );
}

/// P1-2a：serde 侧同样吃两种拼法（host / direct 调用不经过归一也要能解析）。
#[test]
fn job_args_accept_both_snake_and_camel_spellings() {
    let camel: crate::agent::jobs::JobOutputArgs =
        serde_json::from_value(json!({"jobId": "job-1", "timeoutMs": 10}))
            .expect("camelCase must parse");
    let snake: crate::agent::jobs::JobOutputArgs =
        serde_json::from_value(json!({"job_id": "job-1", "timeout_ms": 10}))
            .expect("snake_case must parse");
    assert_eq!(camel.job_id, "job-1");
    assert_eq!(snake.job_id, camel.job_id);
    assert_eq!(snake.timeout_ms, camel.timeout_ms);

    let kill: crate::agent::jobs::JobKillArgs = serde_json::from_value(json!({"jobId": "job-2"}))
        .expect("job_kill camelCase must parse");
    assert_eq!(kill.job_id, "job-2");

    let start: crate::agent::jobs::JobStartArgs =
        serde_json::from_value(json!({"command": "npm run dev", "timeoutMs": 1000}))
            .expect("job_start camelCase must parse");
    assert_eq!(start.timeout_ms, Some(1000));
}

#[test]
fn same_signature_drain_inbox_with_messages_does_not_exhaust_but_empty_polls_do() {
    let call = ToolCall {
        call_id: Some("c1".to_string()),
        name: "drain_inbox".to_string(),
        arguments: json!({ "target": "lead" }),
        plan: None,
    };
    let sig = tool_call_signature(&call);
    let mut tracker = SameSignatureTracker::new();

    let with_msgs = ToolResult {
        tool_name: "drain_inbox".to_string(),
        status: "ok".to_string(),
        output: json!({ "ok": true, "result": { "target": "lead", "messages": [{"content": "hi"}] } }).to_string(),
        duration_ms: 0,
        images: Vec::new(),
    };
    let empty_msgs = ToolResult {
        tool_name: "drain_inbox".to_string(),
        status: "ok".to_string(),
        output: json!({ "ok": true, "result": { "target": "lead", "messages": [] } }).to_string(),
        duration_ms: 0,
        images: Vec::new(),
    };

    // 连续 5 次真消费到消息，均不得耗尽
    for _ in 0..5 {
        assert!(!tracker.is_exhausted(&sig, 2));
        record_tool_execution_for_same_signature(&mut tracker, &call, &with_msgs);
    }
    assert!(!tracker.is_exhausted(&sig, 2));

    // 空读 1 次 → 收到消息 → 计数应清零
    record_tool_execution_for_same_signature(&mut tracker, &call, &empty_msgs);
    assert_eq!(tracker.occurrence_count(&sig), 1);
    record_tool_execution_for_same_signature(&mut tracker, &call, &with_msgs);
    assert_eq!(tracker.occurrence_count(&sig), 0);

    // 连续 2 次空信箱轮询 → 第 3 次必须熔断
    record_tool_execution_for_same_signature(&mut tracker, &call, &empty_msgs);
    record_tool_execution_for_same_signature(&mut tracker, &call, &empty_msgs);
    assert!(tracker.is_exhausted(&sig, 2));
}

#[test]
fn same_signature_list_agents_wait_edge_progress_does_not_exhaust_but_no_progress_does() {
    let call = ToolCall {
        call_id: Some("c2".to_string()),
        name: "list_agents".to_string(),
        arguments: json!({ "wait_ms": 60000 }),
        plan: None,
    };
    let sig = tool_call_signature(&call);
    let mut tracker = SameSignatureTracker::new();

    let edge_progress = ToolResult {
        tool_name: "list_agents".to_string(),
        status: "ok".to_string(),
        output: json!({ "ok": true, "result": { "agents": [] }, "wait": { "timed_out": false, "no_progress": null } }).to_string(),
        duration_ms: 0,
        images: Vec::new(),
    };
    let no_progress = ToolResult {
        tool_name: "list_agents".to_string(),
        status: "ok".to_string(),
        output: json!({ "ok": true, "result": { "agents": [] }, "wait": { "timed_out": false, "no_progress": { "reason": "no-active-peer" } } }).to_string(),
        duration_ms: 0,
        images: Vec::new(),
    };
    let timed_out = ToolResult {
        tool_name: "list_agents".to_string(),
        status: "ok".to_string(),
        output: json!({ "ok": true, "result": { "agents": [] }, "wait": { "timed_out": true, "no_progress": null } }).to_string(),
        duration_ms: 0,
        images: Vec::new(),
    };

    for _ in 0..5 {
        assert!(!tracker.is_exhausted(&sig, 2));
        record_tool_execution_for_same_signature(&mut tracker, &call, &edge_progress);
    }
    assert!(!tracker.is_exhausted(&sig, 2));

    record_tool_execution_for_same_signature(&mut tracker, &call, &no_progress);
    record_tool_execution_for_same_signature(&mut tracker, &call, &timed_out);
    assert!(tracker.is_exhausted(&sig, 2));
}

#[test]
fn same_signature_send_message_and_spawn_teammate_clear_other_signatures() {
    let list_call = ToolCall {
        call_id: Some("c3".to_string()),
        name: "team_task_list".to_string(),
        arguments: json!({}),
        plan: None,
    };
    let send_call = ToolCall {
        call_id: Some("c4".to_string()),
        name: "send_message".to_string(),
        arguments: json!({ "target": "executor", "message": "go" }),
        plan: None,
    };
    let spawn_call = ToolCall {
        call_id: Some("c5".to_string()),
        name: "spawn_teammate".to_string(),
        arguments: json!({ "name": "reviewer", "prompt": "review" }),
        plan: None,
    };
    let ok_res = |name: &str| ToolResult {
        tool_name: name.to_string(),
        status: "ok".to_string(),
        output: json!({ "ok": true }).to_string(),
        duration_ms: 0,
        images: Vec::new(),
    };

    let list_sig = tool_call_signature(&list_call);
    let send_sig = tool_call_signature(&send_call);
    let mut tracker = SameSignatureTracker::new();

    record_tool_execution_for_same_signature(&mut tracker, &list_call, &ok_res("team_task_list"));
    assert_eq!(tracker.occurrence_count(&list_sig), 1);

    record_tool_execution_for_same_signature(&mut tracker, &send_call, &ok_res("send_message"));
    assert_eq!(tracker.occurrence_count(&list_sig), 0, "send_message 应清空其它观测签名计数");
    assert_eq!(tracker.occurrence_count(&send_sig), 1, "send_message 自身计数仍保留");

    record_tool_execution_for_same_signature(&mut tracker, &list_call, &ok_res("team_task_list"));
    assert_eq!(tracker.occurrence_count(&list_sig), 1);
    record_tool_execution_for_same_signature(&mut tracker, &spawn_call, &ok_res("spawn_teammate"));
    assert_eq!(tracker.occurrence_count(&list_sig), 0, "spawn_teammate 应清空其它观测签名计数");
}

#[test]
fn same_signature_guard_rejects_errors_null_wait_dedup_and_noop_interrupt() {
    let mut tracker = SameSignatureTracker::new();
    let list_no_wait_call = ToolCall {
        call_id: Some("c1".to_string()),
        name: "list_agents".to_string(),
        arguments: json!({}),
        plan: None,
    };
    let list_sig = tool_call_signature(&list_no_wait_call);
    let list_no_wait_res = ToolResult {
        tool_name: "list_agents".to_string(),
        status: "ok".to_string(),
        output: json!({ "ok": true, "result": { "agents": [] }, "wait": null }).to_string(),
        duration_ms: 0,
        images: Vec::new(),
    };
    record_tool_execution_for_same_signature(&mut tracker, &list_no_wait_call, &list_no_wait_res);
    assert_eq!(tracker.occurrence_count(&list_sig), 1, "无 wait 轮询必须正常计数");

    // error 状态的 drain_inbox / send_message 不得清零其它签名
    let err_send = ToolCall {
        call_id: Some("c2".to_string()),
        name: "send_message".to_string(),
        arguments: json!({ "target": "x", "message": "m" }),
        plan: None,
    };
    let err_res = ToolResult {
        tool_name: "send_message".to_string(),
        status: "error".to_string(),
        output: json!({ "ok": false, "error": "failed" }).to_string(),
        duration_ms: 0,
        images: Vec::new(),
    };
    record_tool_execution_for_same_signature(&mut tracker, &err_send, &err_res);
    assert_eq!(tracker.occurrence_count(&list_sig), 1, "失败工具不得清空其它签名");

    // send_message 去重命中（deduplicated）不得清空其它签名
    let dedup_res = ToolResult {
        tool_name: "send_message".to_string(),
        status: "ok".to_string(),
        output: json!({ "ok": true, "result": { "delivery_state": "deduplicated" } }).to_string(),
        duration_ms: 0,
        images: Vec::new(),
    };
    record_tool_execution_for_same_signature(&mut tracker, &err_send, &dedup_res);
    assert_eq!(tracker.occurrence_count(&list_sig), 1, "deduplicated 不得清空其它签名");

    // interrupt_agent 无状态变化（interrupted -> interrupted）不得清空其它签名
    let interrupt_call = ToolCall {
        call_id: Some("c3".to_string()),
        name: "interrupt_agent".to_string(),
        arguments: json!({ "target": "x" }),
        plan: None,
    };
    let noop_interrupt = ToolResult {
        tool_name: "interrupt_agent".to_string(),
        status: "ok".to_string(),
        output: json!({ "ok": true, "result": { "previous_status": "interrupted", "new_status": "interrupted" } }).to_string(),
        duration_ms: 0,
        images: Vec::new(),
    };
    record_tool_execution_for_same_signature(&mut tracker, &interrupt_call, &noop_interrupt);
    assert_eq!(tracker.occurrence_count(&list_sig), 1, "无状态变化的中断不得清空其它签名");

    // interrupt_agent 真实变更状态（running -> interrupted）才清空其它签名
    let real_interrupt = ToolResult {
        tool_name: "interrupt_agent".to_string(),
        status: "ok".to_string(),
        output: json!({ "ok": true, "result": { "previous_status": "running", "new_status": "interrupted" } }).to_string(),
        duration_ms: 0,
        images: Vec::new(),
    };
    record_tool_execution_for_same_signature(&mut tracker, &interrupt_call, &real_interrupt);
    assert_eq!(tracker.occurrence_count(&list_sig), 0, "真实状态变更的中断应清空其它签名");
}
