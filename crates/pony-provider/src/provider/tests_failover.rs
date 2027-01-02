//! 跨 provider 换手与流式推迟换手回归测试（B1797239629080；从 `provider/tests.rs` 外移，守住单文件规模棘轮）。

use super::*;
use crate::config::UpstreamPolicy;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread;

fn make_test_selection(name: &str, base_url: String) -> ResolvedProviderSelection {
    ResolvedProviderSelection {
        requested_name: name.to_string(),
        provider_name: name.to_string(),
        protocol: ProviderProtocol::OpenAiCompletions,
        base_url,
        auth_type: ProviderAuthType::Bearer,
        api_key_env_var: "TEST_KEY".to_string(),
        api_key: Some("secret".to_string()),
        model: "demo-model".to_string(),
        temperature: 0.0,
        max_output_tokens: 128,
        reasoning_effort: None,
        reasoning_budget_tokens: None,
        capabilities: ProviderModelCapabilities::default(),
        thinking_param_pattern: ThinkingParamPattern::None,
    }
}

fn make_test_request() -> ProviderRequest {
    ProviderRequest {
        model: "demo-model".to_string(),
        input: vec![ProviderMessage::user("ping")],
        images: Vec::new(),
        native_messages: Vec::new(),
        observation: ProviderRequestObservation::default(),
        temperature: 0.0,
        max_output_tokens: 128,
    }
}

fn make_test_tool_call(id: &str, name: &str) -> ToolCall {
    ToolCall {
        call_id: Some(id.to_string()),
        name: name.to_string(),
        arguments: json!({"path": "README.md"}),
        plan: None,
    }
}

fn make_test_tool_result(_id: &str, name: &str) -> ToolResult {
    ToolResult {
        tool_name: name.to_string(),
        status: "ok".to_string(),
        output: "file content".to_string(),
        duration_ms: 1,
        images: Vec::new(),
    }
}

fn single_attempt_policy() -> UpstreamPolicy {
    UpstreamPolicy {
        decision_max_attempts: 1,
        ..UpstreamPolicy::default()
    }
}

fn spawn_mock_http_status_server(
    status_line: &'static str,
    extra_headers: &'static str,
    body: &'static str,
) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock HTTP server");
    let addr = listener.local_addr().expect("mock server addr");
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept HTTP request");
        let mut buf = [0_u8; 4096];
        let _ = stream.read(&mut buf);
        let response = format!(
            "HTTP/1.1 {status_line}\r\nContent-Type: text/plain\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.flush();
    });
    (format!("http://{addr}/v1"), handle)
}

struct LogCaptureGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    prev_console: bool,
    log_path: PathBuf,
    dir: PathBuf,
}

impl LogCaptureGuard {
    fn enter(tag: &str) -> Self {
        static LOCK: Mutex<()> = Mutex::new(());
        let lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_console = pony_observability::otel::log::is_console_output_enabled();
        let dir = std::env::temp_dir().join(format!(
            "pony-provider-failover-log-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let log_path = dir.join("pony-agent.log");
        pony_observability::otel::log::set_log_file_path(&log_path);
        pony_observability::otel::log::set_console_output(
            pony_observability::otel::log::ConsoleOutput::Suppressed,
        );
        Self {
            _lock: lock,
            prev_console,
            log_path,
            dir,
        }
    }

    fn read_logs(&self) -> String {
        std::fs::read_to_string(&self.log_path).unwrap_or_default()
    }

    fn read_json_lines(&self) -> Vec<serde_json::Value> {
        self.read_logs()
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                serde_json::from_str::<serde_json::Value>(line)
                    .unwrap_or_else(|err| panic!("invalid JSON log line: {err}; line={line}"))
            })
            .collect()
    }

    fn deferred_failover_events(&self) -> Vec<serde_json::Value> {
        self.read_json_lines()
            .into_iter()
            .filter(|entry| {
                entry.get("message").and_then(serde_json::Value::as_str)
                    == Some("provider_failover_deferred_stream_entry")
            })
            .collect()
    }
}

impl Drop for LogCaptureGuard {
    fn drop(&mut self) {
        let mode = if self.prev_console {
            pony_observability::otel::log::ConsoleOutput::Enabled
        } else {
            pony_observability::otel::log::ConsoleOutput::Suppressed
        };
        pony_observability::otel::log::set_console_output(mode);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// B1797239629080：主 provider 已处于 `rate_limited` 冷却期（`ensure_not_cooling()` 短路，
/// 0 次 HTTP）时，同步 `decide_with_tools` -> `failover_decide_with_tools` 必须识别
/// `failover_eligible == true` 并成功换手到备用 provider。
#[test]
fn b1797239629080_failover_decide_with_tools_hands_off_on_rate_limited_cooldown() {
    let runtime = tokio::runtime::Runtime::new().expect("create Tokio runtime");
    let _guard = runtime.enter();

    let backup_listener = TcpListener::bind("127.0.0.1:0").expect("bind backup mock server");
    let backup_addr = backup_listener.local_addr().expect("backup addr");
    let backup_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let backup_hits_thread = Arc::clone(&backup_hits);
    let backup_thread = thread::spawn(move || {
        let (mut stream, _) = backup_listener.accept().expect("accept backup request");
        backup_hits_thread.fetch_add(1, Ordering::SeqCst);
        let mut buf = [0_u8; 4096];
        let _ = stream.read(&mut buf);
        let body = json!({
            "id": "chatcmpl-backup-ok",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "backup-provider-answered"
                },
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 5,
                "completion_tokens": 3,
                "total_tokens": 8
            }
        })
        .to_string();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.flush();
    });

    let primary_listener = TcpListener::bind("127.0.0.1:0").expect("bind primary guard socket");
    let primary_addr = primary_listener.local_addr().expect("primary addr");
    primary_listener
        .set_nonblocking(true)
        .expect("set primary listener nonblocking");

    let primary_config = make_test_selection("primary-rl", format!("http://{primary_addr}/v1"));
    let backup_config = make_test_selection("backup-ok", format!("http://{backup_addr}/v1"));

    let registry = Arc::new(ProviderCooldownRegistry::new());
    registry.enter(
        &cooldown_key_for(&primary_config),
        ProviderCooldownEntry {
            until_unix_ms: now_unix_ms() + 60_000,
            class: "rate_limited",
            retry_after_s: Some(60),
        },
    );

    let manager = ProviderManager::new(primary_config)
        .with_cooldown_registry(registry)
        .with_failover(ProviderFailoverChain::new(vec![backup_config]));

    let request = make_test_request();
    let decision = manager
        .decide_with_tools(&request, &[])
        .expect("failover must hand off to backup provider when primary is in rate_limited cooldown");
    backup_thread.join().expect("backup server thread finished");

