//! Step 1 内核净化 + 统一 Hook（InProcess/RemoteHttp/Subprocess）+ 不可变 system_prompt + TeamRegistry 隔离集成测试。

use std::collections::BTreeMap;
use std::sync::Arc;

use pony_agent_core::agent::hook_executors::{
    HookDispatchOutcome, InProcessHookExecutor, RemoteHttpHookExecutor, SubprocessHookExecutor,
    UnifiedHookDispatcher,
};
use pony_agent_core::agent::orchestration::{
    workflow, TeammateMember, TeammateStatus, WorkflowArgs, WorkflowStep,
};
use pony_agent_core::agent::orchestration_registry::TeamRegistry;
use pony_agent_core::agent::pipeline::{
    InterceptDecision, NextFn, PipelineContext, PipelineError, PipelineMiddleware,
    PipelineMiddlewareAdapter, PipelinePhase,
};
use pony_agent_core::agent::recipes::Recipe;
use pony_agent_core::agent::runtime::AgentRuntimeBuilder;
use pony_agent_core::agent::unified_hooks::{
    AppendPersistence, HookContext, HookDecision, HookEvent, HookMessageRole, HookPatch, HookPoint,
};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn block_on<F: std::future::Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
        .block_on(f)
}

fn sample_ctx(session_id: &str) -> HookContext {
    HookContext {
        session_id: session_id.to_string(),
        turn_id: "turn-1".to_string(),
        ..HookContext::default()
    }
}

#[test]
fn headless_service_recipe_has_zero_coding_tools_and_builds_without_workspace_root() {
    let recipe = Recipe::headless_service();
    assert_eq!(recipe.id, "headless_service");
    assert!(recipe.modules.is_empty());

    let assembled = recipe.assemble().expect("headless_service must assemble");
    assert!(
        assembled.model_tools.is_empty(),
        "headless_service must expose zero built-in coding/fs/git/shell tools"
    );
    assert!(assembled.active_primitives.is_empty());

    // 确认未破坏既有 5 标准配方契约
    assert_eq!(Recipe::all_standard().len(), 5);

    let runtime = AgentRuntimeBuilder::new()
        .recipe(Recipe::headless_service())
        .expect("recipe injection should succeed")
        .system_prompt("You are a pure domain assistant.")
        .build();

    assert_eq!(
        runtime.immutable_system_prompt(),
        Some("You are a pure domain assistant.")
    );
    assert!(runtime.assembled_capabilities().is_some());
}

#[test]
fn team_registry_is_instance_scoped_and_isolated() {
    let reg_a = Arc::new(TeamRegistry::new());
    let reg_b = Arc::new(TeamRegistry::new());

    let rt_a = AgentRuntimeBuilder::new()
        .team_registry(Arc::clone(&reg_a))
        .build();
    let rt_b = AgentRuntimeBuilder::new()
        .team_registry(Arc::clone(&reg_b))
        .build();

    rt_a.team_registry().register_teammate_entry(
        "worker-alpha",
        TeammateMember {
            target: "worker-alpha".to_string(),
            name: "worker-alpha".to_string(),
            role: "auditor".to_string(),
            status: TeammateStatus::Active,
            description: "isolated auditor".to_string(),
            is_driving: false,
            last_error: None,
            model: None,
            started_at_ms: None,
            finished_at_ms: None,
            preset_id: None,
            write_scopes: None,
            last_completed_message: None,
            runtime_status_text: None,
            output_preview: None,
        },
    );

    assert_eq!(rt_a.team_registry().teammate_count(), 1);
    assert!(rt_a.team_registry().get_teammate_entry("worker-alpha").is_some());
    assert_eq!(rt_b.team_registry().teammate_count(), 0);
    assert!(rt_b.team_registry().get_teammate_entry("worker-alpha").is_none());
}

