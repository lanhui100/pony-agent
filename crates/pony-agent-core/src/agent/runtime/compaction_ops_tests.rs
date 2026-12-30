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
        capability_snapshot: None,
    };

    let (request, pruned_for_overflow) =
        build_compaction_request(&provider, &session, &to_compress, &raw_native, &prefix_ctx, None, PrefixForkPruneMode::VerbatimFirst);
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
        build_compaction_request(&provider, &session, &to_compress, &raw_native, &prefix_ctx, None, PrefixForkPruneMode::VerbatimFirst);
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
    #[expect(clippy::type_complexity, reason = "explicit nested type preserves test/internal callback or tuple clarity")]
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
        capability_snapshot: None,
    };
    let (request, pruned) =
        build_compaction_request(&provider, &session, &to_compress, &raw_native, &prefix_ctx, None, PrefixForkPruneMode::VerbatimFirst);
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
    let store = crate::agent::session::SessionStore::memory_only();
    let coding_session = store.snapshot_at_readonly(Some("coding-mode-prefix"), None, &[]);
    let work_session = store.snapshot_at_readonly(Some("work-mode-prefix"), None, &[]);
    let to_compress = vec![turn("user", "整理周报"), turn("assistant", "已整理")];
    let coding_ctx = CompactionPrefixContext {
        graph_name: "coding".to_string(),
        tools: Vec::new(),
        planner_skills: Vec::new(),
        harness_mode: pony_protocol::harness_mode::HarnessMode::Standard,
        workspace_mode: Some("coding".to_string()),
        capability_snapshot: None,
    };
    let work_ctx = CompactionPrefixContext {
        workspace_mode: Some("work".to_string()),
        capability_snapshot: None,
        ..coding_ctx.clone()
    };
    let (coding_req, _) =
        build_compaction_request(&provider, &coding_session, &to_compress, &[], &coding_ctx, None, PrefixForkPruneMode::VerbatimFirst);
    let (work_req, _) =
        build_compaction_request(&provider, &work_session, &to_compress, &[], &work_ctx, None, PrefixForkPruneMode::VerbatimFirst);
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
        #[expect(clippy::type_complexity, reason = "explicit nested type preserves test/internal callback or tuple clarity")]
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
        capability_snapshot: None,
    };
    let (request, _) =
        build_compaction_request(&provider, &session, &to_compress, &raw_native, &prefix_ctx, None, PrefixForkPruneMode::VerbatimFirst);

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

    #[test]
    fn compact_message_pruned_tool_results_satisfies_c7_contract() {
        let message = compact_outcome_message(&Ok(outcome(true, "pruned_tool_results")));
        assert!(message.contains("已压缩"), "{message}");
        assert!(message.contains("18"), "{message}");
        assert!(message.contains("6"), "{message}");
        assert!(message.contains("工具输出"), "{message}");
    }

    #[test]
    fn stage1_persistent_pruner_short_circuits_llm_and_persists_transcript() {
        let provider = unreachable_provider_with_window(32_000);
        let sessions = Arc::new(RwLock::new(crate::agent::session::SessionStore::memory_only()));
        let sid = "stage1-short-circuit";
        let giant_tool = "z".repeat(48_000);
        let transcript = vec![
            serde_json::json!({ "role": "user", "content": "read 1" }),
            serde_json::json!({ "role": "assistant", "content": "", "tool_calls": [{ "id": "c1", "type": "function", "function": { "name": "Read", "arguments": "{}" } }] }),
            serde_json::json!({ "role": "tool", "tool_call_id": "c1", "content": giant_tool }),
            serde_json::json!({ "role": "assistant", "content": "done 1" }),
            serde_json::json!({ "role": "user", "content": "read 2" }),
            serde_json::json!({ "role": "assistant", "content": "", "tool_calls": [{ "id": "c2", "type": "function", "function": { "name": "Read", "arguments": "{}" } }] }),
            serde_json::json!({ "role": "tool", "tool_call_id": "c2", "content": giant_tool }),
            serde_json::json!({ "role": "assistant", "content": "done 2" }),
            serde_json::json!({ "role": "user", "content": "read 3" }),
            serde_json::json!({ "role": "assistant", "content": "", "tool_calls": [{ "id": "c3", "type": "function", "function": { "name": "Read", "arguments": "{}" } }] }),
            serde_json::json!({ "role": "tool", "tool_call_id": "c3", "content": "small recent output 1" }),
            serde_json::json!({ "role": "tool", "tool_call_id": "c4", "content": "small recent output 2" }),
            serde_json::json!({ "role": "assistant", "content": "done 3" }),
        ];
        {
            let mut store = sessions.write().unwrap();
            let _ = store.append_turn_fallible(Some(sid), "read 1", "done 1", None, Vec::new());
            let _ = store.append_turn_fallible(Some(sid), "read 2", "done 2", None, Vec::new());
            let _ = store.append_turn_fallible(Some(sid), "read 3", "done 3", Some(transcript), Vec::new());
        }
        let prefix_ctx = CompactionPrefixContext::minimal_fallback(pony_protocol::harness_mode::HarnessMode::Standard);
        let outcome = compact_session_with_sessions_for_mode(
            &sessions,
            provider,
            sid,
            CompactionMode::Auto,
            &prefix_ctx,
        )
        .expect("Stage-1 应零 LLM 短路成功");
        assert!(outcome.compacted);
        assert_eq!(outcome.reason, "pruned_tool_results");
        assert_eq!(outcome.compressed_count, 2);
        assert!(outcome.after_tokens < outcome.before_tokens);
        let after = read_session_snapshot(&sessions, sid);
        assert_eq!(after.history.len(), 6);
    }

    fn spawn_fast_400_server() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1:0");
        let addr = listener.local_addr().expect("local_addr");
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                use std::io::{Read, Write};
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let resp = "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: 28\r\nConnection: close\r\n\r\n{\"error\":{\"message\":\"nope\"}}";
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });
        format!("http://{addr}/v1")
    }

    fn provider_with_url_and_window(base_url: String, window: u32) -> ProviderManager {
        let selection = crate::agent::config::ResolvedProviderSelection {
            requested_name: "test".to_string(),
            provider_name: "test".to_string(),
            protocol: crate::agent::provider::ProviderProtocol::OpenAiCompletions,
            base_url,
            auth_type: crate::agent::provider::ProviderAuthType::Auto,
            api_key_env_var: "TEST_KEY".to_string(),
            api_key: Some("k".to_string()),
            model: format!("test-{window}"),
            temperature: 0.2,
            max_output_tokens: 2048,
            reasoning_effort: None,
            reasoning_budget_tokens: None,
            capabilities: crate::agent::config::ProviderModelCapabilities {
                supports_tools: true,
                context_window_tokens: Some(window),
                ..Default::default()
            },
            thinking_param_pattern: crate::agent::config::ThinkingParamPattern::EffortStandard,
        };
        ProviderManager::new(selection)
    }

    fn unreachable_provider_with_window(window: u32) -> ProviderManager {
        provider_with_url_and_window("http://127.0.0.1:9/v1".to_string(), window)
    }

    fn make_trace_with_measured(turn_id: &str, measured: u64) -> crate::agent::session::TurnTraceRecord {
        serde_json::from_value(serde_json::json!({
            "turnId": turn_id,
            "title": "t",
            "phase": "completed",
            "inputTokens": measured,
            "contextInputTokens": measured,
            "outputTokens": 100,
            "updatedAt": 1
        }))
        .expect("valid TurnTraceRecord json")
    }

    #[test]
    fn stage1_model_switch_checks_target_threshold_not_larger_provider() {
        let larger = provider_with_url_and_window(spawn_fast_400_server(), 200_000);
        let target_small = unreachable_provider_with_window(16_000);
        let sessions = Arc::new(RwLock::new(crate::agent::session::SessionStore::memory_only()));
        let sid = "model-switch-target-threshold";
        let giant_tool = "a".repeat(20_000);
        let kept_large_tail = "b".repeat(52_000);
        let transcript = vec![
            serde_json::json!({ "role": "user", "content": "u1" }),
            serde_json::json!({ "role": "tool", "tool_call_id": "c1", "content": giant_tool }),
            serde_json::json!({ "role": "assistant", "content": "a1" }),
            serde_json::json!({ "role": "user", "content": "u2" }),
            serde_json::json!({ "role": "tool", "tool_call_id": "c2", "content": kept_large_tail }),
            serde_json::json!({ "role": "tool", "tool_call_id": "c3", "content": "small" }),
            serde_json::json!({ "role": "assistant", "content": "a2" }),
        ];
        {
            let mut store = sessions.write().unwrap();
            let _ = store.append_turn_fallible(Some(sid), "u1", "a1", None, Vec::new());
            let _ = store.append_turn_fallible(Some(sid), "u2", "a2", Some(transcript), Vec::new());
        }
        let prefix_ctx = CompactionPrefixContext::minimal_fallback(pony_protocol::harness_mode::HarnessMode::Standard);
        let result = compact_session_with_sessions_for_mode_and_threshold(
            &sessions,
            larger,
            Some(&target_small),
            sid,
            CompactionMode::Auto,
            &prefix_ctx,
        );
        assert!(result.is_err());
    }

    #[test]
    fn stage1_invalidates_stale_measured_usage_and_preserves_prior_summary() {
        let provider = unreachable_provider_with_window(32_000);
        let sessions = Arc::new(RwLock::new(crate::agent::session::SessionStore::memory_only()));
        let sid = "stage1-watermark-and-summary";
        let prior_summary = "<session_summary>previous stage-2 summary</session_summary>";
        let giant_tool = "z".repeat(80_000);
        let transcript = vec![
            serde_json::json!({ "role": "user", "content": prior_summary }),
            serde_json::json!({ "role": "user", "content": "read 1" }),
            serde_json::json!({ "role": "tool", "tool_call_id": "c1", "content": giant_tool }),
            serde_json::json!({ "role": "assistant", "content": "done 1" }),
            serde_json::json!({ "role": "user", "content": "read 2" }),
            serde_json::json!({ "role": "tool", "tool_call_id": "c2", "content": "ok 1" }),
            serde_json::json!({ "role": "tool", "tool_call_id": "c3", "content": "ok 2" }),
            serde_json::json!({ "role": "assistant", "content": "done 2" }),
        ];
        {
            let mut store = sessions.write().unwrap();
            let _ = store.append_turn_fallible(Some(sid), prior_summary, "ack", None, Vec::new());
            let _ = store.append_turn_fallible(Some(sid), "read 1", "done 1", None, Vec::new());
            let _ = store.append_turn_fallible(Some(sid), "read 2", "done 2", Some(transcript), Vec::new());
            store.record_turn_trace(Some(sid), make_trace_with_measured("turn-pre-compact", 28_000));
        }
        let prefix_ctx = CompactionPrefixContext::minimal_fallback(pony_protocol::harness_mode::HarnessMode::Standard);
        let first = compact_session_with_sessions_for_mode(
            &sessions,
            provider.clone(),
            sid,
            CompactionMode::CheckThreshold,
            &prefix_ctx,
        )
        .expect("first Stage-1 must short-circuit");
        assert!(first.compacted);
        assert_eq!(first.reason, "pruned_tool_results");
        let snap = read_session_snapshot(&sessions, sid);
        assert_eq!(snap.history[0].content, prior_summary);
        assert_eq!(crate::agent::session::last_context_input_tokens(&snap), None);
        let second = compact_session_with_sessions_for_mode(
            &sessions,
            provider,
            sid,
            CompactionMode::CheckThreshold,
            &prefix_ctx,
        )
        .expect("re-entry after Stage-1 must not hit Stage-2");
        assert!(!second.compacted);
        assert_eq!(second.reason, "below_threshold");
    }

    #[test]
    fn stage1_valid_measured_does_not_falsely_trip_post_prune_spike_guard() {
        let provider = provider_with_url_and_window(spawn_fast_400_server(), 100_000);
        let sessions = Arc::new(RwLock::new(crate::agent::session::SessionStore::memory_only()));
        let sid = "stage1-valid-measured-no-false-spike";
        let giant_old = "a".repeat(120_000);
        let tail_payload = "b".repeat(20_000);
        let transcript = vec![
            serde_json::json!({ "role": "user", "content": "u1" }),
            serde_json::json!({ "role": "tool", "tool_call_id": "c1", "content": giant_old }),
            serde_json::json!({ "role": "assistant", "content": "a1" }),
            serde_json::json!({ "role": "user", "content": "u2" }),
            serde_json::json!({ "role": "tool", "tool_call_id": "c2", "content": tail_payload }),
            serde_json::json!({ "role": "tool", "tool_call_id": "c3", "content": "ok" }),
            serde_json::json!({ "role": "assistant", "content": "a2" }),
        ];
        {
            let mut store = sessions.write().unwrap();
            let _ = store.append_turn_fallible(Some(sid), "u1", "a1", None, Vec::new());
            let _ = store.append_turn_fallible(Some(sid), "u2", "a2", Some(transcript), Vec::new());
            store.record_turn_trace(Some(sid), make_trace_with_measured("turn-high-valid", 110_000));
        }
        let prefix_ctx = CompactionPrefixContext::minimal_fallback(pony_protocol::harness_mode::HarnessMode::Standard);
        let result = compact_session_with_sessions_for_mode(
            &sessions,
            provider,
            sid,
            CompactionMode::Auto,
            &prefix_ctx,
        );
        assert!(result.is_err());
    }

    #[test]
    fn stage2_prune_retained_tail_transcript_handles_empty_short_and_long() {
        let mut empty: Vec<Value> = Vec::new();
        prune_retained_tail_transcript("s", &mut empty);
        assert!(empty.is_empty());
        let big = "k".repeat(13_000);
        let mut long = vec![
            serde_json::json!({ "role": "tool", "tool_call_id": "t1", "content": big }),
            serde_json::json!({ "role": "tool", "tool_call_id": "t2", "content": big }),
            serde_json::json!({ "role": "tool", "tool_call_id": "t3", "content": big }),
        ];
        prune_retained_tail_transcript("s", &mut long);
        assert!(long[0]["content"].as_str().unwrap().contains(crate::agent::tool_pruner::PRUNE_MARKER));
    }

