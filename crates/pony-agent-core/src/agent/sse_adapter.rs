//! SSE (Server-Sent Events) formatting for turn stream events.
//!
//! Produces standard SSE wire format frames:
//! ```text
//! event: <event-name>
//! id: <event-id-or-turn-id>
//! data: <json-payload-line-1>
//! data: <json-payload-line-2>
//!
//! ```
//!
//! Each frame is terminated by a blank line (`\n\n`) per the SSE spec.
//! The [`BufferingSseTurnEventSink`] buffers frames in memory for tests,
//! probes, and any consumer that needs to collect events before processing.

use crate::agent::control_plane::{HostControlPlane, StartTurnStreamCommand};
use crate::agent::runtime::TurnStreamEvent;
use crate::agent::turn_flow::TurnEventSink;
use std::sync::{Arc, Mutex};

/// A [`TurnEventSink`] that buffers SSE-formatted frames into a `Vec<String>`.
///
/// Primarily used in tests, probes, and CLI tools where events need to be
/// inspected after a turn completes rather than streamed in real time.
///
/// # Example
/// ```ignore
/// let sink = BufferingSseTurnEventSink::new();
/// control_plane.start_turn_stream(&sink, command);
/// for frame in sink.drain_frames() {
///     println!("{frame}");
/// }
/// ```
#[derive(Debug)]
pub struct BufferingSseTurnEventSink {
    frames: Arc<Mutex<Vec<String>>>,
}

impl BufferingSseTurnEventSink {
    /// Creates a new, empty sink.
    pub fn new() -> Self {
        Self {
            frames: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Returns a snapshot of all buffered frames (clones the buffer).
    ///
    /// If the lock is poisoned, returns an empty vec.
    pub fn frames(&self) -> Vec<String> {
        self.frames
            .lock()
            .map(|frames| frames.clone())
            .unwrap_or_default()
    }

    /// Drains all buffered frames, leaving the internal buffer empty.
    ///
    /// Useful for incremental consumption — unlike [`frames`](Self::frames),
    /// this does not clone the entire history on each call.
    pub fn drain_frames(&self) -> Vec<String> {
        self.frames
            .lock()
            .map(|mut frames| std::mem::take(&mut *frames))
            .unwrap_or_default()
    }
}

impl Default for BufferingSseTurnEventSink {
    fn default() -> Self {
        Self::new()
    }
}

impl TurnEventSink for BufferingSseTurnEventSink {
    fn emit(&self, name: &str, payload: TurnStreamEvent) {
        if let Ok(mut frames) = self.frames.lock() {
            if let Ok(frame) = format_sse_event(name, &payload) {
                frames.push(frame);
            }
            // Serialization failure: skip the frame silently.
            // The sink has no error channel; callers should monitor
            // the output for missing expected events.
        }
    }
}

/// Formats a single SSE frame from a turn stream event.
///
/// Returns the SSE text including the terminating blank line, or
/// a [`serde_json::Error`] if the payload cannot be serialized.
///
/// # Format
/// ```text
/// event: <name>
/// id: <event_id | turn_id>
/// data: <json>
///
/// ```
pub fn format_sse_event(
    name: &str,
    payload: &TurnStreamEvent,
) -> Result<String, serde_json::Error> {
    let data = serde_json::to_string(payload)?;
    let id = payload.event_id.as_deref().unwrap_or(&payload.turn_id);

    // Pre-allocate: 32 covers fixed overhead (event:\nid:\ndata:\n\n) plus event name and id.
    let mut frame = String::with_capacity(32 + name.len() + id.len() + data.len());

    let safe_name = sanitize_sse_header_value(name);
    let safe_id = sanitize_sse_header_value(id);
    frame.push_str("event: ");
    frame.push_str(&safe_name);
    frame.push('\n');

    frame.push_str("id: ");
    frame.push_str(&safe_id);
    frame.push('\n');

    for line in data.lines() {
        frame.push_str("data: ");
        frame.push_str(line);
        frame.push('\n');
    }
    frame.push('\n');

    Ok(frame)
}

/// Runs a turn through the control plane and collects all SSE frames.
///
/// Convenience wrapper for one-shot usage:
/// <!-- ignore for no_run -->
/// ```ignore
/// let frames = collect_turn_stream_frames(&control_plane, command);
/// ```
pub fn collect_turn_stream_frames(
    control_plane: &HostControlPlane,
    command: StartTurnStreamCommand,
) -> Vec<String> {
    let sink = BufferingSseTurnEventSink::new();
    control_plane.start_turn_stream(&sink, command);
    sink.frames()
}


fn sanitize_sse_header_value(raw: &str) -> String {
    raw.chars()
        .filter(|&c| c != '\r' && c != '\n' && !c.is_control())
        .collect()
}

/// P2-A：事件流分级过滤阈值比较（`Detail < Milestone < Decision`）。
#[must_use]
pub const fn tier_meets_min(
    tier: pony_protocol::attention::EventAttentionTier,
    min_tier: pony_protocol::attention::EventAttentionTier,
) -> bool {
    const fn rank(t: pony_protocol::attention::EventAttentionTier) -> u8 {
        match t {
            pony_protocol::attention::EventAttentionTier::Detail => 0,
            pony_protocol::attention::EventAttentionTier::Milestone => 1,
            pony_protocol::attention::EventAttentionTier::Decision => 2,
        }
    }
    rank(tier) >= rank(min_tier)
}

/// P2-A：解析 HTTP/ACP 查询参数中的分级阈值（不区分大小写）。
#[must_use]
pub fn parse_attention_tier(raw: &str) -> Option<pony_protocol::attention::EventAttentionTier> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "detail" => Some(pony_protocol::attention::EventAttentionTier::Detail),
        "milestone" => Some(pony_protocol::attention::EventAttentionTier::Milestone),
        "decision" => Some(pony_protocol::attention::EventAttentionTier::Decision),
        _ => None,
    }
}

