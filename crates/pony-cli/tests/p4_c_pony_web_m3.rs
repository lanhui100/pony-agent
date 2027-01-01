//! Milestone 3 (`GET /v1/fs/list` + SSE `retry: 3000`/`stream:shutdown` + `/livez` & `/readyz`) 集成测试。

use pony_agent_core::agent::control_plane::HostControlPlaneBuilder;
use pony_agent_core::agent::runtime::AgentRuntimeBuilder;
use pony_agent_core::agent::session::SessionStore;
use pony_cli::http_server::{HttpControlPlaneServer, HttpServerConfig};
use pony_cli::web_auth::generate_launch_token;
use serde_json::Value;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

fn make_test_plane() -> Arc<pony_agent_core::agent::control_plane::HostControlPlane> {
    let runtime = AgentRuntimeBuilder::new()
        .session_store(SessionStore::memory_only())
        .build();
    Arc::new(HostControlPlaneBuilder::new().runtime(runtime).build())
}

fn make_temp_dir(prefix: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "{prefix}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn percent_encode_query(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => {
                out.push_str(&format!("%{b:02X}"));
            }
        }
    }
    out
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

#[tokio::test]
async fn m3_fs_list_auth_and_device_rejection() {
    let token = generate_launch_token();
    let cfg = HttpServerConfig::loopback(0).with_bearer_token(Some(token.clone()));
    let handle = HttpControlPlaneServer::bind(make_test_plane(), cfg)
        .await
        .expect("bind");
    let addr = handle.local_addr();

    // 1. 无鉴权 -> 401
    let (st, _, _) = send_http(addr, "GET", "/v1/fs/list", None, None).await;
    assert_eq!(st, 401);

    // 2. 非 GET -> 405 + Allow: GET
    let (st, hdrs, _) = send_http(addr, "POST", "/v1/fs/list", Some(&token), Some("{}")).await;
    assert_eq!(st, 405);
    assert_eq!(hdrs.get("allow").map(String::as_str), Some("GET"));

    // 3. 配对 Device token -> 403 forbidden_principal
    let connect_body = serde_json::json!({
        "token": token,
        "deviceName": "test-phone"
    })
    .to_string();
    let (st, _, body) =
        send_http(addr, "POST", "/v1/auth/connect", None, Some(&connect_body)).await;
    assert_eq!(st, 201, "connect failed: {body}");
    let connect_json: Value = serde_json::from_str(&body).expect("json");
    let device_token = connect_json["deviceToken"].as_str().expect("deviceToken");

    let (st, _, body) = send_http(addr, "GET", "/v1/fs/list", Some(device_token), None).await;
    assert_eq!(st, 403, "expected 403 for device token, got: {body}");
    let err: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(err["error"]["code"], "forbidden_principal");

    // 4. LaunchBearer -> 200
    let (st, _, body) = send_http(addr, "GET", "/v1/fs/list", Some(&token), None).await;
    assert_eq!(st, 200, "expected 200, got: {body}");
    let ok: Value = serde_json::from_str(&body).expect("json");
    assert!(ok["current_path"].as_str().is_some());
    assert!(ok["home_path"].as_str().is_some());
    assert!(ok["entries"].is_array());

    handle.shutdown().await;
}

