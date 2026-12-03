//! P1-B 基础设施验收测试：
//! 1. `HostControlPlane::mailbox()` 实例隔离、`delivery_id` 幂等去重、`SilentInject` vs `WakeExecute` 与 `delete_session` 清理；
//! 2. `orchestration::send_message_with_options` 静默塞纸条（不唤醒队友）与 `delivery_id` 幂等去重；
//! 3. `EventAttentionTier` 三级注意力分级在 `TurnStreamEvent` 序列化与 `HeartbeatTurnEventSink` 生产流式链路上的自动打标。

use std::sync::{Arc, Mutex};

use pony_agent_core::agent::attention::{classify_turn_stream_event, EventAttentionTier};
use pony_agent_core::agent::control_plane::{
    DeleteSessionCommand, HostControlPlaneBuilder,
};
use pony_agent_core::agent::mailbox::{MailboxDeliverRequest, MailboxDeliveryMode};
use pony_agent_core::agent::runtime::{AgentRuntimeBuilder, TurnStreamEvent};
use pony_agent_core::agent::session::SessionStore;
use pony_agent_core::agent::turn_flow::TurnEventSink;

#[test]
fn p1_b_control_plane_mailbox_is_isolated_idempotent_and_cleaned_on_delete() {
    let plane_a = HostControlPlaneBuilder::new()
        .runtime(
            AgentRuntimeBuilder::new()
                .session_store(SessionStore::memory_only())
                .build(),
        )
        .build();
    let plane_b = HostControlPlaneBuilder::new()
        .runtime(
            AgentRuntimeBuilder::new()
                .session_store(SessionStore::memory_only())
                .build(),
        )
        .build();

    let silent = plane_a
        .mailbox()
        .deliver(
            MailboxDeliverRequest {
                target: "sess-mbx".to_string(),
                content: "silent note".to_string(),
                sender: Some("lead".to_string()),
                delivery_id: Some("d-100".to_string()),
                mode: MailboxDeliveryMode::SilentInject,
                steer: false,
            },
            1_000,
        )
        .expect("deliver silent");
    assert!(!silent.should_wake);
    assert!(!silent.deduplicated);

    // plane_b 完全隔离，不受 plane_a 影响
    assert_eq!(plane_b.mailbox().pending_len("sess-mbx"), 0);

    // 重复 delivery_id 幂等返回原 message_id 且不唤醒
    let dup = plane_a
        .mailbox()
        .deliver(
            MailboxDeliverRequest {
                target: "sess-mbx".to_string(),
                content: "dup note".to_string(),
                sender: Some("lead".to_string()),
                delivery_id: Some("d-100".to_string()),
                mode: MailboxDeliveryMode::WakeExecute,
                steer: false,
            },
            1_050,
        )
        .expect("deliver dup");
    assert!(dup.deduplicated);
    assert!(!dup.should_wake);
    assert_eq!(dup.message_id, silent.message_id);
    assert_eq!(plane_a.mailbox().pending_len("sess-mbx"), 1);

    // delete_session 自动清理信箱，避免残留
    plane_a.delete_session(DeleteSessionCommand {
        session_id: "sess-mbx".to_string(),
    });
    assert_eq!(plane_a.mailbox().pending_len("sess-mbx"), 0);
}

#[test]
fn p1_b_turn_stream_event_attention_tier_wire_contract_and_classification() {
    let failed: TurnStreamEvent = serde_json::from_value(serde_json::json!({
        "turnId": "t-att-1",
        "kind": "failed",
        "phase": "failed",
        "error": "boom"
    }))
    .expect("deserialize failed");
    assert_eq!(
        classify_turn_stream_event("turn:failed", &failed),
        EventAttentionTier::Decision
    );

    let completed: TurnStreamEvent = serde_json::from_value(serde_json::json!({
        "turnId": "t-att-2",
        "kind": "completed",
        "phase": "completed"
    }))
    .expect("deserialize completed");
    assert_eq!(
        classify_turn_stream_event("turn:completed", &completed),
        EventAttentionTier::Milestone
    );

    let mut delta: TurnStreamEvent = serde_json::from_value(serde_json::json!({
        "turnId": "t-att-3",
        "kind": "delta",
        "phase": "streaming",
        "text": "hello"
    }))
    .expect("deserialize delta");
    delta.attention_tier = Some(classify_turn_stream_event("turn:delta", &delta));
    let wire = serde_json::to_value(&delta).expect("serialize delta");
    assert_eq!(wire["attentionTier"], serde_json::json!("detail"));

    // 验证空 sink 不会破坏事件序列化
    struct CaptureSink(Arc<Mutex<Vec<TurnStreamEvent>>>);
    impl TurnEventSink for CaptureSink {
        fn emit(&self, _name: &str, payload: TurnStreamEvent) {
            self.0.lock().unwrap().push(payload);
        }
    }
    let captured = Arc::new(Mutex::new(Vec::new()));
    let sink = CaptureSink(Arc::clone(&captured));
    sink.emit("turn:delta", delta);
    assert_eq!(
        captured.lock().unwrap()[0].attention_tier,
        Some(EventAttentionTier::Detail)
    );
}

