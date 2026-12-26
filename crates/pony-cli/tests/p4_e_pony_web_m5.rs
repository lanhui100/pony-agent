//! Milestone 5 (`pony web`) `GET /v1/ws` WebSocket 全链路集成测试：
//! - Bearer (`Launch` / `BrowserSession` / `Device`) 鉴权与 `hello.principal` 安全标识
//! - 未鉴权 / 错误凭据 / 鉴权失败限流 429
//! - HTTPS Cookie + 严格 CSWSH `Origin` 防护（匹配 Host / CORS 允许，缺失 / `null` / 跨站 / 协议不匹配均 403）
//! - `POST /v1/auth/ws-ticket` 一次性票据 + 主体权限保留（`Device` 绝不提权）+ 吊销后失效
//! - 多路复用 JSON-RPC（与 HTTP `POST /v1/rpc/:command` 权限、路径守卫、Tier B/C 完全一致）
//! - 多会话事件流订阅/分级过滤/重放/取消订阅/16 订阅上限
//! - 应用层 `ping`/`pong`、协议级 Ping/Pong、非法 JSON 与 Binary 帧容错、停机 `{"type":"shutdown"}`
//! - HTTP Method 405 校验

use pony_agent_core::agent::control_plane::{HostControlPlane, HostControlPlaneBuilder};
use pony_agent_core::agent::runtime::AgentRuntimeBuilder;
use pony_cli::http_server::{HttpControlPlaneServer, HttpServerConfig};
use pony_cli::web_ws::compute_accept_key;
use pony_protocol::attention::EventAttentionTier;
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

fn build_plane() -> Arc<HostControlPlane> {
    let runtime = AgentRuntimeBuilder::new().build();
    Arc::new(HostControlPlaneBuilder::new().runtime(runtime).build())
}

struct RawResp {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl RawResp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

async fn send_http(addr: SocketAddr, raw_req: &str) -> RawResp {
    let mut stream = TcpStream::connect(addr).await.expect("connect");
    stream.write_all(raw_req.as_bytes()).await.expect("write");
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.expect("read");
    let split = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("http separator");
    let head = String::from_utf8_lossy(&buf[..split]);
    let mut lines = head.split("\r\n");
    let status: u16 = lines
        .next()
        .expect("status line")
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("status u16");
    let mut headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    RawResp {
        status,
        headers,
        body: buf[split + 4..].to_vec(),
    }
}

struct TestWsClient {
    stream: TcpStream,
    buf: Vec<u8>,
}

impl TestWsClient {
    async fn connect(
        addr: SocketAddr,
        path: &str,
        extra_headers: &[(&str, &str)],
    ) -> Result<Self, u16> {
        let mut stream = TcpStream::connect(addr).await.expect("connect ws");
        let ws_key = "dGhlIHNhbXBsZSBub25jZQ==";
        let mut req = format!(
            "GET {path} HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {ws_key}\r\n"
        );
        for (k, v) in extra_headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str("\r\n");
        stream
            .write_all(req.as_bytes())
            .await
            .expect("write upgrade");

        let mut buf = Vec::new();
        let mut tmp = [0u8; 2048];
        let split = loop {
            let n = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut tmp))
                .await
                .expect("handshake read timeout")
                .expect("handshake read");
            assert!(n > 0, "unexpected EOF during handshake");
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
        };

