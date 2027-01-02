//! Phase 2 Wave 1 (`pony web` Desktop Parity) 端到端验收测试。
//!
//! 覆盖：
//! 1. 前端全部 `safeInvoke(...)` 字符串字面量命令在 `crates/pony-cli/src/web_rpc*.rs` 中均有映射；
//! 2. 流式图运行、协作模式、Goal/Budget、Jobs、Trace 及新增领域 RPC 命令均可分发（非 404）；
//! 3. `Device` 令牌在新增敏感/高危 RPC 上被 `403 forbidden_principal` 拦截；
//! 4. `pony web` CLI 接受 `--data-dir` 参数并正确解析为 `WebCliArgs.data_dir`。

use pony_agent_core::agent::control_plane::HostControlPlaneBuilder;
use pony_agent_core::agent::runtime::AgentRuntimeBuilder;
use pony_agent_core::agent::session::SessionStore;
use pony_cli::http_server::{HttpControlPlaneServer, HttpServerConfig};
use pony_cli::web_auth::generate_launch_token;
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

fn make_test_plane() -> Arc<pony_agent_core::agent::control_plane::HostControlPlane> {
    let runtime = AgentRuntimeBuilder::new()
        .session_store(SessionStore::memory_only())
        .build();
    Arc::new(HostControlPlaneBuilder::new().runtime(runtime).build())
}

async fn send_rpc(
    addr: SocketAddr,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&str>,
) -> (u16, HashMap<String, String>, String) {
    let mut stream = TcpStream::connect(addr).await.expect("connect");
    let payload = body.unwrap_or("");
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Length: {}\r\n",
        payload.len()
    );
    if body.is_some() {
        req.push_str("Content-Type: application/json\r\n");
    }
    if let Some(tok) = token {
        req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(payload);
    stream.write_all(req.as_bytes()).await.expect("write");
    stream.flush().await.expect("flush");

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.expect("read");
    let text = String::from_utf8_lossy(&raw).to_string();
    let (head, resp_body) = text.split_once("\r\n\r\n").expect("valid http");
    let mut lines = head.lines();
    let status: u16 = lines
        .next()
        .expect("status line")
        .split_whitespace()
        .nth(1)
        .expect("code")
        .parse()
        .expect("u16");
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    (status, headers, resp_body.to_string())
}

async fn start_server_and_exchange_token() -> (
    pony_cli::http_server::HttpServerHandle,
    SocketAddr,
    String,
    String,
) {
    let launch_token = generate_launch_token();
    let cfg = HttpServerConfig::loopback(0).with_bearer_token(Some(launch_token.clone()));
    let handle = HttpControlPlaneServer::bind(make_test_plane(), cfg)
        .await
        .expect("bind");
    let addr = handle.local_addr();

    let (st, _, ex_body) = send_rpc(
        addr,
        "POST",
        "/v1/auth/exchange",
        None,
        Some(&format!(r#"{{"token":"{launch_token}"}}"#)),
    )
    .await;
    assert_eq!(st, 200, "auth exchange failed: {ex_body}");
    let session_tok = serde_json::from_str::<Value>(&ex_body).unwrap()["sessionToken"]
        .as_str()
        .unwrap()
        .to_string();

    (handle, addr, launch_token, session_tok)
}

fn is_not_unknown_rpc(status: u16, body: &str) -> bool {
    if status != 404 {
        return true;
    }
    let parsed: Option<Value> = serde_json::from_str(body).ok();
    parsed
        .as_ref()
        .and_then(|v| v.pointer("/error/code"))
        .and_then(Value::as_str)
        != Some("unknown_rpc_command")
}

async fn assert_rpc_dispatched(addr: SocketAddr, token: &str, cmd: &str, args: Value) -> (u16, String) {
    let body_str = args.to_string();
    let (st, _, resp) = send_rpc(
        addr,
        "POST",
        &format!("/v1/rpc/{cmd}"),
        Some(token),
        Some(&body_str),
    )
    .await;
    assert!(
        is_not_unknown_rpc(st, &resp),
        "command '{cmd}' returned 404 unknown_rpc_command: {resp}"
    );
    (st, resp)
}

fn collect_frontend_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = fs::read_dir(dir).expect("read src dir");
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().and_then(|n| n.to_str()) == Some("__tests__") {
                continue;
            }
            collect_frontend_files(&path, out);
            continue;
        }
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        if matches!(ext, "ts" | "tsx" | "vue" | "js" | "jsx") {
            out.push(path);
        }
    }
}

