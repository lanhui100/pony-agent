//! 零外网、零 Token 成本的 JSON Cassette Record/Replay 回放服务（Phase 3 Stage 1）。
//!
//! 用于将高频多轮编排场景（工具调用链、CAS 冲突自愈、循环护栏等）固化为确定性 PR CI 回归。
//! 既支持从 JSON 字符串 / 文件加载 Cassette 严格按序回放，也支持把捕获的请求与响应导出为 Cassette。

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

pub const CASSETTE_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Cassette {
    pub version: u32,
    pub name: String,
    pub entries: Vec<CassetteEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CassetteEntry {
    #[serde(default = "default_status")]
    pub status: u16,
    #[serde(default = "default_content_type")]
    pub content_type: String,
    pub response_body: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_summary: Option<CassetteRequestSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CassetteRequestSummary {
    pub message_count: usize,
    pub has_tool_result: bool,
    pub last_role: Option<String>,
}

fn default_status() -> u16 {
    200
}

fn default_content_type() -> String {
    "application/json".to_string()
}

impl Cassette {
    pub fn new(name: impl Into<String>, entries: Vec<CassetteEntry>) -> Self {
        Self {
            version: CASSETTE_SCHEMA_VERSION,
            name: name.into(),
            entries,
        }
    }

    pub fn from_json_str(raw: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(raw)
    }

    pub fn to_json_string(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    pub fn from_file(path: &Path) -> Result<Self, String> {
        let raw = std::fs::read_to_string(path)
            .map_err(|err| format!("read cassette {} failed: {err}", path.display()))?;
        Self::from_json_str(&raw)
            .map_err(|err| format!("parse cassette {} failed: {err}", path.display()))
    }

    pub fn save_to_file(&self, path: &Path) -> Result<(), String> {
        let text = self
            .to_json_string()
            .map_err(|err| format!("serialize cassette failed: {err}"))?;
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        std::fs::write(path, text)
            .map_err(|err| format!("write cassette {} failed: {err}", path.display()))
    }
}

impl CassetteEntry {
    /// 构造一条返回单个或多个 OpenAI `tool_calls` 的确定性回放帧。
    pub fn tool_calls(
        id: &str,
        calls: Vec<(&str, &str, Value)>,
        prompt_tokens: u64,
        cached_tokens: u64,
        completion_tokens: u64,
    ) -> Self {
        let tool_calls: Vec<Value> = calls
            .into_iter()
            .map(|(call_id, name, args)| {
                json!({
                    "id": call_id,
                    "type": "function",
                    "function": {
                        "name": name,
                        "arguments": args.to_string()
                    }
                })
            })
            .collect();
        Self {
            status: 200,
            content_type: default_content_type(),
            response_body: json!({
                "id": id,
                "object": "chat.completion",
                "model": "cassette-replay",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "tool_calls": tool_calls
                    },
                    "finish_reason": "tool_calls"
                }],
                "usage": {
                    "prompt_tokens": prompt_tokens,
                    "completion_tokens": completion_tokens,
                    "total_tokens": prompt_tokens + completion_tokens,
                    "prompt_tokens_details": { "cached_tokens": cached_tokens }
                }
            }),
            request_summary: None,
        }
    }

    /// 构造一条返回最终文本回答的确定性回放帧。
    pub fn final_text(
        id: &str,
        content: &str,
        prompt_tokens: u64,
        cached_tokens: u64,
        completion_tokens: u64,
    ) -> Self {
        Self {
            status: 200,
            content_type: default_content_type(),
            response_body: json!({
                "id": id,
                "object": "chat.completion",
                "model": "cassette-replay",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": content
                    },
                    "finish_reason": "stop"
                }],
                "usage": {
                    "prompt_tokens": prompt_tokens,
                    "completion_tokens": completion_tokens,
                    "total_tokens": prompt_tokens + completion_tokens,
                    "prompt_tokens_details": { "cached_tokens": cached_tokens }
                }
            }),
            request_summary: None,
        }
    }
}

