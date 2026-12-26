//! MCP 2025-03-26 Streamable-HTTP 传输客户端（Step 3）。
//!
//! 特性：
//! - 单端点 JSON-RPC 2.0 `POST`，自动携带 `Accept: application/json, text/event-stream`；
//! - 跟踪并回传 `Mcp-Session-Id` 响应头，支持 `DELETE` 会话释放；
//! - 同时兼容 `application/json` 直出响应与 `text/event-stream` SSE 分帧响应；
//! - 响应体硬上限（默认 4 MiB）与超时钳制（`1..=300_000` ms）；
//! - 禁止覆盖 `Host`/`Content-Length`/`Transfer-Encoding`，`Debug` 输出脱敏请求头值，禁用自动重定向防凭证泄漏。

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use futures_util::StreamExt;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, ACCEPT, CONTENT_TYPE};
use serde_json::{json, Value};
use tokio::sync::RwLock;
use url::Url;

use crate::mcp_client::{McpClientError, McpToolSpec};

pub const STREAMABLE_HTTP_PROTOCOL_VERSION: &str = "2025-03-26";
pub const MAX_MCP_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
pub const MIN_MCP_TIMEOUT_MS: u64 = 1;
pub const MAX_MCP_TIMEOUT_MS: u64 = 300_000;
pub const DEFAULT_MCP_TIMEOUT_MS: u64 = 30_000;
pub const HEADER_MCP_SESSION_ID: &str = "Mcp-Session-Id";

const FORBIDDEN_HEADER_OVERRIDES: &[&str] = &["host", "content-length", "transfer-encoding"];

/// Streamable-HTTP MCP 客户端配置（`Debug` 始终脱敏 header 值）。
#[derive(Clone)]
pub struct StreamableHttpConfig {
    pub endpoint: Url,
    pub timeout_ms: u64,
    pub max_response_bytes: usize,
    headers: Vec<(String, String)>,
}

impl fmt::Debug for StreamableHttpConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let header_names: Vec<&str> = self.headers.iter().map(|(k, _)| k.as_str()).collect();
        f.debug_struct("StreamableHttpConfig")
            .field("endpoint", &self.endpoint.as_str())
            .field("timeout_ms", &self.timeout_ms)
            .field("max_response_bytes", &self.max_response_bytes)
            .field("header_names", &header_names)
            .finish()
    }
}

impl StreamableHttpConfig {
    pub fn new(endpoint: Url) -> Result<Self, McpClientError> {
        let scheme = endpoint.scheme();
        if scheme != "http" && scheme != "https" {
            return Err(McpClientError::Protocol(format!(
                "unsupported MCP endpoint scheme `{scheme}`"
            )));
        }
        if !endpoint.username().is_empty() || endpoint.password().is_some() {
            return Err(McpClientError::Protocol(
                "MCP endpoint URL must not embed credentials".to_string(),
            ));
        }
        Ok(Self {
            endpoint,
            timeout_ms: DEFAULT_MCP_TIMEOUT_MS,
            max_response_bytes: MAX_MCP_RESPONSE_BYTES,
            headers: Vec::new(),
        })
    }

    #[must_use]
    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = timeout_ms.clamp(MIN_MCP_TIMEOUT_MS, MAX_MCP_TIMEOUT_MS);
        self
    }

    #[must_use]
    pub fn with_max_response_bytes(mut self, max_bytes: usize) -> Self {
        self.max_response_bytes = max_bytes.clamp(1, MAX_MCP_RESPONSE_BYTES);
        self
    }

    pub fn with_header(
        mut self,
        name: impl Into<String>,
        value: impl Into<String>,
    ) -> Result<Self, McpClientError> {
        let name = name.into();
        let value = value.into();
        validate_custom_header(&name, &value)?;
        self.headers.push((name, value));
        Ok(self)
    }

    fn build_header_map(&self) -> Result<HeaderMap, McpClientError> {
        let mut map = HeaderMap::new();
        for (name, value) in &self.headers {
            let hn = HeaderName::from_bytes(name.as_bytes()).map_err(|err| {
                McpClientError::Protocol(format!("invalid header name `{name}`: {err}"))
            })?;
            let hv = HeaderValue::from_str(value).map_err(|err| {
                McpClientError::Protocol(format!("invalid header value for `{name}`: {err}"))
            })?;
            map.insert(hn, hv);
        }
        Ok(map)
    }
}

