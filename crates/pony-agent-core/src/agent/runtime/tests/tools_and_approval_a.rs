use super::super::*;
use super::*;

#[test]
fn anthropic_tool_turn_transcript_uses_native_tool_blocks() {
    let tool_call = ToolCall {
        call_id: Some("toolu_list".to_string()),
        name: "List".to_string(),
        arguments: json!({ "path": ".", "description": "列出当前目录" }),
        plan: None,
    };
    let hop = ToolTurnHopRecord {
        assistant_message: Some(json!({
            "role": "assistant",
            "content": [{
                "type": "tool_use",
                "id": "toolu_list",
                "name": "List",
                "input": { "path": ".", "description": "列出当前目录" }
            }]
        })),
        assistant_output_text: String::new(),
        assistant_reasoning_content: None,
        assistant_reasoning_content_value: None,
        tool_call,
        tool_result: crate::agent::tools::ToolResult {
            tool_name: "List".to_string(),
            status: "ok".to_string(),
            output: "Cargo.toml\nsrc".to_string(),
            duration_ms: 1,
            images: Vec::new(),
        },
    };
    let response = ProviderResponse {
        output_text: "Cargo.toml 和 src。".to_string(),
        tool_calls: Vec::new(),
        tool_call: None,
        reasoning_content: None,
        reasoning_content_value: None,
        assistant_message: Some(json!({
            "role": "assistant",
            "content": [{ "type": "text", "text": "Cargo.toml 和 src。" }]
        })),
        provider_source: "test".to_string(),
        provider_mode: "live".to_string(),
        fallback_reason: None,
        token_usage: None,
    };

    let transcript = native_transcript_for_tool_turn(
        &crate::agent::provider::ProviderProtocol::AnthropicMessages,
        "当前文件夹下有哪些文件？",
        &[hop],
        &response,
    )
    .expect("transcript should be built");

    assert_eq!(
        transcript[1]["content"][0]["type"].as_str(),
        Some("tool_use")
    );
    assert_eq!(transcript[2]["role"].as_str(), Some("user"));
    assert_eq!(
        transcript[2]["content"][0]["type"].as_str(),
        Some("tool_result")
    );
    assert!(transcript
        .iter()
        .all(|message| { message.get("role").and_then(Value::as_str) != Some("tool") }));
}

#[test]
fn capability_bridge_resolves_dotted_builtin_tool_calls_before_execution() {
    let runtime = build_runtime_for_test(test_provider_selection("http://localhost".to_string()));
    let execution = runtime.execute_capability_tool_call(&ToolCall {
        call_id: Some("call_time".to_string()),
        name: "time.now".to_string(),
        arguments: json!({}),
        plan: None,
    });

    assert_eq!(
        execution
            .capability
            .as_ref()
            .map(|capability| capability.capability_id.as_str()),
        Some("builtin:time_now")
    );
    assert_eq!(execution.tool_call.name, "time.now");
    assert_eq!(execution.tool_result.tool_name, "time.now");
    assert_eq!(execution.tool_result.status, "ok");
    assert_eq!(execution.failure_kind, None);
}

#[test]
fn runtime_hook_dispatch_returns_empty_for_unregistered_boundary() {
    let mut runtime =
        build_runtime_for_test(test_provider_selection("http://localhost".to_string()));
    runtime
        .register_hook_descriptor(observe_hook_descriptor(
            "observe.model",
            10,
            TurnHookPoint::ModelCallStart,
        ))
        .expect("register model hook");

    let traces = runtime
        .dispatch_hook_trace_records(TurnHookPoint::ToolCallEnd)
        .trace_records;

    assert!(traces.is_empty());
}

#[test]
fn capability_mediation_hooks_can_rewrite_arguments_before_tool_execution() {
    let _rt_guard = crate::agent::runtime_helper::TestRuntimeGuard::new();
    let recorded_calls = Arc::new(Mutex::new(Vec::new()));
    let selection = test_chat_provider_selection("http://localhost".to_string());
    let mut runtime = AgentRuntime::with_dependencies(
        SessionStore::memory_only(),
        Box::new(StaticResolver { selection }),
        Box::new(RecordingToolExecutor {
            calls: Arc::clone(&recorded_calls),
        }),
        Box::new(ForcedToolPlanner {
            tool_name: "workspace_list_files".to_string(),
            arguments: json!({"path":"."}),
        }),
        Box::new(DefaultTurnContextBuilder),
        Box::new(DefaultTurnTelemetryBuilder),
    );
    runtime.set_hook_executor_for_test(Box::new(TransformingCapabilityHookExecutor));
    runtime
        .register_hook_descriptor(transform_hook_descriptor(
            "capability.rewrite",
            10,
            TurnHookPoint::CapabilityResolve,
        ))
        .expect("register capability transform hook");

    let result = runtime.run_turn(TurnInput {
        message: "列出当前目录".to_string(),
        display_message: None,
        provider_id: None,
        model_id: None,
        reasoning_effort: None,
        workspace_mode: None,
        tool_authorization_mode: None,
        session_id: Some("capability-hook-rewrite".to_string()),
        node_id: None,
        history: Vec::new(),
        images: Vec::new(),
        workspace_id: None,
            harness_mode: None,
    });

    assert!(result
        .hook_trace_records
        .iter()
        .any(|record| record.hook_name == "capability.rewrite"));
    let calls = recorded_calls.lock().unwrap();
    let call = calls.last().expect("tool call should be recorded");
    assert_eq!(
        call.arguments.get("path").and_then(Value::as_str),
        Some("src-tauri")
    );

    let snapshot = runtime.load_session_snapshot(Some("capability-hook-rewrite"));
    let trace = snapshot
        .turn_trace_history
        .last()
        .expect("capability hook trace should persist");
    assert!(trace
        .hook_trace_records
        .iter()
        .any(|record| record.hook_name == "capability.rewrite"));
}

#[test]
fn planner_preflight_hooks_can_rewrite_tool_call_before_execution() {
    let _rt_guard = crate::agent::runtime_helper::TestRuntimeGuard::new();
    let recorded_calls = Arc::new(Mutex::new(Vec::new()));
    let selection = test_chat_provider_selection("http://localhost".to_string());
    let mut runtime = AgentRuntime::with_dependencies(
        SessionStore::memory_only(),
        Box::new(StaticResolver { selection }),
        Box::new(RecordingToolExecutor {
            calls: Arc::clone(&recorded_calls),
        }),
        Box::new(ForcedToolPlanner {
            tool_name: "workspace_list_files".to_string(),
            arguments: json!({"path":"."}),
        }),
        Box::new(DefaultTurnContextBuilder),
        Box::new(DefaultTurnTelemetryBuilder),
    );
    runtime.set_hook_executor_for_test(Box::new(TransformingPlannerHookExecutor));
    runtime
        .register_hook_descriptor(transform_hook_descriptor(
            "planner.preflight.rewrite",
            10,
            TurnHookPoint::PlannerTurnPreflight,
        ))
        .expect("register planner preflight transform hook");

    let result = runtime.run_turn(TurnInput {
        message: "列出当前目录".to_string(),
        display_message: None,
        provider_id: None,
        model_id: None,
        reasoning_effort: None,
        workspace_mode: None,
        tool_authorization_mode: None,
        session_id: Some("planner-preflight-rewrite".to_string()),
        node_id: None,
        history: Vec::new(),
        images: Vec::new(),
        workspace_id: None,
            harness_mode: None,
    });

    assert!(result
        .hook_trace_records
        .iter()
        .any(|record| record.hook_name == "planner.preflight.rewrite"));
    let calls = recorded_calls.lock().unwrap();
    let call = calls
        .last()
        .expect("planner preflight tool call should execute");
    assert_eq!(
        call.arguments.get("path").and_then(Value::as_str),
        Some("src-tauri")
    );

    let snapshot = runtime.load_session_snapshot(Some("planner-preflight-rewrite"));
    let trace = snapshot
        .turn_trace_history
        .last()
        .expect("planner preflight hook trace should persist");
    assert!(trace
        .hook_trace_records
        .iter()
        .any(|record| record.hook_name == "planner.preflight.rewrite"));
}

