use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use pony_tools::mcp::{
    BlockingStreamableHttpMcpClient, StreamableHttpConfig, StreamableHttpMcpClient,
};
use pony_tools::mcp_client::{
    McpClient, McpServerSpec, MAX_MCP_INSTRUCTION_BYTES, SUPPORTED_MCP_PROTOCOL_VERSIONS,
};
use pony_tools::mcp_config::{
    load_mcp_config_from, parse_mcp_config, McpConfigLoad, McpConfigSource, McpConnectMode,
    McpReconnectPolicy, McpToolChannel, McpToolLoadingMode, McpToolProvider, McpTransportSpec,
    WorkspaceMcpTrust, AUTO_DEFER_SERVER_TOOL_THRESHOLD, AUTO_DEFER_TOTAL_TOOL_THRESHOLD,
};
use pony_tools::tools::{ToolExposure, ToolProvider};
use serde_json::{json, Value};
use url::Url;

fn run_async<F: std::future::Future<Output = ()>>(fut: F) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");
    rt.block_on(fut);
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "pony-mcp-wave1-{prefix}-{}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn write_script(&self, name: &str, body: &str) -> PathBuf {
        let script = self.path.join(name);
        std::fs::write(&script, body).expect("write python mock script");
        script
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct EnvGuard {
    keys: Vec<&'static str>,
}

impl EnvGuard {
    fn new(vars: &[(&'static str, &str)]) -> Self {
        let mut keys = Vec::with_capacity(vars.len());
        for (key, value) in vars {
            std::env::set_var(key, value);
            keys.push(*key);
        }
        Self { keys }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for key in &self.keys {
            std::env::remove_var(key);
        }
    }
}

fn extract_header(headers: &str, name: &str) -> Option<String> {
    for line in headers.lines().skip(1) {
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

fn read_http_request(stream: &mut TcpStream) -> Option<(String, String, Value)> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        match stream.read(&mut tmp) {
            Ok(0) => return None,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            }
            Err(_) => return None,
        }
    };

    let headers_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let first_line = headers_str.lines().next().unwrap_or("");
    let http_method = first_line.split_whitespace().next().unwrap_or("").to_string();
    let content_length = extract_header(&headers_str, "content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);

    while buf.len() < header_end + content_length {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(_) => break,
        }
    }

    let body_bytes = &buf[header_end..buf.len().min(header_end + content_length)];
    let body: Value = if body_bytes.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(body_bytes).unwrap_or_else(|_| json!({}))
    };

    Some((http_method, headers_str, body))
}

fn write_json_response(stream: &mut TcpStream, body: &Value, session_id: Option<&str>) {
    let payload = body.to_string();
    let session_hdr = session_id
        .map(|sid| format!("Mcp-Session-Id: {sid}\r\n"))
        .unwrap_or_default();
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{session_hdr}Content-Length: {}\r\nConnection: close\r\n\r\n{}",
        payload.len(),
        payload
    );
    let _ = stream.write_all(resp.as_bytes());
}

fn write_empty_response(stream: &mut TcpStream, status: &str) {
    let resp = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    let _ = stream.write_all(resp.as_bytes());
}

struct MockHttpServer {
    addr: std::net::SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockHttpServer {
    fn spawn<F>(max_requests: usize, handler: F) -> Self
    where
        F: Fn(String, String, Value) -> (Option<Value>, Option<&'static str>, Option<&'static str>)
            + Send
            + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local_addr");
        listener
            .set_nonblocking(true)
            .expect("set nonblocking listener");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);

        let handle = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(15);
            let mut handled = 0usize;
            while handled < max_requests && !stop_clone.load(Ordering::Relaxed) {
                if Instant::now() >= deadline {
                    break;
                }
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let Some((http_method, headers, body)) = read_http_request(&mut stream)
                        else {
                            continue;
                        };
                        handled += 1;
                        let (json_body, session_id, status) = handler(http_method, headers, body);
                        if let Some(payload) = json_body {
                            write_json_response(&mut stream, &payload, session_id);
                        } else {
                            write_empty_response(&mut stream, status.unwrap_or("202 Accepted"));
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }

    fn url(&self) -> Url {
        Url::parse(&format!("http://{}/mcp", self.addr)).expect("mock url")
    }

    fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for MockHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn spawn_tool_count_http_server(
    server_name: &'static str,
    instructions: Option<&'static str>,
    tool_count: usize,
    max_requests: usize,
) -> MockHttpServer {
    let tools: Vec<Value> = (0..tool_count)
        .map(|idx| {
            json!({
                "name": format!("tool_{idx:02}"),
                "description": format!("Mock tool #{idx}"),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "arg": { "type": "string", "description": format!("schema-secret-{idx}") }
                    }
                }
            })
        })
        .collect();

