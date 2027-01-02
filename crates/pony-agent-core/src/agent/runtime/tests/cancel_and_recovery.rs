use super::super::*;
use super::*;

#[test]
fn runtime_hook_dispatch_records_executor_failure_without_stopping_turn_by_default() {
    let selection = test_provider_selection("http://localhost".to_string());
    let mut runtime = AgentRuntime::with_dependencies(
        SessionStore::memory_only(),
        Box::new(StaticResolver { selection }),
        Box::new(StubToolExecutor),
        Box::new(PassthroughPlanner),
        Box::new(DefaultTurnContextBuilder),
        Box::new(DefaultTurnTelemetryBuilder),
    );
    runtime.set_hook_executor_for_test(Box::new(FailingHookExecutor));
    runtime
        .register_hook_descriptor(observe_hook_descriptor(
            "observe.failure",
            10,
            TurnHookPoint::ModelCallStart,
        ))
        .expect("register failing hook");

    let outcome = runtime.dispatch_hook_trace_records(TurnHookPoint::ModelCallStart);
    let traces = outcome.trace_records;
    assert!(outcome.fail_turn_error.is_none());

    assert_eq!(traces.len(), 1);
    assert_eq!(traces[0].hook_name, "observe.failure");
    assert_eq!(traces[0].hook_order, 1);
    assert_eq!(traces[0].hook_point, TurnHookPoint::ModelCallStart);
    assert!(
        traces[0]
            .summary
            .contains("hook execution failed under ignore")
            || traces[0]
                .summary
                .contains("hook execution failed under Ignore")
    );
    assert!(traces[0]
        .input_summary
        .as_deref()
        .is_some_and(|summary| summary.contains("intentional hook failure")));
}

#[test]
fn runtime_hook_dispatch_records_degrade_failure_evidence_without_stopping_turn() {
    let selection = test_provider_selection("http://localhost".to_string());
    let mut runtime = AgentRuntime::with_dependencies(
        SessionStore::memory_only(),
        Box::new(StaticResolver { selection }),
        Box::new(StubToolExecutor),
        Box::new(PassthroughPlanner),
        Box::new(DefaultTurnContextBuilder),
        Box::new(DefaultTurnTelemetryBuilder),
    );
    runtime.set_hook_executor_for_test(Box::new(FailingHookExecutor));
    let mut descriptor =
        observe_hook_descriptor("observe.degrade-failure", 10, TurnHookPoint::ModelCallStart);
    descriptor.default_failure_policy = HookFailurePolicy::Degrade;
    descriptor.allowed_failure_policies =
        vec![HookFailurePolicy::Ignore, HookFailurePolicy::Degrade];
    runtime
        .register_hook_descriptor(descriptor)
        .expect("register degrade hook");

    let outcome = runtime.dispatch_hook_trace_records(TurnHookPoint::ModelCallStart);
    let traces = outcome.trace_records;
    assert!(outcome.fail_turn_error.is_none());

    assert_eq!(traces.len(), 1);
    assert_eq!(traces[0].hook_name, "observe.degrade-failure");
    assert!(traces[0]
        .summary
        .contains("hook execution failed under Degrade"));
}

#[test]
fn consecutive_failure_error_message_includes_tool_code_and_details() {
    let message = build_consecutive_tool_failure_error(
        3,
        "workspace_read_file",
        "invalid_path",
        "{\"error\":{\"code\":\"invalid_path\",\"message\":\"路径不存在\"}}",
    );
    assert!(message.contains("workspace_read_file"));
    assert!(message.contains("invalid_path"));
    assert!(message.contains("路径不存在"));
    assert!(message.contains("PONY_AGENT_MAX_CONSECUTIVE_TOOL_FAILURES_PER_TURN"));
}

// ─────────────────────────────────────────────────────────────────────────────
// 同签名重复工具调用闸（`BTreeSet` 判重 → 计数判重）：契约矩阵 C1/C2/C4/C5 的单元锁定。
//
// 这些用例是**红相冻结**用例：src 侧此刻是空桩（`unimplemented!()`），必须真实失败；
// Executor 填实现后必须全部转绿，且**不得**修改本文件（测试分权底线）。
// ─────────────────────────────────────────────────────────────────────────────

/// C4 文案契约：事实陈述（「完全相同」+ 精确比较口径）、不再出现「近似」、
/// 含实际次数与上限文本、且指明是哪个工具被拦。
#[test]
fn duplicate_tool_call_error_states_exact_match_with_actual_counts() {
    // Arrange：一个同参被拦下的读类调用。occurrences=3（本次是第 3 次）、limit=2（允许 2 次）。
    let call = ToolCall {
        call_id: Some("call_duplicate".to_string()),
        name: "workspace_read_file".to_string(),
        arguments: json!({ "path": "tauri.conf.json", "description": "读取文件" }),
        plan: None,
    };

    // Act
    let message = build_duplicate_tool_call_error(&call, 3, 2);

    // Assert：四条硬项 + 工具名 + 两条**语义位置**断言。出路段落的措辞不锁死（由 Executor 润色），
    // 只锁契约矩阵 C4 的①②③④四条可判定事实。
    assert!(
        message.contains("完全相同"),
        "文案必须声明比较口径是「完全相同」，实际={message}"
    );
    assert!(
        !message.contains("近似"),
        "文案不得再出现「近似」：判定是归一化参数的精确相等，实际={message}"
    );
    assert!(
        message.contains("workspace_read_file"),
        "文案必须指明是哪个工具被拦，实际={message}"
    );
    assert!(
        message.contains('3'),
        "文案必须给出本次是第几次调用（occurrences=3），实际={message}"
    );
    assert!(
        message.contains('2'),
        "文案必须给出允许次数上限（limit=2），实际={message}"
    );
    // AMEND-2-4（L3-B 变异实证）：只锁 `contains('3')`/`contains('2')` 时，把
    // occurrences 与 limit 两个入参**互换**的变异仍能通过（两个数字都在文案里）。
    // 因此必须锁住数字的**语义位置**：次数落在「已第 N 次」、上限落在「最多允许 L 次」。
    assert!(
        message.contains("已第 3 次"),
        "本次是第几次必须落在「已第 N 次」的语义位置（occurrences=3），实际={message}"
    );
    assert!(
        message.contains("最多允许 2 次"),
        "允许上限必须落在「最多允许 L 次」的语义位置（limit=2），实际={message}"
    );
}