#[test]
fn planner_tool_selection_hooks_can_rewrite_selected_tool_before_execution() {
    let _rt_guard = crate::agent::runtime_helper::TestRuntimeGuard::new();
    let recorded_calls = Arc::new(Mutex::new(Vec::new()));
    let selection = test_chat_provider_selection("http://localhost".to_string());
    let mut runtime = AgentRuntime::with_dependencies(
        SessionStore::memory_only(),
        Box::new(StaticResolver { selection }),
        Box::new(RecordingToolExecutor {
            calls: Arc::clone(&recorded_calls),
        }),
        Box::new(ForcedToolPlanner {
            tool_name: "workspace_list_files".to_string(),
            arguments: json!({"path":"."}),
        }),
        Box::new(DefaultTurnContextBuilder),
        Box::new(DefaultTurnTelemetryBuilder),
    );
    runtime.set_hook_executor_for_test(Box::new(TransformingPlannerHookExecutor));
    runtime
        .register_hook_descriptor(transform_hook_descriptor(
            "planner.tool_selection.rewrite",
            10,
            TurnHookPoint::PlannerToolSelection,
        ))
        .expect("register planner tool-selection transform hook");

    let result = runtime.run_turn(TurnInput {
        message: "列出当前目录".to_string(),
        display_message: None,
        provider_id: None,
        model_id: None,
        reasoning_effort: None,
        workspace_mode: None,
        tool_authorization_mode: None,
        session_id: Some("planner-tool-selection-rewrite".to_string()),
        node_id: None,
        history: Vec::new(),
        images: Vec::new(),
        workspace_id: None,
            harness_mode: None,
    });

    assert!(result
        .hook_trace_records
        .iter()
        .any(|record| record.hook_name == "planner.tool_selection.rewrite"));
    let calls = recorded_calls.lock().unwrap();
    let call = calls
        .last()
        .expect("planner tool-selection call should execute");
    assert_eq!(
        call.arguments.get("path").and_then(Value::as_str),
        Some("tests")
    );

    let snapshot = runtime.load_session_snapshot(Some("planner-tool-selection-rewrite"));
    let trace = snapshot
        .turn_trace_history
        .last()
        .expect("planner tool-selection hook trace should persist");
    assert!(trace
        .hook_trace_records
        .iter()
        .any(|record| record.hook_name == "planner.tool_selection.rewrite"));
}

#[test]
fn skill_mediation_hooks_can_rewrite_arguments_before_skill_execution() {
    let _rt_guard = crate::agent::runtime_helper::TestRuntimeGuard::new();
    let recorded_calls = Arc::new(Mutex::new(Vec::new()));
    let selection = test_chat_provider_selection("http://localhost".to_string());
    let mut runtime = AgentRuntime::with_dependencies(
        SessionStore::memory_only(),
        Box::new(StaticResolver { selection }),
        Box::new(RecordingToolExecutor {
            calls: Arc::clone(&recorded_calls),
        }),
        Box::new(ForcedToolPlanner {
            tool_name: "echo_skill".to_string(),
            arguments: json!({"message":"original"}),
        }),
        Box::new(DefaultTurnContextBuilder),
        Box::new(DefaultTurnTelemetryBuilder),
    );
    runtime
        .apply_skill_source_snapshot(crate::agent::capability_bridge::SkillSourceSnapshot {
            source: crate::agent::capability_bridge::SkillSourceView {
                source_id: "builtin-skills".to_string(),
                source_kind: crate::agent::capability_bridge::SkillSourceKind::Host,
                display_name: "Builtin Skills".to_string(),
                availability: crate::agent::capability_bridge::CapabilityAvailability::Available,
                transport_kind: "host".to_string(),
                server_identity: "skills://builtin".to_string(),
                updated_at_ms: 1,
                last_ingress_observation: None,
            },
            skills: vec![crate::agent::capability_bridge::SkillDescriptor {
                skill_id: "skill:echo".to_string(),
                source_id: "builtin-skills".to_string(),
                source_kind: crate::agent::capability_bridge::SkillSourceKind::Host,
                label: "echo_skill".to_string(),
                description: "Echo message".to_string(),
                input_schema_summary: "{}".to_string(),
                safety_class: "".to_string(),
                visibility: "default".to_string(),
                observability_tags: vec![],
                requires_approval: false,
                host_mediated: false,
                permission_scope: "".to_string(),
                composed_capability_refs: vec!["builtin:echo_input".to_string()],
                composed_capability_kinds: vec![
                    crate::agent::capability_bridge::CapabilityKind::Tool,
                ],
                executable_in_v1: true,
            }],
        })
        .expect("skill snapshot should apply");
    runtime.set_hook_executor_for_test(Box::new(TransformingCapabilityHookExecutor));
    runtime
        .register_hook_descriptor(transform_hook_descriptor(
            "skill.rewrite",
            10,
            TurnHookPoint::SkillToolActionsResolve,
        ))
        .expect("register skill transform hook");

    let result = runtime.run_turn(TurnInput {
        message: "运行 skill".to_string(),
        display_message: None,
        provider_id: None,
        model_id: None,
        reasoning_effort: None,
        workspace_mode: None,
        tool_authorization_mode: None,
        session_id: Some("skill-hook-rewrite".to_string()),
        node_id: None,
        history: Vec::new(),
        images: Vec::new(),
        workspace_id: None,
            harness_mode: None,
    });

    assert!(result
        .hook_trace_records
        .iter()
        .any(|record| record.hook_name == "skill.rewrite"));
    let calls = recorded_calls.lock().unwrap();
    let call = calls.last().expect("skill tool call should be recorded");
    assert_eq!(
        call.arguments.get("message").and_then(Value::as_str),
        Some("patched by hook")
    );

    let snapshot = runtime.load_session_snapshot(Some("skill-hook-rewrite"));
    let trace = snapshot
        .turn_trace_history
        .last()
        .expect("skill hook trace should persist");
    assert!(trace
        .hook_trace_records
        .iter()
        .any(|record| record.hook_name == "skill.rewrite"));
}

