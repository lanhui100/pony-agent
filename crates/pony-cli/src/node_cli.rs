//! P3-A：边缘节点客户端与 `pony node connect` 子命令入口。
//!
//! 安全与可靠性设计：
//! - 严格 URL 校验：仅允许 `http://`（不含 userinfo、非根路径、查询串或 fragment），非本机地址强制要求 Bearer Token；
//! - 流式有界响应体：使用 `http_body_util::Limited` 强制 2 MiB 上限；
//! - 连接健壮性：TCP 连接与 HTTP/1.1 握手均加超时、请求携带 `Connection: close`、错误/超时或完成后主动 `abort()` 后台连接任务；
//! - 离线事件分批补发：按 `MAX_EVENT_BATCH_SIZE`（256）分批上报并在每批确认后裁剪本地缓冲；
//! - 首次注册 + 稳态心跳：遇到 Hub 重启 404 时自动重注册并对齐游标；
//! - 单次信号监听 + `biased; select!` 守卫 `sync_once` 与 `sleep`；
//! - 手写 `Debug` 脱敏 `bearer_token`；默认执行器仅开放安全只读探测（`ping`/`echo`/`status`）。

use bytes::Bytes;
use http::{header, Method, Request, StatusCode};
use http_body_util::{BodyExt, Full, Limited};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use pony_agent_core::agent::star_node::{
    now_unix_ms, EdgeNodeState, EventIngestAck, NodeCommand, NodeCommandResult, NodeEvent,
    NodeHeartbeatRequest, NodeRecord, NodeRegisterRequest, MAX_COMMAND_POLL_LIMIT,
    MAX_EVENT_BATCH_SIZE, MAX_NODE_PAYLOAD_BYTES,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::net::IpAddr;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::watch;
use url::Url;

/// 边缘端流式读取 Hub 响应体的最大字节数（2 MiB）。
pub const MAX_NODE_HTTP_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
/// 默认单次 HTTP 请求/握手超时（10 秒）。
pub const DEFAULT_NODE_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// 默认轮询/心跳周期（2 秒）。
pub const DEFAULT_NODE_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// 边缘节点连接配置（手写 `Debug` 脱敏 `bearer_token`）。
#[derive(Clone)]
pub struct EdgeNodeConfig {
    pub hub_url: String,
    pub node_id: String,
    pub hostname: String,
    pub version: String,
    pub labels: BTreeMap<String, String>,
    pub bearer_token: Option<String>,
    pub poll_interval: Duration,
    pub request_timeout: Duration,
    pub help_requested: bool,
}

impl fmt::Debug for EdgeNodeConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EdgeNodeConfig")
            .field("hub_url", &self.hub_url)
            .field("node_id", &self.node_id)
            .field("hostname", &self.hostname)
            .field("version", &self.version)
            .field("labels", &self.labels)
            .field(
                "bearer_token",
                &self.bearer_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("poll_interval", &self.poll_interval)
            .field("request_timeout", &self.request_timeout)
            .field("help_requested", &self.help_requested)
            .finish()
    }
}

/// 经过严格校验的 Hub 连接目标。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedHubTarget {
    pub host: String,
    pub port: u16,
    pub host_header: String,
}

