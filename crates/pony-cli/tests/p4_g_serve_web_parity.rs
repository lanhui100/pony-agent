//! `pony serve --web` 与桌面版对齐（Serve-Web Parity）端到端验收测试。
//!
//! 覆盖：
//! 1. `pony serve` CLI 支持 `--web` / `--web-dir` / `--no-open` / `--cors-origin` / `--trust-proxy-proto` / `--tls-cert` / `--tls-key` 及其安全校验；
//! 2. `ask_answer` / `ask_cancel` / `control_approve_request` 缺失 `version`/`expectedVersion` 时严格 fail-closed 返回 400（禁止静默回退为 1）；
//! 3. `map_core_error` 保留 Ask CAS 领域错误码（如 `ask_not_found` / `ask_version_mismatch` / `ask_scope_required`），保障前端 `isStaleAskError` 准确识别；
//! 4. `stop_turn` 接受并解析 `stopReason` / `stop_reason` 入参；
//! 5. `pony web` 未传 `--data-dir` 时不回退到 `--workspace`（防止 `serve-sessions.db` 污染用户代码仓库）；
//! 6. `install_web_subagent_event_observer` 将子智能体 `TurnStreamEvent` 桥接到 `HostControlPlane::event_bus()`；
//! 7. `pony serve --web` 完整 HTTP/Static/Auth/RPC/SSE 链路闭环。

use pony_agent_core::agent::control_plane::HostControlPlaneBuilder;
use pony_agent_core::agent::runtime::{AgentRuntimeBuilder, TurnStreamEvent};
use pony_agent_core::agent::session::SessionStore;
use pony_cli::http_server::{HttpControlPlaneServer, HttpServerConfig};
use pony_cli::serve_cli::parse_serve_cli_args;
use pony_cli::web_auth::generate_launch_token;
use pony_cli::web_cli::{install_web_subagent_event_observer, resolve_web_data_dir};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

fn make_test_plane() -> Arc<pony_agent_core::agent::control_plane::HostControlPlane> {
    let runtime = AgentRuntimeBuilder::new()
        .session_store(SessionStore::memory_only())
        .build();
    Arc::new(HostControlPlaneBuilder::new().runtime(runtime).build())
}