    assert_eq!(decision.output_text, "backup-provider-answered");
    assert_eq!(
        backup_hits.load(Ordering::SeqCst),
        1,
        "backup provider should receive exactly 1 HTTP request"
    );
    assert!(
        matches!(
            primary_listener.accept(),
            Err(ref err) if err.kind() == std::io::ErrorKind::WouldBlock
        ),
        "primary provider must receive 0 HTTP requests while cooling"
    );
}

/// B1797239629080：真实入口 `decide_with_tools_stream_bounded` 遇到 mock 503 且已配置换手链时，
/// 必须落盘结构化 JSON 事件 `provider_failover_deferred_stream_entry` 并带根级契约字段。
#[test]
fn b1797239629080_decide_stream_503_logs_structured_deferred_failover_json() {
    let runtime = tokio::runtime::Runtime::new().expect("create Tokio runtime");
    let _guard = runtime.enter();
    let capture = LogCaptureGuard::enter("decide-503");

    let (base_url, server) =
        spawn_mock_http_status_server("503 Service Unavailable", "", "upstream overloaded");

    let primary = make_test_selection("primary-503", base_url);
    let manager = ProviderManager::new(primary)
        .with_policy(single_attempt_policy())
        .with_failover(ProviderFailoverChain::new(vec![
            make_test_selection("backup-a", "http://127.0.0.1:9/v1".to_string()),
            make_test_selection("backup-b", "http://127.0.0.1:9/v1".to_string()),
        ]));

    let request = make_test_request();
    let guard = ProviderStreamGuard::without_cancel();
    let _err = manager
        .decide_with_tools_stream_bounded(&guard, &request, &[], |_| {})
        .expect_err("mock 503 must return error");
    server.join().expect("mock server thread finished");

    let events = capture.deferred_failover_events();
    assert_eq!(
        events.len(),
        1,
        "expected exactly 1 deferred failover event; logs={}",
        capture.read_logs()
    );
    let event = &events[0];
    assert_eq!(event["level"], json!("warn"));
    assert_eq!(event["message"], json!("provider_failover_deferred_stream_entry"));
    assert_eq!(event["entry"], json!("decide_with_tools_stream_bounded"));
    assert_eq!(event["provider_name"], json!("primary-503"));
    assert_eq!(event["model"], json!("demo-model"));
    assert_eq!(event["error_class"], json!("other"));
    assert_eq!(event["failover_candidates_count"], json!(2));
    assert_eq!(event["failover_candidates"], json!(["backup-a", "backup-b"]));
}

/// B1797239629080：真实入口 `decide_with_tools_stream_bounded` 遇到 mock 429 时，
/// 必须输出 `error_class == "rate_limited"` 的结构化 JSON 推迟换手事件。
#[test]
fn b1797239629080_decide_stream_429_logs_structured_deferred_failover_json() {
    let runtime = tokio::runtime::Runtime::new().expect("create Tokio runtime");
    let _guard = runtime.enter();
    let capture = LogCaptureGuard::enter("decide-429");

    let (base_url, server) = spawn_mock_http_status_server(
        "429 Too Many Requests",
        "Retry-After: 60\r\n",
        "rate limit exceeded",
    );

    let primary = make_test_selection("primary-429", base_url);
    let manager = ProviderManager::new(primary)
        .with_policy(single_attempt_policy())
        .with_failover(ProviderFailoverChain::new(vec![make_test_selection(
            "backup-rl",
            "http://127.0.0.1:9/v1".to_string(),
        )]));

    let request = make_test_request();
    let guard = ProviderStreamGuard::without_cancel();
    let _err = manager
        .decide_with_tools_stream_bounded(&guard, &request, &[], |_| {})
        .expect_err("mock 429 must return error");
    server.join().expect("mock server thread finished");

    let events = capture.deferred_failover_events();
    assert_eq!(
        events.len(),
        1,
        "expected exactly 1 deferred failover event for 429; logs={}",
        capture.read_logs()
    );
    let event = &events[0];
    assert_eq!(event["entry"], json!("decide_with_tools_stream_bounded"));
    assert_eq!(event["provider_name"], json!("primary-429"));
    assert_eq!(event["error_class"], json!("rate_limited"));
    assert_eq!(event["failover_candidates_count"], json!(1));
    assert_eq!(event["failover_candidates"], json!(["backup-rl"]));
}

/// B1797239629080：真实入口 `continue_with_tool_result_stream_bounded`（流式 1:1）遇到 503 时，
/// 必须记录公开入口名 `continue_with_tool_result_stream_bounded` 与结构化字段。
#[test]
fn b1797239629080_followup_single_stream_503_logs_structured_deferred_failover_json() {
    let runtime = tokio::runtime::Runtime::new().expect("create Tokio runtime");
    let _guard = runtime.enter();
    let capture = LogCaptureGuard::enter("followup-single-503");

    let (base_url, server) =
        spawn_mock_http_status_server("503 Service Unavailable", "", "service unavailable");

    let primary = make_test_selection("primary-followup-1", base_url);
    let manager = ProviderManager::new(primary)
        .with_policy(single_attempt_policy())
        .with_failover(ProviderFailoverChain::new(vec![make_test_selection(
            "backup-followup",
            "http://127.0.0.1:9/v1".to_string(),
        )]));

    let request = make_test_request();
    let mut accumulated = Vec::new();
    let call = make_test_tool_call("call_1", "read_file");
    let result = make_test_tool_result("call_1", "read_file");
    let guard = ProviderStreamGuard::without_cancel();
    let _err = manager
        .continue_with_tool_result_stream_bounded(
            &guard,
            &request,
            &[],
            &mut accumulated,
            None,
            &call,
            &result,
            |_| {},
        )
        .expect_err("mock 503 on single followup stream must return error");
    server.join().expect("mock server thread finished");

    let events = capture.deferred_failover_events();
    assert_eq!(
        events.len(),
        1,
        "expected exactly 1 deferred failover event; logs={}",
        capture.read_logs()
    );
    let event = &events[0];
    assert_eq!(
        event["entry"],
        json!("continue_with_tool_result_stream_bounded")
    );
    assert_eq!(event["provider_name"], json!("primary-followup-1"));
    assert_eq!(event["error_class"], json!("other"));
    assert_eq!(event["failover_candidates_count"], json!(1));
    assert_eq!(event["failover_candidates"], json!(["backup-followup"]));
}

