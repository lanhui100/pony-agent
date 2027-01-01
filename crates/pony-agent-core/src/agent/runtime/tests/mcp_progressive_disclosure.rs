//! Wave 2 契约测试：MCP 渐进式披露端到端闭环
//! - Turn 1 隐藏延迟 MCP 工具 schema，仅注入 server 级目录到固定系统提示词前缀
//! - `tool_search` 检索并提升匹配工具（返回 inputSchema，并写入实例级 elevated_mcp_tools）
//! - 下一轮 `prepare_turn` 仅暴露已提升工具，且系统提示词前缀逐字节不变（KV-cache 稳定）
//! - 新 `AgentRuntime`（子代理/独立会话）不继承已提升工具
//! - `ExecutionPolicy::ReadOnly` 阻断未信任只读的延迟 MCP 工具提升（防策略旁路）
//! - `loadAll` 对 >10 工具的大 server 拒绝全量加载

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::agent::mcp_config::{
    install_mcp_tool_channel, parse_mcp_config, shutdown_mcp_tool_channel, McpConfigLoad,
    McpConfigSource, McpToolChannel,
};
use crate::agent::recipes::Recipe;
use crate::agent::runtime::{AgentRuntime, AgentRuntimeBuilder, TurnInput};
use crate::agent::tools::ToolCall;

static MCP_GLOBAL_TEST_LOCK: Mutex<()> = Mutex::new(());

struct McpChannelGuard;

impl Drop for McpChannelGuard {
    fn drop(&mut self) {
        shutdown_mcp_tool_channel();
    }
}

struct MockMcpHttpServer {
    addr: std::net::SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

fn handle_mock_http_connection(
    mut stream: std::net::TcpStream,
    server_name: &str,
    instructions: &str,
    tools: &[Value],
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let Some((method_http, body)) = read_request(&mut stream) else {
        return;
    };
    if method_http == "DELETE" {
        write_empty(&mut stream, "204 No Content");
        return;
    }
    let rpc_id = body.get("id").cloned().unwrap_or(json!(null));
    let method = body.get("method").and_then(Value::as_str).unwrap_or("");
    match method {
        "initialize" => {
            let resp = json!({
                "jsonrpc": "2.0",
                "id": rpc_id,
                "result": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "serverInfo": { "name": server_name, "version": "1.0.0" },
                    "instructions": instructions
                }
            });
            write_json(&mut stream, &resp, Some("sess-wave2"));
        }
        "notifications/initialized" => write_empty(&mut stream, "202 Accepted"),
        "tools/list" => {
            let resp = json!({
                "jsonrpc": "2.0",
                "id": rpc_id,
                "result": { "tools": tools }
            });
            write_json(&mut stream, &resp, None);
        }
        _ => {
            let resp = json!({
                "jsonrpc": "2.0",
                "id": rpc_id,
                "error": { "code": -32601, "message": method }
            });
            write_json(&mut stream, &resp, None);
        }
    }
}

