//! E2E 回归（真实事故 `pa_01a22b4e-c75e-7fe3-921e-284e171b05e7` 全链路复现）：
//!
//! 1. 种子化 Turn 1（末步回复 `reasoning_content: null`）与 Turn 3（含带 `tool_calls`
//!    但 `reasoning_content: null` 的 `git_commit` 步骤、带 reasoning 的 `gh_pr_merge` 步骤、
//!    以及 `reasoning_content: null` 的最终回复「已合并 PR #63；风险：GitHub Actions 账单限制」）；
//! 2. 发起 Turn 4（「通俗解释一下风险，我没明白？」），抓取真实发往 OpenAI 兼容上游的 HTTP 请求体：
//!    - Turn 1 最终回复、Turn 3 `gh_pr_merge` 工具结果与 Turn 3 最终回复均完整保留，零截断；
//!    - 所有带 `tool_calls` 的 `assistant` 消息均带有非空 `reasoning_content`（缺失步由发包层兜底）；
//!    - 不带 `tool_calls` 且无 `reasoning_content` 的最终 `assistant` 消息不发射 `"reasoning_content": null`；
//! 3. Drop 控制面并冷重启重开 SQLite 后发起 Turn 5，确认 Turn 1 / Turn 3 / Turn 4 仍全量保留。

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::thread::JoinHandle;
use std::time::Duration;

use serde_json::{json, Value};

use pony_agent_core::agent::config::{
    ProviderModelCapabilities, ProviderSelectionResolver, ResolvedProviderSelection,
    ThinkingParamPattern,
};
use pony_agent_core::agent::control_plane::{
    HostControlPlane, HostControlPlaneBuilder, StartTurnStreamCommand,
};
use pony_agent_core::agent::execution_control::ExecutionControlRegistry;
use pony_agent_core::agent::graph::GraphRunStore;
use pony_agent_core::agent::provider::{ProviderAuthType, ProviderProtocol};
use pony_agent_core::agent::runtime::{AgentRuntimeBuilder, TurnInput, TurnStreamEvent};
use pony_agent_core::agent::session::{SeparateTraceTableMode, SessionStore, SNAPSHOT_ROOT_ENV};
use pony_agent_core::agent::sqlite_session::SqliteSessionBackend;
use pony_agent_core::agent::stop_escalation::{StopEscalation, StopEscalationConfig};
use pony_agent_core::agent::turn_flow::TurnEventSink;

static DIR_COUNTER: AtomicUsize = AtomicUsize::new(1);
static ISOLATE_SANDBOX: Once = Once::new();

