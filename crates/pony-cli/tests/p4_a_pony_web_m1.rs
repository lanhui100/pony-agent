//! Milestone 1 (`pony web`) 端到端集成测试。
//!
//! 覆盖：
//! 1. 静态 SPA 托管（`/` `<base href="./">` 注入 + 安全头、`HEAD` 零体响应、弱 ETag / 304 / `*`、SPA fallback、编码路径遍历与符号链接逃逸 403、畸形编码 400、`/v1/*` 不回退 SPA）；
//! 2. `POST /v1/auth/exchange`（纯 HTTP 返回 memory_token 且不发 Cookie；HTTPS 代理下仅发 `__Host-pony_session` Cookie 且不回传明文 sessionToken，Cookie 仅在 HTTPS 通道生效）与 `POST /v1/auth/logout`；
//! 3. `POST /v1/auth/sse-ticket`（强制 `sessionId`、跨会话拒绝、单次消费防重放）；
//! 4. `POST /v1/auth/connect` + `GET/DELETE /v1/auth/devices`（`Device` 令牌不可越权管理设备 403、`LaunchBearer` 可列举与吊销）；
//! 5. CORS `OPTIONS` 预检精确白名单匹配、拒绝返回 403、`Vary: Origin` 与实际响应 ACAO；
//! 6. `pony serve` 无 `web_dir` 兼容性（`/` 返回 401/404 而不回退 SPA）。

use pony_agent_core::agent::control_plane::HostControlPlaneBuilder;
use pony_agent_core::agent::runtime::AgentRuntimeBuilder;
use pony_agent_core::agent::session::SessionStore;
use pony_cli::http_server::{HttpControlPlaneServer, HttpServerConfig};
use pony_cli::web_auth::{SESSION_COOKIE_NAME, generate_launch_token};
use serde_json::Value;
use std::collections::HashMap;
use std::net::SocketAddr;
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

async fn send_raw_http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    extra_headers: &[(&str, &str)],
    body: Option<&str>,
) -> (u16, HashMap<String, String>, String) {
    let mut stream = TcpStream::connect(addr).await.expect("connect server");
    let body_bytes = body.unwrap_or("");
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Length: {}\r\n",
        body_bytes.len()
    );
    if body.is_some() {
        req.push_str("Content-Type: application/json\r\n");
    }
    for (k, v) in extra_headers {
        req.push_str(&format!("{k}: {v}\r\n"));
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
    let mut lines = head.lines();
    let status_line = lines.next().expect("status line");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status");
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    (status, headers, resp_body.to_string())
}

