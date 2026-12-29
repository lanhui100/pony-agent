use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pony_tools::mcp::{StreamableHttpConfig, StreamableHttpMcpClient};
use pony_tools::outcome::{ToolOutcomeEnvelope, ToolOutcomeStatus};
use pony_tools::scoped_registry::{
    InMemoryToolCatalog, ScopedToolEntry, ScopedToolRegistry, ToolConcurrencyMode, ToolScopePolicy,
};
use serde_json::{json, Value};
use url::Url;

fn run_async<F: std::future::Future<Output = ()>>(fut: F) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");
    rt.block_on(fut);
}

fn extract_header(req: &str, name: &str) -> Option<String> {
    for line in req.lines().skip(1) {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case(name) {
                return Some(v.trim().to_string());
            }
        }
    }
    None
}

#[expect(clippy::type_complexity, reason = "explicit nested type preserves test/internal callback or tuple clarity")]
fn serve_mock_mcp_requests(
    listener: TcpListener,
    rec_clone: Arc<Mutex<Vec<(String, Option<String>)>>>,
) {
        // Expect 5 requests: initialize, notifications/initialized, tools/list, tools/call (SSE), DELETE
        for _ in 0..5 {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).expect("read");
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let first_line = req.lines().next().unwrap_or("").to_string();
            let method_http = first_line.split_whitespace().next().unwrap_or("").to_string();

            let session_hdr = extract_header(&req, "mcp-session-id");
            let auth_hdr = extract_header(&req, "authorization");
            assert_eq!(auth_hdr.as_deref(), Some("Bearer mcp-secret-123"));
            rec_clone
                .lock()
                .expect("lock")
                .push((method_http.clone(), session_hdr.clone()));

            if method_http == "DELETE" {
                let resp = "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                stream.write_all(resp.as_bytes()).expect("write delete");
                continue;
            }

            let body_str = req.split("\r\n\r\n").nth(1).unwrap_or("{}");
            let parsed: Value = serde_json::from_str(body_str).unwrap_or_else(|_| json!({}));
            let rpc_method = parsed.get("method").and_then(Value::as_str).unwrap_or("");
            let rpc_id = parsed.get("id").and_then(Value::as_u64);

            match rpc_method {
                "initialize" => {
                    let body = json!({
                        "jsonrpc": "2.0",
                        "id": rpc_id,
                        "result": {
                            "protocolVersion": "2025-03-26",
                            "serverInfo": { "name": "mock-mcp", "version": "1.0" }
                        }
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: sess-42\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    stream.write_all(resp.as_bytes()).expect("write init");
                }
                "notifications/initialized" => {
                    let resp = "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    stream.write_all(resp.as_bytes()).expect("write notif");
                }
                "tools/list" => {
                    let body = json!({
                        "jsonrpc": "2.0",
                        "id": rpc_id,
                        "result": {
                            "tools": [{
                                "name": "crm_lookup",
                                "description": "Look up CRM customer",
                                "inputSchema": {"type": "object"},
                                "annotations": {"readOnlyHint": true}
                            }]
                        }
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    stream.write_all(resp.as_bytes()).expect("write list");
                }
                "tools/call" => {
                    // Respond with text/event-stream containing an unrelated progress notification + matching result
                    let sse = format!(
                        "event: message\ndata: {{\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{{\"pct\":50}}}}\n\nevent: message\ndata: {{\"jsonrpc\":\"2.0\",\"id\":{},\"result\":{{\"content\":[{{\"type\":\"text\",\"text\":\"customer=acme\"}}]}}}}\n\n",
                        rpc_id.unwrap_or(0)
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    );
                    stream.write_all(resp.as_bytes()).expect("write sse");
                }
                other => panic!("unexpected rpc method: {other}"),
            }
        }
}

#[test]
fn streamable_http_mcp_client_end_to_end_json_and_sse_and_session_lifecycle() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local_addr");
    let recorded_headers = Arc::new(Mutex::new(Vec::<(String, Option<String>)>::new()));
    let rec_clone = Arc::clone(&recorded_headers);

    let server_thread = std::thread::spawn(move || serve_mock_mcp_requests(listener, rec_clone));

    run_async(async move {
        let url = Url::parse(&format!("http://{addr}/mcp")).expect("url");
        let cfg = StreamableHttpConfig::new(url)
            .expect("config")
            .with_timeout_ms(5_000)
            .with_header("Authorization", "Bearer mcp-secret-123")
            .expect("header");

        // Debug must redact header values
        let dbg = format!("{cfg:?}");
        assert!(
            !dbg.contains("mcp-secret-123"),
            "Debug must redact secret header value: {dbg}"
        );

        let client = StreamableHttpMcpClient::new(cfg).expect("client");
        let init = client
            .initialize("pony-test", "0.1")
            .await
            .expect("initialize");
        assert_eq!(init["serverInfo"]["name"], json!("mock-mcp"));
        assert_eq!(client.session_id().await.as_deref(), Some("sess-42"));

        let tools = client.list_tools().await.expect("list_tools");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "crm_lookup");
        assert_eq!(tools[0].read_only_hint, Some(true));

        let call_res = client
            .call_tool("crm_lookup", json!({"id": "acme"}))
            .await
            .expect("call_tool via SSE");
        assert_eq!(call_res["content"][0]["text"], json!("customer=acme"));

        client.close_session().await.expect("close_session");
        assert_eq!(client.session_id().await, None);
    });

    server_thread.join().expect("server thread");
    let log = recorded_headers.lock().expect("lock").clone();
    assert_eq!(log.len(), 5);
    assert_eq!(log[0].1, None);
    assert_eq!(log[2].1.as_deref(), Some("sess-42"));
    assert_eq!(log[3].1.as_deref(), Some("sess-42"));
    assert_eq!(log[4].0, "DELETE");
    assert_eq!(log[4].1.as_deref(), Some("sess-42"));
}

#[test]
fn streamable_http_config_rejects_forbidden_headers_and_crlf() {
    let url = Url::parse("http://127.0.0.1:9999/mcp").expect("url");
    assert!(StreamableHttpConfig::new(url.clone())
        .expect("cfg")
        .with_header("Host", "evil.com")
        .is_err());
    assert!(StreamableHttpConfig::new(url.clone())
        .expect("cfg")
        .with_header("content-length", "0")
        .is_err());
    assert!(StreamableHttpConfig::new(url)
        .expect("cfg")
        .with_header("X-Test", "bad\r\nInjected: 1")
        .is_err());
}

#[test]
fn four_channel_tool_outcome_isolates_model_content_from_ui_and_state() {
    let outcome = ToolOutcomeEnvelope::text("chart_gen", "Revenue up 12%")
        .with_ui_artifact(json!({"type": "bar_chart", "points": [1, 2, 3]}))
        .with_state_patch(json!({"lastChartId": "c-9"}));

    assert_eq!(outcome.telemetry.artifact_count, 1);
    assert!(outcome.telemetry.has_state_patch);
    assert_eq!(outcome.telemetry.model_bytes, "\"Revenue up 12%\"".len());

    let legacy = outcome.into_legacy_result();
    assert_eq!(legacy.status, "ok");
    assert_eq!(legacy.output, "Revenue up 12%");
    assert!(!legacy.output.contains("bar_chart"));
    assert!(!legacy.output.contains("lastChartId"));
}

#[test]
fn scoped_tool_registry_enforces_tenant_isolation_and_rw_concurrency_barrier() {
    let mut catalog = InMemoryToolCatalog::new();
    catalog
        .register(ScopedToolEntry {
            name: "read_a".to_string(),
            description: "Read A".to_string(),
            input_schema: json!({}),
            concurrency_mode: ToolConcurrencyMode::ConcurrentRead,
        })
        .register(ScopedToolEntry {
            name: "write_x".to_string(),
            description: "Write X".to_string(),
            input_schema: json!({}),
            concurrency_mode: ToolConcurrencyMode::ExclusiveWrite,
        });
    let base: Arc<dyn pony_tools::scoped_registry::ToolCatalog> = Arc::new(catalog);

    // Tenant A: allowlist only read_a
    let mut allow_a = BTreeSet::new();
    allow_a.insert("read_a".to_string());
    let reg_a = ScopedToolRegistry::new(
        Arc::clone(&base),
        ToolScopePolicy {
            allowlist: Some(allow_a),
            denylist: BTreeSet::new(),
            tenant_id: Some("tenant-a".to_string()),
            session_id: Some("sess-a".to_string()),
        },
    );
    assert_eq!(reg_a.visible_tools().len(), 1);
    assert_eq!(reg_a.visible_tools()[0].name, "read_a");

    // Tenant B: allow all, verify parallel reads & exclusive write barrier
    let reg_b = ScopedToolRegistry::new(
        Arc::clone(&base),
        ToolScopePolicy {
            allowlist: None,
            denylist: BTreeSet::new(),
            tenant_id: Some("tenant-b".to_string()),
            session_id: Some("sess-b".to_string()),
        },
    );

    run_async(async move {
        // Unauthorized call on tenant A returns Error without executing
        let denied = reg_a
            .execute_with("write_x", || async {
                panic!("denied tool must never execute")
            })
            .await;
        assert_eq!(denied.telemetry.status, ToolOutcomeStatus::Error);
        assert_eq!(denied.telemetry.tenant_id.as_deref(), Some("tenant-a"));

        // Concurrency barrier verification: 3 concurrent reads + 1 exclusive write
        let active_reads = Arc::new(AtomicUsize::new(0));
        let peak_reads = Arc::new(AtomicUsize::new(0));
        let active_writes = Arc::new(AtomicUsize::new(0));
        let overlap_detected = Arc::new(AtomicBool::new(false));

        let make_read = |reg: ScopedToolRegistry,
                         ar: Arc<AtomicUsize>,
                         pr: Arc<AtomicUsize>,
                         aw: Arc<AtomicUsize>,
                         ov: Arc<AtomicBool>| async move {
            reg.execute_with("read_a", || async move {
                if aw.load(Ordering::SeqCst) > 0 {
                    ov.store(true, Ordering::SeqCst);
                }
                let cur = ar.fetch_add(1, Ordering::SeqCst) + 1;
                pr.fetch_max(cur, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(60)).await;
                if aw.load(Ordering::SeqCst) > 0 {
                    ov.store(true, Ordering::SeqCst);
                }
                ar.fetch_sub(1, Ordering::SeqCst);
                ToolOutcomeEnvelope::text("read_a", "ok")
            })
            .await
        };

        let make_write = |reg: ScopedToolRegistry,
                          ar: Arc<AtomicUsize>,
                          aw: Arc<AtomicUsize>,
                          ov: Arc<AtomicBool>| async move {
            tokio::time::sleep(Duration::from_millis(15)).await;
            reg.execute_with("write_x", || async move {
                let w = aw.fetch_add(1, Ordering::SeqCst) + 1;
                if w > 1 || ar.load(Ordering::SeqCst) > 0 {
                    ov.store(true, Ordering::SeqCst);
                }
                tokio::time::sleep(Duration::from_millis(40)).await;
                if ar.load(Ordering::SeqCst) > 0 {
                    ov.store(true, Ordering::SeqCst);
                }
                aw.fetch_sub(1, Ordering::SeqCst);
                ToolOutcomeEnvelope::text("write_x", "written")
            })
            .await
        };

        let h1 = tokio::spawn(make_read(
            reg_b.clone(),
            Arc::clone(&active_reads),
            Arc::clone(&peak_reads),
            Arc::clone(&active_writes),
            Arc::clone(&overlap_detected),
        ));
        let h2 = tokio::spawn(make_read(
            reg_b.clone(),
            Arc::clone(&active_reads),
            Arc::clone(&peak_reads),
            Arc::clone(&active_writes),
            Arc::clone(&overlap_detected),
        ));
        let h3 = tokio::spawn(make_read(
            reg_b.clone(),
            Arc::clone(&active_reads),
            Arc::clone(&peak_reads),
            Arc::clone(&active_writes),
            Arc::clone(&overlap_detected),
        ));
        let hw = tokio::spawn(make_write(
            reg_b.clone(),
            Arc::clone(&active_reads),
            Arc::clone(&active_writes),
            Arc::clone(&overlap_detected),
        ));
        let r1 = h1.await.expect("h1");
        let r2 = h2.await.expect("h2");
        let r3 = h3.await.expect("h3");
        let w1 = hw.await.expect("hw");

        assert_eq!(r1.telemetry.concurrency_mode, Some(ToolConcurrencyMode::ConcurrentRead));
        assert_eq!(r2.telemetry.status, ToolOutcomeStatus::Ok);
        assert_eq!(r3.telemetry.status, ToolOutcomeStatus::Ok);
        assert_eq!(w1.telemetry.concurrency_mode, Some(ToolConcurrencyMode::ExclusiveWrite));
        assert!(
            peak_reads.load(Ordering::SeqCst) >= 2,
            "expected concurrent reads to overlap, peak={}",
            peak_reads.load(Ordering::SeqCst)
        );
        assert!(
            !overlap_detected.load(Ordering::SeqCst),
            "exclusive write overlapped with a read or another write"
        );
    });
}
