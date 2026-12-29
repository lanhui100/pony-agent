//! P2-B 端到端双向 stdio JSON-RPC 2.0 ACP Server 集成测试。
//!
//! 覆盖：
//! 1. `initialize` 协议版本与能力协商、`session/new` / `session/list` / `session/state`；
//! 2. `mailbox/deliver`（`silent_inject` 幂等去重）+ `mailbox/drain`；
//! 3. `approval/respond`（跨会话越权返回 `-32003`、本会话真实审批成功并推送 `approval:resolved`）；
//! 4. `session/cancel`（Notification 无 id 级联取消父子会话 + `session:cancelled` 推送）；
//! 5. `session/subscribe`（`Last-Event-ID` 淘汰 `stream:gap`）与 `session/prompt` 真实回合流推送。

use pony_agent_core::agent::control_plane::HostControlPlaneBuilder;
use pony_agent_core::agent::dispatcher::{
    DispatchContext, PermissionDecision, PermissionVerdict, ToolPolicyEvaluator,
};
use pony_agent_core::agent::runtime::AgentRuntimeBuilder;
use pony_agent_core::agent::session::SessionStore;
use pony_agent_core::agent::tool_runtime::{InvocationOrigin, ToolDispatchRequest};
use pony_cli::acp_server::serve_acp_stdio;
use pony_protocol::attention::EventAttentionTier;
use pony_protocol::tool_contract::{ToolDescriptor, ToolRegistrySnapshot};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::watch;

fn make_test_plane() -> Arc<pony_agent_core::agent::control_plane::HostControlPlane> {
    let runtime = AgentRuntimeBuilder::new()
        .session_store(SessionStore::memory_only())
        .build();
    Arc::new(HostControlPlaneBuilder::new().runtime(runtime).build())
}

async fn send_rpc(writer: &mut tokio::io::DuplexStream, msg: &Value) {
    let mut line = serde_json::to_string(msg).expect("encode rpc");
    line.push('\n');
    writer.write_all(line.as_bytes()).await.expect("write rpc");
    writer.flush().await.expect("flush rpc");
}

async fn read_rpc(reader: &mut BufReader<tokio::io::DuplexStream>) -> Value {
    let mut line = String::new();
    let n = tokio::time::timeout(Duration::from_secs(3), reader.read_line(&mut line))
        .await
        .expect("rpc read timeout")
        .expect("rpc read io");
    assert!(n > 0, "unexpected EOF reading JSON-RPC response");
    serde_json::from_str(line.trim()).expect("valid JSON-RPC line")
}

async fn read_until_id(reader: &mut BufReader<tokio::io::DuplexStream>, id: i64) -> (Value, Vec<Value>) {
    let mut notes = Vec::new();
    loop {
        let msg = read_rpc(reader).await;
        if msg.get("id").and_then(Value::as_i64) == Some(id) {
            return (msg, notes);
        }
        notes.push(msg);
    }
}

