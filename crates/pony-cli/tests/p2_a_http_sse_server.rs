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
        store.is_sparse(),
        "pony serve SQLite session store must open in sparse lazy mode"
    );
    assert!(
        store.loaded_session_ids().is_empty(),
        "pony serve must not eagerly load session contents at startup"
    );
    assert!(
        store.ask_store().is_some(),
        "pony serve SQLite session store must attach a durable ask_store"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

fn seed_lazy_sessions_and_ask(tmp: &std::path::Path) {
    use pony_agent_core::agent::ask_persistence::{AskLifecycleState, PersistedAsk};
    use pony_protocol::control_types::PendingControlRequestKind;

    std::fs::create_dir_all(tmp).expect("create temp data dir");
    let db_path = tmp.join("serve-sessions.db");
    let mut seed = SessionStore::open_sqlite_at(&db_path);
    seed.append_turn(Some("sess-hist-a"), "hello A", "reply A", None, Vec::new());
    seed.append_turn(Some("sess-hist-b"), "hello B", "reply B", None, Vec::new());
    seed.append_turn(Some("sess-hist-c"), "hello C", "reply C", None, Vec::new());
    seed.ask_store()
        .expect("seed ask_store")
        .upsert(&PersistedAsk {
            request_id: "ask-p2a-lazy-1".to_string(),
            version: 1,
            nonce: "nonce-1".to_string(),
            session_id: "sess-hist-a".to_string(),
            run_id: None,
            turn_id: "turn-seed-a".to_string(),
            call_id: "call-seed-a".to_string(),
            kind: PendingControlRequestKind::Interaction,
            prompt: "Proceed?".to_string(),
            options: vec!["yes".to_string(), "no".to_string()],
            multi_select: false,
            intent: None,
            state: AskLifecycleState::Pending,
            created_at_ms: 1_700_000_000_000,
            answered_at_ms: None,
        })
        .expect("upsert persisted ask");
}

#[tokio::test]
async fn p2_a_serve_cli_lazy_store_lists_persisted_sessions_without_hydrating_all() {
    let tmp = std::env::temp_dir().join(format!("pony-serve-p2a-lazy-{}", uuid::Uuid::now_v7()));
    seed_lazy_sessions_and_ask(&tmp);

    let args = pony_cli::serve_cli::ServeCliArgs {
        data_dir: Some(tmp.clone()),
        ..Default::default()
    };
    let store = pony_cli::serve_cli::resolve_session_store(&args);
    assert!(store.is_sparse(), "resolved store must be sparse");
    assert!(
        store.loaded_session_ids().is_empty(),
        "resolved store must start with zero loaded sessions"
    );
    assert!(store.ask_store().is_some(), "resolved store must keep ask_store");

    let runtime = AgentRuntimeBuilder::new().session_store(store).build();
    let sessions_handle = runtime.sessions_handle();
    let plane = Arc::new(HostControlPlaneBuilder::new().runtime(runtime).build());
    let handle = HttpControlPlaneServer::bind(Arc::clone(&plane), HttpServerConfig::loopback(0))
        .await
        .expect("bind server");
    let addr = handle.local_addr();

    let (status, body) = send_http_request(addr, "GET", "/v1/sessions", None, None).await;
    assert_eq!(status, 200);
    let list_json: Value = serde_json::from_str(&body).expect("json");
    let ids: Vec<&str> = list_json["sessions"]
        .as_array()
        .expect("sessions array")
        .iter()
        .filter_map(|item| item["conversationId"].as_str())
        .collect();
    assert!(ids.contains(&"sess-hist-a"), "missing sess-hist-a in {ids:?}");
    assert!(ids.contains(&"sess-hist-b"), "missing sess-hist-b in {ids:?}");
    assert!(ids.contains(&"sess-hist-c"), "missing sess-hist-c in {ids:?}");
    assert!(
        sessions_handle
            .read()
            .expect("sessions read")
            .loaded_session_ids()
            .is_empty(),
        "GET /v1/sessions must list metadata without hydrating session contents"
    );

    let (status, _) = send_http_request(
        addr,
        "POST",
        "/v1/sessions",
        None,
        Some(r#"{"sessionId":"sess-hist-a"}"#),
    )
    .await;
    assert_eq!(status, 201);
    {
        let guard = sessions_handle.read().expect("sessions read");
        assert_eq!(
            guard.loaded_session_ids(),
            vec!["sess-hist-a".to_string()],
            "accessing sess-hist-a must hydrate only sess-hist-a"
        );
        let hist_a: Vec<&str> = guard
            .get_session("sess-hist-a")
            .expect("sess-hist-a loaded")
            .history
            .iter()
            .map(|m| m.content.as_str())
            .collect();
        assert_eq!(hist_a, vec!["hello A", "reply A"]);
    }

    let (status, appr_body) =
        send_http_request(addr, "GET", "/v1/sessions/sess-hist-a/approvals", None, None).await;
    assert_eq!(status, 200, "list durable asks: {appr_body}");
    assert!(
        appr_body.contains("ask-p2a-lazy-1"),
        "expected persisted ask in sparse mode: {appr_body}"
    );
    let (status, ans_body) = send_http_request(
        addr,
        "POST",
        "/v1/sessions/sess-hist-a/approvals",
        None,
        Some(r#"{"requestId":"ask-p2a-lazy-1","decision":"answer","expectedVersion":1,"answer":{"choice":"yes"}}"#),
    )
    .await;
    assert_eq!(status, 200, "answer durable ask in sparse mode: {ans_body}");

    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn p2_a_serve_cli_lazy_store_direct_turn_hydrates_only_target_session() {
    let tmp = std::env::temp_dir().join(format!("pony-serve-p2a-turn-{}", uuid::Uuid::now_v7()));
    seed_lazy_sessions_and_ask(&tmp);

    let args = pony_cli::serve_cli::ServeCliArgs {
        data_dir: Some(tmp.clone()),
        ..Default::default()
    };
    let store = pony_cli::serve_cli::resolve_session_store(&args);
    let runtime = AgentRuntimeBuilder::new().session_store(store).build();
    let sessions_handle = runtime.sessions_handle();
    let plane = Arc::new(HostControlPlaneBuilder::new().runtime(runtime).build());
    let handle = HttpControlPlaneServer::bind(Arc::clone(&plane), HttpServerConfig::loopback(0))
        .await
        .expect("bind server");
    let addr = handle.local_addr();

    let sse_stream = TcpStream::connect(addr).await.expect("connect sse b");
    let (r_b, mut w_b) = sse_stream.into_split();
    w_b.write_all(
        format!("GET /v1/sessions/sess-hist-b/events?min_tier=detail HTTP/1.1\r\nHost: {addr}\r\n\r\n")
            .as_bytes(),
    )
    .await
    .expect("write sse b");
    w_b.flush().await.expect("flush sse b");
    let mut reader_b = BufReader::new(r_b);
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            line.clear();
            let n = reader_b.read_line(&mut line).await.expect("read sse b");
            assert!(n > 0);
            if line.trim() == ": connected" {
                break;
            }
        }
    })
    .await
    .expect("sse b connected");

    let (status, turn_resp) = send_http_request(
        addr,
        "POST",
        "/v1/sessions/sess-hist-b/turns",
        None,
        Some(r#"{"message":"follow up B","turnId":"turn-direct-b"}"#),
    )
    .await;
    assert_eq!(status, 202, "direct turn on un-hydrated session: {turn_resp}");

    let mut sse_buf = String::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            line.clear();
            let n = reader_b.read_line(&mut line).await.expect("read turn b sse");
            assert!(n > 0);
            sse_buf.push_str(&line);
            if sse_buf.contains("turn-direct-b") && line == "\n" {
                break;
            }
        }
    })
    .await
    .expect("receive turn-direct-b event");

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let persisted = {
                let guard = sessions_handle.read().expect("sessions read");
                guard
                    .get_session("sess-hist-b")
                    .is_some_and(|s| s.history.iter().any(|m| m.content.contains("follow up B")))
            };
            if persisted {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("sess-hist-b turn persisted");

    {
        let guard = sessions_handle.read().expect("sessions read");
        assert_eq!(
            guard.loaded_session_ids(),
            vec!["sess-hist-b".to_string()],
            "direct turn must hydrate only sess-hist-b, leaving sess-hist-a and sess-hist-c unloaded"
        );
        let hist_b: Vec<&str> = guard
            .get_session("sess-hist-b")
            .expect("sess-hist-b hydrated")
            .history
            .iter()
            .map(|m| m.content.as_str())
            .collect();
        assert!(
            hist_b.starts_with(&["hello B", "reply B"]),
            "existing history of sess-hist-b must stay intact after direct turn, got {hist_b:?}"
        );
    }

    drop(reader_b);
    drop(w_b);
    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn p2_a_hardening_host_header_415_405_head_and_www_authenticate() {
    // 1. Unauthenticated loopback rejects DNS rebinding Host header (403)
    let plane_unauth = make_test_plane();
    let handle_unauth = HttpControlPlaneServer::bind(plane_unauth, HttpServerConfig::loopback(0))
        .await
        .expect("bind unauth loopback");
    let addr_unauth = handle_unauth.local_addr();

    let mut stream = TcpStream::connect(addr_unauth).await.expect("connect");
    stream
        .write_all(b"GET /v1/sessions HTTP/1.1\r\nHost: evil.attacker.example:8080\r\nConnection: close\r\n\r\n")
        .await
        .expect("write");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.expect("read");
    let text = String::from_utf8_lossy(&raw);
    assert!(
        text.starts_with("HTTP/1.1 403"),
        "expected 403 for non-loopback Host on unauth server, got: {text}"
    );
    handle_unauth.shutdown().await;

    // 2. Authenticated server checks: WWW-Authenticate, nosniff, HEAD /health, 405 Allow, 415 Content-Type, invalid IDs
    let plane = make_test_plane();
    let token = "hardening-token";
    let handle = HttpControlPlaneServer::bind(
        plane,
        HttpServerConfig::loopback(0).with_bearer_token(Some(token.to_string())),
    )
    .await
    .expect("bind auth server");
    let addr = handle.local_addr();

    // 401 includes WWW-Authenticate: Bearer and X-Content-Type-Options: nosniff
    let mut s1 = TcpStream::connect(addr).await.expect("connect");
    s1.write_all(format!("GET /v1/sessions HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n").as_bytes())
        .await
        .expect("write");
    let mut raw1 = Vec::new();
    s1.read_to_end(&mut raw1).await.expect("read");
    let text1 = String::from_utf8_lossy(&raw1);
    assert!(text1.starts_with("HTTP/1.1 401"), "expected 401: {text1}");
    assert!(text1.to_ascii_lowercase().contains("www-authenticate: bearer"), "missing WWW-Authenticate: {text1}");
    assert!(text1.to_ascii_lowercase().contains("x-content-type-options: nosniff"), "missing nosniff: {text1}");

    // HEAD /health returns 200 with empty body
    let (head_status, head_body) = send_http_request(addr, "HEAD", "/health", None, None).await;
    assert_eq!(head_status, 200);
    assert!(head_body.is_empty(), "HEAD /health must have empty body");

    // 405 Method Not Allowed includes Allow header
    let mut s2 = TcpStream::connect(addr).await.expect("connect");
    s2.write_all(format!("DELETE /v1/sessions HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n").as_bytes())
        .await
        .expect("write");
    let mut raw2 = Vec::new();
    s2.read_to_end(&mut raw2).await.expect("read");
    let text2 = String::from_utf8_lossy(&raw2);
    assert!(text2.starts_with("HTTP/1.1 405"), "expected 405: {text2}");
    assert!(text2.to_ascii_lowercase().contains("allow: get, post"), "missing Allow header: {text2}");

    // 415 Unsupported Media Type on non-JSON POST body
    let mut s3 = TcpStream::connect(addr).await.expect("connect");
    let payload = r#"{"sessionId":"s1"}"#;
    s3.write_all(
        format!(
            "POST /v1/sessions HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.len()
        )
        .as_bytes(),
    )
    .await
    .expect("write");
    let mut raw3 = Vec::new();
    s3.read_to_end(&mut raw3).await.expect("read");
    let text3 = String::from_utf8_lossy(&raw3);
    assert!(text3.starts_with("HTTP/1.1 415"), "expected 415: {text3}");

    // Invalid dot-segment sessionId and invalid requestId
    let (st_dot, _) = send_http_request(addr, "POST", "/v1/sessions", Some(token), Some(r#"{"sessionId":".."}"#)).await;
    assert_eq!(st_dot, 400);
    let (st_req_id, _) = send_http_request(
        addr,
        "POST",
        "/v1/sessions/sess-ok/approvals",
        Some(token),
        Some(r#"{"requestId":"../bad","decision":"approve"}"#),
    )
    .await;
    assert_eq!(st_req_id, 400);

    handle.shutdown().await;
}

#[tokio::test]
async fn p2_a_hardening_sse_active_subscriber_not_evicted_by_bogus_session_flood() {
    let plane = make_test_plane();
    let token = "sse-evict-token";
    let handle = HttpControlPlaneServer::bind(
        Arc::clone(&plane),
        HttpServerConfig::loopback(0).with_bearer_token(Some(token.to_string())),
    )
    .await
    .expect("bind");
    let addr = handle.local_addr();

    let mut sse = TcpStream::connect(addr).await.expect("connect sse");
    sse.write_all(
        format!(
            "GET /v1/sessions/sess-active/events?min_tier=detail HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\n\r\n"
        )
        .as_bytes(),
    )
    .await
    .expect("write sse");
    let mut reader = BufReader::new(sse);
    let mut line = String::new();
    loop {
        line.clear();
        reader.read_line(&mut line).await.expect("read header");
        if line == "\r\n" {
            break;
        }
    }

    // Flood >256 bogus idle sessions; active subscriber must NOT be evicted
    for idx in 0..300 {
        plane.event_bus().publish_control_event(
            &format!("bogus-flood-{idx}"),
            "flood:ping",
            &format!("flood-{idx}"),
            EventAttentionTier::Detail,
            &json!({"idx": idx}),
        );
    }

    plane.event_bus().publish_control_event(
        "sess-active",
        "active:after_flood",
        "evt-after-flood",
        EventAttentionTier::Decision,
        &json!({"ok": true}),
    );

    let mut saw_event = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        line.clear();
        let n = tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
            .await
            .expect("sse read timeout")
            .expect("sse read io");
        assert!(n > 0, "active SSE stream must not be closed by idle session flood");
        if line.contains("evt-after-flood") {
            saw_event = true;
            break;
        }
    }
    assert!(saw_event, "expected active subscriber to still receive events after flood");
    drop(reader);
    handle.shutdown().await;
}

#[test]
fn p2_a_hardening_serve_cli_flag_validation() {
    let bad_cases: Vec<Vec<String>> = vec![
        vec!["pony".into(), "serve".into(), "--port=".into()],
        vec!["pony".into(), "serve".into(), "--host".into(), "--port".into(), "8080".into()],
        vec!["pony".into(), "serve".into(), "--token=".into()],
    ];
    for argv in bad_cases {
        let code = pony_cli::serve_cli::run_serve_subcommand_if_requested(&argv, "pony");
        assert_eq!(code, Some(2), "expected exit 2 for invalid argv: {argv:?}");
    }
}