fn validate_custom_header(name: &str, value: &str) -> Result<(), McpClientError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(McpClientError::Protocol(
            "custom header name cannot be empty".to_string(),
        ));
    }
    if name.contains(['\r', '\n']) || value.contains(['\r', '\n']) {
        return Err(McpClientError::Protocol(
            "custom header cannot contain CR/LF characters".to_string(),
        ));
    }
    for forbidden in FORBIDDEN_HEADER_OVERRIDES {
        if trimmed.eq_ignore_ascii_case(forbidden) {
            return Err(McpClientError::Protocol(format!(
                "overriding protected header `{trimmed}` is forbidden"
            )));
        }
    }
    let _ = HeaderName::from_bytes(trimmed.as_bytes()).map_err(|err| {
        McpClientError::Protocol(format!("invalid header name `{trimmed}`: {err}"))
    })?;
    let _ = HeaderValue::from_str(value).map_err(|err| {
        McpClientError::Protocol(format!("invalid header value for `{trimmed}`: {err}"))
    })?;
    Ok(())
}

/// MCP 2025-03-26 Streamable-HTTP 异步客户端。
pub struct StreamableHttpMcpClient {
    http: reqwest::Client,
    config: StreamableHttpConfig,
    session_id: RwLock<Option<String>>,
    next_id: AtomicU64,
    server_info: RwLock<Option<Value>>,
}

