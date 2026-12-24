//! 端到端 Wire 级 Prompt-Cache 前缀一致性与 OTel 诊断回归测试（零外网、零 Token）。
//!
//! 直接用本地回环 `TcpListener` 截获真实 `AgentRuntime::start_turn_stream` 发往 OpenAI 兼容
//! Provider 的原始 HTTP 请求头与 JSON 请求体，验证：
//! 1. **Opt-1（跨 Turn 工具结果落盘对齐）**：Turn 1 内连续 3 次空搜索触发 `empty_search_guard`
//!    改写工具结果后，Turn 1 第 4 跳（in-memory follow-up）与 Turn 2 首跳（从 SQLite 回放）
//!    的前缀消息数组 `messages[0..N]` **100% 字节级一致**（含改写后的提醒正文与非规范 JSON 参数）；
//! 2. **Sticky-Session Header 连续性**：跨 hop、跨 turn 的 `x-session-id` / `x-prompt-cache-key` /
//!    `x-deepseek-harness-session-id` 全程恒定且非空；
//! 3. **Opt-2（OpenAI 失败/取消轮 `assistant_message` 原样保真）**：`openai_assistant_message_for_tool_results`
//!    保留非规范 `arguments` 与 `reasoning_content`，不经 `serde_json` 重排破坏前缀；
//! 4. **Opt-3（OTel 缓存前缀诊断属性）**：`llm_cache_prefix_attributes` 独立于
//!    `llm_request_shape_attributes[0..=3]`，且避开 `gen_ai.usage.*` 前缀。

use pony_agent_core::agent::config::{
    ProviderModelCapabilities, ProviderSelectionResolver, ResolvedProviderSelection,
    ThinkingParamPattern,
};
use pony_agent_core::agent::context::DefaultTurnContextBuilder;
use pony_agent_core::agent::governed_executor::build_governed_executor;
use pony_agent_core::agent::otel::{
    llm_cache_prefix_attributes, llm_request_shape_attributes,
    ATTR_LLM_CONTEXT_PREFIX_MUTATION_REASONS, ATTR_LLM_CONTEXT_PROMPT_CACHE_KEY_PRESENT,
    ATTR_LLM_CONTEXT_STABLE_PREFIX_HASH, ATTR_LLM_REQUEST_MESSAGES, ATTR_LLM_REQUEST_MODE,
    ATTR_LLM_REQUEST_SYSTEM_PREFIX, ATTR_LLM_REQUEST_TRANSPORT,
};
use pony_agent_core::agent::planner::LocalTurnPlanner;
use pony_agent_core::agent::provider::{
    openai_assistant_message_for_tool_results, ProviderAuthType, ProviderProtocol,
};
use pony_agent_core::agent::runtime::{AgentRuntime, TurnInput, TurnStreamEvent};
use pony_agent_core::agent::tools::ToolCall;
use pony_agent_core::agent::turn_flow::TurnEventSink;
use pony_protocol::telemetry::DefaultTurnTelemetryBuilder;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

struct StaticResolver {
    selection: ResolvedProviderSelection,
}

impl ProviderSelectionResolver for StaticResolver {
    fn resolve_provider_selection(
        &self,
        _provider_id: Option<&str>,
        _model_id: Option<&str>,
    ) -> ResolvedProviderSelection {
        self.selection.clone()
    }
}

#[derive(Default)]
struct CaptureSink {
    events: Mutex<Vec<(String, TurnStreamEvent)>>,
}

impl CaptureSink {
    fn terminal(&self) -> Option<(String, TurnStreamEvent)> {
        self.events
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .rev()
            .find(|(name, _)| {
                matches!(
                    name.as_str(),
                    "turn:completed" | "turn:failed" | "turn:cancelled" | "turn:suspended"
                )
            })
            .cloned()
    }
}

impl TurnEventSink for CaptureSink {
    fn emit(&self, name: &str, payload: TurnStreamEvent) {
        self.events
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push((name.to_string(), payload));
    }
}

#[derive(Debug, Clone)]
struct CapturedHttpRequest {
    headers: HashMap<String, String>,
    body: Value,
}

