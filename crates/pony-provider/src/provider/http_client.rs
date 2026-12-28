use super::{
    normalize_token_usage, ProviderStreamGuard, USAGE_ORIGIN_PROVIDER,
};
use crate::runtime_helper::block_on;
use futures_util::StreamExt;
use pony_protocol::provider_types::{AnthropicStreamMessage, ProviderStreamChunk, TokenUsage};
use pony_protocol::tool_contract::ToolCall;
use reqwest::Client;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::error::Error;
use std::time::{Duration, Instant};

pub(super) const MAX_REQUEST_BODY_BYTES: u64 = 128 * 1024 * 1024;

/// 请求体软告警阈值（32 MiB）：只落结构化 warn，不拦截。
///
/// 取值依据：1M 窗口满水位文本请求体在数 MB~十余 MB 量级，32 MiB 之上才值得复盘。
pub(super) const REQUEST_BODY_WARN_BYTES: u64 = 32 * 1024 * 1024;

/// 请求体是否含多模态图像块（只用于日志字段，**不参与上限选择**）。
///
/// 判据只用结构特征（`type` 取值 / `data:image/` 前缀），不做内容嗅探：本函数在 HTTP
/// 出口热路径上，必须 O(n) 且无分配放大。
pub(super) fn request_body_has_images(body: &Value) -> bool {
    fn has_image_block(value: &Value) -> bool {
        match value {
            Value::Array(items) => items.iter().any(has_image_block),
            Value::Object(map) => {
                if let Some(kind) = map.get("type").and_then(Value::as_str) {
                    if matches!(kind, "image" | "image_url" | "input_image") {
                        return true;
                    }
                }
                if let Some(url) = map.get("url").and_then(Value::as_str) {
                    if url.starts_with("data:image/") {
                        return true;
                    }
                }
                map.values().any(has_image_block)
            }
            Value::String(text) => text.starts_with("data:image/"),
            _ => false,
        }
    }
    has_image_block(body)
}

/// 序列化请求体并做**字节闸门**（0 HTTP Fail-Closed）。
///
/// 返回 `Ok(bytes)` = 放行（可直接 `.body(bytes)` 发出，与 `.json(body)` 逐字节等价）；
/// 返回 `Err(message)` = 超硬上限，**一个网络包都不发**。
///
/// 超限动作的取舍（评审结论，已落 ADR）：
/// - 错误文本含 `payload too large` ⇒ 经既有 `UPSTREAM_CONTEXT_OVERFLOW_HINTS` 自动归为
///   `ErrorCode::UpstreamContextOverflow` → `FailureKind::RequiresRequestMutation`
///   （`is_retryable() == false`）⇒ **0 次重试**，不会把同一超大包重放成边缘防刷风暴；
/// - **不在 HTTP 出口静默裁剪**：HTTP 层已脱离会话语义，硬剪会破坏 prompt cache 前缀、
///   破坏 `tool_call`/`tool_result` 闭合（Anthropic 400）或误删 `reasoning_content`
///   （DeepSeek 400）。要自动救回应由上层捕获 `UpstreamContextOverflow` 后跑一轮受控压缩。
pub(super) fn serialize_request_body_with_size_gate(body: &Value) -> Result<Vec<u8>, String> {
    serialize_request_body_with_size_gate_limit(body, MAX_REQUEST_BODY_BYTES)
}