#[test]
fn run_turn_fail_turn_policy_on_tool_call_start_returns_failed_before_tool_execution() {
    let server = MockHttpServer::start(vec![json_response(decision_tool_call(
        "workspace_list_files",
        json!({"path": ".", "limit": 40}),
    ))]);
    let tool_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut runtime = build_runtime_for_test_with_tool_executor(
        test_provider_selection(server.base_url.clone()),
        Box::new(CountingToolExecutor {
            calls: Arc::clone(&tool_calls),
        }),
    );
    runtime.set_hook_executor_for_test(Box::new(FailingHookExecutor));
    let mut descriptor = observe_hook_descriptor(
        "observe.sync-tool-start-failturn",
        10,
        TurnHookPoint::ToolCallStart,
    );
    descriptor.default_failure_policy = HookFailurePolicy::FailTurn;
    descriptor.allowed_failure_policies =
        vec![HookFailurePolicy::Degrade, HookFailurePolicy::FailTurn];
    runtime
        .register_hook_descriptor(descriptor)
        .expect("register sync tool-start failturn hook");

    let result = runtime.run_turn(TurnInput {
        message: "请先列出文件。".to_string(),
        display_message: None,
        provider_id: None,
        model_id: None,
        reasoning_effort: None,
        workspace_mode: None,
        tool_authorization_mode: None,
        session_id: Some("sync-tool-start-failturn".to_string()),
        node_id: None,
        history: Vec::new(),
        images: Vec::new(),
        workspace_id: None,
            harness_mode: None,
    });

    let request_bodies = server.finish();
    assert_eq!(request_bodies.len(), 1);
    assert_eq!(tool_calls.load(AtomicOrdering::SeqCst), 0);
    assert_eq!(result.phase, "failed");
    assert!(result
        .assistant_message
        .contains("observe.sync-tool-start-failturn"));
    assert!(result
        .hook_trace_records
        .iter()
        .any(|record| record.hook_name == "observe.sync-tool-start-failturn" && record.blocked));
}

#[test]
fn capability_bridge_returns_normalized_not_found_failure_for_unknown_tools() {
    let runtime = build_runtime_for_test(test_provider_selection("http://localhost".to_string()));
    let execution = runtime.execute_capability_tool_call(&ToolCall {
        call_id: Some("call_unknown".to_string()),
        name: "unknown_tool".to_string(),
        arguments: json!({ "path": "src" }),
        plan: None,
    });

    assert!(execution.capability.is_none());
    assert_eq!(execution.tool_result.status, "error");
    assert_eq!(
        execution.failure_kind,
        Some(CapabilityFailureKind::CapabilityNotFound)
    );
    assert!(execution.tool_result.output.contains("capability registry"));
}

#[test]
fn capability_bridge_resolves_host_registered_mcp_tool_snapshot() {
    let mut runtime =
        build_runtime_for_test(test_provider_selection("http://localhost".to_string()));
    runtime.apply_mcp_source_snapshot(crate::agent::capability_bridge::McpSourceSnapshot {
        source: crate::agent::capability_bridge::CapabilitySourceView {
            source_id: "mcp-local".to_string(),
            source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
            display_name: "Local MCP".to_string(),
            transport_kind: "stdio".to_string(),
            server_identity: "mcp://local".to_string(),
            availability: crate::agent::capability_bridge::CapabilityAvailability::Available,
            declared_capabilities: vec![crate::agent::capability_bridge::CapabilityKind::Tool],
            permission_profile: "host-mediated".to_string(),
            updated_at_ms: 1,
            last_ingress_observation: None,
        },
        capabilities: vec![crate::agent::capability_bridge::CapabilityView {
            capability_id: "mcp:tool:workspace_search".to_string(),
            source_id: "mcp-local".to_string(),
            source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
            kind: crate::agent::capability_bridge::CapabilityKind::Tool,
            label: "workspace_search".to_string(),
            description: "List files through MCP".to_string(),
            invocation_mode:
                crate::agent::capability_bridge::CapabilityInvocationMode::DirectToolCall,
            input_schema_summary: "{\"path\":\"string\"}".to_string(),
            safety_class: "host_tool".to_string(),
            visibility: "default".to_string(),
            observability_tags: vec!["mcp".to_string(), "tool".to_string()],
            requires_approval: false,
            host_mediated: true,
            permission_scope: "workspace.read".to_string(),
        }],
    });

    let execution = runtime.execute_capability_tool_call(&ToolCall {
        call_id: Some("call_workspace_search".to_string()),
        name: "workspace_search".to_string(),
        arguments: json!({ "path": "." }),
        plan: None,
    });

    assert_eq!(
        execution
            .capability
            .as_ref()
            .map(|capability| capability.capability_id.as_str()),
        Some("mcp:tool:workspace_search")
    );
    assert_eq!(execution.tool_result.status, "ok");
    assert_eq!(execution.failure_kind, None);
}

#[test]
fn capability_bridge_keeps_mcp_as_runtime_ingress_not_planner_scheduler_state() {
    let mut runtime =
        build_runtime_for_test(test_provider_selection("http://localhost".to_string()));
    runtime.apply_mcp_source_snapshot(crate::agent::capability_bridge::McpSourceSnapshot {
        source: crate::agent::capability_bridge::CapabilitySourceView {
            source_id: "mcp-local".to_string(),
            source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
            display_name: "Local MCP".to_string(),
            transport_kind: "stdio".to_string(),
            server_identity: "mcp://local".to_string(),
            availability: crate::agent::capability_bridge::CapabilityAvailability::Available,
            declared_capabilities: vec![crate::agent::capability_bridge::CapabilityKind::Tool],
            permission_profile: "host-mediated".to_string(),
            updated_at_ms: 1,
            last_ingress_observation: None,
        },
        capabilities: vec![crate::agent::capability_bridge::CapabilityView {
            capability_id: "mcp:tool:workspace_search".to_string(),
            source_id: "mcp-local".to_string(),
            source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
            kind: crate::agent::capability_bridge::CapabilityKind::Tool,
            label: "workspace_search".to_string(),
            description: "List files through MCP".to_string(),
            invocation_mode:
                crate::agent::capability_bridge::CapabilityInvocationMode::DirectToolCall,
            input_schema_summary: "{\"query\":\"string\"}".to_string(),
            safety_class: "host_tool".to_string(),
            visibility: "default".to_string(),
            observability_tags: vec!["mcp".to_string(), "tool".to_string()],
            requires_approval: false,
            host_mediated: true,
            permission_scope: "workspace.read".to_string(),
        }],
    });

    let planner = LocalTurnPlanner;
    let provider_tool_call = ToolCall {
        call_id: Some("call_workspace_search".to_string()),
        name: "workspace_search".to_string(),
        arguments: json!({ "query": "Cargo.toml" }),
        plan: None,
    };
    let planned = planner
        .select_tool_call(
            "搜索 Cargo.toml",
            &Vec::<TurnHistoryMessage>::new(),
            &[],
            Some(provider_tool_call),
        )
        .expect("planner should preserve provider tool call");

    assert_eq!(planned.name, "workspace_search");
    assert_eq!(planned.arguments, json!({ "query": "Cargo.toml" }));
    assert!(planned.arguments.get("sourceId").is_none());
    assert!(planned.arguments.get("transport").is_none());
    assert!(planned.arguments.get("capabilityId").is_none());

    let execution = runtime.execute_capability_tool_call(&planned);

    assert_eq!(
        execution
            .capability
            .as_ref()
            .map(|capability| capability.capability_id.as_str()),
        Some("mcp:tool:workspace_search")
    );
    assert_eq!(execution.tool_call.name, "workspace_search");
    assert_eq!(
        execution.tool_call.arguments,
        json!({ "query": "Cargo.toml" })
    );
    assert_eq!(execution.tool_result.status, "ok");
}