/// 严格校验 Hub URL 与鉴权约束：
/// - 仅允许 `http` 协议；
/// - 拒绝 userinfo（username/password）、非根路径、查询串、fragment；
/// - 非本机（非 loopback / localhost）目标强制要求非空 Bearer Token。
pub fn validate_hub_url(
    raw_url: &str,
    bearer_token: Option<&str>,
) -> Result<ValidatedHubTarget, String> {
    let parsed = Url::parse(raw_url.trim())
        .map_err(|err| format!("invalid --hub URL `{raw_url}`: {err}"))?;
    if parsed.scheme() != "http" {
        return Err(format!(
            "unsupported hub URL scheme `{}` (only http:// is supported by edge client)",
            parsed.scheme()
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("hub URL must not contain embedded userinfo credentials".to_string());
    }
    if parsed.query().is_some() {
        return Err("hub URL must not contain a query string".to_string());
    }
    if parsed.fragment().is_some() {
        return Err("hub URL must not contain a fragment".to_string());
    }
    let path = parsed.path();
    if !path.is_empty() && path != "/" {
        return Err(format!(
            "hub URL must use root path `/` only, got `{path}`"
        ));
    }
    let host_raw = parsed
        .host_str()
        .ok_or_else(|| "hub URL is missing host".to_string())?;
    let port = parsed.port_or_known_default().unwrap_or(80);
    let is_loopback = is_loopback_host(host_raw);
    let has_token = bearer_token.is_some_and(|t| !t.trim().is_empty());
    if !is_loopback && !has_token {
        return Err(format!(
            "refusing to connect to non-loopback hub `{host_raw}` without bearer token (set --token or PONY_NODE_TOKEN)"
        ));
    }

    let connect_host = host_raw
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let host_header = if host_raw.contains(':') && !host_raw.starts_with('[') {
        format!("[{host_raw}]:{port}")
    } else {
        format!("{host_raw}:{port}")
    };
    Ok(ValidatedHubTarget {
        host: connect_host,
        port,
        host_header,
    })
}

fn is_loopback_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let stripped = host.trim_start_matches('[').trim_end_matches(']');
    stripped
        .parse::<IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

/// 边缘节点指令执行器抽象。
pub trait EdgeCommandExecutor: Send + Sync {
    fn execute(&self, cmd: &NodeCommand) -> NodeCommandResult;
}

/// 默认安全只读执行器：仅开放 `ping` / `echo` / `status` 探测指令，其余一律 fail-closed 拒绝。
#[derive(Debug, Clone)]
pub struct SafeReadOnlyExecutor {
    pub node_id: String,
    pub hostname: String,
    pub version: String,
}

impl EdgeCommandExecutor for SafeReadOnlyExecutor {
    fn execute(&self, cmd: &NodeCommand) -> NodeCommandResult {
        let now = now_unix_ms();
        match cmd.kind.as_str() {
            "ping" => NodeCommandResult {
                command_id: cmd.command_id.clone(),
                ok: true,
                output: json!({
                    "pong": true,
                    "nodeId": self.node_id,
                    "timestampMs": now,
                }),
                error: None,
                completed_at_ms: now,
            },
            "echo" => {
                let wrapped = json!({
                    "echo": cmd.payload,
                    "nodeId": self.node_id,
                });
                let wrapped_size = serde_json::to_vec(&wrapped).map_or(usize::MAX, |v| v.len());
                if wrapped_size > MAX_NODE_PAYLOAD_BYTES {
                    NodeCommandResult {
                        command_id: cmd.command_id.clone(),
                        ok: false,
                        output: Value::Null,
                        error: Some(format!(
                            "echo output size {wrapped_size} exceeds limit {MAX_NODE_PAYLOAD_BYTES} bytes"
                        )),
                        completed_at_ms: now,
                    }
                } else {
                    NodeCommandResult {
                        command_id: cmd.command_id.clone(),
                        ok: true,
                        output: wrapped,
                        error: None,
                        completed_at_ms: now,
                    }
                }
            }
            "status" => NodeCommandResult {
                command_id: cmd.command_id.clone(),
                ok: true,
                output: json!({
                    "nodeId": self.node_id,
                    "hostname": self.hostname,
                    "version": self.version,
                    "mode": "read_only_probe",
                    "timestampMs": now,
                }),
                error: None,
                completed_at_ms: now,
            },
            other => NodeCommandResult {
                command_id: cmd.command_id.clone(),
                ok: false,
                output: Value::Null,
                error: Some(format!(
                    "command kind `{other}` is not allowed by SafeReadOnlyExecutor (allowed: ping, echo, status)"
                )),
                completed_at_ms: now,
            },
        }
    }
}

/// 单次同步周期的观测结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncCycleReport {
    pub registered: bool,
    pub re_registered_after_404: bool,
    pub commands_executed: usize,
    pub events_acked: usize,
    pub event_batches_sent: usize,
}

/// 边缘节点反向连接客户端（手写 `Debug` 脱敏 `bearer_token`）。
pub struct EdgeNodeClient {
    target: ValidatedHubTarget,
    config: EdgeNodeConfig,
    registered: bool,
    state: EdgeNodeState,
    pending_results: VecDeque<NodeCommandResult>,
}

impl fmt::Debug for EdgeNodeClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EdgeNodeClient")
            .field("target", &self.target)
            .field("config", &self.config)
            .field("registered", &self.registered)
            .field("state", &self.state)
            .field("pending_results", &self.pending_results)
            .finish()
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NodeRecordEnvelope {
    node: NodeRecord,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PollCommandsEnvelope {
    commands: Vec<NodeCommand>,
}

impl EdgeNodeClient {
    pub fn new(mut config: EdgeNodeConfig) -> Result<Self, String> {
        config.bearer_token = match config.bearer_token {
            Some(raw) => {
                let trimmed = raw.trim().to_string();
                if trimmed.is_empty() {
                    None
                } else if trimmed.chars().any(char::is_control) {
                    return Err("bearer token must not contain control characters".to_string());
                } else {
                    Some(trimmed)
                }
            }
            None => None,
        };
        if config.hostname.trim().is_empty() || config.hostname.chars().any(char::is_control) {
            return Err("hostname cannot be empty or contain control characters".to_string());
        }
        let target = validate_hub_url(&config.hub_url, config.bearer_token.as_deref())?;
        let state = EdgeNodeState::new(config.node_id.clone()).map_err(|e| e.to_string())?;
        Ok(Self {
            target,
            config,
            registered: false,
            state,
            pending_results: VecDeque::new(),
        })
    }

    #[must_use]
    pub fn state(&self) -> &EdgeNodeState {
        &self.state
    }

    pub fn state_mut(&mut self) -> &mut EdgeNodeState {
        &mut self.state
    }

    /// 缓冲一条离线事件（供下一轮 `sync_once` 按 256 条分批补发）。
    pub fn buffer_event(&mut self, kind: impl Into<String>, payload: Value) -> Result<NodeEvent, String> {
        self.state
            .record_event(kind, payload, now_unix_ms())
            .map_err(|e| e.to_string())
    }

    /// 执行单次同步周期：
    /// 1. 首次调用注册节点，稳态调用心跳（若 Hub 重启返回 404 则自动重注册并同步游标）；
    /// 2. 按 `MAX_EVENT_BATCH_SIZE`（256）分批补发全部离线缓冲事件并在每批确认后裁剪本地缓冲；
    /// 3. 拉取待执行指令、边缘侧幂等执行并回报结果。
    pub async fn sync_once(
        &mut self,
        executor: &dyn EdgeCommandExecutor,
    ) -> Result<SyncCycleReport, String> {
        let mut report = SyncCycleReport::default();

        if self.registered {
            match self.heartbeat().await {
                Ok(_record) => {}
                Err(HttpCallError::Status(StatusCode::NOT_FOUND, _)) => {
                    let record = self.register().await?;
                    self.state
                        .rebaseline_after_hub_reset(record.last_acked_event_seq)
                        .map_err(|e| e.to_string())?;
                    report.re_registered_after_404 = true;
                }
                Err(err) => return Err(err.to_string()),
            }
        } else {
            let record = self.register().await?;
            self.state
                .rebaseline_after_hub_reset(record.last_acked_event_seq)
                .map_err(|e| e.to_string())?;
            self.registered = true;
            report.registered = true;
        }

        let mut deferred_error: Option<String> = None;

        // 分批补发本地离线事件，每批确认后立即裁剪本地缓冲；失败/缺口不饿死后续指令拉取。
        while self.state.buffered_event_count() > 0 {
            let batch = self.state.peek_event_batch(MAX_EVENT_BATCH_SIZE);
            if batch.is_empty() {
                break;
            }
            let max_sent_seq = batch.last().map_or(0, |e| e.seq);
            match self.push_events(&batch).await {
                Ok(ack) => {
                    report.event_batches_sent += 1;
                    if ack.acked_seq > max_sent_seq {
                        deferred_error = Some(format!(
                            "hub returned invalid acked_seq {} > max sent seq {max_sent_seq}",
                            ack.acked_seq
                        ));
                        break;
                    }
                    let trimmed = self.state.ack_events_up_to(ack.acked_seq);
                    report.events_acked += trimmed;
                    if ack.gap_detected {
                        deferred_error = Some(format!(
                            "hub reported event sequence gap (expected={:?}, received={:?}, acked={})",
                            ack.expected_seq, ack.received_seq, ack.acked_seq
                        ));
                        break;
                    }
                    if trimmed == 0 {
                        deferred_error = Some(format!(
                            "hub did not advance acked_seq ({}) or report gap for batch starting at seq {}",
                            ack.acked_seq, batch[0].seq
                        ));
                        break;
                    }
                }
                Err(HttpCallError::Status(StatusCode::NOT_FOUND, msg)) => {
                    self.registered = false;
                    deferred_error = Some(format!("hub returned HTTP 404 on push_events: {msg}"));
                    break;
                }
                Err(err) => {
                    deferred_error = Some(err.to_string());
                    break;
                }
            }
        }

        // 先补发上轮未成功上报的指令结果，避免 transient 失败导致 Hub inflight 永久泄漏。
        self.flush_pending_results(&mut deferred_error).await;

        // 拉取指令并按 command_id 边缘侧幂等执行 + 回报结果；单条上报失败不丢弃本批其余指令。
        match self.poll_commands(MAX_COMMAND_POLL_LIMIT).await {
            Ok(commands) => {
                for cmd in commands {
                    let result = self
                        .state
                        .execute_command_idempotent(&cmd, |c| executor.execute(c));
                    report.commands_executed += 1;
                    match self.post_command_result(&result).await {
                        Ok(_) => {}
                        Err(HttpCallError::Status(st, msg))
                            if st.is_client_error()
                                && st != StatusCode::REQUEST_TIMEOUT
                                && st != StatusCode::TOO_MANY_REQUESTS =>
                        {
                            if deferred_error.is_none() {
                                deferred_error = Some(format!(
                                    "hub permanently rejected result for `{}` with HTTP {}: {msg}",
                                    result.command_id,
                                    st.as_u16()
                                ));
                            }
                        }
                        Err(err) => {
                            if self.pending_results.len() < 1024 {
                                self.pending_results.push_back(result);
                            }
                            if deferred_error.is_none() {
                                deferred_error = Some(err.to_string());
                            }
                        }
                    }
                }
            }
            Err(HttpCallError::Status(StatusCode::NOT_FOUND, msg)) => {
                self.registered = false;
                if deferred_error.is_none() {
                    deferred_error = Some(format!("hub returned HTTP 404 on poll_commands: {msg}"));
                }
            }
            Err(err) => {
                if deferred_error.is_none() {
                    deferred_error = Some(err.to_string());
                }
            }
        }

        if let Some(err) = deferred_error {
            return Err(err);
        }
        Ok(report)
    }

    async fn flush_pending_results(&mut self, deferred_error: &mut Option<String>) {
        let mut remaining = self.pending_results.len();
        while remaining > 0 {
            remaining -= 1;
            let Some(result) = self.pending_results.pop_front() else {
                break;
            };
            match self.post_command_result(&result).await {
                Ok(_) => {}
                Err(HttpCallError::Status(st, msg))
                    if st.is_client_error()
                        && st != StatusCode::REQUEST_TIMEOUT
                        && st != StatusCode::TOO_MANY_REQUESTS =>
                {
                    // 非可重试 4xx（如 400/404/413/415/422）：丢弃避免队头阻塞与无限重试。
                    eprintln!(
                        "[pony-node] dropping non-retryable command result `{}` (HTTP {}): {msg}",
                        result.command_id,
                        st.as_u16()
                    );
                }
                Err(err) => {
                    self.pending_results.push_front(result);
                    if deferred_error.is_none() {
                        *deferred_error = Some(err.to_string());
                    }
                    break;
                }
            }
        }
    }

    async fn register(&self) -> Result<NodeRecord, String> {
        let body = NodeRegisterRequest {
            node_id: self.config.node_id.clone(),
            hostname: self.config.hostname.clone(),
            version: self.config.version.clone(),
            labels: self.config.labels.clone(),
        };
        let env: NodeRecordEnvelope = self
            .send_json(Method::POST, "/v1/nodes", Some(&json!(body)))
            .await
            .map_err(|e| e.to_string())?;
        Ok(env.node)
    }

    async fn heartbeat(&self) -> Result<NodeRecord, HttpCallError> {
        let path = format!("/v1/nodes/{}/heartbeat", self.config.node_id);
        let body = NodeHeartbeatRequest {
            version: Some(self.config.version.clone()),
            labels: Some(self.config.labels.clone()),
        };
        let env: NodeRecordEnvelope = self.send_json(Method::POST, &path, Some(&json!(body))).await?;
        Ok(env.node)
    }

    async fn push_events(&self, batch: &[NodeEvent]) -> Result<EventIngestAck, HttpCallError> {
        let path = format!("/v1/nodes/{}/events", self.config.node_id);
        self.send_json(Method::POST, &path, Some(&json!({ "events": batch })))
            .await
    }

    async fn poll_commands(&self, limit: usize) -> Result<Vec<NodeCommand>, HttpCallError> {
        let path = format!(
            "/v1/nodes/{}/commands?limit={}",
            self.config.node_id,
            limit.clamp(1, MAX_COMMAND_POLL_LIMIT)
        );
        let env: PollCommandsEnvelope = self.send_json(Method::GET, &path, None).await?;
        Ok(env.commands)
    }

    async fn post_command_result(&self, result: &NodeCommandResult) -> Result<Value, HttpCallError> {
        let path = format!("/v1/nodes/{}/results", self.config.node_id);
        self.send_json(Method::POST, &path, Some(&json!(result)))
            .await
    }

    async fn send_json<T: for<'de> Deserialize<'de>>(
        &self,
        method: Method,
        path_and_query: &str,
        body: Option<&Value>,
    ) -> Result<T, HttpCallError> {
        let encoded = match body {
            Some(v) => serde_json::to_vec(v)
                .map_err(|err| HttpCallError::Transport(format!("serialize JSON failed: {err}")))?,
            None => Vec::new(),
        };

        let mut builder = Request::builder()
            .method(method)
            .uri(path_and_query)
            .header(header::HOST, &self.target.host_header)
            .header(header::CONNECTION, "close")
            .header(header::ACCEPT, "application/json");
        if body.is_some() {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
        }
        if let Some(token) = self.config.bearer_token.as_deref() {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let req = builder
            .body(Full::new(Bytes::from(encoded)))
            .map_err(|err| HttpCallError::Transport(format!("build request failed: {err}")))?;

        let deadline = tokio::time::Instant::now() + self.config.request_timeout;
        let stream = tokio::time::timeout_at(
            deadline,
            TcpStream::connect((self.target.host.as_str(), self.target.port)),
        )
        .await
        .map_err(|_| {
            HttpCallError::Transport(format!("connect timeout to {}", self.target.host_header))
        })?
        .map_err(|err| {
            HttpCallError::Transport(format!(
                "connect failed to {}: {err}",
                self.target.host_header
            ))
        })?;

        if self.config.bearer_token.is_none() {
            let peer_ip = stream
                .peer_addr()
                .map_err(|err| HttpCallError::Transport(format!("failed to inspect peer addr: {err}")))?
                .ip();
            if !peer_ip.is_loopback() {
                return Err(HttpCallError::Transport(format!(
                    "refusing unauthenticated connection to non-loopback resolved peer {peer_ip}"
                )));
            }
        }

        let io = TokioIo::new(stream);
        let (mut sender, conn) = tokio::time::timeout_at(deadline, http1::handshake(io))
            .await
            .map_err(|_| HttpCallError::Transport("HTTP/1.1 handshake timeout".to_string()))?
            .map_err(|err| HttpCallError::Transport(format!("HTTP/1.1 handshake failed: {err}")))?;

        let _conn_guard = AbortOnDrop(tokio::spawn(async move {
            let _ = conn.await;
        }));

        let resp = tokio::time::timeout_at(deadline, sender.send_request(req))
            .await
            .map_err(|_| HttpCallError::Transport("HTTP request timeout".to_string()))?
            .map_err(|err| HttpCallError::Transport(format!("HTTP request failed: {err}")))?;
        let status = resp.status();
        let limited = Limited::new(resp.into_body(), MAX_NODE_HTTP_RESPONSE_BYTES);
        let collected = tokio::time::timeout_at(deadline, limited.collect())
            .await
            .map_err(|_| HttpCallError::Transport("HTTP response body timeout".to_string()))?
            .map_err(|err| {
                HttpCallError::Transport(format!(
                    "HTTP response body read failed or exceeded {MAX_NODE_HTTP_RESPONSE_BYTES} bytes: {err}"
                ))
            })?;
        let bytes = collected.to_bytes();
        if !status.is_success() {
            let text = String::from_utf8_lossy(&bytes).into_owned();
            return Err(HttpCallError::Status(status, text));
        }
        serde_json::from_slice::<T>(&bytes).map_err(|err| {
            HttpCallError::Transport(format!("invalid JSON response from hub: {err}"))
        })
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Debug)]
enum HttpCallError {
    Status(StatusCode, String),
    Transport(String),
}

impl fmt::Display for HttpCallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Status(status, body) => write!(f, "hub returned HTTP {status}: {body}"),
            Self::Transport(msg) => write!(f, "{msg}"),
        }
    }
}