/// 闸门本体（上限可注入）：生产恒用 [`MAX_REQUEST_BODY_BYTES`]，单测用小上限验证拦截路径
/// 而不必真的造 128 MiB 请求体（避免测试用 129 MB 内存换取一次断言）。
pub(super) fn serialize_request_body_with_size_gate_limit(body: &Value, limit: u64) -> Result<Vec<u8>, String> {
    let bytes = serde_json::to_vec(body).map_err(|error| {
        format!(
            "serialize provider request body failed; payload too large? error={error}"
        )
    })?;
    // `u64::try_from(usize)` 在 64 位平台恒成功；不用 `as` 以守住 clippy 的
    // `as_conversions` 棘轮（该表禁止新增裸转换）。
    let body_bytes = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    let has_images = request_body_has_images(body);
    if body_bytes > limit {
        pony_observability::otel::log::log_json_with_fields(
            "warn",
            "provider_request_body_too_large",
            None,
            &[
                ("request_body_bytes", serde_json::json!(body_bytes)),
                ("limit_bytes", serde_json::json!(limit)),
                ("has_images", serde_json::json!(has_images)),
            ],
        );
        return Err(format!(
            "provider request body too large; payload too large: request_body_bytes={body_bytes} \
             limit_bytes={limit} has_images={has_images}; 本次未发起请求"
        ));
    }
    if body_bytes > REQUEST_BODY_WARN_BYTES {
        pony_observability::otel::log::log_json_with_fields(
            "warn",
            "provider_request_body_large",
            None,
            &[
                ("request_body_bytes", serde_json::json!(body_bytes)),
                ("warn_bytes", serde_json::json!(REQUEST_BODY_WARN_BYTES)),
                ("has_images", serde_json::json!(has_images)),
            ],
        );
    }
    Ok(bytes)
}
/// 注册表条目容量硬上限（C3-P4）：过期即淘汰，超限按最早到期淘汰。
/// wave-36：回环地址旁路代理。环境代理（HTTP_PROXY/HTTPS_PROXY/ALL_PROXY）会把
/// 对 127.0.0.1/::1/localhost 的请求劫持到代理网关，本地 provider（假服务、Ollama 等）
/// 全部被打穿。判定为纯函数以便单测：不走网络、只看 URL host。
pub fn should_bypass_proxy(base_url: &str) -> bool {
    match url::Url::parse(base_url) {
        Ok(parsed) => match parsed.host_str() {
            Some(host) => {
                let lower = host.to_ascii_lowercase();
                let host = lower.trim_start_matches('[').trim_end_matches(']');
                matches!(host, "127.0.0.1" | "::1" | "localhost" | "::ffff:127.0.0.1")
            }
            None => false,
        },
        Err(_) => false,
    }
}

/// P0-1：同步请求的建连预算上限（毫秒），与流式路径同口径。
pub(super) const SYNC_CONNECT_TIMEOUT_MS: u64 = 15_000;

/// 同步请求的 HTTP 客户端（**与 [`build_streaming_http_client`] 同口径**）。
///
/// 缺陷（实测 pa_01a1e908 / pa_01a1e928）：旧实现用 `.timeout(idle_timeout)`——那是
/// 「整个请求含读完响应体」的**总时限**，与流式路径（15s 建连 + 180s 读空闲）两套口径。
/// 上游一慢，同步 followup 必被总时限砍掉；每次 attempt 都吃满时限 ⇒ 把跨 attempt
/// 聚合预算吃光，末次 attempt 只剩 6.4s/0ms（`no request sent` 的自伤终态）。
///
/// 现在只用两类预算：
/// - `connect_timeout`：建连预算（`min(idle_timeout, 15s)`），连不上立刻失败；
/// - `read_timeout`：**单次读空闲**预算——只要还有字节持续到达就不会被累计时长杀掉。
///
/// 墙钟护栏仍在：跨 attempt 聚合 deadline（`aggregate_sync_call_budget_ms`）由
/// `effective_attempt_timeout_ms` 逐 attempt 收紧，本函数不承担总时限语义。
pub(super) fn build_http_client(idle_timeout: Duration, endpoint: &str) -> Result<Client, String> {
    let connect_timeout = idle_timeout.min(Duration::from_millis(SYNC_CONNECT_TIMEOUT_MS));
    let builder = Client::builder()
        .connect_timeout(connect_timeout)
        .read_timeout(idle_timeout)
        .http1_only()
        .pool_max_idle_per_host(0);
    client_for_endpoint(builder, endpoint)
}

/// wave-36：按 endpoint host 决定是否禁用代理（回环直连）。
/// reqwest 默认继承环境代理；对回环地址调用 no_proxy() 强制直连，
/// 外部域名不调用 → 代理行为保持不变。
pub(super) fn client_for_endpoint(builder: reqwest::ClientBuilder, endpoint: &str) -> Result<Client, String> {
    let builder = if should_bypass_proxy(endpoint) {
        builder.no_proxy()
    } else {
        builder
    };
    builder.build().map_err(|error| format!("创建 HTTP client 失败：{error}"))
}