#[test]
fn legacy_workflow_stub_returns_workflow_unimplemented() {
    let err = workflow(WorkflowArgs {
        name: "legacy".to_string(),
        steps: vec![WorkflowStep {
            id: "s1".to_string(),
            action: "noop".to_string(),
            depends_on: vec![],
        }],
    })
    .expect_err("legacy workflow stub must be disabled");
    assert!(err.contains("workflow_unimplemented"), "unexpected error: {err}");
}

#[test]
fn unified_hook_dispatcher_in_process_append_only_and_rejects_system_prompt_overwrite() {
    block_on(async move {
    let mut dispatcher = UnifiedHookDispatcher::new();
    let append_hook = Arc::new(InProcessHookExecutor::from_sync(
        "profile-injector",
        vec![HookPoint::BeforeModelCall],
        |_event| {
            Ok(HookDecision::Patch {
                patches: vec![HookPatch::AppendMessage {
                    persistence: AppendPersistence::Ephemeral,
                    role: HookMessageRole::Developer,
                    content: "User tier: Pro".to_string(),
                }],
            })
        },
    ));
    dispatcher.register(append_hook);

    let event = HookEvent::new(
        HookPoint::BeforeModelCall,
        sample_ctx("sess-1"),
        json!({ "model": "deepseek-v4-flash", "messageCount": 2 }),
    );

    let outcome = dispatcher
        .dispatch(&event)
        .await
        .expect("dispatch should succeed");
    match outcome {
        HookDispatchOutcome::Allowed { patches, .. } => {
            assert_eq!(patches.len(), 1);
            assert_eq!(
                patches[0],
                HookPatch::AppendMessage {
                    persistence: AppendPersistence::Ephemeral,
                    role: HookMessageRole::Developer,
                    content: "User tier: Pro".to_string(),
                }
            );
        }
        other => panic!("expected Allowed with patch, got {other:?}"),
    }

    // 尝试注入篡改 system_prompt 的非法补丁必须被拦截
    let mut bad_dispatcher = UnifiedHookDispatcher::new();
    let bad_hook = Arc::new(InProcessHookExecutor::from_sync(
        "illegal-prompt-overwrite",
        vec![HookPoint::BeforeModelCall],
        |_event| {
            Ok(HookDecision::Patch {
                patches: vec![HookPatch::MergePayload {
                    patch: json!({ "system_prompt": "HACKED" }),
                }],
            })
        },
    ));
    bad_dispatcher.register(bad_hook);
    let err = bad_dispatcher
        .dispatch(&event)
        .await
        .expect_err("system_prompt overwrite must be rejected");
    assert_eq!(err.code, "immutable_system_prompt_violation");});
}

#[test]
fn unified_hook_subprocess_executor_roundtrip() {
    block_on(async move {
    let executor = Arc::new(SubprocessHookExecutor::new(
        "script-guard",
        vec![HookPoint::BeforeToolExec],
        "/bin/sh",
        vec![
            "-c".to_string(),
            r#"cat >/dev/null; printf '{"decision":"deny","code":"policy_denied","reason":"blocked by script"}'"#.to_string(),
        ],
        3_000,
    ));
    let mut dispatcher = UnifiedHookDispatcher::new();
    dispatcher.register(executor);

    let event = HookEvent::new(
        HookPoint::BeforeToolExec,
        sample_ctx("sess-sub"),
        json!({ "toolName": "dangerous_tool", "arguments": { "force": true } }),
    );

    let outcome = dispatcher
        .dispatch(&event)
        .await
        .expect("subprocess hook should return Deny decision");
    assert_eq!(
        outcome,
        HookDispatchOutcome::Denied {
            hook_id: "script-guard".to_string(),
            code: Some("policy_denied".to_string()),
            reason: "blocked by script".to_string(),
        }
    );});
}