impl fmt::Debug for StreamableHttpMcpClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StreamableHttpMcpClient")
            .field("config", &self.config)
            .field("next_id", &self.next_id.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl StreamableHttpMcpClient {
    pub fn new(config: StreamableHttpConfig) -> Result<Self, McpClientError> {
        let timeout = Duration::from_millis(
            config
                .timeout_ms
                .clamp(MIN_MCP_TIMEOUT_MS, MAX_MCP_TIMEOUT_MS),
        );
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|err| {
                McpClientError::Initialize(format!("failed to build HTTP client: {err}"))
            })?;
        Ok(Self {
            http,
            config,
            session_id: RwLock::new(None),
            next_id: AtomicU64::new(1),
            server_info: RwLock::new(None),
        })
    }

    pub async fn session_id(&self) -> Option<String> {
        self.session_id.read().await.clone()
    }

    pub async fn server_info(&self) -> Option<Value> {
        self.server_info.read().await.clone()
    }

    /// 执行 `initialize` 握手并发送 `notifications/initialized` 通知。
    pub async fn initialize(
        &self,
        client_name: &str,
        client_version: &str,
    ) -> Result<Value, McpClientError> {
        let params = json!({
            "protocolVersion": STREAMABLE_HTTP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {
                "name": client_name,
                "version": client_version,
            }
        });
        let result = self.send_jsonrpc("initialize", params).await?;
        *self.server_info.write().await = Some(result.clone());
        let _ = self.send_notification("notifications/initialized", json!({})).await;
        Ok(result)
    }

    /// 调用 `tools/list` 并解析为标准 [`McpToolSpec`] 列表。
    pub async fn list_tools(&self) -> Result<Vec<McpToolSpec>, McpClientError> {
        let result = self.send_jsonrpc("tools/list", json!({})).await?;
        let tools_arr = result
            .get("tools")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                McpClientError::Protocol("tools/list response missing `tools` array".to_string())
            })?;
        let mut specs = Vec::with_capacity(tools_arr.len());
        for item in tools_arr {
            let Some(name) = item.get("name").and_then(Value::as_str) else {
                continue;
            };
            let description = item
                .get("description")
                .and_then(Value::as_str)
                .map(String::from);
            let input_schema = item
                .get("inputSchema")
                .cloned()
                .unwrap_or_else(|| json!({"type": "object"}));
            let read_only_hint = item
                .get("annotations")
                .and_then(|a| a.get("readOnlyHint"))
                .and_then(Value::as_bool);
            specs.push(McpToolSpec {
                name: name.to_string(),
                description,
                input_schema,
                read_only_hint,
            });
        }
        Ok(specs)
    }

    /// 调用 `tools/call`。
    pub async fn call_tool(&self, name: &str, arguments: Value) -> Result<Value, McpClientError> {
        let params = json!({
            "name": name,
            "arguments": arguments,
        });
        self.send_jsonrpc("tools/call", params).await
    }

    /// 发送 `DELETE` 主动关闭当前 `Mcp-Session-Id` 会话。
    pub async fn close_session(&self) -> Result<(), McpClientError> {
        let current = self.session_id.write().await.take();
        let Some(sid) = current else {
            return Ok(());
        };
        let mut headers = self.config.build_header_map()?;
        if let Ok(hv) = HeaderValue::from_str(&sid) {
            headers.insert(HeaderName::from_static("mcp-session-id"), hv);
        }
        let resp = self
            .http
            .delete(self.config.endpoint.clone())
            .headers(headers)
            .send()
            .await
            .map_err(|err| map_reqwest_error(&err))?;
        let status = resp.status().as_u16();
        if matches!(status, 200 | 202 | 204 | 404 | 405) {
            Ok(())
        } else {
            Err(McpClientError::Server(format!(
                "MCP session close returned HTTP {status}"
            )))
        }
    }

    async fn send_notification(&self, method: &str, params: Value) -> Result<(), McpClientError> {
        let headers = self.build_request_headers().await?;
        let body = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let resp = self
            .http
            .post(self.config.endpoint.clone())
            .headers(headers)
            .json(&body)
            .send()
            .await
            .map_err(|err| map_reqwest_error(&err))?;
        self.capture_session_id(resp.headers()).await;
        if resp.status().is_success() {
            Ok(())
        } else {
            Err(McpClientError::Server(format!(
                "MCP notification `{method}` returned HTTP {}",
                resp.status().as_u16()
            )))
        }
    }

    async fn send_jsonrpc(&self, method: &str, params: Value) -> Result<Value, McpClientError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let headers = self.build_request_headers().await?;
        let body = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let resp = self
            .http
            .post(self.config.endpoint.clone())
            .headers(headers)
            .json(&body)
            .send()
            .await
            .map_err(|err| map_reqwest_error(&err))?;

        self.capture_session_id(resp.headers()).await;
        let status = resp.status();
        if !status.is_success() {
            return Err(McpClientError::Server(format!(
                "MCP `{method}` returned HTTP {}",
                status.as_u16()
            )));
        }

        let content_type = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();

        let rpc_msg = if content_type.starts_with("text/event-stream") {
            read_bounded_sse_jsonrpc(resp, self.config.max_response_bytes, id).await?
        } else if content_type.starts_with("application/json") || content_type.is_empty() {
            let bytes = read_bounded_bytes(resp, self.config.max_response_bytes).await?;
            serde_json::from_slice::<Value>(&bytes).map_err(|err| {
                McpClientError::Protocol(format!("invalid JSON-RPC response body: {err}"))
            })?
        } else {
            return Err(McpClientError::Protocol(format!(
                "unsupported MCP Content-Type `{content_type}`"
            )));
        };

        extract_jsonrpc_result(&rpc_msg, id)
    }

    async fn build_request_headers(&self) -> Result<HeaderMap, McpClientError> {
        let mut headers = self.config.build_header_map()?;
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("application/json, text/event-stream"),
        );
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        if let Some(sid) = self.session_id.read().await.as_deref() {
            if let Ok(hv) = HeaderValue::from_str(sid) {
                headers.insert(HeaderName::from_static("mcp-session-id"), hv);
            }
        }
        Ok(headers)
    }

    async fn capture_session_id(&self, headers: &HeaderMap) {
        if let Some(val) = headers
            .get(HEADER_MCP_SESSION_ID)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            *self.session_id.write().await = Some(val.to_string());
        }
    }
}

