//! Langfuse 可观测性质量修复验收测试（Batch 1：预览接线、Ask 挂起豁免、LLM 失败态、工具错误脱敏、原生 TTFT）。

use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::MutexGuard;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use pony_agent_core::agent::otel::{self, OtelConfig, ToolSpanInput, DEFAULT_SAMPLING_RATIO};
use pony_agent_core::agent::provider::{
    ProviderClient, ProviderDecision, ProviderMessage, ProviderProtocol, ProviderRequest,
    ProviderResponse, ProviderStreamChunk, ProviderStreamGuard, TokenUsage,
};
use pony_agent_core::agent::tools::{ToolCall, ToolDefinition, ToolResult};
use pony_agent_core::agent::turn_flow::{
    provider_decision, provider_decision_stream_guarded_with_mode, LlmRequestMode,
};

fn gate_lock() -> MutexGuard<'static, ()> {
    crate::env_lock::lock()
}

struct EnvVarGuard {
    key: &'static str,
}

impl EnvVarGuard {
    fn set(key: &'static str, value: &str) -> Self {
        std::env::set_var(key, value);
        Self { key }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        std::env::remove_var(self.key);
    }
}

struct CapturedRequest {
    body: Vec<u8>,
}

fn read_http_request(stream: &mut TcpStream) -> Vec<u8> {
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut header_end: Option<usize> = None;
    let mut expected_len: Option<usize> = None;
    let start = Instant::now();

    while start.elapsed() < Duration::from_millis(800) {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if header_end.is_none() {
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = Some(pos + 4);
                        let headers = String::from_utf8_lossy(&buf[..pos]);
                        for line in headers.lines() {
                            let lower = line.to_ascii_lowercase();
                            if let Some(rest) = lower.strip_prefix("content-length:") {
                                expected_len = rest.trim().parse::<usize>().ok();
                            }
                        }
                    }
                }
                if let Some(end) = header_end {
                    let target = end + expected_len.unwrap_or(0);
                    if buf.len() >= target {
                        break;
                    }
                }
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock || err.kind() == ErrorKind::TimedOut => {
                if let Some(end) = header_end {
                    if expected_len.is_none_or(|len| buf.len() >= end + len) {
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => break,
        }
    }
    buf
}

fn parse_body(raw: &[u8]) -> CapturedRequest {
    let body = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|pos| raw[pos + 4..].to_vec())
        .unwrap_or_default();
    CapturedRequest { body }
}

fn spawn_otlp_sink(budget: Duration) -> (u16, JoinHandle<Vec<CapturedRequest>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("本地 OTLP sink 必须能绑定回环端口");
    listener
        .set_nonblocking(true)
        .expect("本地 OTLP sink 必须为非阻塞监听");
    let port = listener.local_addr().expect("sink local_addr").port();

    let handle = std::thread::spawn(move || {
        let mut captured: Vec<CapturedRequest> = Vec::new();
        let deadline = Instant::now() + budget;
        while Instant::now() < deadline {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
                    let raw = read_http_request(&mut stream);
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-type: application/x-protobuf\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                    );
                    let _ = stream.flush();
                    captured.push(parse_body(&raw));
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
        captured
    });
    (port, handle)
}

fn local_config(port: u16) -> OtelConfig {
    OtelConfig {
        endpoint: format!("http://127.0.0.1:{port}"),
        service_name: "pony-agent-langfuse-quality-test".to_string(),
        sampling_ratio: DEFAULT_SAMPLING_RATIO,
        headers: Vec::new(),
    }
}

enum WireValue {
    Varint(u64),
    Fixed64(f64),
    Fixed32,
    Bytes(Vec<u8>),
}

#[derive(Debug, Clone, PartialEq)]
enum DecodedValue {
    Int(i64),
    Double(f64),
    Str(String),
    ArrayStr(Vec<String>),
    Other,
}

#[derive(Debug)]
struct DecodedSpan {
    name: String,
    attributes: Vec<(String, DecodedValue)>,
    status_code: i64,
    status_message: String,
}