#[tokio::test]
async fn p2_b_acp_server_sessions_mailbox_and_approvals() {
    let plane = make_test_plane();
    let (mut client_tx, server_rx) = tokio::io::duplex(64 * 1024);
    let (server_tx, client_rx) = tokio::io::duplex(64 * 1024);
    let (stop_tx, stop_rx) = watch::channel(false);

    let server_plane = Arc::clone(&plane);
    let server_task = tokio::spawn(async move {
        serve_acp_stdio(server_plane, BufReader::new(server_rx), server_tx, stop_rx)
            .await
            .expect("acp server exits cleanly");
    });
    let mut client_in = BufReader::new(client_rx);

    // 1. initialize + session/new + session/list + session/subscribe(decision)
    send_rpc(&mut client_tx, &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})).await;
    let (resp, _) = read_until_id(&mut client_in, 1).await;
    assert_eq!(resp["result"]["protocolVersion"], 1);
    assert_eq!(resp["result"]["agentCapabilities"]["tieredUpdates"], true);

    send_rpc(&mut client_tx, &json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"sessionId":"acp-sess-1"}})).await;
    let (resp, _) = read_until_id(&mut client_in, 2).await;
    assert_eq!(resp["result"]["sessionId"], "acp-sess-1");
    assert_eq!(resp["result"]["state"]["state"], "idle");

    send_rpc(&mut client_tx, &json!({"jsonrpc":"2.0","id":3,"method":"session/list","params":{}})).await;
    let (resp, _) = read_until_id(&mut client_in, 3).await;
    assert!(resp["result"]["sessions"].to_string().contains("acp-sess-1"));

    send_rpc(&mut client_tx, &json!({
        "jsonrpc":"2.0","id":4,"method":"session/subscribe",
        "params":{"sessionId":"acp-sess-1","minTier":"decision"}
    })).await;
    let (resp, _) = read_until_id(&mut client_in, 4).await;
    assert_eq!(resp["result"]["subscribed"], true);

    // 2. Mailbox silent_inject + idempotent deliveryId + drain
    let mail_req = json!({
        "jsonrpc":"2.0","id":5,"method":"mailbox/deliver",
        "params":{
            "sessionId":"acp-sess-1","deliveryId":"acp-deliv-1",
            "mode":"silent_inject","content":"silent background note"
        }
    });
    send_rpc(&mut client_tx, &mail_req).await;
    let (m1, _) = read_until_id(&mut client_in, 5).await;
    assert_eq!(m1["result"]["deduplicated"], false);

    let mut mail_dup = mail_req.clone();
    mail_dup["id"] = json!(6);
    send_rpc(&mut client_tx, &mail_dup).await;
    let (m2, _) = read_until_id(&mut client_in, 6).await;
    assert_eq!(m2["result"]["deduplicated"], true);
    assert_eq!(m2["result"]["message_id"], m1["result"]["message_id"]);

    send_rpc(&mut client_tx, &json!({"jsonrpc":"2.0","id":7,"method":"mailbox/drain","params":{"sessionId":"acp-sess-1"}})).await;
    let (drained, _) = read_until_id(&mut client_in, 7).await;
    assert_eq!(drained["result"]["messages"].as_array().map(Vec::len), Some(1));

    // 3. Cross-session approval blocked (-32003), owner approval succeeds and pushes session/update
    struct AlwaysAsk;
    impl ToolPolicyEvaluator for AlwaysAsk {
        fn evaluate(&self, _d: &ToolDescriptor, _o: &InvocationOrigin, _a: &Value) -> PermissionDecision {
            PermissionDecision {
                verdict: PermissionVerdict::ApprovalRequired,
                decision_source: "p2_b_test".to_string(),
                reason: Some("test".to_string()),
            }
        }
    }
    plane.ask_dispatcher.register_policy_evaluator(Arc::new(AlwaysAsk));
    let reg = ToolRegistrySnapshot::builtin().expect("builtin");
    let run_id = reg.descriptors.iter().find(|d| d.identity.descriptor_id.contains("run"))
        .unwrap_or(&reg.descriptors[0]).identity.descriptor_id.clone();
    let outcome = plane.ask_dispatcher.dispatch_governed(
        ToolDispatchRequest {
            origin: InvocationOrigin::Model,
            descriptor_id: run_id,
            call_id: "call-acp-appr".to_string(),
            arguments: json!({"command": "echo hi", "description": "acp approval"}),
        },
        &DispatchContext { session_id: Some("acp-sess-1".to_string()), ..Default::default() },
    );
    let req_id = outcome.control_outcome.as_ref().expect("approval outcome").request_id.clone();

    send_rpc(&mut client_tx, &json!({
        "jsonrpc":"2.0","id":8,"method":"approval/respond",
        "params":{"sessionId":"wrong-sess","requestId":req_id,"decision":"approve","expectedVersion":1}
    })).await;
    let (err_resp, _) = read_until_id(&mut client_in, 8).await;
    assert_eq!(err_resp["error"]["code"], -32003);

    send_rpc(&mut client_tx, &json!({
        "jsonrpc":"2.0","id":9,"method":"approval/respond",
        "params":{"sessionId":"acp-sess-1","requestId":req_id,"decision":"approve","expectedVersion":1}
    })).await;
    let (ok_resp, mut notes) = read_until_id(&mut client_in, 9).await;
    assert_eq!(ok_resp["result"]["decision"], "approve");
    if notes.is_empty() {
        notes.push(read_rpc(&mut client_in).await);
    }
    assert!(notes.iter().any(|n| n["method"] == "session/update" && n["params"]["eventName"] == "approval:resolved"));

    let _ = stop_tx.send(true);
    drop(client_tx);
    drop(client_in);
    tokio::time::timeout(Duration::from_secs(3), server_task).await.expect("shutdown").expect("join");
}

