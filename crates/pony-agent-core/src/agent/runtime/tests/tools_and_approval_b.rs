use super::super::*;
use super::*;

/// 同工具连续失败闸的环境变量解析（非法值一律回退默认，禁止静默取 0 造成「永不触发」）。
#[test]
fn same_tool_failure_limit_parses_env() {
    assert_eq!(parse_max_consecutive_same_tool_failures(Some("5")), 5);
    assert_eq!(
        parse_max_consecutive_same_tool_failures(Some("-1")),
        DEFAULT_MAX_CONSECUTIVE_SAME_TOOL_FAILURES
    );
    assert_eq!(
        parse_max_consecutive_same_tool_failures(None),
        DEFAULT_MAX_CONSECUTIVE_SAME_TOOL_FAILURES
    );
}

// ── 空洞 tool call 兜底：上游回 name="" arguments={} 时丢弃转纯文本，不整轮 failed ──

#[test]
fn empty_tool_call_with_empty_arguments_is_dropped_to_text() {
    use crate::agent::runtime::stream_support::normalize_tool_directive;
    use crate::agent::tools::ToolCall;

    let normalized = normalize_tool_directive(
        ToolCall {
            call_id: None,
            name: "".to_string(),
            arguments: json!({}),
            plan: None,
        },
        None,
        "",
        None,
        None,
    )
    .expect("空洞 tool call 应被丢弃而非报错");
    assert!(normalized.tool_call.is_none());
    assert!(!normalized.output_text.trim().is_empty());
}

// ── PA-100：参数推断门——query+startLine 组合必须路由到 gather，而不是 segment ────────────

#[test]
fn tool_name_inference_routes_gather_signals_before_start_line() {
    use crate::agent::runtime::stream_support::infer_tool_name_from_arguments;

    // F1 之后 {path, query, startLine} 是合法的 gather 搜索+翻页组合；
    // 若先命中 startLine→segment（schema 无 query），会换门复现 invalid_arguments。
    assert_eq!(
        infer_tool_name_from_arguments(&json!({
            "path": "src/lib.rs",
            "query": "TokenManager",
            "startLine": 80
        }))
        .as_deref(),
        Some("workspace_gather_context")
    );

    // 纯分页仍归 segment。
    assert_eq!(
        infer_tool_name_from_arguments(&json!({ "path": "src/lib.rs", "startLine": 80 }))
            .as_deref(),
        Some("workspace_read_file_segment")
    );

    // 既有行为回归：lineCount 单独出现时仍指向 gather。
    assert_eq!(
        infer_tool_name_from_arguments(&json!({ "path": "src/lib.rs", "lineCount": 40 }))
            .as_deref(),
        Some("workspace_gather_context")
    );

    // PA-100 审核 A 缺失测试④：{startLine,lineCount} 组合在门序调整后路由 gather
    // （旧行为 segment）——钉住防止未来回调时无声翻转。
    assert_eq!(
        infer_tool_name_from_arguments(&json!({
            "path": "src/lib.rs",
            "startLine": 80,
            "lineCount": 40
        }))
        .as_deref(),
        Some("workspace_gather_context")
    );
}

#[test]
fn registry_resource_tool_returns_structured_resource_result() {
    let mut runtime =
        build_runtime_for_test(test_provider_selection("http://localhost".to_string()));
    runtime.apply_mcp_source_snapshot(crate::agent::capability_bridge::McpSourceSnapshot {
        source: crate::agent::capability_bridge::CapabilitySourceView {
            source_id: "mcp-resource".to_string(),
            source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
            display_name: "Resource MCP".to_string(),
            availability: crate::agent::capability_bridge::CapabilityAvailability::Available,
            transport_kind: "stdio".to_string(),
            server_identity: "mcp://resource".to_string(),
            declared_capabilities: vec![crate::agent::capability_bridge::CapabilityKind::Resource],
            permission_profile: "host-mediated".to_string(),
            updated_at_ms: 1,
            last_ingress_observation: None,
        },
        capabilities: vec![crate::agent::capability_bridge::CapabilityView {
            capability_id: "mcp:resource:repo-index".to_string(),
            source_id: "mcp-resource".to_string(),
            source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
            kind: crate::agent::capability_bridge::CapabilityKind::Resource,
            label: "repo_index".to_string(),
            description: "Repository index".to_string(),
            invocation_mode:
                crate::agent::capability_bridge::CapabilityInvocationMode::ReadOnlyFetch,
            input_schema_summary: "{}".to_string(),
            safety_class: "read_only".to_string(),
            visibility: "default".to_string(),
            observability_tags: vec!["mcp".to_string(), "resource".to_string()],
            requires_approval: false,
            host_mediated: true,
            permission_scope: "workspace.read".to_string(),
        }],
    });

    let (tool_result, invocation_record, _) = runtime.execute_registered_tool_call(&ToolCall {
        call_id: None,
        name: "MCPResource".to_string(),
        arguments: json!({
            "capabilityId": "mcp:resource:repo-index",
            "arguments": { "path": "src" }
        }),
        plan: None,
    });

    // design Decision 11: the registry resource entrypoint fails closed with
    // `source_unavailable` until the real McpTransport-backed `McpResourceSurface` is wired;
    // the request arguments are never echoed back as resource content (PA-076 phase-7
    // review P1-1).
    assert_eq!(tool_result.status, "error");
    let payload =
        serde_json::from_str::<Value>(&tool_result.output).expect("resource tool output json");
    assert_eq!(
        payload.get("requestedCapabilityId").and_then(Value::as_str),
        Some("mcp:resource:repo-index")
    );
    assert_eq!(
        payload
            .get("error")
            .and_then(|error| error.get("code"))
            .and_then(Value::as_str),
        Some("source_unavailable")
    );
    assert_eq!(payload.get("content"), Some(&Value::Null));
    assert_eq!(
        invocation_record.capability_id.as_deref(),
        Some("mcp:resource:repo-index")
    );
    assert_eq!(
        invocation_record.capability_kind.as_deref(),
        Some("resource")
    );
    assert_eq!(
        invocation_record.invocation_mode.as_deref(),
        Some("read_only_fetch")
    );
    assert_eq!(
        invocation_record.failure_kind.as_deref(),
        Some("source_unavailable")
    );
}