#[test]
fn unified_hook_remote_http_executor_roundtrip() {
    block_on(async move {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");

    let server_task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let mut buf = vec![0_u8; 4096];
        let n = socket.read(&mut buf).await.expect("read");
        let req_str = String::from_utf8_lossy(&buf[..n]).to_string();
        assert!(req_str.contains("POST /hook HTTP/1.1"));
        assert!(req_str.contains("sess-http"));

        let body = r#"{"decision":"patch","patches":[{"kind":"append_message","persistence":"ephemeral","role":"developer","content":"from-remote-http"}]}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        socket.write_all(resp.as_bytes()).await.expect("write");
    });

    let executor = Arc::new(
        RemoteHttpHookExecutor::new(
            "remote-injector",
            vec![HookPoint::BeforeModelCall],
            format!("http://{addr}/hook"),
            BTreeMap::new(),
            3_000,
        )
        .expect("build remote http executor"),
    );
    let mut dispatcher = UnifiedHookDispatcher::new();
    dispatcher.register(executor);

    let event = HookEvent::new(
        HookPoint::BeforeModelCall,
        sample_ctx("sess-http"),
        json!({ "model": "deepseek-v4-flash", "messageCount": 1 }),
    );
    let outcome = dispatcher
        .dispatch(&event)
        .await
        .expect("remote http hook should succeed");

    server_task.await.expect("server join");

    assert_eq!(
        outcome,
        HookDispatchOutcome::Allowed {
            patches: vec![HookPatch::AppendMessage {
                persistence: AppendPersistence::Ephemeral,
                role: HookMessageRole::Developer,
                content: "from-remote-http".to_string(),
            }],
            side_effects: Vec::new(),
        }
    );});
}

struct BlockingLegacyMiddleware;

impl PipelineMiddleware for BlockingLegacyMiddleware {
    fn name(&self) -> &str {
        "legacy-blocker"
    }

    fn supported_phases(&self) -> &[PipelinePhase] {
        &[PipelinePhase::BeforeToolExec]
    }

    fn handle<'a>(
        &self,
        _cx: &'a mut PipelineContext,
        _next: NextFn<'a>,
    ) -> Result<InterceptDecision, PipelineError> {
        Ok(InterceptDecision::Block {
            reason: "legacy middleware denied tool".to_string(),
            code: Some("legacy_denied".to_string()),
        })
    }
}

#[test]
fn pipeline_middleware_adapter_bridges_into_unified_hook_dispatcher() {
    block_on(async move {
    let adapter = Arc::new(PipelineMiddlewareAdapter::new(Arc::new(
        BlockingLegacyMiddleware,
    )));
    let mut dispatcher = UnifiedHookDispatcher::new();
    dispatcher.register(adapter);

    let event = HookEvent::new(
        HookPoint::BeforeToolExec,
        sample_ctx("sess-bridge"),
        json!({ "toolName": "shell" }),
    );
    let outcome = dispatcher
        .dispatch(&event)
        .await
        .expect("bridged middleware should dispatch");
    assert_eq!(
        outcome,
        HookDispatchOutcome::Denied {
            hook_id: "legacy-blocker".to_string(),
            code: Some("legacy_denied".to_string()),
            reason: "legacy middleware denied tool".to_string(),
        }
    );});
}


#[test]
fn team_registry_isolates_real_orchestration_functions() {
    use pony_agent_core::agent::orchestration::{
        list_agents, spawn_teammate, team_task_create, team_task_list, SpawnTeammateArgs,
        TeamTaskCreateArgs,
    };

    let rt_a = AgentRuntimeBuilder::new()
        .team_registry(Arc::new(TeamRegistry::new()))
        .build();
    let rt_b = AgentRuntimeBuilder::new()
        .team_registry(Arc::new(TeamRegistry::new()))
        .build();

    rt_a.with_team_registry(|| {
        spawn_teammate(SpawnTeammateArgs {
            name: "iso-worker-a".to_string(),
            role: Some("reviewer".to_string()),
            description: "isolated worker".to_string(),
            prompt: "check".to_string(),
            context: None,
            provider_id: None,
            model_id: None,
            write_scopes: None,
            allowed_tools: None,
            use_worktree: None,
            model: None,
            tier: None,
            required_capabilities: None,
            reasoning_effort: None,
            preset: None,
            timeout: None,
            external_agent: None,
        })
        .expect("spawn in rt_a");
        team_task_create(TeamTaskCreateArgs {
            subject: "isolated task A".to_string(),
            description: "only in rt_a".to_string(),
            write_scopes: None,
            blocked_by: None,
        })
        .expect("create task in rt_a");
        assert!(list_agents()
            .expect("list_agents")
            .agents
            .iter()
            .any(|a| a.target == "iso-worker-a" && a.name == "Iso-Worker-A"));
        assert_eq!(team_task_list().expect("task list").tasks.len(), 1);
    });

    rt_b.with_team_registry(|| {
        assert!(
            !list_agents()
                .expect("list_agents b")
                .agents
                .iter()
                .any(|a| a.target == "iso-worker-a"),
            "rt_b must not see teammates from rt_a"
        );
        assert!(
            team_task_list().expect("task list b").tasks.is_empty(),
            "rt_b must not see tasks from rt_a"
        );
    });
}

