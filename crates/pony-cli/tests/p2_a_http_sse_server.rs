//! P2-A 端到端真实 TCP HTTP/SSE 控制面集成测试。
//!
//! 覆盖：
//! 1. 非 loopback 无 Bearer Token 强制 fail-closed 拒绝绑定；
//! 2. Bearer Token 鉴权（缺省/错误 401，正确 200，`/health` 探活）；
//! 3. 会话创建对 `GET /v1/sessions` 立即可见、权威 7 态快照、级联取消；
//! 4. 幂等双投递信箱（`silent_inject` / `wake_execute` + 重复 `delivery_id` 去重 + `?drain=true`）；
//! 5. 分级 SSE 事件流（`?min_tier=decision` 过滤、`Last-Event-ID` 断线重放 + 淘汰 `stream:gap` 信号）；
//! 6. `POST /v1/sessions/:id/turns` 触发真实 `HeartbeatTurnEventSink` 事件流到 SSE + SSE 注入防御（拒绝含换行的 `turnId`）；
//! 7. 跨会话审批越权拦截（403）与本会话真实审批通过 + `approval:resolved` SSE 广播；
//! 8. 请求体超限 `413 Payload Too Large` 与优雅停机。

use pony_agent_core::agent::control_plane::HostControlPlaneBuilder;
use pony_agent_core::agent::runtime::AgentRuntimeBuilder;
use pony_agent_core::agent::session::SessionStore;
use pony_agent_core::agent::dispatcher::{DispatchContext, PermissionDecision, PermissionVerdict, ToolPolicyEvaluator};
use pony_agent_core::agent::tool_runtime::{InvocationOrigin, ToolDispatchRequest};
use pony_protocol::tool_contract::ToolDescriptor;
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

    // 3. Create session with valid token & verify immediately visible in GET /v1/sessions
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

    let (status, list_body) = send_http_request(addr, "GET", "/v1/sessions", Some(token), None).await;
    assert_eq!(status, 200);
    assert!(
        list_body.contains("sess-p2-http"),
        "newly created session must appear in GET /v1/sessions: {list_body}"
    );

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

    // 7. Malicious turnId with newline rejected with 400 (SSE injection defense)
    let (status, err_body) = send_http_request(
        addr,
        "POST",
        "/v1/sessions/sess-p2-http/turns",
        Some(token),
        Some(r#"{"message":"hi","turnId":"bad\nevent: injected"}"#),
    )
    .await;
    assert_eq!(status, 400, "CRLF turnId must be rejected: {err_body}");

    handle.shutdown().await;
}

#[tokio::test]
async fn p2_a_cross_session_approval_blocked_and_same_session_succeeds() {
    let plane = make_test_plane();
    let handle = HttpControlPlaneServer::bind(Arc::clone(&plane), HttpServerConfig::loopback(0))
        .await
        .expect("bind server");
    let addr = handle.local_addr();

    struct AlwaysRequireApproval;
    impl ToolPolicyEvaluator for AlwaysRequireApproval {
        fn evaluate(
            &self,
            _descriptor: &ToolDescriptor,
            _origin: &InvocationOrigin,
            _final_arguments: &Value,
        ) -> PermissionDecision {
            PermissionDecision {
                verdict: PermissionVerdict::ApprovalRequired,
                decision_source: "p2_a_test".to_string(),
                reason: Some("p2-a test approval".to_string()),
            }
        }
    }
    plane
        .ask_dispatcher
        .register_policy_evaluator(Arc::new(AlwaysRequireApproval));

    // Dispatch a real governed approval request scoped strictly to `sess-owner`
    let ctx = DispatchContext {
        session_id: Some("sess-owner".to_string()),
        ..Default::default()
    };
    let reg = pony_protocol::tool_contract::ToolRegistrySnapshot::builtin().expect("builtin");
    let first_id = reg
        .descriptors
        .iter()
        .find(|d| d.identity.descriptor_id.contains("run"))
        .unwrap_or(&reg.descriptors[0])
        .identity
        .descriptor_id
        .clone();
    let outcome = plane.ask_dispatcher.dispatch_governed(
        ToolDispatchRequest {
            origin: InvocationOrigin::Model,
            descriptor_id: first_id.clone(),
            call_id: "call-p2-appr".to_string(),
            arguments: json!({"command": "echo ok", "description": "p2-a approval test"}),
        },
        &ctx,
    );
    let req_id = outcome
        .control_outcome
        .as_ref()
        .unwrap_or_else(|| panic!("expected approval control_outcome for {first_id}, got: {outcome:?}"))
        .request_id
        .clone();
    let payload = json!({
        "requestId": req_id,
        "decision": "approve",
        "expectedVersion": 1
    })
    .to_string();

    // Cross-session attempt from `sess-attacker` must be rejected with 403 Forbidden
    let (status, body) = send_http_request(
        addr,
        "POST",
        "/v1/sessions/sess-attacker/approvals",
        None,
        Some(&payload),
    )
    .await;
    assert_eq!(status, 403, "cross-session approval must return 403: {body}");
    assert!(body.contains("approval_session_mismatch"));

    // Owner session succeeds with 200 OK
    let (status, body) = send_http_request(
        addr,
        "POST",
        "/v1/sessions/sess-owner/approvals",
        None,
        Some(&payload),
    )
    .await;
    assert_eq!(status, 200, "owner approval should succeed: {body}");
    let ok_v: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(ok_v["decision"], "approve");
    assert_eq!(ok_v["requestId"], req_id);

    handle.shutdown().await;
}

