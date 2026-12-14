//! 跨 provider 换手与流式推迟换手回归测试（B1797239629080；从 `provider/tests.rs` 外移，守住单文件规模棘轮）。

use super::*;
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

    // 备用 provider 的本地 mock HTTP 服务：返回一条有效 OpenAI chat completion。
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
        stream
            .write_all(response.as_bytes())
            .expect("write backup response");
        stream.flush().expect("flush backup response");
    });

    // 主 provider 指向一个绝不应被触达的回环端口（冷却短路必须 0 次 HTTP）。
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

    let request = ProviderRequest {
        model: "demo-model".to_string(),
        input: vec![ProviderMessage::user("ping")],
        images: Vec::new(),
        native_messages: Vec::new(),
        observation: ProviderRequestObservation::default(),
        temperature: 0.0,
        max_output_tokens: 128,
    };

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

/// B1797239629080：流式入口推迟换手的结构化日志仅在「已配置候选链 + failover_eligible 错误」
/// 时产出，并包含 `entry`、`provider_id`、`error_class` 与候选计数/列表。
#[test]
fn b1797239629080_deferred_stream_failover_log_helper_formats_cleanly() {
    let rate_limited_cooldown = crate::retry::append_cooldown_marker(
        "provider primary 处于限流冷却中（rate_limited），预计 60s 后恢复；本次未发起请求；retry_after=60",
        crate::retry::CooldownMarkerSource::ShortCircuit,
    );

    // 未配置换手链 ⇒ 不产出推迟日志。
    let without_chain = ProviderManager::new(make_test_selection(
        "primary",
        "https://primary.example.test/v1".to_string(),
    ));
    assert!(
        without_chain
            .format_deferred_stream_failover_log(
                "decide_with_tools_stream_bounded",
                &rate_limited_cooldown
            )
            .is_none(),
        "no failover chain configured => no deferred log"
    );

    let with_chain = ProviderManager::new(make_test_selection(
        "primary",
        "https://primary.example.test/v1".to_string(),
    ))
    .with_failover(ProviderFailoverChain::new(vec![
        make_test_selection("backup-a", "https://backup-a.example.test/v1".to_string()),
        make_test_selection("backup-b", "https://backup-b.example.test/v1".to_string()),
    ]));

    // 非换手类错误（400 / 500）⇒ 不产出推迟日志。
    assert!(
        with_chain
            .format_deferred_stream_failover_log(
                "decide_with_tools_stream_bounded",
                "provider 返回错误状态：400 Bad Request"
            )
            .is_none()
    );
    assert!(
        with_chain
            .format_deferred_stream_failover_log(
                "continue_with_tool_result_stream_bounded",
                "provider 返回错误状态：500 Internal Server Error"
            )
            .is_none()
    );

    // 可换手错误（rate_limited 冷却短路）⇒ 产出结构化日志行。
    let line = with_chain
        .format_deferred_stream_failover_log(
            "decide_with_tools_stream_bounded",
            &rate_limited_cooldown,
        )
        .expect("eligible error with failover chain must produce structured log");
    assert!(line.starts_with("provider_failover_deferred_stream_entry "));
    assert!(line.contains("entry=decide_with_tools_stream_bounded"));
    assert!(line.contains("provider_id=primary"));
    assert!(line.contains("error_class=rate_limited"));
    assert!(line.contains("failover_candidates_count=2"));
    assert!(line.contains("failover_candidates=backup-a,backup-b"));

    // 流式 followup 入口同样可格式化。
    let followup_line = with_chain
        .format_deferred_stream_failover_log(
            "dispatch_followup_stream_bounded",
            "调用 provider 失败：operation timed out after 45000ms",
        )
        .expect("timeout error with failover chain must produce structured log");
    assert!(followup_line.contains("entry=dispatch_followup_stream_bounded"));
    assert!(followup_line.contains("error_class=timeout"));
}

