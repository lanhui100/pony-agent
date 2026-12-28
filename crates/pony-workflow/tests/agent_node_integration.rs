//! Stage 4（缺口 4）`AgentNode` 集成测试：跨阶段共享对话历史、隔离作用域、模型透传、实时 `NodeDelta` 流式桥接与取消。

#![cfg(feature = "agent-node")]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::thread;

use pony_agent_core::agent::config::{
    ProviderModelCapabilities, ProviderSelectionResolver, ResolvedProviderSelection,
    ThinkingParamPattern,
};
use pony_agent_core::agent::session::SessionStore;
use pony_protocol::provider_types::{ProviderAuthType, ProviderProtocol};
use pony_workflow::{
    build_headless_runtime_builder, AgentNode, AgentNodeConfig, EventQuery,
    InMemoryCheckpointStore, StaticRoute, WorkflowCheckpointStore, WorkflowConfig, WorkflowEngine,
    WorkflowError, WorkflowEventBus, WorkflowEventKind, WorkflowRunResult, WorkflowState,
};
use serde_json::{json, Value};

type SeenRequests = Arc<Mutex<Vec<(Option<String>, Option<String>)>>>;

#[derive(Clone)]
struct LocalMockResolver {
    base_url: String,
    seen_requests: SeenRequests,
}

impl ProviderSelectionResolver for LocalMockResolver {
    fn resolve_provider_selection(
        &self,
        provider_id: Option<&str>,
        model_id: Option<&str>,
    ) -> ResolvedProviderSelection {
        self.seen_requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((provider_id.map(str::to_string), model_id.map(str::to_string)));
        let provider_name = provider_id.unwrap_or("mock-openai").to_string();
        let model = model_id.unwrap_or("mock-model").to_string();
        ResolvedProviderSelection {
            requested_name: provider_name.clone(),
            provider_name,
            protocol: ProviderProtocol::OpenAiCompletions,
            base_url: self.base_url.clone(),
            auth_type: ProviderAuthType::Bearer,
            api_key_env_var: "MOCK_API_KEY".to_string(),
            api_key: Some("sk-mock-local".to_string()),
            model,
            temperature: 0.0,
            max_output_tokens: 256,
            reasoning_effort: None,
            reasoning_budget_tokens: None,
            capabilities: ProviderModelCapabilities::default(),
            thinking_param_pattern: ThinkingParamPattern::None,
        }
    }
}