#[test]
fn capability_bridge_propagates_permission_denied_from_runtime_execution_path() {
    let mut runtime =
        build_runtime_for_test(test_provider_selection("http://localhost".to_string()));
    runtime.apply_mcp_source_snapshot(crate::agent::capability_bridge::McpSourceSnapshot {
        source: crate::agent::capability_bridge::CapabilitySourceView {
            source_id: "mcp-approval".to_string(),
            source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
            display_name: "Approval MCP".to_string(),
            transport_kind: "stdio".to_string(),
            server_identity: "mcp://approval".to_string(),
            availability: crate::agent::capability_bridge::CapabilityAvailability::Available,
            declared_capabilities: vec![crate::agent::capability_bridge::CapabilityKind::Tool],
            permission_profile: "requires-approval".to_string(),
            updated_at_ms: 1,
            last_ingress_observation: None,
        },
        capabilities: vec![crate::agent::capability_bridge::CapabilityView {
            capability_id: "mcp:tool:guarded_search".to_string(),
            source_id: "mcp-approval".to_string(),
            source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
            kind: crate::agent::capability_bridge::CapabilityKind::Tool,
            label: "guarded_search".to_string(),
            description: "Guarded search".to_string(),
            invocation_mode:
                crate::agent::capability_bridge::CapabilityInvocationMode::DirectToolCall,
            input_schema_summary: "{}".to_string(),
            safety_class: "host_tool".to_string(),
            visibility: "default".to_string(),
            observability_tags: vec!["mcp".to_string(), "tool".to_string()],
            requires_approval: true,
            host_mediated: false,
            permission_scope: "workspace.read".to_string(),
        }],
    });

    let execution = runtime.execute_capability_tool_call(&ToolCall {
        call_id: Some("call_guarded_search".to_string()),
        name: "guarded_search".to_string(),
        arguments: json!({}),
        plan: None,
    });

    assert_eq!(
        execution.failure_kind,
        Some(CapabilityFailureKind::PermissionDenied)
    );
    assert!(execution.tool_result.output.contains("审批"));
}