fn read_varint(bytes: &[u8], cursor: &mut usize) -> u64 {
    let mut result: u64 = 0;
    let mut shift: u32 = 0;
    while *cursor < bytes.len() && shift < 64 {
        let byte = bytes[*cursor];
        *cursor += 1;
        result |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            break;
        }
        shift += 7;
    }
    result
}

fn parse_fields(bytes: &[u8]) -> Vec<(u64, WireValue)> {
    let mut fields: Vec<(u64, WireValue)> = Vec::new();
    let mut cursor = 0usize;
    while cursor < bytes.len() {
        let key = read_varint(bytes, &mut cursor);
        let number = key >> 3;
        match key & 0x7 {
            0 => fields.push((number, WireValue::Varint(read_varint(bytes, &mut cursor)))),
            1 => {
                let end = cursor.saturating_add(8).min(bytes.len());
                let val = if end - cursor == 8 {
                    let mut raw = [0u8; 8];
                    raw.copy_from_slice(&bytes[cursor..end]);
                    f64::from_le_bytes(raw)
                } else {
                    0.0
                };
                cursor = end;
                fields.push((number, WireValue::Fixed64(val)));
            }
            2 => {
                let length = read_varint(bytes, &mut cursor) as usize;
                let end = cursor.saturating_add(length).min(bytes.len());
                fields.push((number, WireValue::Bytes(bytes[cursor..end].to_vec())));
                cursor = end;
            }
            5 => {
                cursor += 4;
                fields.push((number, WireValue::Fixed32));
            }
            _ => break,
        }
    }
    fields
}

fn decode_any_value(bytes: &[u8]) -> DecodedValue {
    for (number, value) in parse_fields(bytes) {
        match (number, value) {
            (1, WireValue::Bytes(text)) => {
                return DecodedValue::Str(String::from_utf8_lossy(&text).to_string());
            }
            (3, WireValue::Varint(raw)) => return DecodedValue::Int(raw as i64),
            (4, WireValue::Fixed64(raw)) => return DecodedValue::Double(raw),
            (5, WireValue::Bytes(arr)) => {
                let mut items = Vec::new();
                for (elem_num, elem_val) in parse_fields(&arr) {
                    if elem_num == 1 {
                        if let WireValue::Bytes(elem_bytes) = elem_val {
                            if let DecodedValue::Str(s) = decode_any_value(&elem_bytes) {
                                items.push(s);
                            }
                        }
                    }
                }
                return DecodedValue::ArrayStr(items);
            }
            _ => {}
        }
    }
    DecodedValue::Other
}

fn decode_status(bytes: &[u8]) -> (i64, String) {
    let mut code = 0i64;
    let mut message = String::new();
    for (number, field) in parse_fields(bytes) {
        match (number, field) {
            (2, WireValue::Bytes(payload)) => {
                message = String::from_utf8_lossy(&payload).to_string();
            }
            (3, WireValue::Varint(raw)) => {
                code = raw as i64;
            }
            _ => {}
        }
    }
    (code, message)
}

fn decode_kv(payload: &[u8]) -> (String, DecodedValue) {
    let mut key = String::new();
    let mut val = DecodedValue::Other;
    for (knum, kfield) in parse_fields(payload) {
        let WireValue::Bytes(kpayload) = kfield else {
            continue;
        };
        match knum {
            1 => key = String::from_utf8_lossy(&kpayload).to_string(),
            2 => val = decode_any_value(&kpayload),
            _ => {}
        }
    }
    (key, val)
}

fn decode_span(sp: &[u8]) -> DecodedSpan {
    let mut name = String::new();
    let mut attributes = Vec::new();
    let mut status_code = 0i64;
    let mut status_message = String::new();
    for (num, field) in parse_fields(sp) {
        let WireValue::Bytes(payload) = field else {
            continue;
        };
        match num {
            5 => name = String::from_utf8_lossy(&payload).to_string(),
            9 => attributes.push(decode_kv(&payload)),
            15 => {
                let (c, m) = decode_status(&payload);
                status_code = c;
                status_message = m;
            }
            _ => {}
        }
    }
    DecodedSpan {
        name,
        attributes,
        status_code,
        status_message,
    }
}