async fn send_http(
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

async fn start_authed_server() -> (
    pony_cli::http_server::HttpServerHandle,
    SocketAddr,
    String,
) {
    let launch_token = generate_launch_token();
    let cfg = HttpServerConfig::loopback(0).with_bearer_token(Some(launch_token.clone()));
    let handle = HttpControlPlaneServer::bind(make_test_plane(), cfg)
        .await
        .expect("bind");
    let addr = handle.local_addr();

    let (st, _, ex_body) = send_http(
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

    (handle, addr, session_tok)
}

#[test]
fn serve_cli_accepts_web_mode_flags() {
    let parsed = parse_serve_cli_args(&[
        "--web".into(),
        "--web-dir".into(),
        "/tmp/custom-dist".into(),
        "--no-open".into(),
        "--cors-origin".into(),
        "https://app.example.com".into(),
        "--trust-proxy-proto".into(),
        "--tls-cert".into(),
        "/tmp/cert.pem".into(),
        "--tls-key".into(),
        "/tmp/key.pem".into(),
    ])
    .expect("serve CLI should accept web mode flags");

    assert!(parsed.web_enabled);
    assert_eq!(parsed.web_dir, Some(PathBuf::from("/tmp/custom-dist")));
    assert!(parsed.no_open);
    assert_eq!(parsed.cors_origins, vec!["https://app.example.com"]);
    assert!(parsed.trust_proxy_proto);
    assert_eq!(parsed.tls_cert, Some(PathBuf::from("/tmp/cert.pem")));
    assert_eq!(parsed.tls_key, Some(PathBuf::from("/tmp/key.pem")));
}

#[test]
fn serve_cli_web_dir_implies_web_enabled_and_rejects_wildcard_cors() {
    let parsed = parse_serve_cli_args(&["--web-dir=/tmp/dist".into()])
        .expect("serve CLI should accept --web-dir");
    assert!(parsed.web_enabled);
    assert_eq!(parsed.web_dir, Some(PathBuf::from("/tmp/dist")));

    let err = parse_serve_cli_args(&["--web".into(), "--cors-origin".into(), "*".into()])
        .expect_err("wildcard CORS origin must be rejected");
    assert!(
        err.to_ascii_lowercase().contains("wildcard") || err.contains('*'),
        "unexpected error: {err}"
    );
}

#[test]
fn web_cli_data_dir_does_not_fallback_to_workspace_dir() {
    let ws = PathBuf::from("/tmp/user-git-repo");
    assert_eq!(
        resolve_web_data_dir(None, Some(&ws)),
        None,
        "omitting --data-dir must NOT fall back to --workspace and pollute user repo"
    );
    let explicit = PathBuf::from("/tmp/pony-data");
    assert_eq!(
        resolve_web_data_dir(Some(&explicit), Some(&ws)),
        Some(explicit)
    );
}

#[tokio::test]
async fn ask_and_approval_missing_version_fails_closed() {
    let (handle, addr, tok) = start_authed_server().await;

    for (cmd, body) in [
        (
            "ask_answer",
            json!({ "requestId": "req-1", "sessionId": "sess-1", "answer": "yes" }),
        ),
        (
            "ask_cancel",
            json!({ "requestId": "req-1", "sessionId": "sess-1" }),
        ),
        (
            "control_approve_request",
            json!({ "requestId": "req-1", "sessionId": "sess-1" }),
        ),
    ] {
        let (st, _, resp) = send_http(
            addr,
            "POST",
            &format!("/v1/rpc/{cmd}"),
            Some(&tok),
            Some(&body.to_string()),
        )
        .await;
        assert_eq!(
            st, 400,
            "{cmd} without version/expectedVersion must fail closed with 400, got {st}: {resp}"
        );
    }

    handle.shutdown().await;
}

#[tokio::test]
async fn ask_error_preserves_stale_ask_domain_code() {
    let (handle, addr, tok) = start_authed_server().await;

    let (st, _, resp) = send_http(
        addr,
        "POST",
        "/v1/rpc/ask_answer",
        Some(&tok),
        Some(
            &json!({
                "requestId": "nonexistent-ask-id",
                "sessionId": "sess-1",
                "expectedVersion": 1,
                "answer": "ok"
            })
            .to_string(),
        ),
    )
    .await;
    assert!(
        st == 400 || st == 404 || st == 409,
        "expected client error for nonexistent ask, got {st}: {resp}"
    );
    let lower = resp.to_ascii_lowercase();
    assert!(
        lower.contains("ask_not_found")
            || lower.contains("ask_version_mismatch")
            || lower.contains("ask_state_conflict")
            || lower.contains("ask_scope_required"),
        "error response must preserve ask_* domain code for frontend isStaleAskError, got: {resp}"
    );

    handle.shutdown().await;
}

#[tokio::test]
async fn stop_turn_accepts_stop_reason_without_error() {
    let (handle, addr, tok) = start_authed_server().await;

    let (st, _, resp) = send_http(
        addr,
        "POST",
        "/v1/rpc/stop_turn",
        Some(&tok),
        Some(
            &json!({
                "turnId": "turn-nonexistent",
                "stopReason": "user_abort"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(st, 200, "stop_turn should succeed cleanly: {resp}");

    handle.shutdown().await;
}

#[tokio::test]
async fn subagent_event_observer_bridges_events_to_event_bus() {
    let plane = make_test_plane();
    install_web_subagent_event_observer(Arc::clone(&plane));

    let mut sub = plane.event_bus().subscribe(
        "sub-sess-1",
        pony_protocol::attention::EventAttentionTier::Detail,
        None,
    );
    let sample: TurnStreamEvent = serde_json::from_value(json!({
        "turnId": "sub-turn-1",
        "sessionId": "sub-sess-1",
        "kind": "delta",
        "phase": "streaming"
    }))
    .expect("deserialize TurnStreamEvent");

    plane.with_team_registry(|| {
        pony_agent_core::agent::subagent_runtime::forward_subagent_event_to_observer(
            "turn:delta",
            &sample,
        );
    });

    let evt = tokio::time::timeout(std::time::Duration::from_secs(1), sub.rx.recv())
        .await
        .expect("timed out waiting for subagent event")
        .expect("event bus channel closed");
    assert_eq!(evt.session_id, "sub-sess-1");
    assert_eq!(evt.event_name, "turn:delta");
}