/// 启动本地 OpenAI Chat Completions 桩服务器（同时支持非流式 JSON 与流式 SSE，并记录收到的 `messages` 列表）。
fn spawn_local_openai_mock(
    expected_requests: usize,
) -> (String, Arc<Mutex<Vec<Value>>>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let captured_bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let bodies_bg = Arc::clone(&captured_bodies);

    let handle = thread::spawn(move || {
        for idx in 0..expected_requests {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let mut header_end = None;
            let mut content_len = 0usize;
            loop {
                match stream.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        raw.extend_from_slice(&buf[..n]);
                        if header_end.is_none() {
                            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                                header_end = Some(pos + 4);
                                let headers = String::from_utf8_lossy(&raw[..pos]);
                                for line in headers.lines() {
                                    if let Some((k, v)) = line.split_once(':') {
                                        if k.eq_ignore_ascii_case("content-length") {
                                            content_len = v.trim().parse().unwrap_or(0);
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(end) = header_end {
                            if raw.len() >= end + content_len {
                                break;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            let body_slice = header_end.map_or(&raw[..], |end| &raw[end..]);
            let req_json: Value = serde_json::from_slice(body_slice).unwrap_or(Value::Null);
            let is_stream = req_json
                .get("stream")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let model = req_json
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("mock-model")
                .to_string();
            bodies_bg
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(req_json);

            if is_stream {
                let chunk1 = json!({
                    "id": format!("chatcmpl-mock-{idx}"),
                    "object": "chat.completion.chunk",
                    "model": model,
                    "choices": [{ "index": 0, "delta": { "role": "assistant", "content": "mock-" }, "finish_reason": null }]
                });
                let chunk2 = json!({
                    "id": format!("chatcmpl-mock-{idx}"),
                    "object": "chat.completion.chunk",
                    "model": model,
                    "choices": [{ "index": 0, "delta": { "content": format!("reply-{idx}") }, "finish_reason": "stop" }]
                });
                let sse_body = format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: [DONE]\n\n");
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse_body.len(),
                    sse_body
                );
                let _ = stream.write_all(resp.as_bytes());
            } else {
                let reply = format!("mock-reply-{idx}");
                let json_body = serde_json::to_string(&json!({
                    "id": format!("chatcmpl-mock-{idx}"),
                    "object": "chat.completion",
                    "model": model,
                    "choices": [{
                        "index": 0,
                        "message": { "role": "assistant", "content": reply },
                        "finish_reason": "stop"
                    }],
                    "usage": { "prompt_tokens": 10, "completion_tokens": 4, "total_tokens": 14 }
                }))
                .expect("serialize mock response");
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    json_body.len(),
                    json_body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
            let _ = stream.flush();
        }
    });

    (format!("http://{addr}/v1"), captured_bodies, handle)
}

fn make_cfg(id: &str, output_key: &str) -> AgentNodeConfig {
    AgentNodeConfig {
        id: id.to_string(),
        system_prompt: format!("SYSTEM_PROMPT_{id}"),
        output_key: output_key.to_string(),
        max_tool_followups: Some(1),
        max_tokens: Some(1024),
    }
}

#[test]
fn headless_runtime_builder_isolates_scopes_per_node() {
    let rt_a = build_headless_runtime_builder(&make_cfg("a", "out_a"), None)
        .expect("builder a")
        .session_store(SessionStore::memory_only())
        .build();
    let rt_b = build_headless_runtime_builder(&make_cfg("b", "out_b"), None)
        .expect("builder b")
        .session_store(SessionStore::memory_only())
        .build();

    assert!(
        !Arc::ptr_eq(
            rt_a.isolation_scope().expect("scope a"),
            rt_b.isolation_scope().expect("scope b"),
        ),
        "each headless AgentNode runtime must receive an independent RuntimeIsolationScope by default"
    );
    assert_eq!(rt_a.immutable_system_prompt(), Some("SYSTEM_PROMPT_a"));
    assert_eq!(rt_b.immutable_system_prompt(), Some("SYSTEM_PROMPT_b"));
}

#[tokio::test]
async fn agent_nodes_share_capped_history_and_forward_model_override_across_stages() {
    let (base_url, captured_bodies, server) = spawn_local_openai_mock(3);
    let seen_a = Arc::new(Mutex::new(Vec::new()));
    let seen_b = Arc::new(Mutex::new(Vec::new()));
    let seen_c = Arc::new(Mutex::new(Vec::new()));

    let rt_a = build_headless_runtime_builder(&make_cfg("stage_a", "out_a"), None)
        .expect("builder a")
        .session_store(SessionStore::memory_only())
        .provider_resolver(Box::new(LocalMockResolver {
            base_url: base_url.clone(),
            seen_requests: Arc::clone(&seen_a),
        }))
        .build();
    let rt_b = build_headless_runtime_builder(&make_cfg("stage_b", "out_b"), None)
        .expect("builder b")
        .session_store(SessionStore::memory_only())
        .provider_resolver(Box::new(LocalMockResolver {
            base_url: base_url.clone(),
            seen_requests: Arc::clone(&seen_b),
        }))
        .build();
    let rt_c = build_headless_runtime_builder(&make_cfg("stage_c", "out_c"), None)
        .expect("builder c")
        .session_store(SessionStore::memory_only())
        .provider_resolver(Box::new(LocalMockResolver {
            base_url,
            seen_requests: Arc::clone(&seen_c),
        }))
        .build();

    let node_a = AgentNode::new("stage_a", "out_a", rt_a, |_| Ok("msg-1".to_string()))
        .with_provider_model(Some("fast-provider".to_string()), Some("fast-model".to_string()))
        .with_shared_history("sharedHistory", 4);
    let node_b = AgentNode::new("stage_b", "out_b", rt_b, |_| Ok("msg-2".to_string()))
        .with_provider_model(Some("deep-provider".to_string()), Some("deep-model".to_string()))
        .with_shared_history("sharedHistory", 4);
    let node_c = AgentNode::new("stage_c", "out_c", rt_c, |_| Ok("msg-3".to_string()))
        .with_shared_history("sharedHistory", 4);

    let mut engine = WorkflowEngine::new(WorkflowConfig {
        workflow_id: "multi-stage-agent".to_string(),
        ..WorkflowConfig::default()
    });
    engine.register_node(Arc::new(node_a)).expect("reg a");
    engine.register_node(Arc::new(node_b)).expect("reg b");
    engine.register_node(Arc::new(node_c)).expect("reg c");
    engine.register_route("stage_a", Arc::new(StaticRoute::to("stage_b")));
    engine.register_route("stage_b", Arc::new(StaticRoute::to("stage_c")));

    let res = engine
        .start("run-agent-hist-1", "stage_a", WorkflowState::default())
        .await
        .expect("workflow completes");
    server.join().expect("mock server exit");

    let WorkflowRunResult::Completed { state, output, .. } = res else {
        panic!("expected Completed");
    };
    assert_eq!(output, json!("mock-reply-2"));
    let reqs_a = seen_a.lock().unwrap();
    assert!(!reqs_a.is_empty());
    assert!(reqs_a
        .iter()
        .all(|pair| pair == &(Some("fast-provider".to_string()), Some("fast-model".to_string()))));
    let reqs_b = seen_b.lock().unwrap();
    assert!(!reqs_b.is_empty());
    assert!(reqs_b
        .iter()
        .all(|pair| pair == &(Some("deep-provider".to_string()), Some("deep-model".to_string()))));

    // 验证 stage_b 收到的请求上下文中携带了 stage_a 的问答历史
    let bodies = captured_bodies.lock().unwrap();
    assert_eq!(bodies.len(), 3);
    let stage_b_payload = bodies[1].to_string();
    assert!(
        stage_b_payload.contains("msg-1") && stage_b_payload.contains("mock-reply-0"),
        "stage_b LLM request must include stage_a shared history: {stage_b_payload}"
    );

    // 验证 sharedHistory 遵守 max_messages = 4 上限
    let final_history = state
        .data
        .get("sharedHistory")
        .and_then(Value::as_array)
        .expect("sharedHistory array present");
    assert_eq!(final_history.len(), 4);
    assert_eq!(final_history[0]["content"], json!("msg-2"));
    assert_eq!(final_history[1]["content"], json!("mock-reply-1"));
    assert_eq!(final_history[2]["content"], json!("msg-3"));
    assert_eq!(final_history[3]["content"], json!("mock-reply-2"));
    assert_eq!(state.metadata["stage_a.agent"]["model"], json!("fast-model"));
}

#[tokio::test]
async fn agent_node_stream_bridge_emits_node_deltas_and_honors_cancellation() {
    let (base_url, _captured, server) = spawn_local_openai_mock(1);
    let store = Arc::new(InMemoryCheckpointStore::new());
    let bus = Arc::new(WorkflowEventBus::new());
    let mut rx = bus.subscribe("run-agent-stream-1");

    let rt = build_headless_runtime_builder(&make_cfg("streamer", "stream_out"), None)
        .expect("builder streamer")
        .session_store(SessionStore::memory_only())
        .provider_resolver(Box::new(LocalMockResolver {
            base_url,
            seen_requests: Arc::new(Mutex::new(Vec::new())),
        }))
        .build();

    let node = AgentNode::new("streamer", "stream_out", rt, |_| {
        Ok("stream please".to_string())
    })
    .with_stream_bridge(Arc::clone(&store) as _, Arc::clone(&bus));

    let mut engine = WorkflowEngine::new(WorkflowConfig {
        workflow_id: "stream-agent-wf".to_string(),
        ..WorkflowConfig::default()
    })
    .with_store(Arc::clone(&store) as _)
    .with_event_bus(Arc::clone(&bus));
    engine.register_node(Arc::new(node)).expect("reg streamer");

    let res = engine
        .start("run-agent-stream-1", "streamer", WorkflowState::default())
        .await
        .expect("stream run completes");
    server.join().expect("mock stream server exit");

    match res {
        WorkflowRunResult::Completed { output, .. } => {
            assert_eq!(output, json!("mock-reply-0"));
        }
        other => panic!("expected Completed, got {other:?}"),
    }

    let mut live_kinds = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        live_kinds.push(ev.kind);
    }
    assert!(
        live_kinds.contains(&WorkflowEventKind::NodeDelta),
        "live event bus must receive NodeDelta events from AgentNode stream bridge, got {live_kinds:?}"
    );
    assert!(live_kinds.contains(&WorkflowEventKind::NodeStarted));
    assert!(live_kinds.contains(&WorkflowEventKind::NodeCompleted));
    assert!(live_kinds.contains(&WorkflowEventKind::Snapshot));

    let persisted = store
        .list_events("run-agent-stream-1", EventQuery::All)
        .expect("list events");
    assert!(
        persisted.iter().any(|e| e.kind == WorkflowEventKind::NodeDelta),
        "checkpoint store must persist NodeDelta events for Last-Event-ID replay"
    );

    // 验证取消态不会启动 AgentNode
    engine
        .cancel_run("run-agent-pre-cancelled", "pre_stop")
        .expect("pre cancel");
    let cancelled = engine
        .start("run-agent-pre-cancelled", "streamer", WorkflowState::default())
        .await;
    assert!(matches!(cancelled, Err(WorkflowError::Cancelled { .. })));
}

#[tokio::test]
async fn agent_node_non_streaming_cancels_in_flight_and_releases_runtime_lock() {
    // 确定性本地桩：收到含 "slow-turn-prompt" 的请求延迟 4s，收到含 "fast-followup-prompt" 的请求立即返回；
    // 取消第 1 次后在 1.5s 内复用同一个共享 AgentNode 执行第 2 次运行，证明底层 turn 已中止且共享 Mutex<AgentRuntime> 已释放。
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let first_connected = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let first_connected_bg = Arc::clone(&first_connected);

    let server = thread::spawn(move || {
        for _ in 0..4 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let flag = Arc::clone(&first_connected_bg);
            thread::spawn(move || {
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_millis(200)));
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                while let Ok(n) = stream.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if raw.len() >= 1024 && String::from_utf8_lossy(&raw).contains("prompt") {
                        break;
                    }
                }
                let text = String::from_utf8_lossy(&raw);
                if text.contains("fast-followup-prompt") {
                    let chunk = json!({
                        "id": "chatcmpl-fast-after-cancel",
                        "object": "chat.completion.chunk",
                        "model": "mock-model",
                        "choices": [{ "index": 0, "delta": { "role": "assistant", "content": "lock-released-ok" }, "finish_reason": "stop" }]
                    });
                    let sse_body = format!("data: {chunk}\n\ndata: [DONE]\n\n");
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        sse_body.len(),
                        sse_body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else {
                    flag.store(true, std::sync::atomic::Ordering::SeqCst);
                    thread::sleep(std::time::Duration::from_secs(4));
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                }
            });
        }
    });

    let base_url = format!("http://{addr}/v1");
    let resolver = Arc::new(LocalMockResolver {
        base_url,
        seen_requests: Arc::new(Mutex::new(Vec::new())),
    });

    let cfg = AgentNodeConfig {
        id: "slow_non_stream".to_string(),
        system_prompt: "Slow non-streaming agent.".to_string(),
        output_key: "out".to_string(),
        max_tool_followups: Some(1),
        max_tokens: None,
    };
    let rt = build_headless_runtime_builder(&cfg, None)
        .expect("builder")
        .session_store(SessionStore::memory_only_without_bootstrap())
        .provider_resolver(Box::new((*resolver).clone()))
        .build();

    // 不挂载 with_stream_bridge -> 非流式路径（共享同一个 Mutex<AgentRuntime>）
    let node = AgentNode::new("slow_non_stream", "out", rt, |ctx| {
        Ok(ctx
            .state
            .data
            .get("prompt")
            .and_then(Value::as_str)
            .unwrap_or("slow-turn-prompt")
            .to_string())
    });
    let mut engine = WorkflowEngine::new(WorkflowConfig {
        workflow_id: "wf-non-stream-cancel".to_string(),
        ..WorkflowConfig::default()
    });
    engine.register_node(Arc::new(node)).expect("reg");
    let engine = Arc::new(engine);

    let engine_run = Arc::clone(&engine);
    let run_task = tokio::spawn(async move {
        engine_run
            .start(
                "run-non-stream-cancel-1",
                "slow_non_stream",
                WorkflowState::from_data(json!({ "prompt": "slow-turn-prompt" })),
            )
            .await
    });

    // 等待第 1 次请求确实进入在途网络阻塞后再取消
    for _ in 0..50 {
        if first_connected.load(std::sync::atomic::Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    engine
        .cancel_run("run-non-stream-cancel-1", "in_flight_stop")
        .expect("cancel in flight");

    let res = tokio::time::timeout(std::time::Duration::from_secs(1), run_task)
        .await
        .expect("non-streaming AgentNode must cancel promptly within 1s")
        .expect("join");
    assert!(matches!(res, Err(WorkflowError::Cancelled { .. })));

    // 立即复用同一个共享 AgentNode 执行第 2 次运行：若第 1 次阻塞线程泄漏锁（4s），此处 1.5s 超时必败。
    let followup = tokio::time::timeout(
        std::time::Duration::from_millis(1500),
        engine.start(
            "run-non-stream-after-cancel-2",
            "slow_non_stream",
            WorkflowState::from_data(json!({ "prompt": "fast-followup-prompt" })),
        ),
    )
    .await
    .expect("shared Mutex<AgentRuntime> must be released promptly after in-flight cancel")
    .expect("followup run completes");
    match followup {
        WorkflowRunResult::Completed { output, .. } => {
            assert_eq!(output, json!("lock-released-ok"));
        }
        other => panic!("expected Completed after lock release, got {other:?}"),
    }
    drop(server);
}
#[tokio::test]
async fn agent_node_from_factory_and_cross_stage_tool_whitelist_isolation() {
    use pony_agent_core::agent::runtime::ToolSurfacePolicy;

    let (base_url, captured_bodies, server) = spawn_local_openai_mock(2);
    let seen_requests = Arc::new(Mutex::new(Vec::new()));
    let resolver_a = Arc::new(LocalMockResolver {
        base_url: base_url.clone(),
        seen_requests: Arc::clone(&seen_requests),
    });
    let resolver_b = Arc::new(LocalMockResolver {
        base_url,
        seen_requests: Arc::clone(&seen_requests),
    });

    // Stage A 仅放行 Read（禁止 Edit）；Stage B 仅放行 Edit（禁止 Read）
    let stage_a = AgentNode::from_factory(
        "stage_a_tools",
        "out_a",
        move |_ctx| {
            let rt = pony_agent_core::agent::runtime::AgentRuntimeBuilder::new()
                .session_store(SessionStore::memory_only_without_bootstrap())
                .provider_resolver(Box::new((*resolver_a).clone()))
                .tool_surface_policy(ToolSurfacePolicy {
                    allowed_tools: Some(vec!["Read".to_string()]),
                    denied_tools: vec!["Edit".to_string()],
                })
                .build();
            Ok(rt)
        },
        |_| Ok("stage A prompt".to_string()),
    );

    let stage_b = AgentNode::from_factory(
        "stage_b_tools",
        "out_b",
        move |_ctx| {
            let rt = pony_agent_core::agent::runtime::AgentRuntimeBuilder::new()
                .session_store(SessionStore::memory_only_without_bootstrap())
                .provider_resolver(Box::new((*resolver_b).clone()))
                .tool_surface_policy(ToolSurfacePolicy {
                    allowed_tools: Some(vec!["Edit".to_string()]),
                    denied_tools: vec!["Read".to_string()],
                })
                .build();
            Ok(rt)
        },
        |_| Ok("stage B prompt".to_string()),
    );

    let mut engine = WorkflowEngine::new(WorkflowConfig { workflow_id: "wf-tool-whitelist".to_string(), ..WorkflowConfig::default() });
    engine.register_node(Arc::new(stage_a)).expect("reg A");
    engine.register_node(Arc::new(stage_b)).expect("reg B");
    engine.register_route("stage_a_tools", Arc::new(StaticRoute::to("stage_b_tools")));

    let res = engine
        .start("run-tool-iso-1", "stage_a_tools", WorkflowState::default())
        .await
        .expect("workflow completes");
    assert!(matches!(res, WorkflowRunResult::Completed { .. }));
    server.join().expect("mock server finished");

    let bodies = captured_bodies
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert_eq!(bodies.len(), 2);

    let extract_tool_names = |body: &Value| -> Vec<String> {
        body.get("tools")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|t| {
                        t.get("function")
                            .and_then(|f| f.get("name"))
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
                    .collect()
            })
            .unwrap_or_default()
    };

    let stage_a_tools = extract_tool_names(&bodies[0]);
    let stage_b_tools = extract_tool_names(&bodies[1]);

    assert!(
        stage_a_tools
            .iter()
            .any(|n| n == "Read" || n == "workspace_read_file"),
        "Stage A must expose Read tool, got {stage_a_tools:?}"
    );
    assert!(
        !stage_a_tools
            .iter()
            .any(|n| n == "Edit" || n == "workspace_edit_file"),
        "Stage A must NOT leak Edit tool, got {stage_a_tools:?}"
    );

    assert!(
        stage_b_tools
            .iter()
            .any(|n| n == "Edit" || n == "workspace_edit_file"),
        "Stage B must expose Edit tool, got {stage_b_tools:?}"
    );
    assert!(
        !stage_b_tools
            .iter()
            .any(|n| n == "Read" || n == "workspace_read_file"),
        "Stage B must NOT leak Read tool, got {stage_b_tools:?}"
    );
}