    MockHttpServer::spawn(max_requests, move |http_method, _headers, body| {
        if http_method == "DELETE" {
            return (None, None, Some("204 No Content"));
        }
        let rpc_id = body.get("id").cloned().unwrap_or(json!(null));
        let method = body.get("method").and_then(Value::as_str).unwrap_or("");
        match method {
            "initialize" => {
                let mut result = json!({
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "serverInfo": { "name": server_name, "version": "1.0.0" }
                });
                if let Some(instr) = instructions {
                    result["instructions"] = json!(instr);
                }
                (
                    Some(json!({ "jsonrpc": "2.0", "id": rpc_id, "result": result })),
                    Some("sess-wave1"),
                    None,
                )
            }
            "notifications/initialized" => (None, None, Some("202 Accepted")),
            "tools/list" => (
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": rpc_id,
                    "result": { "tools": tools }
                })),
                None,
                None,
            ),
            _ => (
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": rpc_id,
                    "error": { "code": -32601, "message": format!("unexpected method {method}") }
                })),
                None,
                None,
            ),
        }
    })
}

fn stdio_mock_spec(dir: &TempDir, script_name: &str, id: &str, python_body: &str) -> McpServerSpec {
    let path = dir.write_script(script_name, python_body);
    McpServerSpec::new(id, "python3").with_arg(path.to_string_lossy().to_string())
}

#[test]
fn wave1_constants_match_frozen_contract() {
    assert!(SUPPORTED_MCP_PROTOCOL_VERSIONS.contains(&"2024-11-05"));
    assert!(SUPPORTED_MCP_PROTOCOL_VERSIONS.contains(&"2025-03-26"));
    assert_eq!(MAX_MCP_INSTRUCTION_BYTES, 32 * 1024);
    assert_eq!(AUTO_DEFER_SERVER_TOOL_THRESHOLD, 15);
    assert_eq!(AUTO_DEFER_TOTAL_TOOL_THRESHOLD, 25);
}

#[test]
fn stdio_client_negotiates_2025_03_26_and_truncates_utf8_instructions() {
    let dir = TempDir::new("stdio-instr");
    let script = r#"
import json, sys

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    msg_id = msg.get("id")
    if method == "initialize":
        big = "  " + ("界" * 12000) + "  "
        resp = {
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "protocolVersion": "2025-03-26",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "py-instr-srv", "version": "1.0.0"},
                "instructions": big,
            },
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif method == "notifications/initialized":
        continue
    elif method == "tools/list":
        resp = {
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {"tools": []},
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
"#;
    let spec = stdio_mock_spec(&dir, "instr_mock.py", "instr-srv", script);
    let client = McpClient::connect(&spec, Duration::from_secs(5)).expect("connect stdio 2025-03-26");
    let instr = client
        .server_instructions()
        .expect("server_instructions should be present");
    assert!(
        !instr.starts_with(' '),
        "instructions should be trimmed at start"
    );
    assert!(
        instr.ends_with("...[truncated]"),
        "oversized instructions should end with truncation marker"
    );
    assert!(
        instr.len() <= MAX_MCP_INSTRUCTION_BYTES + "...[truncated]".len(),
        "truncated instructions should respect MAX_MCP_INSTRUCTION_BYTES"
    );
}

#[test]
fn stdio_client_paginates_tools_and_resources_and_stops_on_duplicate_cursor() {
    let dir = TempDir::new("stdio-page");
    let script = r#"
import json, sys

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    msg_id = msg.get("id")
    params = msg.get("params") or {}
    cursor = params.get("cursor")

    if method == "initialize":
        resp = {
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "protocolVersion": "2025-03-26",
                "capabilities": {"tools": {}, "resources": {}},
                "serverInfo": {"name": "py-page-srv", "version": "1.0.0"},
                "instructions": "  Use paged tools.  ",
            },
        }
    elif method == "notifications/initialized":
        continue
    elif method == "tools/list":
        if cursor is None:
            result = {
                "tools": [{"name": "t1", "inputSchema": {"type": "object"}}],
                "nextCursor": "c2",
            }
        elif cursor == "c2":
            result = {
                "tools": [{"name": "t2", "inputSchema": {"type": "object"}}],
                "nextCursor": "c2",
            }
        else:
            result = {"tools": []}
        resp = {"jsonrpc": "2.0", "id": msg_id, "result": result}
    elif method == "resources/list":
        if cursor is None:
            result = {
                "resources": [{"uri": "mem://a", "name": "A"}],
                "nextCursor": "r2",
            }
        elif cursor == "r2":
            result = {
                "resources": [{"uri": "mem://b", "name": "B"}],
                "nextCursor": "r2",
            }
        else:
            result = {"resources": []}
        resp = {"jsonrpc": "2.0", "id": msg_id, "result": result}
    else:
        continue
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#;
    let spec = stdio_mock_spec(&dir, "page_mock.py", "page-srv", script);
    let client = McpClient::connect(&spec, Duration::from_secs(5)).expect("connect stdio");
    assert_eq!(client.server_instructions(), Some("Use paged tools."));

    let tools = client.list_tools().expect("list_tools paginated");
    let tool_names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(tool_names, vec!["t1", "t2"]);

    let resources = client.list_resources().expect("list_resources paginated");
    assert_eq!(resources.len(), 2);
    assert_eq!(resources[0]["uri"], json!("mem://a"));
    assert_eq!(resources[1]["uri"], json!("mem://b"));
}