/// B1797239629080：attempt 1 失败（如 503）后用户取消流式请求时，
/// 不得把陈旧的 `raw_error` 喂给 `provider_failover_deferred_stream_entry` 误报推迟换手。
#[test]
fn b1797239629080_stream_cancellation_after_retryable_attempt_does_not_log_deferred_failover() {
    let runtime = tokio::runtime::Runtime::new().expect("create Tokio runtime");
    let _guard = runtime.enter();
    let capture = LogCaptureGuard::enter("cancel");

    let cancel_token = Arc::new(pony_protocol::budget::CancellationToken::new());
    let cancel_for_server = Arc::clone(&cancel_token);
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
    let addr = listener.local_addr().expect("mock addr");
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept attempt 1");
        let mut buf = [0_u8; 4096];
        let _ = stream.read(&mut buf);
        // 触发 attempt 1 可重试 503（会写入 raw_error），同时置位取消标志使退避立即终止。
        cancel_for_server.cancel();
        let body = "service temporarily unavailable";
        let response = format!(
            "HTTP/1.1 503 Service Unavailable\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream
            .write_all(response.as_bytes())
            .expect("write 503 response");
        stream.flush().expect("flush 503 response");
    });

    let primary = make_test_selection("primary-cancel", format!("http://{addr}/v1"));
    let backup = make_test_selection("backup-ok", "http://127.0.0.1:9/v1".to_string());
    let manager = ProviderManager::new(primary)
        .with_failover(ProviderFailoverChain::new(vec![backup]));

    let request = ProviderRequest {
        model: "demo-model".to_string(),
        input: vec![ProviderMessage::user("ping")],
        images: Vec::new(),
        native_messages: Vec::new(),
        observation: ProviderRequestObservation::default(),
        temperature: 0.0,
        max_output_tokens: 128,
    };

    let _cancel_scope = enter_http_cancellation_scope(Some(Arc::clone(&cancel_token)));
    let cancel_check = || cancel_token.is_cancelled();
    let guard = ProviderStreamGuard::with_cancel_check(&cancel_check);
    let err = manager
        .decide_with_tools_stream_bounded(&guard, &request, &[], |_| {})
        .expect_err("cancelled stream must return error");
    server.join().expect("server thread finished");

    assert!(
        err.starts_with(ProviderStreamGuard::CANCELLED_ERROR_CODE),
        "expected cancellation error, got: {err}"
    );
    let logs = capture.read_logs();
    assert!(
        logs.contains("decision:error"),
        "diagnostic logging must be active; logs={logs}"
    );
    assert!(
        !logs.contains("provider_failover_deferred_stream_entry"),
        "cancellation must NOT emit provider_failover_deferred_stream_entry; logs={logs}"
    );
}

/// B1797239629080：流式响应已发出可见 `ProviderStreamChunk::Text` 后中途断流/失败，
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
        // 发送一条可见 Text delta 后声明更大的 Content-Length 并直接 EOF 断流，触发流式读体失败。
        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"partial visible text\"}}]}\n\n";
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 1000\r\nConnection: close\r\n\r\n{sse}"
        );
        stream
            .write_all(response.as_bytes())
            .expect("write partial SSE");
        stream.flush().expect("flush partial SSE");
    });

    let primary = make_test_selection("primary-midstream", format!("http://{addr}/v1"));
    let backup = make_test_selection("backup-ok", "http://127.0.0.1:9/v1".to_string());
    let manager = ProviderManager::new(primary)
        .with_failover(ProviderFailoverChain::new(vec![backup]));

    let request = ProviderRequest {
        model: "demo-model".to_string(),
        input: vec![ProviderMessage::user("ping")],
        images: Vec::new(),
        native_messages: Vec::new(),
        observation: ProviderRequestObservation::default(),
        temperature: 0.0,
        max_output_tokens: 128,
    };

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
    let logs = capture.read_logs();
    assert!(
        logs.contains("decision:error"),
        "diagnostic logging must be active; logs={logs}"
    );
    assert!(
        !logs.contains("provider_failover_deferred_stream_entry"),
        "failure after visible text must NOT emit provider_failover_deferred_stream_entry; logs={logs}"
    );
}