fn decode_spans(captured: &[CapturedRequest]) -> Vec<DecodedSpan> {
    let mut spans = Vec::new();
    for req in captured {
        for (num, rs) in parse_fields(&req.body) {
            let WireValue::Bytes(rs) = rs else { continue };
            if num != 1 {
                continue;
            }
            for (num, ss) in parse_fields(&rs) {
                let WireValue::Bytes(ss) = ss else { continue };
                if num != 2 {
                    continue;
                }
                for (num, sp) in parse_fields(&ss) {
                    let WireValue::Bytes(sp) = sp else { continue };
                    if num == 2 {
                        spans.push(decode_span(&sp));
                    }
                }
            }
        }
    }
    spans
}

fn attr_str<'a>(span: &'a DecodedSpan, key: &str) -> Option<&'a str> {
    span.attributes
        .iter()
        .find(|(k, _)| k == key)
        .and_then(|(_, v)| match v {
            DecodedValue::Str(s) => Some(s.as_str()),
            _ => None,
        })
}

fn attr_int(span: &DecodedSpan, key: &str) -> Option<i64> {
    span.attributes
        .iter()
        .find(|(k, _)| k == key)
        .and_then(|(_, v)| match v {
            DecodedValue::Int(n) => Some(*n),
            _ => None,
        })
}

fn attr_double(span: &DecodedSpan, key: &str) -> Option<f64> {
    span.attributes
        .iter()
        .find(|(k, _)| k == key)
        .and_then(|(_, v)| match v {
            DecodedValue::Double(n) => Some(*n),
            _ => None,
        })
}

fn attr_str_array<'a>(span: &'a DecodedSpan, key: &str) -> Option<&'a [String]> {
    span.attributes
        .iter()
        .find(|(k, _)| k == key)
        .and_then(|(_, v)| match v {
            DecodedValue::ArrayStr(items) => Some(items.as_slice()),
            _ => None,
        })
}

struct MockStreamOrErrorProvider {
    fail_with: Option<String>,
}

impl ProviderClient for MockStreamOrErrorProvider {
    fn requested_name(&self) -> &str {
        "mock-provider"
    }
    fn name(&self) -> &str {
        "mock-provider"
    }
    fn model(&self) -> &str {
        "gpt-4o"
    }
    fn protocol_label(&self) -> &'static str {
        "openai-completions"
    }
    fn protocol(&self) -> &ProviderProtocol {
        &ProviderProtocol::OpenAiCompletions
    }
    fn temperature(&self) -> f32 {
        0.0
    }
    fn max_output_tokens(&self) -> u32 {
        64
    }
    fn decide_with_tools(
        &self,
        _request: &ProviderRequest,
        _tools: &[ToolDefinition],
    ) -> Result<ProviderDecision, String> {
        if let Some(err) = &self.fail_with {
            return Err(err.clone());
        }
        Ok(ProviderDecision {
            output_text: "sync answer".to_string(),
            tool_call: None,
            tool_calls: Vec::new(),
            reasoning_content: None,
            reasoning_content_value: None,
            assistant_message: None,
            provider_source: "mock".to_string(),
            provider_mode: "mock".to_string(),
            fallback_reason: None,
            token_usage: Some(TokenUsage {
                input_tokens: Some(12),
                cache_hit_input_tokens: None,
                cache_hit_source: None,
                reasoning_tokens: None,
                output_tokens: Some(8),
                total_tokens: Some(20),
                cache_creation_input_tokens: None,
                origin: Some("provider"),
            }),
            served_model: None,
        })
    }
    fn decide_with_tools_stream<F>(
        &self,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
        on_delta: F,
    ) -> Result<ProviderDecision, String>
    where
        F: FnMut(ProviderStreamChunk),
    {
        self.decide_with_tools_stream_guarded(
            request,
            tools,
            &ProviderStreamGuard::without_cancel(),
            on_delta,
        )
    }
    fn decide_with_tools_stream_guarded<F>(
        &self,
        _request: &ProviderRequest,
        _tools: &[ToolDefinition],
        _guard: &ProviderStreamGuard<'_>,
        mut on_delta: F,
    ) -> Result<ProviderDecision, String>
    where
        F: FnMut(ProviderStreamChunk),
    {
        if let Some(err) = &self.fail_with {
            return Err(err.clone());
        }
        on_delta(ProviderStreamChunk::Text("hello ".to_string()));
        Ok(ProviderDecision {
            output_text: "hello world with sk-test-stream-secret-1234567890".to_string(),
            tool_call: None,
            tool_calls: Vec::new(),
            reasoning_content: None,
            reasoning_content_value: None,
            assistant_message: None,
            provider_source: "mock".to_string(),
            provider_mode: "stream".to_string(),
            fallback_reason: None,
            token_usage: Some(TokenUsage {
                input_tokens: Some(20),
                cache_hit_input_tokens: None,
                cache_hit_source: None,
                reasoning_tokens: None,
                output_tokens: Some(10),
                total_tokens: Some(30),
                cache_creation_input_tokens: None,
                origin: Some("provider"),
            }),
            served_model: None,
        })
    }
    fn continue_with_tool_result(
        &self,
        _request: &ProviderRequest,
        _tools: &[ToolDefinition],
        _accumulated_messages: &mut Vec<serde_json::Value>,
        _assistant_message: Option<&serde_json::Value>,
        _tool_call: &ToolCall,
        _tool_result: &ToolResult,
    ) -> Result<ProviderResponse, String> {
        Err("unused".to_string())
    }
    fn continue_with_tool_result_stream<F>(
        &self,
        _request: &ProviderRequest,
        _tools: &[ToolDefinition],
        _accumulated_messages: &mut Vec<serde_json::Value>,
        _assistant_message: Option<&serde_json::Value>,
        _tool_call: &ToolCall,
        _tool_result: &ToolResult,
        _on_delta: F,
    ) -> Result<ProviderResponse, String>
    where
        F: FnMut(ProviderStreamChunk),
    {
        Err("unused".to_string())
    }
}

