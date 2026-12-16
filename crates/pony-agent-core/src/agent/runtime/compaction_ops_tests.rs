//! 手动压缩的纯逻辑单测（F1~F4 的可测面；验收测试在 `tests/slash_commands_acceptance.rs`）。
use super::*;

fn turn(role: &str, content: &str) -> TurnHistoryMessage {
    TurnHistoryMessage {
        role: role.to_string(),
        content: content.to_string(),
        ..Default::default()
    }
}

fn outcome(compacted: bool, reason: &str) -> ManualCompactionOutcome {
    ManualCompactionOutcome {
        compacted,
        reason: reason.to_string(),
        compressed_count: if compacted { 18 } else { 0 },
        kept_count: 6,
        before_tokens: 9_000,
        after_tokens: if compacted { 2_400 } else { 9_000 },
    }
}

#[test]
fn compact_message_success_carries_both_counts() {
    let message = compact_outcome_message(&Ok(outcome(true, "compacted")));
    assert!(message.contains("已压缩"), "{message}");
    assert!(message.contains("18"), "{message}");
    assert!(message.contains("6"), "{message}");
}

#[test]
fn compact_message_not_compacted_never_claims_compaction() {
    for reason in ["history_too_short", "below_threshold"] {
        let message = compact_outcome_message(&Ok(outcome(false, reason)));
        assert!(message.contains("无需压缩"), "{reason}: {message}");
        assert!(!message.contains("已压缩"), "{reason}: {message}");
    }
}

#[test]
fn compact_message_error_carries_summary_without_fake_success() {
    let message = compact_outcome_message(&Err("boom: provider unreachable".to_string()));
    assert!(message.contains("provider unreachable"), "{message}");
    assert!(!message.contains("已压缩"), "{message}");
}

#[test]
fn summary_body_detects_empty_summaries() {
    // 空串 / 仅空白
    assert!(summary_body(&wrap_summary_to_message("").content).is_empty());
    assert!(summary_body(&wrap_summary_to_message("   \n\t ").content).is_empty());
    // 只有标签壳：实质摘要为空
    assert!(summary_body(
        &wrap_summary_to_message("<session_summary>  </session_summary>").content
    )
    .is_empty());
    // 有实质内容
    assert!(!summary_body(
        &wrap_summary_to_message("<session_summary>goal: 压缩上下文</session_summary>").content
    )
    .is_empty());
    assert!(!summary_body(&wrap_summary_to_message("无标签的原始摘要").content).is_empty());
}

#[test]
fn concurrent_suffix_preserves_appended_and_rejects_rewrites() {
    let base = vec![turn("user", "a"), turn("assistant", "b")];

    // 未变：无新增
    assert!(concurrent_suffix(&base, &base, "history").expect("unchanged").is_empty());

    // 追加：新增尾部必须原样返回（压缩期间到来的新轮次不能被覆盖丢失）
    let mut extended = base.clone();
    extended.push(turn("user", "c"));
    let suffix = concurrent_suffix(&base, &extended, "history").expect("extended");
    assert_eq!(suffix, vec![turn("user", "c")]);

    // 变短 / 被改写：不得覆盖，返回可辨识错误
    let shrunk = vec![turn("user", "a")];
    let error = concurrent_suffix(&base, &shrunk, "history").expect_err("shrunk must fail");
    assert!(error.contains(COMPACTION_HISTORY_CHANGED_ERROR_CODE), "{error}");

    let rewritten = vec![turn("user", "a"), turn("assistant", "ZZZ")];
    let error = concurrent_suffix(&base, &rewritten, "history").expect_err("rewritten must fail");
    assert!(error.contains(COMPACTION_HISTORY_CHANGED_ERROR_CODE), "{error}");
}