fn skip_generic_params(bytes: &[u8], mut idx: usize) -> Option<usize> {
    if bytes.get(idx) != Some(&b'<') {
        return Some(idx);
    }
    let mut depth = 0usize;
    while idx < bytes.len() {
        match bytes[idx] {
            b'<' => depth += 1,
            b'>' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(idx + 1);
                }
            }
            _ => {}
        }
        idx += 1;
    }
    None
}

fn extract_safe_invoke_commands(content: &str, out: &mut BTreeSet<String>) {
    let needle = "safeInvoke";
    let bytes = content.as_bytes();
    let mut start = 0usize;
    while let Some(rel) = content[start..].find(needle) {
        let pos = start + rel;
        start = pos + needle.len();

        let prev_ok = pos == 0
            || !matches!(bytes[pos - 1], b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'$');
        if !prev_ok {
            continue;
        }

        let mut i = start;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let Some(after_gen) = skip_generic_params(bytes, i) else {
            continue;
        };
        i = after_gen;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if bytes.get(i) != Some(&b'(') {
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let quote = match bytes.get(i) {
            Some(&b'"') => b'"',
            Some(&b'\'') => b'\'',
            _ => continue,
        };
        i += 1;
        let cmd_start = i;
        while i < bytes.len() && bytes[i] != quote && bytes[i] != b'\n' {
            i += 1;
        }
        if bytes.get(i) != Some(&quote) {
            continue;
        }
        let cmd = &content[cmd_start..i];
        let valid = !cmd.is_empty()
            && cmd
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b':' | b'|' | b'.' | b'-'));
        if valid {
            out.insert(cmd.to_string());
        }
    }
}

fn collect_web_rpc_literals(src_dir: &Path) -> BTreeSet<String> {
    let mut mapped = BTreeSet::new();
    let entries = fs::read_dir(src_dir).expect("read crates/pony-cli/src");
    for entry in entries.flatten() {
        let path = entry.path();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if !name.starts_with("web_rpc") || !name.ends_with(".rs") {
            continue;
        }
        let text = fs::read_to_string(&path).expect("read web_rpc file");
        let bytes = text.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] != b'"' {
                i += 1;
                continue;
            }
            let start = i + 1;
            i = start;
            while i < bytes.len() && bytes[i] != b'"' {
                if bytes[i] == b'\\' {
                    i += 1;
                }
                i += 1;
            }
            if i < bytes.len() {
                if let Ok(lit) = std::str::from_utf8(&bytes[start..i]) {
                    mapped.insert(lit.to_string());
                }
            }
            i += 1;
        }
    }
    mapped
}

#[test]
fn parity_all_frontend_safe_invoke_commands_are_mapped_in_web_rpc() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let frontend_src = manifest_dir.join("../../src");
    let backend_src = manifest_dir.join("src");

    let mut files = Vec::new();
    collect_frontend_files(&frontend_src, &mut files);
    assert!(!files.is_empty(), "expected frontend source files under {}", frontend_src.display());

    let mut frontend_commands = BTreeSet::new();
    for file in &files {
        let content = fs::read_to_string(file).expect("read frontend file");
        extract_safe_invoke_commands(&content, &mut frontend_commands);
    }
    assert!(
        !frontend_commands.is_empty(),
        "expected to discover frontend safeInvoke commands"
    );

    let mapped_commands = collect_web_rpc_literals(&backend_src);
    let missing: Vec<&String> = frontend_commands
        .iter()
        .filter(|cmd| !mapped_commands.contains(*cmd))
        .collect();

    assert!(
        missing.is_empty(),
        "unmapped frontend safeInvoke commands in web_rpc*.rs ({}): {:?}",
        missing.len(),
        missing
    );
}