/// 解析 `pony node connect ...` 参数。
pub fn parse_node_cli_args(args: &[String]) -> Result<EdgeNodeConfig, String> {
    parse_node_cli_args_with_program(args, crate::program_name::program_label(""))
}

/// 同 [`parse_node_cli_args`]，但错误文案中的程序名标签按入口渲染（契约 C4）。
fn parse_node_cli_args_with_program(
    args: &[String],
    program_name: &str,
) -> Result<EdgeNodeConfig, String> {
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help") {
        return Ok(default_help_config());
    }
    if args[0] != "connect" {
        return Err(format!(
            "unknown `{prog} node` subcommand `{}` (expected `connect`)",
            args[0],
            prog = crate::program_name::program_label(program_name)
        ));
    }

    let mut hub_url: Option<String> = None;
    let mut node_id: Option<String> = None;
    let mut hostname = std::env::var("HOSTNAME")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "edge-host".to_string());
    let mut bearer_token = std::env::var("PONY_NODE_TOKEN")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    let mut labels = BTreeMap::new();
    let mut poll_interval = DEFAULT_NODE_POLL_INTERVAL;
    let mut request_timeout = DEFAULT_NODE_REQUEST_TIMEOUT;

    let mut token_from_argv = false;
    let mut i = 1;
    while i < args.len() {
        let token = args[i].as_str();
        let (flag, inline_val) = match token.split_once('=') {
            Some((k, v)) if k.starts_with("--") => (k, Some(v)),
            _ => (token, None),
        };
        let mut next_val = |name: &str| -> Result<String, String> {
            if let Some(val) = inline_val {
                i += 1;
                return Ok(val.to_string());
            }
            let raw = args
                .get(i + 1)
                .ok_or_else(|| format!("missing value for {name}"))?;
            i += 2;
            Ok(raw.clone())
        };
        match flag {
            "-h" | "--help" if inline_val.is_none() => return Ok(default_help_config()),
            "--hub" => {
                hub_url = Some(next_val("--hub")?);
            }
            "--node-id" => {
                node_id = Some(next_val("--node-id")?);
            }
            "--hostname" => {
                hostname = next_val("--hostname")?;
            }
            "--token" => {
                let raw = next_val("--token")?;
                let trimmed = raw.trim().to_string();
                if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
                    return Err("--token cannot be empty or contain control characters".to_string());
                }
                bearer_token = Some(trimmed);
                token_from_argv = true;
            }
            "--label" => {
                let raw = next_val("--label")?;
                let (k, v) = raw
                    .split_once('=')
                    .ok_or_else(|| format!("invalid --label `{raw}` (expected key=value)"))?;
                labels.insert(k.to_string(), v.to_string());
            }
            "--poll-ms" => {
                let raw = next_val("--poll-ms")?;
                let ms: u64 = raw
                    .parse()
                    .map_err(|_| format!("invalid --poll-ms `{raw}`"))?;
                let clamped = ms.clamp(100, 60_000);
                if clamped != ms {
                    eprintln!("[pony-node] warning: --poll-ms {ms} clamped to {clamped} (valid range 100..=60000)");
                }
                poll_interval = Duration::from_millis(clamped);
            }
            "--timeout-ms" => {
                let raw = next_val("--timeout-ms")?;
                let ms: u64 = raw
                    .parse()
                    .map_err(|_| format!("invalid --timeout-ms `{raw}`"))?;
                let clamped = ms.clamp(500, 120_000);
                if clamped != ms {
                    eprintln!("[pony-node] warning: --timeout-ms {ms} clamped to {clamped} (valid range 500..=120000)");
                }
                request_timeout = Duration::from_millis(clamped);
            }
            other => {
                return Err(format!(
                    "unknown flag for `{prog} node connect`: `{other}`",
                    prog = crate::program_name::program_label(program_name)
                ));
            }
        }
    }

    if token_from_argv {
        eprintln!(
            "[pony-node] warning: passing --token via CLI exposes it in process listings; prefer PONY_NODE_TOKEN"
        );
    }
    if hostname.trim().is_empty() || hostname.chars().any(char::is_control) {
        return Err("--hostname cannot be empty or contain control characters".to_string());
    }
    let hub_url = hub_url.ok_or("missing required flag --hub <http://host:port>")?;
    let node_id = node_id.unwrap_or_else(|| format!("node-{}", uuid::Uuid::new_v4()));
    let _ = EdgeNodeState::new(node_id.clone()).map_err(|e| e.to_string())?;
    let config = EdgeNodeConfig {
        hub_url,
        node_id,
        hostname,
        version: env!("CARGO_PKG_VERSION").to_string(),
        labels,
        bearer_token,
        poll_interval,
        request_timeout,
        help_requested: false,
    };
    validate_hub_url(&config.hub_url, config.bearer_token.as_deref())?;
    Ok(config)
}