fn mock_request(prompt: &str) -> ProviderRequest {
    ProviderRequest {
        model: "gpt-4o".to_string(),
        input: vec![ProviderMessage::user(prompt)],
        images: Vec::new(),
        native_messages: Vec::new(),
        observation: Default::default(),
        temperature: 0.0,
        max_output_tokens: 64,
    }
}

#[test]
fn batch1_turn_and_llm_payload_previews_and_native_ttft_reach_wire() {
    let _guard = gate_lock();
    std::env::remove_var("PONY_AGENT_CAPTURE_LLM_PAYLOADS");
    otel::set_reporting_enabled(false);
    otel::shutdown();

    let (port, sink) = spawn_otlp_sink(Duration::from_millis(1_500));
    otel::init(local_config(port)).expect("init local otel");
    otel::set_reporting_enabled(true);

    let provider = MockStreamOrErrorProvider { fail_with: None };
    let request = mock_request("please inspect /home/dm/secret with Bearer sk-test-TOPSECRET-9999");
    {
        let mut turn = otel::begin_turn_trace("sess-b1-preview", "turn-b1-preview", 0);
        turn.record_input_preview("user asked about /home/dm/secret sk-test-TOPSECRET-9999");
        let decision = provider_decision_stream_guarded_with_mode(
            &provider,
            &request,
            &[],
            &ProviderStreamGuard::without_cancel(),
            |_| {},
            LlmRequestMode::Initial,
        )
        .expect("stream mock should succeed");
        turn.record_output_preview(&decision.output_text);
        turn.set_phase("completed");
    }

    assert!(otel::force_flush(3_000).is_ok());
    otel::shutdown();
    otel::set_reporting_enabled(false);

    let captured = sink.join().expect("sink join");
    let spans = decode_spans(&captured);
    let turn_span = spans
        .iter()
        .find(|s| s.name == "agent.turn")
        .expect("must export agent.turn");
    let llm_span = spans
        .iter()
        .find(|s| s.name == "llm.chat")
        .expect("must export llm.chat");

    for key in [
        "gen_ai.prompt",
        "langfuse.observation.input",
        "langfuse.trace.input",
    ] {
        let val = attr_str(turn_span, key).unwrap_or_else(|| panic!("turn 缺少 {key}"));
        assert!(!val.contains("sk-test-TOPSECRET-9999"), "{key} 必须脱敏");
        assert!(!val.contains("/home/dm"), "{key} 必须脱敏用户路径");
    }
    for key in [
        "gen_ai.completion",
        "langfuse.observation.output",
        "langfuse.trace.output",
    ] {
        let val = attr_str(turn_span, key).unwrap_or_else(|| panic!("turn 缺少 {key}"));
        assert!(!val.contains("sk-test-stream-secret-1234567890"), "{key} 必须脱敏");
        assert!(val.contains("hello world"), "{key} 应保留正文");
    }

    for key in ["gen_ai.prompt", "langfuse.observation.input"] {
        let val = attr_str(llm_span, key).unwrap_or_else(|| panic!("llm 缺少 {key}"));
        assert!(!val.contains("sk-test-TOPSECRET-9999"), "{key} 必须脱敏");
    }
    for key in ["gen_ai.completion", "langfuse.observation.output"] {
        let val = attr_str(llm_span, key).unwrap_or_else(|| panic!("llm 缺少 {key}"));
        assert!(!val.contains("sk-test-stream-secret-1234567890"), "{key} 必须脱敏");
    }

    let cst = attr_str(llm_span, "langfuse.observation.completion_start_time")
        .expect("流式调用必须写出原生 langfuse.observation.completion_start_time");
    assert!(
        cst.ends_with('Z') && cst.contains('T'),
        "completion_start_time 必须是 UTC RFC3339：{cst}"
    );
}