        let head = String::from_utf8_lossy(&buf[..split]);
        let status: u16 = head
            .lines()
            .next()
            .expect("status line")
            .split_whitespace()
            .nth(1)
            .expect("status code")
            .parse()
            .expect("status u16");
        if status != 101 {
            return Err(status);
        }
        let expected_accept = compute_accept_key(ws_key);
        assert!(
            head.to_ascii_lowercase().contains(&format!(
                "sec-websocket-accept: {}",
                expected_accept.to_ascii_lowercase()
            )),
            "missing/invalid Sec-WebSocket-Accept: {head}"
        );
        let leftover = buf[split + 4..].to_vec();
        Ok(Self {
            stream,
            buf: leftover,
        })
    }

    async fn send_frame(&mut self, opcode: u8, payload: &[u8]) {
        let mask = [0x37, 0xFA, 0x21, 0x3D];
        let mut out = Vec::with_capacity(payload.len() + 14);
        out.push(0x80 | (opcode & 0x0F));
        if payload.len() <= 125 {
            out.push(0x80 | (payload.len() as u8));
        } else if payload.len() <= usize::from(u16::MAX) {
            out.push(0x80 | 126);
            out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        } else {
            out.push(0x80 | 127);
            out.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        }
        out.extend_from_slice(&mask);
        for (i, &b) in payload.iter().enumerate() {
            out.push(b ^ mask[i & 3]);
        }
        self.stream.write_all(&out).await.expect("write ws frame");
    }

    async fn send_json(&mut self, val: &Value) {
        let bytes = serde_json::to_vec(val).expect("serialize");
        self.send_frame(0x1, &bytes).await;
    }

    async fn ensure_bytes(&mut self, needed: usize) {
        let mut tmp = [0u8; 2048];
        while self.buf.len() < needed {
            let n = tokio::time::timeout(Duration::from_secs(3), self.stream.read(&mut tmp))
                .await
                .expect("ws frame read timeout")
                .expect("ws frame read");
            assert!(n > 0, "unexpected EOF reading ws frame");
            self.buf.extend_from_slice(&tmp[..n]);
        }
    }

    async fn recv_frame(&mut self) -> (u8, Vec<u8>) {
        self.ensure_bytes(2).await;
        let opcode = self.buf[0] & 0x0F;
        let len_code = self.buf[1] & 0x7F;
        let (header_len, payload_len) = match len_code {
            0..=125 => (2usize, usize::from(len_code)),
            126 => {
                self.ensure_bytes(4).await;
                let len = u16::from_be_bytes([self.buf[2], self.buf[3]]);
                (4, usize::from(len))
            }
            127 => {
                self.ensure_bytes(10).await;
                let len = u64::from_be_bytes([
                    self.buf[2],
                    self.buf[3],
                    self.buf[4],
                    self.buf[5],
                    self.buf[6],
                    self.buf[7],
                    self.buf[8],
                    self.buf[9],
                ]);
                (10, usize::try_from(len).expect("len usize"))
            }
            _ => unreachable!(),
        };
        self.ensure_bytes(header_len + payload_len).await;
        let payload = self.buf[header_len..header_len + payload_len].to_vec();
        self.buf.drain(..header_len + payload_len);
        (opcode, payload)
    }

    async fn recv_json(&mut self) -> Value {
        loop {
            let (op, payload) = self.recv_frame().await;
            if op == 0x9 {
                // Reply to server ping
                self.send_frame(0xA, &payload).await;
                continue;
            }
            assert_eq!(op, 0x1, "expected text frame, got opcode {op}");
            return serde_json::from_slice(&payload).expect("valid json frame");
        }
    }
}