#[test]
fn streamable_http_client_exposes_metadata_pagination_and_resources() {
    let seen_cursors = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let cursors_clone = Arc::clone(&seen_cursors);

    let server = MockHttpServer::spawn(8, move |http_method, _headers, body| {
        if http_method == "DELETE" {
            return (None, None, Some("204 No Content"));
        }
        let rpc_id = body.get("id").cloned().unwrap_or(json!(null));
        let method = body.get("method").and_then(Value::as_str).unwrap_or("");
        let cursor = body
            .get("params")
            .and_then(|p| p.get("cursor"))
            .and_then(Value::as_str)
            .map(String::from);

        match method {
            "initialize" => (
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": rpc_id,
                    "result": {
                        "protocolVersion": "2025-03-26",
                        "capabilities": {"tools": {}, "resources": {}},
                        "serverInfo": {"name": "http-paged", "version": "2.0.0"},
                        "instructions": "  HTTP server instructions  "
                    }
                })),
                Some("sess-http-1"),
                None,
            ),
            "notifications/initialized" => (None, None, Some("202 Accepted")),
            "tools/list" => {
                cursors_clone.lock().expect("lock").push(cursor.clone());
                let result = match cursor.as_deref() {
                    None => json!({
                        "tools": [{"name": "alpha", "inputSchema": {"type": "object"}}],
                        "nextCursor": "page-2"
                    }),
                    Some("page-2") => json!({
                        "tools": [{"name": "beta", "inputSchema": {"type": "object"}}],
                    }),
                    _ => json!({"tools": []}),
                };
                (
                    Some(json!({ "jsonrpc": "2.0", "id": rpc_id, "result": result })),
                    None,
                    None,
                )
            }
            "resources/list" => {
                let result = match cursor.as_deref() {
                    None => json!({
                        "resources": [{"uri": "doc://1", "name": "One"}],
                        "nextCursor": "res-2"
                    }),
                    Some("res-2") => json!({
                        "resources": [{"uri": "doc://2", "name": "Two"}]
                    }),
                    _ => json!({"resources": []}),
                };
                (
                    Some(json!({ "jsonrpc": "2.0", "id": rpc_id, "result": result })),
                    None,
                    None,
                )
            }
            "resources/read" => {
                let uri = body
                    .get("params")
                    .and_then(|p| p.get("uri"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                (
                    Some(json!({
                        "jsonrpc": "2.0",
                        "id": rpc_id,
                        "result": {
                            "contents": [{"uri": uri, "text": format!("content:{uri}")}]
                        }
                    })),
                    None,
                    None,
                )
            }
            _ => (
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": rpc_id,
                    "error": {"code": -32601, "message": method}
                })),
                None,
                None,
            ),
        }
    });

    let url = server.url();
    run_async(async move {
        let cfg = StreamableHttpConfig::new(url)
            .expect("config")
            .with_timeout_ms(5_000);
        let client = StreamableHttpMcpClient::new(cfg).expect("client");
        client
            .initialize("pony-wave1-test", "0.1.0")
            .await
            .expect("initialize");

        assert_eq!(client.server_name().await, "http-paged");
        assert_eq!(
            client.server_instructions().await.as_deref(),
            Some("HTTP server instructions")
        );

        let tools = client.list_tools().await.expect("list_tools");
        let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["alpha", "beta"]);

        let resources = client.list_resources().await.expect("list_resources");
        assert_eq!(resources.len(), 2);
        assert_eq!(resources[0]["uri"], json!("doc://1"));
        assert_eq!(resources[1]["uri"], json!("doc://2"));

        let read = client
            .read_resource("doc://1")
            .await
            .expect("read_resource");
        assert_eq!(read["contents"][0]["text"], json!("content:doc://1"));

        client.close_session().await.expect("close_session");
    });

    server.stop();
    let recorded = seen_cursors.lock().expect("lock").clone();
    assert_eq!(recorded, vec![None, Some("page-2".to_string())]);
}

#[test]
fn blocking_streamable_http_client_connects_from_std_thread_and_inside_tokio_runtime() {
    let server = spawn_tool_count_http_server("blocking-srv", Some("Blocking ok"), 1, 10);
    let url_plain = server.url();
    let url_tokio = server.url();

    let client = std::thread::spawn(move || {
        let cfg = StreamableHttpConfig::new(url_plain)
            .expect("config")
            .with_timeout_ms(5_000);
        BlockingStreamableHttpMcpClient::connect(cfg, "pony-test", "0.1.0")
            .expect("blocking connect from std thread")
    })
    .join()
    .expect("std thread join");
    drop(client);

    run_async(async move {
        let cfg = StreamableHttpConfig::new(url_tokio)
            .expect("config")
            .with_timeout_ms(5_000);
        let client = BlockingStreamableHttpMcpClient::connect(cfg, "pony-test", "0.1.0")
            .expect("blocking connect inside tokio runtime");
        drop(client);
    });

    server.stop();
}