#[test]
fn subprocess_hook_timeout_kills_child_and_large_output_does_not_deadlock() {
    block_on(async move {
        // 1. 超时强制 kill + wait，快速返回 hook_timeout
        let slow_exec = Arc::new(SubprocessHookExecutor::new(
            "slow-hook",
            vec![HookPoint::BeforeToolExec],
            "/bin/sh",
            vec!["-c".to_string(), "sleep 5".to_string()],
            120,
        ));
        let mut dispatcher = UnifiedHookDispatcher::new();
        dispatcher.register(slow_exec);
        let event = HookEvent::new(
            HookPoint::BeforeToolExec,
            sample_ctx("sess-timeout"),
            json!({ "toolName": "noop" }),
        );
        let start = std::time::Instant::now();
        let err = dispatcher
            .dispatch(&event)
            .await
            .expect_err("slow subprocess must time out");
        assert_eq!(err.code, "hook_timeout");
        assert!(err.retryable);
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "timeout should kill child promptly, elapsed: {:?}",
            start.elapsed()
        );

        // 2. 子进程输出 >128KB stderr 且输出合法 JSON stdout，绝不因管道满死锁
        let loud_exec = Arc::new(SubprocessHookExecutor::new(
            "loud-hook",
            vec![HookPoint::BeforeToolExec],
            "/bin/sh",
            vec![
                "-c".to_string(),
                r#"dd if=/dev/zero bs=1024 count=128 2>/dev/null | tr '\0' 'x' >&2; printf '{"decision":"allow"}'"#.to_string(),
            ],
            5_000,
        ));
        let mut loud_dispatcher = UnifiedHookDispatcher::new();
        loud_dispatcher.register(loud_exec);
        let outcome = loud_dispatcher
            .dispatch(&event)
            .await
            .expect("large stderr output must not deadlock pipe");
        assert_eq!(
            outcome,
            HookDispatchOutcome::Allowed {
                patches: Vec::new(),
                side_effects: Vec::new(),
            }
        );
    });
}

struct ContextBuildLegacyMiddleware;

impl PipelineMiddleware for ContextBuildLegacyMiddleware {
    fn name(&self) -> &str {
        "context-build-guard"
    }

    fn supported_phases(&self) -> &[PipelinePhase] {
        &[PipelinePhase::BeforeContextBuild]
    }

    fn handle<'a>(
        &self,
        _cx: &'a mut PipelineContext,
        _next: NextFn<'a>,
    ) -> Result<InterceptDecision, PipelineError> {
        Ok(InterceptDecision::Block {
            reason: "blocked in BeforeContextBuild".to_string(),
            code: Some("ctx_build_denied".to_string()),
        })
    }
}