#[test]
fn batch1_llm_payload_capture_opt_out_suppresses_turn_and_llm_wire_keys() {
    let _guard = gate_lock();
    let _env = EnvVarGuard::set("PONY_AGENT_CAPTURE_LLM_PAYLOADS", "0");
    otel::set_reporting_enabled(false);
    otel::shutdown();

    let (port, sink) = spawn_otlp_sink(Duration::from_millis(1_500));
    otel::init(local_config(port)).expect("init local otel");
    otel::set_reporting_enabled(true);

    let provider = MockStreamOrErrorProvider { fail_with: None };
    let request = mock_request("secret user prompt");
    {
        let mut turn = otel::begin_turn_trace("sess-b1-optout", "turn-b1-optout", 0);
        turn.record_input_preview("secret user prompt");
        let decision = provider_decision(&provider, &request, &[]).expect("sync mock ok");
        turn.record_output_preview(&decision.output_text);
        turn.set_phase("completed");
    }

    assert!(otel::force_flush(3_000).is_ok());
    otel::shutdown();
    otel::set_reporting_enabled(false);

    let captured = sink.join().expect("sink join");
    let spans = decode_spans(&captured);
    for span in &spans {
        for forbidden in [
            "gen_ai.prompt",
            "gen_ai.completion",
            "langfuse.observation.input",
            "langfuse.observation.output",
            "langfuse.trace.input",
            "langfuse.trace.output",
        ] {
            assert!(
                attr_str(span, forbidden).is_none(),
                "PONY_AGENT_CAPTURE_LLM_PAYLOADS=0 时 {} 不得输出 {forbidden}",
                span.name
            );
        }
    }
}

#[test]
fn batch1_ask_control_outcome_pending_is_suspended_not_error() {
    let _guard = gate_lock();
    otel::set_reporting_enabled(false);
    otel::shutdown();

    let (port, sink) = spawn_otlp_sink(Duration::from_millis(1_500));
    otel::init(local_config(port)).expect("init local otel");
    otel::set_reporting_enabled(true);

    {
        let mut turn = otel::begin_turn_trace("sess-b1-ask", "turn-b1-ask", 0);
        otel::record_tool_call_span_with_call_id_and_kind(
            ToolSpanInput {
                tool_name: "Ask".to_string(),
                status: "failed".to_string(),
                duration_ms: Some(15),
                error: Some("control_outcome_pending: waiting for user".to_string()),
                args_preview: Some("{\"question\":\"confirm?\"}".to_string()),
                result_preview: Some("{\"error\":{\"code\":\"control_outcome_pending\"}}".to_string()),
            },
            Some("call-ask-1".to_string()),
            Some("control_outcome_pending"),
        );
        turn.set_phase("suspended");
    }

    assert!(otel::force_flush(3_000).is_ok());
    otel::shutdown();
    otel::set_reporting_enabled(false);

    let captured = sink.join().expect("sink join");
    let spans = decode_spans(&captured);
    let tool_span = spans
        .iter()
        .find(|s| s.name == "tool.call")
        .expect("must export tool.call");
    let turn_span = spans
        .iter()
        .find(|s| s.name == "agent.turn")
        .expect("must export agent.turn");

    assert_eq!(attr_str(tool_span, "agent.tool.status"), Some("suspended"));
    assert_ne!(tool_span.status_code, 2, "Ask 挂起不得把 tool.call 置为 ERROR");
    assert!(
        attr_str(tool_span, "agent.tool.error").is_none(),
        "Ask 挂起不得写 agent.tool.error"
    );

    assert_eq!(attr_str(turn_span, "agent.turn.phase"), Some("suspended"));
    assert_ne!(turn_span.status_code, 2, "Ask 挂起不得把 agent.turn 置为 ERROR");
    assert!(attr_str(turn_span, "agent.turn.outcome").is_none());
    assert!(attr_int(turn_span, "agent.turn.tool_failures").is_none());
}