/// 广播到 HTTP/SSE 与 ACP 订阅者的单条事件封套（含已格式化 SSE 帧与分级标签）。
#[derive(Debug, Clone)]
pub struct SseEventEnvelope {
    pub session_id: String,
    pub event_name: String,
    pub event_id: String,
    pub attention_tier: pony_protocol::attention::EventAttentionTier,
    pub frame: String,
}

/// 订阅回执：包含重放帧、该会话专属的实时广播接收端、以及 `Last-Event-ID` 断档标记。
#[derive(Debug)]
pub struct SseSubscription {
    pub replay: Vec<SseEventEnvelope>,
    pub rx: tokio::sync::broadcast::Receiver<SseEventEnvelope>,
    /// 当调用方携带了 `Last-Event-ID`，但该 ID 已被重放环淘汰（或不在当前环中）时为 `true`。
    pub replay_gap: bool,
}

const SESSION_BUS_CAPACITY: usize = 256;
const MAX_REPLAY_PER_SESSION: usize = 128;
const MAX_REPLAY_SESSIONS: usize = 256;

struct SessionBusEntry {
    tx: tokio::sync::broadcast::Sender<SseEventEnvelope>,
    ring: std::collections::VecDeque<SseEventEnvelope>,
    evicted_any: bool,
}

impl SessionBusEntry {
    fn new() -> Self {
        let (tx, _rx) = tokio::sync::broadcast::channel(SESSION_BUS_CAPACITY);
        Self {
            tx,
            ring: std::collections::VecDeque::new(),
            evicted_any: false,
        }
    }
}

#[derive(Default)]
struct BusState {
    by_session: std::collections::HashMap<String, SessionBusEntry>,
    session_order: std::collections::VecDeque<String>,
}