#[tokio::test]
async fn m3_fs_list_filtering_sorting_and_truncation() {
    let dir = make_temp_dir("pony_web_m3_fs");
    std::fs::create_dir(dir.join("Beta_dir")).expect("mkdir");
    std::fs::create_dir(dir.join("alpha_dir")).expect("mkdir");
    std::fs::create_dir(dir.join(".hidden_dir")).expect("mkdir");
    std::fs::write(dir.join("regular.txt"), "hello").expect("write");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(dir.join("alpha_dir"), dir.join("link_alpha")).expect("symlink");
        std::os::unix::fs::symlink(dir.join("does_not_exist"), dir.join("broken_link"))
            .expect("broken symlink");
    }

    let token = generate_launch_token();
    let cfg = HttpServerConfig::loopback(0).with_bearer_token(Some(token.clone()));
    let handle = HttpControlPlaneServer::bind(make_test_plane(), cfg)
        .await
        .expect("bind");
    let addr = handle.local_addr();
    let enc_dir = percent_encode_query(&dir.to_string_lossy());

    // 默认 dirs_only=true, show_hidden=false
    let (st, _, body) = send_http(
        addr,
        "GET",
        &format!("/v1/fs/list?path={enc_dir}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(st, 200, "list failed: {body}");
    let v: Value = serde_json::from_str(&body).expect("json");
    let names: Vec<&str> = v["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .filter_map(|e| e["name"].as_str())
        .collect();
    assert!(names.contains(&"alpha_dir"));
    assert!(names.contains(&"Beta_dir"));
    assert!(!names.contains(&".hidden_dir"));
    assert!(!names.contains(&"regular.txt"));
    let alpha_pos = names.iter().position(|&n| n == "alpha_dir").unwrap();
    let beta_pos = names.iter().position(|&n| n == "Beta_dir").unwrap();
    assert!(alpha_pos < beta_pos, "expected case-insensitive sort");
    assert_eq!(v["truncated"], false);
    assert!(v["parent_path"].as_str().is_some());

    // show_hidden=true
    let (st, _, body) = send_http(
        addr,
        "GET",
        &format!("/v1/fs/list?path={enc_dir}&show_hidden=true"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(st, 200);
    let v: Value = serde_json::from_str(&body).expect("json");
    let names: Vec<&str> = v["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["name"].as_str())
        .collect();
    assert!(names.contains(&".hidden_dir"));

    // dirs_only=false
    let (st, _, body) = send_http(
        addr,
        "GET",
        &format!("/v1/fs/list?path={enc_dir}&dirs_only=false"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(st, 200);
    let v: Value = serde_json::from_str(&body).expect("json");
    let has_file = v["entries"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["name"] == "regular.txt" && e["is_dir"] == false);
    assert!(has_file, "expected regular.txt with is_dir=false");

    // 截断上限 (>500)
    let big_dir = make_temp_dir("pony_web_m3_big");
    for i in 0..505 {
        std::fs::create_dir(big_dir.join(format!("d_{i:04}"))).expect("mkdir");
    }
    let enc_big = percent_encode_query(&big_dir.to_string_lossy());
    let (st, _, body) = send_http(
        addr,
        "GET",
        &format!("/v1/fs/list?path={enc_big}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(st, 200);
    let v: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(v["entries"].as_array().unwrap().len(), 500);
    assert_eq!(v["truncated"], true);

    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&big_dir);
}

#[tokio::test]
async fn m3_fs_list_blocks_sensitive_dirs_and_handles_edge_paths() {
    let dir = make_temp_dir("pony_web_m3_sec");
    let ssh_dir = dir.join(".ssh");
    std::fs::create_dir(&ssh_dir).expect("mkdir .ssh");
    let file_path = dir.join("note.txt");
    std::fs::write(&file_path, "hi").expect("write");
    #[cfg(unix)]
    let ssh_link = {
        let p = dir.join("sneaky_keys");
        std::os::unix::fs::symlink(&ssh_dir, &p).expect("symlink .ssh");
        p
    };

    let token = generate_launch_token();
    let cfg = HttpServerConfig::loopback(0).with_bearer_token(Some(token.clone()));
    let handle = HttpControlPlaneServer::bind(make_test_plane(), cfg)
        .await
        .expect("bind");
    let addr = handle.local_addr();

    // .ssh 直接拒绝 403
    let (st, _, body) = send_http(
        addr,
        "GET",
        &format!(
            "/v1/fs/list?path={}",
            percent_encode_query(&ssh_dir.to_string_lossy())
        ),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(st, 403, "expected 403 for .ssh, got: {body}");
    let v: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(v["error"]["code"], "forbidden_path");

    // 符号链接指向 .ssh -> 规范化后同样拒绝 403
    #[cfg(unix)]
    {
        let (st, _, body) = send_http(
            addr,
            "GET",
            &format!(
                "/v1/fs/list?path={}",
                percent_encode_query(&ssh_link.to_string_lossy())
            ),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(st, 403, "expected 403 for symlink to .ssh, got: {body}");
        let v: Value = serde_json::from_str(&body).expect("json");
        assert_eq!(v["error"]["code"], "forbidden_path");
    }

    // 文件路径 -> 400 not_a_directory
    let (st, _, _) = send_http(
        addr,
        "GET",
        &format!(
            "/v1/fs/list?path={}",
            percent_encode_query(&file_path.to_string_lossy())
        ),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(st, 400);

    // 不存在的路径 -> 404
    let (st, _, _) = send_http(
        addr,
        "GET",
        &format!(
            "/v1/fs/list?path={}",
            percent_encode_query(&dir.join("missing_xyz").to_string_lossy())
        ),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(st, 404);

    // 根目录 `/` 允许浏览且 parent_path 为 null
    #[cfg(unix)]
    {
        let (st, _, body) =
            send_http(addr, "GET", "/v1/fs/list?path=%2F", Some(&token), None).await;
        assert_eq!(st, 200, "root browse failed: {body}");
        let v: Value = serde_json::from_str(&body).expect("json");
        assert_eq!(v["current_path"], "/");
        assert!(v["parent_path"].is_null());
    }

    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn m3_sse_retry_and_graceful_shutdown_event() {
    let token = generate_launch_token();
    let cfg = HttpServerConfig::loopback(0).with_bearer_token(Some(token.clone()));
    let handle = HttpControlPlaneServer::bind(make_test_plane(), cfg)
        .await
        .expect("bind");
    let addr = handle.local_addr();

    let mut stream = TcpStream::connect(addr).await.expect("connect");
    let req = format!(
        "GET /v1/sessions/s1/events HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nAccept: text/event-stream\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).await.expect("write");
    stream.flush().await.expect("flush");

    let mut reader = BufReader::new(stream);
    let mut header_line = String::new();
    reader.read_line(&mut header_line).await.expect("status");
    assert!(
        header_line.contains("200"),
        "unexpected status: {header_line}"
    );
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).await.expect("header");
        if line == "\r\n" || line == "\n" || line.is_empty() {
            break;
        }
    }

    // 读取初始帧，验证 retry: 3000 在 : connected 之前到达
    let mut saw_retry = false;
    let mut saw_connected = false;
    for _ in 0..16 {
        let mut line = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            reader.read_line(&mut line),
        )
        .await
        .expect("timeout")
        .expect("read");
        let trimmed = line.trim();
        if trimmed == "retry: 3000" {
            saw_retry = true;
        }
        if trimmed == ": connected" {
            assert!(saw_retry, "retry: 3000 must precede : connected");
            saw_connected = true;
            break;
        }
    }
    assert!(saw_retry && saw_connected);

    // 触发优雅停机，验证收到 event: stream:shutdown
    let shutdown_task = tokio::spawn(async move {
        handle.shutdown().await;
    });

    let mut rest = String::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        reader.read_to_string(&mut rest),
    )
    .await
    .expect("timeout waiting for shutdown frame")
    .expect("read rest");
    assert!(
        rest.contains("event: stream:shutdown"),
        "expected stream:shutdown frame, got: {rest:?}"
    );
    assert!(
        rest.contains(r#"{"reason":"server_shutdown"}"#),
        "expected server_shutdown reason, got: {rest:?}"
    );

    shutdown_task.await.expect("shutdown join");
}

#[tokio::test]
async fn m3_health_probes_livez_readyz_and_spa_bypass() {
    let web_dir = make_temp_dir("pony_web_m3_spa");
    std::fs::write(
        web_dir.join("index.html"),
        "<html><head></head><body>SPA</body></html>",
    )
    .expect("write index");

    let token = generate_launch_token();
    let cfg = HttpServerConfig::loopback(0)
        .with_bearer_token(Some(token))
        .with_web_dir(Some(web_dir.clone()));
    let handle = HttpControlPlaneServer::bind(make_test_plane(), cfg)
        .await
        .expect("bind");
    let addr = handle.local_addr();

    // 无需鉴权且不被 SPA 拦截
    let (st, _, body) = send_http(addr, "GET", "/livez", None, None).await;
    assert_eq!(st, 200);
    let v: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(v["status"], "ok");

    let (st, _, body) = send_http(addr, "HEAD", "/livez", None, None).await;
    assert_eq!(st, 200);
    assert!(body.is_empty());

    let (st, hdrs, _) = send_http(addr, "POST", "/livez", None, None).await;
    assert_eq!(st, 405);
    assert_eq!(hdrs.get("allow").map(String::as_str), Some("GET, HEAD"));

    let (st, _, body) = send_http(addr, "GET", "/readyz", None, None).await;
    assert_eq!(st, 200);
    let v: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(v["status"], "ready");

    let (st, _, body) = send_http(addr, "HEAD", "/readyz", None, None).await;
    assert_eq!(st, 200);
    assert!(body.is_empty());

    // 原有 /health 保持兼容
    let (st, _, body) = send_http(addr, "GET", "/health", None, None).await;
    assert_eq!(st, 200);
    let v: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(v["status"], "ok");

    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&web_dir);
}

#[tokio::test]
async fn m3_fs_list_web_mode_enforces_workspace_fs_root_boundary() {
    let base = make_temp_dir("pony_web_m3_fs_root");
    let web_dir = base.join("dist");
    let workspace_dir = base.join("workspace");
    let outside_dir = base.join("outside");
    std::fs::create_dir_all(&web_dir).expect("mkdir web_dir");
    std::fs::create_dir_all(workspace_dir.join("src")).expect("mkdir workspace/src");
    std::fs::create_dir_all(&outside_dir).expect("mkdir outside");
    std::fs::write(
        web_dir.join("index.html"),
        "<html><head></head><body>SPA</body></html>",
    )
    .expect("write index");

    let token = generate_launch_token();
    let cfg = HttpServerConfig::loopback(0)
        .with_bearer_token(Some(token.clone()))
        .with_web_dir(Some(web_dir))
        .with_fs_root(Some(workspace_dir.clone()));
    let handle = HttpControlPlaneServer::bind(make_test_plane(), cfg)
        .await
        .expect("bind");
    let addr = handle.local_addr();

    // 默认路径落在 workspace_dir，且 parent_path 钳制为 null
    let (st, _, body) = send_http(addr, "GET", "/v1/fs/list", Some(&token), None).await;
    assert_eq!(st, 200, "body={body}");
    let v: Value = serde_json::from_str(&body).expect("json");
    assert!(v["parent_path"].is_null(), "parent_path={}", v["parent_path"]);
    let names: Vec<&str> = v["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .filter_map(|e| e["name"].as_str())
        .collect();
    assert!(names.contains(&"src"), "names={names:?}");

    // 请求 workspace_dir 之外的路径必须返回 403 forbidden_path
    let outside_q = outside_dir.to_string_lossy();
    let (st, _, body) = send_http(
        addr,
        "GET",
        &format!("/v1/fs/list?path={outside_q}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(st, 403, "expected 403 outside workspace, got {st}: {body}");
    assert!(
        body.contains("forbidden_path"),
        "expected forbidden_path, got: {body}"
    );

    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&base);
}