async fn verify_goal_and_budget_flow(addr: SocketAddr, tok: &str) {
    let session_id = "parity-goal-session";
    let (st, body) = assert_rpc_dispatched(
        addr,
        tok,
        "goal_create",
        json!({
            "sessionId": session_id,
            "objective": "Verify parity goal lifecycle",
            "maxGoalRounds": 2
        }),
    )
    .await;
    assert_eq!(st, 200, "goal_create failed: {body}");
    let created: Value = serde_json::from_str(&body).expect("goal_create json");
    let goal_id = created["goalId"]
        .as_str()
        .or_else(|| created["id"].as_str())
        .unwrap_or("goal-1");
    let revision = created["revision"].as_u64().unwrap_or(1);

    let (st, body) = assert_rpc_dispatched(
        addr,
        tok,
        "goal_budget_lines",
        json!({ "sessionId": session_id }),
    )
    .await;
    assert_eq!(st, 200, "goal_budget_lines failed: {body}");
    let budget: Value = serde_json::from_str(&body).expect("goal_budget_lines json");
    assert!(
        budget.get("perInputLine").is_some(),
        "goal_budget_lines missing perInputLine: {budget}"
    );
    assert!(
        budget.get("targetBudgetLine").is_some(),
        "goal_budget_lines missing targetBudgetLine: {budget}"
    );

    assert_rpc_dispatched(
        addr,
        tok,
        "goal_update",
        json!({
            "sessionId": session_id,
            "goalId": goal_id,
            "revision": revision,
            "action": "pause"
        }),
    )
    .await;
    assert_rpc_dispatched(
        addr,
        tok,
        "goal_command",
        json!({ "sessionId": session_id, "args": "status" }),
    )
    .await;
}

async fn verify_trace_rpc_flow(addr: SocketAddr, tok: &str) {
    let trace_commands = [
        ("append_frontend_trace_events", json!({ "events": [] })),
        ("query_frontend_trace_window", json!({})),
        ("query_frontend_stall_snapshots", json!({})),
        ("export_frontend_trace_json", json!({})),
        ("export_frontend_trace_chrome_trace", json!({})),
    ];
    for (cmd, args) in trace_commands {
        let (st, body) = assert_rpc_dispatched(addr, tok, cmd, args).await;
        assert_eq!(st, 200, "expected 200 for {cmd}, got {st}: {body}");
    }
}