/// 流式请求的 HTTP 客户端。
///
/// F7：这里**不设总 deadline**。旧实现把 `.timeout()` 设成 180s，那是"整个请求（含读完响应体）"
/// 的总时限 —— 长推理流（reasoning 静默 + 长输出）一旦超过 180s 就会被整体截断，表现为流在
/// 中途断掉而不是超时报错。改为两类预算：
/// - `connect_timeout`：建连预算（15s），连不上立刻失败；
/// - `read_timeout`：**单次读空闲**预算（180s）。只要还有数据持续到达就不会被累计时长杀掉，
///   真正卡死（180s 无任何字节）的连接仍然失败。
///
/// `pool_max_idle_per_host(0)`：provider 端每请求新建连接是刻意的隔离策略（沿用既有行为），
/// 避免复用空闲连接把上一次被取消/半途中断的流状态带进新请求；它只是连接池策略，
/// 不承担任何超时语义。
pub(super) fn build_streaming_http_client(
    connect_timeout: Duration,
    read_timeout: Duration,
    endpoint: &str,
) -> Result<Client, String> {
    let builder = Client::builder()
        .connect_timeout(connect_timeout)
        .read_timeout(read_timeout)
        .http1_only()
        .pool_max_idle_per_host(0);
    client_for_endpoint(builder, endpoint)
}

pub(super) fn format_request_error(prefix: &str, error: &reqwest::Error, elapsed: Duration) -> String {
    // Stage3 P1：加 endpoint/elapsed 证据；type=timeout/connect 等 flags 与分类映射不变
    //（classify 仍走 retry 码表子串桥，本函数只做证据增强）。
    let mut flags = Vec::new();
    if error.is_timeout() {
        flags.push("timeout");
    }
    if error.is_connect() {
        flags.push("connect");
    }
    if error.is_request() {
        flags.push("request");
    }
    if error.is_body() {
        flags.push("body");
    }
    if error.is_decode() {
        flags.push("decode");
    }
    if error.is_status() {
        flags.push("status");
    }

    let error_type = if flags.is_empty() {
        "unknown".to_string()
    } else {
        flags.join("+")
    };

    let mut details = vec![
        format!("type={error_type}"),
        format!("elapsed={}ms", elapsed.as_millis()),
    ];

    if let Some(url) = error.url() {
        details.push(format!("url={url}"));
    }

    if let Some(source) = error.source() {
        details.push(format!("source={source}"));
    }

    format!("{}：{}；{}", prefix, error, details.join("；"))
}

#[derive(Default)]
struct AnthropicSseAccumulator {
    output_text: String,
    reasoning_content: String,
    reasoning_signature: Option<String>,
    token_usage: Option<TokenUsage>,
    tool_call: Option<ToolCall>,
    partial_tool_calls: BTreeMap<usize, (String, String, String)>,
    content_block_types: BTreeMap<usize, String>,
    saw_events: bool,
    first_chunk_emitted: bool,
}