/// B1797239629080：真实入口 `continue_with_tool_result_stream_bounded` 在 `!supports_streaming`
/// 且同步 followup 返回可换手错误（Anthropic 503 无本地 fallback）时，同样补记 deferred 事件。
#[test]
fn b1797239629080_followup_single_non_streaming_503_logs_deferred_failover_json() {
    let runtime = tokio::runtime::Runtime::new().expect("create Tokio runtime");
    let _guard = runtime.enter();
    let capture = LogCaptureGuard::enter("followup-single-nonstream-503");

    let (base_url, server) =
        spawn_mock_http_status_server("503 Service Unavailable", "", "anthropic overloaded");

    let mut primary = make_test_selection("primary-anth-sync", base_url);
    primary.protocol = ProviderProtocol::AnthropicMessages;
    primary.capabilities.supports_streaming = false;
    let manager = ProviderManager::new(primary)
        .with_policy(single_attempt_policy())
        .with_failover(ProviderFailoverChain::new(vec![make_test_selection(
            "backup-anth",
            "http://127.0.0.1:9/v1".to_string(),
        )]));

    let request = make_test_request();
    let mut accumulated = Vec::new();
    let call = make_test_tool_call("call_1", "read_file");
    let result = make_test_tool_result("call_1", "read_file");
    let guard = ProviderStreamGuard::without_cancel();
    let _err = manager
        .continue_with_tool_result_stream_bounded(
            &guard,
            &request,
            &[],
            &mut accumulated,
            None,
            &call,
            &result,
            |_| {},
        )
        .expect_err("mock 503 on non-streaming single followup must return error");
    server.join().expect("mock server thread finished");

    let events = capture.deferred_failover_events();
    assert_eq!(
        events.len(),
        1,
        "expected exactly 1 deferred failover event for non-streaming single followup; logs={}",
        capture.read_logs()
    );
    let event = &events[0];
    assert_eq!(
        event["entry"],
        json!("continue_with_tool_result_stream_bounded")
    );
    assert_eq!(event["provider_name"], json!("primary-anth-sync"));
    assert_eq!(event["error_class"], json!("other"));
    assert_eq!(event["failover_candidates_count"], json!(1));
    assert_eq!(event["failover_candidates"], json!(["backup-anth"]));
}

/// B1797239629080：真实入口 `continue_with_tool_results_stream_bounded`（N>1，流式通道）遇到 503 时，
/// 必须以公开入口名 `continue_with_tool_results_stream_bounded` 记录结构化事件（不得泄露内部函数名）。
#[test]
fn b1797239629080_followup_batch_stream_503_logs_public_entry_name_json() {
    let runtime = tokio::runtime::Runtime::new().expect("create Tokio runtime");
    let _guard = runtime.enter();
    let capture = LogCaptureGuard::enter("followup-batch-stream-503");

    let (base_url, server) =
        spawn_mock_http_status_server("503 Service Unavailable", "", "batch stream overloaded");

    let primary = make_test_selection("primary-batch-stream", base_url);
    let manager = ProviderManager::new(primary)
        .with_policy(single_attempt_policy())
        .with_failover(ProviderFailoverChain::new(vec![make_test_selection(
            "backup-batch",
            "http://127.0.0.1:9/v1".to_string(),
        )]));

    let request = make_test_request();
    let mut accumulated = Vec::new();
    let calls = vec![
        make_test_tool_call("call_1", "read_file"),
        make_test_tool_call("call_2", "list_dir"),
    ];
    let results = vec![
        make_test_tool_result("call_1", "read_file"),
        make_test_tool_result("call_2", "list_dir"),
    ];
    let guard = ProviderStreamGuard::without_cancel();
    let _err = manager
        .continue_with_tool_results_stream_bounded(
            &guard,
            &request,
            &[],
            &mut accumulated,
            None,
            &calls,
            &results,
            |_| {},
        )
        .expect_err("mock 503 on batch followup stream must return error");
    server.join().expect("mock server thread finished");

    let events = capture.deferred_failover_events();
    assert_eq!(
        events.len(),
        1,
        "expected exactly 1 deferred failover event for batch stream; logs={}",
        capture.read_logs()
    );
    let event = &events[0];
    assert_eq!(
        event["entry"],
        json!("continue_with_tool_results_stream_bounded")
    );
    assert_eq!(event["provider_name"], json!("primary-batch-stream"));
    assert_eq!(event["error_class"], json!("other"));
    assert_eq!(event["failover_candidates_count"], json!(1));
    assert_eq!(event["failover_candidates"], json!(["backup-batch"]));
}

/// B1797239629080：真实入口 `continue_with_tool_results_stream_bounded`（N>1，`supports_streaming=false`）
/// 走同步批量通道遇到 503 时，同样必须补记 `entry == "continue_with_tool_results_stream_bounded"` 的结构化事件。
#[test]
fn b1797239629080_followup_batch_non_streaming_503_logs_deferred_failover_json() {
    let runtime = tokio::runtime::Runtime::new().expect("create Tokio runtime");
    let _guard = runtime.enter();
    let capture = LogCaptureGuard::enter("followup-batch-nonstream-503");

    let (base_url, server) =
        spawn_mock_http_status_server("503 Service Unavailable", "", "batch sync overloaded");

    let mut primary = make_test_selection("primary-batch-sync", base_url);
    primary.capabilities.supports_streaming = false;
    let manager = ProviderManager::new(primary)
        .with_policy(single_attempt_policy())
        .with_failover(ProviderFailoverChain::new(vec![make_test_selection(
            "backup-batch-sync",
            "http://127.0.0.1:9/v1".to_string(),
        )]));

    let request = make_test_request();
    let mut accumulated = Vec::new();
    let calls = vec![
        make_test_tool_call("call_1", "read_file"),
        make_test_tool_call("call_2", "list_dir"),
    ];
    let results = vec![
        make_test_tool_result("call_1", "read_file"),
        make_test_tool_result("call_2", "list_dir"),
    ];
    let guard = ProviderStreamGuard::without_cancel();
    let _err = manager
        .continue_with_tool_results_stream_bounded(
            &guard,
            &request,
            &[],
            &mut accumulated,
            None,
            &calls,
            &results,
            |_| {},
        )
        .expect_err("mock 503 on non-streaming batch followup must return error");
    server.join().expect("mock server thread finished");

    let events = capture.deferred_failover_events();
    assert_eq!(
        events.len(),
        1,
        "expected exactly 1 deferred failover event for non-streaming batch followup; logs={}",
        capture.read_logs()
    );
    let event = &events[0];
    assert_eq!(
        event["entry"],
        json!("continue_with_tool_results_stream_bounded")
    );
    assert_eq!(event["provider_name"], json!("primary-batch-sync"));
    assert_eq!(event["error_class"], json!("other"));
    assert_eq!(event["failover_candidates_count"], json!(1));
    assert_eq!(event["failover_candidates"], json!(["backup-batch-sync"]));
}