#[tokio::test]
async fn ws_bearer_ticket_principal_isolation_and_rpc_parity() {
    let cfg = HttpServerConfig::loopback(0)
        .with_bearer_token(Some("secret-ws-m5".to_string()))
        .with_auth_rate_limit(3, Duration::from_secs(60));
    let handle = HttpControlPlaneServer::bind(build_plane(), cfg)
        .await
        .expect("bind");
    let addr = handle.local_addr();

    // 1. Method enforcement: POST /v1/ws -> 405, GET /v1/auth/ws-ticket -> 405
    let m1 = send_http(
        addr,
        &format!(
            "POST /v1/ws HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer secret-ws-m5\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(m1.status, 405);
    assert_eq!(m1.header("allow"), Some("GET"));

    let m2 = send_http(
        addr,
        &format!(
            "GET /v1/auth/ws-ticket HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer secret-ws-m5\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(m2.status, 405);
    assert_eq!(m2.header("allow"), Some("POST"));

    // 2. LaunchBearer WS connection + hello + RPC parity
    let mut ws = TestWsClient::connect(addr, "/v1/ws", &[("Authorization", "Bearer secret-ws-m5")])
        .await
        .expect("launch ws connect");
    let hello = ws.recv_json().await;
    assert_eq!(hello["type"], "hello");
    assert_eq!(hello["principal"], "launch_bearer");

    // Ping/pong (app-level + protocol-level)
    ws.send_json(&json!({"type": "ping", "ts": 12345})).await;
    let pong = ws.recv_json().await;
    assert_eq!(pong["type"], "pong");
    assert_eq!(pong["ts"], 12345);

    ws.send_frame(0x9, b"hb").await;
    let (op, pl) = ws.recv_frame().await;
    assert_eq!(op, 0xA);
    assert_eq!(pl, b"hb");

    // RPC: get_app_version (Tier B)
    ws.send_json(&json!({"type": "rpc", "id": "r1", "command": "get_app_version", "args": {}}))
        .await;
    let r1 = ws.recv_json().await;
    assert_eq!(r1["type"], "rpc_result");
    assert_eq!(r1["id"], "r1");
    assert_eq!(r1["ok"], true);
    assert_eq!(r1["data"]["runtime"], "web");

    // RPC: Tier C desktop-only -> unsupported_in_web
    ws.send_json(&json!({"type": "rpc", "id": "r2", "command": "open_url", "args": {}}))
        .await;
    let r2 = ws.recv_json().await;
    assert_eq!(r2["ok"], false);
    assert_eq!(r2["error"]["code"], "unsupported_in_web");

    // RPC: unknown command -> unknown_rpc_command
    ws.send_json(&json!({"type": "rpc", "id": "r3", "command": "nonexistent_cmd", "args": {}}))
        .await;
    let r3 = ws.recv_json().await;
    assert_eq!(r3["ok"], false);
    assert_eq!(r3["error"]["code"], "unknown_rpc_command");

    // RPC: forbidden_path guard
    ws.send_json(
        &json!({"type": "rpc", "id": "r4", "command": "authorize_path", "args": {"path": "/"}}),
    )
    .await;
    let r4 = ws.recv_json().await;
    assert_eq!(r4["ok"], false);
    assert_eq!(r4["error"]["code"], "forbidden_path");

    // Malformed JSON & binary frame return error without dropping connection
    ws.send_frame(0x1, b"{not-json").await;
    let bad_json = ws.recv_json().await;
    assert_eq!(bad_json["type"], "error");
    assert_eq!(bad_json["code"], "invalid_message");

    ws.send_frame(0x2, b"\x01\x02\x03").await;
    let bin_err = ws.recv_json().await;
    assert_eq!(bin_err["type"], "error");
    assert_eq!(bin_err["code"], "unsupported_frame_type");

    // 3. Pair Device -> request WS ticket -> verify Device principal preserved (NOT elevated)
    let connect_body = r#"{"token":"secret-ws-m5","deviceName":"MobileApp"}"#;
    let dev_resp = send_http(
        addr,
        &format!(
            "POST /v1/auth/connect HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{connect_body}",
            connect_body.len()
        ),
    )
    .await;
    assert_eq!(dev_resp.status, 201);
    let dev_json: Value = serde_json::from_slice(&dev_resp.body).expect("dev json");
    let dev_id = dev_json["deviceId"].as_str().expect("deviceId").to_string();
    let dev_token = dev_json["deviceToken"]
        .as_str()
        .expect("deviceToken")
        .to_string();

    let ticket_resp = send_http(
        addr,
        &format!(
            "POST /v1/auth/ws-ticket HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {dev_token}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(ticket_resp.status, 200);
    let ticket_json: Value = serde_json::from_slice(&ticket_resp.body).expect("ticket json");
    let ws_ticket = ticket_json["ticket"].as_str().expect("ticket").to_string();

    // Connect with ?ticket= -> hello.principal == "device:<dev_id>"
    let mut dev_ws = TestWsClient::connect(addr, &format!("/v1/ws?ticket={ws_ticket}"), &[])
        .await
        .expect("device ticket ws connect");
    let dev_hello = dev_ws.recv_json().await;
    assert_eq!(dev_hello["principal"], format!("device:{dev_id}"));

    // Device cannot invoke admin RPC over WS
    dev_ws
        .send_json(&json!({"type": "rpc", "id": "d1", "command": "save_app_settings", "args": {}}))
        .await;
    let d1 = dev_ws.recv_json().await;
    assert_eq!(d1["ok"], false);
    assert_eq!(d1["error"]["code"], "forbidden_principal");

    // Replaying same single-use ticket fails with 401
    let replay = TestWsClient::connect(addr, &format!("/v1/ws?ticket={ws_ticket}"), &[]).await;
    assert_eq!(replay.err(), Some(401));

    // Issue another Device ticket, revoke device BEFORE consuming -> must fail 401
    let ticket2_resp = send_http(
        addr,
        &format!(
            "POST /v1/auth/ws-ticket HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {dev_token}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    let ws_ticket2 = serde_json::from_slice::<Value>(&ticket2_resp.body).unwrap()["ticket"]
        .as_str()
        .unwrap()
        .to_string();
    let revoke = send_http(
        addr,
        &format!(
            "DELETE /v1/auth/devices/{dev_id} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer secret-ws-m5\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(revoke.status, 200);
    let after_revoke =
        TestWsClient::connect(addr, &format!("/v1/ws?ticket={ws_ticket2}"), &[]).await;
    assert_eq!(after_revoke.err(), Some(401));

    // Third failed WS auth triggers rate limit on 4th attempt (429)
    let f3 = TestWsClient::connect(addr, "/v1/ws?ticket=bogus-3", &[]).await;
    assert_eq!(f3.err(), Some(401));
    let f4 =
        TestWsClient::connect(addr, "/v1/ws", &[("Authorization", "Bearer secret-ws-m5")]).await;
    assert_eq!(f4.err(), Some(429));

    handle.shutdown().await;
}

#[tokio::test]
async fn ws_cookie_cswsh_origin_protection_is_fail_closed() {
    let cfg = HttpServerConfig::loopback(0)
        .with_bearer_token(Some("secret-cswsh-m5".to_string()))
        .with_trust_proxy_proto(true)
        .with_cors_origins(vec!["https://allowed.example".to_string()]);
    let handle = HttpControlPlaneServer::bind(build_plane(), cfg)
        .await
        .expect("bind");
    let addr = handle.local_addr();

    let ex_body = r#"{"token":"secret-cswsh-m5"}"#;
    let ex = send_http(
        addr,
        &format!(
            "POST /v1/auth/exchange HTTP/1.1\r\nHost: {addr}\r\nX-Forwarded-Proto: https\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{ex_body}",
            ex_body.len()
        ),
    )
    .await;
    assert_eq!(ex.status, 200);
    let cookie = ex
        .header("set-cookie")
        .expect("set-cookie")
        .split(';')
        .next()
        .unwrap()
        .trim()
        .to_string();

    // 1. Missing Origin (even with Sec-Fetch-Site: none) -> 403
    assert_eq!(
        TestWsClient::connect(
            addr,
            "/v1/ws",
            &[
                ("X-Forwarded-Proto", "https"),
                ("Cookie", &cookie),
                ("Sec-Fetch-Site", "none"),
            ],
        )
        .await
        .err(),
        Some(403)
    );

    // 2. Evil Origin -> 403
    assert_eq!(
        TestWsClient::connect(
            addr,
            "/v1/ws",
            &[
                ("X-Forwarded-Proto", "https"),
                ("Cookie", &cookie),
                ("Origin", "https://evil.example"),
            ],
        )
        .await
        .err(),
        Some(403)
    );

    // 3. Origin: null -> 403
    assert_eq!(
        TestWsClient::connect(
            addr,
            "/v1/ws",
            &[
                ("X-Forwarded-Proto", "https"),
                ("Cookie", &cookie),
                ("Origin", "null"),
            ],
        )
        .await
        .err(),
        Some(403)
    );

    // 4. Scheme mismatch (http:// when HTTPS) -> 403
    assert_eq!(
        TestWsClient::connect(
            addr,
            "/v1/ws",
            &[
                ("X-Forwarded-Proto", "https"),
                ("Cookie", &cookie),
                ("Origin", &format!("http://{addr}")),
            ],
        )
        .await
        .err(),
        Some(403)
    );

    // 5. Same-origin https://<addr> -> 101 + hello (principal == "browser_session", raw cookie NOT leaked)
    let mut ok_same = TestWsClient::connect(
        addr,
        "/v1/ws",
        &[
            ("X-Forwarded-Proto", "https"),
            ("Cookie", &cookie),
            ("Origin", &format!("https://{addr}")),
        ],
    )
    .await
    .expect("same-origin cookie ws");
    let hello = ok_same.recv_json().await;
    assert_eq!(hello["principal"], "browser_session");

    // 6. Explicit CORS allowlist origin -> 101
    let mut ok_cors = TestWsClient::connect(
        addr,
        "/v1/ws",
        &[
            ("X-Forwarded-Proto", "https"),
            ("Cookie", &cookie),
            ("Origin", "https://allowed.example"),
        ],
    )
    .await
    .expect("cors-allowed cookie ws");
    let hello2 = ok_cors.recv_json().await;
    assert_eq!(hello2["principal"], "browser_session");

    handle.shutdown().await;
}

#[tokio::test]
async fn ws_event_multiplexing_tier_filtering_unsubscribe_limit_and_shutdown() {
    let plane = build_plane();
    let cfg = HttpServerConfig::loopback(0).with_bearer_token(Some("secret-events-m5".to_string()));
    let handle = HttpControlPlaneServer::bind(Arc::clone(&plane), cfg)
        .await
        .expect("bind");
    let addr = handle.local_addr();

    let mut ws = TestWsClient::connect(
        addr,
        "/v1/ws",
        &[("Authorization", "Bearer secret-events-m5")],
    )
    .await
    .expect("connect");
    let _hello = ws.recv_json().await;

    // Subscribe to sess-a (milestone) and sess-b (detail)
    ws.send_json(&json!({"type": "subscribe", "sessionId": "sess-a", "minTier": "milestone"}))
        .await;
    let ack_a = ws.recv_json().await;
    assert_eq!(ack_a["type"], "subscribed");
    assert_eq!(ack_a["sessionId"], "sess-a");

    ws.send_json(&json!({"type": "subscribe", "sessionId": "sess-b", "minTier": "detail"}))
        .await;
    let ack_b = ws.recv_json().await;
    assert_eq!(ack_b["type"], "subscribed");
    assert_eq!(ack_b["sessionId"], "sess-b");

    // Publish Detail on sess-a (filtered out) and Milestone on sess-a (delivered)
    plane.event_bus().publish_control_event(
        "sess-a",
        "detail:ignored",
        "evt-a-1",
        EventAttentionTier::Detail,
        &json!({"n": 1}),
    );
    plane.event_bus().publish_control_event(
        "sess-a",
        "milestone:hit",
        "evt-a-2",
        EventAttentionTier::Milestone,
        &json!({"n": 2}),
    );
    let ev_a = ws.recv_json().await;
    assert_eq!(ev_a["type"], "event");
    assert_eq!(ev_a["sessionId"], "sess-a");
    assert_eq!(ev_a["event"]["eventId"], "evt-a-2");

    // Publish Detail on sess-b (delivered)
    plane.event_bus().publish_control_event(
        "sess-b",
        "detail:hit",
        "evt-b-1",
        EventAttentionTier::Detail,
        &json!({"n": 3}),
    );
    let ev_b = ws.recv_json().await;
    assert_eq!(ev_b["type"], "event");
    assert_eq!(ev_b["sessionId"], "sess-b");
    assert_eq!(ev_b["event"]["eventId"], "evt-b-1");

    // Unsubscribe sess-b -> ack, then verify sess-b events are NOT delivered while sess-a still works
    ws.send_json(&json!({"type": "unsubscribe", "sessionId": "sess-b"}))
        .await;
    let unsub = ws.recv_json().await;
    assert_eq!(unsub["type"], "unsubscribed");
    assert_eq!(unsub["sessionId"], "sess-b");

    plane.event_bus().publish_control_event(
        "sess-b",
        "detail:after_unsub",
        "evt-b-after-unsub",
        EventAttentionTier::Milestone,
        &json!({"n": 99}),
    );
    plane.event_bus().publish_control_event(
        "sess-a",
        "milestone:after_unsub_b",
        "evt-a-3",
        EventAttentionTier::Milestone,
        &json!({"n": 4}),
    );
    let ev_a3 = ws.recv_json().await;
    assert_eq!(ev_a3["type"], "event");
    assert_eq!(ev_a3["sessionId"], "sess-a");
    assert_eq!(ev_a3["event"]["eventId"], "evt-a-3");

    // Unknown JSON message type -> structured invalid_message error without closing
    ws.send_json(&json!({"type": "bogus_unknown_op"})).await;
    let bogus_err = ws.recv_json().await;
    assert_eq!(bogus_err["type"], "error");
    assert_eq!(bogus_err["code"], "invalid_message");

    // Fill up to 16 subscriptions (sess-a is #1, add #2..=#16), then #17 must fail
    for i in 2..=16 {
        ws.send_json(&json!({"type": "subscribe", "sessionId": format!("cap-{i}")}))
            .await;
        let ack = ws.recv_json().await;
        assert_eq!(ack["type"], "subscribed");
    }
    ws.send_json(&json!({"type": "subscribe", "sessionId": "cap-17"}))
        .await;
    let limit_err = ws.recv_json().await;
    assert_eq!(limit_err["type"], "error");
    assert_eq!(limit_err["code"], "subscription_limit_exceeded");

    // Re-subscribing to an existing session at 16/16 cap must replace cleanly without error
    ws.send_json(&json!({"type": "subscribe", "sessionId": "sess-a", "minTier": "decision"}))
        .await;
    let resub_ack = ws.recv_json().await;
    assert_eq!(resub_ack["type"], "subscribed");
    assert_eq!(resub_ack["sessionId"], "sess-a");

    // Trigger graceful server shutdown -> WS client receives {"type":"shutdown"}
    let shutdown_task = tokio::spawn(async move {
        handle.shutdown().await;
    });
    let shutdown_msg = ws.recv_json().await;
    assert_eq!(shutdown_msg["type"], "shutdown");
    shutdown_task.await.expect("shutdown join");
}

#[tokio::test]
async fn ws_replay_gap_active_revocation_frame_errors_and_ticket_rate_limit() {
    let plane = build_plane();
    let cfg = HttpServerConfig::loopback(0).with_bearer_token(Some("m5-extra-token".to_string()));
    let handle = HttpControlPlaneServer::bind(Arc::clone(&plane), cfg)
        .await
        .expect("bind");
    let addr = handle.local_addr();

    // 1. Pre-publish events on sess-replay, then subscribe with unknown lastEventId -> replayGap: true
    plane.event_bus().publish_control_event(
        "sess-replay",
        "milestone:one",
        "evt-r-1",
        EventAttentionTier::Milestone,
        &json!({"k": 1}),
    );
    plane.event_bus().publish_control_event(
        "sess-replay",
        "milestone:two",
        "evt-r-2",
        EventAttentionTier::Milestone,
        &json!({"k": 2}),
    );

    let mut ws = TestWsClient::connect(
        addr,
        "/v1/ws",
        &[("Authorization", "Bearer m5-extra-token")],
    )
    .await
    .expect("ws connect");
    let _hello = ws.recv_json().await;

    ws.send_json(&json!({
        "type": "subscribe",
        "sessionId": "sess-replay",
        "minTier": "detail",
        "lastEventId": "evt-missing-0"
    }))
    .await;
    let sub_ack = ws.recv_json().await;
    assert_eq!(sub_ack["type"], "subscribed");
    assert_eq!(sub_ack["sessionId"], "sess-replay");
    assert_eq!(sub_ack["replayGap"], true);

    let r1 = ws.recv_json().await;
    assert_eq!(r1["type"], "event");
    assert_eq!(r1["event"]["eventId"], "evt-r-1");
    let r2 = ws.recv_json().await;
    assert_eq!(r2["type"], "event");
    assert_eq!(r2["event"]["eventId"], "evt-r-2");
    drop(ws);

    // 2. Active WS revocation: connect with Device token, revoke device, next RPC closes with 4001
    let body = r#"{"token":"m5-extra-token","deviceName":"RevokeMePhone"}"#;
    let connect_raw = format!(
        "POST /v1/auth/connect HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer m5-extra-token\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let connect_resp = send_http(addr, &connect_raw).await;
    assert_eq!(connect_resp.status, 201);
    let dev_json: Value = serde_json::from_slice(&connect_resp.body).expect("dev json");
    let dev_id = dev_json["deviceId"].as_str().unwrap().to_string();
    let dev_token = dev_json["deviceToken"].as_str().unwrap().to_string();

    let mut dev_ws = TestWsClient::connect(
        addr,
        "/v1/ws",
        &[("Authorization", &format!("Bearer {dev_token}"))],
    )
    .await
    .expect("device ws connect");
    let _dev_hello = dev_ws.recv_json().await;

    let revoke_raw = format!(
        "DELETE /v1/auth/devices/{dev_id} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer m5-extra-token\r\nConnection: close\r\n\r\n"
    );
    let revoke_resp = send_http(addr, &revoke_raw).await;
    assert_eq!(revoke_resp.status, 200);

    dev_ws
        .send_json(&json!({"type": "rpc", "id": "rev-1", "command": "get_app_version"}))
        .await;
    let (op, close_payload) = dev_ws.recv_frame().await;
    assert_eq!(op, 0x8, "revoked active WS must receive Close frame");
    assert!(close_payload.len() >= 2);
    let close_code = u16::from_be_bytes([close_payload[0], close_payload[1]]);
    assert_eq!(close_code, 4001);

    // 3. Invalid RFC 6455 frame over TCP (unmasked frame -> Close 1002)
    let mut bad_ws = TestWsClient::connect(
        addr,
        "/v1/ws",
        &[("Authorization", "Bearer m5-extra-token")],
    )
    .await
    .expect("bad_ws connect");
    let _ = bad_ws.recv_json().await;
    bad_ws
        .stream
        .write_all(&[0x81, 0x02, b'h', b'i'])
        .await
        .expect("write unmasked");
    bad_ws.stream.flush().await.expect("flush");
    let (op, payload) = bad_ws.recv_frame().await;
    assert_eq!(op, 0x8);
    assert_eq!(u16::from_be_bytes([payload[0], payload[1]]), 1002);

    // 4. Invalid Close frame payload len==1 over TCP -> Close 1002
    let mut bad_close_ws = TestWsClient::connect(
        addr,
        "/v1/ws",
        &[("Authorization", "Bearer m5-extra-token")],
    )
    .await
    .expect("bad_close_ws connect");
    let _ = bad_close_ws.recv_json().await;
    bad_close_ws.send_frame(0x8, &[0x03]).await;
    let (op, payload) = bad_close_ws.recv_frame().await;
    assert_eq!(op, 0x8);
    assert_eq!(u16::from_be_bytes([payload[0], payload[1]]), 1002);

    // 5. POST /v1/auth/ws-ticket rate limiting on repeated invalid Bearer tokens
    let mut saw_429 = false;
    let bad_ticket_raw = format!(
        "POST /v1/auth/ws-ticket HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer wrong-token\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    for _ in 0..25 {
        let resp = send_http(addr, &bad_ticket_raw).await;
        if resp.status == 429 {
            saw_429 = true;
            break;
        }
        assert_eq!(resp.status, 401);
    }
    assert!(
        saw_429,
        "POST /v1/auth/ws-ticket must enforce rate limiting"
    );

    handle.shutdown().await;
}
