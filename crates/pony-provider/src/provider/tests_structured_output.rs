use super::{execute_structured_output, StructuredOutputTransport};
use crate::provider::json_schema_validator::validate_against_schema;
use crate::provider::structured_output_wire::{
    apply_structured_output_anthropic, apply_structured_output_openai_completions,
    apply_structured_output_openai_responses,
};
use pony_protocol::provider_types::{
    ProviderDecision, ProviderMessage, ProviderProtocol, ProviderRequest,
    ProviderRequestObservation,
};
use pony_protocol::structured_output::{
    StructuredOutputError, StructuredOutputMode, StructuredOutputSpec,
    STRUCTURED_OUTPUT_TOOL_NAME,
};
use pony_protocol::tool_contract::{ToolCall, ToolDefinition};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::Mutex;

struct MockTransport {
    id: String,
    model: String,
    protocol: ProviderProtocol,
    responses: Mutex<VecDeque<Result<ProviderDecision, String>>>,
    captured_inputs: Mutex<Vec<Vec<ProviderMessage>>>,
}

impl MockTransport {
    fn new(
        id: &str,
        model: &str,
        protocol: ProviderProtocol,
        responses: Vec<Result<ProviderDecision, String>>,
    ) -> Self {
        Self {
            id: id.to_string(),
            model: model.to_string(),
            protocol,
            responses: Mutex::new(responses.into()),
            captured_inputs: Mutex::new(Vec::new()),
        }
    }
}

impl StructuredOutputTransport for MockTransport {
    fn provider_id(&self) -> &str {
        &self.id
    }

    fn model_id(&self) -> &str {
        &self.model
    }

    fn protocol(&self) -> ProviderProtocol {
        self.protocol.clone()
    }

    fn call_with_tools(
        &self,
        request: &ProviderRequest,
        _tools: &[ToolDefinition],
    ) -> Result<ProviderDecision, String> {
        self.captured_inputs
            .lock()
            .unwrap()
            .push(request.input.clone());
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err("no mock response queued".to_string()))
    }
}

fn base_request() -> ProviderRequest {
    ProviderRequest {
        model: "primary-model".to_string(),
        input: vec![ProviderMessage::user("extract resume summary")],
        images: Vec::new(),
        native_messages: Vec::new(),
        observation: ProviderRequestObservation::default(),
        temperature: 0.0,
        max_output_tokens: 1024,
    }
}

fn sample_spec() -> StructuredOutputSpec {
    StructuredOutputSpec::new(
        "resume_summary",
        json!({
            "type": "object",
            "required": ["name", "years"],
            "additionalProperties": false,
            "properties": {
                "name": { "type": "string", "minLength": 2 },
                "years": { "type": "integer", "minimum": 0, "maximum": 50 }
            }
        }),
    )
}

fn decision_with_tool_args(args: Value) -> ProviderDecision {
    let tc = ToolCall {
        call_id: Some("call_1".to_string()),
        name: STRUCTURED_OUTPUT_TOOL_NAME.to_string(),
        arguments: args,
        plan: None,
    };
    ProviderDecision {
        output_text: String::new(),
        tool_call: Some(tc.clone()),
        tool_calls: vec![tc],
        reasoning_content: None,
        reasoning_content_value: None,
        assistant_message: None,
        provider_source: "mock".to_string(),
        provider_mode: "mock".to_string(),
        fallback_reason: None,
        token_usage: None,
        served_model: None,
    }
}

#[test]
fn function_calling_succeeds_first_try() {
    let provider = MockTransport::new(
        "primary",
        "deepseek-v4-flash",
        ProviderProtocol::OpenAiCompletions,
        vec![Ok(decision_with_tool_args(json!({"name": "Alice", "years": 5})))],
    );
    let outcome =
        execute_structured_output(&[&provider], &base_request(), &sample_spec()).unwrap();
    assert_eq!(outcome.attempts, 1);
    assert!(!outcome.repaired);
    assert_eq!(outcome.mode_used, StructuredOutputMode::FunctionCalling);
    assert_eq!(outcome.value, json!({"name": "Alice", "years": 5}));
}

#[test]
fn missing_required_field_repairs_once_then_succeeds() {
    let provider = MockTransport::new(
        "primary",
        "deepseek-v4-flash",
        ProviderProtocol::OpenAiCompletions,
        vec![
            Ok(decision_with_tool_args(json!({"name": "Alice"}))),
            Ok(decision_with_tool_args(json!({"name": "Alice", "years": 4}))),
        ],
    );
    let outcome =
        execute_structured_output(&[&provider], &base_request(), &sample_spec()).unwrap();
    assert_eq!(outcome.attempts, 2);
    assert!(outcome.repaired);
    let captured = provider.captured_inputs.lock().unwrap();
    assert_eq!(captured.len(), 2);
    let repair_msg = &captured[1].last().unwrap().content;
    assert!(repair_msg.contains("$.years"));
    assert!(repair_msg.contains("required"));
}