/// 回归（trace `38590d52…` 实证）：重复工具调用的「冗余恢复」请求必须保留**完整**
/// transcript（system 前缀 + 历史对话 + 本轮 hops），不得塌缩成 `[当前 user] + hops`。
///
/// 旧实现把 `native_messages` 整体替换为 transcript 前缀，而 native 流程下 provider 直接
/// 把该字段当 messages ⇒ 末轮回答丢失 system prompt 与全部历史（实测 input 18896 → 2311、
/// cache_read=0）。本用例锁定「恢复请求前缀 == 正常 follow-up 前缀」这一不变量。
///
/// 计数闸适配（契约矩阵 C1/C2）：默认允许 2 次执行 ⇒ 需要**第 3 个**同参 tool_call 才命中闸，
/// 故队列为 3 个同参决策响应 + 1 个恢复作答；前缀比对基准随之为第 3 次请求（= 产出被拦调用的
/// 那次 follow-up 请求，其 messages 与本轮累计上下文逐字一致）。
#[test]
fn duplicate_tool_recovery_request_keeps_full_context() {
    let duplicate_args = "{\"path\":\"tauri.conf.json\"}";
    let server = MockHttpServer::start(vec![
        sse_response(&[json!({
            "choices": [
                {
                    "delta": {
                        "reasoning_content": "先读取配置文件。",
                        "tool_calls": [
                            {
                                "index": 0,
                                "id": "call_workspace_read_file",
                                "type": "function",
                                "function": {
                                    "name": "workspace_read_file",
                                    "arguments": duplicate_args
                                }
                            }
                        ]
                    }
                }
            ]
        })]),
        sse_response(&[json!({
            "choices": [
                {
                    "delta": {
                        "reasoning_content": "还想重复读取同一个文件。",
                        "tool_calls": [
                            {
                                "index": 0,
                                "id": "call_workspace_read_file_again",
                                "type": "function",
                                "function": {
                                    "name": "workspace_read_file",
                                    "arguments": duplicate_args
                                }
                            }
                        ]
                    }
                }
            ]
        })]),
        sse_response(&[json!({
            "choices": [
                {
                    "delta": {
                        "reasoning_content": "第三次同参读取同一文件。",
                        "tool_calls": [
                            {
                                "index": 0,
                                "id": "call_workspace_read_file_third",
                                "type": "function",
                                "function": {
                                    "name": "workspace_read_file",
                                    "arguments": duplicate_args
                                }
                            }
                        ]
                    }
                }
            ]
        })]),
        sse_response(&[json!({
            "choices": [
                {
                    "delta": {
                        "content": "根据已读取的内容，tauri.conf.json 中 productName 是 Pony Agent。"
                    }
                }
            ]
        })]),
    ]);
    let mut runtime = build_runtime_for_test(test_provider_selection(server.base_url.clone()));
    let sink = RecordingTurnEventSink::new();

    runtime.start_turn_stream(
        &sink,
        "turn-duplicate-recovery-context".to_string(),
        TurnInput {
            message: "读取 tauri.conf.json 并回答 productName".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("stream-duplicate-recovery-context".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            harness_mode: None,
        },
    );

    let requests = server.finish();
    assert_eq!(
        requests.len(),
        4,
        "计数闸口径：decision + 2 次放行执行的 follow-up + recovery 请求"
    );

    let messages_of = |raw: &str, label: &str| -> Vec<Value> {
        let body: Value = serde_json::from_str(raw)
            .unwrap_or_else(|e| panic!("{label} request should be json: {e}"));
        body.get("messages")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_else(|| panic!("{label} request should carry messages"))
    };
    let decision_messages = messages_of(&requests[0], "decision");
    let followup_messages = messages_of(&requests[2], "followup");
    let recovery_messages = messages_of(&requests[3], "recovery");

    assert_eq!(
        decision_messages
            .first()
            .and_then(|message| message.get("role"))
            .and_then(Value::as_str),
        Some("system"),
        "决策请求首条消息必须是 system 前缀（否则本用例失去判定意义）"
    );
    assert_eq!(
        recovery_messages.len(),
        followup_messages.len() + 2,
        "恢复请求 = 完整 transcript + 被阻断 assistant + 合成 tool result；followup={} recovery={}",
        followup_messages.len(),
        recovery_messages.len()
    );
    assert_eq!(
        &recovery_messages[..followup_messages.len()],
        &followup_messages[..],
        "恢复请求前缀必须与正常 follow-up 完全一致（system/历史/本轮用户输入不得丢失）"
    );

    let blocked = &recovery_messages[followup_messages.len()];
    assert_eq!(
        blocked.get("role").and_then(Value::as_str),
        Some("assistant"),
        "恢复请求倒数第二条必须是被阻断的 assistant 消息"
    );
    assert!(
        blocked
            .get("tool_calls")
            .and_then(Value::as_array)
            .map(|calls| !calls.is_empty())
            .unwrap_or(false),
        "被阻断的 assistant 消息必须保留 tool_calls（否则 tool result 无对应调用）"
    );
    let synthetic = &recovery_messages[followup_messages.len() + 1];
    assert_eq!(
        synthetic.get("role").and_then(Value::as_str),
        Some("tool")
    );
    assert!(
        synthetic
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .contains("blocked_redundant_followup"),
        "合成 tool result 必须携带 blocked_redundant_followup 语义"
    );
    assert!(
        recovery_messages.iter().any(|message| {
            message.get("role").and_then(Value::as_str) == Some("user")
                && message
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .contains("读取 tauri.conf.json 并回答 productName")
        }),
        "恢复请求必须仍携带本轮用户输入"
    );
}

/// P1-3：同一工具连续失败（入参/错误码都不同）必须止损——既有指纹闸拦不住这种打转。
///
/// 真实 trace `dab6a42e…`：`JobOutput` 连续失败 5 次（参数各异）而回合继续跑，最终 942s / 71 次调用。
#[test]
fn same_tool_consecutive_failures_stop_turn_even_with_different_arguments() {
    let _limit = SameToolFailureOverrideGuard::set(4);
    struct AlwaysFailingExecutor;
    impl crate::agent::tools::ToolExecutor for AlwaysFailingExecutor {
        fn execute(&self, call: &ToolCall) -> crate::agent::tools::ToolResult {
            crate::agent::tools::ToolResult {
                tool_name: call.name.clone(),
                status: "error".to_string(),
                output: json!({
                    "ok": false,
                    "tool": call.name,
                    "error": {
                        "code": "invalid_job_id",
                        "message": "任务句柄无效或权限受限，无法继续读取。"
                    }
                })
                .to_string(),
                duration_ms: 1,
                images: Vec::new(),
            }
        }
    }

    // 5 个「同一工具、不同入参」的决策：三元组指纹每次都不同，只有工具级计数能拦住。
    let server = MockHttpServer::start(vec![
        json_response(decision_tool_call(
            "workspace_read_file",
            json!({ "path": "a.txt", "description": "尝试一" }),
        )),
        json_response(decision_tool_call(
            "workspace_read_file",
            json!({ "path": "b.txt", "description": "尝试二" }),
        )),
        json_response(decision_tool_call(
            "workspace_read_file",
            json!({ "path": "c.txt", "description": "尝试三" }),
        )),
        json_response(decision_tool_call(
            "workspace_read_file",
            json!({ "path": "d.txt", "description": "尝试四" }),
        )),
        json_response(decision_tool_call(
            "workspace_read_file",
            json!({ "path": "e.txt", "description": "尝试五" }),
        )),
    ]);
    let runtime = build_runtime_for_test_with_tool_executor(
        test_provider_selection(server.base_url.clone()),
        Box::new(AlwaysFailingExecutor),
    );

    let result = runtime.run_turn(TurnInput {
        message: "读取不存在的文件".to_string(),
        display_message: None,
        provider_id: None,
        model_id: None,
        reasoning_effort: None,
        workspace_mode: None,
        tool_authorization_mode: None,
        session_id: Some("same-tool-consecutive-failure".to_string()),
        node_id: None,
        history: Vec::new(),
        images: Vec::new(),
        workspace_id: None,
            harness_mode: None,
    });

    let requests = server.finish();
    assert_eq!(
        requests.len(),
        max_consecutive_same_tool_failures_per_turn(),
        "第 N 次同工具失败后必须立刻止损，不得继续 follow-up"
    );
    assert!(
        result.phase != "ready",
        "止损必须以失败相位收口，实际 phase={}",
        result.phase
    );
    assert!(
        result.assistant_message.contains("workspace_read_file")
            || result.assistant_message.contains("连续失败"),
        "错误文案必须指明是同一工具连续失败：{}",
        result.assistant_message
    );
}

#[test]
fn persisted_timeline_records_real_kind_shaped_error_instead_of_description() {
    // 真实主路径形状：telemetry 写入 ToolError 序列化 {kind, message}。
    let activity = pa100_failed_activity(
        "tool-read",
        "workspace_read_file_segment",
        "error",
        Some(json!({
            "kind": "invalid_arguments",
            "message": "unexpected argument `startLine` at `$`"
        })),
    );
    let timeline = pa100_build_timeline(vec![activity]);

    let call_tool = &timeline[3];
    assert_eq!(call_tool.kind, "call_tool");
    assert_eq!(call_tool.state, "error");
    // 描述文本仍留在 text 字段；error 字段必须是真实错误。
    assert_eq!(
        call_tool.text.as_deref(),
        Some("workspace_read_file_segment 的中文描述文本")
    );
    let error_text = call_tool.error.as_deref().expect("structured error");
    assert!(error_text.contains("invalid_arguments"), "{error_text}");
    assert!(error_text.contains("startLine"), "{error_text}");
    assert_ne!(error_text, call_tool.text.as_deref().unwrap_or_default());

    let return_result = &timeline[4];
    assert_eq!(return_result.kind, "return_result");
    assert_eq!(return_result.state, "error");
    assert_eq!(return_result.error.as_deref(), call_tool.error.as_deref());
}

#[test]
fn persisted_timeline_error_extracts_code_and_string_shapes() {
    // DispatchError into_outcome 形状：{code, message}。
    let code_shape = pa100_failed_activity(
        "tool-read-code",
        "workspace_gather_context",
        "error",
        Some(json!({
            "code": "invalid_arguments",
            "message": "schema forbids additional properties"
        })),
    );
    // projection 折叠形状：纯字符串。
    let string_shape = pa100_failed_activity(
        "tool-read-string",
        "workspace_search_text",
        "error",
        Some(Value::String("upstream provider exploded".to_string())),
    );

    let timeline = pa100_build_timeline(vec![code_shape, string_shape]);
    // 两个失败活动各占一组 model+tool+return 条目。
    assert_eq!(
        timeline[3].error.as_deref(),
        Some("invalid_arguments: schema forbids additional properties")
    );
    assert_eq!(
        timeline[6].error.as_deref(),
        Some("upstream provider exploded")
    );
}

#[test]
fn persisted_timeline_populates_error_for_aborted_without_flipping_state() {
    let activity = pa100_failed_activity(
        "tool-read-aborted",
        "workspace_read_file_segment",
        "aborted",
        Some(json!({
            "kind": "batch_aborted",
            "message": "sibling failure aborted this child"
        })),
    );
    let timeline = pa100_build_timeline(vec![activity]);

    let call_tool = &timeline[3];
    // state 判定维持原语义（仅 error 翻转），但 aborted 的错误信息不再丢失。
    assert_eq!(call_tool.state, "completed");
    assert_eq!(
        call_tool.error.as_deref(),
        Some("batch_aborted: sibling failure aborted this child")
    );
}

#[test]
fn persisted_timeline_leaves_error_none_when_no_structured_error_present() {
    // 无结构化错误时回退 None——刻意不回退 description，
    // 避免「错误」栏重复展示描述文本的假象（PA-100 审核裁决）。
    let activity = pa100_failed_activity("tool-read-bare", "workspace_read_file", "error", None);
    let timeline = pa100_build_timeline(vec![activity]);

    assert_eq!(timeline[3].state, "error");
    assert_eq!(timeline[3].error, None);
}

/// PA-100 审核 A 缺失测试②：错误文本 300 字符截断边界（含多字节字符按字符计）。
#[test]
fn activity_error_text_truncates_at_300_chars_by_char_count() {
    use crate::agent::runtime::trace_timeline::turn_tool_activity_error_text;

    // 仅 message、无 kind/code：返回文本即 message 本身，便于精确对齐边界。
    let exactly_300 = "错".repeat(300);
    let ok_activity = pa100_failed_activity(
        "t-ok",
        "workspace_read_file",
        "error",
        Some(json!({ "message": exactly_300 })),
    );
    let ok_text = turn_tool_activity_error_text(&ok_activity).expect("within limit");
    assert_eq!(ok_text.chars().count(), 300);
    assert!(!ok_text.ends_with('…'));

    let over_activity = pa100_failed_activity(
        "t-over",
        "workspace_read_file",
        "error",
        Some(json!({ "code": "invalid_arguments", "message": "y".repeat(400) })),
    );
    let over_text = turn_tool_activity_error_text(&over_activity).expect("over limit");
    // "{code}: {message}" 组合后截断到 300 字符 + 省略号。
    assert!(over_text.starts_with("invalid_arguments: "));
    assert_eq!(over_text.chars().count(), 301);
    assert!(over_text.ends_with('…'));
}

#[test]
fn empty_tool_call_with_nonempty_arguments_still_repairable_or_error() {
    use crate::agent::runtime::stream_support::normalize_tool_directive;
    use crate::agent::tools::ToolCall;

    // 可修复：带 path 参数应修名为 workspace_read_file。
    let repaired = normalize_tool_directive(
        ToolCall {
            call_id: None,
            name: "".to_string(),
            arguments: json!({"path": "src/lib.rs"}),
            plan: None,
        },
        None,
        "",
        None,
        None,
    )
    .expect("带参数的空名调用应可修复");
    assert_eq!(
        repaired.tool_call.expect("应修复出工具名").name,
        "workspace_read_file"
    );

    // 不可修复的非空参数仍报错（保持原有严格行为）。
    assert!(normalize_tool_directive(
        ToolCall {
            call_id: None,
            name: "".to_string(),
            arguments: json!({"weird": 1}),
            plan: None,
        },
        None,
        "",
        None,
        None,
    )
    .is_err());
}

/// PA-100 审核 A 缺失测试③：progress builder 与 persisted builder 的错误提取
/// 必须同构（turn_stream 生产路径仍在使用前者）。
#[test]
fn progress_timeline_records_real_tool_error_like_persisted_builder() {
    let provider_meta = ProviderEventMeta {
        requested_name: "商汤Token Plan".to_string(),
        provider_name: "商汤Token Plan".to_string(),
        protocol: "openai-completions".to_string(),
        model: "deepseek-v4-flash".to_string(),
        context_window_tokens: None,
    };
    let observation = BuildContextObservation {
        request_format: "openai-completions".to_string(),
        message_count: 9,
        image_count: 0,
        tool_count: 20,
        temperature: 0.0,
        max_output_tokens: 65536,
        stable_prefix_text: String::new(),
        semi_stable_context_text: String::new(),
        volatile_input_text: "user: q".to_string(),
        prefix_mutation_reasons: Vec::new(),
        context_refresh_reason: None,
        instruction_scope_sources: Vec::new(),
        conversation_carry_mode: None,
        request_messages_text: "user: q".to_string(),
        tool_definitions_text: "Read(path)".to_string(),
    };
    let activity = pa100_failed_activity(
        "tool-read-progress",
        "workspace_read_file_segment",
        "error",
        Some(json!({
            "kind": "invalid_arguments",
            "message": "unexpected argument `startLine`"
        })),
    );

    let timeline = build_stream_progress_trace_timeline(
        "tauri_adapter.rs是什么？",
        &provider_meta,
        None,
        None,
        &observation,
        std::slice::from_ref(&activity),
        &[ModelHopTraceContent {
            text: "hop".to_string(),
            reasoning_content: None,
        }],
        None,
        None,
        None,
        "calling_tool",
    );

    let tool_entry = timeline
        .iter()
        .find(|entry| entry.kind == "call_tool")
        .expect("progress call_tool entry");
    assert_eq!(tool_entry.state, "error");
    assert_eq!(
        tool_entry.error.as_deref(),
        Some("invalid_arguments: unexpected argument `startLine`")
    );
    let return_entry = timeline
        .iter()
        .find(|entry| entry.kind == "return_result")
        .expect("progress return_result entry");
    assert_eq!(return_entry.error.as_deref(), tool_entry.error.as_deref());
}

#[test]
fn registry_resource_tool_returns_not_found_error_for_unknown_capability() {
    let runtime = build_runtime_for_test(test_provider_selection("http://localhost".to_string()));

    let (tool_result, invocation_record, _) = runtime.execute_registered_tool_call(&ToolCall {
        call_id: None,
        name: "MCPResource".to_string(),
        arguments: json!({
            "capabilityId": "mcp:resource:missing"
        }),
        plan: None,
    });

    assert_eq!(tool_result.status, "error");
    let payload =
        serde_json::from_str::<Value>(&tool_result.output).expect("resource missing output json");
    assert_eq!(
        payload.get("requestedCapabilityId").and_then(Value::as_str),
        Some("mcp:resource:missing")
    );
    assert_eq!(
        payload
            .get("error")
            .and_then(|error| error.get("code"))
            .and_then(Value::as_str),
        Some("capability_not_found")
    );
    assert_eq!(
        invocation_record.failure_kind.as_deref(),
        Some("capability_not_found")
    );
}

#[test]
fn governed_ask_host_answer_resumes_injects_unique_terminal_result_with_original_call_id() {
    crate::agent::runtime_helper::TestRuntimeGuard::leak();
    let workspace = temp_workspace_dir("ask-resume-loop");
    let executor = build_governed_executor(Some(workspace.clone()), None);
    let mut store = GraphRunStore::new();
    GraphRunner::new().start_run(
        &mut store,
        GraphEngine::new("state-machine-v1").start_run(
            "run-ask-resume",
            "ask resume flow",
            Some("session-ask-resume"),
        ),
    );
    let store_arc = Arc::new(Mutex::new(store));
    let server = MockHttpServer::start(Vec::new());
    let mut runtime = AgentRuntime::with_dependencies(
        SessionStore::memory_only(),
        Box::new(StaticResolver {
            selection: test_chat_provider_selection(server.base_url.clone()),
        }),
        Box::new(executor),
        Box::new(ForcedToolPlanner {
            tool_name: "Ask".to_string(),
            arguments: json!({ "question": "确认？", "description": "test" }),
        }),
        Box::new(DefaultTurnContextBuilder),
        Box::new(DefaultTurnTelemetryBuilder),
    );
    runtime.set_graph_run_store(Arc::clone(&store_arc));

    let result = runtime.run_turn_with_facts(
        TurnInput {
            message: "ask resume test".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("session-ask-resume".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            harness_mode: None,
        },
        RunTurnFacts {
            run_id: Some("run-ask-resume".to_string()),
            turn_id: Some("turn-ask-resume-1".to_string()),
            workspace_root: Some(workspace.display().to_string()),
            turn_kind: None,
        },
    );
    assert_eq!(result.phase, SUSPENDED_TURN_PHASE);

    let dispatcher = runtime
        .governed_dispatcher()
        .expect("governed dispatcher must be present");
    let pending = dispatcher.pending_requests();
    assert_eq!(pending.len(), 1);
    let request_id = pending[0].request_id.clone();
    let expected_version = pending[0].version;

    // Host answers the Ask via the shared dispatcher.
    let authorization = crate::agent::dispatcher::ControlRequestAuthorization::for_request(
        &pending[0],
        Some(json!("确认继续")),
    );
    let consumed = dispatcher
        .answer_control_request(&request_id, &authorization)
        .expect("answer must succeed on shared dispatcher");
    assert_eq!(consumed.request.state, PendingControlRequestState::Consumed);
    assert_eq!(
        consumed.answer.as_ref().and_then(Value::as_str),
        Some("确认继续")
    );

    // Graph resume injects exactly one terminal result for the original call_id.
    let mut store = store_arc.lock().unwrap();
    let outcome = GraphRunner::new()
        .resume_ask_wait(
            &mut store,
            "run-ask-resume",
            &request_id,
            expected_version,
            json!("确认继续"),
        )
        .expect("graph resume must succeed");
    assert_eq!(outcome.call_id, pending[0].call_id);
    assert_eq!(
        outcome.terminal_result["output"]["answer"].as_str(),
        Some("确认继续")
    );
    assert_eq!(
        outcome.terminal_result["toolCallId"].as_str(),
        Some(pending[0].call_id.as_str())
    );
    assert!(GraphRunner::new()
        .list_ask_waits(&store, "run-ask-resume")
        .is_empty());
    drop(store);

    // The provider was never called (no follow-up after suspension).
    let requests = server.finish();
    assert!(
        requests.is_empty(),
        "provider should not have been called: {requests:?}"
    );
}

#[test]
fn governed_ask_resume_injects_terminal_result_into_next_turn_provider_context() {
    // PA-076 phase-4 P0: after the host answers a bound Ask and the graph resumes
    // (run -> Ready), the NEXT turn's provider request must carry the original assistant
    // tool-call + the terminal tool result (the answer) — injected as a completed tool
    // round, not a fresh user turn. The injection is one-shot.
    crate::agent::runtime_helper::TestRuntimeGuard::leak();
    let workspace = temp_workspace_dir("ask-resume-inject-provider");
    let executor = build_governed_executor(Some(workspace.clone()), None);
    let mut store = GraphRunStore::new();
    GraphRunner::new().start_run(
        &mut store,
        GraphEngine::new("state-machine-v1").start_run(
            "run-ask-inject",
            "ask inject flow",
            Some("session-ask-inject"),
        ),
    );
    let store_arc = Arc::new(Mutex::new(store));
    // The resumed turn reaches the provider exactly once and receives a text completion.
    // wave-36 PA-139：本端口在 turn 1（ask 挂起，不发 provider 请求）与 resume 之间存在
    // 时间窗，并行负载下其它用例的杂散连接可能提前消费队列里唯一的响应，导致 resume 的
    // 真实请求只能拿到 503×5。归属校验：实测线缆体只含 provider-native transcript 回放
    // （注入的 assistant tool-call + tool result 对，不含 system/session 元数据），故以
    // 本用例特有的注入 call id `forced-ask-call` 作为判据——杂散连接（如空白 {}、其它
    // 用例形态）不匹配即 503 且不消费队列。
    let server = MockHttpServer::start_with_predicate(
        vec![json_completion("好的，我已经看到你的回答，继续。")],
        std::sync::Arc::new(|body: &str| body.contains("forced-ask-call")),
    );
    let mut runtime = AgentRuntime::with_dependencies(
        SessionStore::memory_only(),
        Box::new(StaticResolver {
            selection: test_chat_provider_selection(server.base_url.clone()),
        }),
        Box::new(executor),
        Box::new(AskOnceThenDeferPlanner {
            tool_name: "Ask".to_string(),
            arguments: json!({ "question": "继续吗？", "description": "test" }),
            ask_forced: std::sync::atomic::AtomicBool::new(false),
        }),
        Box::new(DefaultTurnContextBuilder),
        Box::new(DefaultTurnTelemetryBuilder),
    );
    runtime.set_graph_run_store(Arc::clone(&store_arc));

    // Turn 1: the planner forces the Ask tool -> dispatcher persists -> turn suspends and
    // the run is bound to WaitingUser. The provider is never called.
    let suspended = runtime.run_turn_with_facts(
        TurnInput {
            message: "start the ask flow".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("session-ask-inject".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            harness_mode: None,
        },
        RunTurnFacts {
            run_id: Some("run-ask-inject".to_string()),
            turn_id: Some("turn-ask-inject-1".to_string()),
            workspace_root: Some(workspace.display().to_string()),
            turn_kind: None,
        },
    );
    assert_eq!(suspended.phase, SUSPENDED_TURN_PHASE);

    // Host answers through the shared dispatcher (CAS consumes the pending request).
    let dispatcher = runtime
        .governed_dispatcher()
        .expect("governed dispatcher must be present");
    let pending = dispatcher.pending_requests();
    assert_eq!(pending.len(), 1);
    let request_id = pending[0].request_id.clone();
    let expected_version = pending[0].version;
    let original_call_id = pending[0].call_id.clone();
    let authorization = crate::agent::dispatcher::ControlRequestAuthorization::for_request(
        &pending[0],
        Some(json!("继续执行")),
    );
    dispatcher
        .answer_control_request(&request_id, &authorization)
        .expect("answer must succeed on shared dispatcher");

    // Graph resume: run -> Ready and exactly one injection is persisted for the original
    // call id (the next turn consumes it).
    {
        let mut store = store_arc.lock().unwrap();
        let outcome = GraphRunner::new()
            .resume_ask_wait(
                &mut store,
                "run-ask-inject",
                &request_id,
                expected_version,
                json!("继续执行"),
            )
            .expect("graph resume must succeed");
        assert_eq!(outcome.call_id, original_call_id);
        assert_eq!(
            outcome.terminal_result["output"]["answer"].as_str(),
            Some("继续执行")
        );
        let run = store.load_run("run-ask-inject").expect("run present");
        assert_eq!(run.phase, GraphRunPhase::Ready);
        assert!(
            store.peek_ask_injection("run-ask-inject").is_some(),
            "the resume must persist the one-shot injection"
        );
    }

    // Turn 2: the resumed run consumes the one-shot injection. The provider request must
    // contain the original assistant tool-call + the terminal tool result (the answer).
    let resumed = runtime.run_turn_with_facts(
        TurnInput {
            message: "continue after the answer".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("session-ask-inject".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            harness_mode: None,
        },
        RunTurnFacts {
            run_id: Some("run-ask-inject".to_string()),
            turn_id: Some("turn-ask-inject-2".to_string()),
            workspace_root: Some(workspace.display().to_string()),
            turn_kind: None,
        },
    );
    assert_ne!(
        resumed.phase, SUSPENDED_TURN_PHASE,
        "the resumed turn must not suspend again"
    );

    // The injection is one-shot: consumed (gone) after the resumed turn.
    assert!(
        store_arc
            .lock()
            .unwrap()
            .peek_ask_injection("run-ask-inject")
            .is_none(),
        "the injection must be consumed exactly once"
    );

    // The single provider request carries the injected pair.
    let requests = server.finish();
    assert_eq!(
        requests.len(),
        1,
        "provider should be called exactly once for the resumed turn: {requests:?}"
    );
    let body: Value = serde_json::from_str(&requests[0]).expect("request body json");
    let messages = body["messages"].as_array().expect("messages array");
    let assistant_index = messages
        .iter()
        .position(|message| {
            message.get("role").and_then(Value::as_str) == Some("assistant")
                && message
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .is_some_and(|calls| {
                        calls.iter().any(|call| {
                            call.get("id").and_then(Value::as_str)
                                == Some(original_call_id.as_str())
                        })
                    })
        })
        .expect("the original assistant tool-call must be injected into the request");
    let tool_result_index = messages
        .iter()
        .position(|message| {
            message.get("role").and_then(Value::as_str) == Some("tool")
                && message.get("tool_call_id").and_then(Value::as_str)
                    == Some(original_call_id.as_str())
                && message
                    .get("content")
                    .and_then(Value::as_str)
                    .is_some_and(|content| content.contains("继续执行"))
        })
        .expect("the terminal tool result with the answer must be injected into the request");
    assert!(
        tool_result_index > assistant_index,
        "the tool result must follow the assistant tool-call"
    );
}

/// D3a ③：批内出现 Ask（`ToolKind::Interactive`）⇒ 执行到 Ask 即悬挂，**剩余调用不执行**。
#[test]
fn run_turn_stops_batch_at_interactive_ask_and_leaves_remaining_calls_unexecuted() {
    let server = MockHttpServer::start(vec![json_response(decision_tool_calls_batch(&[
        ("workspace_list_files", json!({"path": ".", "limit": 40})),
        ("ask_user", json!({"question": "继续吗？"})),
        ("workspace_read_file", json!({"path": "tauri.conf.json"})),
    ]))]);
    let executed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let runtime = build_runtime_for_test_with_tool_executor(
        test_provider_selection(server.base_url.clone()),
        Box::new(AskPendingToolExecutor {
            executed: Arc::clone(&executed),
        }),
    );

    let result = runtime.run_turn(TurnInput {
        message: "先看目录，再问我，最后读配置。".to_string(),
        display_message: None,
        provider_id: None,
        model_id: None,
        reasoning_effort: None,
        workspace_mode: None,
        tool_authorization_mode: None,
        session_id: Some("sync-batch-ask-terminator".to_string()),
        node_id: None,
        history: Vec::new(),
        images: Vec::new(),
        workspace_id: None,
            harness_mode: None,
    });
    let request_bodies = server.finish();

    // Ask 之后的第三个调用**不得**执行：执行次数恰为 2（List + ask_user）。
    let recorded = executed.lock().unwrap().clone();
    assert_eq!(
        recorded,
        vec!["workspace_list_files".to_string(), "ask_user".to_string()],
        "批必须在 Ask 处终止，剩余调用不得执行"
    );
    assert!(
        !recorded.iter().any(|name| name == "workspace_read_file"),
        "Ask 之后的调用绝不允许执行，实际 {recorded:?}"
    );

    // 挂起（既非完成也非失败），且没有发出 followup 请求。
    assert_eq!(result.phase, SUSPENDED_TURN_PHASE);
    assert!(result
        .fallback_reason
        .as_deref()
        .is_some_and(|reason| reason.contains("control_outcome_pending")));
    assert_eq!(
        request_bodies.len(),
        1,
        "Ask 挂起后不得再发 followup，实际请求数 {}",
        request_bodies.len()
    );
}

#[test]
fn recover_tool_followup_stream_passes_cancellation_through_without_local_closeout_text() {
    use crate::agent::provider::{ProviderClient, ProviderDecision, ProviderProtocol, ProviderRequest, ProviderResponse, ProviderStreamChunk};
    use crate::agent::tools::{ToolCall, ToolDefinition, ToolResult};
    use pony_tools::stop_escalation::StopReason;
    use std::cell::Cell;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    struct StubRecoveryProvider {
        calls: AtomicUsize,
        protocol: ProviderProtocol,
        error_msg: String,
    }
    impl ProviderClient for StubRecoveryProvider {
        fn requested_name(&self) -> &str { "stub" }
        fn name(&self) -> &str { "stub" }
        fn protocol(&self) -> &ProviderProtocol { &self.protocol }
        fn protocol_label(&self) -> &'static str { "openai_responses" }
        fn model(&self) -> &str { "stub-model" }
        fn temperature(&self) -> f32 { 0.0 }
        fn max_output_tokens(&self) -> u32 { 256 }
        fn decide_with_tools(&self, _: &ProviderRequest, _: &[ToolDefinition]) -> Result<ProviderDecision, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(self.error_msg.clone())
        }
        fn decide_with_tools_stream<F>(&self, _: &ProviderRequest, _: &[ToolDefinition], _: F) -> Result<ProviderDecision, String>
        where
            F: FnMut(ProviderStreamChunk),
        {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(self.error_msg.clone())
        }
        fn continue_with_tool_result(&self, _: &ProviderRequest, _: &[ToolDefinition], _: &mut Vec<Value>, _: Option<&Value>, _: &ToolCall, _: &ToolResult) -> Result<ProviderResponse, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(self.error_msg.clone())
        }
        fn continue_with_tool_result_stream<F>(&self, _: &ProviderRequest, _: &[ToolDefinition], _: &mut Vec<Value>, _: Option<&Value>, _: &ToolCall, _: &ToolResult, _: F) -> Result<ProviderResponse, String>
        where
            F: FnMut(ProviderStreamChunk),
        {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(self.error_msg.clone())
        }
    }

    let context_obs = BuildContextObservation {
        request_format: "openai_responses".to_string(),
        message_count: 1,
        image_count: 0,
        tool_count: 0,
        temperature: 0.0,
        max_output_tokens: 256,
        stable_prefix_text: String::new(),
        semi_stable_context_text: String::new(),
        volatile_input_text: String::new(),
        prefix_mutation_reasons: Vec::new(),
        context_refresh_reason: None,
        instruction_scope_sources: Vec::new(),
        conversation_carry_mode: None,
        request_messages_text: String::new(),
        tool_definitions_text: String::new(),
    };
    let planning_request = ProviderRequest {
        model: "stub-model".to_string(),
        input: Vec::new(),
        native_messages: Vec::new(),
        images: Vec::new(),
        observation: pony_protocol::provider_types::ProviderRequestObservation::default(),
        temperature: 0.0,
        max_output_tokens: 256,
    };
    let hop_records = vec![ToolTurnHopRecord {
        assistant_message: None,
        assistant_output_text: String::new(),
        assistant_reasoning_content: None,
        assistant_reasoning_content_value: None,
        tool_call: ToolCall {
            call_id: Some("call-1".to_string()),
            name: "workspace_run_command".to_string(),
            arguments: json!({"command": "echo hi"}),
            plan: None,
        },
        tool_result: ToolResult {
            tool_name: "workspace_run_command".to_string(),
            status: "ok".to_string(),
            output: "命令在 . 执行完成，退出码为 0。".to_string(),
            duration_ms: 1,
            images: Vec::new(),
        },
    }];
    let blocked_call = hop_records[0].tool_call.clone();
    let first_token = Rc::new(Cell::new(None));
    let started = Instant::now();

    // Case 1: provider returns provider_stream_cancelled -> Cancelled with zero closeout text
    let sink_cancel = RecordingTurnEventSink::new();
    let control_cancel = ExecutionControlRegistry::new();
    let provider_cancel = StubRecoveryProvider {
        calls: AtomicUsize::new(0),
        protocol: ProviderProtocol::OpenAiResponses,
        error_msg: "provider_stream_cancelled: followup_stream: retry aborted by cancellation".to_string(),
    };
    let mut acc_msgs = Vec::new();
    let outcome = recover_tool_followup_completion_stream(
        &sink_cancel, &control_cancel, &provider_cancel, &planning_request, &mut acc_msgs,
        &hop_records, &blocked_call, None, "duplicate tool call", &context_obs,
        "turn-cancel-1", Some("sess-1".to_string()), &first_token, &started,
    );
    assert!(matches!(outcome, StreamToolRecoveryOutcome::Cancelled { .. }), "取消错误必须透传为 Cancelled，不得合成兜底回复");
    assert!(sink_cancel.events.borrow().is_empty(), "取消时不得向 TUI 发送任何本地收口 delta");

    // Case 2: stop already requested before recovery -> immediate Cancelled without calling provider
    let sink_pre = RecordingTurnEventSink::new();
    let control_pre = ExecutionControlRegistry::new();
    control_pre.register_turn("turn-cancel-2", None, None);
    control_pre.request_stop("turn-cancel-2", StopReason::User);
    let provider_pre = StubRecoveryProvider {
        calls: AtomicUsize::new(0),
        protocol: ProviderProtocol::OpenAiResponses,
        error_msg: "should_not_be_called".to_string(),
    };
    let mut acc_msgs_pre = Vec::new();
    let outcome_pre = recover_tool_followup_completion_stream(
        &sink_pre, &control_pre, &provider_pre, &planning_request, &mut acc_msgs_pre,
        &hop_records, &blocked_call, None, "duplicate tool call", &context_obs,
        "turn-cancel-2", Some("sess-1".to_string()), &first_token, &started,
    );
    assert!(matches!(outcome_pre, StreamToolRecoveryOutcome::Cancelled { .. }));
    assert_eq!(provider_pre.calls.load(Ordering::SeqCst), 0, "已请求停止时不应再发起 recovery 请求");
    assert!(sink_pre.events.borrow().is_empty());

    // Case 3 (control): real upstream failure without cancellation -> still falls back to local closeout
    let sink_err = RecordingTurnEventSink::new();
    let control_err = ExecutionControlRegistry::new();
    let provider_err = StubRecoveryProvider {
        calls: AtomicUsize::new(0),
        protocol: ProviderProtocol::OpenAiResponses,
        error_msg: "upstream 503 service unavailable".to_string(),
    };
    let mut acc_msgs_err = Vec::new();
    let outcome_err = recover_tool_followup_completion_stream(
        &sink_err, &control_err, &provider_err, &planning_request, &mut acc_msgs_err,
        &hop_records, &blocked_call, None, "duplicate tool call", &context_obs,
        "turn-err-1", Some("sess-1".to_string()), &first_token, &started,
    );
    match outcome_err {
        StreamToolRecoveryOutcome::Recovered(recovered) => {
            assert!(recovered.response.output_text.contains("已停止重复探索并进入本地收口"));
            assert!(recovered.response.output_text.contains("upstream 503"));
        }
        StreamToolRecoveryOutcome::Cancelled { .. } => {
            panic!("非取消的真实上游错误应继续保留本地收口兜底");
        }
    }
}