fn isolate_sandbox_env() {
    ISOLATE_SANDBOX.call_once(|| {
        let root = std::env::temp_dir().join(format!("pony-pa01a22b4e-it-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&root);
        std::env::set_var("XDG_DATA_HOME", &root);
        std::env::set_var("HOME", &root);
        std::env::set_var("LOCALAPPDATA", &root);
        std::env::set_var(SNAPSHOT_ROOT_ENV, root.join("rewind"));
    });
}

fn temp_case_dir(name: &str) -> std::path::PathBuf {
    isolate_sandbox_env();
    let dir = std::env::temp_dir().join(format!(
        "pony-pa01a22b4e-{name}-{}-{}",
        std::process::id(),
        DIR_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp case dir");
    dir
}

#[derive(Default)]
struct NoopSink;

impl TurnEventSink for NoopSink {
    fn emit(&self, _name: &str, _payload: TurnStreamEvent) {}
}

struct MockOpenAiServer {
    base_url: String,
    addr: String,
    shutdown: Arc<AtomicBool>,
    requests: Arc<Mutex<Vec<Value>>>,
    handle: Option<JoinHandle<()>>,
}

impl MockOpenAiServer {
    fn start(replies: Vec<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().expect("local addr").port();
        let queue = Arc::new(Mutex::new(std::collections::VecDeque::from(replies)));
        let shutdown = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let reqs_ref = Arc::clone(&requests);
        let shutdown_ref = Arc::clone(&shutdown);

        let handle = std::thread::spawn(move || {
            while !shutdown_ref.load(Ordering::SeqCst) {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let body = read_http_request_body(&mut stream);
                if shutdown_ref.load(Ordering::SeqCst) || body.trim().is_empty() {
                    return;
                }
                let parsed: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                reqs_ref.lock().expect("reqs lock").push(parsed);
                let text = queue
                    .lock()
                    .expect("queue lock")
                    .pop_front()
                    .unwrap_or_else(|| "ok".to_string());
                let json_ok = json!({
                    "choices": [{ "message": { "role": "assistant", "content": text } }],
                    "usage": { "prompt_tokens": 12, "completion_tokens": 8, "total_tokens": 20 }
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    json_ok.len(),
                    json_ok
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });

        Self {
            base_url: format!("http://127.0.0.1:{port}/v1"),
            addr: format!("127.0.0.1:{port}"),
            shutdown,
            requests,
            handle: Some(handle),
        }
    }

    fn captured_requests(&self) -> Vec<Value> {
        self.requests.lock().expect("reqs lock").clone()
    }
}

impl Drop for MockOpenAiServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(&self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn read_http_request_body(stream: &mut TcpStream) -> String {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 4096];
    let mut header_end: Option<usize> = None;
    let mut content_length = 0usize;
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
            Err(_) => break,
        }
        if header_end.is_none() {
            if let Some(index) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                header_end = Some(index + 4);
                let headers = String::from_utf8_lossy(&buffer[..index + 4]).to_lowercase();
                for line in headers.lines() {
                    if let Some(value) = line.strip_prefix("content-length:") {
                        content_length = value.trim().parse::<usize>().unwrap_or(0);
                    }
                }
            }
        }
        if let Some(end) = header_end {
            if buffer.len().saturating_sub(end) >= content_length {
                break;
            }
        }
    }
    let body_start = header_end.unwrap_or(buffer.len());
    String::from_utf8_lossy(&buffer[body_start..]).to_string()
}

struct StaticProviderResolver(ResolvedProviderSelection);

impl ProviderSelectionResolver for StaticProviderResolver {
    fn resolve_provider_selection(
        &self,
        _provider_id: Option<&str>,
        _model_id: Option<&str>,
    ) -> ResolvedProviderSelection {
        self.0.clone()
    }
}

fn provider_selection(base_url: String) -> ResolvedProviderSelection {
    ResolvedProviderSelection {
        requested_name: "ponyllm".to_string(),
        provider_name: "ponyllm".to_string(),
        protocol: ProviderProtocol::OpenAiCompletions,
        base_url,
        auth_type: ProviderAuthType::Auto,
        api_key_env_var: "PA01A22B4E_E2E_KEY".to_string(),
        api_key: Some("pa01a22b4e-e2e-key".to_string()),
        model: "deepseek-free".to_string(),
        temperature: 0.2,
        max_output_tokens: 1024,
        reasoning_effort: None,
        reasoning_budget_tokens: None,
        capabilities: ProviderModelCapabilities {
            context_window_tokens: Some(64_000),
            supports_tools: true,
            supports_streaming: false,
            supports_image_input: false,
            supports_reasoning: true,
            ..Default::default()
        },
        thinking_param_pattern: ThinkingParamPattern::EffortStandard,
    }
}

fn build_control_plane(
    session_store: SessionStore,
    workspace: &Path,
    base_url: String,
) -> Arc<HostControlPlane> {
    let runtime = AgentRuntimeBuilder::new()
        .session_store(session_store)
        .provider_resolver(Box::new(StaticProviderResolver(provider_selection(base_url))))
        .workspace_root(workspace)
        .build();
    let registry = ExecutionControlRegistry::new();
    let escalation = Arc::new(StopEscalation::with_registry(
        StopEscalationConfig::for_test(40, 10),
        registry.clone(),
    ));
    Arc::new(
        HostControlPlaneBuilder::new()
            .runtime(runtime)
            .execution_control(registry)
            .stop_escalation(escalation)
            .graph_run_store(GraphRunStore::new())
            .build(),
    )
}

fn turn_input(session_id: &str, message: &str) -> TurnInput {
    TurnInput {
        message: message.to_string(),
        display_message: None,
        provider_id: None,
        model_id: None,
        reasoning_effort: None,
        workspace_mode: None,
        tool_authorization_mode: None,
        session_id: Some(session_id.to_string()),
        node_id: None,
        history: Vec::new(),
        images: Vec::new(),
        workspace_id: None,
        plan_execution_approval: None,
    }
}

fn seed_pa01a22b4e_history(db_path: &Path, session_id: &str) {
    let mut store = SessionStore::with_backend(Box::new(
        SqliteSessionBackend::new_with_trace_mode(
            db_path.to_path_buf(),
            SeparateTraceTableMode::WriteSeparate,
        ),
    ));

    // Turn 1: tool_calls 带 reasoning，末步回复 reasoning_content: null
    let turn1_transcript = vec![
        json!({ "role": "user", "content": "检查本地和远端的差异" }),
        json!({
            "role": "assistant",
            "content": null,
            "reasoning_content": "先查看 git 状态",
            "tool_calls": [{
                "id": "call_t1_status",
                "type": "function",
                "function": { "name": "Run", "arguments": "{\"command\":\"git status\"}" }
            }]
        }),
        json!({ "role": "tool", "tool_call_id": "call_t1_status", "content": "clean" }),
        json!({
            "role": "assistant",
            "content": "差异只在工作区未提交文件。",
            "reasoning_content": Value::Null
        }),
    ];
    store
        .append_turn_with_kind_and_trace_fallible(
            Some(session_id),
            "检查本地和远端的差异",
            "差异只在工作区未提交文件。",
            Some(turn1_transcript),
            Vec::new(),
            None,
            Some("turn-pa01a22b4e-1"),
            None,
        )
        .expect("seed turn 1");

    // Turn 3: git add (有 reasoning) -> git commit (null) -> gh pr merge (有 reasoning) -> 终态回复 (null)
    let turn3_transcript = vec![
        json!({ "role": "user", "content": "提pr并合并吧" }),
        json!({
            "role": "assistant",
            "content": null,
            "reasoning_content": "切分支并暂存",
            "tool_calls": [{
                "id": "call_t3_add",
                "type": "function",
                "function": { "name": "Run", "arguments": "{\"command\":\"git add\"}" }
            }]
        }),
        json!({ "role": "tool", "tool_call_id": "call_t3_add", "content": "staged" }),
        json!({
            "role": "assistant",
            "content": null,
            "reasoning_content": Value::Null,
            "tool_calls": [{
                "id": "call_t3_commit",
                "type": "function",
                "function": { "name": "Run", "arguments": "{\"command\":\"git commit\"}" }
            }]
        }),
        json!({ "role": "tool", "tool_call_id": "call_t3_commit", "content": "committed" }),
        json!({
            "role": "assistant",
            "content": null,
            "reasoning_content": "执行 squash 合并 PR #63",
            "tool_calls": [{
                "id": "call_t3_merge",
                "type": "function",
                "function": { "name": "Run", "arguments": "{\"command\":\"gh pr merge 63 --squash\"}" }
            }]
        }),
        json!({ "role": "tool", "tool_call_id": "call_t3_merge", "content": "merged cbe6e7a" }),
        json!({
            "role": "assistant",
            "content": "已合并：PR #63；风险：GitHub Actions 账单限制。",
            "reasoning_content": Value::Null
        }),
    ];
    store
        .append_turn_with_kind_and_trace_fallible(
            Some(session_id),
            "提pr并合并吧",
            "已合并：PR #63；风险：GitHub Actions 账单限制。",
            Some(turn3_transcript),
            Vec::new(),
            None,
            Some("turn-pa01a22b4e-3"),
            None,
        )
        .expect("seed turn 3");
}

fn assert_wire_messages_preserve_history_and_reasoning_contract(
    messages: &[Value],
    context_label: &str,
) {
    let serialized = serde_json::to_string(messages).expect("serialize wire messages");
    assert!(
        serialized.contains("差异只在工作区未提交文件。"),
        "{context_label}: Turn 1 最终回复不得因 reasoning_content=null 被截断；messages={serialized}"
    );
    assert!(
        serialized.contains("merged cbe6e7a"),
        "{context_label}: Turn 3 gh_pr_merge 工具结果不得丢失；messages={serialized}"
    );
    assert!(
        serialized.contains("已合并：PR #63；风险：GitHub Actions 账单限制。"),
        "{context_label}: Turn 3 最终回复（含账单风险提示）必须保留；messages={serialized}"
    );

    for msg in messages {
        if msg.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let has_tool_calls = msg
            .get("tool_calls")
            .and_then(Value::as_array)
            .is_some_and(|calls| !calls.is_empty());
        if has_tool_calls {
            let rc = msg.get("reasoning_content").and_then(Value::as_str).unwrap_or("");
            assert!(
                !rc.trim().is_empty(),
                "{context_label}: 带 tool_calls 的 assistant 必须由发包层补齐非空 reasoning_content：{msg}"
            );
        } else if let Some(rc_val) = msg.get("reasoning_content") {
            assert!(
                !rc_val.is_null(),
                "{context_label}: 无 tool_calls 且无思维链的 assistant 不应发射 null：{msg}"
            );
        }
    }
}

#[test]
fn e2e_pa01a22b4e_preserves_multi_turn_context_with_null_reasoning_across_turns_and_restart() {
    let _guard = crate::env_lock::lock();
    let dir = temp_case_dir("e2e");
    let db_path = dir.join("sessions.db");
    let workspace = dir.join("ws");
    std::fs::create_dir_all(&workspace).expect("create ws");
    let session_id = "pa_01a22b4e-e2e-regression";

    seed_pa01a22b4e_history(&db_path, session_id);

    let server = MockOpenAiServer::start(vec![
        "上一轮提到的风险是指 GitHub Actions 账单额度失败，不是代码问题。".to_string(),
        "PR #63 已合入 main，工作区干净。".to_string(),
    ]);
    let sink = NoopSink;

    // 1) 在线态发起 Turn 4（模拟用户追问上一轮提到的风险）
    let initial_store = SessionStore::with_backend(Box::new(
        SqliteSessionBackend::new_with_trace_mode(
            db_path.clone(),
            SeparateTraceTableMode::WriteSeparate,
        ),
    ));
    let cp1 = build_control_plane(initial_store, &workspace, server.base_url.clone());
    cp1.start_turn_stream_checked(
        &sink,
        StartTurnStreamCommand {
            turn_id: "turn-pa01a22b4e-4".to_string(),
            input: turn_input(session_id, "通俗解释一下风险，我没明白？"),
        },
    )
    .expect("Turn 4 completes");

    let reqs_after_t4 = server.captured_requests();
    assert_eq!(reqs_after_t4.len(), 1);
    let t4_messages = reqs_after_t4[0]
        .get("messages")
        .and_then(Value::as_array)
        .expect("Turn 4 request has messages array");
    assert_wire_messages_preserve_history_and_reasoning_contract(t4_messages, "Turn 4 在线态");
    drop(cp1);

    // 2) 冷重启重开 SQLite 后发起 Turn 5
    let reloaded_store = SessionStore::with_backend(Box::new(
        SqliteSessionBackend::new_with_trace_mode(
            db_path.clone(),
            SeparateTraceTableMode::WriteSeparate,
        ),
    ));
    let cp2 = build_control_plane(reloaded_store, &workspace, server.base_url.clone());
    cp2.start_turn_stream_checked(
        &sink,
        StartTurnStreamCommand {
            turn_id: "turn-pa01a22b4e-5".to_string(),
            input: turn_input(session_id, "现在 main 分支干净了吗？"),
        },
    )
    .expect("Turn 5 completes");

    let reqs_after_t5 = server.captured_requests();
    assert_eq!(reqs_after_t5.len(), 2);
    let t5_messages = reqs_after_t5[1]
        .get("messages")
        .and_then(Value::as_array)
        .expect("Turn 5 request has messages array");
    assert_wire_messages_preserve_history_and_reasoning_contract(t5_messages, "Turn 5 冷重启");
    let t5_serialized = serde_json::to_string(t5_messages).expect("serialize t5 messages");
    assert!(
        t5_serialized.contains("GitHub Actions 账单额度失败"),
        "Turn 5 冷重启后必须仍包含 Turn 4 回答：{t5_serialized}"
    );

    drop(cp2);
    let _ = std::fs::remove_dir_all(&dir);
}