#[tokio::test]
async fn m1_static_spa_etag_head_traversal_and_api_isolation() {
    let tmp_dir = std::env::temp_dir().join(format!("pony_web_m1_{}", uuid::Uuid::new_v4()));
    let dist = tmp_dir.join("dist");
    std::fs::create_dir_all(dist.join("assets")).expect("mkdir dist/assets");
    std::fs::write(
        dist.join("index.html"),
        "<!doctype html><!-- <head> --><html><header>h</header><HEAD lang=\"en\"><title>Pony</title></HEAD><body>app</body></html>",
    )
    .expect("write index");
    std::fs::write(dist.join("assets/app-1a2b3c4d.js"), "console.log('pony');").expect("write js");
    std::fs::write(dist.join("assets/icon.svg"), "<svg></svg>").expect("write svg");

    let outside = tmp_dir.join("secret.txt");
    std::fs::write(&outside, "TOP_SECRET").expect("write outside");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, dist.join("leak.txt")).expect("symlink");

    let token = generate_launch_token();
    let cfg = HttpServerConfig::loopback(0)
        .with_bearer_token(Some(token.clone()))
        .with_web_dir(Some(dist));
    let handle = HttpControlPlaneServer::bind(make_test_plane(), cfg)
        .await
        .expect("bind server");
    let addr = handle.local_addr();

    // 1. GET / serves index.html with <base href="./"> after real <HEAD> and security headers
    let (status, headers, body) = send_raw_http(addr, "GET", "/", &[], None).await;
    assert_eq!(status, 200);
    assert!(
        body.contains("<HEAD lang=\"en\"><base href=\"./\"><title>Pony</title>"),
        "body={body}"
    );
    assert_eq!(
        headers.get("cache-control").map(String::as_str),
        Some("no-store")
    );
    assert_eq!(
        headers.get("x-frame-options").map(String::as_str),
        Some("DENY")
    );
    assert_eq!(
        headers.get("referrer-policy").map(String::as_str),
        Some("no-referrer")
    );
    assert!(
        headers
            .get("content-security-policy")
            .is_some_and(|v| v.contains("frame-ancestors 'none'"))
    );

    // 2. HEAD / returns 200 with Content-Length and empty body
    let (status, headers, head_body) = send_raw_http(addr, "HEAD", "/", &[], None).await;
    assert_eq!(status, 200);
    assert!(head_body.is_empty());
    assert_eq!(
        headers.get("content-length").map(String::as_str),
        Some(body.len().to_string().as_str())
    );

    // 3. Static asset returns weak ETag + no-cache, HEAD empty, If-None-Match -> 304, SVG sandbox CSP
    let (status, headers, js_body) =
        send_raw_http(addr, "GET", "/assets/app-1a2b3c4d.js", &[], None).await;
    assert_eq!(status, 200);
    assert_eq!(js_body, "console.log('pony');");
    assert_eq!(
        headers.get("cache-control").map(String::as_str),
        Some("no-cache")
    );
    let etag = headers.get("etag").expect("etag header").clone();
    let (status304, _, body304) = send_raw_http(
        addr,
        "GET",
        "/assets/app-1a2b3c4d.js",
        &[("If-None-Match", &etag)],
        None,
    )
    .await;
    assert_eq!(status304, 304);
    assert!(body304.is_empty());

    let (status_star, _, _) = send_raw_http(
        addr,
        "GET",
        "/assets/app-1a2b3c4d.js",
        &[("If-None-Match", "*")],
        None,
    )
    .await;
    assert_eq!(status_star, 304);

    let (status_svg, svg_headers, _) =
        send_raw_http(addr, "GET", "/assets/icon.svg", &[], None).await;
    assert_eq!(status_svg, 200);
    assert_eq!(
        svg_headers
            .get("content-security-policy")
            .map(String::as_str),
        Some("sandbox")
    );

    // 4. SPA fallback on client route
    let (status, _, body) = send_raw_http(addr, "GET", "/sessions/abc-123", &[], None).await;
    assert_eq!(status, 200);
    assert!(body.contains("<base href=\"./\">"));

    // 5. Path traversal, encoded traversal, malformed encoding & symlink escape
    for forbidden in ["/../../etc/passwd", "/%2e%2e/etc/passwd", "/%5csecret"] {
        let (status, _, _) = send_raw_http(addr, "GET", forbidden, &[], None).await;
        assert_eq!(status, 403, "expected 403 for {forbidden}");
    }
    let (status, _, _) = send_raw_http(addr, "GET", "/%ZZbad", &[], None).await;
    assert_eq!(status, 400);
    #[cfg(unix)]
    {
        let (status, _, body) = send_raw_http(addr, "GET", "/leak.txt", &[], None).await;
        assert_eq!(status, 403);
        assert!(!body.contains("TOP_SECRET"));
    }

    // 6. Unknown /v1/* route must NOT fall back to SPA index.html
    let auth_header = format!("Bearer {token}");
    let (status, headers, body) = send_raw_http(
        addr,
        "GET",
        "/v1/does-not-exist",
        &[("Authorization", &auth_header)],
        None,
    )
    .await;
    assert_eq!(status, 404);
    assert!(
        headers
            .get("content-type")
            .is_some_and(|v| v.contains("application/json"))
    );
    assert!(!body.contains("<html"));

    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[tokio::test]