#[tokio::test]
async fn parity_streaming_graph_run_and_domain_rpc_commands_not_404() {
    let (handle, addr, _launch_tok, session_tok) = start_server_and_exchange_token().await;

    let (st, body) = assert_rpc_dispatched(
        addr,
        &session_tok,
        "resolve_graph_run_submission_plan",
        json!({ "sessionId": "parity-s1" }),
    )
    .await;
    assert_eq!(st, 200, "resolve_graph_run_submission_plan failed: {body}");
    assert!(
        serde_json::from_str::<Value>(&body)
            .expect("json")
            .is_object(),
        "expected JSON object from resolve_graph_run_submission_plan"
    );

    for stream_cmd in [
        "start_graph_run_stream",
        "continue_graph_run_stream",
        "resume_graph_run_stream",
    ] {
        assert_rpc_dispatched(addr, &session_tok, stream_cmd, json!({})).await;
    }

    let (st, body) =
        assert_rpc_dispatched(addr, &session_tok, "collaboration_mode_get", json!({})).await;
    assert_eq!(st, 200, "collaboration_mode_get failed: {body}");
    assert_rpc_dispatched(
        addr,
        &session_tok,
        "collaboration_mode_set",
        json!({ "mode": "default" }),
    )
    .await;

    verify_goal_and_budget_flow(addr, &session_tok).await;

    for job_cmd in ["job_output", "job_kill"] {
        let (st, body) =
            assert_rpc_dispatched(addr, &session_tok, job_cmd, json!({ "sessionId": "" })).await;
        assert!(
            st == 400 || st == 500,
            "expected 400/500 fail-closed error for {job_cmd} with empty sessionId, got {st}: {body}"
        );
    }

    let non_404_commands = [
        "plan_mode_commit",
        "plan_mode_review",
        "ask_lifecycle_state",
        "graph_resume_ask",
        "usage_governance_summary",
        "inspect_capability",
        "inspect_capability_source",
        "checkout_history_node",
        "set_session_model_selection",
        "team_claim_task",
        "team_complete_task",
        "team_interrupt_agent",
        "team_requeue_settlements",
        "team_send_message",
        "import_attachment",
        "load_attachment_image_data_url",
        "fetch_provider_models",
        "get_service_api_key",
        "set_service_api_key",
        "save_delegation_pool",
    ];
    for cmd in non_404_commands {
        assert_rpc_dispatched(addr, &session_tok, cmd, json!({})).await;
    }

    verify_trace_rpc_flow(addr, &session_tok).await;

    let (st, body) = assert_rpc_dispatched(
        addr,
        &session_tok,
        "team_drain_settlements",
        json!({ "sessionId": "" }),
    )
    .await;
    assert_eq!(st, 200, "team_drain_settlements failed: {body}");
    let drained: Value = serde_json::from_str(&body).expect("team_drain_settlements json");
    for key in ["notices", "needsWakeup", "message", "displayText"] {
        assert!(
            drained.get(key).is_some(),
            "team_drain_settlements missing key '{key}': {drained}"
        );
    }

    handle.shutdown().await;
}

#[tokio::test]
async fn parity_device_principal_blocked_on_sensitive_new_rpc_commands() {
    let launch_token = generate_launch_token();
    let cfg = HttpServerConfig::loopback(0).with_bearer_token(Some(launch_token.clone()));
    let handle = HttpControlPlaneServer::bind(make_test_plane(), cfg)
        .await
        .expect("bind");
    let addr = handle.local_addr();

    let (st, _, body) = send_rpc(
        addr,
        "POST",
        "/v1/auth/connect",
        None,
        Some(&format!(
            r#"{{"token":"{launch_token}","deviceName":"ParityDevice"}}"#
        )),
    )
    .await;
    assert_eq!(st, 201, "device connect failed: {body}");
    let dev_tok = serde_json::from_str::<Value>(&body).unwrap()["deviceToken"]
        .as_str()
        .unwrap()
        .to_string();

    for cmd in [
        "get_service_api_key",
        "set_service_api_key",
        "save_delegation_pool",
        "fetch_provider_models",
        "collaboration_mode_set",
        "job_kill",
        "team_interrupt_agent",
        "import_attachment",
        "export_frontend_trace_json",
        "export_frontend_trace_chrome_trace",
    ] {
        let (st, _, resp) = send_rpc(
            addr,
            "POST",
            &format!("/v1/rpc/{cmd}"),
            Some(&dev_tok),
            Some("{}"),
        )
        .await;
        assert_eq!(st, 403, "expected 403 for device calling {cmd}, got {st}: {resp}");
        assert_eq!(
            serde_json::from_str::<Value>(&resp).unwrap()["error"]["code"],
            "forbidden_principal",
            "expected forbidden_principal for device calling {cmd}: {resp}"
        );
    }

    handle.shutdown().await;
}

#[test]
fn parity_web_cli_accepts_data_dir_flag() {
    let parsed = pony_cli::web_cli::parse_web_cli_args(&[
        "--data-dir".into(),
        "/tmp/test-data".into(),
    ])
    .expect("parse_web_cli_args should accept --data-dir");
    assert_eq!(parsed.data_dir, Some(PathBuf::from("/tmp/test-data")));
}