struct WireCaptureOpenAiServer {
    base_url: String,
    addr: String,
    captured: Arc<Mutex<Vec<CapturedHttpRequest>>>,
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl WireCaptureOpenAiServer {
    fn start(responses: Vec<Value>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock openai server");
        let port = listener.local_addr().expect("local addr").port();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let queue = Arc::new(Mutex::new(VecDeque::from(responses)));

        let captured_t = Arc::clone(&captured);
        let shutdown_t = Arc::clone(&shutdown);
        let queue_t = Arc::clone(&queue);

        let handle = std::thread::spawn(move || {
            while !shutdown_t.load(Ordering::SeqCst) {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                if shutdown_t.load(Ordering::SeqCst) {
                    return;
                }
                let Some(req) = read_http_json_request(&mut stream) else {
                    continue;
                };
                captured_t
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(req);

                let resp_json = queue_t
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .pop_front()
                    .unwrap_or_else(|| {
                        json!({
                            "id": "chatcmpl-fallback",
                            "object": "chat.completion",
                            "choices": [{
                                "index": 0,
                                "message": {"role": "assistant", "content": "fallback"},
                                "finish_reason": "stop"
                            }],
                            "usage": {"prompt_tokens": 100, "completion_tokens": 5}
                        })
                    });
                let body = resp_json.to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });

        Self {
            base_url: format!("http://127.0.0.1:{port}/v1"),
            addr: format!("127.0.0.1:{port}"),
            captured,
            shutdown,
            handle: Some(handle),
        }
    }

    fn captured_requests(&self) -> Vec<CapturedHttpRequest> {
        self.captured
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
}

impl Drop for WireCaptureOpenAiServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(&self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn read_http_json_request(stream: &mut TcpStream) -> Option<CapturedHttpRequest> {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut buf).ok()?;
        if n == 0 {
            return None;
        }
        raw.extend_from_slice(&buf[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };

    let head_str = String::from_utf8_lossy(&raw[..header_end]);
    let mut headers = HashMap::new();
    let mut content_length = 0usize;
    for line in head_str.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if key == "content-length" {
                content_length = val.parse().unwrap_or(0);
            }
            headers.insert(key, val);
        }
    }

    while raw.len() < header_end + content_length {
        let n = stream.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..n]);
    }
    let body_bytes = &raw[header_end..raw.len().min(header_end + content_length)];
    let body: Value = serde_json::from_slice(body_bytes).ok()?;
    Some(CapturedHttpRequest { headers, body })
}

fn unique_workspace(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "pony-cache-e2e-{tag}-{}-{nanos}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp workspace");
    dir.canonicalize().unwrap_or(dir)
}

fn make_selection(base_url: &str) -> ResolvedProviderSelection {
    ResolvedProviderSelection {
        requested_name: "ponyllm".to_string(),
        provider_name: "ponyllm".to_string(),
        protocol: ProviderProtocol::OpenAiCompletions,
        base_url: base_url.to_string(),
        auth_type: ProviderAuthType::Bearer,
        api_key_env_var: "CACHE_E2E_TEST_API_KEY".to_string(),
        api_key: Some("cache-e2e-token".to_string()),
        model: "workbuddy/deepseek-v4.1-flash".to_string(),
        temperature: 0.0,
        max_output_tokens: 512,
        reasoning_effort: None,
        reasoning_budget_tokens: None,
        capabilities: ProviderModelCapabilities {
            context_window_tokens: Some(128_000),
            supports_tools: true,
            supports_streaming: false,
            supports_image_input: false,
            supports_reasoning: true,
            ..Default::default()
        },
        thinking_param_pattern: ThinkingParamPattern::None,
    }
}

fn tool_call_response(id: &str, call_id: &str, raw_args: &str, reasoning: &str) -> Value {
    json!({
        "id": id,
        "object": "chat.completion",
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": null,
                "reasoning_content": reasoning,
                "tool_calls": [{
                    "id": call_id,
                    "type": "function",
                    "function": {
                        "name": "Glob",
                        "arguments": raw_args
                    }
                }]
            },
            "finish_reason": "tool_calls"
        }],
        "usage": {
            "prompt_tokens": 1000,
            "completion_tokens": 20,
            "prompt_tokens_details": {"cached_tokens": 800}
        }
    })
}

fn final_text_response(id: &str, text: &str) -> Value {
    json!({
        "id": id,
        "object": "chat.completion",
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": text
            },
            "finish_reason": "stop"
        }],
        "usage": {
            "prompt_tokens": 1200,
            "completion_tokens": 15,
            "prompt_tokens_details": {"cached_tokens": 1100}
        }
    })
}

