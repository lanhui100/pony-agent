//! `pony serve` 端到端实测发现的 6 项服务端加固回归测试：
//! 1. 标识符校验拒绝首尾空白与 `\r\n` 控制字符（不再先 `.trim()` 吞掉非法字符）；
//! 2. `/v1/nodes/*` 路由先完成百分号解码再分发（支持 `node%2D1` 并拒绝 `%ZZ`）；
//! 3. `/v1/nodes/*` 对已知路径的错误 HTTP 方法返回 `405` + `Allow` 头；
//! 4. `/v1/fs/list` 在父目录列举中隐藏敏感凭证目录（含大小写变体及指向敏感目录的符号链接）；
//! 5. `/v1/fs/list` 对非法布尔查询参数返回 `400 invalid_query_param`；
//! 6. 活跃 SSE 连接在服务端优雅停机时收到 `event: stream:shutdown`。

use pony_agent_core::agent::control_plane::HostControlPlaneBuilder;
use pony_agent_core::agent::runtime::AgentRuntimeBuilder;
use pony_agent_core::agent::session::SessionStore;
use pony_cli::http_server::{HttpControlPlaneServer, HttpServerConfig};
use serde_json::{json, Value};
use std::net::SocketAddr;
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
) -> (u16, String, String) {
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
    (status, head.to_string(), resp_body.to_string())
}

fn header_value(head: &str, name: &str) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    head.lines().skip(1).find_map(|line| {
        let (k, v) = line.split_once(':')?;
        if k.trim().to_ascii_lowercase() == lower {
            Some(v.trim().to_string())
        } else {
            None
        }
    })
}