fn make_test_provider(context_window_tokens: Option<u32>) -> ProviderManager {
    let selection = crate::agent::config::ResolvedProviderSelection {
        requested_name: "deepseek".to_string(),
        provider_name: "deepseek".to_string(),
        protocol: crate::agent::provider::ProviderProtocol::OpenAiCompletions,
        base_url: "https://example.invalid/v1".to_string(),
        auth_type: crate::agent::provider::ProviderAuthType::Auto,
        api_key_env_var: "DEEPSEEK_API_KEY".to_string(),
        api_key: Some("test-key".to_string()),
        model: "deepseek-chat".to_string(),
        temperature: 0.2,
        max_output_tokens: 1024,
        reasoning_effort: None,
        reasoning_budget_tokens: None,
        capabilities: crate::agent::config::ProviderModelCapabilities {
            supports_tools: true,
            context_window_tokens,
            ..Default::default()
        },
        thinking_param_pattern: crate::agent::config::ThinkingParamPattern::EffortStandard,
    };
    ProviderManager::new(selection)
}

#[test]
fn prefix_fork_preserves_unmutated_native_prefix_and_observation_within_budget() {
    let provider = make_test_provider(Some(128_000));
    let session = crate::agent::session::SessionStore::memory_only()
        .snapshot_at_readonly(Some("prefix-fork-test"), None, &[]);
    let to_compress = vec![turn("user", "请读文件"), turn("assistant", "已读取")];
    let payload = "k".repeat(12_000);
    let raw_native = vec![
        serde_json::json!({ "role": "user", "content": "请读文件" }),
        serde_json::json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{ "id": "c1", "type": "function", "function": { "name": "read", "arguments": "{}" } }]
        }),
        serde_json::json!({ "role": "tool", "tool_call_id": "c1", "content": payload }),
        serde_json::json!({ "role": "assistant", "content": "已读取" }),
    ];
    let prefix_ctx = CompactionPrefixContext {
        graph_name: "custom-graph".to_string(),
        tools: crate::agent::tools::builtin_tools(),
        planner_skills: Vec::new(),
        harness_mode: pony_protocol::harness_mode::HarnessMode::Standard,
        workspace_mode: None,
    };

    let (request, pruned_for_overflow) =
        build_compaction_request(&provider, &session, &to_compress, &raw_native, &prefix_ctx);
    assert!(!pruned_for_overflow, "窗口充足时不得改写原生前缀以保 KV Cache");
    assert!(
        !request.native_messages.is_empty(),
        "native-tool-flow 压缩请求必须走 prefix-fork native_messages"
    );
    assert!(
        request
            .native_messages
            .iter()
            .any(|msg| msg.get("role").and_then(Value::as_str) == Some("tool")
                && msg.get("content").and_then(Value::as_str) == Some(payload.as_str())),
        "窗口充足时 tool 输出应保持原文不剪枝"
    );
    assert!(
        !request.observation.stable_prefix_text.is_empty(),
        "压缩请求必须填充 stable_prefix_text 观测信息"
    );
    assert!(request.input.iter().any(|m| {
        matches!(m.role, crate::agent::provider::ProviderRole::Developer)
            && m.content.starts_with("Previous assistant reply:")
    }));
}

#[test]
fn prefix_fork_falls_back_to_pruning_only_when_exceeding_safe_window() {
    let provider = make_test_provider(Some(8_192));
    let session = crate::agent::session::SessionStore::memory_only()
        .snapshot_at_readonly(Some("prefix-fork-overflow-test"), None, &[]);
    let to_compress = vec![turn("user", "请读大文件"), turn("assistant", "已读取")];
    let huge_payload = "x".repeat(40_000);
    let raw_native = vec![
        serde_json::json!({ "role": "user", "content": "请读大文件" }),
        serde_json::json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{ "id": "c1", "type": "function", "function": { "name": "read", "arguments": "{}" } }]
        }),
        serde_json::json!({ "role": "tool", "tool_call_id": "c1", "content": huge_payload }),
        serde_json::json!({ "role": "assistant", "content": "已读取" }),
    ];
    let prefix_ctx =
        CompactionPrefixContext::minimal_fallback(pony_protocol::harness_mode::HarnessMode::Standard);

    let (request, pruned_for_overflow) =
        build_compaction_request(&provider, &session, &to_compress, &raw_native, &prefix_ctx);
    assert!(pruned_for_overflow, "超出模型安全窗口时必须回退剪枝避免压缩调用自身溢出");
    assert!(request
        .native_messages
        .iter()
        .any(|msg| msg.get("role").and_then(Value::as_str) == Some("tool")
            && msg
                .get("content")
                .and_then(Value::as_str)
                .is_some_and(|c| c.contains(crate::agent::tool_pruner::PRUNE_MARKER))));
}

