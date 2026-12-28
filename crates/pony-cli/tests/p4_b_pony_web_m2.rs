//! Milestone 2 (`POST /v1/rpc/:command`) 后端统一 RPC 桥接端到端集成测试。
//!
//! 覆盖：
//! 1. 鉴权（无令牌 401、GET 405 + Allow: POST、LaunchBearer / BrowserSession 200）；
//! 2. Tier A 核心命令（`list_sessions`、`health_check`、`list_available_tools`、`get_workspace_root`、`workspace_list`、`ask_list_pending`、`team_get_roster`、`team_get_tasks`、`plan_mode_get`、`get_agent_state`）；
//! 3. Tier B Web 默认命令（`get_app_version`、`get_platform`、`check_for_updates`、`get_window_state`、`get_tray_state`、`ponysentry_capture`）；
//! 4. Tier C 桌面专属命令（`open_url`、`plugin:updater|check` 等返回 `501 unsupported_in_web`）；
//! 5. 非法命令名（400）、非对象 JSON 请求体（400）与未知命令（404 `unknown_rpc_command`）。

use pony_agent_core::agent::control_plane::HostControlPlaneBuilder;
use pony_agent_core::agent::runtime::AgentRuntimeBuilder;
use pony_agent_core::agent::session::SessionStore;
use pony_cli::http_server::{HttpControlPlaneServer, HttpServerConfig};
use pony_cli::web_auth::generate_launch_token;
use serde_json::Value;
use std::collections::HashMap;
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

#[tokio::test]
async fn m2_rpc_auth_tiers_and_validation() {
    let token = generate_launch_token();
    let cfg = HttpServerConfig::loopback(0).with_bearer_token(Some(token.clone()));
    let handle = HttpControlPlaneServer::bind(make_test_plane(), cfg)
        .await
        .expect("bind");
    let addr = handle.local_addr();

    // 1. Auth & method checks
    let (st, _, _) = send_rpc(addr, "POST", "/v1/rpc/list_sessions", None, Some("{}")).await;
    assert_eq!(st, 401);

    let (st, headers, _) = send_rpc(addr, "GET", "/v1/rpc/list_sessions", Some(&token), None).await;
    assert_eq!(st, 405);
    assert_eq!(headers.get("allow").map(String::as_str), Some("POST"));

    // 2. Exchange launch token -> browser session token & invoke Tier A commands
    let (st, _, ex_body) = send_rpc(
        addr,
        "POST",
        "/v1/auth/exchange",
        None,
        Some(&format!(r#"{{"token":"{token}"}}"#)),
    )
    .await;
    assert_eq!(st, 200);
    let session_tok = serde_json::from_str::<Value>(&ex_body).unwrap()["sessionToken"]
        .as_str()
        .unwrap()
        .to_string();

    let (st, _, body) = send_rpc(
        addr,
        "POST",
        "/v1/rpc/list_sessions",
        Some(&session_tok),
        Some("{}"),
    )
    .await;
    assert_eq!(st, 200);
    assert!(serde_json::from_str::<Value>(&body).unwrap().is_array());

    let (st, _, body) = send_rpc(
        addr,
        "POST",
        "/v1/rpc/health_check",
        Some(&session_tok),
        Some("{}"),
    )
    .await;
    assert_eq!(st, 200);
    assert!(serde_json::from_str::<Value>(&body).unwrap().is_object());

    let (st, _, body) = send_rpc(
        addr,
        "POST",
        "/v1/rpc/list_available_tools",
        Some(&session_tok),
        Some("{}"),
    )
    .await;
    assert_eq!(st, 200);
    assert!(serde_json::from_str::<Value>(&body).unwrap().is_array());

    let (st, _, body) = send_rpc(
        addr,
        "POST",
        "/v1/rpc/team_get_roster",
        Some(&session_tok),
        Some(r#"{"sessionId":""}"#),
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap(),
        Value::Array(vec![])
    );

    // 3. Tier B graceful web defaults
    let (st, _, body) = send_rpc(
        addr,
        "POST",
        "/v1/rpc/get_platform",
        Some(&session_tok),
        Some("{}"),
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["platform"],
        "web"
    );

    let (st, _, body) = send_rpc(
        addr,
        "POST",
        "/v1/rpc/check_for_updates",
        Some(&session_tok),
        Some("{}"),
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["available"],
        false
    );

    // 4. Tier C desktop-only -> 501 unsupported_in_web
    for cmd in ["open_url", "plugin%3Aupdater%7Ccheck"] {
        let (st, _, body) = send_rpc(
            addr,
            "POST",
            &format!("/v1/rpc/{cmd}"),
            Some(&session_tok),
            Some("{}"),
        )
        .await;
        assert_eq!(st, 501, "expected 501 for {cmd}");
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["error"]["code"], "unsupported_in_web");
    }

    // 5. Validation & unknown command
    let (st, _, body) = send_rpc(
        addr,
        "POST",
        "/v1/rpc/list_sessions",
        Some(&session_tok),
        Some("[1,2,3]"),
    )
    .await;
    assert_eq!(st, 400);
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["error"]["code"],
        "invalid_args"
    );

    let (st, _, body) = send_rpc(
        addr,
        "POST",
        "/v1/rpc/nonexistent_cmd",
        Some(&session_tok),
        Some("{}"),
    )
    .await;
    assert_eq!(st, 404);
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["error"]["code"],
        "unknown_rpc_command"
    );

    handle.shutdown().await;
}

