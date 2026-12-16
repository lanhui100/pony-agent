use super::super::*;
use super::*;

#[test]
fn run_turn_fails_when_attachment_persistence_fails() {
    let _rt_guard = crate::agent::runtime_helper::TestRuntimeGuard::new();
    let server = MockHttpServer::start(vec![json_response(json!({
        "choices": [
            {
                "message": {
                    "role": "assistant",
                    "content": "我看到了图片。"
                }
            }
        ]
    }))]);
    let marker_path = temp_marker_file_path("pony-agent-attachment-failure");
    fs::write(&marker_path, "block attachment directory").expect("write marker file");
    let storage_path = marker_path.join("sessions.json");
    let sessions = SessionStore::with_backend(Box::new(FileSessionBackend::new(storage_path)));
    let mut selection = test_provider_selection(server.base_url.clone());
    selection.capabilities.supports_image_input = true;
    let runtime = build_runtime_with_session_store(selection, sessions);
    let result = runtime.run_turn(TurnInput {
        message: "请看这张图".to_string(),
        display_message: None,
        provider_id: None,
        model_id: None,
        reasoning_effort: None,
        workspace_mode: None,
        tool_authorization_mode: None,
        session_id: Some("attachment-failure".to_string()),
        node_id: None,
        history: Vec::new(),
        images: vec![TurnInputImage {
            data_url: "data:image/png;base64,AAAA".to_string(),
            mime_type: "image/png".to_string(),
            name: Some("diagram.png".to_string()),
        }],
        workspace_id: None,
        harness_mode: None,
    });

    assert_eq!(result.phase, "failed");
    assert!(result
        .assistant_message
        .contains("failed to create attachment directory"));
    let snapshot = runtime.load_session_snapshot(Some("attachment-failure"));
    // 失败轮次会以 [用户消息, 失败原因] 两条可见历史写入会话，
    // 与 session.rs 的 file_backend_roundtrip_persists_failed_turn_into_visible_history 保持一致。
    assert_eq!(snapshot.history.len(), 2);

    let _ = server.finish();
    let _ = fs::remove_file(&marker_path);
}

#[test]
fn recent_image_recall_requires_latest_user_turn_to_have_attachments() {
    let builder = DefaultTurnContextBuilder;
    let session = SessionSnapshot {
        display_history: Vec::new(),
        replace_generation: 0,
        conversation_id: "recall-session".to_string(),
        title: "新对话".to_string(),
        summary: "".to_string(),
        history: vec![
            TurnHistoryMessage {
                role: "user".to_string(),
                content: "[已附图片 1 张：old.png]".to_string(),
                attachments: vec![SessionAttachment {
                    id: "att-old".to_string(),
                    asset_id: "asset-recall-session-att-old".to_string(),
                    name: Some("old.png".to_string()),
                    mime_type: "image/png".to_string(),
                    relative_path: "recall-session/att-old.dataurl".to_string(),
                    size_bytes: 4,
                    created_at_ms: 1,
                }],
                ..Default::default()
            },
            TurnHistoryMessage {
                role: "assistant".to_string(),
                content: "我看到了旧图。".to_string(),
                attachments: Vec::new(),
                ..Default::default()
            },
            TurnHistoryMessage {
                role: "user".to_string(),
                content: "继续看 runtime.rs。".to_string(),
                attachments: Vec::new(),
                ..Default::default()
            },
            TurnHistoryMessage {
                role: "assistant".to_string(),
                content: "好的。".to_string(),
                attachments: Vec::new(),
                ..Default::default()
            },
        ],
        attachment_assets: Vec::new(),
        provider_native_transcript: Vec::new(),
        turn_trace_history: Vec::new(),
        long_term_memory_entries: Vec::new(),
        memory_write_evidence: Vec::new(),
        memory_write_hook_trace_records: Vec::new(),
        history_state_evidence: Vec::new(),
        history_state_audit_summary: crate::agent::session::HistoryStateAuditSummary::default(),
        run_control_audit_summary: crate::agent::session::build_missing_run_control_audit_summary(),
        turn_count: 2,
        last_referenced_file: None,
        updated_at_ms: 0,
        history_nodes: Vec::new(),
        history_branches: Vec::new(),
        history_cursor: Default::default(),
        resolved_node_id: None,
        latest_node_id: None,
        env_info: None,
        workspace_id: None,
        last_compacted_trace_turn_id: None,
    };

    let retrieved =
        builder.retrieve_context_state("那张图里有什么？", &[], None, &session, None, None);

    assert!(!should_recall_recent_images(&retrieved));
}

