//! Stage 2（缺口 1）集成测试：`GET /v1/workflows/runs/{run_id}/events` SSE 实时流与 `Last-Event-ID` 续传。

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use pony_http::{
    router, PonyHttpState, PrincipalHeaderLayer, DEFAULT_WORKFLOW_ID, HEADER_SUBJECT,
    HEADER_TENANT_ID,
};
use pony_workflow::{
    FnNode, NodeOutcome, StaticRoute, WorkflowConfig, WorkflowEngine, WorkflowEventBus,
    WorkflowEventKind,
};
use serde_json::{json, Value};
use tower::ServiceExt;

#[derive(Debug)]
struct ParsedSseFrame {
    id: u64,
    event: String,
    data: Value,
}

fn parse_sse_frames(body: &str) -> Vec<ParsedSseFrame> {
    let mut frames = Vec::new();
    for block in body.split("\n\n") {
        let trimmed = block.trim();
        if trimmed.is_empty() || trimmed.starts_with(':') {
            continue;
        }
        let mut id: Option<u64> = None;
        let mut event: Option<String> = None;
        let mut data_lines = Vec::new();
        for line in trimmed.lines() {
            if let Some(rest) = line.strip_prefix("id:") {
                id = rest.trim().parse::<u64>().ok();
            } else if let Some(rest) = line.strip_prefix("event:") {
                event = Some(rest.trim().to_string());
            } else if let Some(rest) = line.strip_prefix("data:") {
                data_lines.push(rest.trim());
            }
        }
        if let (Some(id), Some(event)) = (id, event) {
            let joined = data_lines.join("\n");
            let data: Value = serde_json::from_str(&joined).expect("valid SSE JSON payload");
            frames.push(ParsedSseFrame { id, event, data });
        }
    }
    frames
}

fn build_suspend_resume_engine(event_bus: Option<Arc<WorkflowEventBus>>) -> Arc<WorkflowEngine> {
    let mut engine = WorkflowEngine::new(WorkflowConfig {
        workflow_id: "sse-wf".to_string(),
        ..WorkflowConfig::default()
    });
    if let Some(bus) = event_bus {
        engine = engine.with_event_bus(bus);
    }

    engine
        .register_node(Arc::new(FnNode::sync("gate", |ctx| {
            if let Some(payload) = ctx.resume_payload.clone() {
                Ok(NodeOutcome::Completed {
                    output: json!({ "approved": payload }),
                })
            } else {
                Ok(NodeOutcome::Suspended {
                    reason: "need_approval".to_string(),
                    resume_token: "tok-sse-1".to_string(),
                    payload: json!({ "step": "gate" }),
                })
            }
        })))
        .expect("register gate");
    engine
        .register_node(Arc::new(FnNode::sync("finish", |_ctx| {
            Ok(NodeOutcome::Completed {
                output: json!({ "done": true }),
            })
        })))
        .expect("register finish");
    engine.register_route("gate", Arc::new(StaticRoute::to("finish")));
    Arc::new(engine)
}