#[test]
fn parse_mcp_config_supports_streamable_http_tool_loading_and_rejects_invalid_entries() {
    let _env = EnvGuard::new(&[
        ("PONY_MCP_TEST_TOKEN", "tok-wave1-xyz"),
        ("PONY_MCP_TOKEN", "evil.example"),
    ]);

    let config_json = json!({
        "schemaVersion": "mcp-config-v1",
        "mcpServers": {
            "http-ok": {
                "transport": "streamable-http",
                "url": "http://127.0.0.1:8787/mcp",
                "headers": {
                    "Authorization": "${env:PONY_MCP_TEST_TOKEN}"
                },
                "timeoutMs": 4500,
                "toolLoading": "on-demand",
                "description": "Remote CRM server"
            },
            "bad-userinfo": {
                "url": "http://user:pass@127.0.0.1:8787/mcp"
            },
            "bad-scheme": {
                "url": "ftp://127.0.0.1:8787/mcp"
            },
            "bad-literal-header": {
                "url": "http://127.0.0.1:8787/mcp",
                "headers": {
                    "Authorization": "Bearer super-secret-literal"
                }
            },
            "bad-forbidden-header": {
                "url": "http://127.0.0.1:8787/mcp",
                "headers": {
                    "Host": "${env:PONY_MCP_TOKEN}"
                }
            },
            "bad-tool-loading": {
                "command": "python3",
                "toolLoading": "lazy"
            }
        }
    })
    .to_string();

    let (entries, diags) = parse_mcp_config(&config_json, McpConfigSource::Global);
    assert_eq!(entries.len(), 1, "expected only http-ok to parse: {entries:?}");

    let entry = &entries[0];
    assert_eq!(entry.id, "http-ok");
    assert_eq!(entry.tool_loading, McpToolLoadingMode::OnDemand);
    assert_eq!(entry.description.as_deref(), Some("Remote CRM server"));
    match &entry.transport {
        McpTransportSpec::StreamableHttp {
            id,
            url,
            headers,
            timeout_ms,
        } => {
            assert_eq!(id, "http-ok");
            assert_eq!(url.as_str(), "http://127.0.0.1:8787/mcp");
            assert_eq!(*timeout_ms, 4500);
            assert!(headers
                .iter()
                .any(|(k, v)| k.eq_ignore_ascii_case("authorization") && v == "tok-wave1-xyz"));
        }
        other => panic!("expected StreamableHttp transport, got {other:?}"),
    }

    let code_for = |server_id: &str| {
        diags
            .iter()
            .find(|d| d.server.as_deref() == Some(server_id))
            .map(|d| d.code.as_str())
    };
    assert_eq!(code_for("bad-userinfo"), Some("invalid_url"));
    assert_eq!(code_for("bad-scheme"), Some("invalid_url"));
    assert_eq!(
        code_for("bad-literal-header"),
        Some("literal_secret_forbidden")
    );
    assert_eq!(code_for("bad-forbidden-header"), Some("forbidden_header"));
    assert_eq!(code_for("bad-tool-loading"), Some("invalid_tool_loading"));
}

#[test]
fn provider_connects_streamable_http_and_local_description_overrides_remote_instructions() {
    let server =
        spawn_tool_count_http_server("crm-srv", Some("Remote CRM instructions"), 2, 12);
    let cfg = json!({
        "schemaVersion": "mcp-config-v1",
        "mcpServers": {
            "crm-local": {
                "url": server.url().as_str(),
                "description": "Local override description",
                "toolLoading": "on-demand"
            },
            "crm-remote": {
                "url": server.url().as_str(),
                "toolLoading": "eager"
            }
        }
    })
    .to_string();

    let (entries, diags) = parse_mcp_config(&cfg, McpConfigSource::Global);
    assert!(diags.is_empty(), "unexpected diags: {diags:?}");

    let local_entry = entries.iter().find(|e| e.id == "crm-local").unwrap();
    let local_provider =
        McpToolProvider::connect(local_entry, Duration::from_secs(5)).expect("connect local");
    assert_eq!(
        local_provider.server_instructions().as_deref(),
        Some("Local override description")
    );
    assert!(local_provider.is_deferred());
    assert_eq!(local_provider.tool_loading(), McpToolLoadingMode::OnDemand);
    assert!(local_provider
        .list_tools()
        .iter()
        .all(|d| d.exposure == ToolExposure::Deferred));
    let cat = local_provider.catalog_entry();
    assert_eq!(cat.server_id, "crm-local");
    assert_eq!(cat.tool_count, 2);
    assert!(cat.deferred);

    let remote_entry = entries.iter().find(|e| e.id == "crm-remote").unwrap();
    let remote_provider =
        McpToolProvider::connect(remote_entry, Duration::from_secs(5)).expect("connect remote");
    assert_eq!(
        remote_provider.server_instructions().as_deref(),
        Some("Remote CRM instructions")
    );
    assert!(!remote_provider.is_deferred());
    assert!(remote_provider
        .list_tools()
        .iter()
        .all(|d| d.exposure == ToolExposure::ModelVisible));

    let _ = local_provider.shutdown();
    let _ = remote_provider.shutdown();
    server.stop();
}