#[test]
fn batch1_llm_provider_error_sets_sanitized_status_and_preserves_duration() {
    let _guard = gate_lock();
    otel::set_reporting_enabled(false);
    otel::shutdown();

    let (port, sink) = spawn_otlp_sink(Duration::from_millis(1_500));
    otel::init(local_config(port)).expect("init local otel");
    otel::set_reporting_enabled(true);

    let provider = MockStreamOrErrorProvider {
        fail_with: Some(
            "upstream 500 with Authorization: Bearer sk-test-llm-secret-987654 at /home/dm/app.log"
                .to_string(),
        ),
    };
    let request = mock_request("hello");
    {
        let mut turn = otel::begin_turn_trace("sess-b1-llm-err", "turn-b1-llm-err", 0);
        let res = provider_decision(&provider, &request, &[]);
        assert!(res.is_err());
        turn.set_phase("failed");
    }

    assert!(otel::force_flush(3_000).is_ok());
    otel::shutdown();
    otel::set_reporting_enabled(false);

    let captured = sink.join().expect("sink join");
    let spans = decode_spans(&captured);
    let llm_span = spans
        .iter()
        .find(|s| s.name == "llm.chat")
        .expect("must export llm.chat");
    let turn_span = spans
        .iter()
        .find(|s| s.name == "agent.turn")
        .expect("must export agent.turn");

    assert_eq!(llm_span.status_code, 2, "LLM 失败必须置 Status::ERROR");
    assert!(
        !llm_span.status_message.contains("sk-test-llm-secret-987654"),
        "LLM 失败状态文案必须脱敏 secret：{}",
        llm_span.status_message
    );
    assert!(
        !llm_span.status_message.contains("/home/dm"),
        "LLM 失败状态文案必须脱敏路径：{}",
        llm_span.status_message
    );
    assert!(
        attr_int(llm_span, "llm.call.duration_ms").is_some(),
        "LLM 失败路径必须仍记录 llm.call.duration_ms"
    );

    assert_eq!(turn_span.status_code, 2);
    assert_eq!(attr_str(turn_span, "agent.turn.outcome"), Some("error"));
    assert_eq!(
        attr_str(turn_span, "agent.turn.failed_reason"),
        Some("llm_failed")
    );
}