#[tokio::test]
async fn sse_rejects_unauthenticated_cross_tenant_unknown_and_invalid_cursor() {
    let engine = build_suspend_resume_engine(None);
    let state = PonyHttpState::new().with_workflow_engine(DEFAULT_WORKFLOW_ID, engine);
    let app = router(state).layer(PrincipalHeaderLayer::new());

    // 启动一条属于 tenant-a 的挂起运行
    let start_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/workflows/runs")
                .header(HEADER_TENANT_ID, "tenant-a")
                .header(HEADER_SUBJECT, "user-a")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "entryNode": "gate",
                        "runId": "run-auth-1"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(start_resp.status(), StatusCode::OK);

    // 1. 无认证头 -> 401
    let unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/workflows/runs/run-auth-1/events")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // 2. 跨租户 -> 403
    let forbidden = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/workflows/runs/run-auth-1/events")
                .header(HEADER_TENANT_ID, "tenant-b")
                .header(HEADER_SUBJECT, "user-b")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);

    // 3. 不存在的 run_id -> 404
    let not_found = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/workflows/runs/run-missing/events")
                .header(HEADER_TENANT_ID, "tenant-a")
                .header(HEADER_SUBJECT, "user-a")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(not_found.status(), StatusCode::NOT_FOUND);

    // 4. 非法 Last-Event-ID -> 400
    let bad_cursor = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/workflows/runs/run-auth-1/events")
                .header(HEADER_TENANT_ID, "tenant-a")
                .header(HEADER_SUBJECT, "user-a")
                .header("Last-Event-ID", "not-a-number")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_cursor.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn sse_streams_live_resume_to_completion_and_supports_last_event_id_replay() {
    let engine = build_suspend_resume_engine(None);
    let state = PonyHttpState::new().with_workflow_engine(DEFAULT_WORKFLOW_ID, Arc::clone(&engine));
    let app = router(state).layer(PrincipalHeaderLayer::new());

    // 1. 启动并挂起
    let start_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/workflows/runs")
                .header(HEADER_TENANT_ID, "tenant-live")
                .header(HEADER_SUBJECT, "user-1")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "entryNode": "gate",
                        "runId": "run-live-1"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(start_resp.status(), StatusCode::OK);

    // 2. 在挂起态建立 SSE 实时订阅
    let sse_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/workflows/runs/run-live-1/events")
                .header(HEADER_TENANT_ID, "tenant-live")
                .header(HEADER_SUBJECT, "user-1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), StatusCode::OK);
    let ct = sse_resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(ct.starts_with("text/event-stream"), "unexpected content-type: {ct}");

    // 3. 并发恢复该工作流直至 Completed
    let app_resume = app.clone();
    let resume_handle = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let resp = app_resume
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/workflows/runs/run-live-1/resume")
                    .header(HEADER_TENANT_ID, "tenant-live")
                    .header(HEADER_SUBJECT, "user-1")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&json!({
                            "resumeToken": "tok-sse-1",
                            "payload": { "ok": true }
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    });

    // 4. 收集 SSE 全量字节（终态后必须自动结束，不会无限挂起）
    let body_bytes = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        sse_resp.into_body().collect(),
    )
    .await
    .expect("SSE stream must close on terminal event")
    .expect("collect body")
    .to_bytes();
    resume_handle.await.unwrap();

    let frames = parse_sse_frames(std::str::from_utf8(&body_bytes).unwrap());
    assert!(frames.len() >= 6, "expected full lifecycle events, got {frames:?}");
    // 验证 seq 严格单调递增且无重复
    for pair in frames.windows(2) {
        assert!(
            pair[1].id > pair[0].id,
            "seq must be strictly monotonic: {} vs {}",
            pair[0].id,
            pair[1].id
        );
    }
    assert!(frames.iter().any(|f| f.event == "suspended"));
    assert!(frames.iter().any(|f| f.event == "resumed"));
    assert_eq!(
        frames.last().unwrap().data["payload"]["status"],
        json!("completed")
    );

    // 5. 使用 Last-Event-ID 断线续传（取中间序号），仅返回 seq > cursor 的事件并立即收口
    let pivot = frames[2].id;
    let replay_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/workflows/runs/run-live-1/events")
                .header(HEADER_TENANT_ID, "tenant-live")
                .header(HEADER_SUBJECT, "user-1")
                .header("Last-Event-ID", pivot.to_string())
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(replay_resp.status(), StatusCode::OK);
    let replay_bytes = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        replay_resp.into_body().collect(),
    )
    .await
    .expect("replay stream must close on already-terminal run")
    .unwrap()
    .to_bytes();
    let replay_frames = parse_sse_frames(std::str::from_utf8(&replay_bytes).unwrap());
    let expected_ids: Vec<u64> = frames.iter().filter(|f| f.id > pivot).map(|f| f.id).collect();
    let actual_ids: Vec<u64> = replay_frames.iter().map(|f| f.id).collect();
    assert_eq!(actual_ids, expected_ids);

    // 6. 同样验证 ?lastEventId= 查询参数
    let query_resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/v1/workflows/runs/run-live-1/events?lastEventId={pivot}"))
                .header(HEADER_TENANT_ID, "tenant-live")
                .header(HEADER_SUBJECT, "user-1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(query_resp.status(), StatusCode::OK);
    let query_bytes = query_resp.into_body().collect().await.unwrap().to_bytes();
    let query_frames = parse_sse_frames(std::str::from_utf8(&query_bytes).unwrap());
    let query_ids: Vec<u64> = query_frames.iter().map(|f| f.id).collect();
    assert_eq!(query_ids, expected_ids);
}