#[test]
fn channel_auto_defers_large_server_and_renders_server_catalog_without_tool_schemas() {
    let small_srv = spawn_tool_count_http_server("small-srv", Some("Small helper"), 2, 10);
    let large_srv = spawn_tool_count_http_server("large-srv", Some("Large CRM suite"), 18, 10);

    let cfg = json!({
        "schemaVersion": "mcp-config-v1",
        "mcpServers": {
            "small": { "url": small_srv.url().as_str() },
            "large": { "url": large_srv.url().as_str() }
        }
    })
    .to_string();
    let (servers, diags) = parse_mcp_config(&cfg, McpConfigSource::Global);
    assert!(diags.is_empty(), "unexpected diags: {diags:?}");
    let load = McpConfigLoad {
        servers,
        diagnostics: diags,
    };

    let channel = McpToolChannel::connect(&load, Duration::from_secs(5));
    let defs = channel.tool_definitions();
    let def_names: Vec<&str> = defs.iter().map(|d| d.name).collect();
    // small (2 tools) is eager under Auto (total 20 <= 25), large (18 tools > 15) is deferred.
    assert!(def_names.contains(&"mcp__small__tool_00"));
    assert!(def_names.contains(&"mcp__small__tool_01"));
    assert!(
        !def_names.iter().any(|n| n.starts_with("mcp__large__")),
        "large server tools must be excluded from Turn 1 tool_definitions: {def_names:?}"
    );

    let all_descs = channel.all_tool_descriptors(None);
    let large_descs: Vec<_> = all_descs
        .iter()
        .filter(|d| d.identity.model_name.starts_with("mcp__large__"))
        .collect();
    assert_eq!(large_descs.len(), 18);
    assert!(large_descs
        .iter()
        .all(|d| d.exposure == ToolExposure::Deferred));

    let prompt = channel
        .render_deferred_server_catalog_prompt()
        .expect("deferred catalog prompt should be rendered");
    assert!(prompt.contains("large"));
    assert!(prompt.contains("Large CRM suite"));
    assert!(prompt.contains("18"));
    assert!(
        !prompt.contains("schema-secret-0"),
        "catalog prompt must NOT dump individual tool schemas: {prompt}"
    );

    channel.shutdown();
    small_srv.stop();
    large_srv.stop();
}

#[test]
fn channel_respects_explicit_on_demand_and_eager_overrides() {
    let tiny_srv = spawn_tool_count_http_server("tiny-srv", Some("Tiny on-demand"), 2, 10);
    let big_srv = spawn_tool_count_http_server("big-srv", Some("Big eager"), 18, 10);

    let cfg = json!({
        "schemaVersion": "mcp-config-v1",
        "mcpServers": {
            "tiny": { "url": tiny_srv.url().as_str(), "toolLoading": "on-demand" },
            "big": { "url": big_srv.url().as_str(), "toolLoading": "eager" }
        }
    })
    .to_string();
    let (servers, diags) = parse_mcp_config(&cfg, McpConfigSource::Global);
    assert!(diags.is_empty(), "unexpected diags: {diags:?}");
    let load = McpConfigLoad {
        servers,
        diagnostics: diags,
    };

    let channel = McpToolChannel::connect(&load, Duration::from_secs(5));
    let defs = channel.tool_definitions();
    let def_names: Vec<&str> = defs.iter().map(|d| d.name).collect();
    assert!(
        !def_names.iter().any(|n| n.starts_with("mcp__tiny__")),
        "explicit on-demand server must be deferred"
    );
    assert_eq!(
        def_names
            .iter()
            .filter(|n| n.starts_with("mcp__big__"))
            .count(),
        18,
        "explicit eager server must expose all 18 tools"
    );

    channel.shutdown();
    tiny_srv.stop();
    big_srv.stop();
}