/// 进程内回环 HTTP Cassette 回放服务器。
///
/// 严格按顺序消费 `cassette.entries`；若请求数超出录制条数，立即返回 HTTP 500
/// (`cassette_exhausted`) 暴露异常循环或多余重试。
#[derive(Debug)]
pub struct CassetteReplayServer {
    base_url: String,
    addr: String,
    expected_entries: usize,
    requests: Arc<Mutex<Vec<Value>>>,
    served_entries: Arc<Mutex<Vec<CassetteEntry>>>,
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl CassetteReplayServer {
    pub fn start(cassette: Cassette) -> Self {
        let listener =
            TcpListener::bind("127.0.0.1:0").expect("cassette replay server must bind 127.0.0.1:0");
        let port = listener
            .local_addr()
            .expect("cassette replay server must expose local_addr")
            .port();
        let expected_entries = cassette.entries.len();
        let entries = cassette.entries;
        let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
        let served_entries = Arc::new(Mutex::new(Vec::<CassetteEntry>::new()));
        let shutdown = Arc::new(AtomicBool::new(false));

        let requests_bg = Arc::clone(&requests);
        let served_bg = Arc::clone(&served_entries);
        let shutdown_bg = Arc::clone(&shutdown);

        let handle = std::thread::spawn(move || {
            let mut cursor = 0usize;
            while !shutdown_bg.load(Ordering::SeqCst) {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                if shutdown_bg.load(Ordering::SeqCst) {
                    return;
                }
                let raw = read_http_body(&mut stream);
                if raw.is_empty() {
                    continue;
                }
                let body: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
                let summary = summarize_request(&body);
                requests_bg
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(body);

                let (status, reason, content_type, resp_body) = if let Some(entry) = entries.get(cursor) {
                    cursor += 1;
                    let mut recorded = entry.clone();
                    recorded.request_summary = Some(summary);
                    served_bg
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(recorded);
                    (
                        entry.status,
                        http_reason(entry.status),
                        entry.content_type.clone(),
                        entry.response_body.to_string(),
                    )
                } else {
                    cursor += 1;
                    (
                        500,
                        "Internal Server Error",
                        "application/json".to_string(),
                        json!({
                            "error": {
                                "code": "cassette_exhausted",
                                "message": format!(
                                    "cassette exhausted at request #{} (recorded {} entries)",
                                    cursor,
                                    entries.len()
                                )
                            }
                        })
                        .to_string(),
                    )
                };

                let header = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    resp_body.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(resp_body.as_bytes());
                let _ = stream.flush();
                let _ = stream.shutdown(std::net::Shutdown::Write);
                drain_stream(&mut stream);
            }
        });

        Self {
            base_url: format!("http://127.0.0.1:{port}/v1"),
            addr: format!("127.0.0.1:{port}"),
            expected_entries,
            requests,
            served_entries,
            shutdown,
            handle: Some(handle),
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn captured_requests(&self) -> Vec<Value> {
        self.requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn request_count(&self) -> usize {
        self.requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    pub fn remaining_entries(&self) -> usize {
        self.expected_entries.saturating_sub(self.request_count())
    }

    /// 超出录制条数的多余请求次数（>0 表示触发了 cassette_exhausted）。
    pub fn overflow_count(&self) -> usize {
        self.request_count().saturating_sub(self.expected_entries)
    }

    /// 导出带请求摘要的录制版 Cassette（支持 Record → Save → Replay 闭环）。
    pub fn to_recorded_cassette(&self, name: impl Into<String>) -> Cassette {
        let entries = self
            .served_entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        Cassette::new(name, entries)
    }
}

impl Drop for CassetteReplayServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(&self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn summarize_request(body: &Value) -> CassetteRequestSummary {
    let messages = body
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let has_tool_result = messages
        .iter()
        .any(|m| m.get("role").and_then(Value::as_str) == Some("tool"));
    let last_role = messages
        .last()
        .and_then(|m| m.get("role"))
        .and_then(Value::as_str)
        .map(str::to_string);
    CassetteRequestSummary {
        message_count: messages.len(),
        has_tool_result,
        last_role,
    }
}

#[expect(clippy::match_same_arms, reason = "显式分列不同语义分支以保持模式匹配可读性与穷尽性")]
fn http_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "OK",
    }
}

fn parse_content_length(header_bytes: &[u8]) -> usize {
    String::from_utf8_lossy(header_bytes)
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.trim().parse::<usize>().ok())
        .unwrap_or(0)
}

fn read_http_body(stream: &mut TcpStream) -> Vec<u8> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut header_end: Option<usize> = None;
    let mut content_length: usize = 0;

    while let Ok(n) = stream.read(&mut chunk) {
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if header_end.is_none() {
            if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
                header_end = Some(pos + 4);
                content_length = parse_content_length(&buf[..pos]);
            }
        }
        if let Some(end) = header_end {
            if buf.len() >= end + content_length {
                return buf[end..end + content_length].to_vec();
            }
        }
    }
    header_end.map(|end| buf[end..].to_vec()).unwrap_or_default()
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn drain_stream(stream: &mut TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
    let mut buf = [0u8; 2048];
    while matches!(stream.read(&mut buf), Ok(n) if n > 0) {}
}