#[test]
fn e2e_wire_prefix_parity_survives_empty_search_guard_and_non_canonical_args_across_turns() {
    let _guard = crate::env_lock::lock();
    let workspace = unique_workspace("empty-search-parity");
    std::fs::write(workspace.join("README.md"), "# cache parity test\n").expect("write README");

    // 故意使用非规范 JSON（额外空格）+ reasoning_content，并连续 3 次空搜索触发 empty_search_guard。
    let raw_args_1 = r#"{  "pattern" :  "*.nonexistent_alpha" ,  "description" : "find alpha"  }"#;
    let raw_args_2 = r#"{  "pattern" :  "*.nonexistent_beta" ,  "description" : "find beta"  }"#;
    let raw_args_3 = r#"{  "pattern" :  "*.nonexistent_gamma" ,  "description" : "find gamma"  }"#;

    let server = WireCaptureOpenAiServer::start(vec![
        tool_call_response("cmpl-1", "call_e2e_1", raw_args_1, "try alpha pattern"),
        tool_call_response("cmpl-2", "call_e2e_2", raw_args_2, "try beta pattern"),
        tool_call_response("cmpl-3", "call_e2e_3", raw_args_3, "try gamma pattern"),
        final_text_response("cmpl-4", "Turn 1 finished after empty search guard."),
        final_text_response("cmpl-5", "Turn 2 finished with intact prefix."),
    ]);

    let mut store = pony_test_support::memory_only_session_store();
    let ws_record = store
        .create_workspace("cache-e2e", &workspace.to_string_lossy())
        .expect("register temp workspace");
    let mut runtime = AgentRuntime::with_dependencies(
        store,
        Box::new(StaticResolver {
            selection: make_selection(&server.base_url),
        }),
        Box::new(build_governed_executor(Some(workspace.clone()), None)),
        Box::new(LocalTurnPlanner),
        Box::new(DefaultTurnContextBuilder),
        Box::new(DefaultTurnTelemetryBuilder),
    );

    let session_id = "session-e2e-cache-parity".to_string();

    // Turn 1：3 次空搜索触发 empty_search_guard，第 4 跳收口。
    let sink1 = CaptureSink::default();
    runtime.start_turn_stream(
        &sink1,
        "turn-e2e-1".to_string(),
        TurnInput {
            message: "Find nonexistent files in workspace".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: Some("full-access".to_string()),
            session_id: Some(session_id.clone()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: Some(ws_record.id.clone()),
            harness_mode: None,
        },
    );
    assert_eq!(
        sink1.terminal().map(|(n, _)| n).as_deref(),
        Some("turn:completed"),
        "Turn 1 must complete cleanly"
    );

    // Turn 2：同 session 下一轮，验证从 SQLite 回放的 native transcript 与 Turn 1 第 4 跳前缀完全一致。
    let sink2 = CaptureSink::default();
    runtime.start_turn_stream(
        &sink2,
        "turn-e2e-2".to_string(),
        TurnInput {
            message: "Now summarize what happened.".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: Some("full-access".to_string()),
            session_id: Some(session_id.clone()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: Some(ws_record.id),
            harness_mode: None,
        },
    );
    assert_eq!(
        sink2.terminal().map(|(n, _)| n).as_deref(),
        Some("turn:completed"),
        "Turn 2 must complete cleanly"
    );

    let captured = server.captured_requests();
    assert_eq!(
        captured.len(),
        5,
        "Expected 4 requests in Turn 1 + 1 request in Turn 2"
    );

    // 1. 校验全部 5 次 HTTP 请求的 sticky-session headers 恒定非空。
    let expected_session = captured[0]
        .headers
        .get("x-session-id")
        .cloned()
        .expect("x-session-id header must be present");
    let expected_cache_key = captured[0]
        .headers
        .get("x-prompt-cache-key")
        .cloned()
        .expect("x-prompt-cache-key header must be present");
    let expected_dsh = captured[0]
        .headers
        .get("x-deepseek-harness-session-id")
        .cloned()
        .expect("x-deepseek-harness-session-id header must be present");
    assert!(!expected_session.is_empty());
    assert!(!expected_cache_key.is_empty());
    assert!(!expected_dsh.is_empty());
    for (idx, req) in captured.iter().enumerate() {
        assert_eq!(
            req.headers.get("x-session-id"),
            Some(&expected_session),
            "request #{idx} x-session-id drifted"
        );
        assert_eq!(
            req.headers.get("x-prompt-cache-key"),
            Some(&expected_cache_key),
            "request #{idx} x-prompt-cache-key drifted"
        );
        assert_eq!(
            req.headers.get("x-deepseek-harness-session-id"),
            Some(&expected_dsh),
            "request #{idx} x-deepseek-harness-session-id drifted"
        );
    }

    // 2. 校验 Turn 1 第 4 跳（req[3]）与 Turn 2 首跳（req[4]）前缀 100% 字节级一致。
    let turn1_last_msgs = captured[3].body["messages"]
        .as_array()
        .expect("req[3] messages array");
    let turn2_init_msgs = captured[4].body["messages"]
        .as_array()
        .expect("req[4] messages array");
    assert!(
        turn2_init_msgs.len() > turn1_last_msgs.len(),
        "Turn 2 must strictly append on top of Turn 1 prefix"
    );

    // 确认 empty_search_guard 确实在第 3 个工具结果上触发了改写。
    let third_tool_msg = turn1_last_msgs
        .last()
        .expect("req[3] last message must be 3rd tool result");
    assert_eq!(third_tool_msg["role"], "tool");
    let third_tool_content = third_tool_msg["content"].as_str().unwrap_or_default();
    assert!(
        third_tool_content.contains("\"emptySearchGuard\"")
            && third_tool_content.contains("\"consecutiveEmptyCount\""),
        "expected emptySearchGuard JSON annotation in 3rd tool result, got: {third_tool_content}"
    );

    // 逐条比对：Turn 1 第 4 跳的全部消息必须与 Turn 2 首跳对应前缀 100% 一致！
    for (idx, expected_msg) in turn1_last_msgs.iter().enumerate() {
        assert_eq!(
            &turn2_init_msgs[idx], expected_msg,
            "Cross-turn wire prefix diverged at message index {idx}!\nTurn 1 follow-up: {}\nTurn 2 replay:    {}",
            expected_msg, turn2_init_msgs[idx]
        );
    }

    let _ = std::fs::remove_dir_all(&workspace);
}

#[test]
fn e2e_opt2_openai_assistant_message_helper_preserves_raw_arguments_and_reasoning() {
    let raw_args = r#"{  "z_key": 1,  "a_key": "keep_raw_spacing" }"#;
    let raw_assistant = json!({
        "role": "assistant",
        "content": null,
        "reasoning_content": "step-by-step reasoning",
        "tool_calls": [{
            "id": "call_raw_1",
            "type": "function",
            "function": {
                "name": "Glob",
                "arguments": raw_args
            }
        }]
    });
    let calls = vec![ToolCall {
        call_id: Some("call_raw_1".to_string()),
        name: "Glob".to_string(),
        arguments: json!({"a_key": "keep_raw_spacing", "z_key": 1}),
        plan: None,
    }];
    let preserved = openai_assistant_message_for_tool_results(Some(&raw_assistant), &calls);
    assert_eq!(
        preserved["tool_calls"][0]["function"]["arguments"],
        Value::String(raw_args.to_string()),
        "raw non-canonical arguments must be preserved verbatim for prompt-cache prefix parity"
    );
    assert_eq!(
        preserved["reasoning_content"],
        Value::String("step-by-step reasoning".to_string())
    );
}

#[test]
fn e2e_opt3_cache_prefix_otel_attributes_keep_request_shape_indices_intact() {
    let shape = llm_request_shape_attributes("tool_followup", 12, true, "stream");
    assert_eq!(shape.len(), 4);
    assert_eq!(shape[0].0, ATTR_LLM_REQUEST_MODE);
    assert_eq!(shape[1].0, ATTR_LLM_REQUEST_MESSAGES);
    assert_eq!(shape[2].0, ATTR_LLM_REQUEST_SYSTEM_PREFIX);
    assert_eq!(shape[3].0, ATTR_LLM_REQUEST_TRANSPORT);

    let diag = llm_cache_prefix_attributes(
        Some("abcdef0123456789"),
        Some("tool_surface_dynamic"),
        true,
    );
    assert_eq!(diag.len(), 3);
    for (k, _) in &diag {
        assert!(
            !k.starts_with("gen_ai.usage."),
            "ADR 0055 violation: {k} must not use gen_ai.usage.*"
        );
    }
    assert_eq!(diag[0].0, ATTR_LLM_CONTEXT_PROMPT_CACHE_KEY_PRESENT);
    assert_eq!(diag[1].0, ATTR_LLM_CONTEXT_STABLE_PREFIX_HASH);
    assert_eq!(diag[2].0, ATTR_LLM_CONTEXT_PREFIX_MUTATION_REASONS);
}