#[tokio::test]
async fn p2_b_acp_server_cancel_replay_gap_and_prompt_stream() {
    let plane = make_test_plane();
    let (mut client_tx, server_rx) = tokio::io::duplex(64 * 1024);
    let (server_tx, client_rx) = tokio::io::duplex(64 * 1024);
    let (stop_tx, stop_rx) = watch::channel(false);

    let server_plane = Arc::clone(&plane);
    let server_task = tokio::spawn(async move {
        serve_acp_stdio(server_plane, BufReader::new(server_rx), server_tx, stop_rx)
            .await
            .expect("acp server exits cleanly");
    });
    let mut client_in = BufReader::new(client_rx);

    // 1. Cascade cancel via notification (no id) cancels parent + child and pushes session:cancelled
    let _child = plane.cancel_tree().attach_child_session("acp-cancel-parent", "acp-cancel-child");
    send_rpc(&mut client_tx, &json!({
        "jsonrpc":"2.0","id":1,"method":"session/subscribe",
        "params":{"sessionId":"acp-cancel-parent","minTier":"decision"}
    })).await;
    let (sub1, _) = read_until_id(&mut client_in, 1).await;
    assert_eq!(sub1["result"]["subscribed"], true);

    send_rpc(&mut client_tx, &json!({
        "jsonrpc":"2.0","method":"session/cancel",
        "params":{"sessionId":"acp-cancel-parent"}
    })).await;
    let cancel_note = read_rpc(&mut client_in).await;
    assert_eq!(cancel_note["method"], "session/update");
    assert_eq!(cancel_note["params"]["eventName"], "session:cancelled");
    assert!(plane.cancel_tree().is_session_cancelled("acp-cancel-child"));

    // 2. Evicted lastEventId emits stream:gap + session/prompt pushes real HeartbeatTurnEventSink updates
    let sid2 = "acp-turn-sess";
    plane.event_bus().publish_control_event(sid2, "pre:detail", "pre-1", EventAttentionTier::Detail, &json!({"k": 1}));
    send_rpc(&mut client_tx, &json!({
        "jsonrpc":"2.0","id":2,"method":"session/subscribe",
        "params":{"sessionId":sid2,"minTier":"detail","lastEventId":"evicted-id"}
    })).await;
    let (sub2, mut notes2) = read_until_id(&mut client_in, 2).await;
    assert_eq!(sub2["result"]["subscribed"], true);
    if notes2.is_empty() {
        notes2.push(read_rpc(&mut client_in).await);
    }
    assert!(notes2.iter().any(|n| n["params"]["eventName"] == "stream:gap"));

    send_rpc(&mut client_tx, &json!({
        "jsonrpc":"2.0","id":3,"method":"session/prompt",
        "params":{"sessionId":sid2,"turnId":"acp-turn-1","prompt":[{"type":"text","text":"hello acp"}]}
    })).await;
    let (p_resp, mut p_notes) = read_until_id(&mut client_in, 3).await;
    assert_eq!(p_resp["result"]["accepted"], true);

    let mut saw_turn = p_notes.iter().any(|n| n.to_string().contains("acp-turn-1"));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !saw_turn && tokio::time::Instant::now() < deadline {
        let msg = read_rpc(&mut client_in).await;
        if msg.to_string().contains("acp-turn-1") {
            saw_turn = true;
        }
        p_notes.push(msg);
    }
    assert!(saw_turn, "expected real turn event via session/update, got {p_notes:?}");

    let _ = stop_tx.send(true);
    drop(client_tx);
    drop(client_in);
    tokio::time::timeout(Duration::from_secs(3), server_task).await.expect("shutdown").expect("join");
}