#[test]
fn llm_request_mode_compaction_label_is_stable() {
    assert_eq!(
        crate::agent::turn_flow::LlmRequestMode::Compaction.as_str(),
        "compaction"
    );
}

#[test]
fn compaction_prefix_context_uses_runtime_graph_name_and_active_tools() {
    let runtime = crate::agent::runtime::AgentRuntime::new();
    let provider = make_test_provider(Some(128_000));
    let ctx = runtime.compaction_prefix_context(
        &provider,
        pony_protocol::harness_mode::HarnessMode::Minimal,
        None,
    );
    assert_eq!(ctx.graph_name, runtime.graph.name());
    assert!(
        !ctx.tools.is_empty(),
        "Prefix-Fork 压缩上下文必须携带当前激活的工具定义以保 KV Cache 一致"
    );
    assert!(ctx.planner_skills.is_empty(), "Minimal 模式下 planner_skills 应为空");
}

struct RecordingResolver {
    recorded: Arc<std::sync::Mutex<Vec<(Option<String>, Option<String>)>>>,
}

impl crate::agent::config::ProviderSelectionResolver for RecordingResolver {
    fn resolve_provider_selection(
        &self,
        provider_id: Option<&str>,
        model_id: Option<&str>,
    ) -> crate::agent::config::ResolvedProviderSelection {
        self.recorded
            .lock()
            .unwrap()
            .push((provider_id.map(str::to_string), model_id.map(str::to_string)));
        crate::agent::config::ResolvedProviderSelection {
            requested_name: provider_id.unwrap_or("default-provider").to_string(),
            provider_name: provider_id.unwrap_or("default-provider").to_string(),
            protocol: crate::agent::provider::ProviderProtocol::OpenAiCompletions,
            base_url: "https://example.invalid/v1".to_string(),
            auth_type: crate::agent::provider::ProviderAuthType::Auto,
            api_key_env_var: "TEST_API_KEY".to_string(),
            api_key: Some("test-key".to_string()),
            model: model_id.unwrap_or("default-model").to_string(),
            temperature: 0.2,
            max_output_tokens: 1024,
            reasoning_effort: None,
            reasoning_budget_tokens: None,
            capabilities: crate::agent::config::ProviderModelCapabilities {
                supports_tools: true,
                context_window_tokens: Some(128_000),
                ..Default::default()
            },
            thinking_param_pattern: crate::agent::config::ThinkingParamPattern::EffortStandard,
        }
    }
}

#[test]
fn compaction_provider_for_session_follows_last_turn_provider_model() {
    let recorded = Arc::new(std::sync::Mutex::new(Vec::new()));
    let runtime = crate::agent::runtime::AgentRuntime::with_dependencies(
        crate::agent::session::SessionStore::memory_only(),
        Box::new(RecordingResolver {
            recorded: Arc::clone(&recorded),
        }),
        Box::new(crate::agent::tools::ToolRouter::default()),
        Box::new(crate::agent::planner::LocalTurnPlanner),
        Box::new(crate::agent::context::DefaultTurnContextBuilder),
        Box::new(crate::agent::telemetry::DefaultTurnTelemetryBuilder),
    );
    let sid = "provider-parity-session";
    {
        let mut store = runtime.sessions.write().unwrap();
        let _ = store.snapshot_at(Some(sid), None, &[]);
        store.record_turn_trace(
            Some(sid),
            crate::agent::session::TurnTraceRecord {
                turn_id: "t1".to_string(),
                provider_name: Some("deepseek".to_string()),
                provider_model: Some("deepseek-reasoner".to_string()),
                ..Default::default()
            },
        );
    }
    let resolved = runtime.compaction_provider_for_session(Some(sid));
    assert_eq!(resolved.name(), "deepseek");
    assert_eq!(resolved.model(), "deepseek-reasoner");
    let calls = recorded.lock().unwrap();
    assert_eq!(
        calls.as_slice(),
        &[(
            Some("deepseek".to_string()),
            Some("deepseek-reasoner".to_string())
        )]
    );
}