/// B1797239629080 负例：真实入口遇到 HTTP 400（不可换手错误）时，不得输出 deferred failover 事件。
#[test]
fn b1797239629080_decide_stream_400_does_not_log_deferred_failover() {
    let runtime = tokio::runtime::Runtime::new().expect("create Tokio runtime");
    let _guard = runtime.enter();
    let capture = LogCaptureGuard::enter("decide-400");

    let (base_url, server) =
        spawn_mock_http_status_server("400 Bad Request", "", "invalid request payload");

    let primary = make_test_selection("primary-400", base_url);
    let manager = ProviderManager::new(primary)
        .with_policy(single_attempt_policy())
        .with_failover(ProviderFailoverChain::new(vec![make_test_selection(
            "backup-ok",
            "http://127.0.0.1:9/v1".to_string(),
        )]));

    let request = make_test_request();
    let guard = ProviderStreamGuard::without_cancel();
    let _err = manager
        .decide_with_tools_stream_bounded(&guard, &request, &[], |_| {})
        .expect_err("mock 400 must return error");
    server.join().expect("mock server thread finished");

    let lines = capture.read_json_lines();
    assert!(
        lines.iter().any(|entry| {
            entry
                .get("message")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|msg| msg.contains("decision:error"))
        }),
        "diagnostic logging must be active; logs={}",
        capture.read_logs()
    );
    assert!(
        capture.deferred_failover_events().is_empty(),
        "400 Bad Request must NOT emit provider_failover_deferred_stream_entry; logs={}",
        capture.read_logs()
    );
}

/// B1797239629080 负例：attempt 1 真实写完并收到 503（写入可换手 `raw_error`），
/// 随后在重试退避前由钩子触发取消，最终返回取消错误且不得误报 `provider_failover_deferred_stream_entry`。
#[test]
fn b1797239629080_stream_cancellation_after_retryable_attempt_does_not_log_deferred_failover() {
    let runtime = tokio::runtime::Runtime::new().expect("create Tokio runtime");
    let _guard = runtime.enter();
    let capture = LogCaptureGuard::enter("cancel");

    let (base_url, server) = spawn_mock_http_status_server(
        "503 Service Unavailable",
        "",
        "service temporarily unavailable",
    );

    let cancel_token = Arc::new(pony_protocol::budget::CancellationToken::new());
    let cancel_for_observer = Arc::clone(&cancel_token);
    let observed_retry_class = Arc::new(Mutex::new(None::<String>));
    let observed_for_observer = Arc::clone(&observed_retry_class);
    // attempt 1 真正读完 503 并进入重试退避决策后，再触发取消——确保 `raw_error` 是真实 503。
    let _retry_observer = crate::retry::install_retry_observer(Box::new(move |notice| {
        if let Ok(mut slot) = observed_for_observer.lock() {
            *slot = Some(notice.error_class.clone());
        }
        cancel_for_observer.cancel();
    }));

    let primary = make_test_selection("primary-cancel", base_url);
    let backup = make_test_selection("backup-ok", "http://127.0.0.1:9/v1".to_string());
    let manager = ProviderManager::new(primary)
        .with_failover(ProviderFailoverChain::new(vec![backup]));

    let request = make_test_request();
    let _cancel_scope = enter_http_cancellation_scope(Some(Arc::clone(&cancel_token)));
    let cancel_check = || cancel_token.is_cancelled();
    let guard = ProviderStreamGuard::with_cancel_check(&cancel_check);
    let err = manager
        .decide_with_tools_stream_bounded(&guard, &request, &[], |_| {})
        .expect_err("cancelled stream must return error");
    server.join().expect("server thread finished");

    assert_eq!(
        observed_retry_class.lock().unwrap().as_deref(),
        Some("other"),
        "attempt 1 must genuinely receive HTTP 503 before cancellation fires"
    );
    assert!(
        err.starts_with(ProviderStreamGuard::CANCELLED_ERROR_CODE),
        "expected cancellation error, got: {err}"
    );
    let lines = capture.read_json_lines();
    assert!(
        lines.iter().any(|entry| {
            entry
                .get("message")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|msg| msg.contains("decision:error"))
        }),
        "diagnostic logging must be active; logs={}",
        capture.read_logs()
    );
    assert!(
        capture.deferred_failover_events().is_empty(),
        "cancellation must NOT emit provider_failover_deferred_stream_entry; logs={}",
        capture.read_logs()
    );
}

/// B1797239629080 负例：流式响应已发出可见 `ProviderStreamChunk::Text` 后中途断流/失败，
/// 此时流安全永久禁止换手（并非「推迟」），不得日志误报 `provider_failover_deferred_stream_entry`。
#[test]
fn b1797239629080_stream_failure_after_visible_text_does_not_log_deferred_failover() {
    let runtime = tokio::runtime::Runtime::new().expect("create Tokio runtime");
    let _guard = runtime.enter();
    let capture = LogCaptureGuard::enter("visible-text");

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock SSE server");
    let addr = listener.local_addr().expect("mock addr");
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept stream request");
        let mut buf = [0_u8; 4096];
        let _ = stream.read(&mut buf);
        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"partial visible text\"}}]}\n\n";
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 1000\r\nConnection: close\r\n\r\n{sse}"
        );
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.flush();
    });

    let primary = make_test_selection("primary-midstream", format!("http://{addr}/v1"));
    let backup = make_test_selection("backup-ok", "http://127.0.0.1:9/v1".to_string());
    let manager = ProviderManager::new(primary)
        .with_failover(ProviderFailoverChain::new(vec![backup]));

    let request = make_test_request();
    let mut deltas = Vec::new();
    let guard = ProviderStreamGuard::without_cancel();
    let err = manager
        .decide_with_tools_stream_bounded(&guard, &request, &[], |chunk| deltas.push(chunk))
        .expect_err("truncated SSE after visible delta must return error");
    server.join().expect("server thread finished");

    assert!(
        deltas
            .iter()
            .any(|chunk| matches!(chunk, ProviderStreamChunk::Text(text) if text == "partial visible text")),
        "expected visible Text delta before failure, got: {deltas:?} (err={err})"
    );
    let lines = capture.read_json_lines();
    assert!(
        lines.iter().any(|entry| {
            entry
                .get("message")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|msg| msg.contains("decision:error"))
        }),
        "diagnostic logging must be active; logs={}",
        capture.read_logs()
    );
    assert!(
        capture.deferred_failover_events().is_empty(),
        "failure after visible text must NOT emit provider_failover_deferred_stream_entry; logs={}",
        capture.read_logs()
    );
}

