use pony_agent_core::agent::otel::{begin_turn_trace, TurnTraceGuard};
use pony_agent_core::agent::turn_flow::LlmRequestMode;

#[test]
fn b2_llm_request_mode_title_exports_expected_wire_value() {
    assert_eq!(LlmRequestMode::Title.as_str(), "title");
}

#[test]
fn m1_turn_trace_guard_set_failed_reason_is_publicly_callable() {
    let mut guard: TurnTraceGuard = begin_turn_trace("sess-core-m1", "turn-core-m1", 0);
    guard.set_failed_reason("timeout while streaming: Bearer sk_test_123");
    drop(guard);
}
