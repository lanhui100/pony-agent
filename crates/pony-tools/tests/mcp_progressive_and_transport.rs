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
    parse_mcp_config, McpConfigLoad, McpConfigSource, McpToolChannel, McpToolLoadingMode,
    McpToolProvider, McpTransportSpec, AUTO_DEFER_SERVER_TOOL_THRESHOLD,
    AUTO_DEFER_TOTAL_TOOL_THRESHOLD,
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
        ("PONY_MCP_TEST_WAVE1_TOKEN", "tok-wave1-xyz"),
        ("PONY_MCP_TEST_WAVE1_HOST", "evil.example"),
    ]);

    let config_json = json!({
        "schemaVersion": "mcp-config-v1",
        "mcpServers": {
            "http-ok": {
                "transport": "streamable-http",
                "url": "http://127.0.0.1:8787/mcp",
                "headers": {
                    "Authorization": "${env:PONY_MCP_TEST_WAVE1_TOKEN}"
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
                    "Host": "${env:PONY_MCP_TEST_WAVE1_HOST}"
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
        local_provider.server_instructions(),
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
        remote_provider.server_instructions(),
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