fn handle_anthropic_sse_event<F>(
    acc: &mut AnthropicSseAccumulator,
    event_type: &str,
    data: &str,
    on_delta: &mut F,
) -> Result<(), String>
where
    F: FnMut(ProviderStreamChunk),
{
    if !acc.first_chunk_emitted {
        acc.first_chunk_emitted = true;
        on_delta(ProviderStreamChunk::StreamStart);
    }
    match event_type {
        "content_block_start" => {
            acc.saw_events = true;
            let value: Value = serde_json::from_str(data)
                .map_err(|e| format!("解析 Anthropic SSE content_block_start data 失败: {e}"))?;
            let index = usize::try_from(value.get("index").and_then(Value::as_u64).unwrap_or(0))
                .unwrap_or(usize::MAX);
            let block_type = value
                .get("content_block")
                .and_then(|b| b.get("type"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            acc.content_block_types.insert(index, block_type.clone());
            if block_type == "tool_use" {
                let block = value
                    .get("content_block")
                    .expect("tool_use block_type implies content_block exists");
                let name = block.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                let id = block.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                acc.partial_tool_calls.insert(index, (name, id, String::new()));
            }
        }
        "content_block_delta" => {
            acc.saw_events = true;
            let value: Value = serde_json::from_str(data)
                .map_err(|e| format!("解析 Anthropic SSE content_block_delta data 失败: {e}"))?;
            let index = usize::try_from(value.get("index").and_then(Value::as_u64).unwrap_or(0))
                .unwrap_or(usize::MAX);
            let Some(delta) = value.get("delta") else {
                return Ok(());
            };
            match delta.get("type").and_then(Value::as_str).unwrap_or("") {
                "text_delta" => {
                    if let Some(text) = delta.get("text").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                        acc.output_text.push_str(text);
                        on_delta(ProviderStreamChunk::Text(text.to_string()));
                    }
                }
                "thinking_delta" => {
                    if let Some(thinking) = delta.get("thinking").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                        acc.reasoning_content.push_str(thinking);
                        on_delta(ProviderStreamChunk::Reasoning(thinking.to_string()));
                    }
                    if let Some(signature) = delta.get("signature").and_then(Value::as_str) {
                        acc.reasoning_signature = Some(signature.to_string());
                    }
                }
                "input_json_delta" => {
                    if let Some(partial) = delta.get("partial_json").and_then(Value::as_str) {
                        acc.partial_tool_calls
                            .entry(index)
                            .and_modify(|(_, _, input)| input.push_str(partial));
                    }
                }
                _ => {}
            }
        }
        "content_block_stop" => {
            acc.saw_events = true;
            let value: Value = serde_json::from_str(data)
                .map_err(|e| format!("解析 Anthropic SSE content_block_stop data 失败: {e}"))?;
            let index = usize::try_from(value.get("index").and_then(Value::as_u64).unwrap_or(0))
                .unwrap_or(usize::MAX);
            if acc.content_block_types.get(&index).map(String::as_str) == Some("tool_use") {
                if let Some((name, id, raw_input)) = acc.partial_tool_calls.remove(&index) {
                    if acc.tool_call.is_some() {
                        return Err("Anthropic 返回了多个工具调用，但当前运行时仅支持单工具调用。".to_string());
                    }
                    let parsed: Value = serde_json::from_str(&raw_input).unwrap_or(Value::Null);
                    let arguments = if parsed.is_null() { json!({}) } else { parsed };
                    acc.tool_call = Some(ToolCall {
                        call_id: Some(id),
                        name,
                        arguments,
                        plan: None,
                    });
                }
            }
        }
        "message_start" | "message_stop" => {
            acc.saw_events = true;
        }
        "message_delta" => {
            acc.saw_events = true;
            let value: Value = serde_json::from_str(data)
                .map_err(|e| format!("解析 Anthropic SSE message_delta data 失败: {e}"))?;
            if let Some(usage) = value.get("usage") {
                acc.token_usage = Some(normalize_token_usage(TokenUsage {
                    input_tokens: usage.get("input_tokens").and_then(Value::as_u64),
                    cache_hit_input_tokens: None,
                    cache_hit_source: None,
                    reasoning_tokens: None,
                    output_tokens: usage.get("output_tokens").and_then(Value::as_u64),
                    total_tokens: usage.get("total_tokens").and_then(Value::as_u64),
                    // wave-54 C4：anthropic `input` 不含 cache_read / cache_creation，
                    // 两者仅用于 context_input 归一（不并入 cache_read 上报）。
                    cache_creation_input_tokens: usage
                        .get("cache_creation_input_tokens")
                        .and_then(Value::as_u64),
                    // wave-54 C3：上游 usage 真值。
                    origin: Some(USAGE_ORIGIN_PROVIDER),
                }));
            }
        }
        "error" => {
            acc.saw_events = true;
            let err_msg = serde_json::from_str::<Value>(data)
                .ok()
                .and_then(|v| v.get("error").and_then(|e| e.get("message")).and_then(Value::as_str).map(String::from))
                .unwrap_or_else(|| data.to_string());
            return Err(format!("Anthropic SSE 失败: {err_msg}"));
        }
        _ => {}
    }
    Ok(())
}

