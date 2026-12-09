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