fn map_reqwest_error(err: &reqwest::Error) -> McpClientError {
    if err.is_timeout() {
        McpClientError::Timeout(format!("MCP HTTP request timed out: {err}"))
    } else {
        McpClientError::Server(format!("MCP HTTP transport error: {err}"))
    }
}

async fn read_bounded_bytes(
    resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, McpClientError> {
    if let Some(len) = resp.content_length() {
        if u64::try_from(max_bytes).is_ok_and(|limit| len > limit) {
            return Err(McpClientError::Protocol(format!(
                "MCP response content-length {len} exceeded limit {max_bytes}"
            )));
        }
    }
    let mut stream = resp.bytes_stream();
    let mut buf = Vec::new();
    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.map_err(|err| map_reqwest_error(&err))?;
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(McpClientError::Protocol(format!(
                "MCP response body exceeded limit {max_bytes} bytes"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

async fn read_bounded_sse_jsonrpc(
    resp: reqwest::Response,
    max_bytes: usize,
    expected_id: u64,
) -> Result<Value, McpClientError> {
    let mut stream = resp.bytes_stream();
    let mut total_bytes: usize = 0;
    let mut raw_buf = Vec::new();
    let mut data_lines: Vec<String> = Vec::new();

    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.map_err(|err| map_reqwest_error(&err))?;
        total_bytes = total_bytes.saturating_add(chunk.len());
        if total_bytes > max_bytes {
            return Err(McpClientError::Protocol(format!(
                "MCP SSE stream exceeded limit {max_bytes} bytes"
            )));
        }
        raw_buf.extend_from_slice(&chunk);

        while let Some(newline_pos) = raw_buf.iter().position(|&b| b == b'\n') {
            let line_bytes: Vec<u8> = raw_buf.drain(..=newline_pos).collect();
            let line = String::from_utf8_lossy(&line_bytes);
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                if let Some(found) = flush_sse_event(&mut data_lines, expected_id)? {
                    return Ok(found);
                }
            } else if let Some(rest) = trimmed.strip_prefix("data:") {
                data_lines.push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
            }
        }
    }

    if !raw_buf.is_empty() {
        let tail = String::from_utf8_lossy(&raw_buf);
        let trimmed = tail.trim_end_matches(['\r', '\n']);
        if let Some(rest) = trimmed.strip_prefix("data:") {
            data_lines.push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
        }
    }
    if let Some(found) = flush_sse_event(&mut data_lines, expected_id)? {
        return Ok(found);
    }
    Err(McpClientError::Protocol(format!(
        "MCP SSE stream ended without matching JSON-RPC id {expected_id}"
    )))
}

fn flush_sse_event(
    data_lines: &mut Vec<String>,
    expected_id: u64,
) -> Result<Option<Value>, McpClientError> {
    if data_lines.is_empty() {
        return Ok(None);
    }
    let joined = data_lines.join("\n");
    data_lines.clear();
    let trimmed = joined.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let parsed: Value = serde_json::from_str(trimmed).map_err(|err| {
        McpClientError::Protocol(format!("invalid JSON in MCP SSE data frame: {err}"))
    })?;
    if parsed.get("id").and_then(Value::as_u64) == Some(expected_id) {
        return Ok(Some(parsed));
    }
    Ok(None)
}

fn extract_jsonrpc_result(msg: &Value, expected_id: u64) -> Result<Value, McpClientError> {
    if let Some(actual_id) = msg.get("id").and_then(Value::as_u64) {
        if actual_id != expected_id {
            return Err(McpClientError::Protocol(format!(
                "JSON-RPC id mismatch: expected {expected_id}, got {actual_id}"
            )));
        }
    }
    if let Some(err_obj) = msg.get("error") {
        let message = err_obj
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown MCP error");
        let code = err_obj.get("code").and_then(Value::as_i64).unwrap_or(-1);
        return Err(McpClientError::Server(format!(
            "JSON-RPC error {code}: {message}"
        )));
    }
    msg.get("result").cloned().ok_or_else(|| {
        McpClientError::Protocol("JSON-RPC response missing `result` field".to_string())
    })
}