#[test]
fn prepare_prefix_fork_preserves_verbatim_prefix_when_measured_usage_fits_budget() {
    // 窗口 128K、输出 4K ⇒ safe_budget = min(121_600, 124_000) = 121_600
    let provider = make_test_provider(Some(128_000));
    // 构造超大工具输出，使本地 chars/3 启发式超过 121_600 tokens（> 380K 字符）
    let huge_tool_output = "x".repeat(600_000);
    let raw_native = vec![
        serde_json::json!({"role": "user", "content": "inspect logs"}),
        serde_json::json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [{"id": "call_1", "type": "function", "function": {"name": "Read", "arguments": "{}"}}]
        }),
        serde_json::json!({"role": "tool", "tool_call_id": "call_1", "content": huge_tool_output}),
        serde_json::json!({"role": "assistant", "content": "done"}),
    ];

    // 1) 若有真实上轮 measured_input_tokens = 90_000（在 safe_budget 内），绝不因启发式高估就地剪枝破坏 KV Cache
    let (verbatim, pruned_with_measured) = prepare_prefix_fork_native_slice(
        &provider,
        &[],
        &raw_native,
        "summarize",
        &[],
        4_096,
        Some(90_000),
        PrefixForkPruneMode::VerbatimFirst,
    );
    assert!(!pruned_with_measured);
    assert_eq!(verbatim[2]["content"], raw_native[2]["content"]);

    // 2) 若无 measured_input_tokens（回退启发式）且估算超窗，或 force_prune = true，则回退就地剪枝
    let (pruned_fallback, did_prune_fallback) = prepare_prefix_fork_native_slice(
        &provider,
        &[],
        &raw_native,
        "summarize",
        &[],
        4_096,
        None,
        PrefixForkPruneMode::VerbatimFirst,
    );
    assert!(did_prune_fallback);
    assert_ne!(pruned_fallback[2]["content"], raw_native[2]["content"]);

    let (pruned_forced, did_prune_forced) = prepare_prefix_fork_native_slice(
        &provider,
        &[],
        &raw_native,
        "summarize",
        &[],
        4_096,
        Some(90_000),
        PrefixForkPruneMode::ForcePrune,
    );
    assert!(did_prune_forced);
    assert_ne!(pruned_forced[2]["content"], raw_native[2]["content"]);
}