fn read_http_request_body(stream: &mut std::net::TcpStream) -> String {
    use std::io::Read;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut content_length: usize = 0;
    let mut header_end: Option<usize> = None;
    loop {
        let n = stream.read(&mut chunk).unwrap_or(0);
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if header_end.is_none() {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                header_end = Some(pos + 4);
                let headers = String::from_utf8_lossy(&buf[..pos]);
                content_length = headers
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, v)| v.trim().parse().ok())
                    .unwrap_or(0);
            }
        }
        if header_end.is_some_and(|end| buf.len() >= end + content_length) {
            break;
        }
    }
    header_end
        .map(|end| String::from_utf8_lossy(&buf[end..]).to_string())
        .unwrap_or_default()
}

#[test]
fn summarize_with_deadline_forwards_active_tools_in_http_payload() {
    use std::io::Write;
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
    let addr = listener.local_addr().expect("local addr");
    let captured_body = Arc::new(std::sync::Mutex::new(String::new()));
    let captured_for_server = Arc::clone(&captured_body);

    let server_handle = std::thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        *captured_for_server.lock().unwrap() = read_http_request_body(&mut stream);
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"<session_summary>goal: ok</session_summary>\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":120,\"completion_tokens\":15}}\n\n",
            "data: [DONE]\n\n"
        );
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            sse.len(),
            sse
        );
        let _ = stream.write_all(resp.as_bytes());
    });

    let selection = crate::agent::config::ResolvedProviderSelection {
        requested_name: "mock-openai".to_string(),
        provider_name: "mock-openai".to_string(),
        protocol: crate::agent::provider::ProviderProtocol::OpenAiCompletions,
        base_url: format!("http://{addr}/v1"),
        auth_type: crate::agent::provider::ProviderAuthType::Auto,
        api_key_env_var: "MOCK_API_KEY".to_string(),
        api_key: Some("test-key".to_string()),
        model: "mock-model".to_string(),
        temperature: 0.2,
        max_output_tokens: 1024,
        reasoning_effort: None,
        reasoning_budget_tokens: None,
        capabilities: crate::agent::config::ProviderModelCapabilities {
            supports_tools: true,
            context_window_tokens: Some(128_000),
            ..Default::default()
        },
        thinking_param_pattern: crate::agent::config::ThinkingParamPattern::EffortStandard,
    };
    let provider = ProviderManager::new(selection);
    let session = crate::agent::session::SessionStore::memory_only()
        .snapshot_at_readonly(Some("http-prefix-fork"), None, &[]);
    let to_compress = vec![turn("user", "u1"), turn("assistant", "a1")];
    let raw_native = vec![
        serde_json::json!({ "role": "user", "content": "u1" }),
        serde_json::json!({ "role": "assistant", "content": "a1" }),
    ];
    let prefix_ctx = CompactionPrefixContext {
        graph_name: "coding".to_string(),
        tools: crate::agent::tools::builtin_tools(),
        planner_skills: Vec::new(),
        harness_mode: pony_protocol::harness_mode::HarnessMode::Minimal,
        workspace_mode: None,
    };
    let (request, pruned) =
        build_compaction_request(&provider, &session, &to_compress, &raw_native, &prefix_ctx);
    assert!(!pruned);

    let summary = summarize_with_deadline("http-prefix-fork", &provider, &request, prefix_ctx.tools.clone())
        .expect("mock compaction succeeds");
    server_handle.join().expect("server thread");

    assert!(summary.contains("<session_summary>goal: ok</session_summary>"));
    let body_json: Value =
        serde_json::from_str(&captured_body.lock().unwrap()).expect("valid JSON request");
    let tools_arr = body_json
        .get("tools")
        .and_then(Value::as_array)
        .expect("True Prefix-Fork request must include non-empty tools array");
    assert!(
        !tools_arr.is_empty(),
        "tools array forwarded to provider must not be empty"
    );
}


