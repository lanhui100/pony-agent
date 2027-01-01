//! MCP 2025-03-26 Streamable-HTTP 传输客户端（Step 3）。
//!
//! 特性：
//! - 单端点 JSON-RPC 2.0 `POST`，自动携带 `Accept: application/json, text/event-stream`；
//! - 跟踪并回传 `Mcp-Session-Id` 响应头，支持 `DELETE` 会话释放；
//! - 同时兼容 `application/json` 直出响应与 `text/event-stream` SSE 分帧响应；
//! - 响应体硬上限（默认 4 MiB）与超时钳制（`1..=300_000` ms）；
//! - 禁止覆盖 `Host`/`Content-Length`/`Transfer-Encoding`，`Debug` 输出脱敏请求头值，禁用自动重定向防凭证泄漏。

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, ACCEPT, CONTENT_TYPE};
use serde_json::{json, Value};
use tokio::sync::RwLock;
use url::Url;

use crate::mcp_client::{
    truncate_instruction_bytes, McpClientError, McpToolSpec, MAX_MCP_INSTRUCTION_BYTES,
    MAX_MCP_LIST_PAGES, MAX_MCP_TOOLS_PER_SERVER,
};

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
    tools_list_changed: Arc<AtomicBool>,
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
            tools_list_changed: Arc::new(AtomicBool::new(false)),
        })
    }

    /// 返回并清除最近收到的 `notifications/tools/list_changed` 标记。
    pub fn take_tools_list_changed(&self) -> bool {
        self.tools_list_changed.swap(false, Ordering::AcqRel)
    }

    pub(crate) fn tools_list_changed_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.tools_list_changed)
    }

    pub async fn session_id(&self) -> Option<String> {
        self.session_id.read().await.clone()
    }

    pub async fn server_info(&self) -> Option<Value> {
        self.server_info.read().await.clone()
    }

    pub async fn server_name(&self) -> String {
        self.server_info
            .read()
            .await
            .as_ref()
            .and_then(|v| v.get("serverInfo"))
            .and_then(|s| s.get("name"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    }

    pub async fn server_instructions(&self) -> Option<String> {
        self.server_info
            .read()
            .await
            .as_ref()
            .and_then(|v| v.get("instructions"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| truncate_instruction_bytes(s, MAX_MCP_INSTRUCTION_BYTES))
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

    /// 调用 `tools/list` 并解析为标准 [`McpToolSpec`] 列表（支持 `nextCursor` 分页与游标环保护）。
    pub async fn list_tools(&self) -> Result<Vec<McpToolSpec>, McpClientError> {
        const MAX_MCP_TOOL_NAME_CHARS: usize = 128;
        const MAX_MCP_TOOL_DESC_CHARS: usize = 2048;
        const MAX_MCP_SCHEMA_BYTES: usize = 64 * 1024;
        let mut specs = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen_cursors = std::collections::HashSet::new();

        for _page in 0..MAX_MCP_LIST_PAGES {
            let params = match cursor.as_deref() {
                Some(c) => json!({ "cursor": c }),
                None => json!({}),
            };
            let result = self.send_jsonrpc("tools/list", params).await?;
            let tools_arr = result
                .get("tools")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    McpClientError::Protocol("tools/list response missing `tools` array".to_string())
                })?;
            for item in tools_arr {
                if specs.len() >= MAX_MCP_TOOLS_PER_SERVER {
                    break;
                }
                let Some(name) = item.get("name").and_then(Value::as_str).map(str::trim) else {
                    continue;
                };
                if name.is_empty() || name.chars().count() > MAX_MCP_TOOL_NAME_CHARS {
                    continue;
                }
                let description = item
                    .get("description")
                    .and_then(Value::as_str)
                    .map(|d| {
                        if d.chars().count() > MAX_MCP_TOOL_DESC_CHARS {
                            let mut truncated: String =
                                d.chars().take(MAX_MCP_TOOL_DESC_CHARS).collect();
                            truncated.push_str("...[truncated]");
                            truncated
                        } else {
                            d.to_string()
                        }
                    });
                let input_schema = match item.get("inputSchema").cloned() {
                    Some(schema) => {
                        let size_ok = serde_json::to_vec(&schema)
                            .map(|bytes| bytes.len() <= MAX_MCP_SCHEMA_BYTES)
                            .unwrap_or(false);
                        if size_ok {
                            schema
                        } else {
                            json!({"type": "object"})
                        }
                    }
                    None => json!({"type": "object"}),
                };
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

            if specs.len() >= MAX_MCP_TOOLS_PER_SERVER {
                break;
            }
            let next_cursor = result
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .map(String::from);
            match next_cursor {
                Some(next) if seen_cursors.insert(next.clone()) => cursor = Some(next),
                _ => break,
            }
        }
        Ok(specs)
    }

    /// 调用 `resources/list`（支持 `nextCursor` 分页与游标环保护）。
    pub async fn list_resources(&self) -> Result<Vec<Value>, McpClientError> {
        let mut collected = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen_cursors = std::collections::HashSet::new();

        for _page in 0..MAX_MCP_LIST_PAGES {
            let params = match cursor.as_deref() {
                Some(c) => json!({ "cursor": c }),
                None => json!({}),
            };
            let result = self.send_jsonrpc("resources/list", params).await?;
            let resources = result
                .get("resources")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    McpClientError::Protocol(
                        "resources/list response missing `resources` array".to_string(),
                    )
                })?;
            for item in resources {
                if collected.len() >= MAX_MCP_TOOLS_PER_SERVER {
                    break;
                }
                collected.push(item.clone());
            }
            if collected.len() >= MAX_MCP_TOOLS_PER_SERVER {
                break;
            }
            let next_cursor = result
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .map(String::from);
            match next_cursor {
                Some(next) if seen_cursors.insert(next.clone()) => cursor = Some(next),
                _ => break,
            }
        }
        Ok(collected)
    }

    /// 调用 `resources/templates/list`。
    pub async fn list_resource_templates(&self) -> Result<Vec<Value>, McpClientError> {
        let result = self.send_jsonrpc("resources/templates/list", json!({})).await?;
        Ok(result
            .get("resourceTemplates")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    /// 调用 `resources/read`。
    pub async fn read_resource(&self, uri: &str) -> Result<Value, McpClientError> {
        self.send_jsonrpc("resources/read", json!({ "uri": uri }))
            .await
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
            read_bounded_sse_jsonrpc(
                resp,
                self.config.max_response_bytes,
                id,
                &self.tools_list_changed,
            )
            .await?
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
    tools_list_changed: &AtomicBool,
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
                if let Some(found) =
                    flush_sse_event(&mut data_lines, expected_id, tools_list_changed)?
                {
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
    if let Some(found) = flush_sse_event(&mut data_lines, expected_id, tools_list_changed)? {
        return Ok(found);
    }
    Err(McpClientError::Protocol(format!(
        "MCP SSE stream ended without matching JSON-RPC id {expected_id}"
    )))
}

fn flush_sse_event(
    data_lines: &mut Vec<String>,
    expected_id: u64,
    tools_list_changed: &AtomicBool,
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
    if parsed.get("id").is_none()
        && parsed.get("method").and_then(Value::as_str) == Some("notifications/tools/list_changed")
    {
        tools_list_changed.store(true, Ordering::Release);
        return Ok(None);
    }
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

enum BlockingHttpCommand {
    ListTools(std::sync::mpsc::Sender<Result<Vec<McpToolSpec>, McpClientError>>),
    CallTool {
        name: String,
        arguments: Value,
        reply: std::sync::mpsc::Sender<Result<Value, McpClientError>>,
    },
    ListResources(std::sync::mpsc::Sender<Result<Vec<Value>, McpClientError>>),
    ListResourceTemplates(std::sync::mpsc::Sender<Result<Vec<Value>, McpClientError>>),
    ReadResource {
        uri: String,
        reply: std::sync::mpsc::Sender<Result<Value, McpClientError>>,
    },
    CloseSession(std::sync::mpsc::Sender<Result<(), McpClientError>>),
}

/// `StreamableHttpMcpClient` 的同步阻塞包装器：独占一个轻量单线程 tokio worker，
/// 无论调用方处于普通线程还是已有 tokio runtime 内部都安全可用、绝不发生 runtime 嵌套 panic。
pub struct BlockingStreamableHttpMcpClient {
    tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<BlockingHttpCommand>>>,
    worker: std::sync::Mutex<Option<std::thread::JoinHandle<()>>>,
    timeout_ms: u64,
    server_name: String,
    server_instructions: Option<String>,
    tools_list_changed: Arc<AtomicBool>,
}

impl fmt::Debug for BlockingStreamableHttpMcpClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BlockingStreamableHttpMcpClient")
            .field("server_name", &self.server_name)
            .field("has_instructions", &self.server_instructions.is_some())
            .finish_non_exhaustive()
    }
}

impl BlockingStreamableHttpMcpClient {
    pub fn connect(
        config: StreamableHttpConfig,
        client_name: &str,
        client_version: &str,
    ) -> Result<Self, McpClientError> {
        let timeout_ms = config.timeout_ms;
        let wait_budget = Duration::from_millis(timeout_ms.saturating_add(2_000));
        let client_name = client_name.to_string();
        let client_version = client_version.to_string();
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<BlockingHttpCommand>();
        let (init_tx, init_rx) = std::sync::mpsc::channel::<
            Result<(String, Option<String>, Arc<AtomicBool>), McpClientError>,
        >();

        let worker = std::thread::Builder::new()
            .name("mcp-http-worker".to_string())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(err) => {
                        let _ = init_tx.send(Err(McpClientError::Initialize(format!(
                            "failed to build MCP HTTP worker runtime: {err}"
                        ))));
                        return;
                    }
                };
                let client = match StreamableHttpMcpClient::new(config) {
                    Ok(c) => c,
                    Err(err) => {
                        let _ = init_tx.send(Err(err));
                        return;
                    }
                };
                let init_outcome = rt.block_on(async {
                    client.initialize(&client_name, &client_version).await?;
                    let name = client.server_name().await;
                    let instructions = client.server_instructions().await;
                    let changed_handle = client.tools_list_changed_handle();
                    Ok((name, instructions, changed_handle))
                });
                let init_ok = init_outcome.is_ok();
                let _ = init_tx.send(init_outcome);
                if !init_ok {
                    return;
                }

                let mut session_closed = false;
                while let Ok(cmd) = cmd_rx.recv() {
                    match cmd {
                        BlockingHttpCommand::ListTools(reply) => {
                            let _ = reply.send(rt.block_on(client.list_tools()));
                        }
                        BlockingHttpCommand::CallTool {
                            name,
                            arguments,
                            reply,
                        } => {
                            let _ = reply.send(rt.block_on(client.call_tool(&name, arguments)));
                        }
                        BlockingHttpCommand::ListResources(reply) => {
                            let _ = reply.send(rt.block_on(client.list_resources()));
                        }
                        BlockingHttpCommand::ListResourceTemplates(reply) => {
                            let _ = reply.send(rt.block_on(client.list_resource_templates()));
                        }
                        BlockingHttpCommand::ReadResource { uri, reply } => {
                            let _ = reply.send(rt.block_on(client.read_resource(&uri)));
                        }
                        BlockingHttpCommand::CloseSession(reply) => {
                            session_closed = true;
                            let _ = reply.send(rt.block_on(client.close_session()));
                            break;
                        }
                    }
                }
                if !session_closed {
                    let _ = rt.block_on(client.close_session());
                }
            })
            .map_err(|err| {
                McpClientError::Initialize(format!("failed to spawn MCP HTTP worker: {err}"))
            })?;

        let init_result = match init_rx.recv_timeout(wait_budget) {
            Ok(outcome) => outcome,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(McpClientError::Timeout(
                format!("MCP HTTP initialize timed out after {timeout_ms}ms"),
            )),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(McpClientError::Initialize(
                "MCP HTTP worker exited before initialize".to_string(),
            )),
        };

        let (server_name, server_instructions, tools_list_changed) = match init_result {
            Ok(triple) => triple,
            Err(err) => {
                drop(cmd_tx);
                if !matches!(err, McpClientError::Timeout(_)) {
                    let _ = worker.join();
                }
                return Err(err);
            }
        };

        Ok(Self {
            tx: std::sync::Mutex::new(Some(cmd_tx)),
            worker: std::sync::Mutex::new(Some(worker)),
            timeout_ms,
            server_name,
            server_instructions,
            tools_list_changed,
        })
    }

    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    pub fn server_instructions(&self) -> Option<&str> {
        self.server_instructions.as_deref()
    }

    pub fn take_tools_list_changed(&self) -> bool {
        self.tools_list_changed.swap(false, Ordering::AcqRel)
    }

    fn wait_budget(&self) -> Duration {
        Duration::from_millis(self.timeout_ms.saturating_add(2_000))
    }

    fn send_cmd<T>(
        &self,
        method: &str,
        make_cmd: impl FnOnce(std::sync::mpsc::Sender<Result<T, McpClientError>>) -> BlockingHttpCommand,
    ) -> Result<T, McpClientError> {
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        {
            let guard = self
                .tx
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let tx = guard.as_ref().ok_or(McpClientError::NotConnected)?;
            tx.send(make_cmd(reply_tx))
                .map_err(|_| McpClientError::NotConnected)?;
        }
        match reply_rx.recv_timeout(self.wait_budget()) {
            Ok(res) => res,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(McpClientError::Timeout(
                format!("MCP HTTP `{method}` timed out after {}ms", self.timeout_ms),
            )),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(McpClientError::NotConnected),
        }
    }

    pub fn list_tools(&self) -> Result<Vec<McpToolSpec>, McpClientError> {
        self.send_cmd("tools/list", BlockingHttpCommand::ListTools)
    }

    pub fn call_tool(&self, name: &str, arguments: Value) -> Result<Value, McpClientError> {
        self.send_cmd("tools/call", |reply| BlockingHttpCommand::CallTool {
            name: name.to_string(),
            arguments,
            reply,
        })
    }

    pub fn list_resources(&self) -> Result<Vec<Value>, McpClientError> {
        self.send_cmd("resources/list", BlockingHttpCommand::ListResources)
    }

    pub fn list_resource_templates(&self) -> Result<Vec<Value>, McpClientError> {
        self.send_cmd(
            "resources/templates/list",
            BlockingHttpCommand::ListResourceTemplates,
        )
    }

    pub fn read_resource(&self, uri: &str) -> Result<Value, McpClientError> {
        self.send_cmd("resources/read", |reply| BlockingHttpCommand::ReadResource {
            uri: uri.to_string(),
            reply,
        })
    }

    pub fn close_session(&self) -> Result<(), McpClientError> {
        // 先原子摘除 sender，避免并发 close_session 竞态发送两次 CloseSession。
        let tx = {
            let mut guard = self
                .tx
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.take()
        };
        let res = if let Some(tx) = tx {
            let (reply_tx, reply_rx) = std::sync::mpsc::channel();
            if tx.send(BlockingHttpCommand::CloseSession(reply_tx)).is_ok() {
                match reply_rx.recv_timeout(self.wait_budget()) {
                    Ok(outcome) => outcome,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(McpClientError::Timeout(
                        format!("MCP HTTP `close_session` timed out after {}ms", self.timeout_ms),
                    )),
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Ok(()),
                }
            } else {
                Ok(())
            }
        } else {
            Ok(())
        };
        if !matches!(res, Err(McpClientError::Timeout(_))) {
            let handle = {
                let mut guard = self
                    .worker
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.take()
            };
            if let Some(handle) = handle {
                let _ = handle.join();
            }
        }
        res
    }
}

impl Drop for BlockingStreamableHttpMcpClient {
    fn drop(&mut self) {
        let _ = self.close_session();
    }
}