#[test]
fn malformed_json_in_raw_assistant_message_triggers_repair() {
    let broken_tc = ToolCall {
        call_id: Some("call_1".to_string()),
        name: STRUCTURED_OUTPUT_TOOL_NAME.to_string(),
        arguments: json!({}),
        plan: None,
    };
    let broken = ProviderDecision {
        output_text: String::new(),
        tool_call: Some(broken_tc.clone()),
        tool_calls: vec![broken_tc],
        reasoning_content: None,
        reasoning_content_value: None,
        assistant_message: Some(json!({
            "role": "assistant",
            "tool_calls": [{
                "id": "call_1",
                "type": "function",
                "function": {
                    "name": STRUCTURED_OUTPUT_TOOL_NAME,
                    "arguments": "{\"name\": \"Alice\", broken"
                }
            }]
        })),
        provider_source: "mock".to_string(),
        provider_mode: "mock".to_string(),
        fallback_reason: None,
        token_usage: None,
        served_model: None,
    };
    let provider = MockTransport::new(
        "primary",
        "deepseek-v4-flash",
        ProviderProtocol::OpenAiCompletions,
        vec![
            Ok(broken),
            Ok(decision_with_tool_args(json!({"name": "Alice", "years": 6}))),
        ],
    );
    let outcome =
        execute_structured_output(&[&provider], &base_request(), &sample_spec()).unwrap();
    assert_eq!(outcome.attempts, 2);
    assert!(outcome.repaired);
    let captured = provider.captured_inputs.lock().unwrap();
    assert!(captured[1]
        .last()
        .unwrap()
        .content
        .contains("JSON parse failed"));
}

#[test]
fn validation_exhausted_failovers_to_backup_model() {
    let primary = MockTransport::new(
        "primary",
        "deepseek-v4-flash",
        ProviderProtocol::OpenAiCompletions,
        vec![
            Ok(decision_with_tool_args(json!({"name": "A"}))),
            Ok(decision_with_tool_args(json!({"name": "B"}))),
        ],
    );
    let backup = MockTransport::new(
        "backup",
        "qwen3.7-plus",
        ProviderProtocol::OpenAiCompletions,
        vec![Ok(decision_with_tool_args(json!({"name": "Bob", "years": 7})))],
    );
    let outcome = execute_structured_output(&[&primary, &backup], &base_request(), &sample_spec())
        .unwrap();
    assert_eq!(outcome.provider_id, "backup");
    assert_eq!(outcome.model_id, "qwen3.7-plus");
    assert_eq!(outcome.attempts, 3);
    assert!(!outcome.repaired);
}

#[test]
fn upstream_error_skips_repair_and_failovers_immediately() {
    let primary = MockTransport::new(
        "primary",
        "deepseek-v4-flash",
        ProviderProtocol::OpenAiCompletions,
        vec![Err("HTTP 503 service unavailable".to_string())],
    );
    let backup = MockTransport::new(
        "backup",
        "qwen3.7-plus",
        ProviderProtocol::OpenAiCompletions,
        vec![Ok(decision_with_tool_args(json!({"name": "Carol", "years": 3})))],
    );
    let outcome = execute_structured_output(&[&primary, &backup], &base_request(), &sample_spec())
        .unwrap();
    assert_eq!(outcome.provider_id, "backup");
    assert_eq!(outcome.attempts, 2);
    assert_eq!(primary.captured_inputs.lock().unwrap().len(), 1);
}

#[test]
fn all_providers_exhausted_returns_structured_error() {
    let p1 = MockTransport::new(
        "primary",
        "m1",
        ProviderProtocol::OpenAiCompletions,
        vec![Err("timeout".to_string())],
    );
    let p2 = MockTransport::new(
        "backup",
        "m2",
        ProviderProtocol::OpenAiCompletions,
        vec![
            Ok(decision_with_tool_args(json!({"name": "X"}))),
            Ok(decision_with_tool_args(json!({"name": "Y"}))),
        ],
    );
    let err = execute_structured_output(&[&p1, &p2], &base_request(), &sample_spec()).unwrap_err();
    match err {
        StructuredOutputError::AllAttemptsExhausted {
            attempts,
            attempted_providers,
            ..
        } => {
            assert_eq!(attempts, 3);
            assert_eq!(attempted_providers, vec!["primary/m1", "backup/m2"]);
        }
        other => panic!("expected AllAttemptsExhausted, got {other:?}"),
    }
}