#[tokio::test]
async fn p2_b_acp_server_oversized_line_and_epipe_exit_cleanly() {
    let plane = make_test_plane();
    let (mut client_tx, server_rx) = tokio::io::duplex(64 * 1024);
    let (server_tx, client_rx) = tokio::io::duplex(64 * 1024);
    let (_stop_tx, stop_rx) = watch::channel(false);

    let server_plane = Arc::clone(&plane);
    let server_task = tokio::spawn(async move {
        serve_acp_stdio(server_plane, BufReader::new(server_rx), server_tx, stop_rx)
            .await
            .expect("acp server exits cleanly");
    });
    let mut client_in = BufReader::new(client_rx);

    let huge = format!("{}\n", "x".repeat(pony_cli::acp_server::MAX_RPC_LINE_BYTES + 64));
    client_tx.write_all(huge.as_bytes()).await.expect("write huge");
    client_tx.flush().await.expect("flush huge");
    let err_msg = read_rpc(&mut client_in).await;
    assert_eq!(err_msg["error"]["code"], -32600);

    send_rpc(&mut client_tx, &json!({"jsonrpc":"2.0","id":42,"method":"initialize","params":{}})).await;
    let (ok_msg, _) = read_until_id(&mut client_in, 42).await;
    assert_eq!(ok_msg["result"]["protocolVersion"], 1);

    drop(client_in);
    send_rpc(&mut client_tx, &json!({"jsonrpc":"2.0","id":43,"method":"initialize","params":{}})).await;
    tokio::time::timeout(Duration::from_secs(3), server_task)
        .await
        .expect("server must exit on stdout EPIPE without hanging")
        .expect("server join ok");
    drop(client_tx);
}