#[test]
fn batch1_tool_errors_are_sanitized_in_pending_and_backdate_paths() {
    let _guard = gate_lock();
    otel::set_reporting_enabled(false);
    otel::shutdown();

    let (port, sink) = spawn_otlp_sink(Duration::from_millis(1_500));
    otel::init(local_config(port)).expect("init local otel");
    otel::set_reporting_enabled(true);

    {
        let mut turn = otel::begin_turn_trace("sess-b1-san", "turn-b1-san", 0);
        // 1) pending 路径（begin_tool_call_span -> record_tool_call_span_with_call_id_and_kind）
        let _pending_guard = otel::begin_tool_call_span(Some("call-pending-1"), "subagent", None);
        otel::record_tool_call_span_with_call_id_and_kind(
            ToolSpanInput {
                tool_name: "subagent".to_string(),
                status: "failed".to_string(),
                duration_ms: Some(10),
                error: Some("Bearer sk-test-pending-secret-1111 in /home/dm/repo".to_string()),
                args_preview: None,
                result_preview: None,
            },
            Some("call-pending-1".to_string()),
            Some("handler_error"),
        );

        // 2) backdate 路径
        otel::record_tool_call_span_with_call_id_and_kind(
            ToolSpanInput {
                tool_name: "Run".to_string(),
                status: "failed".to_string(),
                duration_ms: Some(12),
                error: Some("Bearer sk-test-backdate-secret-2222 in /home/dm/repo2".to_string()),
                args_preview: None,
                result_preview: None,
            },
            Some("call-backdate-2".to_string()),
            Some("handler_error"),
        );
        turn.set_phase("completed");
    }

    assert!(otel::force_flush(3_000).is_ok());
    otel::shutdown();
    otel::set_reporting_enabled(false);

    let captured = sink.join().expect("sink join");
    let spans = decode_spans(&captured);
    let tool_spans: Vec<&DecodedSpan> = spans.iter().filter(|s| s.name == "tool.call").collect();
    assert_eq!(tool_spans.len(), 2, "应导出两条 tool.call span");

    for ts in tool_spans {
        assert_eq!(ts.status_code, 2);
        assert!(
            !ts.status_message.contains("sk-test-") && !ts.status_message.contains("/home/dm"),
            "status_message 必须脱敏：{}",
            ts.status_message
        );
        let err_attr = attr_str(ts, "agent.tool.error").expect("必须含 agent.tool.error");
        assert!(
            !err_attr.contains("sk-test-") && !err_attr.contains("/home/dm"),
            "agent.tool.error 必须脱敏：{err_attr}"
        );
    }
}

struct MockAnthropicCacheProvider;

impl ProviderClient for MockAnthropicCacheProvider {
    fn requested_name(&self) -> &str {
        "mock-anthropic"
    }
    fn name(&self) -> &str {
        "mock-anthropic"
    }
    fn model(&self) -> &str {
        "claude-3-5-sonnet-20241022"
    }
    fn protocol_label(&self) -> &'static str {
        "anthropic-messages"
    }
    fn protocol(&self) -> &ProviderProtocol {
        &ProviderProtocol::AnthropicMessages
    }
    fn temperature(&self) -> f32 {
        0.0
    }
    fn max_output_tokens(&self) -> u32 {
        64
    }
    fn decide_with_tools(
        &self,
        _request: &ProviderRequest,
        _tools: &[ToolDefinition],
    ) -> Result<ProviderDecision, String> {
        Ok(ProviderDecision {
            output_text: "cached anthropic answer".to_string(),
            tool_call: None,
            tool_calls: Vec::new(),
            reasoning_content: None,
            reasoning_content_value: None,
            assistant_message: None,
            provider_source: "mock".to_string(),
            provider_mode: "sync".to_string(),
            fallback_reason: None,
            token_usage: Some(TokenUsage {
                input_tokens: Some(100),
                cache_hit_input_tokens: Some(400),
                cache_hit_source: Some("cache_read_input_tokens".to_string()),
                reasoning_tokens: None,
                output_tokens: Some(60),
                total_tokens: Some(610),
                cache_creation_input_tokens: Some(50),
                origin: Some("provider"),
            }),
            served_model: None,
        })
    }
    fn decide_with_tools_stream<F>(
        &self,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
        _on_delta: F,
    ) -> Result<ProviderDecision, String>
    where
        F: FnMut(ProviderStreamChunk),
    {
        self.decide_with_tools(request, tools)
    }
    fn continue_with_tool_result(
        &self,
        _request: &ProviderRequest,
        _tools: &[ToolDefinition],
        _accumulated_messages: &mut Vec<serde_json::Value>,
        _assistant_message: Option<&serde_json::Value>,
        _tool_call: &ToolCall,
        _tool_result: &ToolResult,
    ) -> Result<ProviderResponse, String> {
        Err("unused".to_string())
    }
    fn continue_with_tool_result_stream<F>(
        &self,
        _request: &ProviderRequest,
        _tools: &[ToolDefinition],
        _accumulated_messages: &mut Vec<serde_json::Value>,
        _assistant_message: Option<&serde_json::Value>,
        _tool_call: &ToolCall,
        _tool_result: &ToolResult,
        _on_delta: F,
    ) -> Result<ProviderResponse, String>
    where
        F: FnMut(ProviderStreamChunk),
    {
        Err("unused".to_string())
    }
}