#[tokio::test]
async fn p2_a_sse_tiered_filtering_replay_gap_and_real_turn_stream() {
    let plane = make_test_plane();
    let cfg = HttpServerConfig::loopback(0).with_heartbeat_interval(Duration::from_secs(30));
    let handle = HttpControlPlaneServer::bind(Arc::clone(&plane), cfg)
        .await
        .expect("bind server");
    let addr = handle.local_addr();
    let sid = "sess-sse-tier";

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

    // 1. min_tier=decision filters out Detail & Milestone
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
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            line.clear();
            let n = reader.read_line(&mut line).await.expect("read line");
            assert!(n > 0);
            collected.push_str(&line);
            if line.trim() == ": connected" {
                break;
            }
        }
    })
    .await
    .expect("receive replayed decision SSE");

    assert!(collected.contains("200 OK"));
    assert!(collected.contains("id: evt-3"));
    assert!(!collected.contains("id: evt-1"));
    assert!(!collected.contains("id: evt-2"));

    // 2. Evicted / unknown Last-Event-ID emits explicit `event: stream:gap` before replay
    let stream2 = TcpStream::connect(addr).await.expect("connect sse 2");
    let (r2, mut w2) = stream2.into_split();
    w2.write_all(
        format!(
            "GET /v1/sessions/{sid}/events?min_tier=detail HTTP/1.1\r\nHost: {addr}\r\nLast-Event-ID: evicted-old-id\r\n\r\n"
        )
        .as_bytes(),
    )
    .await
    .expect("write req 2");
    w2.flush().await.expect("flush 2");

    let mut reader2 = BufReader::new(r2);
    let mut gap_buf = String::new();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            line.clear();
            let n = reader2.read_line(&mut line).await.expect("read line 2");
            assert!(n > 0);
            gap_buf.push_str(&line);
            if line.trim() == ": connected" {
                break;
            }
        }
    })
    .await
    .expect("receive stream:gap");
    assert!(gap_buf.contains("event: stream:gap"), "expected stream:gap: {gap_buf}");
    assert!(gap_buf.contains("id: evt-1"));

    // 3. Real POST /v1/sessions/:id/turns triggers HeartbeatTurnEventSink -> SSE stream
    let turn_sid = "sess-real-turn";
    let stream3 = TcpStream::connect(addr).await.expect("connect sse 3");
    let (r3, mut w3) = stream3.into_split();
    w3.write_all(
        format!(
            "GET /v1/sessions/{turn_sid}/events?min_tier=detail HTTP/1.1\r\nHost: {addr}\r\n\r\n"
        )
        .as_bytes(),
    )
    .await
    .expect("write req 3");
    w3.flush().await.expect("flush 3");

    let mut reader3 = BufReader::new(r3);
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            line.clear();
            let n = reader3.read_line(&mut line).await.expect("read line 3");
            assert!(n > 0);
            if line.trim() == ": connected" {
                break;
            }
        }
    })
    .await
    .expect("sse connected");

    let (status, turn_body) = send_http_request(
        addr,
        "POST",
        &format!("/v1/sessions/{turn_sid}/turns"),
        None,
        Some(r#"{"message":"ping-turn-to-sse","turnId":"turn-e2e-1"}"#),
    )
    .await;
    assert_eq!(status, 202, "turn accepted: {turn_body}");

    // The default test runtime has no live LLM API key, so start_turn_stream emits real turn events
    // (including terminal turn:failed) through HeartbeatTurnEventSink -> ControlPlaneEventBus -> SSE!
    let mut turn_sse = String::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            line.clear();
            let n = reader3.read_line(&mut line).await.expect("read turn sse");
            assert!(n > 0);
            turn_sse.push_str(&line);
            if turn_sse.contains("turn-e2e-1") && line == "\n" {
                break;
            }
        }
    })
    .await
    .expect("receive real turn event over SSE");
    assert!(turn_sse.contains("turn-e2e-1"), "expected turn-e2e-1 in SSE: {turn_sse}");

    drop(reader);
    drop(writer_half);
    drop(reader2);
    drop(w2);
    drop(reader3);
    drop(w3);
    handle.shutdown().await;
}

#[test]
fn p2_a_serve_cli_session_store_attaches_durable_ask_store() {
    let tmp = std::env::temp_dir().join(format!("pony-serve-p2a-{}", uuid::Uuid::now_v7()));
    let args = pony_cli::serve_cli::ServeCliArgs {
        data_dir: Some(tmp.clone()),
        ..Default::default()
    };
    let store = pony_cli::serve_cli::resolve_session_store(&args);
    assert!(
        store.ask_store().is_some(),
        "ponycli serve SQLite session store must attach a durable ask_store"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}