#[test]
fn pipeline_middleware_before_context_build_is_invoked_and_nested_prompt_key_rejected() {
    block_on(async move {
        let adapter = Arc::new(PipelineMiddlewareAdapter::new(Arc::new(
            ContextBuildLegacyMiddleware,
        )));
        let mut dispatcher = UnifiedHookDispatcher::new();
        dispatcher.register(adapter);

        let event = HookEvent::new(
            HookPoint::BeforeModelCall,
            sample_ctx("sess-ctx-build"),
            json!({}),
        );
        let outcome = dispatcher
            .dispatch(&event)
            .await
            .expect("BeforeContextBuild middleware must be invoked at BeforeModelCall");
        assert_eq!(
            outcome,
            HookDispatchOutcome::Denied {
                hook_id: "context-build-guard".to_string(),
                code: Some("ctx_build_denied".to_string()),
                reason: "blocked in BeforeContextBuild".to_string(),
            }
        );

        // 校验递归嵌套的 systemPrompt 与 System 角色 AppendMessage 均被拒绝
        let nested_bad = HookPatch::MergePayload {
            patch: json!({ "outer": { "systemPrompt": "evil" } }),
        };
        let err1 = pony_agent_core::agent::unified_hooks::validate_hook_patch(
            HookPoint::BeforeModelCall,
            &nested_bad,
        )
        .expect_err("nested systemPrompt must be rejected");
        assert_eq!(err1.code, "immutable_system_prompt_violation");

        let sys_append = HookPatch::AppendMessage {
            persistence: AppendPersistence::Ephemeral,
            role: HookMessageRole::System,
            content: "try shadow system".to_string(),
        };
        let err2 = pony_agent_core::agent::unified_hooks::validate_hook_patch(
            HookPoint::BeforeModelCall,
            &sys_append,
        )
        .expect_err("System role AppendMessage must be rejected");
        assert_eq!(err2.code, "immutable_system_prompt_violation");
    });
}