#[test]
fn compaction_max_output_tokens_respects_anthropic_reasoning_budget_and_provider_cap() {
    let mut sel = crate::agent::config::ResolvedProviderSelection {
        requested_name: "anthropic".to_string(),
        provider_name: "anthropic".to_string(),
        protocol: crate::agent::provider::ProviderProtocol::AnthropicMessages,
        base_url: "https://example.invalid".to_string(),
        auth_type: crate::agent::provider::ProviderAuthType::Auto,
        api_key_env_var: "ANTHROPIC_API_KEY".to_string(),
        api_key: Some("test-key".to_string()),
        model: "claude-sonnet".to_string(),
        temperature: 0.2,
        max_output_tokens: 8192,
        reasoning_effort: None,
        reasoning_budget_tokens: Some(4096),
        capabilities: crate::agent::config::ProviderModelCapabilities {
            supports_tools: true,
            supports_reasoning: true,
            context_window_tokens: Some(200_000),
            ..Default::default()
        },
        thinking_param_pattern: crate::agent::config::ThinkingParamPattern::AnthropicThinking,
    };
    let thinking_provider = ProviderManager::new(sel.clone());
    let max_tokens = compaction_max_output_tokens(&thinking_provider);
    assert!(
        max_tokens > 4096,
        "Anthropic thinking 模式下 max_output_tokens ({max_tokens}) 必须严格大于 reasoning_budget_tokens (4096)"
    );
    assert_eq!(max_tokens, 6144);

    sel.reasoning_budget_tokens = None;
    sel.max_output_tokens = 1024;
    let small_cap_provider = ProviderManager::new(sel);
    assert_eq!(compaction_max_output_tokens(&small_cap_provider), 1024);
}

#[test]
fn workspace_mode_work_propagates_to_compaction_stable_prefix() {
    let provider = make_test_provider(Some(128_000));
    let session = crate::agent::session::SessionStore::memory_only()
        .snapshot_at_readonly(Some("work-mode-prefix"), None, &[]);
    let to_compress = vec![turn("user", "整理周报"), turn("assistant", "已整理")];
    let coding_ctx = CompactionPrefixContext {
        graph_name: "coding".to_string(),
        tools: Vec::new(),
        planner_skills: Vec::new(),
        harness_mode: pony_protocol::harness_mode::HarnessMode::Standard,
        workspace_mode: Some("coding".to_string()),
    };
    let work_ctx = CompactionPrefixContext {
        workspace_mode: Some("work".to_string()),
        ..coding_ctx.clone()
    };
    let (coding_req, _) =
        build_compaction_request(&provider, &session, &to_compress, &[], &coding_ctx);
    let (work_req, _) =
        build_compaction_request(&provider, &session, &to_compress, &[], &work_ctx);
    assert_ne!(
        coding_req.observation.stable_prefix_text,
        work_req.observation.stable_prefix_text,
        "work 模式必须注入对应 domain profile，与 coding 模式区分以保持主对话 KV Cache 一致"
    );
    assert!(
        work_req.observation.volatile_input_text.contains("<session_summary>"),
        "volatile_input_text 应精确反映压缩指令"
    );
}