/// 换手到备用 provider 时，HTTP 请求体里的 `model` 必须切换为候选自身的 `candidate.model`，
/// 禁止把主 provider 的带前缀/专属模型名（例如 `workbuddy/deepseek-v4.1-flash`）透传给备用 provider。
#[test]
fn failover_decide_with_tools_rewrites_request_model_to_candidate_model() {
    let runtime = tokio::runtime::Runtime::new().expect("create Tokio runtime");
    let _guard = runtime.enter();

    let backup_listener = TcpListener::bind("127.0.0.1:0").expect("bind backup mock server");
    let backup_addr = backup_listener.local_addr().expect("backup addr");
    let seen_model = Arc::new(std::sync::Mutex::new(String::new()));
    let seen_model_thread = Arc::clone(&seen_model);
    let backup_thread = thread::spawn(move || {
        let (mut stream, _) = backup_listener.accept().expect("accept backup request");
        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
        let mut raw = Vec::new();
        let mut buf = [0_u8; 4096];
        loop {
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&raw[..pos]);
                        let content_len = headers
                            .lines()
                            .find_map(|line| {
                                let (k, v) = line.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        if raw.len() >= pos + 4 + content_len {
                            break;
                        }
                    }
                }
                Err(_) => break,
            }
        }
        let body_start = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .map(|pos| pos + 4)
            .unwrap_or(raw.len());
        let parsed: serde_json::Value =
            serde_json::from_slice(&raw[body_start..]).expect("parse backup request json");
        let model = parsed
            .get("model")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();
        *seen_model_thread.lock().expect("lock seen_model") = model.clone();

        let (status, resp_body) = if model == "magpie/deepseek-v3" {
            (
                "200 OK",
                json!({
                    "id": "chatcmpl-remap-ok",
                    "choices": [{
                        "index": 0,
                        "message": {
                            "role": "assistant",
                            "content": "remapped-backup-ok"
                        },
                        "finish_reason": "stop"
                    }],
                    "usage": {
                        "prompt_tokens": 5,
                        "completion_tokens": 3,
                        "total_tokens": 8
                    }
                })
                .to_string(),
            )
        } else {
            (
                "400 Bad Request",
                json!({
                    "error": {
                        "message": format!("magpie knows no model \"{model}\"")
                    }
                })
                .to_string(),
            )
        };
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
            resp_body.len()
        );
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.flush();
    });

    let mut primary_config =
        make_test_selection("ponyllm", "http://127.0.0.1:9/v1".to_string());
    primary_config.model = "workbuddy/deepseek-v4.1-flash".to_string();
    let mut backup_config =
        make_test_selection("magpie", format!("http://{backup_addr}/v1"));
    backup_config.model = "magpie/deepseek-v3".to_string();

    let registry = Arc::new(ProviderCooldownRegistry::new());
    registry.enter(
        &cooldown_key_for(&primary_config),
        ProviderCooldownEntry {
            until_unix_ms: now_unix_ms() + 60_000,
            class: "quota",
            retry_after_s: Some(60),
        },
    );

    let manager = ProviderManager::new(primary_config)
        .with_cooldown_registry(registry)
        .with_failover(ProviderFailoverChain::new(vec![backup_config]));

    let mut request = make_test_request();
    request.model = "workbuddy/deepseek-v4.1-flash".to_string();
    let decision = manager
        .decide_with_tools(&request, &[])
        .expect("failover must succeed when candidate model is remapped");
    backup_thread.join().expect("backup server thread finished");

    assert_eq!(decision.output_text, "remapped-backup-ok");
    assert_eq!(
        *seen_model.lock().expect("lock seen_model"),
        "magpie/deepseek-v3",
        "backup provider must receive its own configured model ID instead of primary model ID"
    );
}

/// 候选 provider 的 `model` 为空或纯空白时，回退保留原 `request.model`，不得发出空字符串。
#[test]
fn failover_decide_with_tools_keeps_request_model_when_candidate_model_is_blank() {
    let runtime = tokio::runtime::Runtime::new().expect("create Tokio runtime");
    let _guard = runtime.enter();

    let backup_listener = TcpListener::bind("127.0.0.1:0").expect("bind backup mock server");
    let backup_addr = backup_listener.local_addr().expect("backup addr");
    let seen_model = Arc::new(std::sync::Mutex::new(String::new()));
    let seen_model_thread = Arc::clone(&seen_model);
    let backup_thread = thread::spawn(move || {
        let (mut stream, _) = backup_listener.accept().expect("accept backup request");
        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
        let mut raw = Vec::new();
        let mut buf = [0_u8; 4096];
        loop {
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&raw[..pos]);
                        let content_len = headers
                            .lines()
                            .find_map(|line| {
                                let (k, v) = line.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        if raw.len() >= pos + 4 + content_len {
                            break;
                        }
                    }
                }
                Err(_) => break,
            }
        }
        let body_start = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .map(|pos| pos + 4)
            .unwrap_or(raw.len());
        let parsed: serde_json::Value =
            serde_json::from_slice(&raw[body_start..]).expect("parse backup request json");
        *seen_model_thread.lock().expect("lock seen_model") = parsed
            .get("model")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();

        let body = json!({
            "id": "chatcmpl-blank-model-fallback",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "kept-original-model"
                },
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 5,
                "completion_tokens": 3,
                "total_tokens": 8
            }
        })
        .to_string();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.flush();
    });

    let primary_config = make_test_selection("primary-rl", "http://127.0.0.1:9/v1".to_string());
    let mut backup_config =
        make_test_selection("backup-blank-model", format!("http://{backup_addr}/v1"));
    backup_config.model = "   ".to_string();

    let registry = Arc::new(ProviderCooldownRegistry::new());
    registry.enter(
        &cooldown_key_for(&primary_config),
        ProviderCooldownEntry {
            until_unix_ms: now_unix_ms() + 60_000,
            class: "rate_limited",
            retry_after_s: Some(60),
        },
    );

    let manager = ProviderManager::new(primary_config)
        .with_cooldown_registry(registry)
        .with_failover(ProviderFailoverChain::new(vec![backup_config]));

    let mut request = make_test_request();
    request.model = "shared-model".to_string();
    let decision = manager
        .decide_with_tools(&request, &[])
        .expect("failover must keep original request.model when candidate.model is blank");
    backup_thread.join().expect("backup server thread finished");

    assert_eq!(decision.output_text, "kept-original-model");
    assert_eq!(decision.served_model.as_deref(), Some("shared-model"));
    assert_eq!(
        *seen_model.lock().expect("lock seen_model"),
        "shared-model",
        "blank candidate model must not overwrite request.model with empty string"
    );
}