fn default_help_config() -> EdgeNodeConfig {
    EdgeNodeConfig {
        hub_url: String::new(),
        node_id: String::new(),
        hostname: String::new(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        labels: BTreeMap::new(),
        bearer_token: None,
        poll_interval: DEFAULT_NODE_POLL_INTERVAL,
        request_timeout: DEFAULT_NODE_REQUEST_TIMEOUT,
        help_requested: true,
    }
}

fn print_node_help(program_name: &str) {
    eprintln!(
        "Usage: {prog} node connect --hub <http://host:port> [--node-id <id>] [--hostname <name>] \
         [--token <secret>] [--label k=v] [--poll-ms <ms>] [--timeout-ms <ms>]\n\
         \n\
         Connects an edge node to a Pony Agent star-topology hub.\n\
         Non-loopback hub addresses require --token or PONY_NODE_TOKEN.",
        prog = crate::program_name::program_label(program_name)
    );
}

/// 若首参数为 `node`，接管执行并返回退出码；否则返回 `None`。
///
/// `argv` 为含 `argv[0]` 的完整注入参数（契约 C3：不直读进程 argv）。
#[must_use]
pub fn run_node_subcommand_if_requested(argv: &[String], program_name: &str) -> Option<i32> {
    if argv.get(1).map(String::as_str) != Some("node") {
        return None;
    }
    Some(run_node_mode(&argv[2..], program_name))
}

fn spawn_shutdown_watcher() -> watch::Receiver<bool> {
    let (tx, rx) = watch::channel(false);
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(mut sigterm) => {
                    tokio::select! {
                        _ = tokio::signal::ctrl_c() => {}
                        _ = sigterm.recv() => {}
                    }
                }
                Err(_) => {
                    let _ = tokio::signal::ctrl_c().await;
                }
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
        let _ = tx.send(true);
    });
    rx
}

