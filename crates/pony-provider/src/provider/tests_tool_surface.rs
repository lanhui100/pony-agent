use super::*;

#[test]
fn legacy_fallback_contract_views_deduplicates_and_drops_blank_names() {
    let tools = vec![
        ToolDefinition {
            name: "   ",
            description: "blank",
            input_schema: json!({ "type": "object" }),
        },
        ToolDefinition {
            name: "mcp__demo__echo",
            description: "first",
            input_schema: json!({ "type": "object" }),
        },
        ToolDefinition {
            name: "mcp__demo__echo",
            description: "duplicate",
            input_schema: json!({ "type": "object" }),
        },
        ToolDefinition {
            name: "workflow",
            description: "internal builtin",
            input_schema: json!({ "type": "object" }),
        },
    ];

    let views = surface_contract_views(&tools);
    let names: Vec<&str> = views.iter().map(|v| v.name.as_str()).collect();
    assert_eq!(names, vec!["mcp__demo__echo"]);
}

#[test]
fn openai_and_responses_payloads_deduplicate_dot_sanitized_collisions() {
    let tools = vec![
        ToolDefinition {
            name: "mcp.echo",
            description: "dotted",
            input_schema: json!({ "type": "object" }),
        },
        ToolDefinition {
            name: "mcp__dot__echo",
            description: "already sanitized",
            input_schema: json!({ "type": "object" }),
        },
    ];

    let openai_payload = openai_tools_payload(&tools);
    let openai_names: Vec<&str> = openai_payload
        .iter()
        .filter_map(|entry| entry.get("function")?.get("name")?.as_str())
        .collect();
    assert_eq!(openai_names, vec!["mcp__dot__echo"]);

    let config = ResolvedProviderSelection {
        requested_name: "openai".to_string(),
        provider_name: "openai".to_string(),
        protocol: ProviderProtocol::OpenAiResponses,
        base_url: "https://api.openai.com/v1".to_string(),
        auth_type: ProviderAuthType::Bearer,
        api_key_env_var: "OPENAI_API_KEY".to_string(),
        api_key: Some("test".to_string()),
        model: "gpt-5.4".to_string(),
        temperature: 0.2,
        max_output_tokens: 1024,
        reasoning_effort: None,
        reasoning_budget_tokens: None,
        capabilities: ProviderModelCapabilities {
            supports_tools: true,
            ..Default::default()
        },
        thinking_param_pattern: ThinkingParamPattern::None,
    };
    let request = ProviderRequest {
        model: "gpt-5.4".to_string(),
        input: vec![ProviderMessage::user("hi")],
        images: Vec::new(),
        native_messages: Vec::new(),
        observation: ProviderRequestObservation::default(),
        temperature: 0.2,
        max_output_tokens: 1024,
    };
    let responses_body = super::responses_api::build_responses_request_body(
        &request,
        &tools,
        &config,
        false,
    );
    let responses_names: Vec<&str> = responses_body["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .filter_map(|entry| entry.get("name")?.as_str())
        .collect();
    assert_eq!(responses_names, vec!["mcp__dot__echo"]);
}

#[test]
fn apply_tool_capability_strips_empty_serialized_tools_array() {
    let config = ResolvedProviderSelection {
        requested_name: "deepseek".to_string(),
        provider_name: "deepseek".to_string(),
        protocol: ProviderProtocol::OpenAiCompletions,
        base_url: "https://api.deepseek.com/v1".to_string(),
        auth_type: ProviderAuthType::Bearer,
        api_key_env_var: "DEEPSEEK_API_KEY".to_string(),
        api_key: Some("test".to_string()),
        model: "deepseek-v4-flash".to_string(),
        temperature: 0.2,
        max_output_tokens: 1024,
        reasoning_effort: None,
        reasoning_budget_tokens: None,
        capabilities: ProviderModelCapabilities {
            supports_tools: true,
            ..Default::default()
        },
        thinking_param_pattern: ThinkingParamPattern::None,
    };
    let internal_only = [ToolDefinition {
        name: "workflow",
        description: "internal",
        input_schema: json!({ "type": "object" }),
    }];

    let openai_body = apply_openai_tool_capability(
        json!({
            "tools": openai_tools_payload(&internal_only),
            "tool_choice": "auto"
        }),
        &internal_only,
        &config,
    );
    assert!(openai_body.get("tools").is_none());
    assert!(openai_body.get("tool_choice").is_none());

    let anthropic_body = apply_anthropic_tool_capability(
        json!({
            "tools": anthropic_tools_payload(&internal_only),
            "tool_choice": { "type": "auto" }
        }),
        &internal_only,
        &config,
    );
    assert!(anthropic_body.get("tools").is_none());
    assert!(anthropic_body.get("tool_choice").is_none());
}

#[test]
fn external_tools_are_sorted_deterministically_for_prompt_cache_stability() {
    let tools_a = vec![
        ToolDefinition {
            name: "workspace_run_command",
            description: "run",
            input_schema: serde_json::json!({ "type": "object" }),
        },
        ToolDefinition {
            name: "mcp__zeta__search",
            description: "zeta",
            input_schema: serde_json::json!({ "type": "object" }),
        },
        ToolDefinition {
            name: "mcp__alpha__fetch",
            description: "alpha",
            input_schema: serde_json::json!({ "type": "object" }),
        },
    ];
    let tools_b = vec![tools_a[0].clone(), tools_a[2].clone(), tools_a[1].clone()];
    let names_a: Vec<String> = anthropic_tools_payload(&tools_a)
        .into_iter()
        .filter_map(|v| v.get("name").and_then(serde_json::Value::as_str).map(str::to_string))
        .collect();
    let names_b: Vec<String> = anthropic_tools_payload(&tools_b)
        .into_iter()
        .filter_map(|v| v.get("name").and_then(serde_json::Value::as_str).map(str::to_string))
        .collect();
    assert_eq!(names_a, names_b, "外部 MCP 工具顺序不得受注册顺序影响");
    assert!(
        names_a.iter().position(|n| n == "mcp__alpha__fetch")
            < names_a.iter().position(|n| n == "mcp__zeta__search")
    );
}

#[test]
fn anthropic_tools_payload_attaches_ephemeral_cache_control_only_to_last_tool() {
    let tools = pony_protocol::tool_contract::builtin_tools();
    let payload = anthropic_tools_payload(&tools);
    assert!(!payload.is_empty());
    for item in &payload[..payload.len() - 1] {
        assert!(
            item.get("cache_control").is_none(),
            "仅最后一个工具应携带 cache_control 断点"
        );
    }
    assert_eq!(
        payload.last().and_then(|v| v.get("cache_control")),
        Some(&serde_json::json!({ "type": "ephemeral" })),
        "最后一个工具必须携带 ephemeral cache_control 断点"
    );
}

#[test]
fn phase2_prompt_cache_key_attaches_to_openai_and_responses_requests_when_present() {
    let cfg = ResolvedProviderSelection {
        requested_name: "openai".to_string(),
        provider_name: "openai".to_string(),
        protocol: ProviderProtocol::OpenAiCompletions,
        base_url: "https://api.openai.com/v1".to_string(),
        auth_type: ProviderAuthType::Auto,
        api_key_env_var: "OPENAI_API_KEY".to_string(),
        api_key: Some("k".to_string()),
        model: "gpt-4o".to_string(),
        temperature: 0.2,
        max_output_tokens: 1024,
        reasoning_effort: None,
        reasoning_budget_tokens: None,
        capabilities: ProviderModelCapabilities::default(),
        thinking_param_pattern: ThinkingParamPattern::None,
    };
    let body_with = with_openai_request_options_for_request(
        json!({"model": "gpt-4o", "messages": []}),
        &cfg,
        Some("pony:pa_12345"),
    );
    assert_eq!(body_with["prompt_cache_key"], "pony:pa_12345");

    let body_without = with_openai_request_options_for_request(
        json!({"model": "gpt-4o", "messages": []}),
        &cfg,
        None,
    );
    assert!(body_without.get("prompt_cache_key").is_none());

    // Strict third-party OpenAI-compatible provider omits prompt_cache_key to avoid 400
    let mut third_party_cfg = cfg.clone();
    third_party_cfg.requested_name = "mistral".to_string();
    third_party_cfg.provider_name = "mistral".to_string();
    third_party_cfg.base_url = "https://api.mistral.ai/v1".to_string();
    third_party_cfg.model = "mistral-large-latest".to_string();
    let body_third_party = with_openai_request_options_for_request(
        json!({"model": "mistral-large-latest", "messages": []}),
        &third_party_cfg,
        Some("pony:pa_12345"),
    );
    assert!(body_third_party.get("prompt_cache_key").is_none());

    // Gemini OpenAI-compat & Groq (even with deepseek-* model) must NOT match URL path `/openai` or model name
    for (name, url, model) in [
        ("gemini", "https://generativelanguage.googleapis.com/v1beta/openai", "gemini-2.5-pro"),
        ("groq", "https://api.groq.com/openai/v1", "deepseek-r1-distill-llama-70b"),
    ] {
        let mut compat_cfg = cfg.clone();
        compat_cfg.requested_name = name.to_string();
        compat_cfg.provider_name = name.to_string();
        compat_cfg.base_url = url.to_string();
        compat_cfg.model = model.to_string();
        let body = with_openai_request_options_for_request(
            json!({"model": model, "messages": []}),
            &compat_cfg,
            Some("pony:pa_12345"),
        );
        assert!(body.get("prompt_cache_key").is_none(), "{name} should omit prompt_cache_key");
    }

    let mut req = ProviderRequest {
        model: "gpt-5.4".to_string(),
        input: vec![ProviderMessage::user("hi")],
        images: vec![],
        native_messages: vec![],
        observation: ProviderRequestObservation::default(),
        temperature: 0.2,
        max_output_tokens: 1024,
    };
    req.observation.prompt_cache_key =
        pony_protocol::provider_types::derive_prompt_cache_key("pa_session_abc");
    let resp_body =
        super::responses_api::build_responses_request_body(&req, &[], &cfg, false);
    assert_eq!(resp_body["prompt_cache_key"], "pony:pa_session_abc");
}

#[test]
fn phase2_anthropic_request_options_places_single_ephemeral_breakpoint_on_history_tail() {
    let cfg = ResolvedProviderSelection {
        requested_name: "anthropic".to_string(),
        provider_name: "anthropic".to_string(),
        protocol: ProviderProtocol::AnthropicMessages,
        base_url: "https://api.anthropic.com".to_string(),
        auth_type: ProviderAuthType::Auto,
        api_key_env_var: "ANTHROPIC_API_KEY".to_string(),
        api_key: Some("k".to_string()),
        model: "claude-sonnet-4".to_string(),
        temperature: 0.2,
        max_output_tokens: 1024,
        reasoning_effort: None,
        reasoning_budget_tokens: None,
        capabilities: ProviderModelCapabilities::default(),
        thinking_param_pattern: ThinkingParamPattern::None,
    };
    // Multi-hop body with stale breakpoint on earlier message + trailing thinking block
    let body = with_anthropic_request_options(
        json!({
            "model": "claude-sonnet-4",
            "messages": [
                {
                    "role": "user",
                    "content": [{"type": "text", "text": "turn 1", "cache_control": {"type": "ephemeral"}}]
                },
                {
                    "role": "assistant",
                    "content": [
                        {"type": "thinking", "thinking": "hmm", "signature": "sig"},
                        {"type": "text", "text": "answer 1"}
                    ]
                },
                {
                    "role": "user",
                    "content": "turn 2"
                }
            ]
        }),
        &cfg,
    );
    let msgs = body["messages"].as_array().expect("messages array");
    // Stale breakpoint on msg[0] stripped
    assert!(msgs[0]["content"][0].get("cache_control").is_none());
    // Last message String content promoted to block with ephemeral breakpoint
    assert_eq!(msgs[2]["content"][0]["text"], "turn 2");
    assert_eq!(msgs[2]["content"][0]["cache_control"]["type"], "ephemeral");

    // Total cache_control breakpoints across all messages must be exactly 1
    let bp_count: usize = msgs
        .iter()
        .filter_map(|m| m["content"].as_array())
        .flat_map(|blocks| blocks.iter())
        .filter(|b| b.get("cache_control").is_some())
        .count();
    assert_eq!(bp_count, 1);

    // thinking, redacted_thinking, empty text, and malformed text blocks are skipped
    let body2 = with_anthropic_request_options(
        json!({
            "model": "claude-sonnet-4",
            "messages": [
                {
                    "role": "assistant",
                    "content": [
                        {"type": "text", "text": "answer"},
                        {"type": "text", "text": ""},
                        {"type": "text"},
                        {"type": "redacted_thinking", "data": "opaque"},
                        {"type": "thinking", "thinking": "internal", "signature": "sig"}
                    ]
                }
            ]
        }),
        &cfg,
    );
    let blocks2 = body2["messages"][0]["content"].as_array().expect("blocks");
    assert_eq!(blocks2[0]["cache_control"]["type"], "ephemeral");
    for idx in 1..blocks2.len() {
        assert!(blocks2[idx].get("cache_control").is_none());
    }
}

#[test]
fn external_mcp_tools_are_permutation_invariant_across_openai_responses_and_anthropic_wire_builders() {
    let ext_a = vec![
        ToolDefinition { name: "mcp__zeta__run", description: "z", input_schema: json!({ "type": "object" }) },
        ToolDefinition { name: "mcp.beta", description: "b", input_schema: json!({ "type": "object" }) },
        ToolDefinition { name: "mcp__alpha__read", description: "a", input_schema: json!({ "type": "object" }) },
    ];
    let ext_b: Vec<ToolDefinition> = ext_a.iter().rev().cloned().collect();

    // 1) External-only (legacy fallback) permutation invariance across all 3 wire builders
    assert_eq!(openai_tools_payload(&ext_a), openai_tools_payload(&ext_b));
    assert_eq!(anthropic_tools_payload(&ext_a), anthropic_tools_payload(&ext_b));
    assert_eq!(
        responses_api::responses_tools_payload(&ext_a),
        responses_api::responses_tools_payload(&ext_b)
    );
    let oa_ext = openai_tools_payload(&ext_a);
    let fallback_names: Vec<&str> = oa_ext
        .iter()
        .filter_map(|t| t["function"]["name"].as_str())
        .collect();
    assert_eq!(fallback_names, vec!["mcp__dot__beta", "mcp__alpha__read", "mcp__zeta__run"]);

    // 2) Mixed builtin + external permutation invariance across all 3 wire builders
    let mut mixed_a = pony_protocol::tool_contract::builtin_tools();
    mixed_a.extend(ext_a);
    let mut mixed_b = pony_protocol::tool_contract::builtin_tools();
    mixed_b.extend(ext_b);
    assert_eq!(openai_tools_payload(&mixed_a), openai_tools_payload(&mixed_b));
    assert_eq!(anthropic_tools_payload(&mixed_a), anthropic_tools_payload(&mixed_b));
    assert_eq!(
        responses_api::responses_tools_payload(&mixed_a),
        responses_api::responses_tools_payload(&mixed_b)
    );
}