pub(super) fn collect_anthropic_sse_message_from_response<F>(
    response: reqwest::Response,
    started_at: Instant,
    endpoint: &str,
    on_delta: &mut F,
    guard: &ProviderStreamGuard<'_>,
) -> Result<AnthropicStreamMessage, String>
where
    F: FnMut(ProviderStreamChunk),
{
    let mut acc = AnthropicSseAccumulator::default();
    let mut current_event = String::new();
    let mut current_data = String::new();
    let mut line_buf: Vec<u8> = Vec::new();
    let mut total_bytes: usize = 0;
    let mut stream = response.bytes_stream();

    let mut last_cancel_check = started_at;
    let mut parsed_bytes: usize = 0;
    // wave-60 C4：停滞读可中断——单次 `next()` 最多等一个 tick；到点无 chunk 即回到
    // 循环顶部重查取消位与总时长上界（取消后 ≤ 2×tick 内退出）。零节流（测试注入）
    // 退化为缺省 tick，避免 `timeout(0)` 忙等。
    let poll_tick = {
        let cancel_tick = guard.cancel_tick();
        if cancel_tick.is_zero() {
            ProviderStreamGuard::DEFAULT_CANCEL_TICK
        } else {
            cancel_tick
        }
    };
    loop {
        // T9：①总时长上界 ②按 tick 节流的取消观测（与 openai/responses 帧骨架同口径）。
        let elapsed = started_at.elapsed();
        if elapsed > guard.max_elapsed() {
            return Err(format!(
                "{}: provider 流总时长超限; elapsed={}ms; max_elapsed={}ms; parsed_bytes={}; endpoint={}",
                ProviderStreamGuard::DEADLINE_ERROR_CODE,
                elapsed.as_millis(),
                guard.max_elapsed().as_millis(),
                parsed_bytes,
                endpoint,
            ));
        }
        let now = Instant::now();
        if guard.cancel_tick().is_zero() || now.duration_since(last_cancel_check) >= guard.cancel_tick()
        {
            last_cancel_check = now;
            if guard.cancel_requested() {
                return Err(format!(
                    "{}: SSE 流已按请求中止 (stop_requested); elapsed={}ms; parsed_bytes={}; endpoint={}",
                    ProviderStreamGuard::CANCELLED_ERROR_CODE,
                    started_at.elapsed().as_millis(),
                    parsed_bytes,
                    endpoint,
                ));
            }
        }

        // Wave-61 C12：`tokio::time::timeout(...)` 必须在 **async 上下文内**构造 ——
        // 若在 `block_on(...)` 之前就地求值，调用线程没有 reactor 时会直接在 future 构造
        // 阶段 panic（`no reactor running`），而 `runtime_helper::block_on` 的静态 Runtime
        // 兜底只在进入 block_on 之后才生效，救不了这一段。故把构造移进 async 块。
        match block_on(async { tokio::time::timeout(poll_tick, stream.next()).await }) {
            Err(_stalled) => {},
            Ok(Some(Ok(bytes))) => {
                let chunk_len = bytes.len();
                parsed_bytes += chunk_len;
                for &byte in &bytes {
                    if byte == b'\n' {
                        let line_str = String::from_utf8_lossy(&line_buf);
                        let trimmed = line_str.trim();

                        if trimmed.is_empty() {
                            // Empty line = end of one SSE event
                            if !current_event.is_empty() && !current_data.is_empty() {
                                handle_anthropic_sse_event(&mut acc, &current_event, &current_data, on_delta)?;
                                current_event.clear();
                                current_data.clear();
                            }
                        } else if let Some(event_name) = trimmed.strip_prefix("event:") {
                            current_event = event_name.trim().to_string();
                        } else if let Some(data_str) = trimmed.strip_prefix("data:") {
                            let piece = data_str.trim();
                            if !current_data.is_empty() {
                                current_data.push('\n');
                            }
                            current_data.push_str(piece);
                        }

                        line_buf.clear();
                    } else {
                        if line_buf.len() >= 1 << 20 {
                            return Err(format!(
                                "Anthropic SSE 行缓冲超过 1MB 上限; elapsed={}ms; endpoint={}",
                                started_at.elapsed().as_millis(),
                                endpoint,
                            ));
                        }
                        line_buf.push(byte);
                    }
                }
                total_bytes += chunk_len;
            }
            Ok(Some(Err(error))) => {
                return Err(format!(
                    "读取 Anthropic SSE 流失败: {}; elapsed={}ms; parsed_bytes={}; endpoint={}",
                    error,
                    started_at.elapsed().as_millis(),
                    total_bytes,
                    endpoint,
                ));
            }
            Ok(None) => break,
        }
    }

    // Flush any trailing line without a final newline before dispatching the remaining event
    if !line_buf.is_empty() {
        let line_str = String::from_utf8_lossy(&line_buf);
        let trimmed = line_str.trim();
        if let Some(event_name) = trimmed.strip_prefix("event:") {
            current_event = event_name.trim().to_string();
        } else if let Some(data_str) = trimmed.strip_prefix("data:") {
            let piece = data_str.trim();
            if !current_data.is_empty() {
                current_data.push('\n');
            }
            current_data.push_str(piece);
        }
        line_buf.clear();
    }

    // Process any remaining event at end of stream
    if !current_event.is_empty() && !current_data.is_empty() {
        handle_anthropic_sse_event(&mut acc, &current_event, &current_data, on_delta)?;
    }

    if !acc.saw_events {
        return Err(format!(
            "Anthropic 流式返回中未找到 SSE 事件；endpoint={endpoint}",
        ));
    }

    // Build final reasoning value
    let final_reasoning = if acc.reasoning_content.trim().is_empty() {
        None
    } else {
        Some(acc.reasoning_content.clone())
    };
    let final_reasoning_value = (!acc.reasoning_content.trim().is_empty()).then(|| {
        let mut block = json!({
            "type": "thinking",
            "thinking": acc.reasoning_content
        });
        if let Some(signature) = acc.reasoning_signature {
            block["signature"] = Value::String(signature);
        }
        Value::Array(vec![block])
    });

    Ok(AnthropicStreamMessage {
        output_text: acc.output_text,
        tool_call: acc.tool_call,
        reasoning_content: final_reasoning,
        reasoning_content_value: final_reasoning_value,
        token_usage: acc.token_usage,
    })
}

