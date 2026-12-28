//! P3-A 端到端集成测试：星型节点协议 + 9 条 `/v1/nodes/...` HTTP 路由 + 边缘客户端与离线事件补发。

use bytes::Bytes;
use http::{header, Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use pony_agent_core::agent::control_plane::HostControlPlaneBuilder;
use pony_agent_core::agent::runtime::AgentRuntimeBuilder;
use pony_agent_core::agent::session::SessionStore;
use pony_agent_core::agent::star_node::{NodeCommand, NodeCommandResult};
use pony_cli::http_server::{HttpControlPlaneServer, HttpServerConfig};
use pony_cli::node_cli::{
    parse_node_cli_args, run_edge_loop, validate_hub_url, EdgeCommandExecutor, EdgeNodeClient,
    EdgeNodeConfig, SafeReadOnlyExecutor,
    DEFAULT_NODE_POLL_INTERVAL, DEFAULT_NODE_REQUEST_TIMEOUT,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::net::TcpStream;

async fn spawn_test_server(token: Option<&str>) -> pony_cli::http_server::HttpServerHandle {
    let runtime = AgentRuntimeBuilder::new()
        .session_store(SessionStore::new())
        .build();
    let plane = Arc::new(HostControlPlaneBuilder::new().runtime(runtime).build());
    let config = HttpServerConfig::loopback(0).with_bearer_token(token.map(ToString::to_string));
    HttpControlPlaneServer::bind(plane, config)
        .await
        .expect("bind test server")
}

async fn raw_http(
    addr: SocketAddr,
    method: Method,
    path: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let stream = TcpStream::connect(addr).await.expect("connect");
    let (mut sender, conn) = http1::handshake(TokioIo::new(stream))
        .await
        .expect("handshake");
    let conn_task = tokio::spawn(async move {
        let _ = conn.await;
    });

    let bytes = body
        .as_ref()
        .map(|v| serde_json::to_vec(v).expect("encode json"))
        .unwrap_or_default();
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, addr.to_string())
        .header(header::CONNECTION, "close");
    if body.is_some() {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    if let Some(tok) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {tok}"));
    }
    let req = builder
        .body(Full::new(Bytes::from(bytes)))
        .expect("build request");
    let resp = sender.send_request(req).await.expect("send request");
    let status = resp.status();
    let collected = resp.into_body().collect().await.expect("read body");
    conn_task.abort();
    let json_val: Value = serde_json::from_slice(&collected.to_bytes()).unwrap_or(Value::Null);
    (status, json_val)
}

#[tokio::test]
async fn all_nine_node_routes_roundtrip_and_anti_poisoning() {
    let token = "p3a-secret-token";
    let handle = spawn_test_server(Some(token)).await;
    let addr = handle.local_addr();

    // 0. 401 未鉴权拦截
    let (st, _) = raw_http(addr, Method::GET, "/v1/nodes", None, None).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // 1. POST /v1/nodes 注册节点
    let (st, reg) = raw_http(
        addr,
        Method::POST,
        "/v1/nodes",
        Some(token),
        Some(json!({
            "nodeId": "edge-alpha",
            "hostname": "worker-alpha.local",
            "version": "0.1.180",
            "labels": { "region": "us-west" }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(reg["node"]["nodeId"], "edge-alpha");
    assert_eq!(reg["node"]["status"], "online");

    // 2. GET /v1/nodes 列出节点
    let (st, list) = raw_http(addr, Method::GET, "/v1/nodes", Some(token), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(list["nodes"].as_array().unwrap().len(), 1);

    // 3. POST /v1/nodes/{id}/heartbeat 续约 + 未知节点 404
    let (st, hb) = raw_http(
        addr,
        Method::POST,
        "/v1/nodes/edge-alpha/heartbeat",
        Some(token),
        Some(json!({ "version": "0.1.181" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(hb["node"]["version"], "0.1.181");

    let (st, _) = raw_http(
        addr,
        Method::POST,
        "/v1/nodes/ghost-node/heartbeat",
        Some(token),
        Some(json!({})),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // 防投毒：未派发的伪造 command_id 结果回报必须返回 404
    let (st, _) = raw_http(
        addr,
        Method::POST,
        "/v1/nodes/edge-alpha/results",
        Some(token),
        Some(json!({
            "commandId": "forged-cmd-999",
            "ok": true,
            "output": { "evil": true }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // 4. POST /v1/nodes/{id}/commands 入队指令（含幂等去重）
    let (st, enq) = raw_http(
        addr,
        Method::POST,
        "/v1/nodes/edge-alpha/commands",
        Some(token),
        Some(json!({
            "commandId": "cmd-ping-1",
            "kind": "ping",
            "payload": {}
        })),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED);
    assert_eq!(enq["duplicate"], false);

    let (st, enq_dup) = raw_http(
        addr,
        Method::POST,
        "/v1/nodes/edge-alpha/commands",
        Some(token),
        Some(json!({
            "commandId": "cmd-ping-1",
            "kind": "ping",
            "payload": {}
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(enq_dup["duplicate"], true);

    // 5. GET /v1/nodes/{id}/commands 拉取指令
    let (st, polled) = raw_http(
        addr,
        Method::GET,
        "/v1/nodes/edge-alpha/commands?limit=8",
        Some(token),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(polled["commands"].as_array().unwrap().len(), 1);
    assert_eq!(polled["commands"][0]["commandId"], "cmd-ping-1");

    // 6. POST /v1/nodes/{id}/results 回报结果
    let (st, rec_res) = raw_http(
        addr,
        Method::POST,
        "/v1/nodes/edge-alpha/results",
        Some(token),
        Some(json!({
            "commandId": "cmd-ping-1",
            "ok": true,
            "output": { "pong": true }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(rec_res["duplicate"], false);

    // 7. GET /v1/nodes/{id}/results/{command_id} 查询结果
    let (st, got_res) = raw_http(
        addr,
        Method::GET,
        "/v1/nodes/edge-alpha/results/cmd-ping-1",
        Some(token),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(got_res["result"]["ok"], true);
    assert_eq!(got_res["result"]["output"]["pong"], true);

    let (st, _) = raw_http(
        addr,
        Method::GET,
        "/v1/nodes/edge-alpha/results/no-such-cmd",
        Some(token),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    handle.shutdown().await;
}

#[tokio::test]
async fn node_events_gap_fail_closed_and_bad_input_rejected() {
    let token = "p3a-events-token";
    let handle = spawn_test_server(Some(token)).await;
    let addr = handle.local_addr();

    let (st, _) = raw_http(
        addr,
        Method::POST,
        "/v1/nodes",
        Some(token),
        Some(json!({ "nodeId": "edge-alpha", "hostname": "worker-alpha.local" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // 8. POST /v1/nodes/{id}/events 单调游标与缺口 fail-closed
    let (st, ack_gap) = raw_http(
        addr,
        Method::POST,
        "/v1/nodes/edge-alpha/events",
        Some(token),
        Some(json!({
            "events": [
                { "seq": 1, "kind": "boot", "payload": {} },
                { "seq": 3, "kind": "jump", "payload": {} }
            ]
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(ack_gap["ackedSeq"], 1);
    assert_eq!(ack_gap["accepted"], 1);
    assert_eq!(ack_gap["gapDetected"], true);
    assert_eq!(ack_gap["expectedSeq"], 2);

    // 9. GET /v1/nodes/{id}/events 查询已接收事件（仅含 seq=1，缺口后 seq=3 被拦截）
    let (st, evts) = raw_http(
        addr,
        Method::GET,
        "/v1/nodes/edge-alpha/events?after_seq=0&limit=10",
        Some(token),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(evts["ackedSeq"], 1);
    assert_eq!(evts["events"].as_array().unwrap().len(), 1);
    assert_eq!(evts["events"][0]["seq"], 1);

    // 400 非法参数校验
    let (st, _) = raw_http(
        addr,
        Method::POST,
        "/v1/nodes",
        Some(token),
        Some(json!({
            "nodeId": "bad/node",
            "hostname": "host"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    handle.shutdown().await;
}

struct CountingExecutor {
    calls: Arc<AtomicUsize>,
    inner: SafeReadOnlyExecutor,
}

impl EdgeCommandExecutor for CountingExecutor {
    fn execute(&self, cmd: &NodeCommand) -> NodeCommandResult {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.execute(cmd)
    }
}

#[tokio::test]
async fn edge_client_batches_300_offline_events_executes_safe_probes_and_reregisters_on_hub_restart()
{
    let token = "edge-e2e-token";
    let handle = spawn_test_server(Some(token)).await;
    let addr = handle.local_addr();

    let cfg = EdgeNodeConfig {
        hub_url: format!("http://{addr}"),
        node_id: "edge-batch-1".to_string(),
        hostname: "edge-worker-01".to_string(),
        version: "0.1.180".to_string(),
        labels: BTreeMap::from([("role".to_string(), "worker".to_string())]),
        bearer_token: Some(token.to_string()),
        poll_interval: DEFAULT_NODE_POLL_INTERVAL,
        request_timeout: DEFAULT_NODE_REQUEST_TIMEOUT,
        help_requested: false,
    };
    // 验证 Debug 脱敏 Token
    let debug_str = format!("{cfg:?}");
    assert!(!debug_str.contains(token));
    assert!(debug_str.contains("[REDACTED]"));

    let mut client = EdgeNodeClient::new(cfg).expect("new client");
    let calls = Arc::new(AtomicUsize::new(0));
    let executor = CountingExecutor {
        calls: Arc::clone(&calls),
        inner: SafeReadOnlyExecutor {
            node_id: "edge-batch-1".to_string(),
            hostname: "edge-worker-01".to_string(),
            version: "0.1.180".to_string(),
        },
    };

    // 离线缓冲 300 条事件（>256，应拆成 256 + 44 两批上报并清空本地缓冲）
    for i in 0..300 {
        client
            .buffer_event("telemetry", json!({ "idx": i }))
            .expect("buffer event");
    }
    assert_eq!(client.state().buffered_event_count(), 300);

    let report = client.sync_once(&executor).await.expect("first sync");
    assert!(report.registered);
    assert_eq!(report.event_batches_sent, 2);
    assert_eq!(report.events_acked, 300);
    assert_eq!(client.state().buffered_event_count(), 0);

    // 验证 Hub 侧已确认全部 300 条
    let (st, evts) = raw_http(
        addr,
        Method::GET,
        "/v1/nodes/edge-batch-1/events?after_seq=295&limit=10",
        Some(token),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(evts["ackedSeq"], 300);
    assert_eq!(evts["events"].as_array().unwrap().len(), 5);

    // 下发一条合法只读指令（echo）与一条非法危险指令（shell）
    let (st, _) = raw_http(
        addr,
        Method::POST,
        "/v1/nodes/edge-batch-1/commands",
        Some(token),
        Some(json!({
            "commandId": "cmd-echo-1",
            "kind": "echo",
            "payload": { "msg": "hello" }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED);

    let (st, _) = raw_http(
        addr,
        Method::POST,
        "/v1/nodes/edge-batch-1/commands",
        Some(token),
        Some(json!({
            "commandId": "cmd-shell-deny",
            "kind": "shell",
            "payload": { "cmd": "rm -rf /" }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED);

    let report2 = client.sync_once(&executor).await.expect("second sync");
    assert!(!report2.registered);
    assert_eq!(report2.commands_executed, 2);
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    let (_, r1) = raw_http(
        addr,
        Method::GET,
        "/v1/nodes/edge-batch-1/results/cmd-echo-1",
        Some(token),
        None,
    )
    .await;
    assert_eq!(r1["result"]["ok"], true);
    assert_eq!(r1["result"]["output"]["echo"]["msg"], "hello");

    let (_, r2) = raw_http(
        addr,
        Method::GET,
        "/v1/nodes/edge-batch-1/results/cmd-shell-deny",
        Some(token),
        None,
    )
    .await;
    assert_eq!(r2["result"]["ok"], false);

    // 模拟 Hub 重启（同端口新实例或新实例 404）-> 通过绑定新 Hub 并使用新实例验证心跳 404 自动重注册
    handle.shutdown().await;
    let runtime = AgentRuntimeBuilder::new()
        .session_store(SessionStore::new())
        .build();
    let plane = Arc::new(HostControlPlaneBuilder::new().runtime(runtime).build());
    let restarted = HttpControlPlaneServer::bind(
        plane,
        HttpServerConfig {
            bind_addr: addr,
            bearer_token: Some(token.to_string()),
            ..HttpServerConfig::loopback(addr.port())
        },
    )
    .await
    .expect("rebind restarted hub");

    // Hub 重启前离线缓冲 1 条事件（seq=301），重注册后应自动重基线为 seq=1 避免永久 gap 死锁
    client
        .buffer_event("offline_during_restart", json!({ "stage": "before" }))
        .expect("buffer during restart");

    let report3 = client
        .sync_once(&executor)
        .await
        .expect("sync after hub restart");
    assert!(report3.re_registered_after_404);
    assert_eq!(report3.events_acked, 1);
    assert_eq!(client.state().buffered_event_count(), 0);

    // Hub 重启后再缓冲事件 + 下发新指令，验证事件和指令通道均恢复正常
    client
        .buffer_event("after_restart", json!({ "stage": "after" }))
        .expect("buffer after restart");
    let (st, _) = raw_http(
        addr,
        Method::POST,
        "/v1/nodes/edge-batch-1/commands",
        Some(token),
        Some(json!({
            "commandId": "cmd-after-restart",
            "kind": "status",
            "payload": {}
        })),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED);

    let report4 = client
        .sync_once(&executor)
        .await
        .expect("steady sync after hub restart");
    assert_eq!(report4.events_acked, 1);
    assert_eq!(report4.commands_executed, 1);

    let (st, post_evts) = raw_http(
        addr,
        Method::GET,
        "/v1/nodes/edge-batch-1/events?after_seq=0&limit=10",
        Some(token),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(post_evts["ackedSeq"], 2);

    restarted.shutdown().await;
}

#[test]
fn strict_hub_url_validation_rejects_unsafe_inputs() {
    // 拒绝 userinfo
    assert!(validate_hub_url("http://user:pass@127.0.0.1:7878", Some("tok")).is_err());
    // 拒绝非根路径
    assert!(validate_hub_url("http://127.0.0.1:7878/v1", Some("tok")).is_err());
    // 拒绝查询串
    assert!(validate_hub_url("http://127.0.0.1:7878/?a=1", Some("tok")).is_err());
    // 非本机地址必须提供 Bearer Token
    assert!(validate_hub_url("http://10.0.0.5:7878", None).is_err());
    assert!(validate_hub_url("http://10.0.0.5:7878", Some("   ")).is_err());
    assert!(validate_hub_url("http://10.0.0.5:7878", Some("secret-tok")).is_ok());
    // 本机地址允许省略 Token
    assert!(validate_hub_url("http://127.0.0.1:7878/", None).is_ok());
    assert!(validate_hub_url("http://localhost:7878", None).is_ok());
}

#[tokio::test]
async fn cli_arg_parsing_ipv6_and_watch_shutdown_exit_cleanly() {
    // IPv6 loopback URL 校验通过
    let ipv6 = validate_hub_url("http://[::1]:7878", None).expect("ipv6 loopback");
    assert_eq!(ipv6.host, "::1");
    assert_eq!(ipv6.port, 7878);

    // parse_node_cli_args 解析 connect 与 --token
    let args: Vec<String> = vec![
        "connect",
        "--hub",
        "http://10.0.0.8:7878",
        "--node-id",
        "edge-cli-1",
        "--token",
        "cli-secret",
        "--label",
        "env=prod",
    ]
    .into_iter()
    .map(ToString::to_string)
    .collect();
    let cfg = parse_node_cli_args(&args).expect("parse connect args");
    assert_eq!(cfg.node_id, "edge-cli-1");
    assert_eq!(cfg.bearer_token.as_deref(), Some("cli-secret"));
    assert_eq!(cfg.labels.get("env").map(String::as_str), Some("prod"));

    // run_edge_loop 在 shutdown watch 置位时立即干净退出
    let handle = spawn_test_server(None).await;
    let loop_cfg = EdgeNodeConfig {
        hub_url: format!("http://{}", handle.local_addr()),
        node_id: "edge-loop-1".to_string(),
        hostname: "loop-host".to_string(),
        version: "0.1.180".to_string(),
        labels: BTreeMap::new(),
        bearer_token: None,
        poll_interval: std::time::Duration::from_secs(30),
        request_timeout: DEFAULT_NODE_REQUEST_TIMEOUT,
        help_requested: false,
    };
    let mut client = EdgeNodeClient::new(loop_cfg).expect("loop client");
    let exec = SafeReadOnlyExecutor {
        node_id: "edge-loop-1".to_string(),
        hostname: "loop-host".to_string(),
        version: "0.1.180".to_string(),
    };
    let (tx, rx) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(async move {
        run_edge_loop(&mut client, &exec, std::time::Duration::from_secs(30), rx).await;
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let _ = tx.send(true);
    tokio::time::timeout(std::time::Duration::from_secs(2), task)
        .await
        .expect("edge loop exited promptly on shutdown")
        .expect("task join");
    handle.shutdown().await;
}

#[test]
fn p3_a_hardening_star_node_lease_expiry_unpolled_result_stale_eviction_and_caps() {
    use pony_agent_core::agent::star_node::{
        NodeEvent, NodeHeartbeatRequest, NodeRegisterRequest, StarNodeError, StarNodeHub,
        StarNodeHubConfig, MAX_NODE_PAYLOAD_BYTES,
    };

    let cfg = StarNodeHubConfig {
        max_nodes: 2,
        lease_timeout_ms: 1_000,
        stale_eviction_ttl_ms: 5_000,
        command_lease_timeout_ms: 2_000,
        ..StarNodeHubConfig::default()
    };
    let hub = StarNodeHub::new(cfg);

    // 1. Register 2 nodes at t=1000
    hub.register_node(
        NodeRegisterRequest {
            node_id: "n1".into(),
            hostname: "h1".into(),
            version: "0.1".into(),
            labels: BTreeMap::new(),
        },
        1_000,
    )
    .expect("reg n1");
    hub.register_node(
        NodeRegisterRequest {
            node_id: "n2".into(),
            hostname: "h2".into(),
            version: "0.1".into(),
            labels: BTreeMap::new(),
        },
        1_000,
    )
    .expect("reg n2");

    // 2. Enqueue command -> un-polled result must be rejected
    let cmd = NodeCommand {
        command_id: "cmd-lease-1".into(),
        kind: "ping".into(),
        payload: json!({}),
        issued_at_ms: 1_100,
    };
    hub.enqueue_command("n1", cmd, 1_100).expect("enqueue");
    let err_unpolled = hub
        .record_command_result(
            "n1",
            NodeCommandResult {
                command_id: "cmd-lease-1".into(),
                ok: true,
                output: json!({}),
                error: None,
                completed_at_ms: 1_200,
            },
            1_200,
        )
        .expect_err("unpolled command result must be rejected");
    assert!(matches!(err_unpolled, StarNodeError::NotFound(_)));

    // 3. Poll at t=1_200 leases command; poll at t=2_000 returns empty; poll at t=3_500 reclaims expired lease
    let p1 = hub.poll_commands_at("n1", 10, 1_200).expect("poll 1");
    assert_eq!(p1.len(), 1);
    let p2 = hub.poll_commands_at("n1", 10, 2_000).expect("poll 2");
    assert!(p2.is_empty(), "command should still be leased before timeout");
    let p3 = hub.poll_commands_at("n1", 10, 3_500).expect("poll 3");
    assert_eq!(p3.len(), 1, "expired inflight command must be reclaimed");
    assert_eq!(p3[0].command_id, "cmd-lease-1");

    // 4. Stale node eviction at capacity: n2 is stale past stale_eviction_ttl_ms at t=10_000, n1 refreshed at t=9_500
    hub.heartbeat(
        "n1",
        NodeHeartbeatRequest {
            version: None,
            labels: None,
        },
        9_500,
    )
    .expect("hb n1");
    let n3 = hub
        .register_node(
            NodeRegisterRequest {
                node_id: "n3".into(),
                hostname: "h3".into(),
                version: "0.1".into(),
                labels: BTreeMap::new(),
            },
            10_000,
        )
        .expect("n3 must evict expired stale n2");
    assert_eq!(n3.node_id, "n3");
    assert!(!hub.list_nodes(10_000).iter().any(|n| n.node_id == "n2"));

    // 5. Payload size cap enforcement
    let big = "a".repeat(MAX_NODE_PAYLOAD_BYTES + 128);
    let err_big_cmd = hub
        .enqueue_command(
            "n1",
            NodeCommand {
                command_id: "cmd-big".into(),
                kind: "echo".into(),
                payload: json!({ "data": big }),
                issued_at_ms: 10_100,
            },
            10_100,
        )
        .expect_err("oversized command payload must fail");
    assert!(matches!(err_big_cmd, StarNodeError::InvalidInput(_)));

    let err_big_evt = hub
        .ingest_events(
            "n1",
            vec![NodeEvent {
                seq: 1,
                kind: "log".into(),
                payload: json!({ "data": "b".repeat(MAX_NODE_PAYLOAD_BYTES + 128) }),
                timestamp_ms: 10_200,
            }],
            10_200,
        )
        .expect_err("oversized event payload must fail");
    assert!(matches!(err_big_evt, StarNodeError::InvalidInput(_)));
}

#[tokio::test]
async fn p3_a_hardening_http_limit_zero_echo_cap_and_cli_equals() {
    let token = "p3a-hardening-token";
    let handle = spawn_test_server(Some(token)).await;
    let addr = handle.local_addr();

    let (st, _) = raw_http(
        addr,
        Method::POST,
        "/v1/nodes",
        Some(token),
        Some(json!({ "nodeId": "edge-cap", "hostname": "h-cap" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // ?limit=0 must return 400
    let (st_lim, _) = raw_http(
        addr,
        Method::GET,
        "/v1/nodes/edge-cap/commands?limit=0",
        Some(token),
        None,
    )
    .await;
    assert_eq!(st_lim, StatusCode::BAD_REQUEST);

    // SafeReadOnlyExecutor caps oversized echo payload
    let exec = SafeReadOnlyExecutor {
        node_id: "edge-cap".into(),
        hostname: "h-cap".into(),
        version: "0.1.0".into(),
    };
    let huge_cmd = NodeCommand {
        command_id: "cmd-echo-huge".into(),
        kind: "echo".into(),
        payload: json!({ "blob": "x".repeat(70_000) }),
        issued_at_ms: 1,
    };
    let res = exec.execute(&huge_cmd);
    assert!(!res.ok, "oversized echo payload must fail closed");

    // CLI --flag=value and early validation
    let parsed = parse_node_cli_args(&[
        "connect".into(),
        "--hub=http://127.0.0.1:8080".into(),
        "--node-id=edge-eq-1".into(),
        "--hostname=host-eq".into(),
    ])
    .expect("--flag=value must parse");
    assert_eq!(parsed.node_id, "edge-eq-1");
    assert_eq!(parsed.hostname, "host-eq");

    let bad = parse_node_cli_args(&[
        "connect".into(),
        "--hub=http://127.0.0.1:8080".into(),
        "--node-id=../escape".into(),
    ]);
    assert!(bad.is_err(), "path traversal node-id must fail early");

    handle.shutdown().await;
}