#[tokio::test]
async fn sse_recovers_all_events_on_broadcast_lag() {
    // 故意将广播容量压到最小 16，然后连续发 30 条 NodeDelta，验证 Lagged 后从 store 追平零丢事件。
    let bus = Arc::new(WorkflowEventBus::with_capacity(16));
    let engine = build_suspend_resume_engine(Some(bus));
    let state = PonyHttpState::new().with_workflow_engine(DEFAULT_WORKFLOW_ID, Arc::clone(&engine));
    let app = router(state).layer(PrincipalHeaderLayer::new());

    let start_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/workflows/runs")
                .header(HEADER_TENANT_ID, "tenant-lag")
                .header(HEADER_SUBJECT, "user-lag")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "entryNode": "gate",
                        "runId": "run-lag-1"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(start_resp.status(), StatusCode::OK);

    let sse_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/workflows/runs/run-lag-1/events")
                .header(HEADER_TENANT_ID, "tenant-lag")
                .header(HEADER_SUBJECT, "user-lag")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), StatusCode::OK);

    // 突发写入 30 条 NodeDelta，超过 16 槽广播缓冲
    for i in 0..30 {
        engine
            .emit_event(
                "run-lag-1",
                WorkflowEventKind::NodeDelta,
                json!({ "chunk": i }),
            )
            .expect("emit delta");
    }

    // 恢复至完成
    let resume_resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/workflows/runs/run-lag-1/resume")
                .header(HEADER_TENANT_ID, "tenant-lag")
                .header(HEADER_SUBJECT, "user-lag")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "resumeToken": "tok-sse-1",
                        "payload": {}
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resume_resp.status(), StatusCode::OK);

    let body_bytes = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        sse_resp.into_body().collect(),
    )
    .await
    .expect("lagged SSE stream must finish cleanly")
    .unwrap()
    .to_bytes();
    let frames = parse_sse_frames(std::str::from_utf8(&body_bytes).unwrap());

    let delta_chunks: Vec<i64> = frames
        .iter()
        .filter(|f| f.event == "node_delta")
        .filter_map(|f| f.data["payload"]["chunk"].as_i64())
        .collect();
    let expected: Vec<i64> = (0..30).collect();
    assert_eq!(delta_chunks, expected, "all 30 delta events must be delivered without loss");
}

#[tokio::test]
async fn sse_fail_closed_missing_tenant_and_prunes_channels_on_disconnect_and_replay() {
    let engine = build_suspend_resume_engine(None);
    let state = PonyHttpState::new().with_workflow_engine(DEFAULT_WORKFLOW_ID, Arc::clone(&engine));
    let app = router(state).layer(PrincipalHeaderLayer::new());

    // 1. 直接向 store 写入缺失 META_TENANT_ID 的运行，SSE 必须 fail-closed 返回 403
    let _ = engine
        .start("run-no-tenant", "gate", pony_workflow::WorkflowState::default())
        .await
        .expect("start without tenant metadata");
    let missing_tenant = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/workflows/runs/run-no-tenant/events")
                .header(HEADER_TENANT_ID, "tenant-a")
                .header(HEADER_SUBJECT, "user-a")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing_tenant.status(), StatusCode::FORBIDDEN);

    // 2. 启动挂起运行并建立 SSE，随后客户端提前断开（drop response body），验证通道自动回收为 0
    let start_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/workflows/runs")
                .header(HEADER_TENANT_ID, "tenant-prune")
                .header(HEADER_SUBJECT, "user-p")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "entryNode": "gate",
                        "runId": "run-prune-1"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(start_resp.status(), StatusCode::OK);

    // +5 等非纯十进制数字也必须 400 拒绝
    let plus_cursor = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/workflows/runs/run-prune-1/events")
                .header(HEADER_TENANT_ID, "tenant-prune")
                .header(HEADER_SUBJECT, "user-p")
                .header("Last-Event-ID", "+5")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(plus_cursor.status(), StatusCode::BAD_REQUEST);

    let sse_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/workflows/runs/run-prune-1/events")
                .header(HEADER_TENANT_ID, "tenant-prune")
                .header(HEADER_SUBJECT, "user-p")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), StatusCode::OK);
    assert_eq!(engine.event_bus().active_channel_count(), 1);
    drop(sse_resp);

    // 等待后台任务感知 tx.closed() 并触发 BusPruneGuard
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(
        engine.event_bus().active_channel_count(),
        0,
        "disconnected SSE subscriber must release and prune event bus channel"
    );

    // 3. 恢复至终态后再次请求回放，绝不重新分配广播通道
    let resume_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/workflows/runs/run-prune-1/resume")
                .header(HEADER_TENANT_ID, "tenant-prune")
                .header(HEADER_SUBJECT, "user-p")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "resumeToken": "tok-sse-1",
                        "payload": {}
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resume_resp.status(), StatusCode::OK);

    let replay_resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/workflows/runs/run-prune-1/events")
                .header(HEADER_TENANT_ID, "tenant-prune")
                .header(HEADER_SUBJECT, "user-p")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(replay_resp.status(), StatusCode::OK);
    let _ = replay_resp.into_body().collect().await.unwrap();
    assert_eq!(
        engine.event_bus().active_channel_count(),
        0,
        "replaying an already-terminal run must not allocate any event bus channel"
    );
}