#[cfg(test)]
mod anthropic_sse_event_tests {
    use super::{handle_anthropic_sse_event, AnthropicSseAccumulator};
    use pony_protocol::provider_types::ProviderStreamChunk;

    #[test]
    fn message_start_and_stop_mark_saw_events() {
        let mut acc = AnthropicSseAccumulator::default();
        let mut chunks: Vec<ProviderStreamChunk> = Vec::new();
        handle_anthropic_sse_event(&mut acc, "message_start", "{}", &mut |c| chunks.push(c))
            .expect("message_start should succeed");
        assert!(acc.saw_events);
        handle_anthropic_sse_event(&mut acc, "message_stop", "{}", &mut |c| chunks.push(c))
            .expect("message_stop should succeed");
        assert!(acc.saw_events);
    }

    #[test]
    fn message_delta_propagates_invalid_json_and_preserves_usage_contract() {
        let mut acc = AnthropicSseAccumulator::default();
        let err = handle_anthropic_sse_event(&mut acc, "message_delta", "{bad", &mut |_| {})
            .expect_err("invalid JSON in message_delta must return Err");
        assert!(err.contains("message_delta"));

        let data = r#"{"usage":{"input_tokens":10,"output_tokens":5,"total_tokens":15,"cache_read_input_tokens":4,"cache_creation_input_tokens":2}}"#;
        handle_anthropic_sse_event(&mut acc, "message_delta", data, &mut |_| {})
            .expect("valid message_delta should succeed");
        let usage = acc.token_usage.expect("token_usage should be populated");
        assert_eq!(usage.input_tokens, Some(10));
        assert_eq!(usage.output_tokens, Some(5));
        assert_eq!(usage.total_tokens, Some(15));
        assert_eq!(usage.cache_hit_input_tokens, None);
        assert_eq!(usage.cache_hit_source, None);
        assert_eq!(usage.cache_creation_input_tokens, Some(2));
    }

    #[test]
    fn content_block_stop_preserves_empty_tool_call_id_verbatim() {
        let mut acc = AnthropicSseAccumulator::default();
        handle_anthropic_sse_event(
            &mut acc,
            "content_block_start",
            r#"{"index":0,"content_block":{"type":"tool_use","name":"read_file","id":""}}"#,
            &mut |_| {},
        )
        .expect("start should succeed");
        handle_anthropic_sse_event(
            &mut acc,
            "content_block_stop",
            r#"{"index":0}"#,
            &mut |_| {},
        )
        .expect("stop should succeed");
        let tc = acc.tool_call.expect("tool_call should be finalized");
        assert_eq!(tc.call_id.as_deref(), Some(""));
    }
}

/// HTTP 传输层取消令牌的轮询节拍（仅在活跃请求存在取消令牌时启用）。
const HTTP_CANCEL_POLL_TICK: Duration = Duration::from_millis(25);

thread_local! {
    static HTTP_CANCELLATION_TOKENS: std::cell::RefCell<
        Vec<Option<std::sync::Arc<pony_protocol::budget::CancellationToken>>>,
    > = const { std::cell::RefCell::new(Vec::new()) };
}

/// 当前线程 HTTP 传输层取消作用域的 RAII 守卫（Drop 时弹出，支持嵌套）。
#[derive(Debug)]
pub struct HttpCancellationScopeGuard {
    _private: (),
}

impl Drop for HttpCancellationScopeGuard {
    fn drop(&mut self) {
        HTTP_CANCELLATION_TOKENS.with(|stack| {
            let _ = stack.borrow_mut().pop();
        });
    }
}