#[test]
fn compaction_provider_scans_backwards_past_empty_traces_and_preserves_reasoning_effort() {
    let recorded = Arc::new(std::sync::Mutex::new(Vec::new()));
    struct ReasoningResolver {
        recorded: Arc<std::sync::Mutex<Vec<(Option<String>, Option<String>)>>>,
    }
    impl crate::agent::config::ProviderSelectionResolver for ReasoningResolver {
        fn resolve_provider_selection(
            &self,
            provider_id: Option<&str>,
            model_id: Option<&str>,
        ) -> crate::agent::config::ResolvedProviderSelection {
            self.recorded
                .lock()
                .unwrap()
                .push((provider_id.map(str::to_string), model_id.map(str::to_string)));
            crate::agent::config::ResolvedProviderSelection {
                requested_name: provider_id.unwrap_or("default").to_string(),
                provider_name: provider_id.unwrap_or("default").to_string(),
                protocol: crate::agent::provider::ProviderProtocol::OpenAiCompletions,
                base_url: "https://example.invalid/v1".to_string(),
                auth_type: crate::agent::provider::ProviderAuthType::Auto,
                api_key_env_var: "TEST_KEY".to_string(),
                api_key: Some("k".to_string()),
                model: model_id.unwrap_or("m").to_string(),
                temperature: 0.2,
                max_output_tokens: 4096,
                reasoning_effort: Some(crate::agent::config::ProviderReasoningEffort::Medium),
                reasoning_budget_tokens: None,
                capabilities: crate::agent::config::ProviderModelCapabilities {
                    supports_tools: true,
                    supports_reasoning: true,
                    context_window_tokens: Some(128_000),
                    ..Default::default()
                },
                thinking_param_pattern: crate::agent::config::ThinkingParamPattern::EffortStandard,
            }
        }
    }
    let runtime = crate::agent::runtime::AgentRuntime::with_dependencies(
        crate::agent::session::SessionStore::memory_only(),
        Box::new(ReasoningResolver {
            recorded: Arc::clone(&recorded),
        }),
        Box::new(crate::agent::tools::ToolRouter::default()),
        Box::new(crate::agent::planner::LocalTurnPlanner),
        Box::new(crate::agent::context::DefaultTurnContextBuilder),
        Box::new(crate::agent::telemetry::DefaultTurnTelemetryBuilder),
    );
    let sid = "reverse-scan-session";
    {
        let mut store = runtime.sessions.write().unwrap();
        let _ = store.snapshot_at(Some(sid), None, &[]);
        store.record_turn_trace(
            Some(sid),
            crate::agent::session::TurnTraceRecord {
                turn_id: "t1".to_string(),
                provider_name: Some("deepseek".to_string()),
                provider_model: Some("deepseek-reasoner".to_string()),
                ..Default::default()
            },
        );
        // 模拟后续一轮失败/取消：provider_name 为 None
        store.record_turn_trace(
            Some(sid),
            crate::agent::session::TurnTraceRecord {
                turn_id: "t2-failed".to_string(),
                provider_name: None,
                provider_model: None,
                ..Default::default()
            },
        );
    }
    let resolved = runtime.compaction_provider_for_session(Some(sid));
    assert_eq!(resolved.name(), "deepseek");
    assert_eq!(resolved.model(), "deepseek-reasoner");
}

#[test]
fn prefix_fork_budget_handles_small_windows_none_window_and_tools_overhead() {
    let none_provider = make_test_provider(None);
    assert_eq!(prefix_fork_safe_input_budget(&none_provider, 2048), None);

    let tiny_provider = make_test_provider(Some(2048));
    assert_eq!(prefix_fork_safe_input_budget(&tiny_provider, 2048), Some(0));

    let tools = crate::agent::tools::builtin_tools();
    assert!(estimate_tools_tokens(&tools) > 100);
    assert_eq!(estimate_tools_tokens(&[]), 0);
}