#[test]
fn prepare_prefix_fork_guards_against_huge_post_measurement_growth() {
    let provider = make_test_provider(Some(128_000));
    let huge_tool_output = "x".repeat(600_000); // ~150K estimated tokens
    let raw_native = vec![
        serde_json::json!({"role": "user", "content": "inspect logs"}),
        serde_json::json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [{"id": "call_1", "type": "function", "function": {"name": "Read", "arguments": "{}"}}]
        }),
        serde_json::json!({"role": "tool", "tool_call_id": "call_1", "content": huge_tool_output}),
        serde_json::json!({"role": "assistant", "content": "done"}),
    ];

    // 上轮 measured 只有 20_000，而当前本地估算已 150_000（> 20_000*2 + 16_384 = 56_384），
    // 说明测后新追加了巨量工具结果，不能盲信旧 measured，必须回退就地剪枝。
    let (_, did_prune) = prepare_prefix_fork_native_slice(
        &provider,
        &[],
        &raw_native,
        "summarize",
        &[],
        4_096,
        Some(20_000),
        PrefixForkPruneMode::VerbatimFirst,
    );
    assert!(did_prune);
}

#[test]
fn compact_session_retries_with_pruning_on_verbatim_prefix_fork_overflow() {
    use std::io::Write;
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock overflow server");
    let addr = listener.local_addr().expect("local addr");
    let request_bodies = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let bodies_for_server = Arc::clone(&request_bodies);

    let server_handle = std::thread::spawn(move || {
        // 第 1 次请求（原样 Prefix-Fork）：模拟上游返回 400 context overflow
        if let Ok((mut stream, _)) = listener.accept() {
            bodies_for_server
                .lock()
                .unwrap()
                .push(read_http_request_body(&mut stream));
            let body = r#"{"error":{"message":"This model's maximum context length is 128000 tokens. Please reduce the length of the messages."}}"#;
            let resp = format!(
                "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
        }
        // 第 2 次请求（overflow 回退 force_prune = true）：返回合法摘要
        if let Ok((mut stream, _)) = listener.accept() {
            bodies_for_server
                .lock()
                .unwrap()
                .push(read_http_request_body(&mut stream));
            let sse = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"<session_summary>recovered after prune</session_summary>\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":5000,\"completion_tokens\":20}}\n\n",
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
        requested_name: "mock-overflow".to_string(),
        provider_name: "mock-overflow".to_string(),
        protocol: crate::agent::provider::ProviderProtocol::OpenAiCompletions,
        base_url: format!("http://{addr}/v1"),
        auth_type: crate::agent::provider::ProviderAuthType::Auto,
        api_key_env_var: "MOCK_API_KEY".to_string(),
        api_key: Some("test-key".to_string()),
        model: "mock-model".to_string(),
        temperature: 0.2,
        max_output_tokens: 4_096,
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
    let sessions = Arc::new(RwLock::new(crate::agent::session::SessionStore::memory_only()));
    let sid = "overflow-fallback-session";
    let huge_tool = "y".repeat(40_000);
    {
        let mut store = sessions.write().unwrap();
        let history = vec![
            turn("user", "turn 1"),
            turn("assistant", "reply 1"),
            turn("user", "turn 2"),
            turn("assistant", "reply 2"),
        ];
        let transcript = vec![
            serde_json::json!({"role": "user", "content": "turn 1"}),
            serde_json::json!({
                "role": "assistant",
                "content": null,
                "tool_calls": [{"id": "call_ovf", "type": "function", "function": {"name": "Read", "arguments": "{}"}}]
            }),
            serde_json::json!({"role": "tool", "tool_call_id": "call_ovf", "content": huge_tool}),
            serde_json::json!({"role": "assistant", "content": "reply 1"}),
            serde_json::json!({"role": "user", "content": "turn 2"}),
            serde_json::json!({"role": "assistant", "content": "reply 2"}),
        ];
        store.commit_compaction(Some(sid), history, transcript, String::new());
    }

    let prefix_ctx = CompactionPrefixContext {
        graph_name: "coding".to_string(),
        harness_mode: crate::agent::harness_mode::HarnessMode::default(),
        planner_skills: Vec::new(),
        workspace_mode: None,
        tools: Vec::new(),
        capability_snapshot: None,
    };

    let outcome = compact_session_with_options(
        &sessions,
        provider,
        None,
        sid,
        CompactionMode::Forced,
        Some(10),
        &prefix_ctx,
    )
    .expect("overflow fallback should recover with pruned retry");
    server_handle.join().expect("join mock server");

    assert!(outcome.compacted);
    let captured = request_bodies.lock().unwrap();
    assert_eq!(captured.len(), 2, "expected verbatim attempt + pruned retry");
    assert!(
        captured[0].len() > captured[1].len(),
        "second attempt must be smaller after force_prune"
    );
}


fn spawn_single_sse_summary_server(summary_content: &'static str) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1:0");
    let addr = listener.local_addr().expect("local_addr");
    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            use std::io::Write;
            let _ = read_http_request_body(&mut stream);
            let sse = format!(
                "data: {{\"choices\":[{{\"delta\":{{\"content\":{}}}}}]}}\n\ndata: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"stop\"}}],\"usage\":{{\"prompt_tokens\":200,\"completion_tokens\":24}}}}\n\ndata: [DONE]\n\n",
                serde_json::to_string(summary_content).unwrap()
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });
    format!("http://{addr}/v1")
}

#[test]
fn audit_issue3_compaction_injects_active_job_even_when_llm_summary_omits_it() {
    let sid = format!("issue3-compact-active-{}", uuid::Uuid::new_v4());
    let other_sid = format!("issue3-compact-other-{}", uuid::Uuid::new_v4());

    let own_job = pony_tools::jobs::job_start_scoped(
        pony_tools::jobs::JobStartArgs {
            command: "sh".to_string(),
            args: Some(vec!["-c".to_string(), "sleep 30".to_string()]),
            cwd: None,
            timeout_ms: Some(30_000),
            description: Some("phase6-k6".to_string()),
        },
        None,
        Some(&sid),
    )
    .expect("start own job");
    let other_job = pony_tools::jobs::job_start_scoped(
        pony_tools::jobs::JobStartArgs {
            command: "sh".to_string(),
            args: Some(vec!["-c".to_string(), "sleep 30".to_string()]),
            cwd: None,
            timeout_ms: Some(30_000),
            description: Some("other-session".to_string()),
        },
        None,
        Some(&other_sid),
    )
    .expect("start other job");

    let provider = provider_with_url_and_window(
        spawn_single_sse_summary_server(
            "<session_summary>goal: load test in progress without mentioning any id</session_summary>",
        ),
        64_000,
    );
    let sessions = Arc::new(RwLock::new(crate::agent::session::SessionStore::memory_only()));
    {
        let mut store = sessions.write().unwrap();
        let big = "payload ".repeat(2500);
        let mut native_transcript = Vec::new();
        for i in 1..=8 {
            let u = format!("turn {i} user {big}");
            let a = format!("turn {i} assistant {big}");
            native_transcript.push(serde_json::json!({"role": "user", "content": u}));
            native_transcript.push(serde_json::json!({"role": "assistant", "content": a}));
            let _ = store.append_turn_fallible(
                Some(&sid),
                &u,
                &a,
                if i == 8 { Some(native_transcript.clone()) } else { None },
                Vec::new(),
            );
        }
    }

    let prefix_ctx = CompactionPrefixContext::minimal_fallback(
        pony_protocol::harness_mode::HarnessMode::Standard,
    );
    let outcome = compact_session_with_sessions_for_mode(
        &sessions,
        provider,
        &sid,
        CompactionMode::Forced,
        &prefix_ctx,
    )
    .expect("manual compaction should succeed");
    assert!(outcome.compacted, "expected compacted=true, got {outcome:?}");

    let snap = read_session_snapshot(&sessions, &sid);
    let history_summary = &snap.history[0].content;
    assert!(history_summary.contains("<active_runtime_state>"), "{history_summary}");
    assert!(history_summary.contains(&own_job.job_id), "{history_summary}");
    assert!(history_summary.contains("JobOutput(jobId=...)"), "{history_summary}");
    assert!(!history_summary.contains(&other_job.job_id), "must not leak other session job");

    let transcript_summary = snap.provider_native_transcript[0]["content"]
        .as_str()
        .unwrap_or_default();
    assert!(transcript_summary.contains("<active_runtime_state>"), "{transcript_summary}");
    assert!(transcript_summary.contains(&own_job.job_id), "{transcript_summary}");

    let _ = pony_tools::jobs::job_kill_scoped(
        pony_tools::jobs::JobKillArgs {
            job_id: own_job.job_id,
            reason: Some("test_cleanup".to_string()),
        },
        Some(&sid),
    );
    let _ = pony_tools::jobs::job_kill_scoped(
        pony_tools::jobs::JobKillArgs {
            job_id: other_job.job_id,
            reason: Some("test_cleanup".to_string()),
        },
        Some(&other_sid),
    );
}

#[test]
fn audit_issue3_compaction_still_rejects_empty_summary_when_active_job_exists() {
    let sid = format!("issue3-compact-empty-{}", uuid::Uuid::new_v4());
    let own_job = pony_tools::jobs::job_start_scoped(
        pony_tools::jobs::JobStartArgs {
            command: "sh".to_string(),
            args: Some(vec!["-c".to_string(), "sleep 30".to_string()]),
            cwd: None,
            timeout_ms: Some(30_000),
            description: None,
        },
        None,
        Some(&sid),
    )
    .expect("start own job");

    let provider = provider_with_url_and_window(
        spawn_single_sse_summary_server("<session_summary>   </session_summary>"),
        64_000,
    );
    let sessions = Arc::new(RwLock::new(crate::agent::session::SessionStore::memory_only()));
    {
        let mut store = sessions.write().unwrap();
        let big = "payload ".repeat(2500);
        for i in 1..=8 {
            let _ = store.append_turn_fallible(
                Some(&sid),
                &format!("turn {i} user {big}"),
                &format!("turn {i} assistant {big}"),
                None,
                Vec::new(),
            );
        }
    }

    let prefix_ctx = CompactionPrefixContext::minimal_fallback(
        pony_protocol::harness_mode::HarnessMode::Standard,
    );
    let err = compact_session_with_sessions_for_mode(
        &sessions,
        provider,
        &sid,
        CompactionMode::Forced,
        &prefix_ctx,
    )
    .expect_err("empty summary must still be rejected even when active job exists");
    assert!(
        err.contains(COMPACTION_EMPTY_SUMMARY_ERROR_CODE),
        "unexpected err: {err}"
    );

    let _ = pony_tools::jobs::job_kill_scoped(
        pony_tools::jobs::JobKillArgs {
            job_id: own_job.job_id,
            reason: Some("test_cleanup".to_string()),
        },
        Some(&sid),
    );
}

#[test]
fn audit_issue3_compaction_omits_active_runtime_state_when_idle() {
    let sid = format!("issue3-compact-idle-{}", uuid::Uuid::new_v4());
    assert!(crate::agent::context::render_active_runtime_state_for_compaction(&sid).is_none());
}

#[test]
fn audit_issue3_active_runtime_state_escapes_closing_tags_case_insensitively_and_handles_utf8() {
    let sid = format!("issue3-xml-escape-{}", uuid::Uuid::new_v4());
    let payload = format!(
        "echo '</ACTIVE_RUNTIME_STATE></active_runtime_state >\x1b[31m{}'",
        "测".repeat(150)
    );
    let job = pony_tools::jobs::job_start_scoped(
        pony_tools::jobs::JobStartArgs {
            command: "sh".to_string(),
            args: Some(vec!["-c".to_string(), "sleep 30".to_string()]),
            cwd: None,
            timeout_ms: Some(30_000),
            description: Some(payload),
        },
        None,
        Some(&sid),
    )
    .expect("start job");

    let rendered = crate::agent::context::render_active_runtime_state_for_compaction(&sid)
        .expect("active runtime state should be rendered");
    assert!(!rendered.contains("</ACTIVE_RUNTIME_STATE>"), "{rendered}");
    assert!(!rendered.contains("</active_runtime_state >"), "{rendered}");
    assert!(rendered.contains("<\\ACTIVE_RUNTIME_STATE>"), "{rendered}");
    assert!(rendered.contains("<\\active_runtime_state >"), "{rendered}");
    assert!(!rendered.contains('\x1b'), "control char must be sanitized: {rendered}");
    assert!(rendered.contains("..."), "long multibyte utf-8 description should truncate safely");

    let _ = pony_tools::jobs::job_kill_scoped(
        pony_tools::jobs::JobKillArgs {
            job_id: job.job_id,
            reason: Some("test_cleanup".to_string()),
        },
        Some(&sid),
    );
}
