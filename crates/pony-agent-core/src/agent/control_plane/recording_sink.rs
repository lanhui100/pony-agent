#![expect(
    clippy::assigning_clones,
    clippy::elidable_lifetime_names,
    clippy::needless_pass_by_value,
    clippy::redundant_clone,
    clippy::type_complexity,
    clippy::wildcard_imports,
    reason = "RecordingTurnEventSink relocated from control_plane/mod.rs during monolith split (B1795916673404)"
)]
use super::*;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

#[derive(Default)]
struct RecordedTurnTerminal {
    event_id: Option<String>,
    event_type: Option<String>,
    event_version: Option<String>,
    sequence: Option<u64>,
    emitted_at_ms: Option<u64>,
    session_id: Option<String>,
    turn_id: Option<String>,
    phase: Option<String>,
    assistant_message: Option<String>,
    provider_requested_name: Option<String>,
    provider_name: Option<String>,
    provider_protocol: Option<String>,
    provider_model: Option<String>,
    provider_source: Option<String>,
    provider_mode: Option<String>,
    fallback_reason: Option<String>,
    build_context_observation: Option<crate::agent::provider::BuildContextObservation>,
    input_tokens: Option<u64>,
    cache_hit_input_tokens: Option<u64>,
    reasoning_tokens: Option<u64>,
    output_tokens: Option<u64>,
    total_tokens: Option<u64>,
    first_token_latency_ms: Option<u64>,
    trace_steps: Option<Vec<crate::agent::telemetry::TurnTraceStep>>,
    trace_timeline: Option<Vec<crate::agent::session::TraceTimelineEntry>>,
    tool_activities: Option<Vec<crate::agent::telemetry::TurnToolActivity>>,
    provider_call_records: Option<Vec<crate::agent::telemetry::ProviderCallCacheRecord>>,
    hook_trace_records: Option<Vec<crate::agent::hooks::HookTraceRecord>>,
    session_summary: Option<String>,
    /// PA-171 C1-A2：终态事件的 `error` 原文（`TurnResult` 无 error 字段，故在此单独采集，
    /// 供宿主把轮次归约为 `TurnStreamOutcome::Failed { error }`；不回写 `TurnResult`）。
    error: Option<String>,
}

/// PA-171 C1-A1：终态采集 sink（包住宿主 sink）。
///
/// `pub(crate)`：`ask_resume_commands.rs` 的 checked 续轮变体必须用**同一个**采集器与
/// 同一个归约函数（`turn_graph_decision_for`）判定「本轮是否成功收口」。复制第二套会让
/// 「首轮门」与「恢复轮」的成败口径分叉——正是 O2 要消灭的缺陷类型。
pub(crate) struct RecordingTurnEventSink<'a, S> {
    inner: &'a S,
    terminal: Mutex<RecordedTurnTerminal>,
    terminal_sealed: AtomicBool,
}

impl<'a, S> RecordingTurnEventSink<'a, S> {
    pub(crate) fn new(inner: &'a S) -> Self {
        Self {
            inner,
            terminal: Mutex::new(RecordedTurnTerminal::default()),
            terminal_sealed: AtomicBool::new(false),
        }
    }

    pub(crate) fn build_turn_result(
        &self,
        input: &TurnInput,
        fallback_session_summary: String,
    ) -> Option<TurnResult> {
        let terminal = self.terminal.lock().unwrap_or_else(|e| {
            tracing::warn!(target: "control_plane", error = %e, "[pony-agent] recording sink lock poisoned");
            e.into_inner()
        });
        let phase = terminal.phase.clone()?;
        let user_message = input
            .display_message
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(input.message.as_str())
            .to_string();
        let assistant_message = terminal.assistant_message.clone().unwrap_or_default();

        Some(TurnResult {
            event_id: terminal.event_id.clone(),
            event_type: terminal.event_type.clone(),
            event_version: terminal.event_version.clone(),
            sequence: terminal.sequence,
            emitted_at_ms: terminal.emitted_at_ms,
            phase,
            provider_requested_name: terminal.provider_requested_name.clone().unwrap_or_default(),
            provider_name: terminal.provider_name.clone().unwrap_or_default(),
            provider_protocol: terminal.provider_protocol.clone().unwrap_or_default(),
            provider_model: terminal.provider_model.clone().unwrap_or_default(),
            provider_source: terminal.provider_source.clone().unwrap_or_default(),
            provider_mode: terminal.provider_mode.clone().unwrap_or_default(),
            fallback_reason: terminal.fallback_reason.clone(),
            build_context_observation: terminal.build_context_observation.clone(),
            input_tokens: terminal.input_tokens,
            cache_hit_input_tokens: terminal.cache_hit_input_tokens,
            reasoning_tokens: terminal.reasoning_tokens,
            output_tokens: terminal.output_tokens,
            total_tokens: terminal.total_tokens,
            first_token_latency_ms: terminal.first_token_latency_ms,
            turn_duration_ms: None,
            user_message,
            assistant_message: assistant_message.clone(),
            trace_steps: terminal.trace_steps.clone().unwrap_or_default(),
            trace_timeline: terminal.trace_timeline.clone().unwrap_or_default(),
            tool_activities: terminal.tool_activities.clone().unwrap_or_default(),
            provider_call_records: terminal.provider_call_records.clone().unwrap_or_default(),
            hook_trace_records: terminal.hook_trace_records.clone().unwrap_or_default(),
            session_summary: terminal
                .session_summary
                .clone()
                .unwrap_or_else(|| fallback_session_summary.clone()),
        })
    }

