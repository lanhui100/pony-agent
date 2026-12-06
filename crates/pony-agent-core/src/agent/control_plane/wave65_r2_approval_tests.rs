use super::*;
use crate::agent::ask_persistence::{AskLifecycleState, PersistedAsk};

fn pending_request(
    request_kind: PendingControlRequestKind,
    state: PendingControlRequestState,
    expires_at_ms: u64,
) -> PendingControlRequest {
    PendingControlRequest {
        request_id: "control-r2-000000000001".to_string(),
        request_kind,
        session_id: Some("sess-r2".to_string()),
        run_id: Some("run-r2".to_string()),
        turn_id: "turn-r2".to_string(),
        call_id: "call-r2".to_string(),
        descriptor_snapshot_id: "snap-r2".to_string(),
        descriptor_id: "desc-r2".to_string(),
        final_args_digest: "digest-r2".to_string(),
        policy_digest: "policy-r2".to_string(),
        nonce: "nonce-r2".to_string(),
        version: 1,
        expires_at_ms,
        state,
        prompt: Some("审批？".to_string()),
        options: Some(serde_json::json!({
            "approvalKind": "path_authorization",
            "tool": "Read",
            "path": "/tmp/outside/probe.txt",
            "scope": "read",
        })),
        multi_select: None,
        intent: None,
    }
}

/// 去墙钟：墙钟不再是**列表**判据 —— 越过旧 TTL 的 Pending 审批仍可列出（CAS 也不再拒绝）。
#[test]
fn approval_is_listable_covers_valid_expired_interaction_and_terminal_states() {
    // ① 有效：未过期 + Pending + Approval ⇒ true。
    assert!(
        approval_is_listable(
            &pending_request(
                PendingControlRequestKind::Approval,
                PendingControlRequestState::Pending,
                1_000,
            ),
            999,
        ),
        "未过期的 Pending 审批必须可列出"
    );
    // 边界：now == expiresAtMs 仍可消费（`can_consume` 用 `now <= expires_at_ms`）⇒ 仍可列出。
    assert!(
        approval_is_listable(
            &pending_request(
                PendingControlRequestKind::Approval,
                PendingControlRequestState::Pending,
                1_000,
            ),
            1_000,
        ),
        "到期当刻仍可 CAS 消费，必须仍可列出"
    );
    // ② 越过旧 TTL：now > expiresAtMs 仍是 Pending ⇒ 仍可列出（去墙钟后 CAS 不再按时间拒绝）。
    assert!(
        approval_is_listable(
            &pending_request(
                PendingControlRequestKind::Approval,
                PendingControlRequestState::Pending,
                1_000,
            ),
            1_001,
        ),
        "去墙钟后越过旧 TTL 的 Pending 审批仍必须可列出"
    );
    // ③ Interaction（Ask）不是审批 ⇒ false。
    assert!(
        !approval_is_listable(
            &pending_request(
                PendingControlRequestKind::Interaction,
                PendingControlRequestState::Pending,
                u64::MAX,
            ),
            1,
        ),
        "Ask 请求不得出现在审批列表"
    );
    // ④ 非 Pending（已消费/已取消/已过期）⇒ false。
    for state in [
        PendingControlRequestState::Consumed,
        PendingControlRequestState::Cancelled,
        PendingControlRequestState::Expired,
    ] {
        assert!(
            !approval_is_listable(
                &pending_request(
                    PendingControlRequestKind::Approval,
                    state.clone(),
                    u64::MAX,
                ),
                1,
            ),
            "非 Pending 审批（{state:?}）不得列入待决列表"
        );
    }
}

/// ISSUE-20261111-001：非路径授权类审批也必须可列出 —— 否则宿主 500ms 轮询会误判 stale 并误报过期收口。
#[test]
fn approval_is_listable_accepts_non_path_authorization_approval() {
    let mut request = pending_request(
        PendingControlRequestKind::Approval,
        PendingControlRequestState::Pending,
        u64::MAX,
    );
    // 规则类 / 外部来源 / 方案审批等非路径审批：必须允许列入待决列表。
    for options in [
        serde_json::json!({"approvalKind": "approval", "tool": "Bash", "path": "/tmp/x"}),
        serde_json::json!({"approvalKind": "approval", "tool": "Bash"}),
    ] {
        request.options = Some(options.clone());
        assert!(
            approval_is_listable(&request, 1),
            "非路径授权类审批（options = {options}）必须列入待决列表"
        );
    }
    // 反向对照：路径授权类审批仍必须可列出。
    request.options = Some(serde_json::json!({
        "approvalKind": "path_authorization",
        "tool": "Read",
        "path": "/tmp/x",
        "scope": "read",
    }));
    assert!(
        approval_is_listable(&request, 1),
        "路径授权类审批仍必须可列出"
    );
}

/// R2（F2）：审批取消面必须拒绝 Ask 请求（fail-closed，且不得消费该请求）。
#[test]
fn cancel_approval_request_rejects_interaction_request() {
    let control_plane = HostControlPlane::with_runtime(AgentRuntimeBuilder::new().session_store(SessionStore::memory_only()).build());
    let now_ms = control_plane.ask_dispatcher.clock().now_ms();
    let record = PersistedAsk {
        request_id: "ask-r2-000000000001".to_string(),
        version: 1,
        nonce: "nonce-ask-r2".to_string(),
        session_id: "sess-r2".to_string(),
        run_id: Some("run-r2".to_string()),
        turn_id: "turn-r2".to_string(),
        call_id: "call-ask-r2".to_string(),
        kind: PendingControlRequestKind::Interaction,
        prompt: "继续吗？".to_string(),
        options: Vec::new(),
        multi_select: false,
        intent: None,
        state: AskLifecycleState::Pending,
        created_at_ms: now_ms,
        answered_at_ms: None,
    };
    let hydrated = control_plane
        .ask_dispatcher
        .hydrate_persisted_ask(&record, PendingControlRequestState::Pending);

    let error = control_plane
        .cancel_approval_request(&hydrated.request_id, hydrated.version)
        .expect_err("经审批取消面取消 Ask 必须 fail-closed 返回 Err");
    assert!(
        error.starts_with("approval_kind_mismatch"),
        "kind 闸门错误必须带稳定错误码 approval_kind_mismatch，实际 = {error:?}"
    );

    // fail-closed 的另一半：被拒绝后请求**仍在**待决集合里（既没被取消，也没被静默吞掉）。
    let still_pending = control_plane
        .ask_dispatcher
        .pending_request(&hydrated.request_id)
        .expect("被 kind 闸门拒绝的 Ask 必须仍然存在");
    assert_eq!(still_pending.state, PendingControlRequestState::Pending);
    assert_eq!(still_pending.version, hydrated.version, "拒绝不得改动版本");
}