#[tokio::test]
async fn http_cancel_enforces_tenant_closes_waiting_sse_and_rejects_completed() {
    let engine = build_suspend_resume_engine(None);
    let state = PonyHttpState::new().with_workflow_engine(DEFAULT_WORKFLOW_ID, Arc::clone(&engine));
    let app = router(state).layer(PrincipalHeaderLayer::new());

    // 启动挂起运行
    let start_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/workflows/runs")
                .header(HEADER_TENANT_ID, "tenant-c")
                .header(HEADER_SUBJECT, "user-c")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "entryNode": "gate",
                        "runId": "run-http-cancel-1"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(start_resp.status(), StatusCode::OK);

    // 跨租户取消必须 403
    let cross = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/workflows/runs/run-http-cancel-1/cancel")
                .header(HEADER_TENANT_ID, "tenant-other")
                .header(HEADER_SUBJECT, "attacker")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cross.status(), StatusCode::FORBIDDEN);

    // 建立挂起态 SSE 订阅
    let sse_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/workflows/runs/run-http-cancel-1/events")
                .header(HEADER_TENANT_ID, "tenant-c")
                .header(HEADER_SUBJECT, "user-c")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), StatusCode::OK);

    // 同租户调用 cancel
    let cancel_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/workflows/runs/run-http-cancel-1/cancel")
                .header(HEADER_TENANT_ID, "tenant-c")
                .header(HEADER_SUBJECT, "user-c")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "reason": "user_clicked_stop" })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cancel_resp.status(), StatusCode::OK);

    // SSE 必须收到 cancelled 事件并自动关闭
    let body_bytes = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        sse_resp.into_body().collect(),
    )
    .await
    .expect("SSE stream must close on cancel")
    .unwrap()
    .to_bytes();
    let frames = parse_sse_frames(std::str::from_utf8(&body_bytes).unwrap());
    assert!(frames.iter().any(|f| f.event == "cancelled"));
    assert_eq!(
        frames.last().unwrap().event,
        "snapshot",
        "SSE stream must deliver final terminal snapshot after cancelled event"
    );
    assert_eq!(
        frames.last().unwrap().data["payload"]["status"],
        json!("cancelled")
    );
    assert_eq!(engine.event_bus().active_channel_count(), 0);

    // 幂等重复取消必须 200 且保留原始 reason、不重复追加 cancelled 事件
    let repeat_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/workflows/runs/run-http-cancel-1/cancel")
                .header(HEADER_TENANT_ID, "tenant-c")
                .header(HEADER_SUBJECT, "user-c")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "reason": "different_reason" })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(repeat_resp.status(), StatusCode::OK);
    let repeat_body: Value = serde_json::from_slice(
        &repeat_resp.into_body().collect().await.unwrap().to_bytes(),
    )
    .unwrap();
    assert_eq!(repeat_body["status"], json!("cancelled"));
    assert_eq!(repeat_body["reason"], json!("user_clicked_stop"));
}