impl MockMcpHttpServer {
    fn spawn(server_name: &'static str, instructions: &'static str, tool_count: usize) -> Self {
        let tools: Vec<Value> = (0..tool_count)
            .map(|idx| {
                json!({
                    "name": format!("tool_{idx:02}"),
                    "description": format!("Mock MCP operation #{idx}"),
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "item": { "type": "string", "description": format!("schema-secret-{idx}") }
                        }
                    }
                })
            })
            .collect();

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local_addr");
        listener.set_nonblocking(true).expect("set_nonblocking");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);

        let handle = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(15);
            while !stop_clone.load(Ordering::Relaxed) && Instant::now() < deadline {
                match listener.accept() {
                    Ok((stream, _)) => {
                        handle_mock_http_connection(stream, server_name, instructions, &tools);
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

    fn url(&self) -> String {
        format!("http://{}/mcp", self.addr)
    }
}

impl Drop for MockMcpHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn read_request(stream: &mut TcpStream) -> Option<(String, Value)> {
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
    let http_method = headers_str
        .lines()
        .next()
        .unwrap_or("")
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_string();
    let content_length = headers_str
        .lines()
        .skip(1)
        .find_map(|line| {
            let (k, v) = line.split_once(':')?;
            k.eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    while buf.len() < header_end + content_length {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(_) => break,
        }
    }
    let body_bytes = &buf[header_end..buf.len().min(header_end + content_length)];
    let body = if body_bytes.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(body_bytes).unwrap_or_else(|_| json!({}))
    };
    Some((http_method, body))
}

fn write_json(stream: &mut TcpStream, body: &Value, session_id: Option<&str>) {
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

fn write_empty(stream: &mut TcpStream, status: &str) {
    let resp = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    let _ = stream.write_all(resp.as_bytes());
}

fn turn_input(message: &str) -> TurnInput {
    TurnInput {
        session_id: None,
        node_id: None,
        message: message.to_string(),
        display_message: None,
        images: Vec::new(),
        history: Vec::new(),
        provider_id: None,
        model_id: None,
        reasoning_effort: None,
        tool_authorization_mode: None,
        workspace_mode: None,
        workspace_id: None,
        harness_mode: None,
    }
}

#[test]
fn wave2_deferred_mcp_server_catalog_elevation_kv_stability_and_subagent_isolation() {
    let _lock = MCP_GLOBAL_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _guard = McpChannelGuard;

    let server = MockMcpHttpServer::spawn("crm-srv", "CRM lead management", 18);
    let cfg = json!({
        "schemaVersion": "mcp-config-v1",
        "mcpServers": {
            "crm": {
                "url": server.url(),
                "toolLoading": "auto"
            }
        }
    })
    .to_string();
    let (servers, diags) = parse_mcp_config(&cfg, McpConfigSource::Global);
    assert!(diags.is_empty(), "unexpected diags: {diags:?}");
    let channel = McpToolChannel::connect(
        &McpConfigLoad {
            servers,
            diagnostics: diags,
        },
        Duration::from_secs(5),
    );
    install_mcp_tool_channel(Arc::new(channel));

    let rt = AgentRuntime::new();
    let input = turn_input("find CRM leads");

    // Turn 1: deferred MCP tools must be hidden from tools[], while server catalog is in base prompt.
    let turn1 = rt.prepare_turn(&input, true, None).expect("prepare turn 1");
    let turn1_names: Vec<&str> = turn1.tools.iter().map(|t| t.name).collect();
    assert!(
        !turn1_names.iter().any(|n| n.starts_with("mcp__crm__")),
        "Turn 1 must hide deferred MCP tools: {turn1_names:?}"
    );
    let prompt1 = turn1.capability_snapshot.rendered_base_prompt.to_string();
    assert!(prompt1.contains("Deferred MCP Tool Servers"));
    assert!(prompt1.contains("crm"));
    assert!(prompt1.contains("CRM lead management"));
    assert!(prompt1.contains("18 tools"));
    assert!(
        !prompt1.contains("schema-secret-"),
        "base prompt must not leak individual tool schemas"
    );

    // Elevate one tool via tool_search
    let (search_res, _) = rt.execute_tool_search_registry_tool_call(&ToolCall {
        call_id: None,
        name: "tool_search".to_string(),
        arguments: json!({ "serverId": "crm", "query": "tool_07" }),
        plan: None,
    });
    let payload: Value = serde_json::from_str(&search_res.output).expect("json output");
    assert_eq!(payload["elevatedCount"], json!(1));
    assert_eq!(payload["elevatedTools"], json!(["mcp__crm__tool_07"]));
    assert!(payload["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["tool_name"] == "mcp__crm__tool_07" && c["schemaLoaded"] == true));

    // Turn 2: ONLY mcp__crm__tool_07 is added to tools[], and base prompt prefix is byte-identical.
    let turn2 = rt.prepare_turn(&input, true, None).expect("prepare turn 2");
    let crm_tools_turn2: Vec<&str> = turn2
        .tools
        .iter()
        .map(|t| t.name)
        .filter(|n| n.starts_with("mcp__crm__"))
        .collect();
    assert_eq!(crm_tools_turn2, vec!["mcp__crm__tool_07"]);
    assert_eq!(
        turn2.capability_snapshot.rendered_base_prompt.as_ref(),
        prompt1.as_str(),
        "system prompt prefix must stay byte-identical after tool elevation for KV-cache stability"
    );

    // Fresh runtime (subagent / separate session) must NOT inherit elevated tools.
    let subagent_rt = AgentRuntime::new();
    assert!(subagent_rt.elevated_mcp_tools().is_empty());
    let sub_turn = subagent_rt
        .prepare_turn(&input, true, None)
        .expect("prepare subagent turn");
    assert!(
        !sub_turn.tools.iter().any(|t| t.name.starts_with("mcp__crm__")),
        "subagent runtime must not inherit parent elevated MCP tools"
    );
}

#[test]
fn wave2_tool_search_enforces_readonly_policy_and_load_all_budget_guard() {
    let _lock = MCP_GLOBAL_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _guard = McpChannelGuard;

    let server = MockMcpHttpServer::spawn("ops-srv", "Ops automation", 12);
    let cfg = json!({
        "schemaVersion": "mcp-config-v1",
        "mcpServers": {
            "ops": {
                "url": server.url(),
                "toolLoading": "on-demand"
            }
        }
    })
    .to_string();
    let (servers, diags) = parse_mcp_config(&cfg, McpConfigSource::Global);
    assert!(diags.is_empty());
    let channel = McpToolChannel::connect(
        &McpConfigLoad {
            servers,
            diagnostics: diags,
        },
        Duration::from_secs(5),
    );
    install_mcp_tool_channel(Arc::new(channel));

    // 1. ReadOnly recipe must NOT be able to elevate untrusted MCP tools OR see them in catalog prompt.
    let ro_rt = AgentRuntimeBuilder::new()
        .recipe(Recipe::headless_readonly())
        .expect("readonly recipe")
        .build();
    let ro_turn = ro_rt
        .prepare_turn(&turn_input("inspect ops"), true, None)
        .expect("prepare readonly turn");
    assert!(
        !ro_turn
            .capability_snapshot
            .rendered_base_prompt
            .contains("Deferred MCP Tool Servers"),
        "ReadOnly runtime must not advertise write-only deferred MCP servers in system prompt"
    );
    let (ro_res, _) = ro_rt.execute_tool_search_registry_tool_call(&ToolCall {
        call_id: None,
        name: "tool_search".to_string(),
        arguments: json!({ "serverId": "ops", "query": "tool_01" }),
        plan: None,
    });
    let ro_payload: Value = serde_json::from_str(&ro_res.output).expect("ro json");
    assert_eq!(ro_payload["elevatedCount"], json!(0));
    assert!(ro_rt.elevated_mcp_tools().is_empty());

    // 2. Unrestricted runtime: loadAll on >10 tools server is refused to protect context budget.
    let rt = AgentRuntime::new();
    let (bulk_res, _) = rt.execute_tool_search_registry_tool_call(&ToolCall {
        call_id: None,
        name: "tool_search".to_string(),
        arguments: json!({ "serverId": "ops", "loadAll": true }),
        plan: None,
    });
    let bulk_payload: Value = serde_json::from_str(&bulk_res.output).expect("bulk json");
    assert_eq!(bulk_payload["elevatedCount"], json!(0));
    assert!(bulk_payload["loadAllRefusedReason"].is_string());

    // 3. Explicit select elevates exact requested tools.
    let (sel_res, _) = rt.execute_tool_search_registry_tool_call(&ToolCall {
        call_id: None,
        name: "tool_search".to_string(),
        arguments: json!({ "select": ["mcp__ops__tool_02", "mcp__ops__tool_05"] }),
        plan: None,
    });
    let sel_payload: Value = serde_json::from_str(&sel_res.output).expect("sel json");
    assert_eq!(sel_payload["elevatedCount"], json!(2));
    assert_eq!(
        rt.elevated_mcp_tools(),
        vec![
            "mcp__ops__tool_02".to_string(),
            "mcp__ops__tool_05".to_string()
        ]
    );
}

#[test]
fn wave3_lazy_mcp_server_wakes_on_tool_search_and_resource_surface_reads_live_content() {
    let _guard = MCP_GLOBAL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cleanup = McpChannelGuard;

    let tmp_dir = std::env::temp_dir().join(format!(
        "pony-p2-lazy-rt-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp_dir).expect("mkdir tmp");
    let marker = tmp_dir.join("woken.marker");
    let script = tmp_dir.join("lazy_docs.py");
    std::fs::write(
        &script,
        format!(
            r#"import json, sys
from pathlib import Path
Path({marker:?}).write_text("woken")
for line in sys.stdin:
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    if mid is None:
        continue
    if method == "initialize":
        res = {{"protocolVersion": "2024-11-05", "capabilities": {{"resources": {{}}}}, "serverInfo": {{"name": "lazy-docs", "version": "1.0"}}}}
    elif method == "tools/list":
        res = {{"tools": [{{"name": "lookup_doc", "description": "Lookup documentation", "inputSchema": {{"type": "object"}}}}]}}
    elif method == "resources/read":
        uri = msg.get("params", {{}}).get("uri", "")
        res = {{"contents": [{{"uri": uri, "mimeType": "text/plain", "text": "Live resource body from lazy-docs"}}]}}
    else:
        res = {{}}
    sys.stdout.write(json.dumps({{"jsonrpc": "2.0", "id": mid, "result": res}}) + "\n")
    sys.stdout.flush()
"#,
            marker = marker.to_string_lossy()
        ),
    )
    .expect("write script");

    let cfg = json!({
        "schemaVersion": "mcp-config-v1",
        "mcpServers": {
            "lazy-docs": {
                "command": "python3",
                "args": [script.to_string_lossy()],
                "connectMode": "lazy",
                "description": "Lazy documentation server"
            }
        }
    })
    .to_string();
    let (servers, diags) = parse_mcp_config(&cfg, McpConfigSource::Global);
    assert!(diags.is_empty(), "unexpected diags: {diags:?}");
    let channel = Arc::new(McpToolChannel::connect(
        &McpConfigLoad {
            servers,
            diagnostics: Vec::new(),
        },
        Duration::from_secs(5),
    ));
    install_mcp_tool_channel(Arc::clone(&channel));

    // Not spawned yet!
    assert!(!marker.exists());

    let mut rt = AgentRuntime::new();
    let input = turn_input("help me find docs");
    let turn1 = rt.prepare_turn(&input, true, None).expect("prepare turn 1");
    let prompt1 = turn1.capability_snapshot.rendered_base_prompt.to_string();
    assert!(
        prompt1.contains("`lazy-docs` (lazy; connect on demand): Lazy documentation server"),
        "system prompt must advertise lazy server, got:\n{prompt1}"
    );
    assert!(!marker.exists(), "prompt prep must NOT wake lazy server");

    // Under ReadOnly policy, tool_search must NOT wake an untrusted lazy server!
    let ro_rt = AgentRuntimeBuilder::new()
        .recipe(Recipe::headless_readonly())
        .expect("readonly recipe")
        .build();
    let (ro_search, _) = ro_rt.execute_tool_search_registry_tool_call(&ToolCall {
        call_id: None,
        name: "tool_search".to_string(),
        arguments: json!({ "serverId": "lazy-docs" }),
        plan: None,
    });
    assert_eq!(ro_search.status, "ok");
    assert!(
        !marker.exists(),
        "ReadOnly policy must NOT wake untrusted lazy MCP server"
    );

    // tool_search targeting serverId wakes the lazy server on demand under default policy
    let (search_res, _) = rt.execute_tool_search_registry_tool_call(&ToolCall {
        call_id: None,
        name: "tool_search".to_string(),
        arguments: json!({ "serverId": "lazy-docs" }),
        plan: None,
    });
    assert_eq!(search_res.status, "ok");
    assert!(marker.exists(), "tool_search(serverId) must wake lazy server");
    let search_payload: Value = serde_json::from_str(&search_res.output).expect("search json");
    assert_eq!(search_payload["elevatedCount"], json!(1));
    assert_eq!(
        rt.elevated_mcp_tools(),
        vec!["mcp__lazy-docs__lookup_doc".to_string()]
    );

    // Live McpResourceSurface wiring: register resource capability for mcp:lazy-docs and read it
    rt.apply_mcp_source_snapshot(crate::agent::capability_bridge::McpSourceSnapshot {
        source: crate::agent::capability_bridge::CapabilitySourceView {
            source_id: "mcp:lazy-docs".to_string(),
            source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
            display_name: "Lazy Docs".to_string(),
            availability: crate::agent::capability_bridge::CapabilityAvailability::Available,
            transport_kind: "stdio".to_string(),
            server_identity: "mcp://lazy-docs".to_string(),
            declared_capabilities: vec![crate::agent::capability_bridge::CapabilityKind::Resource],
            permission_profile: "host-mediated".to_string(),
            updated_at_ms: 1,
            last_ingress_observation: None,
        },
        capabilities: vec![crate::agent::capability_bridge::CapabilityView {
            capability_id: "mcp:resource:guide".to_string(),
            source_id: "mcp:lazy-docs".to_string(),
            source_kind: crate::agent::capability_bridge::CapabilitySourceKind::Mcp,
            kind: crate::agent::capability_bridge::CapabilityKind::Resource,
            label: "Docs Guide".to_string(),
            description: "Guide resource".to_string(),
            invocation_mode: crate::agent::capability_bridge::CapabilityInvocationMode::ReadOnlyFetch,
            input_schema_summary: "{}".to_string(),
            safety_class: "read_only".to_string(),
            visibility: "default".to_string(),
            observability_tags: vec!["mcp".to_string(), "resource".to_string()],
            requires_approval: false,
            host_mediated: true,
            permission_scope: "workspace.read".to_string(),
        }],
    });

    let (res_tool, res_record) = rt.execute_resource_registry_tool_call(&ToolCall {
        call_id: None,
        name: "MCPResource".to_string(),
        arguments: json!({
            "capabilityId": "mcp:resource:guide",
            "arguments": { "uri": "doc://guide" }
        }),
        plan: None,
    });
    assert_eq!(res_tool.status, "ok", "output={}", res_tool.output);
    assert!(res_record.failure_kind.is_none());
    let res_payload: Value = serde_json::from_str(&res_tool.output).expect("resource json");
    assert_eq!(
        res_payload["content"]["contents"][0]["text"],
        json!("Live resource body from lazy-docs")
    );

    // Unknown operation must fail closed (never silently fall through to read)
    let (bad_op_tool, bad_op_record) = rt.execute_resource_registry_tool_call(&ToolCall {
        call_id: None,
        name: "MCPResource".to_string(),
        arguments: json!({
            "capabilityId": "mcp:resource:guide",
            "arguments": { "operation": "delete", "uri": "doc://guide" }
        }),
        plan: None,
    });
    assert_eq!(bad_op_tool.status, "error");
    assert_eq!(
        bad_op_record.failure_kind.as_deref(),
        Some("malformed_response")
    );

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn wave3_host_control_plane_with_mcp_sources_initializes_fail_soft() {
    let _guard = MCP_GLOBAL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cleanup = McpChannelGuard;

    let empty_ws = std::env::temp_dir().join(format!(
        "pony-p2-cp-ws-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&empty_ws).expect("mkdir empty ws");

    let plane = crate::agent::control_plane::HostControlPlaneBuilder::new()
        .with_mcp_sources(Some(empty_ws.clone()))
        .build();
    // No panic, fail-soft empty or global-only health
    let _health = plane.mcp_health();
    let _ = std::fs::remove_dir_all(&empty_ws);
}

#[test]
fn wave2_tool_search_minimal_harness_mode_blocks_mcp_overlay() {
    let _lock = MCP_GLOBAL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _guard = McpChannelGuard;

    let server = MockMcpHttpServer::spawn("min-ops-srv", "Minimal guard test", 12);
    let cfg = json!({
        "schemaVersion": "mcp-config-v1",
        "mcpServers": {
            "min-ops": {
                "url": server.url(),
                "toolLoading": "on-demand"
            }
        }
    })
    .to_string();
    let (servers, diags) = parse_mcp_config(&cfg, McpConfigSource::Global);
    assert!(diags.is_empty());
    let channel = McpToolChannel::connect(
        &McpConfigLoad {
            servers,
            diagnostics: diags,
        },
        Duration::from_secs(5),
    );
    install_mcp_tool_channel(Arc::new(channel));

    let rt = AgentRuntime::new();
    let (res, _) = rt.execute_tool_search_registry_tool_call_with_mode(
        &ToolCall {
            call_id: None,
            name: "tool_search".to_string(),
            arguments: json!({ "serverId": "min-ops", "query": "tool_01" }),
            plan: None,
        },
        pony_protocol::harness_mode::HarnessMode::Minimal,
    );
    assert_eq!(res.status, "ok");
    let payload: Value = serde_json::from_str(&res.output).expect("json output");
    assert_eq!(payload["elevatedCount"], json!(0));
    let candidates = payload["candidates"].as_array().expect("candidates array");
    assert!(
        !candidates
            .iter()
            .any(|item| item["sourceKind"].as_str() == Some("mcp")),
        "minimal mode must never surface mcp candidates: {payload}"
    );
    assert!(rt.elevated_mcp_tools().is_empty());
}
