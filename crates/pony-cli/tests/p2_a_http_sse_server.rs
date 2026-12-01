//! P2-A 端到端真实 TCP HTTP/SSE 控制面集成测试。
//!
//! 覆盖：
//! 1. 非 loopback 无 Bearer Token 强制 fail-closed 拒绝绑定；
//! 2. Bearer Token 鉴权（缺省/错误 401，正确 200，`/health` 探活）；
//! 3. 会话创建、权威 7 态快照、级联取消（父+子会话同时置位并推送 Decision 级 SSE）；
//! 4. 幂等双投递信箱（`silent_inject` / `wake_execute` + 重复 `delivery_id` 不重复入队 + `?drain=true`）；
//! 5. 分级 SSE 事件流（`?min_tier=decision` 仅收决策事件、`Last-Event-ID` 断线重放、优雅停机）；
//! 6. 请求体超限 `413 Payload Too Large` 与审批回传路由。

use pony_agent_core::agent::control_plane::HostControlPlaneBuilder;
use pony_agent_core::agent::runtime::AgentRuntimeBuilder;
use pony_agent_core::agent::session::SessionStore;
use pony_cli::http_server::{HttpControlPlaneServer, HttpServerConfig};
use pony_protocol::attention::EventAttentionTier;
use serde_json::{json, Value};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

fn make_test_plane() -> Arc<pony_agent_core::agent::control_plane::HostControlPlane> {
    let runtime = AgentRuntimeBuilder::new()
        .session_store(SessionStore::memory_only())
        .build();
    Arc::new(HostControlPlaneBuilder::new().runtime(runtime).build())
}

async fn send_http_request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&str>,
) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).await.expect("connect server");
    let body_bytes = body.unwrap_or("");
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
        body_bytes.len()
    );
    if let Some(tok) = token {
        req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(body_bytes);
    stream.write_all(req.as_bytes()).await.expect("write req");
    stream.flush().await.expect("flush req");

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.expect("read resp");
    let text = String::from_utf8_lossy(&raw).to_string();
    let (head, resp_body) = text
        .split_once("\r\n\r\n")
        .expect("valid HTTP response with header/body separator");
    let status_line = head.lines().next().expect("status line");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status");
    (status, resp_body.to_string())
}