#[test]
fn skill_bridge_executes_tool_only_skill_without_second_scheduler() {
    let mut runtime =
        build_runtime_for_test(test_provider_selection("http://localhost".to_string()));
    runtime.apply_mcp_source_snapshot(crate::agent::capability_bridge::McpSourceSnapshot {
        source: crate::agent::capability_bridge::CapabilitySourceView {
            source_id: "mcp-skills".to_string(),
            source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
            display_name: "Skills MCP".to_string(),
            transport_kind: "stdio".to_string(),
            server_identity: "mcp://skills".to_string(),
            availability: crate::agent::capability_bridge::CapabilityAvailability::Available,
            declared_capabilities: vec![crate::agent::capability_bridge::CapabilityKind::Tool],
            permission_profile: "host-mediated".to_string(),
            updated_at_ms: 1,
            last_ingress_observation: None,
        },
        capabilities: vec![crate::agent::capability_bridge::CapabilityView {
            capability_id: "mcp:tool:workspace_search".to_string(),
            source_id: "mcp-skills".to_string(),
            source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
            kind: crate::agent::capability_bridge::CapabilityKind::Tool,
            label: "workspace_search".to_string(),
            description: "Search workspace".to_string(),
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
    runtime
        .apply_skill_source_snapshot(crate::agent::capability_bridge::SkillSourceSnapshot {
            source: crate::agent::capability_bridge::SkillSourceView {
                source_id: "host-skills".to_string(),
                source_kind: crate::agent::capability_bridge::SkillSourceKind::Host,
                display_name: "Host Skills".to_string(),
                availability: crate::agent::capability_bridge::CapabilityAvailability::Available,
                transport_kind: "host".to_string(),
                server_identity: "skills://host".to_string(),
                updated_at_ms: 2,
                last_ingress_observation: None,
            },
            skills: vec![crate::agent::capability_bridge::SkillDescriptor {
                skill_id: "skill:search".to_string(),
                source_id: "host-skills".to_string(),
                source_kind: crate::agent::capability_bridge::SkillSourceKind::Host,
                label: "search".to_string(),
                description: "Search workspace".to_string(),
                input_schema_summary: "{}".to_string(),
                safety_class: "".to_string(),
                visibility: "default".to_string(),
                observability_tags: vec!["host".to_string()],
                requires_approval: false,
                host_mediated: false,
                permission_scope: "".to_string(),
                composed_capability_refs: vec!["mcp:tool:workspace_search".to_string()],
                composed_capability_kinds: vec![],
                executable_in_v1: false,
            }],
        })
        .expect("skill snapshot should apply");

    let execution = runtime.execute_skill_tool_call(&SkillInvocationRequest {
        skill_id: "skill:search".to_string(),
        arguments: json!({ "query": "Cargo.toml" }),
    });

    assert_eq!(execution.failure_layer, None);
    assert_eq!(execution.capability_executions.len(), 1);
    assert_eq!(
        execution
            .skill
            .as_ref()
            .map(|skill| skill.composed_capability_refs.as_slice()),
        Some(["mcp:tool:workspace_search".to_string()].as_slice())
    );
    assert_eq!(
        execution.capability_executions[0].tool_call.arguments,
        json!({ "query": "Cargo.toml" })
    );
    assert!(execution.capability_executions[0]
        .invocation_record_with_skill_context(
            execution.skill.as_ref(),
            execution.failure_layer.as_ref()
        )
        .skill_id
        .is_some());
}

#[test]
fn runtime_executes_registered_skill_by_tool_name() {
    let mut runtime =
        build_runtime_for_test(test_provider_selection("http://localhost".to_string()));
    runtime
        .apply_skill_source_snapshot(crate::agent::capability_bridge::SkillSourceSnapshot {
            source: crate::agent::capability_bridge::SkillSourceView {
                source_id: "builtin-skills".to_string(),
                source_kind: crate::agent::capability_bridge::SkillSourceKind::Host,
                display_name: "Builtin Skills".to_string(),
                availability: crate::agent::capability_bridge::CapabilityAvailability::Available,
                transport_kind: "host".to_string(),
                server_identity: "skills://builtin".to_string(),
                updated_at_ms: 1,
                last_ingress_observation: None,
            },
            skills: vec![crate::agent::capability_bridge::SkillDescriptor {
                skill_id: "skill:clock".to_string(),
                source_id: "builtin-skills".to_string(),
                source_kind: crate::agent::capability_bridge::SkillSourceKind::Host,
                label: "clock".to_string(),
                description: "Get current time".to_string(),
                input_schema_summary: "{}".to_string(),
                safety_class: "".to_string(),
                visibility: "default".to_string(),
                observability_tags: vec![],
                requires_approval: false,
                host_mediated: false,
                permission_scope: "".to_string(),
                composed_capability_refs: vec!["builtin:time_now".to_string()],
                composed_capability_kinds: vec![],
                executable_in_v1: false,
            }],
        })
        .expect("skill snapshot should apply");

    let (tool_result, invocation_record, hook_trace_records) = runtime
        .execute_registered_tool_call(&ToolCall {
            call_id: None,
            name: "clock".to_string(),
            arguments: json!({}),
            plan: None,
        });

    assert_eq!(tool_result.status, "ok");
    assert_eq!(invocation_record.skill_id.as_deref(), Some("skill:clock"));
    assert_eq!(invocation_record.failure_layer.as_deref(), None);
    assert_eq!(hook_trace_records.len(), 1);
    assert_eq!(
        hook_trace_records[0].hook_point,
        TurnHookPoint::SkillToolActionsResolve
    );
}

#[test]
fn skill_bridge_rejects_non_tool_composed_skill_as_unsupported() {
    let mut runtime =
        build_runtime_for_test(test_provider_selection("http://localhost".to_string()));
    runtime.apply_mcp_source_snapshot(crate::agent::capability_bridge::McpSourceSnapshot {
        source: crate::agent::capability_bridge::CapabilitySourceView {
            source_id: "mcp-skills".to_string(),
            source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
            display_name: "Skills MCP".to_string(),
            transport_kind: "stdio".to_string(),
            server_identity: "mcp://skills".to_string(),
            availability: crate::agent::capability_bridge::CapabilityAvailability::Available,
            declared_capabilities: vec![crate::agent::capability_bridge::CapabilityKind::Resource],
            permission_profile: "host-mediated".to_string(),
            updated_at_ms: 1,
            last_ingress_observation: None,
        },
        capabilities: vec![crate::agent::capability_bridge::CapabilityView {
            capability_id: "mcp:resource:repo_index".to_string(),
            source_id: "mcp-skills".to_string(),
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
    runtime
        .apply_skill_source_snapshot(crate::agent::capability_bridge::SkillSourceSnapshot {
            source: crate::agent::capability_bridge::SkillSourceView {
                source_id: "host-skills".to_string(),
                source_kind: crate::agent::capability_bridge::SkillSourceKind::Host,
                display_name: "Host Skills".to_string(),
                availability: crate::agent::capability_bridge::CapabilityAvailability::Available,
                transport_kind: "host".to_string(),
                server_identity: "skills://host".to_string(),
                updated_at_ms: 2,
                last_ingress_observation: None,
            },
            skills: vec![crate::agent::capability_bridge::SkillDescriptor {
                skill_id: "skill:index".to_string(),
                source_id: "host-skills".to_string(),
                source_kind: crate::agent::capability_bridge::SkillSourceKind::Host,
                label: "index".to_string(),
                description: "Index repository".to_string(),
                input_schema_summary: "{}".to_string(),
                safety_class: "".to_string(),
                visibility: "default".to_string(),
                observability_tags: vec![],
                requires_approval: false,
                host_mediated: false,
                permission_scope: "".to_string(),
                composed_capability_refs: vec!["mcp:resource:repo_index".to_string()],
                composed_capability_kinds: vec![],
                executable_in_v1: false,
            }],
        })
        .expect("skill snapshot should apply");

    let execution = runtime.execute_skill_tool_call(&SkillInvocationRequest {
        skill_id: "skill:index".to_string(),
        arguments: json!({ "path": "." }),
    });

    assert_eq!(
        execution.failure_layer,
        Some(SkillFailureLayer::UnsupportedComposition)
    );
    assert_eq!(
        execution.capability_executions[0].tool_result.status,
        "error"
    );
}

#[test]
fn skill_bridge_propagates_underlying_capability_execution_failure() {
    let mut runtime = build_runtime_for_test_with_tool_executor(
        test_provider_selection("http://localhost".to_string()),
        Box::new(ErrorToolExecutor),
    );
    runtime
        .apply_skill_source_snapshot(crate::agent::capability_bridge::SkillSourceSnapshot {
            source: crate::agent::capability_bridge::SkillSourceView {
                source_id: "builtin-skills".to_string(),
                source_kind: crate::agent::capability_bridge::SkillSourceKind::Host,
                display_name: "Builtin Skills".to_string(),
                availability: crate::agent::capability_bridge::CapabilityAvailability::Available,
                transport_kind: "host".to_string(),
                server_identity: "skills://builtin".to_string(),
                updated_at_ms: 1,
                last_ingress_observation: None,
            },
            skills: vec![crate::agent::capability_bridge::SkillDescriptor {
                skill_id: "skill:read-file".to_string(),
                source_id: "builtin-skills".to_string(),
                source_kind: crate::agent::capability_bridge::SkillSourceKind::Host,
                label: "read-file".to_string(),
                description: "Read a file".to_string(),
                input_schema_summary: "{\"path\":\"string\"}".to_string(),
                safety_class: "".to_string(),
                visibility: "default".to_string(),
                observability_tags: vec![],
                requires_approval: false,
                host_mediated: false,
                permission_scope: "".to_string(),
                composed_capability_refs: vec!["builtin:workspace_read_file".to_string()],
                composed_capability_kinds: vec![],
                executable_in_v1: false,
            }],
        })
        .expect("skill snapshot should apply");

    let execution = runtime.execute_skill_tool_call(&SkillInvocationRequest {
        skill_id: "skill:read-file".to_string(),
        arguments: json!({ "path": "missing-file-for-skill-bridge-test.txt" }),
    });

    assert_eq!(
        execution.failure_layer,
        Some(SkillFailureLayer::UnderlyingCapabilityExecution)
    );
    assert_eq!(
        execution.capability_executions[0].failure_kind,
        Some(CapabilityFailureKind::InvocationFailed)
    );
}

#[test]
fn skill_bridge_propagates_partial_out_of_scope_from_underlying_capability() {
    let mut runtime = build_runtime_for_test_with_tool_executor(
        test_provider_selection("http://localhost".to_string()),
        Box::new(PartialOutOfScopeToolExecutor),
    );
    runtime
        .apply_skill_source_snapshot(crate::agent::capability_bridge::SkillSourceSnapshot {
            source: crate::agent::capability_bridge::SkillSourceView {
                source_id: "builtin-skills".to_string(),
                source_kind: crate::agent::capability_bridge::SkillSourceKind::Host,
                display_name: "Builtin Skills".to_string(),
                availability: crate::agent::capability_bridge::CapabilityAvailability::Available,
                transport_kind: "host".to_string(),
                server_identity: "skills://builtin".to_string(),
                updated_at_ms: 1,
                last_ingress_observation: None,
            },
            skills: vec![crate::agent::capability_bridge::SkillDescriptor {
                skill_id: "skill:batch_execute".to_string(),
                source_id: "builtin-skills".to_string(),
                source_kind: crate::agent::capability_bridge::SkillSourceKind::Host,
                label: "batch_execute".to_string(),
                description: "批量执行多个工具子调用".to_string(),
                input_schema_summary: "{\"calls\":\"array\"}".to_string(),
                safety_class: "".to_string(),
                visibility: "default".to_string(),
                observability_tags: vec![],
                requires_approval: false,
                host_mediated: false,
                permission_scope: "".to_string(),
                composed_capability_refs: vec!["builtin:workspace_batch".to_string()],
                composed_capability_kinds: vec![],
                executable_in_v1: false,
            }],
        })
        .expect("skill snapshot should apply");

    let execution = runtime.execute_skill_tool_call(&SkillInvocationRequest {
        skill_id: "skill:batch_execute".to_string(),
        arguments: json!({ "calls": [] }),
    });

    assert_eq!(
        execution.failure_layer,
        Some(SkillFailureLayer::UnderlyingCapabilityExecution)
    );
    assert_eq!(
        execution.capability_executions[0].failure_kind,
        Some(CapabilityFailureKind::OutOfScope)
    );
    assert_eq!(execution.capability_executions[0].tool_result.status, "ok");
}

/// D1a：`tool_calls` 与 `tool_call` 在所有构造点**同源派生、永不漂移**。
///
/// 取一个真实的 src 内构造点（`ForcedToolPlanner::preflight_decision`，见上方）作为代表：
/// 它走 `tool_calls_from_single(&Some(call))` 派生路径，断言两字段严格一致。
#[test]
fn provider_decision_tool_calls_matches_single_tool_call() {
    let planner = ForcedToolPlanner {
        tool_name: "Read".to_string(),
        arguments: json!({ "path": "Cargo.toml" }),
    };
    let decision = planner
        .preflight_decision("read it", &[], &[])
        .expect("D1a：forced planner 必须给出决策");

    let single = decision
        .tool_call
        .as_ref()
        .expect("D1a：该构造点必须带 tool_call");
    // `ToolCall` 未实现 PartialEq ⇒ 逐字段比对（call_id / name / arguments / plan）。
    let from_plural = decision
        .tool_calls
        .first()
        .expect("D1a：有 tool_call 时 tool_calls 不得为空");
    eprintln!(
        "[D1a] tool_call={:?} tool_calls_len={} plural={:?}",
        single.name,
        decision.tool_calls.len(),
        from_plural.name
    );
    assert_eq!(
        decision.tool_calls.len(),
        1,
        "D1a：有 tool_call 的构造点，tool_calls 必须恰 1 个"
    );
    assert_eq!(from_plural.call_id, single.call_id, "D1a：call_id 不得漂移");
    assert_eq!(from_plural.name, single.name, "D1a：name 不得漂移");
    assert_eq!(
        from_plural.arguments, single.arguments,
        "D1a：arguments 不得漂移"
    );
    assert_eq!(
        from_plural.plan.as_ref().map(|plan| plan.kind.clone()),
        single.plan.as_ref().map(|plan| plan.kind.clone()),
        "D1a：plan.kind 不得漂移"
    );
}

#[test]
fn runtime_default_tool_executor_routes_read_tools_through_governed_dispatcher() {
    // PA-076 runtime switch: the default engine is `build_governed_executor`, so a real
    // read tool call executed by the runtime must succeed through the governed dispatcher.
    let runtime = AgentRuntimeBuilder::desktop().session_store(SessionStore::memory_only()).build();
    let (result, _record, _traces) = runtime.execute_registered_tool_call(&ToolCall {
        call_id: Some("call-gov-list".to_string()),
        name: "List".to_string(),
        arguments: json!({ "path": ".", "description": "test" }),
        plan: None,
    });
    assert_eq!(
        result.status, "ok",
        "default governed executor failed List: {}",
        result.output
    );
}

#[test]
fn runtime_default_tool_executor_fails_closed_for_run_without_sandbox() {
    // Execute scope + no `SandboxBackend` on the governed dispatcher => designed fail-closed
    // (design.md Decision 7 / task 5.5), surfaced through the runtime's default executor.
    // 注：`AgentRuntime::new()`（DesktopRuntimePreset）自 b8cba07 起总是装配生产沙箱后端
    // （Native 可用优先，否则 HostApprovedUnsandboxed），"无沙箱"状态只能经显式 override
    // 注入（与 governed_executor 的 `governed_executor_registers_production_sandbox_backend_for_run`
    // 同一验证入口），故此处用 builder + NoSandboxBackend override 构造 runtime 而非 new()。
    use crate::agent::governed_executor::build_governed_executor_with_sandbox_backend;
    use crate::agent::sandbox::NoSandboxBackend;
    use crate::agent::tool_runtime::SandboxBackend;
    let executor = build_governed_executor_with_sandbox_backend(
        None,
        None,
        Some(Arc::new(NoSandboxBackend) as Arc<dyn SandboxBackend>),
    );
    let runtime = AgentRuntimeBuilder::desktop().session_store(SessionStore::memory_only()).tool_executor(Box::new(executor)).build();
    let (result, _record, _traces) = runtime.execute_registered_tool_call(&ToolCall {
        call_id: Some("call-gov-run".to_string()),
        name: "Run".to_string(),
        arguments: json!({ "command": "echo hi", "description": "test" }),
        plan: None,
    });
    assert_eq!(result.status, "error");
    assert!(
        result.output.contains("sandbox_unavailable"),
        "expected sandbox_unavailable, got: {}",
        result.output
    );
}

#[test]
fn run_turn_repairs_blank_tool_name_before_execution() {
    let final_text = "tauri.conf.json 已成功读取。";
    let server = MockHttpServer::start(vec![
        json_response(decision_tool_call(
            "workspace_list_files",
            json!({"path": ".", "limit": 40}),
        )),
        json_response(decision_blank_tool_call(json!({
            "path": "tauri.conf.json"
        }))),
        json_response(json!({
            "choices": [
                {
                    "message": {
                        "role": "assistant",
                        "content": final_text,
                        "reasoning_content": "空工具名已修复并继续执行。"
                    }
                }
            ]
        })),
    ]);
    let runtime = build_runtime_for_test(test_provider_selection(server.base_url.clone()));

    let result = runtime.run_turn(TurnInput {
        message: "继续查看 tauri.conf.json".to_string(),
        display_message: None,
        provider_id: None,
        model_id: None,
        reasoning_effort: None,
        workspace_mode: None,
        tool_authorization_mode: None,
        session_id: Some("repair-blank-tool-sync".to_string()),
        node_id: None,
        history: Vec::new(),
        images: Vec::new(),
        workspace_id: None,
            harness_mode: None,
    });

    assert_eq!(result.phase, "ready");
    assert_eq!(result.assistant_message, final_text);
    assert_eq!(result.tool_activities.len(), 2);
    assert!(result
        .tool_activities
        .iter()
        .any(|activity| activity.name == "Read"));

    let snapshot = runtime.load_session_snapshot(Some("repair-blank-tool-sync"));
    let second_assistant_tool_name = snapshot
        .provider_native_transcript
        .iter()
        .filter(|m| m.get("role").and_then(serde_json::Value::as_str) == Some("assistant"))
        .nth(1)
        .and_then(|m| m.get("tool_calls"))
        .and_then(serde_json::Value::as_array)
        .and_then(|calls| calls.first())
        .and_then(|call| call.get("function"))
        .and_then(|function| function.get("name"))
        .and_then(serde_json::Value::as_str);
    assert_eq!(second_assistant_tool_name, Some("workspace_read_file"));

    let _ = server.finish();
}

#[test]
fn tool_failure_signal_skips_success_and_pending_control() {
    let call = ToolCall {
        call_id: None,
        name: "workspace_read_file".to_string(),
        arguments: json!({}),
        plan: None,
    };
    // ok → None
    assert_eq!(
        tool_failure_signal(
            &call,
            &ToolResult {
                tool_name: "workspace_read_file".to_string(),
                status: "ok".to_string(),
                output: "{}".to_string(),
                duration_ms: 0,
                images: Vec::new(),
            }
        ),
        None
    );
    // error + code → Some((tool, arg_fingerprint, code))
    let failing = ToolResult {
        tool_name: "workspace_read_file".to_string(),
        status: "error".to_string(),
        output: json!({
            "error": { "code": "invalid_path", "message": "路径不存在" }
        })
        .to_string(),
        duration_ms: 0,
        images: Vec::new(),
    };
    assert_eq!(
        tool_failure_signal(&call, &failing),
        Some((
            "workspace_read_file".to_string(),
            "{}".to_string(),
            "invalid_path".to_string()
        ))
    );
    // control_outcome_pending（Ask 挂起）不计失败
    let pending = ToolResult {
        tool_name: "Ask".to_string(),
        status: "error".to_string(),
        output: json!({
            "error": { "code": "control_outcome_pending", "message": "pending" }
        })
        .to_string(),
        duration_ms: 0,
        images: Vec::new(),
    };
    assert_eq!(tool_failure_signal(&call, &pending), None);
    // 非结构化错误 output → None
    assert_eq!(
        tool_failure_signal(
            &call,
            &ToolResult {
                tool_name: "workspace_read_file".to_string(),
                status: "error".to_string(),
                output: "boom".to_string(),
                duration_ms: 0,
                images: Vec::new(),
            }
        ),
        None
    );

    // 测试 ConsecutiveFailureTracker 指纹判定
    let mut tracker = ConsecutiveFailureTracker::new();
    let different_arg_call = ToolCall {
        call_id: None,
        name: "workspace_read_file".to_string(),
        arguments: json!({"path": "other.txt"}),
        plan: None,
    };
    // 相同入参连续 2 次，达到计数 2
    assert_eq!(tracker.record(tool_failure_signal(&call, &failing)), 1);
    assert_eq!(tracker.record(tool_failure_signal(&call, &failing)), 2);
    // 换了不同入参的相同错误，指纹变化，重置并从 1 重新计数（防误伤不同命令）
    assert_eq!(tracker.record(tool_failure_signal(&different_arg_call, &failing)), 1);
}

#[test]
fn consecutive_failure_tracker_exempts_non_zero_exit_from_same_tool_count_but_keeps_fingerprint_gate()
{
    let mut tracker = ConsecutiveFailureTracker::new();
    let non_zero_result = ToolResult {
        tool_name: "Run".to_string(),
        status: "error".to_string(),
        output: json!({
            "ok": false,
            "exitCode": 1,
            "error": {
                "code": "non_zero_exit",
                "kind": "non_zero_exit",
                "message": "命令执行完成，但退出码为 1。"
            }
        })
        .to_string(),
        duration_ms: 10,
        images: Vec::new(),
    };
    let denied_result = ToolResult {
        tool_name: "Run".to_string(),
        status: "error".to_string(),
        output: json!({
            "ok": false,
            "error": {
                "code": "command_denied",
                "kind": "command_denied",
                "message": "命令包含高风险片段。"
            }
        })
        .to_string(),
        duration_ms: 0,
        images: Vec::new(),
    };

    // 2 次 command_denied 后执行合法命令返回 non_zero_exit：工具已实际拉起执行，same_tool_count 归零。
    let denied_a = ToolCall {
        call_id: None,
        name: "Run".to_string(),
        arguments: json!({"command": "reboot"}),
        plan: None,
    };
    let denied_b = ToolCall {
        call_id: None,
        name: "Run".to_string(),
        arguments: json!({"command": "poweroff"}),
        plan: None,
    };
    tracker.record(tool_failure_signal(&denied_a, &denied_result));
    tracker.record(tool_failure_signal(&denied_b, &denied_result));
    assert_eq!(tracker.same_tool_count(), 2);

    // 连续 4 次不同命令返回 non_zero_exit，不累积到 same_tool_count（避免误掐断正常排障）。
    for idx in 0..4 {
        let probe = ToolCall {
            call_id: None,
            name: "Run".to_string(),
            arguments: json!({"command": format!("grep pattern_{idx} file.txt")}),
            plan: None,
        };
        assert_eq!(tracker.record(tool_failure_signal(&probe, &non_zero_result)), 1);
        assert_eq!(tracker.same_tool_count(), 0);
    }

    // 但同一条命令连续 3 次 non_zero_exit 仍会命中三元组指纹闸（计数达到 3）。
    let same_cmd = ToolCall {
        call_id: None,
        name: "Run".to_string(),
        arguments: json!({"command": "python3 broken.py"}),
        plan: None,
    };
    assert_eq!(tracker.record(tool_failure_signal(&same_cmd, &non_zero_result)), 1);
    assert_eq!(tracker.record(tool_failure_signal(&same_cmd, &non_zero_result)), 2);
    assert_eq!(tracker.record(tool_failure_signal(&same_cmd, &non_zero_result)), 3);
    assert_eq!(tracker.same_tool_count(), 0);
}

#[test]
fn tool_call_signature_normalizes_object_key_order() {
    let left = ToolCall {
        call_id: None,
        name: "workspace_list_files".to_string(),
        arguments: json!({"path":"src/agent","limit":20}),
        plan: None,
    };
    let right = ToolCall {
        call_id: None,
        name: "workspace_list_files".to_string(),
        arguments: json!({"limit":20,"path":"src/agent"}),
        plan: None,
    };

    assert_eq!(tool_call_signature(&left), tool_call_signature(&right));
}

/// C2「改变世界」判定之一（AMEND-2-2：写类 + **负向状态列表** `status ∉ {"error","aborted","cancelled"}`）。
///
/// 对照组见 `tool_execution_changed_world_excludes_execute_kind`（AMEND-2-1：Execute 不计入）。
/// 负向列表的由来（L3-A）：原判据 `status != "error"` 会把 `aborted` **写类**误判为「已改变世界」
/// 并清空他人计数，等于把「被中止的写」当成任务推进。
#[test]
fn tool_execution_changed_world_is_write_only() {
    let call = |name: &str| ToolCall {
        call_id: Some(format!("call_{name}")),
        name: name.to_string(),
        arguments: json!({ "path": "notes.md" }),
        plan: None,
    };

    // ① 写类 + 成功 ⇒ 改变世界（唯一 true 分支）。
    assert!(
        tool_execution_changed_world(
            &call("workspace_edit_file"),
            &tool_result_stub("workspace_edit_file", "ok")
        ),
        "写类 + 成功必须判为改变世界"
    );
    // ② 写类 + 失败 ⇒ 不得清空（失败重试正是本闸要放行的场景）。
    assert!(
        !tool_execution_changed_world(
            &call("workspace_edit_file"),
            &tool_result_stub("workspace_edit_file", "error")
        ),
        "写类 + 失败不得判为改变世界（失败重试正是本闸要放行的场景）"
    );
    // ③ AMEND-2-2：负向成功列表 —— `aborted` 的写类不算改变世界（原 `!= "error"` 会误判为成功
    //    并清空他人计数，等于把「被中止的写」当成任务推进）。
    assert!(
        !tool_execution_changed_world(
            &call("workspace_edit_file"),
            &tool_result_stub("workspace_edit_file", "aborted")
        ),
        "写类 + aborted 不得判为改变世界（负向状态列表：error/aborted/cancelled 一律不算成功）"
    );
    assert!(
        !tool_execution_changed_world(
            &call("workspace_edit_file"),
            &tool_result_stub("workspace_edit_file", "cancelled")
        ),
        "写类 + cancelled 不得判为改变世界（负向状态列表）"
    );
    // ④ 只读 + 成功 ⇒ 不得清空（否则纯检索打转会被自己清空计数）。
    assert!(
        !tool_execution_changed_world(
            &call("workspace_read_file"),
            &tool_result_stub("workspace_read_file", "ok")
        ),
        "只读 + 成功不得判为改变世界（否则纯检索打转会被自己清空计数）"
    );
}

/// AMEND-2-1（Gate-1 BLOCKING）：`ToolKind::Execute` **不得**计入「改变世界」。
///
/// `Execute` 覆盖 `workspace_run_command` 与全部 `Job*`（`JobOutput`/`JobList`/`JobKill`，
/// `tools.rs:7980`），静态无法区分「写域 Run」「纯查询（ls）」「job 轮询」；若纳入清空，
/// 则 `JobOutput(A)` 与 `Run(X)` 成功**交替**会互相清空、两签名计数恒为 1、永不达上限 ⇒
/// 本方案反而新引入绕闸面（旧 `BTreeSet` 第 2 次即拦）。且 `retain` 恒保留自身，Execute 清空
/// 对「同参重试」零收益；「改完重跑同一条命令」的真实受益路径是中间的 `Edit`（Write）触发清空。
///
/// 本断言独立成用例（而非并入 `..._is_write_only`）：两条 AMEND-2 修复点各自给出独立的红相信号，
/// 避免「负向状态列表未改」的 panic 掩盖「Execute 未收窄」的缺陷。
#[test]
fn tool_execution_changed_world_excludes_execute_kind() {
    let call = |name: &str| ToolCall {
        call_id: Some(format!("call_{name}")),
        name: name.to_string(),
        arguments: json!({ "path": "notes.md" }),
        plan: None,
    };

    assert!(
        !tool_execution_changed_world(
            &call("workspace_run_command"),
            &tool_result_stub("workspace_run_command", "ok")
        ),
        "执行类 + 成功不得判为改变世界：Execute 静态无法区分写域 Run / 纯查询 / job 轮询，\
         纳入清空会与 Job* 形成互清绕闸面，故保守只认 Write"
    );
}

/// P1-2a：job 系列工具的 snake_case 别名在 schema 预检前被改写成 schema 口径。
///
/// 真实 trace 里 `job_output` 两种拼法各被拒一次（`unexpected argument job_id` /
/// `missing required argument jobId`），9 次调用全部失败。本用例锁定「预检前归一」。
#[test]
fn job_tool_argument_aliases_are_canonicalized_before_schema_check() {
    let mut call = ToolCall {
        call_id: None,
        name: "job_output".to_string(),
        arguments: json!({"job_id": "job-1", "timeout_ms": 5000, "wait": true}),
        plan: None,
    };
    canonicalize_tool_argument_aliases(&mut call);
    assert_eq!(
        call.arguments,
        json!({"jobId": "job-1", "timeoutMs": 5000, "wait": true}),
        "snake_case 别名必须被改写成 schema 口径"
    );

    // 幂等：已按 schema 写好的参数不得被二次改写。
    canonicalize_tool_argument_aliases(&mut call);
    assert_eq!(
        call.arguments,
        json!({"jobId": "job-1", "timeoutMs": 5000, "wait": true})
    );

    // 双拼法并存时保持原样（让 schema 的 additionalProperties 门给出确定失败，不做静默取舍）。
    let mut ambiguous = ToolCall {
        call_id: None,
        name: "job_kill".to_string(),
        arguments: json!({"jobId": "a", "job_id": "b"}),
        plan: None,
    };
    canonicalize_tool_argument_aliases(&mut ambiguous);
    assert_eq!(ambiguous.arguments, json!({"jobId": "a", "job_id": "b"}));

    // 非 job 工具零副作用。
    let mut run = ToolCall {
        call_id: None,
        name: "Run".to_string(),
        arguments: json!({"command": "ls", "timeout_ms": 1}),
        plan: None,
    };
    canonicalize_tool_argument_aliases(&mut run);
    assert_eq!(run.arguments, json!({"command": "ls", "timeout_ms": 1}));
}

#[test]
fn composite_control_outcome_pending_matches_runtime_suspend() {
    let composite_pending = ToolResult {
        tool_name: "workspace_batch".to_string(),
        status: "error".to_string(),
        output: json!({
            "ok": false,
            "status": "error",
            "errorCount": 0,
            "abortedCount": 2,
            "results": [
                {
                    "index": 0,
                    "tool": "ask_user",
                    "status": "aborted",
                    "aggregateStatus": "aborted",
                    "error": {
                        "code": "control_outcome_pending",
                        "kind": "control_outcome_pending",
                        "message": "pending"
                    }
                },
                {
                    "index": 1,
                    "tool": "workspace_read_file",
                    "status": "aborted",
                    "aggregateStatus": "aborted",
                    "error": { "code": "not_started", "message": "not started" }
                }
            ]
        })
        .to_string(),
        duration_ms: 8,
        images: Vec::new(),
    };
    assert!(super::tool_result_control_outcome_pending(
        &composite_pending
    ));

    // 即便前序子调用失败（errorCount > 0），只要 results 含挂起子项仍须暂停，不得回灌哨兵。
    let composite_with_real_error = ToolResult {
        tool_name: "workspace_batch".to_string(),
        status: "error".to_string(),
        output: json!({
            "ok": false,
            "status": "error",
            "errorCount": 1,
            "abortedCount": 1,
            "results": [
                {
                    "index": 0,
                    "tool": "ask_user",
                    "status": "aborted",
                    "error": { "code": "control_outcome_pending", "message": "pending" }
                }
            ]
        })
        .to_string(),
        duration_ms: 8,
        images: Vec::new(),
    };
    assert!(super::tool_result_control_outcome_pending(
        &composite_with_real_error
    ));

    // 已有成功兄弟时父级 status="ok"/partial，仍不得漏判挂起子项。
    let composite_partial_ok = ToolResult {
        tool_name: "workspace_batch".to_string(),
        status: "ok".to_string(),
        output: json!({
            "ok": true,
            "status": "partial",
            "successCount": 1,
            "errorCount": 0,
            "abortedCount": 1,
            "results": [
                {
                    "index": 0,
                    "tool": "workspace_read_file",
                    "status": "ok"
                },
                {
                    "index": 1,
                    "tool": "ask_user",
                    "status": "aborted",
                    "error": { "code": "control_outcome_pending", "message": "pending" }
                }
            ]
        })
        .to_string(),
        duration_ms: 8,
        images: Vec::new(),
    };
    assert!(super::tool_result_control_outcome_pending(
        &composite_partial_ok
    ));
}