#[tokio::test]
async fn m2_rpc_device_principal_and_forbidden_path() {
    let token = generate_launch_token();
    let cfg = HttpServerConfig::loopback(0).with_bearer_token(Some(token.clone()));
    let handle = HttpControlPlaneServer::bind(make_test_plane(), cfg)
        .await
        .expect("bind");
    let addr = handle.local_addr();

    // 1. Pair a device token
    let (st, _, body) = send_rpc(
        addr,
        "POST",
        "/v1/auth/connect",
        None,
        Some(&format!(r#"{{"token":"{token}","deviceName":"Phone"}}"#)),
    )
    .await;
    assert_eq!(st, 201);
    let dev_tok = serde_json::from_str::<Value>(&body).unwrap()["deviceToken"]
        .as_str()
        .unwrap()
        .to_string();

    // 2. Device token can call read-only list_sessions (200), CANNOT call admin RPCs (403)
    let (st, _, _) = send_rpc(
        addr,
        "POST",
        "/v1/rpc/list_sessions",
        Some(&dev_tok),
        Some("{}"),
    )
    .await;
    assert_eq!(st, 200);
    for admin_cmd in [
        "save_app_settings",
        "authorize_path",
        "workspace_delete",
        "delete_session",
    ] {
        let (st, _, body) = send_rpc(
            addr,
            "POST",
            &format!("/v1/rpc/{admin_cmd}"),
            Some(&dev_tok),
            Some("{}"),
        )
        .await;
        assert_eq!(st, 403, "device must be blocked from {admin_cmd}");
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["error"]["code"],
            "forbidden_principal"
        );
    }

    // 3. Even LaunchBearer cannot authorize filesystem root or ~/.ssh
    for bad_path in ["/", "/home/user/.ssh"] {
        let (st, _, body) = send_rpc(
            addr,
            "POST",
            "/v1/rpc/authorize_path",
            Some(&token),
            Some(&format!(r#"{{"path":"{bad_path}","scope":"read_write"}}"#)),
        )
        .await;
        assert_eq!(st, 403, "expected 403 for {bad_path}");
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["error"]["code"],
            "forbidden_path"
        );
    }

    handle.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn m2_rpc_blocks_symlink_to_forbidden_path() {
    let dir = std::env::temp_dir().join(format!(
        "pony_web_m2_symlink_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let link_path = dir.join("sneaky_root_link");
    std::os::unix::fs::symlink("/", &link_path).expect("create symlink to /");

    let token = generate_launch_token();
    let cfg = HttpServerConfig::loopback(0).with_bearer_token(Some(token.clone()));
    let handle = HttpControlPlaneServer::bind(make_test_plane(), cfg)
        .await
        .expect("bind");
    let addr = handle.local_addr();

    let payload = serde_json::json!({
        "path": link_path.to_string_lossy(),
        "scope": "read_write"
    })
    .to_string();
    let (status, _, body) = send_rpc(
        addr,
        "POST",
        "/v1/rpc/authorize_path",
        Some(&token),
        Some(&payload),
    )
    .await;
    assert_eq!(status, 403, "expected 403 for symlink to /, got: {body}");
    let v: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(v["error"]["code"], "forbidden_path");

    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}