    fn record_terminal_payload(&self, payload: &TurnStreamEvent) {
        let mut terminal = self.terminal.lock().unwrap_or_else(|e| {
            tracing::warn!(target: "control_plane", error = %e, "[pony-agent] recording sink lock poisoned");
            e.into_inner()
        });
        terminal.event_id = payload.event_id.clone();
        terminal.event_type = payload.event_type.clone();
        terminal.event_version = payload.event_version.clone();
        terminal.sequence = payload.sequence;
        terminal.emitted_at_ms = payload.emitted_at_ms;
        terminal.session_id = payload.session_id.clone();
        terminal.turn_id = Some(payload.turn_id.clone());
        terminal.phase = payload.phase.clone();
        terminal.assistant_message = payload.text.clone();
        terminal.provider_requested_name = payload.provider_requested_name.clone();
        terminal.provider_name = payload.provider_name.clone();
        terminal.provider_protocol = payload.provider_protocol.clone();
        terminal.provider_model = payload.provider_model.clone();
        terminal.provider_source = payload.provider_source.clone();
        terminal.provider_mode = payload.provider_mode.clone();
        terminal.fallback_reason = payload.fallback_reason.clone();
        terminal.build_context_observation = payload.build_context_observation.clone();
        terminal.input_tokens = payload.input_tokens;
        terminal.cache_hit_input_tokens = payload.cache_hit_input_tokens;
        terminal.reasoning_tokens = payload.reasoning_tokens;
        terminal.output_tokens = payload.output_tokens;
        terminal.total_tokens = payload.total_tokens;
        terminal.first_token_latency_ms = payload.first_token_latency_ms;
        terminal.trace_steps = payload.trace_steps.clone();
        terminal.trace_timeline = payload.trace_timeline.clone();
        terminal.tool_activities = payload.tool_activities.clone();
        terminal.provider_call_records = payload.provider_call_records.clone();
        terminal.hook_trace_records = payload.hook_trace_records.clone();
        terminal.session_summary = payload.session_summary.clone();
        // PA-171 C1-A2：失败轮的 error 原文（成功/取消轮为 `None`）。
        terminal.error = payload.error.clone();
    }

    /// PA-171 C1-A1：终态快照 `(phase, error)`，供宿主归约为 [`TurnStreamOutcome`]。
    ///
    /// `None` ⇒ 本轮**没有可采终态**（视为 `Unknown`，绝不当成功）。
    pub(crate) fn recorded_terminal_outcome(&self) -> Option<(String, Option<String>)> {
        let terminal = self.terminal.lock().unwrap_or_else(|e| {
            tracing::warn!(target: "control_plane", error = %e, "[pony-agent] recording sink lock poisoned");
            e.into_inner()
        });
        let phase = terminal.phase.clone()?;
        Some((phase, terminal.error.clone()))
    }

    pub(crate) fn terminal_trace_annotation(
        &self,
    ) -> Option<(
        Option<String>,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<u64>,
        Option<u64>,
    )> {
        let terminal = self.terminal.lock().unwrap_or_else(|e| {
            tracing::warn!(target: "control_plane", error = %e, "[pony-agent] recording sink lock poisoned");
            e.into_inner()
        });
        Some((
            terminal.session_id.clone(),
            terminal.turn_id.clone()?,
            terminal.event_id.clone(),
            terminal.event_type.clone(),
            terminal.event_version.clone(),
            terminal.sequence,
            terminal.emitted_at_ms,
        ))
    }
}

impl<'a, S: TurnEventSink> TurnEventSink for RecordingTurnEventSink<'a, S> {
    fn emit(&self, name: &str, payload: TurnStreamEvent) {
        let is_terminal = matches!(
            name,
            "turn:completed" | "turn:failed" | "turn:cancelled" | "turn:suspended"
        );
        if is_terminal {
            // 原子占坑：仅首个终态事件可透传并落盘，杜绝并发双终态与 TOCTOU 竞态。
            if self.terminal_sealed.swap(true, AtomicOrdering::AcqRel) {
                return;
            }
            self.record_terminal_payload(&payload);
            self.inner.emit(name, payload);
        } else {
            if self.terminal_sealed.load(AtomicOrdering::Acquire) {
                return;
            }
            self.inner.emit(name, payload);
        }
    }
}

#[cfg(test)]
mod seal_tests {
    use super::*;
    use std::sync::Mutex;

    struct VecSink(Mutex<Vec<String>>);
    impl TurnEventSink for VecSink {
        fn emit(&self, name: &str, _payload: TurnStreamEvent) {
            self.0.lock().unwrap().push(name.to_string());
        }
    }

    #[test]
    fn recording_sink_seals_post_terminal_delta_and_duplicate_terminal() {
        let inner = VecSink(Mutex::new(Vec::new()));
        let sink = RecordingTurnEventSink::new(&inner);
        let mk = |event_type: &str, kind: &str| -> TurnStreamEvent {
            serde_json::from_value(serde_json::json!({
                "eventType": event_type,
                "turnId": "turn-rec-seal-1",
                "kind": kind
            }))
            .unwrap()
        };
        sink.emit("turn:delta", mk("turn:delta", "delta"));
        sink.emit("turn:cancelled", mk("turn:cancelled", "cancelled"));
        sink.emit("turn:delta", mk("turn:delta", "delta"));
        sink.emit("turn:completed", mk("turn:completed", "completed"));
        assert_eq!(*inner.0.lock().unwrap(), vec!["turn:delta", "turn:cancelled"]);
    }
}