#[test]
fn recent_image_recall_uses_retrieved_context_when_latest_user_turn_has_attachments() {
    let builder = DefaultTurnContextBuilder;
    let session = SessionSnapshot {
        display_history: Vec::new(),
        replace_generation: 0,
        conversation_id: "recall-session".to_string(),
        title: "新对话".to_string(),
        summary: "".to_string(),
        history: vec![
            TurnHistoryMessage {
                role: "user".to_string(),
                content: "[已附图片 1 张：diagram.png]".to_string(),
                attachments: vec![SessionAttachment {
                    id: "att-latest".to_string(),
                    asset_id: "asset-recall-session-att-latest".to_string(),
                    name: Some("diagram.png".to_string()),
                    mime_type: "image/png".to_string(),
                    relative_path: "recall-session/att-latest.dataurl".to_string(),
                    size_bytes: 4,
                    created_at_ms: 1,
                }],
                ..Default::default()
            },
            TurnHistoryMessage {
                role: "assistant".to_string(),
                content: "我看到了图。".to_string(),
                attachments: Vec::new(),
                ..Default::default()
            },
        ],
        attachment_assets: Vec::new(),
        provider_native_transcript: Vec::new(),
        turn_trace_history: Vec::new(),
        long_term_memory_entries: Vec::new(),
        memory_write_evidence: Vec::new(),
        memory_write_hook_trace_records: Vec::new(),
        history_state_evidence: Vec::new(),
        history_state_audit_summary: crate::agent::session::HistoryStateAuditSummary::default(),
        run_control_audit_summary: crate::agent::session::build_missing_run_control_audit_summary(),
        turn_count: 1,
        last_referenced_file: None,
        updated_at_ms: 0,
        history_nodes: Vec::new(),
        history_branches: Vec::new(),
        history_cursor: Default::default(),
        resolved_node_id: None,
        latest_node_id: None,
        env_info: None,
        workspace_id: None,
        last_compacted_trace_turn_id: None,
    };

    let retrieved =
        builder.retrieve_context_state("继续看这张图里有什么？", &[], None, &session, None, None);

    assert!(should_recall_recent_images(&retrieved));
}

#[test]
fn runtime_can_rebuild_session_snapshot_and_retrieved_context_from_history_node() {
    let server = MockHttpServer::start(vec![json_completion("第一答"), json_completion("第二答")]);
    let mut runtime = build_runtime_for_test(test_provider_selection(server.base_url.clone()));

    let first = runtime.run_turn(TurnInput {
        message: "第一问".to_string(),
        display_message: None,
        provider_id: None,
        model_id: None,
        reasoning_effort: None,
        workspace_mode: None,
        tool_authorization_mode: None,
        session_id: Some("runtime-history".to_string()),
        node_id: None,
        history: Vec::new(),
        images: Vec::new(),
        workspace_id: None,
            harness_mode: None,
    });
    let second = runtime.run_turn(TurnInput {
        message: "第二问".to_string(),
        display_message: None,
        provider_id: None,
        model_id: None,
        reasoning_effort: None,
        workspace_mode: None,
        tool_authorization_mode: None,
        session_id: Some("runtime-history".to_string()),
        node_id: None,
        history: Vec::new(),
        images: Vec::new(),
        workspace_id: None,
            harness_mode: None,
    });
    assert_eq!(first.assistant_message, "第一答");
    assert_eq!(second.assistant_message, "第二答");

    let (history_nodes, _, _) = runtime.load_history_graph(Some("runtime-history"));
    // 历史图首节点是 empty 的 root/checkpoint 节点（turn_count == 0），
    // 这里选取第一个真实轮次节点，以便重建出包含「第一问/第一答」的快照。
    let historical_node_id = history_nodes
        .iter()
        .find(|node| node.turn_count > 0)
        .map(|node| node.node_id.clone())
        .expect("historical turn node should exist");

    let snapshot = runtime
        .load_session_snapshot_at(Some("runtime-history"), Some(historical_node_id.as_str()));
    assert_eq!(
        snapshot.resolved_node_id.as_deref(),
        Some(historical_node_id.as_str())
    );
    assert_eq!(snapshot.history.len(), 2);
    assert_eq!(snapshot.history[0].content, "第一问");
    assert_eq!(
        snapshot.history_cursor.mode,
        crate::agent::session::HistoryCursorMode::Historical
    );

    let retrieved = runtime.inspect_retrieved_context_at(
        Some("runtime-history"),
        Some(historical_node_id.as_str()),
        None,
        None,
        None,
    );
    assert_eq!(retrieved.session_context.turn_count, 1);
    assert_eq!(retrieved.session_context.recent_history.len(), 2);

    let _ = server.finish();
}