/// 将 `CancellationToken` 绑定到当前线程的 HTTP 请求取消作用域。
///
/// 作用域内所有同步与流式 provider HTTP 发送（`.send().await`）、正文读取（`.text().await`）
/// 以及 SSE 流读取都会观测该令牌，取消后立即 drop 底层 future 并断开 TCP 连接。
pub fn enter_http_cancellation_scope(
    token: Option<std::sync::Arc<pony_protocol::budget::CancellationToken>>,
) -> HttpCancellationScopeGuard {
    HTTP_CANCELLATION_TOKENS.with(|stack| {
        stack.borrow_mut().push(token);
    });
    HttpCancellationScopeGuard { _private: () }
}

pub(super) fn current_http_cancellation(
) -> Option<std::sync::Arc<pony_protocol::budget::CancellationToken>> {
    HTTP_CANCELLATION_TOKENS.with(|stack| stack.borrow().last().cloned().flatten())
}

pub(crate) fn current_http_cancellation_requested() -> bool {
    current_http_cancellation().is_some_and(|token| token.is_cancelled())
}

fn http_cancelled_error(started_at: Instant, stage: &str) -> String {
    format!(
        "{}: HTTP {stage} 已按取消令牌中止; elapsed={}ms",
        ProviderStreamGuard::CANCELLED_ERROR_CODE,
        started_at.elapsed().as_millis(),
    )
}

async fn await_with_cancellation<T, F>(
    token: std::sync::Arc<pony_protocol::budget::CancellationToken>,
    fut: F,
    started_at: Instant,
    stage: &str,
) -> Result<T, String>
where
    F: std::future::Future<Output = T>,
{
    let mut pinned = std::pin::pin!(fut);
    loop {
        if token.is_cancelled() {
            return Err(http_cancelled_error(started_at, stage));
        }
        if let Ok(value) = tokio::time::timeout(HTTP_CANCEL_POLL_TICK, pinned.as_mut()).await {
            return Ok(value);
        }
    }
}

/// 发送 JSON POST 请求并接入当前线程的 `CancellationToken` 真取消路径。
pub(super) fn send_request_cancellable(
    request: reqwest::RequestBuilder,
    body_bytes: Vec<u8>,
    started_at: Instant,
    err_prefix: &str,
) -> Result<reqwest::Response, String> {
    let cancel = current_http_cancellation();
    if cancel
        .as_deref()
        .is_some_and(pony_protocol::budget::CancellationToken::is_cancelled)
    {
        return Err(http_cancelled_error(started_at, "请求发送前"));
    }
    block_on(async move {
        let send_fut = request
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body_bytes)
            .send();
        match cancel {
            Some(token) => await_with_cancellation(token, send_fut, started_at, "请求发送")
                .await?
                .map_err(|error| format_request_error(err_prefix, &error, started_at.elapsed())),
            None => send_fut
                .await
                .map_err(|error| format_request_error(err_prefix, &error, started_at.elapsed())),
        }
    })
}

/// 读取 HTTP 响应正文并接入当前线程的 `CancellationToken` 真取消路径。
pub(super) fn read_response_text_cancellable(
    response: reqwest::Response,
    started_at: Instant,
    err_prefix: &str,
) -> Result<String, String> {
    let cancel = current_http_cancellation();
    if cancel
        .as_deref()
        .is_some_and(pony_protocol::budget::CancellationToken::is_cancelled)
    {
        return Err(http_cancelled_error(started_at, "正文读取前"));
    }
    block_on(async move {
        let text_fut = response.text();
        match cancel {
            Some(token) => await_with_cancellation(token, text_fut, started_at, "正文读取")
                .await?
                .map_err(|error| format_request_error(err_prefix, &error, started_at.elapsed())),
            None => text_fut
                .await
                .map_err(|error| format_request_error(err_prefix, &error, started_at.elapsed())),
        }
    })
}