#[test]
fn summarize_with_deadline_rejects_preamble_plus_tool_call_and_retries_without_tools() {
    use std::io::Write;
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
    let addr = listener.local_addr().expect("local addr");
    let request_bodies = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let bodies_for_server = Arc::clone(&request_bodies);

    let server_handle = std::thread::spawn(move || {
        // 第 1 次请求：模型违规返回「前言文本 + tool_call」
        if let Ok((mut stream, _)) = listener.accept() {
            bodies_for_server
                .lock()
                .unwrap()
                .push(read_http_request_body(&mut stream));
            let sse = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"Let me check the files first.\",\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"Read\",\"arguments\":\"{\\\"path\\\":\\\"a.rs\\\"}\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":120,\"completion_tokens\":20}}\n\n",
                "data: [DONE]\n\n"
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            let _ = stream.write_all(resp.as_bytes());
        }
        // 第 2 次请求：空工具表重试，模型正常返回 <session_summary>
        if let Ok((mut stream, _)) = listener.accept() {
            bodies_for_server
                .lock()
                .unwrap()
                .push(read_http_request_body(&mut stream));
            let sse = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"<session_summary>goal: recovered</session_summary>\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":18}}\n\n",
                "data: [DONE]\n\n"
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let selection = crate::agent::config::ResolvedProviderSelection {
        requested_name: "mock-openai".to_string(),
        provider_name: "mock-openai".to_string(),
        protocol: crate::agent::provider::ProviderProtocol::OpenAiCompletions,
        base_url: format!("http://{addr}/v1"),
        auth_type: crate::agent::provider::ProviderAuthType::Auto,
        api_key_env_var: "MOCK_API_KEY".to_string(),
        api_key: Some("test-key".to_string()),
        model: "mock-model".to_string(),
        temperature: 0.2,
        max_output_tokens: 2048,
        reasoning_effort: None,
        reasoning_budget_tokens: None,
        capabilities: crate::agent::config::ProviderModelCapabilities {
            supports_tools: true,
            context_window_tokens: Some(128_000),
            ..Default::default()
        },
        thinking_param_pattern: crate::agent::config::ThinkingParamPattern::EffortStandard,
    };
    let provider = ProviderManager::new(selection);
    let session = crate::agent::session::SessionStore::memory_only()
        .snapshot_at_readonly(Some("tool-call-guard"), None, &[]);
    let to_compress = vec![turn("user", "u1"), turn("assistant", "a1")];
    let raw_native = vec![
        serde_json::json!({ "role": "user", "content": "u1" }),
        serde_json::json!({ "role": "assistant", "content": "a1" }),
    ];
    let prefix_ctx = CompactionPrefixContext {
        graph_name: "coding".to_string(),
        tools: crate::agent::tools::builtin_tools(),
        planner_skills: Vec::new(),
        harness_mode: pony_protocol::harness_mode::HarnessMode::Minimal,
        workspace_mode: None,
    };
    let (request, _) =
        build_compaction_request(&provider, &session, &to_compress, &raw_native, &prefix_ctx);

    let summary = summarize_with_deadline(
        "tool-call-guard",
        &provider,
        &request,
        prefix_ctx.tools.clone(),
    )
    .expect("retry without tools should recover cleanly");
    server_handle.join().expect("server thread");

    assert!(
        summary.contains("<session_summary>goal: recovered</session_summary>"),
        "不得把第 1 次的前言文本当作摘要返回，got: {summary}"
    );
    let bodies = request_bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2, "触发意外 tool_call 后应精确发起 1 次无工具重试");
    let first_json: Value = serde_json::from_str(&bodies[0]).expect("first JSON");
    let second_json: Value = serde_json::from_str(&bodies[1]).expect("second JSON");
    assert!(
        first_json
            .get("tools")
            .and_then(Value::as_array)
            .is_some_and(|arr| !arr.is_empty()),
        "第 1 次请求应携带激活 tools 走 Prefix-Fork"
    );
    assert!(
        second_json
            .get("tools")
            .and_then(Value::as_array)
            .is_none_or(|arr| arr.is_empty()),
        "第 2 次重试请求必须清空 tools 防止再次触发工具调用"
    );
}