/// 运行边缘节点主循环（供 CLI 入口和集成测试调用）。
pub async fn run_edge_loop(
    client: &mut EdgeNodeClient,
    executor: &dyn EdgeCommandExecutor,
    poll_interval: Duration,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut consecutive_failures: u32 = 0;
    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        tokio::select! {
            biased;
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            res = client.sync_once(executor) => {
                match res {
                    Ok(_) => consecutive_failures = 0,
                    Err(err) => {
                        consecutive_failures = consecutive_failures.saturating_add(1);
                        eprintln!("[pony-node] sync cycle failed (attempt {consecutive_failures}): {err}");
                    }
                }
            }
        }
        let sleep_dur = if consecutive_failures == 0 {
            poll_interval
        } else {
            let shift = (consecutive_failures - 1).min(6);
            let factor = 1u32 << shift;
            poll_interval
                .saturating_mul(factor)
                .min(Duration::from_secs(60))
        };
        tokio::select! {
            biased;
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            () = tokio::time::sleep(sleep_dur) => {}
        }
    }
}

fn run_node_mode(args: &[String], program_name: &str) -> i32 {
    let config = match parse_node_cli_args_with_program(args, program_name) {
        Ok(v) => v,
        Err(err) => {
            eprintln!("[pony-node] usage error: {err}");
            print_node_help(program_name);
            return 2;
        }
    };
    if config.help_requested {
        print_node_help(program_name);
        return 0;
    }

    let executor = SafeReadOnlyExecutor {
        node_id: config.node_id.clone(),
        hostname: config.hostname.clone(),
        version: config.version.clone(),
    };
    let poll_interval = config.poll_interval;
    let mut client = match EdgeNodeClient::new(config) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("[pony-node] initialization error: {err}");
            return 2;
        }
    };

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("[pony-node] failed to initialize tokio runtime: {err}");
            return 1;
        }
    };

    rt.block_on(async move {
        let shutdown_rx = spawn_shutdown_watcher();
        eprintln!(
            "[pony-node] edge node `{}` connecting to hub...",
            client.state().node_id()
        );
        run_edge_loop(&mut client, &executor, poll_interval, shutdown_rx).await;
        eprintln!("[pony-node] shutting down cleanly");
        0
    })
}