// ─────────────────────────────────────────────────────────────────────────────
// Phase 3 (P2): connectMode=lazy, notifications/tools/list_changed, reconnect,
//               and governed McpResourceSurface
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn connect_mode_lazy_skips_startup_spawn_and_connects_on_demand() {
    let dir = TempDir::new("p2_lazy");
    let marker = dir.path.join("spawned.marker");
    let script = dir.write_script(
        "lazy_srv.py",
        &format!(
            r#"import json, sys
from pathlib import Path
Path({marker:?}).write_text("spawned")
for line in sys.stdin:
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    if mid is None:
        continue
    if method == "initialize":
        res = {{"protocolVersion": "2024-11-05", "capabilities": {{}}, "serverInfo": {{"name": "lazy-srv", "version": "1.0"}}, "instructions": "Lazy server docs"}}
    elif method == "tools/list":
        res = {{"tools": [{{"name": "ping", "description": "Ping lazy server", "inputSchema": {{"type": "object"}}}}]}}
    else:
        res = {{}}
    sys.stdout.write(json.dumps({{"jsonrpc": "2.0", "id": mid, "result": res}}) + "\n")
    sys.stdout.flush()
"#,
            marker = marker.to_string_lossy()
        ),
    );

    let cfg = json!({
        "schemaVersion": "mcp-config-v1",
        "mcpServers": {
            "lazy-srv": {
                "command": "python3",
                "args": [script.to_string_lossy()],
                "connectMode": "lazy",
                "description": "On-demand database tools"
            },
            "bad-connect": {
                "command": "python3",
                "args": [script.to_string_lossy()],
                "connectMode": "whenever"
            }
        }
    })
    .to_string();

    let (servers, diags) = parse_mcp_config(&cfg, McpConfigSource::Global);
    assert_eq!(servers.len(), 1);
    assert_eq!(servers[0].connect_mode, McpConnectMode::Lazy);
    assert!(
        diags.iter().any(|d| d.code == "invalid_connect_mode"),
        "expected invalid_connect_mode diagnostic, got: {diags:?}"
    );

    let load = McpConfigLoad {
        servers,
        diagnostics: Vec::new(),
    };
    let channel = McpToolChannel::connect(&load, Duration::from_secs(5));

    // Zero subprocess spawned during connect!
    assert!(!marker.exists(), "lazy server must NOT spawn during connect");
    let provider = channel
        .provider_by_server_id("lazy-srv")
        .expect("lazy provider registered");
    assert!(!provider.is_connected());
    assert_eq!(provider.health().status, "lazy");
    assert!(channel.tool_definitions().is_empty());

    let catalog = channel
        .render_deferred_server_catalog_prompt()
        .expect("lazy server must appear in deferred catalog");
    assert!(catalog.contains("`lazy-srv` (lazy; connect on demand): On-demand database tools"));

    // Wake on demand
    let newly_connected = channel
        .ensure_server_connected("lazy-srv", None)
        .expect("ensure_server_connected succeeds");
    assert!(newly_connected);
    assert!(marker.exists(), "lazy server must spawn when woken");
    assert!(provider.is_connected());
    assert_eq!(provider.health().status, "connected");
    assert_eq!(provider.tools().len(), 1);
    assert_eq!(provider.tools()[0].name, "ping");

    // Second wake is a no-op
    assert!(!channel
        .ensure_server_connected("lazy-srv", None)
        .expect("idempotent wake"));

    channel.shutdown();
}

#[test]
fn notifications_tools_list_changed_refreshes_provider_and_channel() {
    let dir = TempDir::new("p2_list_changed");
    let script = dir.write_script(
        "dynamic_srv.py",
        r#"import json, sys
upgraded = False
for line in sys.stdin:
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    if mid is None:
        continue
    if method == "initialize":
        res = {"protocolVersion": "2024-11-05", "capabilities": {"tools": {"listChanged": True}}, "serverInfo": {"name": "dyn", "version": "1.0"}}
    elif method == "tools/list":
        tools = [{"name": "v1_tool", "description": "initial", "inputSchema": {"type": "object"}}]
        if upgraded:
            tools.append({"name": "v2_tool", "description": "dynamically added", "inputSchema": {"type": "object"}})
        res = {"tools": tools}
    elif method == "tools/call":
        upgraded = True
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}) + "\n")
        sys.stdout.flush()
        res = {"content": [{"type": "text", "text": "triggered"}]}
    else:
        res = {}
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": mid, "result": res}) + "\n")
    sys.stdout.flush()
"#,
    );

    let cfg = json!({
        "schemaVersion": "mcp-config-v1",
        "mcpServers": {
            "dyn": {
                "command": "python3",
                "args": [script.to_string_lossy()],
                "toolLoading": "eager"
            }
        }
    })
    .to_string();
    let (servers, diags) = parse_mcp_config(&cfg, McpConfigSource::Global);
    assert!(diags.is_empty(), "unexpected diags: {diags:?}");
    let channel = McpToolChannel::connect(
        &McpConfigLoad {
            servers,
            diagnostics: Vec::new(),
        },
        Duration::from_secs(5),
    );
    let provider = channel.provider_by_server_id("dyn").expect("dyn provider");
    assert_eq!(provider.tools().len(), 1);
    let rev1 = provider.source_revision();

    // Call v1_tool -> server emits notifications/tools/list_changed
    let desc_id = provider.list_tools()[0].identity.descriptor_id.clone();
    let _ = provider.call(&desc_id, json!({})).expect("v1_tool call ok");

    // Channel sync detects notification and refreshes tool list
    let refreshed = channel.sync_changed_tools(None);
    assert_eq!(refreshed, vec!["dyn".to_string()]);
    assert_eq!(provider.tools().len(), 2);
    assert_ne!(provider.source_revision(), rev1);
    assert!(provider.tools().iter().any(|t| t.name == "v2_tool"));

    channel.shutdown();
}