#[test]
fn batch2_anthropic_cache_usage_details_and_normalized_hit_ratio() {
    let _guard = gate_lock();
    otel::set_reporting_enabled(false);
    otel::shutdown();

    let (port, sink) = spawn_otlp_sink(Duration::from_millis(1_500));
    otel::init(local_config(port)).expect("init local otel");
    otel::set_reporting_enabled(true);

    let provider = MockAnthropicCacheProvider;
    let mut request = mock_request("hello claude");
    request.model = "claude-3-5-sonnet-20241022".to_string();
    {
        let mut turn = otel::begin_turn_trace("sess-b2-anth", "turn-b2-anth", 0);
        let _ = provider_decision(&provider, &request, &[]).expect("anthropic mock ok");
        turn.set_phase("completed");
    }

    assert!(otel::force_flush(3_000).is_ok());
    otel::shutdown();
    otel::set_reporting_enabled(false);

    let captured = sink.join().expect("sink join");
    let spans = decode_spans(&captured);
    let llm_span = spans
        .iter()
        .find(|s| s.name == "llm.chat")
        .expect("must export llm.chat");

    assert!(
        attr_int(llm_span, "gen_ai.usage.cache_read.input_tokens").is_none(),
        "PA51-C3-T6：Anthropic 不得写入 gen_ai.usage.cache_read.input_tokens"
    );
    assert_eq!(attr_int(llm_span, "gen_ai.usage.input_tokens"), Some(100));

    let raw_details = attr_str(llm_span, "langfuse.observation.usage_details")
        .expect("必须写入 langfuse.observation.usage_details");
    let parsed: serde_json::Value =
        serde_json::from_str(raw_details).expect("usage_details 必须是合法 JSON");
    assert_eq!(parsed.get("input").and_then(|v| v.as_u64()), Some(100));
    assert_eq!(
        parsed
            .get("cache_read_input_tokens")
            .and_then(|v| v.as_u64()),
        Some(400)
    );
    assert_eq!(
        parsed
            .get("cache_creation_input_tokens")
            .and_then(|v| v.as_u64()),
        Some(50)
    );
    assert_eq!(parsed.get("output").and_then(|v| v.as_u64()), Some(60));
    assert_eq!(parsed.get("total").and_then(|v| v.as_u64()), Some(610));

    let ratio = attr_double(llm_span, "llm.context.cache_hit_ratio")
        .expect("Anthropic 有 cache_read 时必须写出 llm.context.cache_hit_ratio");
    let expected = 400.0_f64 / 550.0_f64;
    assert!(
        (ratio - expected).abs() < 1e-6,
        "cache_hit_ratio 应等于 400/550 ({expected})，实际 {ratio}"
    );
}

#[test]
fn batch3_client_surface_emits_langfuse_trace_tags() {
    let _guard = gate_lock();
    otel::set_reporting_enabled(false);
    otel::shutdown();
    struct SurfaceResetGuard;
    impl Drop for SurfaceResetGuard {
        fn drop(&mut self) {
            otel::set_client_surface("");
        }
    }
    let _surface_guard = SurfaceResetGuard;
    otel::set_client_surface("desktop");

    let (port, sink) = spawn_otlp_sink(Duration::from_millis(1_500));
    otel::init(local_config(port)).expect("init local otel");
    otel::set_reporting_enabled(true);

    {
        let mut turn = otel::begin_turn_trace("sess-b3-tags", "turn-b3-tags", 0);
        turn.set_phase("completed");
    }

    assert!(otel::force_flush(3_000).is_ok());
    otel::shutdown();
    otel::set_reporting_enabled(false);
    otel::set_client_surface("");

    let captured = sink.join().expect("sink join");
    let spans = decode_spans(&captured);
    let turn_span = spans
        .iter()
        .find(|s| s.name == "agent.turn")
        .expect("must export agent.turn");
    assert_eq!(
        attr_str_array(turn_span, "langfuse.trace.tags"),
        Some(&["surface:desktop".to_string()][..])
    );
}