async fn m1_auth_exchange_logout_sse_ticket_devices_and_cors() {
    let token = generate_launch_token();
    let cfg = HttpServerConfig::loopback(0)
        .with_bearer_token(Some(token.clone()))
        .with_cors_origins(vec!["https://app.example.com".to_string()])
        .with_trust_proxy_proto(true);
    let handle = HttpControlPlaneServer::bind(make_test_plane(), cfg)
        .await
        .expect("bind server");
    let addr = handle.local_addr();

    // 1. CORS preflight: exact match allowed (204), non-match rejected (403 + Vary: Origin)
    let (status, headers, _) = send_raw_http(
        addr,
        "OPTIONS",
        "/v1/sessions",
        &[
            ("Origin", "https://app.example.com"),
            ("Access-Control-Request-Method", "POST"),
        ],
        None,
    )
    .await;
    assert_eq!(status, 204);
    assert_eq!(
        headers
            .get("access-control-allow-origin")
            .map(String::as_str),
        Some("https://app.example.com")
    );
    let (status_bad, headers_bad, _) = send_raw_http(
        addr,
        "OPTIONS",
        "/v1/sessions",
        &[("Origin", "https://evil.example.com")],
        None,
    )
    .await;
    assert_eq!(status_bad, 403);
    assert!(!headers_bad.contains_key("access-control-allow-origin"));
    assert_eq!(headers_bad.get("vary").map(String::as_str), Some("Origin"));

    // 2. POST /v1/auth/exchange on plain HTTP -> memory_token, NO Set-Cookie
    let (status, _, _) = send_raw_http(
        addr,
        "POST",
        "/v1/auth/exchange",
        &[],
        Some(r#"{"token":"wrong"}"#),
    )
    .await;
    assert_eq!(status, 401);

    let (status, headers, body) = send_raw_http(
        addr,
        "POST",
        "/v1/auth/exchange",
        &[("Origin", "https://app.example.com")],
        Some(&format!(r#"{{"token":"{token}"}}"#)),
    )
    .await;
    assert_eq!(status, 200);
    assert!(!headers.contains_key("set-cookie"));
    assert_eq!(
        headers
            .get("access-control-allow-origin")
            .map(String::as_str),
        Some("https://app.example.com")
    );
    let v: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(v["mode"], "memory_token");
    let session_token = v["sessionToken"]
        .as_str()
        .expect("sessionToken")
        .to_string();
    assert!(!session_token.is_empty());

    // 3. Session token works for /v1/sessions, rejects unscoped SSE ticket (400), accepts scoped ticket
    let session_auth = format!("Bearer {session_token}");
    let (status, _, _) = send_raw_http(
        addr,
        "GET",
        "/v1/sessions",
        &[("Authorization", &session_auth)],
        None,
    )
    .await;
    assert_eq!(status, 200);

    let (status_no_sid, _, _) = send_raw_http(
        addr,
        "POST",
        "/v1/auth/sse-ticket",
        &[("Authorization", &session_auth)],
        Some("{}"),
    )
    .await;
    assert_eq!(status_no_sid, 400);

    let (status, _, body) = send_raw_http(
        addr,
        "POST",
        "/v1/auth/sse-ticket",
        &[("Authorization", &session_auth)],
        Some(r#"{"sessionId":"sess-m1-sse"}"#),
    )
    .await;
    assert_eq!(status, 200);
    let v: Value = serde_json::from_str(&body).expect("json");
    let ticket = v["ticket"].as_str().expect("ticket").to_string();

    // 4. First SSE connect with ?ticket= succeeds (200 text/event-stream)
    {
        let mut stream = TcpStream::connect(addr).await.expect("connect sse");
        let req = format!(
            "GET /v1/sessions/sess-m1-sse/events?ticket={ticket} HTTP/1.1\r\nHost: {addr}\r\nAccept: text/event-stream\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).await.expect("write sse");
        stream.flush().await.expect("flush sse");
        let mut reader = BufReader::new(stream);
        let mut status_line = String::new();
        tokio::time::timeout(Duration::from_secs(3), reader.read_line(&mut status_line))
            .await
            .expect("sse status timeout")
            .expect("read sse status");
        assert!(
            status_line.contains("200"),
            "expected 200 for first SSE ticket, got {status_line}"
        );
    }

    // 5. Reusing the same SSE ticket fails with 401; cross-session ticket fails with 401
    let (status, _, _) = send_raw_http(
        addr,
        "GET",
        &format!("/v1/sessions/sess-m1-sse/events?ticket={ticket}"),
        &[],
        None,
    )
    .await;
    assert_eq!(status, 401);

    let (_, _, body_other) = send_raw_http(
        addr,
        "POST",
        "/v1/auth/sse-ticket",
        &[("Authorization", &session_auth)],
        Some(r#"{"sessionId":"sess-a"}"#),
    )
    .await;
    let ticket_a = serde_json::from_str::<Value>(&body_other).unwrap()["ticket"]
        .as_str()
        .unwrap()
        .to_string();
    let (status_cross, _, _) = send_raw_http(
        addr,
        "GET",
        &format!("/v1/sessions/sess-b/events?ticket={ticket_a}"),
        &[],
        None,
    )
    .await;
    assert_eq!(status_cross, 401);

    // 6. POST /v1/auth/logout revokes browser session immediately
    let (status_logout, _, _) = send_raw_http(
        addr,
        "POST",
        "/v1/auth/logout",
        &[("Authorization", &session_auth)],
        Some("{}"),
    )
    .await;
    assert_eq!(status_logout, 200);
    let (status_after_logout, _, _) = send_raw_http(
        addr,
        "GET",
        "/v1/sessions",
        &[("Authorization", &session_auth)],
        None,
    )
    .await;
    assert_eq!(status_after_logout, 401);

    handle.shutdown().await;
}

#[tokio::test]
async fn m1_devices_principal_isolation_and_https_cookie_roundtrip() {
    let token = generate_launch_token();
    let cfg = HttpServerConfig::loopback(0)
        .with_bearer_token(Some(token.clone()))
        .with_trust_proxy_proto(true);
    let handle = HttpControlPlaneServer::bind(make_test_plane(), cfg)
        .await
        .expect("bind server");
    let addr = handle.local_addr();

    // 1. Device connect: Device token can call /v1/sessions, CANNOT list/revoke devices (403); LaunchBearer can
    let (status, _, body) = send_raw_http(
        addr,
        "POST",
        "/v1/auth/connect",
        &[],
        Some(&format!(
            r#"{{"token":"{token}","deviceName":"iPhone 16 Pro"}}"#
        )),
    )
    .await;
    assert_eq!(status, 201);
    let v: Value = serde_json::from_str(&body).expect("json");
    let device_id = v["deviceId"].as_str().expect("deviceId").to_string();
    let device_token = v["deviceToken"].as_str().expect("deviceToken").to_string();

    let dev_auth = format!("Bearer {device_token}");
    let (status, _, _) = send_raw_http(
        addr,
        "GET",
        "/v1/sessions",
        &[("Authorization", &dev_auth)],
        None,
    )
    .await;
    assert_eq!(status, 200);

    let (status_dev_list, _, _) = send_raw_http(
        addr,
        "GET",
        "/v1/auth/devices",
        &[("Authorization", &dev_auth)],
        None,
    )
    .await;
    assert_eq!(status_dev_list, 403);

    let (status_dev_revoke, _, _) = send_raw_http(
        addr,
        "DELETE",
        &format!("/v1/auth/devices/{device_id}"),
        &[("Authorization", &dev_auth)],
        None,
    )
    .await;
    assert_eq!(status_dev_revoke, 403);

    let owner_auth = format!("Bearer {token}");
    let (status, _, body) = send_raw_http(
        addr,
        "GET",
        "/v1/auth/devices",
        &[("Authorization", &owner_auth)],
        None,
    )
    .await;
    assert_eq!(status, 200);
    assert!(body.contains(&device_id));
    assert!(!body.contains(&device_token));

    let (status, _, _) = send_raw_http(
        addr,
        "DELETE",
        &format!("/v1/auth/devices/{device_id}"),
        &[("Authorization", &owner_auth)],
        None,
    )
    .await;
    assert_eq!(status, 200);

    // Revoked device token is rejected immediately
    let (status, _, _) = send_raw_http(
        addr,
        "GET",
        "/v1/sessions",
        &[("Authorization", &dev_auth)],
        None,
    )
    .await;
    assert_eq!(status, 401);

    // 8. HTTPS-proxied exchange sets __Host-pony_session cookie ONLY (no sessionToken in JSON),
    //    and cookie authenticates over HTTPS while failing on plain HTTP
    let (status, headers, body) = send_raw_http(
        addr,
        "POST",
        "/v1/auth/exchange",
        &[("X-Forwarded-Proto", "https")],
        Some(&format!(r#"{{"token":"{token}"}}"#)),
    )
    .await;
    assert_eq!(status, 200);
    let cookie = headers.get("set-cookie").expect("set-cookie on https");
    assert!(cookie.starts_with(&format!("{SESSION_COOKIE_NAME}=")));
    assert!(cookie.contains("HttpOnly"));
    assert!(cookie.contains("Secure"));
    assert!(cookie.contains("SameSite=Strict"));
    let v: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(v["mode"], "cookie");
    assert!(v.get("sessionToken").is_none());

    let cookie_pair = cookie.split(';').next().unwrap();
    let (status_https_cookie, _, _) = send_raw_http(
        addr,
        "GET",
        "/v1/sessions",
        &[("X-Forwarded-Proto", "https"), ("Cookie", cookie_pair)],
        None,
    )
    .await;
    assert_eq!(status_https_cookie, 200);

    let (status_http_cookie, _, _) = send_raw_http(
        addr,
        "GET",
        "/v1/sessions",
        &[("Cookie", cookie_pair)],
        None,
    )
    .await;
    assert_eq!(status_http_cookie, 401);

    handle.shutdown().await;
}

#[tokio::test]
async fn m1_serve_without_web_dir_does_not_serve_spa() {
    let token = generate_launch_token();
    let cfg = HttpServerConfig::loopback(0).with_bearer_token(Some(token.clone()));
    let handle = HttpControlPlaneServer::bind(make_test_plane(), cfg)
        .await
        .expect("bind server");
    let addr = handle.local_addr();

    let (status, _, body) = send_raw_http(addr, "GET", "/", &[], None).await;
    assert_eq!(status, 401);
    assert!(!body.contains("<html"));

    handle.shutdown().await;
}