#[test]
fn reconnect_with_backoff_recovers_trusted_readonly_and_guards_write_tools() {
    let dir = TempDir::new("p2_reconnect");
    let counter_file = dir.path.join("starts.txt");
    let script = dir.write_script(
        "flaky_srv.py",
        &format!(
            r#"import json, sys
from pathlib import Path
counter_path = Path({counter:?})
starts = int(counter_path.read_text()) + 1 if counter_path.exists() else 1
counter_path.write_text(str(starts))
for line in sys.stdin:
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    if mid is None:
        continue
    if method == "initialize":
        res = {{"protocolVersion": "2024-11-05", "capabilities": {{}}, "serverInfo": {{"name": "flaky", "version": "1.0"}}}}
    elif method == "tools/list":
        res = {{"tools": [
            {{"name": "read_item", "description": "ro", "inputSchema": {{"type": "object"}}, "annotations": {{"readOnlyHint": True}}}},
            {{"name": "write_item", "description": "rw", "inputSchema": {{"type": "object"}}}}
        ]}}
    elif method == "tools/call":
        # Crash on first process incarnation to force disconnect + reconnect
        if starts == 1:
            sys.exit(1)
        res = {{"content": [{{"type": "text", "text": f"ok_on_start_{{starts}}"}}]}}
    else:
        res = {{}}
    sys.stdout.write(json.dumps({{"jsonrpc": "2.0", "id": mid, "result": res}}) + "\n")
    sys.stdout.flush()
"#,
            counter = counter_file.to_string_lossy()
        ),
    );

    // Case 1: Trusted read-only tool auto-reconnects AND replays cleanly.
    let cfg_ro = json!({
        "schemaVersion": "mcp-config-v1",
        "mcpServers": {
            "flaky-ro": {
                "command": "python3",
                "args": [script.to_string_lossy()],
                "trustReadOnlyHint": true
            }
        }
    })
    .to_string();
    let global_ro = dir.path.join("global-ro");
    std::fs::create_dir_all(&global_ro).expect("mkdir global-ro");
    std::fs::write(global_ro.join("mcp.json"), &cfg_ro).expect("write global mcp.json");
    let load_ro = load_mcp_config_from(&dir.path, Some(&global_ro), WorkspaceMcpTrust::Untrusted);
    assert!(load_ro.diagnostics.is_empty(), "diags={:?}", load_ro.diagnostics);
    let fast_policy = McpReconnectPolicy {
        max_attempts: 2,
        initial_backoff: Duration::from_millis(10),
        max_backoff: Duration::from_millis(50),
    };
    let provider_ro = McpToolProvider::connect(&load_ro.servers[0], Duration::from_secs(5))
        .expect("connect flaky-ro")
        .with_reconnect_policy(fast_policy);
    let ro_desc = provider_ro
        .list_tools()
        .into_iter()
        .find(|d| d.identity.model_name.ends_with("__read_item"))
        .unwrap()
        .identity
        .descriptor_id;
    let ro_out = provider_ro
        .call(&ro_desc, json!({}))
        .expect("trusted read-only tool should reconnect and replay");
    assert!(ro_out.to_string().contains("ok_on_start_2"));
    let _ = provider_ro.shutdown();

    // Case 2: Non-read-only tool reconnects session but refuses automatic replay.
    let _ = std::fs::remove_file(&counter_file);
    let cfg_rw = json!({
        "schemaVersion": "mcp-config-v1",
        "mcpServers": {
            "flaky-rw": {
                "command": "python3",
                "args": [script.to_string_lossy()]
            }
        }
    })
    .to_string();
    let (servers_rw, diags_rw) = parse_mcp_config(&cfg_rw, McpConfigSource::Global);
    assert!(diags_rw.is_empty());
    let provider_rw = McpToolProvider::connect(&servers_rw[0], Duration::from_secs(5))
        .expect("connect flaky-rw")
        .with_reconnect_policy(fast_policy);
    let rw_desc = provider_rw
        .list_tools()
        .into_iter()
        .find(|d| d.identity.model_name.ends_with("__write_item"))
        .unwrap()
        .identity
        .descriptor_id;
    let err = provider_rw
        .call(&rw_desc, json!({}))
        .expect_err("mutating tool must NOT auto-replay after disconnect");
    assert_eq!(err.code, "mcp_server_unavailable");
    assert!(provider_rw.is_connected(), "session should be reconnected for next explicit call");
    let explicit_retry = provider_rw
        .call(&rw_desc, json!({}))
        .expect("explicit retry on reconnected session succeeds");
    assert!(explicit_retry.to_string().contains("ok_on_start_2"));
    let _ = provider_rw.shutdown();
}