#[test]
fn registry_resource_tool_accepts_canonical_and_dotted_aliases() {
    let mut runtime =
        build_runtime_for_test(test_provider_selection("http://localhost".to_string()));
    runtime.apply_mcp_source_snapshot(crate::agent::capability_bridge::McpSourceSnapshot {
        source: crate::agent::capability_bridge::CapabilitySourceView {
            source_id: "mcp-resource".to_string(),
            source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
            display_name: "Resource MCP".to_string(),
            availability: crate::agent::capability_bridge::CapabilityAvailability::Available,
            transport_kind: "stdio".to_string(),
            server_identity: "mcp://resource".to_string(),
            declared_capabilities: vec![crate::agent::capability_bridge::CapabilityKind::Resource],
            permission_profile: "host-mediated".to_string(),
            updated_at_ms: 1,
            last_ingress_observation: None,
        },
        capabilities: vec![crate::agent::capability_bridge::CapabilityView {
            capability_id: "mcp:resource:repo-index".to_string(),
            source_id: "mcp-resource".to_string(),
            source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
            kind: crate::agent::capability_bridge::CapabilityKind::Resource,
            label: "repo_index".to_string(),
            description: "Repository index".to_string(),
            invocation_mode:
                crate::agent::capability_bridge::CapabilityInvocationMode::ReadOnlyFetch,
            input_schema_summary: "{}".to_string(),
            safety_class: "read_only".to_string(),
            visibility: "default".to_string(),
            observability_tags: vec!["mcp".to_string(), "resource".to_string()],
            requires_approval: false,
            host_mediated: true,
            permission_scope: "workspace.read".to_string(),
        }],
    });

    for tool_name in ["mcp_resource_read", "mcp.resource_read"] {
        let (tool_result, invocation_record, _) = runtime.execute_registered_tool_call(&ToolCall {
            call_id: None,
            name: tool_name.to_string(),
            arguments: json!({
                "capabilityId": "mcp:resource:repo-index",
                "arguments": { "path": "src" }
            }),
            plan: None,
        });

        assert_eq!(tool_result.status, "error");
        assert_eq!(
            invocation_record.capability_id.as_deref(),
            Some("mcp:resource:repo-index")
        );
        assert_eq!(
            invocation_record.failure_kind.as_deref(),
            Some("source_unavailable")
        );
    }
}

#[test]
fn registry_resource_tool_requires_capability_id() {
    let runtime = build_runtime_for_test(test_provider_selection("http://localhost".to_string()));

    let (tool_result, invocation_record, _) = runtime.execute_registered_tool_call(&ToolCall {
        call_id: None,
        name: "MCPResource".to_string(),
        arguments: json!({}),
        plan: None,
    });

    assert_eq!(tool_result.status, "error");
    let payload =
        serde_json::from_str::<Value>(&tool_result.output).expect("resource error output json");
    assert_eq!(
        payload
            .get("error")
            .and_then(|error| error.get("code"))
            .and_then(Value::as_str),
        Some("missing_capability_id")
    );
    assert_eq!(
        invocation_record.failure_kind.as_deref(),
        Some("hook_blocked")
    );
}