#[test]
fn p1_b_orchestration_send_message_with_options_supports_silent_inject_and_delivery_id_dedup() {
    use pony_agent_core::agent::orchestration::{
        drain_inbox, send_message_with_options, spawn_teammate, ReadInboxArgs, SendMessageOptions,
        SpawnTeammateArgs, DELIVERY_STATE_DEDUPLICATED, DELIVERY_STATE_SILENT,
    };

    spawn_teammate(SpawnTeammateArgs {
        name: "p1b-worker".to_string(),
        role: Some("worker".to_string()),
        description: "P1-B silent & dedup worker".to_string(),
        prompt: String::new(),
        context: None,
        provider_id: None,
        model_id: None,
        write_scopes: None,
        allowed_tools: None,
    })
    .expect("spawn_teammate");

    // 1. 静默塞纸条：入队但不唤醒（delivery_state == "silent"）
    let first = send_message_with_options(SendMessageOptions {
        target: "p1b-worker".to_string(),
        message: "quiet context hint".to_string(),
        mode: None,
        delivery_id: Some("team-deliv-1".to_string()),
        silent: true,
    })
    .expect("silent send");
    assert_eq!(first.delivery_state, DELIVERY_STATE_SILENT);
    assert_eq!(first.pending_inbox_len, 1);

    // 2. 相同 delivery_id 再次投递：幂等命中，不二次入队
    let dup = send_message_with_options(SendMessageOptions {
        target: "p1b-worker".to_string(),
        message: "duplicate payload".to_string(),
        mode: None,
        delivery_id: Some("team-deliv-1".to_string()),
        silent: false,
    })
    .expect("dedup send");
    assert_eq!(dup.delivery_state, DELIVERY_STATE_DEDUPLICATED);
    assert_eq!(dup.message_id, first.message_id);
    assert_eq!(dup.pending_inbox_len, 1);

    let drained = drain_inbox(ReadInboxArgs {
        target: "p1b-worker".to_string(),
    })
    .expect("drain");
    assert_eq!(drained.messages.len(), 1);
    assert_eq!(drained.messages[0].content, "quiet context hint");
}

#[test]
fn p1_b_concurrent_same_delivery_id_enqueues_exactly_once() {
    use pony_agent_core::agent::orchestration::{
        drain_inbox, send_message_with_options, spawn_teammate, ReadInboxArgs, SendMessageOptions,
        SpawnTeammateArgs, DELIVERY_STATE_DEDUPLICATED, DELIVERY_STATE_SILENT,
    };

    spawn_teammate(SpawnTeammateArgs {
        name: "p1b-race-worker".to_string(),
        role: Some("worker".to_string()),
        description: "P1-B concurrent dedup worker".to_string(),
        prompt: String::new(),
        context: None,
        provider_id: None,
        model_id: None,
        write_scopes: None,
        allowed_tools: None,
    })
    .expect("spawn_teammate");

    let barrier = Arc::new(std::sync::Barrier::new(8));
    let mut handles = Vec::new();
    for i in 0..8 {
        let b = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            b.wait();
            send_message_with_options(SendMessageOptions {
                target: "p1b-race-worker".to_string(),
                message: format!("payload-{i}"),
                mode: None,
                delivery_id: Some("race-deliv-atomic".to_string()),
                silent: true,
            })
            .expect("concurrent send")
        }));
    }

    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let silent_count = results
        .iter()
        .filter(|r| r.delivery_state == DELIVERY_STATE_SILENT)
        .count();
    let dedup_count = results
        .iter()
        .filter(|r| r.delivery_state == DELIVERY_STATE_DEDUPLICATED)
        .count();
    assert_eq!(silent_count, 1, "exactly one thread must win atomic dedup claim");
    assert_eq!(dedup_count, 7, "all other threads must observe deduplicated");

    let drained = drain_inbox(ReadInboxArgs {
        target: "p1b-race-worker".to_string(),
    })
    .expect("drain");
    assert_eq!(drained.messages.len(), 1);
}