#[test]
fn failover_pins_session_to_backup_model_and_prevents_mid_session_ping_pong() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // 1) Primary server: should NOT be called on Turn 2 even after primary cooldown is cleared!
    let primary_hits = Arc::new(AtomicUsize::new(0));
    let primary_hits_srv = Arc::clone(&primary_hits);
    let primary_listener = TcpListener::bind("127.0.0.1:0").expect("bind primary mock");
    let primary_addr = primary_listener.local_addr().expect("primary addr");
    primary_listener
        .set_nonblocking(true)
        .expect("set primary nonblocking");
    let primary_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let primary_stop_srv = Arc::clone(&primary_stop);
    let primary_thread = std::thread::spawn(move || {
        while !primary_stop_srv.load(Ordering::Relaxed) {
            if let Ok((mut stream, _)) = primary_listener.accept() {
                primary_hits_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let body = r#"{"choices":[{"message":{"role":"assistant","content":"from-primary"}}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            } else {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    });

    // 2) Backup server: handles Turn 1 (failover) AND Turn 2 (sticky hit without touching primary)
    let backup_hits = Arc::new(AtomicUsize::new(0));
    let backup_hits_srv = Arc::clone(&backup_hits);
    let backup_listener = TcpListener::bind("127.0.0.1:0").expect("bind backup mock");
    let backup_addr = backup_listener.local_addr().expect("backup addr");
    let backup_thread = std::thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = backup_listener.accept().expect("accept backup");
            backup_hits_srv.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let body = r#"{"choices":[{"message":{"role":"assistant","content":"from-backup-sticky"}}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let mut primary_config = make_test_selection("ponyllm", format!("http://{primary_addr}/v1"));
    primary_config.model = "deepseek-free".to_string();
    let mut backup_config = make_test_selection("ponyllm", format!("http://{backup_addr}/v1"));
    backup_config.model = "workbuddy/deepseek-v4.1-flash".to_string();

    let registry = Arc::new(ProviderCooldownRegistry::new());
    registry.enter(
        &cooldown_key_for(&primary_config),
        ProviderCooldownEntry {
            until_unix_ms: now_unix_ms() + 60_000,
            class: "rate_limited",
            retry_after_s: Some(60),
        },
    );

    let manager = ProviderManager::new(primary_config.clone())
        .with_cooldown_registry(Arc::clone(&registry))
        .with_failover(ProviderFailoverChain::new(vec![backup_config.clone()]));

    let mut request = make_test_request();
    request.model = "deepseek-free".to_string();
    request.observation.prompt_cache_key = Some("pony:sess-sticky-001".to_string());

    // Turn 1: primary in cooldown -> fails over to backup and pins session
    let turn1 = manager
        .decide_with_tools(&request, &[])
        .expect("turn 1 should fail over to backup");
    assert_eq!(
        turn1.served_model.as_deref(),
        Some("workbuddy/deepseek-v4.1-flash")
    );
    assert_eq!(primary_hits.load(Ordering::SeqCst), 0);
    assert_eq!(backup_hits.load(Ordering::SeqCst), 1);

    // Simulate primary cooldown expiring 61s later: Turn 2 MUST stay pinned to backup (no ping-pong!)
    registry.clear(&cooldown_key_for(&primary_config));
    let turn2 = manager
        .decide_with_tools(&request, &[])
        .expect("turn 2 should stay pinned to backup");
    assert_eq!(
        turn2.served_model.as_deref(),
        Some("workbuddy/deepseek-v4.1-flash")
    );
    assert_eq!(
        primary_hits.load(Ordering::SeqCst),
        0,
        "primary must not be ping-ponged back while session is pinned to warm backup"
    );
    assert_eq!(backup_hits.load(Ordering::SeqCst), 2);

    // Explicit user model switch (different primary model) immediately bypasses old session pin
    let mut switched_primary = primary_config.clone();
    switched_primary.model = "deepseek-pro".to_string();
    assert!(
        registry
            .pinned_session_failover(
                "pony:sess-sticky-001",
                &switched_primary,
                Some(&ProviderFailoverChain::new(vec![backup_config.clone()]))
            )
            .is_none(),
        "explicit primary switch must invalidate old failover pin"
    );

    // Different session (different prompt_cache_key) is unaffected and still uses primary
    assert!(
        registry
            .pinned_session_failover(
                "pony:sess-other-002",
                &primary_config,
                Some(&ProviderFailoverChain::new(vec![backup_config]))
            )
            .is_none()
    );

    primary_stop.store(true, Ordering::Relaxed);
    primary_thread.join().expect("join primary mock");
    backup_thread.join().expect("join backup mock");
}

#[test]
fn session_failover_pin_respects_ttl_cooldown_and_clear_all() {
    let primary = make_test_selection("ponyllm", "https://llm.ponyjob.top/v1".to_string());
    let mut backup = make_test_selection("ponyllm", "https://backup.ponyjob.top/v1".to_string());
    backup.model = "workbuddy/deepseek-v4.1-flash".to_string();
    let chain = ProviderFailoverChain::new(vec![backup.clone()]);

    let registry = ProviderCooldownRegistry::new();
    // 0ms TTL expires immediately
    registry.pin_session_failover_with_ttl("pony:s1", &primary, &backup, 0);
    assert!(registry
        .pinned_session_failover("pony:s1", &primary, Some(&chain))
        .is_none());

    // Active pin returns backup, unless backup itself enters cooldown
    registry.pin_session_failover("pony:s1", &primary, &backup);
    assert_eq!(
        registry
            .pinned_session_failover("pony:s1", &primary, Some(&chain))
            .map(|s| s.model),
        Some("workbuddy/deepseek-v4.1-flash".to_string())
    );
    registry.enter(
        &cooldown_key_for(&backup),
        ProviderCooldownEntry {
            until_unix_ms: now_unix_ms() + 60_000,
            class: "rate_limited",
            retry_after_s: Some(60),
        },
    );
    assert!(registry
        .pinned_session_failover("pony:s1", &primary, Some(&chain))
        .is_none());

    // clear_all resets both cooldowns and session pins
    registry.clear_all();
    assert!(registry
        .pinned_session_failover("pony:s1", &primary, Some(&chain))
        .is_none());
}

#[test]
fn sticky_sync_backup_failure_falls_back_to_primary_or_surfaces_errors() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // Case A: Pinned backup returns 503 -> unpins and falls back to healthy primary.
    let primary_hits = Arc::new(AtomicUsize::new(0));
    let primary_hits_srv = Arc::clone(&primary_hits);
    let primary_listener = TcpListener::bind("127.0.0.1:0").expect("bind primary");
    let primary_addr = primary_listener.local_addr().expect("primary addr");
    let primary_thread = thread::spawn(move || {
        let (mut stream, _) = primary_listener.accept().expect("accept primary");
        primary_hits_srv.fetch_add(1, Ordering::SeqCst);
        let mut buf = [0u8; 4096];
        let _ = stream.read(&mut buf);
        let body = r#"{"choices":[{"message":{"role":"assistant","content":"recovered-by-primary"}}]}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = stream.write_all(resp.as_bytes());
    });

    // Backup returns 503 for 1st test, then 400 for 2nd test, then 503 for 3rd test.
    let backup_listener = TcpListener::bind("127.0.0.1:0").expect("bind backup");
    let backup_addr = backup_listener.local_addr().expect("backup addr");
    let backup_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let backup_stop_srv = Arc::clone(&backup_stop);
    let backup_mode = Arc::new(AtomicUsize::new(503));
    let backup_mode_srv = Arc::clone(&backup_mode);
    backup_listener
        .set_nonblocking(true)
        .expect("backup nonblocking");
    let backup_thread = thread::spawn(move || {
        while !backup_stop_srv.load(Ordering::Relaxed) {
            if let Ok((mut stream, _)) = backup_listener.accept() {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let code = backup_mode_srv.load(Ordering::SeqCst);
                let (status, body) = if code == 400 {
                    ("400 Bad Request", r#"{"error":{"message":"invalid param"}}"#)
                } else {
                    ("503 Service Unavailable", r#"{"error":{"message":"backup overloaded"}}"#)
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            } else {
                thread::sleep(Duration::from_millis(5));
            }
        }
    });

    let mut primary_config = make_test_selection("ponyllm", format!("http://{primary_addr}/v1"));
    primary_config.model = "deepseek-free".to_string();
    let mut backup_config = make_test_selection("ponyllm", format!("http://{backup_addr}/v1"));
    backup_config.model = "workbuddy/deepseek-v4.1-flash".to_string();
    let chain = ProviderFailoverChain::new(vec![backup_config.clone()]);

    let registry = Arc::new(ProviderCooldownRegistry::new());
    registry.pin_session_failover("pony:sess-fallback", &primary_config, &backup_config);

    let manager = ProviderManager::new(primary_config.clone())
        .with_policy(single_attempt_policy())
        .with_cooldown_registry(Arc::clone(&registry))
        .with_failover(chain.clone());

    let mut request = make_test_request();
    request.model = "deepseek-free".to_string();
    request.observation.prompt_cache_key = Some("pony:sess-fallback".to_string());

    let decision = manager
        .decide_with_tools(&request, &[])
        .expect("503 on pinned backup must fall back to healthy primary");
    assert_eq!(decision.output_text, "recovered-by-primary");
    assert_eq!(primary_hits.load(Ordering::SeqCst), 1);
    assert!(
        registry
            .pinned_session_failover("pony:sess-fallback", &primary_config, Some(&chain))
            .is_none(),
        "failed backup pin must be cleared"
    );
    primary_thread.join().expect("join primary");

    // Case B: Pinned backup returns non-eligible 400 -> unpins and returns 400 directly (no primary hit).
    backup_mode.store(400, Ordering::SeqCst);
    registry.pin_session_failover("pony:sess-fallback", &primary_config, &backup_config);
    let err_400 = manager
        .decide_with_tools(&request, &[])
        .expect_err("400 on pinned backup must return directly");
    assert!(
        err_400.contains("400") || err_400.contains("invalid param"),
        "unexpected 400 err: {err_400}"
    );
    assert!(
        registry
            .pinned_session_failover("pony:sess-fallback", &primary_config, Some(&chain))
            .is_none()
    );

    // Case C: Pinned backup returns 503 AND primary is in cooldown (hops == 0) -> surfaces sticky_backup_error=.
    backup_mode.store(503, Ordering::SeqCst);
    registry.pin_session_failover("pony:sess-fallback", &primary_config, &backup_config);
    registry.enter(
        &cooldown_key_for(&primary_config),
        ProviderCooldownEntry {
            until_unix_ms: now_unix_ms() + 60_000,
            class: "rate_limited",
            retry_after_s: Some(60),
        },
    );
    let err_both = manager
        .decide_with_tools(&request, &[])
        .expect_err("both backup and primary unavailable must error");
    assert!(
        err_both.contains("sticky_backup_error="),
        "expected sticky_backup_error context when hops == 0, got: {err_both}"
    );

    backup_stop.store(true, Ordering::Relaxed);
    backup_thread.join().expect("join backup");
}

#[test]
fn sticky_stream_and_tool_followup_stay_on_pinned_backup_and_preserve_pin_on_cancel() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let runtime = tokio::runtime::Runtime::new().expect("create Tokio runtime");
    let _guard = runtime.enter();

    // Primary mock: must receive 0 hits across sticky stream decide + sync followup + stream followup
    let primary_hits = Arc::new(AtomicUsize::new(0));
    let primary_hits_srv = Arc::clone(&primary_hits);
    let primary_listener = TcpListener::bind("127.0.0.1:0").expect("bind primary");
    let primary_addr = primary_listener.local_addr().expect("primary addr");
    primary_listener
        .set_nonblocking(true)
        .expect("primary nonblocking");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_p = Arc::clone(&stop);
    let primary_thread = thread::spawn(move || {
        while !stop_p.load(Ordering::Relaxed) {
            if let Ok((mut stream, _)) = primary_listener.accept() {
                primary_hits_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let body = r#"{"choices":[{"message":{"role":"assistant","content":"from-primary"}}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            } else {
                thread::sleep(Duration::from_millis(5));
            }
        }
    });

    // Backup mock: serves SSE for stream requests and JSON for sync requests
    let backup_hits = Arc::new(AtomicUsize::new(0));
    let backup_hits_srv = Arc::clone(&backup_hits);
    let backup_listener = TcpListener::bind("127.0.0.1:0").expect("bind backup");
    let backup_addr = backup_listener.local_addr().expect("backup addr");
    backup_listener
        .set_nonblocking(true)
        .expect("backup nonblocking");
    let delay_for_cancel = Arc::new(AtomicBool::new(false));
    let delay_for_cancel_srv = Arc::clone(&delay_for_cancel);
    let stop_b = Arc::clone(&stop);
    let backup_thread = thread::spawn(move || {
        while !stop_b.load(Ordering::Relaxed) {
            if let Ok((mut stream, _)) = backup_listener.accept() {
                backup_hits_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                if delay_for_cancel_srv.load(Ordering::SeqCst) {
                    let hdr = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
                    let _ = stream.write_all(hdr.as_bytes());
                    let _ = stream.flush();
                    thread::sleep(Duration::from_millis(120));
                    continue;
                }
                let req_text = String::from_utf8_lossy(&buf[..n]);
                if req_text.contains("\"stream\":true") {
                    let sse = concat!(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"backup-sse\"}}]}\n\n",
                        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: [DONE]\n\n"
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else {
                    let body = r#"{"choices":[{"message":{"role":"assistant","content":"backup-sync-followup"}}]}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
            } else {
                thread::sleep(Duration::from_millis(5));
            }
        }
    });

    let mut primary_config = make_test_selection("ponyllm", format!("http://{primary_addr}/v1"));
    primary_config.model = "deepseek-free".to_string();
    let mut backup_config = make_test_selection("ponyllm", format!("http://{backup_addr}/v1"));
    backup_config.model = "workbuddy/deepseek-v4.1-flash".to_string();
    let chain = ProviderFailoverChain::new(vec![backup_config.clone()]);

    let registry = Arc::new(ProviderCooldownRegistry::new());
    registry.pin_session_failover("pony:sess-stream-tool", &primary_config, &backup_config);

    let manager = ProviderManager::new(primary_config.clone())
        .with_policy(single_attempt_policy())
        .with_cooldown_registry(Arc::clone(&registry))
        .with_failover(chain.clone());

    let mut request = make_test_request();
    request.model = "deepseek-free".to_string();
    request.observation.prompt_cache_key = Some("pony:sess-stream-tool".to_string());

    // 1) Streaming decide stays on pinned backup
    let guard = ProviderStreamGuard::without_cancel();
    let dec = manager
        .decide_with_tools_stream_bounded(&guard, &request, &[], |_| {})
        .expect("sticky stream decide should succeed on backup");
    assert_eq!(dec.output_text, "backup-sse");
    assert_eq!(dec.served_model.as_deref(), Some("workbuddy/deepseek-v4.1-flash"));

    // 2) Sync tool followup stays on pinned backup
    let tool_call = make_test_tool_call("call_sticky_1", "read_file");
    let tool_result = make_test_tool_result("call_sticky_1", "read_file");
    let mut acc_sync = Vec::new();
    let resp_sync = manager
        .continue_with_tool_result(&request, &[], &mut acc_sync, None, &tool_call, &tool_result)
        .expect("sticky sync followup should succeed on backup");
    assert_eq!(resp_sync.output_text, "backup-sync-followup");

    // 3) Streaming tool followup stays on pinned backup
    let mut acc_stream = Vec::new();
    let resp_stream = manager
        .continue_with_tool_result_stream_bounded(
            &guard,
            &request,
            &[],
            &mut acc_stream,
            None,
            &tool_call,
            &tool_result,
            |_| {},
        )
        .expect("sticky stream followup should succeed on backup");
    assert_eq!(resp_stream.output_text, "backup-sse");

    assert_eq!(primary_hits.load(Ordering::SeqCst), 0, "primary must never be hit while pinned");
    assert_eq!(backup_hits.load(Ordering::SeqCst), 3, "all 3 calls must hit pinned backup");

    // 4) Cancelled stream must NOT clear the session pin
    delay_for_cancel.store(true, Ordering::SeqCst);
    let is_cancelled = || true;
    let cancel_guard = ProviderStreamGuard::new(
        Duration::from_secs(5),
        Duration::from_millis(10),
        Some(&is_cancelled),
    );
    let cancel_err = manager
        .decide_with_tools_stream_bounded(&cancel_guard, &request, &[], |_| {})
        .expect_err("cancelled stream must error");
    assert!(
        cancel_err.starts_with(ProviderStreamGuard::CANCELLED_ERROR_CODE),
        "expected cancelled error, got: {cancel_err}"
    );
    assert!(
        registry
            .pinned_session_failover("pony:sess-stream-tool", &primary_config, Some(&chain))
            .is_some(),
        "user cancellation must preserve session failover pin"
    );

    stop.store(true, Ordering::Relaxed);
    primary_thread.join().expect("join primary");
    backup_thread.join().expect("join backup");
}

#[test]
fn session_failover_pin_evicts_on_chain_reconfig_capacity_and_global_reset() {
    let primary = make_test_selection("ponyllm", "https://llm.ponyjob.top/v1".to_string());
    let mut backup_a = make_test_selection("ponyllm", "https://backup-a.ponyjob.top/v1".to_string());
    backup_a.model = "backup-a".to_string();
    let mut backup_b = make_test_selection("ponyllm", "https://backup-b.ponyjob.top/v1".to_string());
    backup_b.model = "backup-b".to_string();

    let registry = ProviderCooldownRegistry::new();
    registry.pin_session_failover("pony:reconfig", &primary, &backup_a);

    // Removing candidate from chain or passing None evicts the stale pin
    assert!(registry
        .pinned_session_failover("pony:reconfig", &primary, None)
        .is_none());
    // Re-adding backup_a to chain should NOT resurrect the evicted pin
    let chain_a = ProviderFailoverChain::new(vec![backup_a.clone()]);
    assert!(registry
        .pinned_session_failover("pony:reconfig", &primary, Some(&chain_a))
        .is_none());

    // Chain reconfiguration to a different backup also evicts
    registry.pin_session_failover("pony:reconfig2", &primary, &backup_a);
    let chain_b = ProviderFailoverChain::new(vec![backup_b]);
    assert!(registry
        .pinned_session_failover("pony:reconfig2", &primary, Some(&chain_b))
        .is_none());

    // Capacity eviction: inserting 520 distinct sessions bounds map size
    for i in 0..520 {
        registry.pin_session_failover(&format!("pony:cap-{i}"), &primary, &backup_a);
    }
    let still_present = (0..520)
        .filter(|i| {
            registry
                .pinned_session_failover(&format!("pony:cap-{i}"), &primary, Some(&chain_a))
                .is_some()
        })
        .count();
    assert!(
        still_present <= 512,
        "session affinity map must enforce capacity cap (got {still_present})"
    );
    assert!(
        registry
            .pinned_session_failover("pony:cap-519", &primary, Some(&chain_a))
            .is_some(),
        "newest session pin must be retained"
    );

    // reset_global_cooldowns clears global session pins too
    ProviderCooldownRegistry::global().pin_session_failover("pony:global-reset-test", &primary, &backup_a);
    assert!(ProviderCooldownRegistry::global()
        .pinned_session_failover("pony:global-reset-test", &primary, Some(&chain_a))
        .is_some());
    reset_global_cooldowns();
    assert!(ProviderCooldownRegistry::global()
        .pinned_session_failover("pony:global-reset-test", &primary, Some(&chain_a))
        .is_none());
}