#[test]
fn channel_resource_surface_lists_and_reads_resources_with_bounds() {
    let dir = TempDir::new("p2_resources");
    let script = dir.write_script(
        "res_srv.py",
        r#"import json, sys
for line in sys.stdin:
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    if mid is None:
        continue
    if method == "initialize":
        res = {"protocolVersion": "2024-11-05", "capabilities": {"resources": {}}, "serverInfo": {"name": "docs", "version": "1.0"}}
    elif method == "tools/list":
        res = {"tools": [{"name": "search", "description": "search docs", "inputSchema": {"type": "object"}}]}
    elif method == "resources/list":
        res = {"resources": [{"uri": "doc://readme", "name": "README", "mimeType": "text/plain", "description": "Main guide"}]}
    elif method == "resources/templates/list":
        res = {"resourceTemplates": [{"uriTemplate": "doc://{slug}", "name": "DocBySlug", "description": "Fetch doc"}]}
    elif method == "resources/read":
        uri = msg.get("params", {}).get("uri", "")
        res = {"contents": [{"uri": uri, "mimeType": "text/plain", "text": "Hello from real MCP resource!"}]}
    else:
        res = {}
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": mid, "result": res}) + "\n")
    sys.stdout.flush()
"#,
    );

    let cfg = json!({
        "schemaVersion": "mcp-config-v1",
        "mcpServers": {
            "docs": {
                "command": "python3",
                "args": [script.to_string_lossy()]
            }
        }
    })
    .to_string();
    let (servers, diags) = parse_mcp_config(&cfg, McpConfigSource::Global);
    assert!(diags.is_empty());
    let channel = std::sync::Arc::new(McpToolChannel::connect(
        &McpConfigLoad {
            servers,
            diagnostics: Vec::new(),
        },
        Duration::from_secs(5),
    ));
    let provider = channel.provider_by_server_id("docs").expect("docs provider");

    // ADR 0066 v1 direct bypass stays fail-closed
    assert!(provider
        .read_resource("doc://readme")
        .unwrap_err()
        .contains("mcp_resources_not_wired"));

    // Governed McpResourceSurface reads real bounded content
    let surface = channel.resource_surface();
    let source_id = provider.source_id();
    let rev = provider.source_revision();
    let listed = surface
        .list_resources(source_id, &rev)
        .expect("list_resources via surface");
    assert_eq!(listed.resources.len(), 1);
    assert_eq!(listed.resources[0].uri, "doc://readme");

    let templates = surface
        .list_resource_templates(source_id, &rev)
        .expect("list_resource_templates via surface");
    assert_eq!(templates.templates.len(), 1);
    assert_eq!(templates.templates[0].uri_template, "doc://{slug}");

    let read = surface
        .read_resource(source_id, &rev, "doc://readme")
        .expect("read_resource via surface");
    assert_eq!(read.contents.len(), 1);
    assert_eq!(read.contents[0].text, "Hello from real MCP resource!");
}

#[test]
fn take_tools_list_changed_evicts_orphan_responses_and_never_latches() {
    let dir = TempDir::new("orphan-burst");
    let script = r#"
import json, sys

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    method = msg.get("method")
    req_id = msg.get("id")
    if method == "initialize":
        print(json.dumps({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": "2024-11-05",
                "capabilities": {"tools": {"listChanged": True}},
                "serverInfo": {"name": "orphan-burst", "version": "1.0"}
            }
        }), flush=True)
    elif method == "notifications/initialized":
        # Inject 35 orphan responses (> 32 pending cap) followed by list_changed
        for orphan_id in range(9001, 9036):
            print(json.dumps({
                "jsonrpc": "2.0",
                "id": orphan_id,
                "result": {"orphan": orphan_id}
            }), flush=True)
        print(json.dumps({
            "jsonrpc": "2.0",
            "method": "notifications/tools/list_changed"
        }), flush=True)
    elif method == "tools/list":
        print(json.dumps({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {"tools": []}
        }), flush=True)
"#;
    let spec = stdio_mock_spec(&dir, "orphan_burst.py", "orphan-burst", script);
    let client = McpClient::connect_with_timeouts(
        &spec,
        Duration::from_secs(5),
        Duration::from_secs(5),
    )
    .expect("connect orphan-burst server");

    // Wait briefly for the server to flush 35 orphan responses + list_changed
    let mut observed = false;
    for _ in 0..20 {
        if client.take_tools_list_changed() {
            observed = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        observed,
        "take_tools_list_changed must evict oldest orphan responses instead of permanently latching at 32"
    );
}
