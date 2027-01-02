use pony_agent_core::agent::headless::{
    ResultEnvelope, TurnStatus, UsageSummary, RESULT_ENVELOPE_SCHEMA,
};
use pony_agent_core::agent::otel::{
    record_host_timeout, sanitize_degraded_reason, ATTR_AGENT_TURN_FALLBACK_REASON,
};

fn sample_envelope(status: TurnStatus, degraded_reason: Option<String>) -> ResultEnvelope {
    ResultEnvelope {
        schema: RESULT_ENVELOPE_SCHEMA.to_string(),
        session_id: "sess-spec2".to_string(),
        turn_id: "turn-spec2".to_string(),
        status,
        exit_code: 0,
        final_text: "ok".to_string(),
        usage: UsageSummary {
            input_tokens: 1,
            output_tokens: 2,
            cache_hit_input_tokens: None,
        },
        tool_calls: Vec::new(),
        duration_ms: 10,
        failure_reason: None,
        harness_mode: None,
        degraded_reason,
    }
}

#[test]
fn spec2_cli_reexport_and_wire_surface_contract() {
    assert_eq!(
        ATTR_AGENT_TURN_FALLBACK_REASON,
        "agent.turn.fallback_reason"
    );
    assert!(!record_host_timeout("nonexistent-turn", "sess"));
    assert_eq!(sanitize_degraded_reason("turn_failed_no_fallback"), None);
    let sanitized = sanitize_degraded_reason("provider_followup_failed: Bearer sk_test_secret999")
        .expect("sanitized degraded_reason");
    assert!(sanitized.contains("[REDACTED_SECRET]"), "got: {sanitized}");
    assert!(!sanitized.contains("sk_test_secret999"), "got: {sanitized}");

    let none_json = serde_json::to_value(sample_envelope(TurnStatus::Completed, None))
        .expect("serialize ResultEnvelope with None");
    assert!(!none_json
        .as_object()
        .expect("object")
        .contains_key("degraded_reason"));

    let some_json = serde_json::to_value(sample_envelope(
        TurnStatus::Completed,
        Some("provider_followup_failed: upstream 503".to_string()),
    ))
    .expect("serialize ResultEnvelope with Some");
    assert_eq!(
        some_json.get("degraded_reason").and_then(|v| v.as_str()),
        Some("provider_followup_failed: upstream 503")
    );
}