#[tokio::test]
async fn p2_a_non_loopback_without_token_fails_closed() {
    let plane = make_test_plane();
    let cfg = HttpServerConfig {
        bind_addr: SocketAddr::new(IpAddr::from([0, 0, 0, 0]), 0),
        bearer_token: None,
        ..HttpServerConfig::loopback(0)
    };
    let err = HttpControlPlaneServer::bind(plane, cfg)
        .await
        .expect_err("non-loopback without token must fail closed");
    assert!(
        err.contains("refusing to bind non-loopback"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn p2_a_auth_sessions_mailbox_cancel_and_body_limit() {
    let plane = make_test_plane();
    let token = "secret-p2-token";
    let cfg = HttpServerConfig::loopback(0)
        .with_bearer_token(Some(token.to_string()))
        .with_max_body_bytes(2048);
    let handle = HttpControlPlaneServer::bind(Arc::clone(&plane), cfg)
        .await
        .expect("bind server");
    let addr = handle.local_addr();

    // 1. /health works without auth
    let (status, body) = send_http_request(addr, "GET", "/health", None, None).await;
    assert_eq!(status, 200);
    let v: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(v["status"], "ok");

    // 2. /v1/sessions rejects missing/wrong token
    let (status, _) = send_http_request(addr, "GET", "/v1/sessions", None, None).await;
    assert_eq!(status, 401);
    let (status, _) = send_http_request(addr, "GET", "/v1/sessions", Some("wrong"), None).await;
    assert_eq!(status, 401);

    // 3. Create session with valid token
    let (status, body) = send_http_request(
        addr,
        "POST",
        "/v1/sessions",
        Some(token),
        Some(r#"{"sessionId":"sess-p2-http"}"#),
    )
    .await;
    assert_eq!(status, 201);
    let created: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(created["sessionId"], "sess-p2-http");
    assert_eq!(created["state"]["state"], "idle");

    // 4. Dual-delivery mailbox with idempotent delivery_id
    let deliver_payload = json!({
        "deliveryId": "deliv-1",
        "mode": "silent_inject",
        "sender": "external-python-worker",
        "content": "background metric update"
    })
    .to_string();
    let (status, body) = send_http_request(
        addr,
        "POST",
        "/v1/sessions/sess-p2-http/mailbox",
        Some(token),
        Some(&deliver_payload),
    )
    .await;
    assert_eq!(status, 200);
    let first: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(first["deduplicated"], false);
    assert_eq!(first["should_wake"], false);
    assert_eq!(first["pending_inbox_len"], 1);

    // Duplicate delivery_id must be idempotent
    let (status, body) = send_http_request(
        addr,
        "POST",
        "/v1/sessions/sess-p2-http/mailbox",
        Some(token),
        Some(&deliver_payload),
    )
    .await;
    assert_eq!(status, 200);
    let second: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(second["deduplicated"], true);
    assert_eq!(second["message_id"], first["message_id"]);
    assert_eq!(second["pending_inbox_len"], 1);

    // Drain mailbox
    let (status, body) = send_http_request(
        addr,
        "GET",
        "/v1/sessions/sess-p2-http/mailbox?drain=true",
        Some(token),
        None,
    )
    .await;
    assert_eq!(status, 200);
    let drained: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(drained["drained"], true);
    assert_eq!(drained["messages"].as_array().map(Vec::len), Some(1));

    // 5. Cascade cancel via HTTP updates parent + child sessions
    let _child = plane
        .cancel_tree()
        .attach_child_session("sess-p2-http", "sess-p2-child");
    let (status, body) = send_http_request(
        addr,
        "POST",
        "/v1/sessions/sess-p2-http/cancel",
        Some(token),
        None,
    )
    .await;
    assert_eq!(status, 200);
    let cancel_res: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(cancel_res["cancelledNodes"], 2);
    assert_eq!(cancel_res["state"]["state"], "interrupted");
    assert!(plane.cancel_tree().is_session_cancelled("sess-p2-child"));

    // 6. Oversized payload rejected with 413
    let huge = format!(r#"{{"content":"{}"}}"#, "x".repeat(4096));
    let (status, _) = send_http_request(
        addr,
        "POST",
        "/v1/sessions/sess-p2-http/mailbox",
        Some(token),
        Some(&huge),
    )
    .await;
    assert_eq!(status, 413);

    // 7. Approvals endpoint returns 409 on unknown requestId (clean JSON error)
    let (status, body) = send_http_request(
        addr,
        "POST",
        "/v1/sessions/sess-p2-http/approvals",
        Some(token),
        Some(r#"{"requestId":"missing-req","decision":"approve","expectedVersion":1}"#),
    )
    .await;
    assert_eq!(status, 409);
    let err_v: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(err_v["error"]["code"], "approval_failed");

    handle.shutdown().await;
}

#[tokio::test]
async fn p2_a_sse_tiered_filtering_and_last_event_id_replay() {
    let plane = make_test_plane();
    let cfg = HttpServerConfig::loopback(0)
        .with_heartbeat_interval(Duration::from_secs(30));
    let handle = HttpControlPlaneServer::bind(Arc::clone(&plane), cfg)
        .await
        .expect("bind server");
    let addr = handle.local_addr();
    let sid = "sess-sse-tier";

    // Pre-publish 3 events across tiers into event_bus
    plane.event_bus().publish_control_event(
        sid,
        "debug:detail",
        "evt-1",
        EventAttentionTier::Detail,
        &json!({"n": 1}),
    );
    plane.event_bus().publish_control_event(
        sid,
        "step:milestone",
        "evt-2",
        EventAttentionTier::Milestone,
        &json!({"n": 2}),
    );
    plane.event_bus().publish_control_event(
        sid,
        "approval:needed",
        "evt-3",
        EventAttentionTier::Decision,
        &json!({"n": 3}),
    );

    // Connect SSE with min_tier=decision: should receive evt-3 (replayed), NOT evt-1 or evt-2
    let stream = TcpStream::connect(addr).await.expect("connect sse");
    let (reader_half, mut writer_half) = stream.into_split();
    writer_half
        .write_all(
            format!(
                "GET /v1/sessions/{sid}/events?min_tier=decision HTTP/1.1\r\nHost: {addr}\r\nAccept: text/event-stream\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .expect("write sse req");
    writer_half.flush().await.expect("flush");

    let mut reader = BufReader::new(reader_half);
    let mut collected = String::new();
    let mut line = String::new();
    // Read until we see `: connected` (all replayed events precede `: connected`)
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            line.clear();
            let n = reader.read_line(&mut line).await.expect("read line");
            assert!(n > 0, "unexpected EOF before connected");
            collected.push_str(&line);
            if line.trim() == ": connected" {
                break;
            }
        }
    })
    .await
    .expect("receive replayed decision SSE");

    assert!(collected.contains("200 OK"), "expected 200 OK: {collected}");
    assert!(collected.contains("text/event-stream"));
    assert!(collected.contains("id: evt-3"));
    assert!(!collected.contains("id: evt-1"));
    assert!(!collected.contains("id: evt-2"));

    // Now publish a live Detail event (should be filtered out) and a live Decision event (should arrive)
    plane.event_bus().publish_control_event(
        sid,
        "live:detail",
        "evt-4",
        EventAttentionTier::Detail,
        &json!({"n": 4}),
    );
    plane.event_bus().publish_control_event(
        sid,
        "live:decision",
        "evt-5",
        EventAttentionTier::Decision,
        &json!({"n": 5}),
    );

    let mut live_buf = String::new();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            line.clear();
            let n = reader.read_line(&mut line).await.expect("read live line");
            assert!(n > 0, "unexpected EOF waiting for evt-5");
            live_buf.push_str(&line);
            if live_buf.contains("id: evt-5") && line == "\n" {
                break;
            }
        }
    })
    .await
    .expect("receive live decision SSE");

    assert!(live_buf.contains("event: live:decision"));
    assert!(!live_buf.contains("evt-4"));

    // Verify Last-Event-ID=evt-2 with min_tier=detail replays evt-3, evt-4, evt-5 only
    let stream2 = TcpStream::connect(addr).await.expect("connect sse 2");
    let (r2, mut w2) = stream2.into_split();
    w2.write_all(
        format!(
            "GET /v1/sessions/{sid}/events?min_tier=detail HTTP/1.1\r\nHost: {addr}\r\nLast-Event-ID: evt-2\r\n\r\n"
        )
        .as_bytes(),
    )
    .await
    .expect("write req 2");
    w2.flush().await.expect("flush 2");

    let mut reader2 = BufReader::new(r2);
    let mut replay_buf = String::new();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            line.clear();
            let n = reader2.read_line(&mut line).await.expect("read line 2");
            assert!(n > 0);
            replay_buf.push_str(&line);
            if line.trim() == ": connected" {
                break;
            }
        }
    })
    .await
    .expect("replay after Last-Event-ID");

    assert!(!replay_buf.contains("id: evt-1"));
    assert!(!replay_buf.contains("id: evt-2"));
    assert!(replay_buf.contains("id: evt-3"));
    assert!(replay_buf.contains("id: evt-4"));
    assert!(replay_buf.contains("id: evt-5"));

    drop(reader);
    drop(writer_half);
    drop(reader2);
    drop(w2);
    handle.shutdown().await;
}