#[cfg(test)]
mod http_cancellation_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;

    #[test]
    fn pre_cancelled_token_fails_closed_before_sending_http() {
        let token = Arc::new(pony_protocol::budget::CancellationToken::new());
        token.cancel();
        let _guard = enter_http_cancellation_scope(Some(token));
        let client = reqwest::Client::new();
        let req = client.post("http://127.0.0.1:9/never-called");
        let started = Instant::now();
        let err = send_request_cancellable(req, b"{}".to_vec(), started, "test")
            .expect_err("pre-cancelled token must abort before sending");
        assert!(
            err.starts_with(ProviderStreamGuard::CANCELLED_ERROR_CODE),
            "unexpected error: {err}"
        );
        assert!(started.elapsed() < Duration::from_millis(200));
    }

    #[test]
    fn stalled_http_send_and_body_read_abort_promptly_on_cancel() {
        // 1) Stalled headers: server accepts TCP connection and never replies.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local tcp");
        let addr = listener.local_addr().expect("local addr");
        let server = std::thread::spawn(move || {
            if let Ok((_stream, _)) = listener.accept() {
                std::thread::sleep(Duration::from_secs(5));
            }
        });

        let token = Arc::new(pony_protocol::budget::CancellationToken::new());
        let trigger = Arc::clone(&token);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            trigger.cancel();
        });

        let _guard = enter_http_cancellation_scope(Some(token));
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .expect("build client");
        let started = Instant::now();
        let err = send_request_cancellable(
            client.post(format!("http://{addr}/v1/chat/completions")),
            b"{}".to_vec(),
            started,
            "stalled send",
        )
        .expect_err("stalled send must abort when cancelled");
        let elapsed = started.elapsed();
        assert!(
            err.starts_with(ProviderStreamGuard::CANCELLED_ERROR_CODE),
            "unexpected send cancel error: {err}"
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "send cancel took too long: {elapsed:?}"
        );
        drop(_guard);
        let _ = server;

        // 2) Stalled body: server sends headers with Content-Length: 1024 then stalls.
        let listener2 = TcpListener::bind("127.0.0.1:0").expect("bind local tcp 2");
        let addr2 = listener2.local_addr().expect("local addr 2");
        let server2 = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener2.accept() {
                let mut req_buf = [0u8; 512];
                let _ = stream.read(&mut req_buf);
                let _ = stream.write_all(b"HTTP/1.1 200 OK
Content-Length: 1024

");
                let _ = stream.flush();
                std::thread::sleep(Duration::from_secs(5));
            }
        });

        let token2 = Arc::new(pony_protocol::budget::CancellationToken::new());
        let trigger2 = Arc::clone(&token2);
        let _guard2 = enter_http_cancellation_scope(Some(token2));
        let response = send_request_cancellable(
            client.post(format!("http://{addr2}/v1/chat/completions")),
            b"{}".to_vec(),
            Instant::now(),
            "send headers",
        )
        .expect("headers should arrive");
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            trigger2.cancel();
        });
        let read_started = Instant::now();
        let err2 = read_response_text_cancellable(response, read_started, "stalled body")
            .expect_err("stalled body read must abort when cancelled");
        let read_elapsed = read_started.elapsed();
        assert!(
            err2.starts_with(ProviderStreamGuard::CANCELLED_ERROR_CODE),
            "unexpected body cancel error: {err2}"
        );
        assert!(
            read_elapsed < Duration::from_secs(1),
            "body cancel took too long: {read_elapsed:?}"
        );
        let _ = server2;
    }

    #[test]
    fn retry_backoff_sleep_aborts_immediately_on_cancellation() {
        let token = Arc::new(pony_protocol::budget::CancellationToken::new());
        let trigger = Arc::clone(&token);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            trigger.cancel();
        });

        let _guard = enter_http_cancellation_scope(Some(token));
        let started = Instant::now();
        let cfg = crate::retry::BackoffConfig {
            max_retries: 2,
            initial_delay_ms: 20_000,
            multiplier: 2.0,
            max_delay_ms: 40_000,
            total_budget_ms: 90_000,
            jitter_kind: crate::retry::JitterKind::None,
        };
        let (result, _report): (Result<(), String>, _) =
            crate::provider::retry_ops::retry_provider_scoped_with_report_config(
                "retry-cancel-probe",
                crate::provider::retry_ops::ProviderRetryScope::Followup,
                cfg,
                crate::retry::RetryMode::default(),
                || Err("provider 返回错误状态：502 Bad Gateway；耗时=10ms；响应正文：bad gateway".to_string()),
                &crate::retry::StdThreadSleeper,
                None,
            );
        let elapsed = started.elapsed();
        let err = result.expect_err("retry backoff sleep must abort when cancelled");
        assert!(
            err.starts_with(ProviderStreamGuard::CANCELLED_ERROR_CODE),
            "unexpected retry cancel error: {err}"
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "retry sleep cancel took too long: {elapsed:?}"
        );
    }
}