/// P2-A：按 `HostControlPlane` 实例隔离、按会话独立广播的实时 SSE/控制面事件总线。
///
/// 不变量：
/// - 每会话独立 `broadcast::Sender`：隔离慢消费方，避免跨会话 `Lagged` 干扰与计数泄漏；
/// - 写重放环与 `tx.send` 在同一短锁内串行完成，杜绝多发布者重放/实时乱序；
/// - 单调递增 `next_seq` 保证每条事件都有唯一 `event_id`，不会因缺失 `event_id` 导致去重误丢帧；
/// - `clear_session` 移除并关闭该会话 `Sender`，活跃订阅者自动收到 `Closed` 并退出。
pub struct ControlPlaneEventBus {
    state: Mutex<BusState>,
    next_seq: std::sync::atomic::AtomicU64,
}

impl std::fmt::Debug for ControlPlaneEventBus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let session_count = self
            .state
            .lock()
            .map_or(0, |guard| guard.by_session.len());
        f.debug_struct("ControlPlaneEventBus")
            .field("session_count", &session_count)
            .finish_non_exhaustive()
    }
}

impl Default for ControlPlaneEventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl ControlPlaneEventBus {
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Mutex::new(BusState::default()),
            next_seq: std::sync::atomic::AtomicU64::new(1),
        }
    }

    /// 生成全局单调唯一的事件 ID（防止同毫秒控制事件碰撞）。
    #[must_use]
    pub fn next_event_id(&self, prefix: &str) -> String {
        let seq = self
            .next_seq
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let safe_prefix = sanitize_sse_header_value(prefix);
        format!("{safe_prefix}:{seq}")
    }

    fn ensure_session_entry<'a>(
        guard: &'a mut BusState,
        session_id: &str,
    ) -> &'a mut SessionBusEntry {
        if !guard.by_session.contains_key(session_id) {
            if guard.by_session.len() >= MAX_REPLAY_SESSIONS {
                // 优先淘汰无活跃订阅者的最旧会话，防止伪造/空会话扫描驱逐正在订阅的活跃流。
                let evict_idx = guard
                    .session_order
                    .iter()
                    .position(|sid| {
                        guard
                            .by_session
                            .get(sid)
                            .is_none_or(|entry| entry.tx.receiver_count() == 0)
                    })
                    .unwrap_or(0);
                if let Some(evicted) = guard.session_order.remove(evict_idx) {
                    guard.by_session.remove(&evicted);
                }
            }
            guard.session_order.push_back(session_id.to_string());
            guard
                .by_session
                .insert(session_id.to_string(), SessionBusEntry::new());
        }
        guard
            .by_session
            .get_mut(session_id)
            .expect("session entry just ensured")
    }

    fn record_and_broadcast(&self, envelope: SseEventEnvelope) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = Self::ensure_session_entry(&mut guard, &envelope.session_id);
        if entry.ring.len() >= MAX_REPLAY_PER_SESSION {
            let _ = entry.ring.pop_front();
            entry.evicted_any = true;
        }
        entry.ring.push_back(envelope.clone());
        // 在同一短锁内执行非阻塞 broadcast::send，保证重放环与实时流顺序严格一致。
        let _ = entry.tx.send(envelope);
    }

    /// 发布一条 `TurnStreamEvent`：自动补齐唯一 `event_id` 与 `attention_tier`、编码 SSE 帧并广播。
    pub fn publish_turn_event(&self, session_id: &str, name: &str, payload: &TurnStreamEvent) {
        let tier = payload.attention_tier.unwrap_or_else(|| {
            crate::agent::attention::classify_turn_stream_event(name, payload)
        });
        let mut enriched = payload.clone();
        enriched.attention_tier = Some(tier);
        let event_id = match enriched.event_id.as_deref() {
            Some(id) if !id.trim().is_empty() => sanitize_sse_header_value(id),
            _ => {
                let seq = self
                    .next_seq
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let safe_turn = sanitize_sse_header_value(&enriched.turn_id);
                format!("{safe_turn}:bus-{seq}")
            }
        };
        enriched.event_id = Some(event_id.clone());
        let safe_name = sanitize_sse_header_value(name);
        if let Ok(frame) = format_sse_event(&safe_name, &enriched) {
            self.record_and_broadcast(SseEventEnvelope {
                session_id: session_id.to_string(),
                event_name: safe_name,
                event_id,
                attention_tier: tier,
                frame,
            });
        }
    }

    /// 发布控制面生命周期事件（如 `session:cancelled`、`mailbox:delivered`、`approval:resolved`）。
    pub fn publish_control_event(
        &self,
        session_id: &str,
        event_name: &str,
        event_id: &str,
        tier: pony_protocol::attention::EventAttentionTier,
        data: &serde_json::Value,
    ) {
        let safe_name = sanitize_sse_header_value(event_name);
        let safe_id = sanitize_sse_header_value(event_id);
        if let Ok(encoded) = serde_json::to_string(data) {
            let mut frame = String::with_capacity(
                32 + safe_name.len() + safe_id.len() + encoded.len(),
            );
            frame.push_str("event: ");
            frame.push_str(&safe_name);
            frame.push('\n');
            frame.push_str("id: ");
            frame.push_str(&safe_id);
            frame.push('\n');
            for line in encoded.lines() {
                frame.push_str("data: ");
                frame.push_str(line);
                frame.push('\n');
            }
            frame.push('\n');
            self.record_and_broadcast(SseEventEnvelope {
                session_id: session_id.to_string(),
                event_name: safe_name,
                event_id: safe_id,
                attention_tier: tier,
                frame,
            });
        }
    }

    /// 订阅指定会话的 SSE 事件流：在同一把锁内原子完成 live 订阅与重放快照读取。
    #[must_use]
    pub fn subscribe(
        &self,
        session_id: &str,
        min_tier: pony_protocol::attention::EventAttentionTier,
        last_event_id: Option<&str>,
    ) -> SseSubscription {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = Self::ensure_session_entry(&mut guard, session_id);
        let rx = entry.tx.subscribe();
        let (start_idx, replay_gap) = match last_event_id {
            Some(last) => match entry.ring.iter().rposition(|e| e.event_id == last) {
                Some(pos) => (pos + 1, false),
                None => (0, !entry.ring.is_empty() || entry.evicted_any),
            },
            None => (0, false),
        };
        let replay = entry
            .ring
            .iter()
            .skip(start_idx)
            .filter(|e| tier_meets_min(e.attention_tier, min_tier))
            .cloned()
            .collect();
        SseSubscription {
            replay,
            rx,
            replay_gap,
        }
    }

    /// 会话删除时清理重放环并关闭该会话广播通道，通知活跃订阅者有序退出。
    pub fn clear_session(&self, session_id: &str) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.by_session.remove(session_id);
        guard.session_order.retain(|s| s != session_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::runtime::TurnInput;

    #[test]
    fn format_sse_event_uses_standard_event_id_and_data_lines() {
        let payload = TurnStreamEvent {
            event_id: Some("turn-123:1".to_string()),
            session_id: Some("sse-test".to_string()),
            turn_id: "turn-123".to_string(),
            trace_id: None,
            cost_usd: None,
            kind: "delta".to_string(),
            event_type: Some("turn.delta".to_string()),
            event_version: Some("turn-event-v1".to_string()),
            sequence: Some(1),
            emitted_at_ms: Some(123),
            phase: Some("calling_model".to_string()),
            text: Some("hello".to_string()),
            reasoning_content: None,
            error: None,
            provider_requested_name: None,
            provider_name: None,
            provider_protocol: None,
            provider_model: None,
            provider_source: None,
            provider_mode: None,
            fallback_reason: None,
            build_context_observation: None,
            input_tokens: None,
            cache_hit_input_tokens: None,
            reasoning_tokens: None,
            output_tokens: None,
            total_tokens: None,
            first_token_latency_ms: Some(18),
            turn_duration_ms: None,
            trace_steps: None,
            trace_timeline: None,
            tool_activities: None,
            provider_call_records: None,
            hook_trace_records: None,
            session_summary: None,
            step: None,
            stop_reason: None,
            metrics: None,
            error_class: None,
        attention_tier: None,
        decision_summary: None,
        display_text: None,
        };

        let frame = format_sse_event("turn:delta", &payload).expect("serialization should succeed");

        assert!(frame.starts_with("event: turn:delta\nid: turn-123:1\n"));
        assert!(frame.contains(
            "data: {\"eventId\":\"turn-123:1\",\"sessionId\":\"sse-test\",\"turnId\":\"turn-123\""
        ));
        assert!(frame.contains("\"eventType\":\"turn.delta\""));
        assert!(frame.contains("\"eventVersion\":\"turn-event-v1\""));
        assert!(frame.contains("\"sequence\":1"));
        assert!(frame.contains("\"emittedAtMs\":123"));
        assert!(frame.ends_with("\n\n"));
    }

    #[test]
    fn control_plane_can_stream_failed_turn_into_sse_sink() {
        let runtime = crate::agent::runtime::AgentRuntimeBuilder::new()
            .session_store(crate::agent::session::SessionStore::memory_only())
            .build();
        let control_plane = HostControlPlane::with_runtime(runtime);

        let frames = collect_turn_stream_frames(
            &control_plane,
            StartTurnStreamCommand {
                turn_id: "turn-empty".to_string(),
                input: TurnInput {
                    message: "   ".to_string(),
                    display_message: None,
                    provider_id: None,
                    model_id: None,
                    reasoning_effort: None,
                    workspace_mode: None,
                    tool_authorization_mode: None,
                    session_id: Some("sse-test".to_string()),
                    node_id: None,
                    history: Vec::new(),
                    images: Vec::new(),
                    workspace_id: None,
            harness_mode: None,
                },
            },
        );

        assert_eq!(frames.len(), 1);
        assert!(frames[0].contains("event: turn:failed"));
        assert!(frames[0].contains("\"error\":\"Message is empty.\""));
    }

    #[test]
    fn default_sink_is_empty() {
        let sink = BufferingSseTurnEventSink::default();
        assert!(sink.frames().is_empty());
    }

    #[test]
    fn drain_frames_consumes_all() {
        let sink = BufferingSseTurnEventSink::new();
        let payload = TurnStreamEvent {
            event_id: None,
            session_id: None,
            turn_id: "t1".to_string(),
            trace_id: None,
            cost_usd: None,
            kind: "delta".to_string(),
            event_type: None,
            event_version: None,
            sequence: None,
            emitted_at_ms: None,
            phase: None,
            text: Some("hello".to_string()),
            reasoning_content: None,
            error: None,
            provider_requested_name: None,
            provider_name: None,
            provider_protocol: None,
            provider_model: None,
            provider_source: None,
            provider_mode: None,
            fallback_reason: None,
            build_context_observation: None,
            input_tokens: None,
            cache_hit_input_tokens: None,
            reasoning_tokens: None,
            output_tokens: None,
            total_tokens: None,
            first_token_latency_ms: None,
            turn_duration_ms: None,
            trace_steps: None,
            trace_timeline: None,
            tool_activities: None,
            provider_call_records: None,
            hook_trace_records: None,
            session_summary: None,
            step: None,
            stop_reason: None,
            metrics: None,
            error_class: None,
        attention_tier: None,
        decision_summary: None,
        display_text: None,
        };

        // Emit twice
        sink.emit("turn:delta", payload);
        assert_eq!(sink.frames().len(), 1);
        assert_eq!(sink.frames().len(), 1); // still 1, not consumed

        let drained = sink.drain_frames();
        assert_eq!(drained.len(), 1);
        assert!(sink.frames().is_empty()); // drained
    }
}