// ── W3b：共享 SessionStore（宿主 ↔ 队友引擎同一 Arc）──────────────────────────────

/// 契约 W3b：`AgentRuntimeBuilder::shared_session_store` 注入的 Arc 必须**原样**成为
/// runtime 的会话句柄（`Arc::ptr_eq` 同一实例，不是复制/重新包一层）。
///
/// 这是「队友会话能被宿主 `list_sessions()` 看到」的机制前提：宿主 control plane 通过
/// `runtime.sessions_handle()` 持有同一把锁；`HostTurnEngine` 建栈时复用同一 Arc，队友 turn
/// 的落库才写进宿主读取的那张表（此前的独立 store 永远不可加载，`/agents` Enter 只能提示）。
#[test]
fn builder_shared_session_store_is_the_runtime_sessions_handle() {
    crate::agent::runtime_helper::TestRuntimeGuard::leak();
    let shared = Arc::new(std::sync::RwLock::new(SessionStore::memory_only()));

    let runtime = AgentRuntimeBuilder::new()
        .shared_session_store(Arc::clone(&shared))
        .build();

    assert!(
        Arc::ptr_eq(&runtime.sessions_handle(), &shared),
        "W3b：builder 注入的共享 SessionStore 必须原样成为 runtime 会话句柄（ptr_eq 同一 Arc）"
    );
}

/// 契约 W3b 端到端：`HostTurnEngine` 复用宿主共享 `SessionStore` 后，队友 turn 落库的会话必须
/// 出现在**宿主 control plane** 的 `list_sessions()` 里 —— 即 `/agents` 的 Enter 从
/// “提示不可加载”变为真正可 `hydrate` 的机制证据。
///
/// 验证边界：provider 走本地 mock（不联网）；engine 直接实例化（不经全局槽位，避免与本进程
/// 其它用例对 `OnceLock` 首写者的顺序耦合）。
#[test]
fn w3b_shared_store_makes_teammate_session_visible_to_host_control_plane() {
    crate::agent::runtime_helper::TestRuntimeGuard::leak();
    let server = MockHttpServer::start(vec![sse_completion("teammate ready")]);
    let shared = Arc::new(std::sync::RwLock::new(SessionStore::memory_only()));

    // 1) 宿主栈注入共享 store ⇒ control plane 与 runtime 共用同一 `Arc`（`sessions_handle`）。
    let host_runtime = AgentRuntimeBuilder::new()
        .shared_session_store(Arc::clone(&shared))
        .build();
    let control_plane = HostControlPlaneBuilder::new().runtime(host_runtime).build();

    // 2) 队友引擎复用同一 store 跑一次真实 turn（本地 mock provider）。
    let workspace = temp_workspace_dir("w3b-shared-session-visibility");
    let engine = crate::agent::subagent_runtime::HostTurnEngine::new()
        .with_workspace_root(Some(workspace.clone()))
        .with_shared_sessions(Some(Arc::clone(&shared)));
    let selection = test_chat_provider_selection(server.base_url.clone());
    let outcome = crate::agent::subagent_runtime::SubagentTurnEngine::run_turn_with_selection(
        &engine,
        "reply with ok",
        10_000,
        Some(workspace.as_path()),
        Some(&selection),
    )
    .expect("W3b：共享 store 下队友 turn 必须成功");
    assert!(
        !outcome.session_id.trim().is_empty(),
        "W3b：队友 turn 必须返回非空 session_id"
    );

    // 3) 宿主 control plane 能看到该队友会话（同一 Arc ⇒ 同一张会话表）。
    let session_ids: Vec<String> = control_plane
        .list_sessions()
        .into_iter()
        .map(|session| session.conversation_id)
        .collect();
    assert!(
        session_ids.iter().any(|id| id == &outcome.session_id),
        "W3b：宿主 control plane 必须能看到队友会话 {}，实际 = {session_ids:?}",
        outcome.session_id
    );

    server.finish();
}