#[test]
fn tool_search_returns_registry_tool_candidates() {
    let mut runtime =
        build_runtime_for_test(test_provider_selection("http://localhost".to_string()));
    runtime.apply_mcp_source_snapshot(crate::agent::capability_bridge::McpSourceSnapshot {
        source: crate::agent::capability_bridge::CapabilitySourceView {
            source_id: "mcp-tools".to_string(),
            source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
            display_name: "Tools MCP".to_string(),
            availability: crate::agent::capability_bridge::CapabilityAvailability::Available,
            transport_kind: "stdio".to_string(),
            server_identity: "mcp://tools".to_string(),
            declared_capabilities: vec![crate::agent::capability_bridge::CapabilityKind::Tool],
            permission_profile: "host-mediated".to_string(),
            updated_at_ms: 1,
            last_ingress_observation: None,
        },
        capabilities: vec![crate::agent::capability_bridge::CapabilityView {
            capability_id: "mcp:tool:workspace-search".to_string(),
            source_id: "mcp-tools".to_string(),
            source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
            kind: crate::agent::capability_bridge::CapabilityKind::Tool,
            label: "workspace_search".to_string(),
            description: "Search workspace files".to_string(),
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

    let (tool_result, invocation_record, _) = runtime.execute_registered_tool_call(&ToolCall {
        call_id: None,
        name: "ToolSearch".to_string(),
        arguments: json!({
            "query": "workspace",
            "sourceId": "mcp-tools",
            "limit": 5
        }),
        plan: None,
    });

    assert_eq!(tool_result.status, "ok");
    let payload =
        serde_json::from_str::<Value>(&tool_result.output).expect("tool search output json");
    assert_eq!(
        payload.get("candidateCount").and_then(Value::as_u64),
        Some(1)
    );
    let candidates = payload
        .get("candidates")
        .and_then(Value::as_array)
        .expect("tool search candidates array");
    assert_eq!(candidates.len(), 1);
    assert_eq!(
        candidates[0].get("capabilityId").and_then(Value::as_str),
        Some("mcp:tool:workspace-search")
    );
    assert_eq!(
        candidates[0].get("tool_name").and_then(Value::as_str),
        Some("workspace_search")
    );
    assert_eq!(
        candidates[0]
            .get("source")
            .and_then(|source| source.get("sourceId"))
            .and_then(Value::as_str),
        Some("mcp-tools")
    );
    assert!(
        candidates[0]
            .get("confidence")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            >= 0.7
    );
    assert_eq!(
        candidates[0].get("sourceId").and_then(Value::as_str),
        Some("mcp-tools")
    );
    assert_eq!(
        candidates[0].get("permissionScope").and_then(Value::as_str),
        Some("workspace.read")
    );
    assert_eq!(invocation_record.capability_kind.as_deref(), Some("tool"));
    assert_eq!(
        invocation_record.invocation_mode.as_deref(),
        Some("discovery")
    );
    assert_eq!(
        invocation_record.permission_scope.as_deref(),
        Some("capability.discovery")
    );
}

#[test]
fn tool_search_returns_empty_candidates_when_no_match_or_filtered_out() {
    let mut runtime =
        build_runtime_for_test(test_provider_selection("http://localhost".to_string()));
    runtime.apply_mcp_source_snapshot(crate::agent::capability_bridge::McpSourceSnapshot {
        source: crate::agent::capability_bridge::CapabilitySourceView {
            source_id: "mcp-tools".to_string(),
            source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
            display_name: "Tools MCP".to_string(),
            availability: crate::agent::capability_bridge::CapabilityAvailability::Available,
            transport_kind: "stdio".to_string(),
            server_identity: "mcp://tools".to_string(),
            declared_capabilities: vec![crate::agent::capability_bridge::CapabilityKind::Tool],
            permission_profile: "host-mediated".to_string(),
            updated_at_ms: 1,
            last_ingress_observation: None,
        },
        capabilities: vec![crate::agent::capability_bridge::CapabilityView {
            capability_id: "mcp:tool:workspace-search".to_string(),
            source_id: "mcp-tools".to_string(),
            source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
            kind: crate::agent::capability_bridge::CapabilityKind::Tool,
            label: "workspace_search".to_string(),
            description: "Search workspace files".to_string(),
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

    let (tool_result, _, _) = runtime.execute_registered_tool_call(&ToolCall {
        call_id: None,
        name: "ToolSearch".to_string(),
        arguments: json!({
            "query": "python",
            "sourceId": "other-tools",
            "limit": 5
        }),
        plan: None,
    });

    assert_eq!(tool_result.status, "ok");
    let payload =
        serde_json::from_str::<Value>(&tool_result.output).expect("tool search empty output json");
    assert_eq!(
        payload.get("candidateCount").and_then(Value::as_u64),
        Some(0)
    );
    assert_eq!(
        payload
            .get("candidates")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(0)
    );
}

#[test]
fn tool_search_clamps_limit_to_twenty() {
    let mut runtime =
        build_runtime_for_test(test_provider_selection("http://localhost".to_string()));
    let capabilities = (0..25)
        .map(|index| crate::agent::capability_bridge::CapabilityView {
            capability_id: format!("mcp:tool:item-{index}"),
            source_id: "mcp-tools".to_string(),
            source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
            kind: crate::agent::capability_bridge::CapabilityKind::Tool,
            label: format!("item_{index}"),
            description: format!("Item {index}"),
            invocation_mode:
                crate::agent::capability_bridge::CapabilityInvocationMode::DirectToolCall,
            input_schema_summary: "{}".to_string(),
            safety_class: "host_tool".to_string(),
            visibility: "default".to_string(),
            observability_tags: vec!["mcp".to_string(), "tool".to_string()],
            requires_approval: false,
            host_mediated: true,
            permission_scope: "workspace.read".to_string(),
        })
        .collect::<Vec<_>>();
    runtime.apply_mcp_source_snapshot(crate::agent::capability_bridge::McpSourceSnapshot {
        source: crate::agent::capability_bridge::CapabilitySourceView {
            source_id: "mcp-tools".to_string(),
            source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
            display_name: "Tools MCP".to_string(),
            availability: crate::agent::capability_bridge::CapabilityAvailability::Available,
            transport_kind: "stdio".to_string(),
            server_identity: "mcp://tools".to_string(),
            declared_capabilities: vec![crate::agent::capability_bridge::CapabilityKind::Tool],
            permission_profile: "host-mediated".to_string(),
            updated_at_ms: 1,
            last_ingress_observation: None,
        },
        capabilities,
    });

    let (tool_result, _, _) = runtime.execute_registered_tool_call(&ToolCall {
        call_id: None,
        name: "ToolSearch".to_string(),
        arguments: json!({
            "limit": 999
        }),
        plan: None,
    });

    assert_eq!(tool_result.status, "ok");
    let payload = serde_json::from_str::<Value>(&tool_result.output)
        .expect("tool search limited output json");
    assert_eq!(
        payload.get("candidateCount").and_then(Value::as_u64),
        Some(20)
    );
    assert_eq!(
        payload
            .get("candidates")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(20)
    );
}

#[test]
fn tool_search_accepts_canonical_and_dotted_aliases() {
    let mut runtime =
        build_runtime_for_test(test_provider_selection("http://localhost".to_string()));
    runtime.apply_mcp_source_snapshot(crate::agent::capability_bridge::McpSourceSnapshot {
        source: crate::agent::capability_bridge::CapabilitySourceView {
            source_id: "mcp-tools".to_string(),
            source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
            display_name: "Tools MCP".to_string(),
            availability: crate::agent::capability_bridge::CapabilityAvailability::Available,
            transport_kind: "stdio".to_string(),
            server_identity: "mcp://tools".to_string(),
            declared_capabilities: vec![crate::agent::capability_bridge::CapabilityKind::Tool],
            permission_profile: "host-mediated".to_string(),
            updated_at_ms: 1,
            last_ingress_observation: None,
        },
        capabilities: vec![crate::agent::capability_bridge::CapabilityView {
            capability_id: "mcp:tool:workspace-search".to_string(),
            source_id: "mcp-tools".to_string(),
            source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
            kind: crate::agent::capability_bridge::CapabilityKind::Tool,
            label: "workspace_search".to_string(),
            description: "Search workspace files".to_string(),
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

    for tool_name in ["tool_search", "tool.search"] {
        let (tool_result, _, _) = runtime.execute_registered_tool_call(&ToolCall {
            call_id: None,
            name: tool_name.to_string(),
            arguments: json!({
                "query": "workspace",
                "sourceId": "mcp-tools",
                "limit": 5
            }),
            plan: None,
        });

        assert_eq!(tool_result.status, "ok");
        let payload =
            serde_json::from_str::<Value>(&tool_result.output).expect("tool search output json");
        assert_eq!(
            payload.get("candidateCount").and_then(Value::as_u64),
            Some(1)
        );
    }
}

#[test]
fn governed_ask_host_and_runtime_share_same_dispatcher() {
    // PA-076 P1-1: HostControlPlane built via `with_runtime` must share the runtime's
    // governed dispatcher so host `ask_answer` hits the pending request the runtime
    // persisted. This also exercises the `build()` auto-wiring: no explicit
    // `ask_dispatcher` is passed.
    let workspace = temp_workspace_dir("ask-shared-dispatch");
    let executor = build_governed_executor(Some(workspace.clone()), None);
    let runtime = AgentRuntime::with_dependencies(
        SessionStore::memory_only(),
        Box::new(ProviderRegistryStore::new()),
        Box::new(executor),
        Box::new(LocalTurnPlanner),
        Box::new(DefaultTurnContextBuilder),
        Box::new(DefaultTurnTelemetryBuilder),
    );

    let runtime_dispatcher = runtime
        .governed_dispatcher()
        .expect("runtime must have a governed dispatcher");

    // Control plane built with this runtime shares its dispatcher (no explicit
    // ask_dispatcher → auto-wired via build()). The durable Ask store is injected explicitly:
    // this runtime's session store is memory-only, and the scoped CAS surface requires a
    // persisted record (ADR 0074 contract §4 — no memory-mirror fallback).
    let ask_store: Arc<dyn crate::agent::ask_persistence::AskPersistenceStore> = Arc::from(
        crate::agent::ask_persistence::open_in_memory_ask_store()
            .expect("in-memory ask store must open"),
    );
    let control_plane = HostControlPlaneBuilder::new()
        .runtime(runtime)
        .ask_store(Arc::clone(&ask_store))
        .build();

    // Same Arc pointer → host answer hits the runtime's store.
    assert!(Arc::ptr_eq(
        &control_plane.ask_dispatcher,
        &runtime_dispatcher
    ));

    // Dispatch an Ask through the shared dispatcher.
    let outcome = control_plane.ask_dispatcher.dispatch_governed(
        ToolDispatchRequest {
            origin: InvocationOrigin::Model,
            descriptor_id: "Ask".to_string(),
            call_id: "call-shared".to_string(),
            arguments: json!({ "question": "共享测试", "description": "test" }),
        },
        &DispatchContext {
            session_id: Some("session-shared".to_string()),
            run_id: Some("run-shared".to_string()),
            turn_id: Some("turn-shared".to_string()),
            ..Default::default()
        },
    );
    assert!(
        outcome.control_outcome.is_some(),
        "expected pending control outcome, got: {:?} / result={:?}",
        outcome.control_outcome,
        outcome.result
    );
    let request_id = outcome.control_outcome.unwrap().request_id;

    // Host answers through the scoped control-plane surface — same dispatcher → CAS succeeds.
    let consumed = control_plane
        .answer_ask_in_session("session-shared", &request_id, 1, json!("是的"))
        .expect("answer must hit the same pending request");
    let consumed_request = serde_json::from_value::<ControlRequestConsumed>(consumed)
        .expect("consumed request projection");
    assert_eq!(
        consumed_request.request.state,
        PendingControlRequestState::Consumed
    );
}

/// ① wire 级请求体断言（N=2）。
#[test]
fn d2_batch_tool_results_wire_shape_openai_and_anthropic() {
    // ---- OpenAI chat completions：1 assistant（全部 tool_calls）+ **N 条** role=tool ----
    let openai_server = MockHttpServer::start(vec![json_response(json!({
        "choices": [
            {
                "message": {
                    "role": "assistant",
                    "content": "两个工具结果已汇总。"
                }
            }
        ],
        "usage": { "prompt_tokens": 30, "completion_tokens": 8, "total_tokens": 38 }
    }))]);
    let openai_manager = ProviderManager::new(d2_batch_provider_selection(
        openai_server.base_url.clone(),
    ));
    let request = d2_batch_provider_request();
    let tools = d2_batch_tools();
    let calls = vec![
        d2_tool_call("call_read", "read_file"),
        d2_tool_call("call_list", "list_dir"),
    ];
    let results = vec![
        d2_tool_result("read_file", "read ok"),
        d2_tool_result("list_dir", "list ok"),
    ];
    let mut openai_accumulated = Vec::new();
    let openai_response = openai_manager
        .continue_with_tool_results(
            &request,
            &tools,
            &mut openai_accumulated,
            None,
            &calls,
            &results,
        )
        .expect("批量 followup（OpenAI）应成功");

    let openai_recorded = openai_server.finish();
    assert_eq!(
        openai_recorded.len(),
        1,
        "整批工具结果必须只发一次 followup 请求，实际 {} 次",
        openai_recorded.len()
    );
    let openai_body: Value =
        serde_json::from_str(&openai_recorded[0]).expect("openai body 应为 json");
    assert_eq!(
        openai_body.get("stream").and_then(Value::as_bool),
        Some(false),
        "N>1 走既有同步 post 通道"
    );
    let openai_messages = openai_body
        .get("messages")
        .and_then(Value::as_array)
        .expect("openai messages");
    let tool_messages: Vec<&Value> = openai_messages
        .iter()
        .filter(|message| message.get("role").and_then(Value::as_str) == Some("tool"))
        .collect();
    assert_eq!(
        tool_messages.len(),
        2,
        "N=2 时 role=tool 消息必须恰 2 条（每调用一条），实际 {openai_messages:?}"
    );
    let tool_message_ids: Vec<&str> = tool_messages
        .iter()
        .map(|message| {
            message
                .get("tool_call_id")
                .and_then(Value::as_str)
                .expect("role=tool 必须带 tool_call_id")
        })
        .collect();
    assert_eq!(
        tool_message_ids,
        vec!["call_read", "call_list"],
        "tool 消息的 tool_call_id 必须与执行顺序一致"
    );
    let assistant_tool_messages: Vec<&Value> = openai_messages
        .iter()
        .filter(|message| {
            message.get("role").and_then(Value::as_str) == Some("assistant")
                && message
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .map(|calls| !calls.is_empty())
                    .unwrap_or(false)
        })
        .collect();
    assert_eq!(
        assistant_tool_messages.len(),
        1,
        "回填的 assistant 必须是**一条**消息承载全部 tool_calls"
    );
    let assistant_tool_call_ids: Vec<&str> = assistant_tool_messages[0]
        .get("tool_calls")
        .and_then(Value::as_array)
        .expect("assistant tool_calls")
        .iter()
        .map(|call| call.get("id").and_then(Value::as_str).expect("tool_call id"))
        .collect();
    assert_eq!(
        assistant_tool_call_ids,
        vec!["call_read", "call_list"],
        "assistant.tool_calls 顺序必须与执行顺序一致"
    );
    assert_eq!(openai_response.output_text, "两个工具结果已汇总。");
    assert_eq!(openai_response.provider_source, "provider_followup_sync");
    // 累积转录被更新为「基础 + assistant + 2 tool」，供下一跳复用。
    assert_eq!(openai_accumulated.len(), openai_messages.len());

    // ---- Anthropic：1 assistant（全部 tool_use）+ **1 条** user（N 个 tool_result）----
    let anthropic_server = MockHttpServer::start(vec![json_response(json!({
        "content": [{ "type": "text", "text": "两个工具结果已汇总。" }],
        "usage": { "input_tokens": 20, "output_tokens": 9 }
    }))]);
    let anthropic_manager = ProviderManager::new(d2_anthropic_provider_selection(
        anthropic_server.base_url.clone(),
    ));
    let anthropic_calls = vec![
        d2_tool_call("toolu_read", "read_file"),
        d2_tool_call("toolu_list", "list_dir"),
    ];
    let anthropic_results = vec![
        d2_tool_result("read_file", "read ok"),
        d2_tool_result("list_dir", "list ok"),
    ];
    let mut anthropic_request = request.clone();
    anthropic_request.model = "claude-sonnet-5".to_string();
    let mut anthropic_accumulated = Vec::new();
    let anthropic_response = anthropic_manager
        .continue_with_tool_results(
            &anthropic_request,
            &tools,
            &mut anthropic_accumulated,
            None,
            &anthropic_calls,
            &anthropic_results,
        )
        .expect("批量 followup（Anthropic）应成功");

    let anthropic_recorded = anthropic_server.finish();
    assert_eq!(
        anthropic_recorded.len(),
        1,
        "整批工具结果必须只发一次 followup 请求，实际 {} 次",
        anthropic_recorded.len()
    );
    let anthropic_body: Value =
        serde_json::from_str(&anthropic_recorded[0]).expect("anthropic body 应为 json");
    let anthropic_messages = anthropic_body
        .get("messages")
        .and_then(Value::as_array)
        .expect("anthropic messages");
    assert_eq!(
        anthropic_messages.len(),
        3,
        "基础 user + 1 assistant + 1 user(tool_result)，实际 {anthropic_messages:?}"
    );
    let assistant_blocks = anthropic_messages[1]
        .get("content")
        .and_then(Value::as_array)
        .expect("assistant content blocks");
    let tool_use_ids: Vec<&str> = assistant_blocks
        .iter()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"))
        .map(|block| block.get("id").and_then(Value::as_str).expect("tool_use id"))
        .collect();
    assert_eq!(
        tool_use_ids,
        vec!["toolu_read", "toolu_list"],
        "assistant 必须承载全部 tool_use 且保序"
    );
    let tool_result_messages: Vec<&Value> = anthropic_messages
        .iter()
        .filter(|message| {
            message
                .get("content")
                .and_then(Value::as_array)
                .map(|blocks| {
                    blocks
                        .iter()
                        .any(|block| block.get("type").and_then(Value::as_str) == Some("tool_result"))
                })
                .unwrap_or(false)
        })
        .collect();
    assert_eq!(
        tool_result_messages.len(),
        1,
        "N 个 tool_result 必须收在**一条** user 消息里（拆成多条会触发上游 400）"
    );
    assert_eq!(
        tool_result_messages[0].get("role").and_then(Value::as_str),
        Some("user")
    );
    let tool_result_blocks = tool_result_messages[0]
        .get("content")
        .and_then(Value::as_array)
        .expect("tool_result blocks");
    assert_eq!(tool_result_blocks.len(), 2, "user.content 必须含 2 个 tool_result");
    assert!(tool_result_blocks
        .iter()
        .all(|block| block.get("type").and_then(Value::as_str) == Some("tool_result")));
    let tool_result_ids: Vec<&str> = tool_result_blocks
        .iter()
        .map(|block| {
            block
                .get("tool_use_id")
                .and_then(Value::as_str)
                .expect("tool_result 必须带 tool_use_id")
        })
        .collect();
    assert_eq!(
        tool_result_ids,
        vec!["toolu_read", "toolu_list"],
        "tool_result 的 tool_use_id 必须与执行顺序一致"
    );
    assert_eq!(anthropic_response.output_text, "两个工具结果已汇总。");
    assert_eq!(anthropic_response.provider_source, "provider_followup_sync");
    assert_eq!(anthropic_accumulated.len(), anthropic_messages.len());
}

/// ② N=1：批量入口必须**逐字委派**既有 1:1 入口（同请求体 / 同响应 / 同累积转录）。
#[test]
fn d2_batch_tool_results_single_call_delegates_to_one_to_one_entry() {
    let server = MockHttpServer::start(vec![
        json_completion("单调用回填完成。"),
        json_completion("单调用回填完成。"),
    ]);
    let manager = ProviderManager::new(d2_batch_provider_selection(server.base_url.clone()));
    let request = d2_batch_provider_request();
    let tools = d2_batch_tools();
    let calls = vec![d2_tool_call("call_one", "read_file")];
    let results = vec![d2_tool_result("read_file", "read ok")];
    let assistant = json!({
        "role": "assistant",
        "content": "先读文件。",
        "tool_calls": [{
            "id": "call_one",
            "type": "function",
            "function": { "name": "read_file", "arguments": "{\"path\":\".\"}" }
        }]
    });

    let mut batch_accumulated = Vec::new();
    let batch_response = manager
        .continue_with_tool_results(
            &request,
            &tools,
            &mut batch_accumulated,
            Some(&assistant),
            &calls,
            &results,
        )
        .expect("N=1 批量入口应成功");
    let mut legacy_accumulated = Vec::new();
    let legacy_response = manager
        .continue_with_tool_result(
            &request,
            &tools,
            &mut legacy_accumulated,
            Some(&assistant),
            &calls[0],
            &results[0],
        )
        .expect("既有 1:1 入口应成功");

    let recorded = server.finish();
    assert_eq!(recorded.len(), 2, "两个入口各发一次请求");
    let batch_body: Value = serde_json::from_str(&recorded[0]).expect("batch body 应为 json");
    let legacy_body: Value = serde_json::from_str(&recorded[1]).expect("legacy body 应为 json");
    assert_eq!(
        batch_body, legacy_body,
        "N=1 时批量入口的 wire 请求体必须与既有 1:1 入口逐字相同（委派等价）"
    );
    assert_eq!(batch_response.output_text, legacy_response.output_text);
    assert_eq!(
        batch_response.provider_source, legacy_response.provider_source,
        "N=1 必须落在既有 provider_source（provider_followup_sync）"
    );
    assert_eq!(
        batch_accumulated, legacy_accumulated,
        "累积转录必须与 1:1 路径完全一致"
    );
}

/// ③ 长度不匹配：返回 `Err` 且 mock server **零请求**（同步 + 流式入口各验一次）。
#[test]
fn d2_batch_tool_results_length_mismatch_sends_zero_requests() {
    let sync_server = MockHttpServer::start(vec![json_completion("不该被调用")]);
    let stream_server = MockHttpServer::start(vec![json_completion("不该被调用")]);
    let sync_manager = ProviderManager::new(d2_batch_provider_selection(
        sync_server.base_url.clone(),
    ));
    let stream_manager = ProviderManager::new(d2_batch_provider_selection(
        stream_server.base_url.clone(),
    ));
    let request = d2_batch_provider_request();
    let tools = d2_batch_tools();
    let calls = vec![
        d2_tool_call("call_a", "read_file"),
        d2_tool_call("call_b", "list_dir"),
    ];
    let results = vec![d2_tool_result("read_file", "read ok")];
    let expected = "tool_calls/tool_results length mismatch: calls=2 results=1";

    let mut accumulated = Vec::new();
    let sync_error = sync_manager
        .continue_with_tool_results(&request, &tools, &mut accumulated, None, &calls, &results)
        .expect_err("长度不匹配必须返回 Err");
    assert_eq!(sync_error, expected);
    let stream_error = stream_manager
        .continue_with_tool_results_stream(
            &request,
            &tools,
            &mut accumulated,
            None,
            &calls,
            &results,
            |_chunk| {},
        )
        .expect_err("长度不匹配（流式入口）必须返回 Err");
    assert_eq!(stream_error, expected);
    assert!(
        accumulated.is_empty(),
        "长度不匹配不得写入累积转录，实际 {accumulated:?}"
    );

    let sync_recorded = sync_server.finish();
    let stream_recorded = stream_server.finish();
    assert!(
        sync_recorded.is_empty(),
        "长度不匹配时同步入口不得发任何请求，实际记录 {} 条：{sync_recorded:?}",
        sync_recorded.len()
    );
    assert!(
        stream_recorded.is_empty(),
        "长度不匹配时流式入口不得发任何请求，实际记录 {} 条：{stream_recorded:?}",
        stream_recorded.len()
    );
}

/// D3a ①：OpenAI 一次返回 2 个 `tool_calls` ⇒ **两个工具都执行**（两份工具结果），
/// 且批后**一次** followup 的请求体是「1 条 assistant（含全部 tool_calls）+ 2 条 `role=tool`」。
#[test]
fn run_turn_executes_batch_of_openai_tool_calls_and_backfills_one_assistant_plus_n_tool_messages() {
    let final_text = "两个工具都已执行完成。";
    let server = MockHttpServer::start(vec![
        json_response(decision_tool_calls_batch(&[
            ("workspace_list_files", json!({"path": ".", "limit": 40})),
            ("workspace_read_file", json!({"path": "tauri.conf.json"})),
        ])),
        json_completion(final_text),
    ]);
    let executed: Arc<Mutex<Vec<ToolCall>>> = Arc::new(Mutex::new(Vec::new()));
    let runtime = build_runtime_for_test_with_tool_executor(
        test_provider_selection(server.base_url.clone()),
        Box::new(RecordingToolExecutor {
            calls: Arc::clone(&executed),
        }),
    );

    let result = runtime.run_turn(TurnInput {
        message: "先看目录再读配置。".to_string(),
        display_message: None,
        provider_id: None,
        model_id: None,
        reasoning_effort: None,
        workspace_mode: None,
        tool_authorization_mode: None,
        session_id: Some("sync-batch-tool-calls".to_string()),
        node_id: None,
        history: Vec::new(),
        images: Vec::new(),
        workspace_id: None,
        plan_execution_approval: None,
    });
    let request_bodies = server.finish();

    assert_eq!(result.phase, "ready");
    assert_eq!(result.assistant_message, final_text);

    // ① 两个调用都执行，且顺序 = 上游顺序。
    let recorded = executed.lock().unwrap().clone();
    assert_eq!(
        recorded.len(),
        2,
        "批内两个调用都必须执行，实际 {recorded:?}"
    );
    assert_eq!(recorded[0].name, "workspace_list_files");
    assert_eq!(recorded[1].name, "workspace_read_file");

    // ② 两份工具结果（逐调用一条 hop 记录 ⇒ 两条顶层工具活动）。
    assert_eq!(result.tool_activities.len(), 2);
    // 工具活动用模型可见名（`List` / `Read`），顺序 = 批内执行顺序。
    assert_eq!(result.tool_activities[0].name, "List");
    assert_eq!(result.tool_activities[1].name, "Read");

    // ③ 批后只有**一次** followup 请求（初始决策 1 + 批后 1 = 2），且形状为 1 assistant + N tool。
    assert_eq!(
        request_bodies.len(),
        2,
        "批执行后应只发一次 followup，实际请求数 {}",
        request_bodies.len()
    );
    let followup: serde_json::Value =
        serde_json::from_str(&request_bodies[1]).expect("followup 请求体必须是 JSON");
    let messages = followup["messages"]
        .as_array()
        .expect("followup 请求体必须带 messages 数组");
    let assistant_with_tool_calls: Vec<&serde_json::Value> = messages
        .iter()
        .filter(|message| {
            message["role"] == "assistant" && message.get("tool_calls").is_some()
        })
        .collect();
    assert_eq!(
        assistant_with_tool_calls.len(),
        1,
        "回填必须恰为一条 assistant 消息（携带全部 tool_calls），实际 messages={messages:?}"
    );
    let assistant_tool_calls = assistant_with_tool_calls[0]["tool_calls"]
        .as_array()
        .expect("assistant 消息的 tool_calls 必须是数组");
    assert_eq!(
        assistant_tool_calls.len(),
        2,
        "assistant 消息必须携带批内全部 2 个 tool_calls，实际 {assistant_tool_calls:?}"
    );
    let tool_messages: Vec<&serde_json::Value> = messages
        .iter()
        .filter(|message| message["role"] == "tool")
        .collect();
    assert_eq!(
        tool_messages.len(),
        2,
        "N 个结果必须各占一条 role=tool 消息，实际 messages={messages:?}"
    );
    assert_eq!(tool_messages[0]["tool_call_id"], "call_workspace_list_files");
    assert_eq!(tool_messages[1]["tool_call_id"], "call_workspace_read_file");
}

/// D4 ①（同步路径）：开关**开** + 2 个并发安全调用 ⇒ 都执行、回填**保序**，且并发确实发生。
#[test]
fn run_turn_parallel_tools_executes_concurrent_safe_segment_concurrently() {
    let _flag = with_parallel_tools(true);
    let final_text = "两个工具都已执行完成。";
    let server = MockHttpServer::start(vec![
        json_response(decision_tool_calls_batch(&[
            ("workspace_list_files", json!({"path": ".", "limit": 40})),
            ("workspace_read_file", json!({"path": "tauri.conf.json"})),
        ])),
        json_completion(final_text),
    ]);
    let probe = ConcurrencyProbeToolExecutor::new(2, PARALLEL_PROBE_RENDEZVOUS_BUDGET);
    let observed = ConcurrencyProbeToolExecutor {
        entries: Arc::clone(&probe.entries),
        active: Arc::clone(&probe.active),
        peak: Arc::clone(&probe.peak),
        expected_peak: probe.expected_peak,
        wait_budget: probe.wait_budget,
        rendezvous: Arc::clone(&probe.rendezvous),
    };
    let runtime = build_runtime_for_test_with_tool_executor(
        test_provider_selection(server.base_url.clone()),
        Box::new(observed),
    );

    let result = runtime.run_turn(parallel_batch_turn_input(
        "先看目录再读配置。",
        "sync-parallel-tools",
    ));
    let request_bodies = server.finish();

    assert_eq!(result.phase, "ready");
    assert_eq!(result.assistant_message, final_text);
    // 两个都执行。
    assert_eq!(
        probe.executed_names(),
        vec![
            "workspace_list_files".to_string(),
            "workspace_read_file".to_string()
        ],
        "批内两个安全调用都必须执行"
    );
    // 并发**确实发生**（不是只断「都执行了」）。
    assert!(
        probe.peak() >= 2,
        "并发段必须真的重叠执行，实测峰值并发 {}",
        probe.peak()
    );
    // 回填保序：tool 消息顺序 = 上游顺序（与完成先后无关）。
    assert_eq!(request_bodies.len(), 2, "批后只发一次 followup");
    assert_eq!(
        followup_tool_call_ids(&request_bodies[1]),
        vec![
            "call_workspace_list_files".to_string(),
            "call_workspace_read_file".to_string()
        ],
        "回填顺序必须与批内原序一致"
    );
    // 结果与调用**一一对应**（并发完成顺序不同，但 results[i] 必须属于 calls[i]）。
    let tool_messages = followup_tool_messages(&request_bodies[1]);
    assert!(
        tool_messages[0].1.contains("workspace_list_files"),
        "第 1 条结果必须来自第 1 个调用，实际 {}",
        tool_messages[0].1
    );
    assert!(
        tool_messages[1].1.contains("workspace_read_file"),
        "第 2 条结果必须来自第 2 个调用，实际 {}",
        tool_messages[1].1
    );
    // per-call 语义不丢：两条顶级工具活动。
    assert_eq!(result.tool_activities.len(), 2);
    assert_eq!(result.tool_activities[0].name, "List");
    assert_eq!(result.tool_activities[1].name, "Read");
}

/// D4 ②（同步路径）：开关**开** + 混入 `Run`（非并发安全）⇒ 并发段只含安全子集，
/// `Run` 独占执行（进入时在途并发恒为 1），回填仍保序。
#[test]
fn run_turn_parallel_tools_keeps_run_out_of_parallel_segment() {
    let _flag = with_parallel_tools(true);
    let server = MockHttpServer::start(vec![
        json_response(decision_tool_calls_batch(&[
            ("workspace_list_files", json!({"path": ".", "limit": 40})),
            ("workspace_read_file", json!({"path": "tauri.conf.json"})),
            ("workspace_run_command", json!({"command": "echo hi"})),
        ])),
        json_completion("三个工具都已执行完成。"),
    ]);
    let probe = ConcurrencyProbeToolExecutor::new(2, PARALLEL_PROBE_RENDEZVOUS_BUDGET);
    let observed = ConcurrencyProbeToolExecutor {
        entries: Arc::clone(&probe.entries),
        active: Arc::clone(&probe.active),
        peak: Arc::clone(&probe.peak),
        expected_peak: probe.expected_peak,
        wait_budget: probe.wait_budget,
        rendezvous: Arc::clone(&probe.rendezvous),
    };
    let runtime = build_runtime_for_test_with_tool_executor(
        test_provider_selection(server.base_url.clone()),
        Box::new(observed),
    );

    let result = runtime.run_turn(parallel_batch_turn_input(
        "读两个文件，再跑一条命令。",
        "sync-parallel-tools-mixed",
    ));
    let request_bodies = server.finish();

    assert_eq!(result.phase, "ready");
    assert_eq!(
        probe.executed_names(),
        vec![
            "workspace_list_files".to_string(),
            "workspace_read_file".to_string(),
            "workspace_run_command".to_string()
        ]
    );
    // 并发只发生在安全子集（List + Read）：峰值恰为 2。
    assert_eq!(
        probe.peak(),
        2,
        "并发段只应包含两个安全调用，实测峰值 {}",
        probe.peak()
    );
    // `Run` 绝不与任何调用重叠：进入时在途并发恒为 1。
    assert_eq!(
        probe.entry_concurrency_of("workspace_run_command"),
        vec![1],
        "Run 必须在并发段全部结束后独占执行"
    );
    assert_eq!(
        followup_tool_call_ids(&request_bodies[1]),
        vec![
            "call_workspace_list_files".to_string(),
            "call_workspace_read_file".to_string(),
            "call_workspace_run_command".to_string()
        ],
        "回填顺序必须与批内原序一致"
    );
    assert_eq!(result.tool_activities.len(), 3);
}

/// D4 ③（同步路径）：开关**关**（默认）⇒ 逐字现状：逐调用顺序执行，永不重叠。
#[test]
fn run_turn_parallel_tools_off_keeps_serial_execution() {
    let _flag = with_parallel_tools(false);
    let server = MockHttpServer::start(vec![
        json_response(decision_tool_calls_batch(&[
            ("workspace_list_files", json!({"path": ".", "limit": 40})),
            ("workspace_read_file", json!({"path": "tauri.conf.json"})),
        ])),
        json_completion("两个工具都已执行完成。"),
    ]);
    let probe = ConcurrencyProbeToolExecutor::new(2, PARALLEL_PROBE_SERIAL_WINDOW);
    let observed = ConcurrencyProbeToolExecutor {
        entries: Arc::clone(&probe.entries),
        active: Arc::clone(&probe.active),
        peak: Arc::clone(&probe.peak),
        expected_peak: probe.expected_peak,
        wait_budget: probe.wait_budget,
        rendezvous: Arc::clone(&probe.rendezvous),
    };
    let runtime = build_runtime_for_test_with_tool_executor(
        test_provider_selection(server.base_url.clone()),
        Box::new(observed),
    );

    let result = runtime.run_turn(parallel_batch_turn_input(
        "先看目录再读配置。",
        "sync-parallel-tools-off",
    ));
    let request_bodies = server.finish();

    assert_eq!(result.phase, "ready");
    assert_eq!(
        probe.executed_names(),
        vec![
            "workspace_list_files".to_string(),
            "workspace_read_file".to_string()
        ]
    );
    assert_eq!(
        probe.peak(),
        1,
        "开关关时必须逐调用顺序执行（实测峰值 {}）",
        probe.peak()
    );
    assert_eq!(
        followup_tool_call_ids(&request_bodies[1]),
        vec![
            "call_workspace_list_files".to_string(),
            "call_workspace_read_file".to_string()
        ]
    );
    assert_eq!(result.tool_activities.len(), 2);
}

// ── B060 C5：空名 + {"calls":[…非空…]} 必须修复为 BatchExecute（不报错、不丢弃）──

/// B060 契约 C5（`.dev-team/contract-matrix-b060.md`）：provider SSE 缺 name 的诊断降噪
/// 不得改变修复链路——空名 + 非空 `calls` 数组仍经参数推断修复为 `BatchExecute`。
#[test]
fn empty_tool_call_with_nonempty_calls_array_repairs_to_batch_execute() {
    use crate::agent::runtime::stream_support::normalize_tool_directive;
    use crate::agent::tools::ToolCall;

    // Arrange：批量并行子调用参数（calls 为非空数组），工具名缺失。
    let arguments = json!({
        "calls": [
            { "tool": "workspace_read_file", "arguments": { "path": "src/lib.rs" } },
            { "tool": "workspace_list_files", "arguments": { "path": "src" } }
        ]
    });

    // Act
    let normalized = normalize_tool_directive(
        ToolCall {
            call_id: Some("call_b060_batch".to_string()),
            name: "".to_string(),
            arguments: arguments.clone(),
            plan: None,
        },
        None,
        "",
        None,
        None,
    )
    .expect("C5：空名 + 非空 calls 数组必须可修复，不得报错");

    // Assert
    let repaired = normalized
        .tool_call
        .expect("C5：带 calls 参数的空名调用不得被丢弃");
    assert_eq!(
        repaired.name, "BatchExecute",
        "C5：非空 calls 数组必须修复为 BatchExecute"
    );
    assert_eq!(
        repaired.arguments, arguments,
        "C5：修复链路不得改写原始参数（calls 数组逐字保留）"
    );
    assert_eq!(
        repaired.call_id.as_deref(),
        Some("call_b060_batch"),
        "C5：修复链路必须原样保留 call_id"
    );
}