#[tokio::test]
async fn p2_b_acp_server_resolve_session_store_is_lazy_with_durable_ask_store() {
    let tmp = std::env::temp_dir().join(format!("pony-acp-p2b-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&tmp).expect("create temp data dir");
    let db_path = tmp.join("acp-sessions.db");
    {
        let mut seed = SessionStore::open_sqlite_at(&db_path);
        seed.append_turn(Some("acp-hist-1"), "hi", "hello", None, Vec::new());
        seed.append_turn(Some("acp-hist-2"), "ping", "pong", None, Vec::new());
    }

    let store = pony_cli::acp_server::resolve_session_store(Some(&tmp));
    assert!(
        store.is_sparse(),
        "pony acp-server SQLite session store must open in sparse lazy mode"
    );
    assert!(
        store.loaded_session_ids().is_empty(),
        "pony acp-server must not eagerly load session contents at startup"
    );
    assert!(
        store.ask_store().is_some(),
        "pony acp-server SQLite session store must attach a durable ask_store"
    );

    let runtime = AgentRuntimeBuilder::new().session_store(store).build();
    let sessions_handle = runtime.sessions_handle();
    let plane = Arc::new(HostControlPlaneBuilder::new().runtime(runtime).build());
    let (mut client_tx, server_rx) = tokio::io::duplex(64 * 1024);
    let (server_tx, client_rx) = tokio::io::duplex(64 * 1024);
    let (stop_tx, stop_rx) = watch::channel(false);

    let server_plane = Arc::clone(&plane);
    let server_task = tokio::spawn(async move {
        serve_acp_stdio(server_plane, BufReader::new(server_rx), server_tx, stop_rx)
            .await
            .expect("acp server exits cleanly");
    });
    let mut client_in = BufReader::new(client_rx);

    send_rpc(&mut client_tx, &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})).await;
    let (resp, _) = read_until_id(&mut client_in, 1).await;
    assert_eq!(resp["result"]["protocolVersion"], 1);

    send_rpc(&mut client_tx, &json!({"jsonrpc":"2.0","id":2,"method":"session/list","params":{}})).await;
    let (list_resp, _) = read_until_id(&mut client_in, 2).await;
    let list_str = list_resp["result"]["sessions"].to_string();
    assert!(list_str.contains("acp-hist-1"), "missing acp-hist-1: {list_str}");
    assert!(list_str.contains("acp-hist-2"), "missing acp-hist-2: {list_str}");
    assert!(
        sessions_handle
            .read()
            .expect("sessions read")
            .loaded_session_ids()
            .is_empty(),
        "session/list must not hydrate session contents"
    );

    send_rpc(&mut client_tx, &json!({
        "jsonrpc":"2.0","id":3,"method":"session/subscribe",
        "params":{"sessionId":"acp-hist-2","minTier":"detail"}
    })).await;
    let _ = read_until_id(&mut client_in, 3).await;

    send_rpc(&mut client_tx, &json!({
        "jsonrpc":"2.0","id":4,"method":"session/prompt",
        "params":{"sessionId":"acp-hist-2","message":"follow up 2","turnId":"acp-hist-turn"}
    })).await;
    let (p_resp, _) = read_until_id(&mut client_in, 4).await;
    assert_eq!(p_resp["result"]["accepted"], true);

    let mut saw_turn = false;
    for _ in 0..12 {
        let msg = read_rpc(&mut client_in).await;
        if msg["method"] == "session/update" && msg.to_string().contains("acp-hist-turn") {
            saw_turn = true;
            break;
        }
    }
    assert!(saw_turn, "expected acp-hist-turn update");

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let persisted = {
                let guard = sessions_handle.read().expect("sessions read");
                guard
                    .get_session("acp-hist-2")
                    .is_some_and(|s| s.history.iter().any(|m| m.content.contains("follow up 2")))
            };
            if persisted {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("acp-hist-2 turn persisted");

    {
        let guard = sessions_handle.read().expect("sessions read");
        assert_eq!(
            guard.loaded_session_ids(),
            vec!["acp-hist-2".to_string()],
            "acp-hist-1 must remain unloaded"
        );
        let hist: Vec<&str> = guard
            .get_session("acp-hist-2")
            .expect("acp-hist-2 hydrated")
            .history
            .iter()
            .map(|m| m.content.as_str())
            .collect();
        assert!(
            hist.starts_with(&["ping", "pong"]),
            "existing history of acp-hist-2 must stay intact, got {hist:?}"
        );
    }

    let _ = stop_tx.send(true);
    drop(client_tx);
    drop(client_in);
    tokio::time::timeout(Duration::from_secs(3), server_task)
        .await
        .expect("shutdown")
        .expect("join");
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn p2_b_hardening_jsonrpc_spec_utf8_and_protocol_version() {
    let plane = make_test_plane();
    let (mut client_tx, server_rx) = tokio::io::duplex(64 * 1024);
    let (server_tx, client_rx) = tokio::io::duplex(64 * 1024);
    let (stop_tx, stop_rx) = watch::channel(false);

    let server_task = tokio::spawn(async move {
        serve_acp_stdio(plane, BufReader::new(server_rx), server_tx, stop_rx)
            .await
            .expect("acp server exits cleanly");
    });
    let mut client_in = BufReader::new(client_rx);

    // 1. Invalid JSON -> -32700 Parse Error
    client_tx.write_all(b"{not valid json\n").await.expect("write");
    client_tx.flush().await.expect("flush");
    let r1 = read_rpc(&mut client_in).await;
    assert_eq!(r1["error"]["code"], -32700);
    assert_eq!(r1["id"], Value::Null);

    // 2. Invalid UTF-8 -> -32700 Parse Error
    client_tx.write_all(&[0xff, 0xfe, b'\n']).await.expect("write");
    client_tx.flush().await.expect("flush");
    let r2 = read_rpc(&mut client_in).await;
    assert_eq!(r2["error"]["code"], -32700);

    // 3. Non-object (batch array) -> -32600 Invalid Request
    client_tx.write_all(b"[]\n").await.expect("write");
    client_tx.flush().await.expect("flush");
    let r3 = read_rpc(&mut client_in).await;
    assert_eq!(r3["error"]["code"], -32600);

    // 4. Wrong jsonrpc version without id -> -32600 with id: null
    send_rpc(&mut client_tx, &json!({"jsonrpc":"1.0","method":"initialize"})).await;
    let r4 = read_rpc(&mut client_in).await;
    assert_eq!(r4["error"]["code"], -32600);
    assert_eq!(r4["id"], Value::Null);

    // 5. Explicit `"id": null` is a Request and MUST receive a response with `"id": null`
    send_rpc(&mut client_tx, &json!({"jsonrpc":"2.0","id":null,"method":"initialize","params":{}})).await;
    let r5 = read_rpc(&mut client_in).await;
    assert_eq!(r5["id"], Value::Null);
    assert_eq!(r5["result"]["protocolVersion"], 1);

    // 6. Unsupported protocolVersion -> -32602
    send_rpc(&mut client_tx, &json!({"jsonrpc":"2.0","id":10,"method":"initialize","params":{"protocolVersion":999}})).await;
    let (r6, _) = read_until_id(&mut client_in, 10).await;
    assert_eq!(r6["error"]["code"], -32602);

    let _ = stop_tx.send(true);
    drop(client_tx);
    drop(client_in);
    tokio::time::timeout(Duration::from_secs(3), server_task)
        .await
        .expect("shutdown")
        .expect("join");
}

#[tokio::test]
async fn p2_b_hardening_approval_list_mailbox_peek_and_cli_validation() {
    let plane = make_test_plane();
    let (mut client_tx, server_rx) = tokio::io::duplex(64 * 1024);
    let (server_tx, client_rx) = tokio::io::duplex(64 * 1024);
    let (stop_tx, stop_rx) = watch::channel(false);

    let server_plane = Arc::clone(&plane);
    let server_task = tokio::spawn(async move {
        serve_acp_stdio(server_plane, BufReader::new(server_rx), server_tx, stop_rx)
            .await
            .expect("acp server exits cleanly");
    });
    let mut client_in = BufReader::new(client_rx);

    // 1. Deliver mailbox item, peek with drain: false, then drain: true
    send_rpc(&mut client_tx, &json!({
        "jsonrpc":"2.0","id":1,"method":"mailbox/deliver",
        "params":{"sessionId":"acp-peek","content":"peekable note","mode":"silent_inject"}
    })).await;
    let (d1, _) = read_until_id(&mut client_in, 1).await;
    assert!(d1.get("result").is_some());

    send_rpc(&mut client_tx, &json!({
        "jsonrpc":"2.0","id":2,"method":"mailbox/drain",
        "params":{"sessionId":"acp-peek","drain":false}
    })).await;
    let (peek, _) = read_until_id(&mut client_in, 2).await;
    assert_eq!(peek["result"]["drained"], false);
    assert_eq!(peek["result"]["pendingCount"], 1);

    send_rpc(&mut client_tx, &json!({
        "jsonrpc":"2.0","id":3,"method":"mailbox/drain",
        "params":{"sessionId":"acp-peek","drain":true}
    })).await;
    let (drained, _) = read_until_id(&mut client_in, 3).await;
    assert_eq!(drained["result"]["drained"], true);
    assert_eq!(drained["result"]["messages"].as_array().map(Vec::len), Some(1));

    // 2. approval/list returns structured arrays and approval/respond rejects invalid requestId
    send_rpc(&mut client_tx, &json!({
        "jsonrpc":"2.0","id":4,"method":"approval/list",
        "params":{"sessionId":"acp-peek"}
    })).await;
    let (alist, _) = read_until_id(&mut client_in, 4).await;
    assert!(alist["result"]["pendingApprovals"].is_array());
    assert!(alist["result"]["pendingAsks"].is_array());

    send_rpc(&mut client_tx, &json!({
        "jsonrpc":"2.0","id":5,"method":"approval/respond",
        "params":{"sessionId":"acp-peek","requestId":"../bad","decision":"approve"}
    })).await;
    let (bad_req, _) = read_until_id(&mut client_in, 5).await;
    assert_eq!(bad_req["error"]["code"], -32602);

    // 3. CLI flag validation
    let code1 = pony_cli::acp_server::run_acp_server_subcommand_if_requested(
        &["pony".into(), "acp-server".into(), "--workspace=".into()],
        "pony",
    );
    assert_eq!(code1, Some(2));
    let code2 = pony_cli::acp_server::run_acp_server_subcommand_if_requested(
        &["pony".into(), "acp-server".into(), "--data-dir".into(), "--workspace".into()],
        "pony",
    );
    assert_eq!(code2, Some(2));

    let _ = stop_tx.send(true);
    drop(client_tx);
    drop(client_in);
    tokio::time::timeout(Duration::from_secs(3), server_task)
        .await
        .expect("shutdown")
        .expect("join");
}