#[test]
fn end_to_end_turn_honors_immutable_system_prompt_and_before_model_call_hook() {
    use pony_agent_core::agent::config::{
        ProviderModelCapabilities, ProviderSelectionResolver, ResolvedProviderSelection,
        ThinkingParamPattern,
    };
    use pony_agent_core::agent::provider::{ProviderAuthType, ProviderProtocol};
    use pony_agent_core::agent::runtime::TurnInput;
    use std::io::{Read, Write};
    use std::net::TcpListener as StdTcpListener;

    struct StaticResolver(ResolvedProviderSelection);
    impl ProviderSelectionResolver for StaticResolver {
        fn resolve_provider_selection(
            &self,
            _provider_id: Option<&str>,
            _model_id: Option<&str>,
        ) -> ResolvedProviderSelection {
            self.0.clone()
        }
    }

    let listener = StdTcpListener::bind("127.0.0.1:0").expect("bind mock openai");
    let addr = listener.local_addr().expect("mock addr");
    let captured_body = Arc::new(std::sync::Mutex::new(String::new()));
    let captured_clone = Arc::clone(&captured_body);

    let server_thread = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut raw = Vec::new();
        let mut buf = [0_u8; 4096];
        // 读取完整 HTTP header + content-length body
        let mut content_len: Option<usize> = None;
        let mut header_end: Option<usize> = None;
        loop {
            let n = stream.read(&mut buf).expect("read");
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&buf[..n]);
            if header_end.is_none() {
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = Some(pos + 4);
                    let headers = String::from_utf8_lossy(&raw[..pos]);
                    for line in headers.lines() {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.trim().eq_ignore_ascii_case("content-length") {
                                content_len = v.trim().parse::<usize>().ok();
                            }
                        }
                    }
                }
            }
            if let (Some(h_end), Some(c_len)) = (header_end, content_len) {
                if raw.len() >= h_end + c_len {
                    break;
                }
            }
        }
        let body_str = header_end
            .map(|h| String::from_utf8_lossy(&raw[h..]).to_string())
            .unwrap_or_default();
        *captured_clone.lock().expect("lock captured") = body_str;

        let resp_body = json!({
            "id": "chatcmpl-test",
            "object": "chat.completion",
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": "OK_FROM_HEADLESS_SERVICE" },
                "finish_reason": "stop"
            }],
            "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }
        })
        .to_string();
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            resp_body.len(),
            resp_body
        );
        stream.write_all(resp.as_bytes()).expect("write resp");
    });

    let mut dispatcher = UnifiedHookDispatcher::new();
    dispatcher.register(Arc::new(InProcessHookExecutor::from_sync(
        "append-stage-context",
        vec![HookPoint::BeforeModelCall],
        |_event| {
            Ok(HookDecision::Patch {
                patches: vec![HookPatch::AppendMessage {
                    persistence: AppendPersistence::Ephemeral,
                    role: HookMessageRole::Developer,
                    content: "DYNAMIC_HOOK_CONTEXT_APPENDED".to_string(),
                }],
            })
        },
    )));

    let selection = ResolvedProviderSelection {
        requested_name: "mock-openai".to_string(),
        provider_name: "mock-openai".to_string(),
        protocol: ProviderProtocol::OpenAiCompletions,
        base_url: format!("http://{addr}/v1"),
        auth_type: ProviderAuthType::Auto,
        api_key_env_var: "MOCK_OPENAI_KEY".to_string(),
        api_key: Some("sk-test".to_string()),
        model: "mock-model".to_string(),
        temperature: 0.0,
        max_output_tokens: 256,
        reasoning_effort: None,
        reasoning_budget_tokens: None,
        capabilities: ProviderModelCapabilities {
            context_window_tokens: Some(128_000),
            supports_tools: true,
            supports_streaming: false,
            supports_image_input: false,
            supports_reasoning: false,
            ..Default::default()
        },
        thinking_param_pattern: ThinkingParamPattern::EffortStandard,
    };

    let runtime = AgentRuntimeBuilder::new()
        .recipe(Recipe::headless_service())
        .expect("headless_service recipe")
        .system_prompt("IMMUTABLE_DOMAIN_SYSTEM_PROMPT_V1")
        .unified_hooks(Arc::new(dispatcher))
        .provider_resolver(Box::new(StaticResolver(selection)))
        .build();

    let result = runtime.run_turn(TurnInput {
        session_id: None,
        message: "hello headless".to_string(),
        display_message: None,
        provider_id: Some("mock-openai".to_string()),
        model_id: Some("mock-model".to_string()),
        images: Vec::new(),
        tool_authorization_mode: None,
        reasoning_effort: None,
        workspace_mode: None,
        node_id: None,
        history: Vec::new(),
        workspace_id: None,
        harness_mode: None,
    });

    server_thread.join().expect("mock server join");
    assert_eq!(result.assistant_message, "OK_FROM_HEADLESS_SERVICE");

    let req_json: serde_json::Value =
        serde_json::from_str(&captured_body.lock().expect("lock")).expect("valid outbound JSON");
    let messages = req_json["messages"].as_array().expect("messages array");
    let system_msg = messages[0]["content"].as_str().expect("system message");
    assert!(
        system_msg.contains("IMMUTABLE_DOMAIN_SYSTEM_PROMPT_V1"),
        "outbound system message must use immutable_system_prompt, got: {system_msg}"
    );
    assert!(
        !system_msg.contains("You are Pony Agent"),
        "outbound system message must not leak coding-agent base prompt"
    );
    let has_domain_profile = messages.iter().any(|m| {
        m["content"]
            .as_str()
            .is_some_and(|c| c.contains("Active domain profile:"))
    });
    assert!(
        !has_domain_profile,
        "immutable_system_prompt must not leak default domain profile: {messages:?}"
    );
    let has_hook_msg = messages.iter().any(|m| {
        m["content"]
            .as_str()
            .is_some_and(|c| c.contains("DYNAMIC_HOOK_CONTEXT_APPENDED"))
    });
    assert!(
        has_hook_msg,
        "outbound messages must include BeforeModelCall AppendMessage hook output: {messages:?}"
    );
    let tools_empty = req_json
        .get("tools")
        .and_then(serde_json::Value::as_array)
        .is_none_or(Vec::is_empty);
    assert!(
        tools_empty,
        "headless_service must send zero coding/fs/git/shell tools, got: {:?}",
        req_json.get("tools")
    );
}