#[tokio::test]
async fn identifier_validation_rejects_leading_trailing_whitespace_and_crlf() {
    let plane = make_test_plane();
    let cfg = HttpServerConfig::loopback(0);
    let handle = HttpControlPlaneServer::bind(plane, cfg)
        .await
        .expect("bind server");
    let addr = handle.local_addr();

    for bad_id in ["sess-crlf\r\n", "  sess-sp  ", "\tsess-tab", "   "] {
        let payload = json!({ "sessionId": bad_id }).to_string();
        let (status, _, body) = send_http(addr, "POST", "/v1/sessions", None, Some(&payload)).await;
        assert_eq!(
            status, 400,
            "sessionId={bad_id:?} must be rejected with 400, got {status}: {body}"
        );
    }

    let (status, _, _) = send_http(
        addr,
        "POST",
        "/v1/sessions",
        None,
        Some(r#"{"sessionId":"sess-valid-1"}"#),
    )
    .await;
    assert_eq!(status, 201);

    for bad_turn_id in ["t1\n", "t1\r\n", " t1 "] {
        let payload = json!({ "message": "hello", "turnId": bad_turn_id }).to_string();
        let (status, _, body) = send_http(
            addr,
            "POST",
            "/v1/sessions/sess-valid-1/turns",
            None,
            Some(&payload),
        )
        .await;
        assert_eq!(
            status, 400,
            "turnId={bad_turn_id:?} must be rejected with 400, got {status}: {body}"
        );
    }

    for bad_req_id in ["req-1\r\n", " req-1 "] {
        let payload = json!({ "requestId": bad_req_id, "decision": "approve" }).to_string();
        let (status, _, body) = send_http(
            addr,
            "POST",
            "/v1/sessions/sess-valid-1/approvals",
            None,
            Some(&payload),
        )
        .await;
        assert_eq!(
            status, 400,
            "requestId={bad_req_id:?} must be rejected with 400, got {status}: {body}"
        );
    }

    handle.shutdown().await;
}

#[tokio::test]
async fn node_routes_decode_percent_encoding_and_return_405_with_allow() {
    let plane = make_test_plane();
    let cfg = HttpServerConfig::loopback(0);
    let handle = HttpControlPlaneServer::bind(plane, cfg)
        .await
        .expect("bind server");
    let addr = handle.local_addr();

    let reg = json!({
        "nodeId": "node-1",
        "hostname": "edge-a",
        "version": "1.0.0"
    })
    .to_string();
    let (status, _, body) = send_http(addr, "POST", "/v1/nodes", None, Some(&reg)).await;
    assert_eq!(status, 200, "register failed: {body}");

    // Percent-encoded valid node_id (`node%2D1` -> `node-1`)
    let (status, _, body) = send_http(
        addr,
        "POST",
        "/v1/nodes/node%2D1/heartbeat",
        None,
        Some("{}"),
    )
    .await;
    assert_eq!(status, 200, "percent-encoded node_id must succeed: {body}");

    // Malformed percent-encoding -> 400 invalid_path_encoding
    let (status, _, body) = send_http(addr, "GET", "/v1/nodes/bad%ZZ/commands", None, None).await;
    assert_eq!(status, 400, "malformed percent-encoding must fail: {body}");
    assert!(body.contains("invalid_path_encoding"), "body={body}");

    // Wrong HTTP methods -> 405 + Allow
    let cases = [
        ("DELETE", "/v1/nodes", "GET, POST"),
        ("PUT", "/v1/nodes/node-1/heartbeat", "POST"),
        ("GET", "/v1/nodes/node-1/results", "POST"),
        ("DELETE", "/v1/nodes/node-1/commands", "GET, POST"),
        ("PATCH", "/v1/nodes/node-1/events", "GET, POST"),
        ("POST", "/v1/nodes/node-1/results/cmd-1", "GET"),
    ];
    for (method, path, expected_allow) in cases {
        let (status, head, body) = send_http(addr, method, path, None, None).await;
        assert_eq!(
            status, 405,
            "{method} {path} must return 405, got {status}: {body}"
        );
        assert_eq!(
            header_value(&head, "allow").as_deref(),
            Some(expected_allow),
            "Allow header mismatch for {method} {path}"
        );
    }

    handle.shutdown().await;
}

#[tokio::test]
async fn fs_list_hides_sensitive_dirs_and_rejects_invalid_bool_params() {
    let tmp = std::env::temp_dir().join(format!("pony-fs-reg-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(tmp.join("normal-dir")).expect("create normal-dir");
    for sens in [".ssh", ".gnupg", ".aws", ".kube", ".SSH"] {
        std::fs::create_dir_all(tmp.join(sens)).expect("create sensitive dir");
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(tmp.join(".ssh"), tmp.join("link-to-ssh"))
            .expect("create symlink to .ssh");
    }

    let plane = make_test_plane();
    let cfg = HttpServerConfig::loopback(0);
    let handle = HttpControlPlaneServer::bind(plane, cfg)
        .await
        .expect("bind server");
    let addr = handle.local_addr();
    let path_str = tmp.to_string_lossy().to_string();

    // show_hidden=true must NOT expose sensitive directories or symlinks to them
    let (status, _, body) = send_http(
        addr,
        "GET",
        &format!("/v1/fs/list?path={path_str}&show_hidden=true&dirs_only=true"),
        None,
        None,
    )
    .await;
    assert_eq!(status, 200, "fs list failed: {body}");
    let v: Value = serde_json::from_str(&body).expect("json");
    let names: Vec<String> = v["entries"]
        .as_array()
        .expect("entries array")
        .iter()
        .filter_map(|e| e["name"].as_str().map(ToString::to_string))
        .collect();
    assert!(names.iter().any(|n| n == "normal-dir"), "names={names:?}");
    for forbidden in [".ssh", ".gnupg", ".aws", ".kube", ".SSH", "link-to-ssh"] {
        assert!(
            !names.iter().any(|n| n == forbidden),
            "sensitive entry `{forbidden}` leaked in {names:?}"
        );
    }

    // Invalid boolean query params must return 400
    for q in ["show_hidden=notabool", "dirs_only=maybe"] {
        let (status, _, body) = send_http(
            addr,
            "GET",
            &format!("/v1/fs/list?path={path_str}&{q}"),
            None,
            None,
        )
        .await;
        assert_eq!(status, 400, "{q} must return 400, got {status}: {body}");
        assert!(body.contains("invalid_query_param"), "body={body}");
    }

    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn sse_stream_emits_shutdown_frame_on_graceful_shutdown() {
    let plane = make_test_plane();
    let cfg = HttpServerConfig::loopback(0);
    let handle = HttpControlPlaneServer::bind(plane, cfg)
        .await
        .expect("bind server");
    let addr = handle.local_addr();

    let mut stream = TcpStream::connect(addr).await.expect("connect sse");
    let req = format!("GET /v1/sessions/sess-sse-sd/events HTTP/1.1\r\nHost: {addr}\r\n\r\n");
    stream.write_all(req.as_bytes()).await.expect("write sse");
    stream.flush().await.expect("flush sse");

    let mut buf = Vec::new();
    let mut tmp = [0u8; 1024];
    loop {
        let n = stream.read(&mut tmp).await.expect("read sse");
        assert!(n > 0, "unexpected EOF before connected");
        buf.extend_from_slice(&tmp[..n]);
        if String::from_utf8_lossy(&buf).contains(": connected\n\n") {
            break;
        }
    }

    let shutdown_task = tokio::spawn(async move {
        handle.shutdown().await;
    });

    let mut tail = Vec::new();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(3), stream.read_to_end(&mut tail))
        .await;
    let _ = shutdown_task.await;

    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&buf),
        String::from_utf8_lossy(&tail)
    );
    assert!(
        combined.contains("event: stream:shutdown"),
        "expected stream:shutdown frame on graceful shutdown, got:\n{combined}"
    );
}