#[test]
fn json_schema_wire_snapshots_and_forced_tool_choice_three_protocols() {
    let fc_spec = sample_spec();
    let js_spec = sample_spec().with_mode(StructuredOutputMode::JsonSchema);

    let oai_fc = apply_structured_output_openai_completions(
        json!({"model": "m", "tools": [], "tool_choice": "auto"}),
        &fc_spec,
    );
    assert_eq!(
        oai_fc["tool_choice"],
        json!({"type": "function", "function": {"name": STRUCTURED_OUTPUT_TOOL_NAME}})
    );

    let oai_js = apply_structured_output_openai_completions(
        json!({"model": "m", "tools": [], "tool_choice": "auto"}),
        &js_spec,
    );
    assert!(oai_js.get("tools").is_none());
    assert!(oai_js.get("tool_choice").is_none());
    assert_eq!(oai_js["response_format"]["type"], "json_schema");
    assert_eq!(
        oai_js["response_format"]["json_schema"]["name"],
        "resume_summary"
    );

    let resp_fc = apply_structured_output_openai_responses(json!({"model": "m"}), &fc_spec);
    assert_eq!(
        resp_fc["tool_choice"],
        json!({"type": "function", "name": STRUCTURED_OUTPUT_TOOL_NAME})
    );

    let resp_js = apply_structured_output_openai_responses(
        json!({"model": "m", "tools": [], "tool_choice": "auto"}),
        &js_spec,
    );
    assert_eq!(resp_js["text"]["format"]["type"], "json_schema");
    assert_eq!(resp_js["text"]["format"]["name"], "resume_summary");

    let anth_fc = apply_structured_output_anthropic(
        json!({"model": "claude", "thinking": {"type": "enabled"}}),
        &fc_spec,
    );
    assert!(anth_fc.get("thinking").is_none());
    assert_eq!(
        anth_fc["tool_choice"],
        json!({
            "type": "tool",
            "name": STRUCTURED_OUTPUT_TOOL_NAME,
            "disable_parallel_tool_use": true
        })
    );
}

#[test]
fn anthropic_json_schema_returns_unsupported_mode() {
    let provider = MockTransport::new(
        "anthropic",
        "claude-sonnet",
        ProviderProtocol::AnthropicMessages,
        vec![],
    );
    let err = execute_structured_output(
        &[&provider],
        &base_request(),
        &sample_spec().with_mode(StructuredOutputMode::JsonSchema),
    )
    .unwrap_err();
    assert!(matches!(err, StructuredOutputError::UnsupportedMode { .. }));
}

#[test]
fn schema_validator_core_keywords_and_paths() {
    let schema = json!({
        "type": "object",
        "required": ["role", "scores"],
        "additionalProperties": false,
        "properties": {
            "role": { "enum": ["engineer", "manager"] },
            "scores": {
                "type": "array",
                "items": { "type": "integer", "minimum": 0, "maximum": 100 }
            },
            "choice": {
                "oneOf": [
                    { "type": "string", "minLength": 2, "maxLength": 4 },
                    { "type": "integer" }
                ]
            }
        }
    });

    let valid = json!({"role": "engineer", "scores": [10, 95], "choice": "ok"});
    assert!(validate_against_schema(&valid, &schema).is_empty());

    let invalid = json!({
        "role": "intern",
        "scores": [10, 120, 3.5],
        "choice": "too_long",
        "extra": true
    });
    let violations = validate_against_schema(&invalid, &schema);
    assert!(violations
        .iter()
        .any(|v| v.path == "$.role" && v.keyword == "enum"));
    assert!(violations
        .iter()
        .any(|v| v.path == "$.scores[1]" && v.keyword == "maximum"));
    assert!(violations
        .iter()
        .any(|v| v.path == "$.scores[2]" && v.keyword == "type"));
    assert!(violations
        .iter()
        .any(|v| v.path == "$.choice" && v.keyword == "oneOf"));
    assert!(violations
        .iter()
        .any(|v| v.path == "$.extra" && v.keyword == "additionalProperties"));
}

fn decision_with_text(text: &str) -> ProviderDecision {
    ProviderDecision {
        output_text: text.to_string(),
        tool_call: None,
        tool_calls: Vec::new(),
        reasoning_content: None,
        reasoning_content_value: None,
        assistant_message: None,
        provider_source: "mock".to_string(),
        provider_mode: "mock".to_string(),
        fallback_reason: None,
        token_usage: None,
        served_model: None,
    }
}

#[test]
fn json_schema_mode_end_to_end_strips_fence_and_repairs_text() {
    let mut spec = sample_spec();
    spec.mode = StructuredOutputMode::JsonSchema;

    let provider = MockTransport::new(
        "openai-primary",
        "gpt-5.4",
        ProviderProtocol::OpenAiCompletions,
        vec![
            Ok(decision_with_text("```json \n{\"name\": \"Alice\"}\n```")),
            Ok(decision_with_text("```json\n{\"name\": \"Alice\", \"years\": 7}\n```")),
        ],
    );

    let outcome = execute_structured_output(&[&provider], &base_request(), &spec)
        .expect("JsonSchema mode should repair and succeed");
    assert_eq!(outcome.mode_used, StructuredOutputMode::JsonSchema);
    assert_eq!(outcome.attempts, 2);
    assert!(outcome.repaired);
    assert_eq!(outcome.value, json!({"name": "Alice", "years": 7}));
}

#[test]
fn schema_validator_bounds_exponential_any_of_combinator_dos() {
    let mut schema = json!({ "type": "integer" });
    for _ in 0..14 {
        schema = json!({ "anyOf": [schema.clone(), schema] });
    }
    let violations = validate_against_schema(&json!("not-an-integer"), &schema);
    assert!(!violations.is_empty());
    assert!(
        violations.iter().any(|v| v.keyword == "maxSteps"),
        "expected step budget or anyOf violation, got: {violations:?}"
    );
}