#[tokio::test]
async fn http_cancel_handles_auth_not_found_empty_body_and_completed_conflict() {
    let engine = build_suspend_resume_engine(None);
    let state = PonyHttpState::new().with_workflow_engine(DEFAULT_WORKFLOW_ID, Arc::clone(&engine));
    let app = router(state).layer(PrincipalHeaderLayer::new());

    // 1) 未认证请求必须 401
    let unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/workflows/runs/run-http-cancel-1/cancel")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // 2) 不存在的 run_id 必须 404
    let missing = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/workflows/runs/run-does-not-exist/cancel")
                .header(HEADER_TENANT_ID, "tenant-c")
                .header(HEADER_SUBJECT, "user-c")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);

    // 3) 空 body 取消挂起运行必须 200 并使用默认 reason
    let start2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/workflows/runs")
                .header(HEADER_TENANT_ID, "tenant-c")
                .header(HEADER_SUBJECT, "user-c")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "entryNode": "gate",
                        "runId": "run-http-cancel-empty-body"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(start2.status(), StatusCode::OK);
    let empty_cancel = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/workflows/runs/run-http-cancel-empty-body/cancel")
                .header(HEADER_TENANT_ID, "tenant-c")
                .header(HEADER_SUBJECT, "user-c")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(empty_cancel.status(), StatusCode::OK);
    let empty_cancel_body: Value = serde_json::from_slice(
        &empty_cancel.into_body().collect().await.unwrap().to_bytes(),
    )
    .unwrap();
    assert_eq!(empty_cancel_body["reason"], json!("cancelled by user-c"));

    // 4) 已 Completed 的运行必须返回 409 Conflict
    let start3 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/workflows/runs")
                .header(HEADER_TENANT_ID, "tenant-c")
                .header(HEADER_SUBJECT, "user-c")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "entryNode": "gate",
                        "runId": "run-http-completed-conflict"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(start3.status(), StatusCode::OK);
    let start3_body: Value =
        serde_json::from_slice(&start3.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let token3 = start3_body["resumeToken"].as_str().unwrap().to_string();
    let resume3 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/workflows/runs/run-http-completed-conflict/resume")
                .header(HEADER_TENANT_ID, "tenant-c")
                .header(HEADER_SUBJECT, "user-c")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "resumeToken": token3,
                        "payload": { "ok": true }
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resume3.status(), StatusCode::OK);

    let conflict_resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/workflows/runs/run-http-completed-conflict/cancel")
                .header(HEADER_TENANT_ID, "tenant-c")
                .header(HEADER_SUBJECT, "user-c")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(conflict_resp.status(), StatusCode::CONFLICT);
}

#[tokio::test]
async fn sse_high_last_event_id_on_terminal_run_closes_promptly_without_hanging() {
    let engine = build_suspend_resume_engine(None);
    let state = PonyHttpState::new().with_workflow_engine(DEFAULT_WORKFLOW_ID, Arc::clone(&engine));
    let app = router(state).layer(PrincipalHeaderLayer::new());

    // 启动并恢复至 Completed 终态
    let start_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/workflows/runs")
                .header(HEADER_TENANT_ID, "tenant-high-id")
                .header(HEADER_SUBJECT, "user-1")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "entryNode": "gate",
                        "runId": "run-high-id-1"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(start_resp.status(), StatusCode::OK);

    let resume_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/workflows/runs/run-high-id-1/resume")
                .header(HEADER_TENANT_ID, "tenant-high-id")
                .header(HEADER_SUBJECT, "user-1")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "resumeToken": "tok-sse-1",
                        "payload": {}
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resume_resp.status(), StatusCode::OK);

    // 携带高于所有已落盘 seq 的 Last-Event-ID 重连，SSE 流必须在超时前干净闭合（返回空体，绝不挂死）
    let sse_resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/workflows/runs/run-high-id-1/events")
                .header(HEADER_TENANT_ID, "tenant-high-id")
                .header(HEADER_SUBJECT, "user-1")
                .header("Last-Event-ID", "99999")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), StatusCode::OK);

    let body_bytes = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        sse_resp.into_body().collect(),
    )
    .await
    .expect("SSE stream with high Last-Event-ID on terminal run must close promptly")
    .unwrap()
    .to_bytes();
    let frames = parse_sse_frames(std::str::from_utf8(&body_bytes).unwrap());
    assert!(frames.is_empty());
}
