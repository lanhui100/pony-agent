//! `pony web` 双模认证、一次性 SSE 票据、设备配对与精确 CORS 模块。
//!
//! 设计要点：
//! - Launch Token：默认由 `generate_launch_token()` 生成高熵 64 位十六进制串；
//! - `POST /v1/auth/exchange`：
//!   - 纯 HTTP：返回 `{ mode: "memory_token", sessionToken, expiresInSecs }`，**不下发 Cookie**（避免同 host 跨端口 Cookie 污染与 HTTP 431）；
//!   - HTTPS（原生 TLS 或回环可信反向代理 `X-Forwarded-Proto: https`）：仅下发 `Set-Cookie: __Host-pony_session=...; Path=/; HttpOnly; Secure; SameSite=Strict`，**不在 JSON 中回传明文 sessionToken**；
//! - `POST /v1/auth/logout`：吊销当前浏览器会话令牌并清理 HTTPS Cookie；
//! - `POST /v1/auth/sse-ticket`：强制绑定单个 `sessionId`，签发 30s 单次消费票据（上限 256，原子移除防重放）；
//! - `POST /v1/auth/connect` + `GET/DELETE /v1/auth/devices`：面向原生 App / 小程序的可吊销设备令牌（上限 64）；`Device` 身份不可列举或吊销其他设备；
//! - CORS：拒绝通配符 `*`，仅匹配精确白名单 Origin，并在启用 CORS 时始终输出 `Vary: Origin`。

use crate::http_server::{
    constant_time_eq, error_response, internal_error_fallback, is_valid_identifier, json_response,
    read_json_body_with_timeout, ServerBody,
};
use http::{header, HeaderMap, HeaderValue, Method, Request, Response, StatusCode};
use hyper::body::Incoming;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// HTTPS 下使用的浏览器会话 Cookie 名（`__Host-` 前缀强制 `Secure` + `Path=/` + 无 `Domain`）。
pub const SESSION_COOKIE_NAME: &str = "__Host-pony_session";
/// 浏览器会话默认有效期（24 小时）。
pub const SESSION_TTL_SECS: u64 = 86_400;
/// 一次性 SSE 票据有效期（30 秒）。
pub const SSE_TICKET_TTL_SECS: u64 = 30;
/// 一次性设备配对码有效期（300 秒）。
pub const PAIRING_CODE_TTL_SECS: u64 = 300;
/// 同时存活的浏览器会话上限。
pub const MAX_BROWSER_SESSIONS: usize = 64;
/// 同时未消费的 SSE 票据上限。
pub const MAX_SSE_TICKETS: usize = 256;
/// 一次性 WebSocket 票据有效期（30 秒）。
pub const WS_TICKET_TTL_SECS: u64 = 30;
/// 同时未消费的 WebSocket 票据上限。
pub const MAX_WS_TICKETS: usize = 256;
/// 已配对设备上限。
pub const MAX_PAIRED_DEVICES: usize = 64;
const AUTH_BODY_MAX_BYTES: usize = 8 * 1024;
const MAX_DEVICE_NAME_LEN: usize = 64;

/// 鉴权通过后的调用方身份（用于路由级权限隔离）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthSource {
    None,
    Bearer,
    Cookie,
}

#[derive(Debug, Clone)]
pub enum AuthPrincipal {
    LoopbackAnonymous,
    LaunchBearer,
    BrowserSession(String),
    Device { device_id: String },
}

impl AuthPrincipal {
    /// 是否具备管理设备列表与吊销设备的权限（`Device` 令牌不可越权管理其他设备）。
    #[must_use]
    pub fn can_manage_devices(&self) -> bool {
        matches!(
            self,
            Self::LoopbackAnonymous | Self::LaunchBearer | Self::BrowserSession(_)
        )
    }

    /// 安全的线协议身份标识（绝不泄露原始 Session Token）。
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::LoopbackAnonymous => "loopback_anonymous".to_string(),
            Self::LaunchBearer => "launch_bearer".to_string(),
            Self::BrowserSession(_) => "browser_session".to_string(),
            Self::Device { device_id } => format!("device:{device_id}"),
        }
    }
}

#[derive(Debug, Clone)]
struct BrowserSessionRecord {
    token: String,
    expires_at: Instant,
}

#[derive(Debug, Clone)]
struct SseTicketRecord {
    ticket: String,
    scoped_session_id: String,
    expires_at: Instant,
}

#[derive(Debug, Clone)]
struct PairedDeviceRecord {
    device_id: String,
    device_name: String,
    token: String,
    created_at_ms: u64,
    last_used_at_ms: u64,
}

#[derive(Debug, Clone)]
struct PairingCodeRecord {
    code: String,
    expires_at: Instant,
}

#[derive(Debug, Clone)]
struct WsTicketRecord {
    ticket: String,
    principal: AuthPrincipal,
    expires_at: Instant,
}

#[derive(Debug, Default)]
struct WebAuthInner {
    sessions: Vec<BrowserSessionRecord>,
    sse_tickets: Vec<SseTicketRecord>,
    ws_tickets: Vec<WsTicketRecord>,
    devices: HashMap<String, PairedDeviceRecord>,
    pairing_codes: Vec<PairingCodeRecord>,
}

/// 设备配对成功响应。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceCreated {
    pub device_id: String,
    pub device_name: String,
    pub device_token: String,
    pub created_at_ms: u64,
}

/// 设备列表条目（不含密钥）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceSummary {
    pub device_id: String,
    pub device_name: String,
    pub created_at_ms: u64,
    pub last_used_at_ms: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExchangeBody {
    token: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SseTicketBody {
    session_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConnectBody {
    token: String,
    device_name: String,
}

/// `pony web` 认证与 CORS 运行时状态。
#[derive(Debug)]
pub struct WebAuthState {
    cors_origins: Vec<String>,
    trust_proxy_proto: bool,
    native_tls: bool,
    inner: Mutex<WebAuthInner>,
}

/// 生成高熵 64 位小写十六进制随机令牌。
#[must_use]
pub fn generate_launch_token() -> String {
    generate_random_token_hex()
}

fn generate_random_token_hex() -> String {
    let a = uuid::Uuid::new_v4();
    let b = uuid::Uuid::new_v4();
    let mut out = String::with_capacity(64);
    for byte in a.as_bytes().iter().chain(b.as_bytes().iter()) {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

impl WebAuthState {
    #[must_use]
    #[expect(
        clippy::fn_params_excessive_bools,
        reason = "explicit transport/proxy TLS flags"
    )]
    pub fn new(cors_origins: Vec<String>, trust_proxy_proto: bool, native_tls: bool) -> Self {
        let filtered = cors_origins
            .into_iter()
            .map(|o| o.trim().trim_end_matches('/').to_string())
            .filter(|o| {
                !o.is_empty()
                    && !o.contains('*')
                    && (o.starts_with("http://") || o.starts_with("https://"))
            })
            .collect();
        Self {
            cors_origins: filtered,
            trust_proxy_proto,
            native_tls,
            inner: Mutex::new(WebAuthInner::default()),
        }
    }

    #[must_use]
    pub fn has_cors_origins(&self) -> bool {
        !self.cors_origins.is_empty()
    }

    /// 判断请求是否经由 HTTPS 到达。
    /// 仅当原生 TLS 启用，或显式开启 `--trust-proxy-proto` 且 TCP 对端来自 loopback 时才信任 `X-Forwarded-Proto` 的最右一跳。
    #[must_use]
    pub fn is_https_request(&self, headers: &HeaderMap, peer_addr: SocketAddr) -> bool {
        if self.native_tls {
            return true;
        }
        if self.trust_proxy_proto && peer_addr.ip().is_loopback() {
            if let Some(proto) = headers
                .get("x-forwarded-proto")
                .and_then(|v| v.to_str().ok())
            {
                let rightmost = proto.rsplit(',').next().unwrap_or("").trim();
                if rightmost.eq_ignore_ascii_case("https") {
                    return true;
                }
            }
        }
        false
    }

    /// 精确匹配 Origin 白名单（绝不接受通配符 `*`）。
    #[must_use]
    pub fn match_cors_origin<'a>(&self, origin: &'a str) -> Option<&'a str> {
        let normalized = origin.trim().trim_end_matches('/');
        if normalized.is_empty() || normalized.contains('*') {
            return None;
        }
        self.cors_origins
            .iter()
            .any(|allowed| allowed == normalized)
            .then_some(normalized)
    }

    /// 处理 `OPTIONS` CORS 预检请求；非 `OPTIONS` 返回 `None`。
    pub(crate) fn handle_preflight(
        &self,
        req: &Request<Incoming>,
        peer_addr: SocketAddr,
    ) -> Option<Response<ServerBody>> {
        if req.method() != Method::OPTIONS {
            return None;
        }
        let origin = req
            .headers()
            .get(header::ORIGIN)
            .and_then(|v| v.to_str().ok());
        let Some(origin_str) = origin else {
            return Some(
                Response::builder()
                    .status(StatusCode::NO_CONTENT)
                    .header(header::VARY, "Origin")
                    .body(ServerBody::Static(None))
                    .unwrap_or_else(|_| internal_error_fallback()),
            );
        };
        let Some(allowed) = self.match_cors_origin(origin_str) else {
            let mut resp = error_response(
                StatusCode::FORBIDDEN,
                "cors_origin_denied",
                "CORS origin is not allowed",
            );
            resp.headers_mut()
                .insert(header::VARY, HeaderValue::from_static("Origin"));
            return Some(resp);
        };
        let mut builder = Response::builder()
            .status(StatusCode::NO_CONTENT)
            .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, allowed)
            .header(
                header::ACCESS_CONTROL_ALLOW_METHODS,
                "GET, POST, PUT, PATCH, DELETE, HEAD, OPTIONS",
            )
            .header(
                header::ACCESS_CONTROL_ALLOW_HEADERS,
                "Authorization, Content-Type, Last-Event-ID, X-Request-Id",
            )
            .header(header::ACCESS_CONTROL_MAX_AGE, "600")
            .header(header::VARY, "Origin");
        if self.is_https_request(req.headers(), peer_addr) {
            builder = builder.header(header::ACCESS_CONTROL_ALLOW_CREDENTIALS, "true");
        }
        Some(
            builder
                .body(ServerBody::Static(None))
                .unwrap_or_else(|_| internal_error_fallback()),
        )
    }

    /// 将精确白名单 CORS 响应头附加到常规响应。
    #[expect(
        clippy::fn_params_excessive_bools,
        reason = "explicit transport scheme flag"
    )]
    pub(crate) fn attach_cors_headers(
        &self,
        req_origin: Option<&str>,
        is_https: bool,
        resp: &mut Response<ServerBody>,
    ) {
        if !self.has_cors_origins() {
            return;
        }
        resp.headers_mut()
            .insert(header::VARY, HeaderValue::from_static("Origin"));
        let Some(origin) = req_origin else {
            return;
        };
        let Some(allowed) = self.match_cors_origin(origin) else {
            return;
        };
        if let Ok(hv) = HeaderValue::from_str(allowed) {
            resp.headers_mut()
                .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, hv);
        }
        resp.headers_mut().insert(
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            HeaderValue::from_static("X-Request-Id"),
        );
        if is_https {
            resp.headers_mut().insert(
                header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
                HeaderValue::from_static("true"),
            );
        }
    }

    /// 对 API 请求执行统一鉴权：支持 Launch Token、浏览器 Session Token（Bearer 或 HTTPS `__Host-` Cookie）、Device Token。
    #[must_use]
    pub fn authenticate_request_with_source(
        &self,
        req: &Request<Incoming>,
        expected_bearer: Option<&str>,
        peer_addr: SocketAddr,
    ) -> Option<(AuthPrincipal, AuthSource)> {
        let Some(expected) = expected_bearer else {
            return Some((AuthPrincipal::LoopbackAnonymous, AuthSource::None));
        };

        if let Some(token) = extract_bearer_token(req.headers()) {
            if constant_time_eq(token.as_bytes(), expected.as_bytes()) {
                return Some((AuthPrincipal::LaunchBearer, AuthSource::Bearer));
            }
            if self.validate_browser_session(token) {
                return Some((
                    AuthPrincipal::BrowserSession(token.to_string()),
                    AuthSource::Bearer,
                ));
            }
            if let Some(device_id) = self.validate_device_token(token) {
                return Some((AuthPrincipal::Device { device_id }, AuthSource::Bearer));
            }
        }

        if self.is_https_request(req.headers(), peer_addr) {
            if let Some(cookie_tok) = extract_session_cookie(req.headers()) {
                if self.validate_browser_session(&cookie_tok) {
                    return Some((
                        AuthPrincipal::BrowserSession(cookie_tok),
                        AuthSource::Cookie,
                    ));
                }
            }
        }

        None
    }

    #[must_use]
    pub fn authenticate_request(
        &self,
        req: &Request<Incoming>,
        expected_bearer: Option<&str>,
        peer_addr: SocketAddr,
    ) -> Option<AuthPrincipal> {
        self.authenticate_request_with_source(req, expected_bearer, peer_addr)
            .map(|(p, _)| p)
    }

    /// 签发浏览器会话令牌。
    pub fn issue_browser_session(&self) -> Result<(String, u64), &'static str> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        guard.sessions.retain(|s| s.expires_at > now);
        if guard.sessions.len() >= MAX_BROWSER_SESSIONS {
            return Err("too_many_sessions");
        }
        let token = generate_random_token_hex();
        guard.sessions.push(BrowserSessionRecord {
            token: token.clone(),
            expires_at: now + Duration::from_secs(SESSION_TTL_SECS),
        });
        Ok((token, SESSION_TTL_SECS))
    }

    /// 吊销指定的浏览器会话令牌。
    #[must_use]
    pub fn revoke_browser_session(&self, token: &str) -> bool {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = guard.sessions.len();
        guard
            .sessions
            .retain(|s| !constant_time_eq(s.token.as_bytes(), token.as_bytes()));
        guard.sessions.len() < before
    }

    fn validate_browser_session(&self, token: &str) -> bool {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        guard.sessions.retain(|s| s.expires_at > now);
        guard
            .sessions
            .iter()
            .any(|s| constant_time_eq(s.token.as_bytes(), token.as_bytes()))
    }

    /// 签发强制绑定单个 `sessionId` 的 30s 一次性 SSE 票据。
    pub fn issue_sse_ticket(
        &self,
        scoped_session_id: String,
    ) -> Result<(String, u64), &'static str> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        guard.sse_tickets.retain(|t| t.expires_at > now);
        if guard.sse_tickets.len() >= MAX_SSE_TICKETS {
            return Err("too_many_sse_tickets");
        }
        let ticket = generate_random_token_hex();
        guard.sse_tickets.push(SseTicketRecord {
            ticket: ticket.clone(),
            scoped_session_id,
            expires_at: now + Duration::from_secs(SSE_TICKET_TTL_SECS),
        });
        Ok((ticket, SSE_TICKET_TTL_SECS))
    }

    /// 原子消费一次性 SSE 票据（必须精确匹配 `target_session_id`）。
    #[must_use]
    pub fn consume_sse_ticket(&self, ticket: &str, target_session_id: &str) -> bool {
        if ticket.is_empty() || target_session_id.is_empty() {
            return false;
        }
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        guard.sse_tickets.retain(|t| t.expires_at > now);
        let Some(pos) = guard
            .sse_tickets
            .iter()
            .position(|t| constant_time_eq(t.ticket.as_bytes(), ticket.as_bytes()))
        else {
            return false;
        };
        let rec = guard.sse_tickets.remove(pos);
        rec.scoped_session_id == target_session_id
    }

    /// 签发一次性设备配对码（供 CLI/Web 展示给移动端扫码配对）。
    pub fn issue_pairing_code(&self) -> (String, u64) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        guard.pairing_codes.retain(|c| c.expires_at > now);
        if guard.pairing_codes.len() >= 16 {
            guard.pairing_codes.remove(0);
        }
        let code = generate_random_token_hex()[..16].to_string();
        guard.pairing_codes.push(PairingCodeRecord {
            code: code.clone(),
            expires_at: now + Duration::from_secs(PAIRING_CODE_TTL_SECS),
        });
        (code, PAIRING_CODE_TTL_SECS)
    }

    fn consume_pairing_code(&self, code: &str) -> bool {
        if code.is_empty() {
            return false;
        }
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        guard.pairing_codes.retain(|c| c.expires_at > now);
        let Some(pos) = guard
            .pairing_codes
            .iter()
            .position(|c| constant_time_eq(c.code.as_bytes(), code.as_bytes()))
        else {
            return false;
        };
        guard.pairing_codes.remove(pos);
        true
    }

    /// 注册并签发可吊销的设备令牌。
    /// 签发一次性短效 WebSocket 票据（严格保留调用方主体权限，禁止提权）。
    pub fn issue_ws_ticket(&self, principal: AuthPrincipal) -> Result<(String, u64), &'static str> {
        let now = Instant::now();
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.ws_tickets.retain(|rec| rec.expires_at > now);
        if guard.ws_tickets.len() >= MAX_WS_TICKETS {
            return Err("too_many_ws_tickets");
        }
        let ticket = generate_random_token_hex();
        guard.ws_tickets.push(WsTicketRecord {
            ticket: ticket.clone(),
            principal,
            expires_at: now + Duration::from_secs(WS_TICKET_TTL_SECS),
        });
        Ok((ticket, WS_TICKET_TTL_SECS))
    }

    /// 原子消费一次性 WebSocket 票据，并二次校验底层 Session / Device 未被吊销。
    #[must_use]
    pub fn consume_ws_ticket(&self, ticket: &str) -> Option<AuthPrincipal> {
        if ticket.is_empty() {
            return None;
        }
        let now = Instant::now();
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.ws_tickets.retain(|rec| rec.expires_at > now);
        let pos = guard
            .ws_tickets
            .iter()
            .position(|rec| constant_time_eq(rec.ticket.as_bytes(), ticket.as_bytes()))?;
        let rec = guard.ws_tickets.swap_remove(pos);
        if rec.expires_at <= now {
            return None;
        }
        match &rec.principal {
            AuthPrincipal::BrowserSession(tok) => {
                let valid = guard.sessions.iter().any(|s| {
                    s.expires_at > now && constant_time_eq(s.token.as_bytes(), tok.as_bytes())
                });
                if !valid {
                    return None;
                }
            }
            AuthPrincipal::Device { device_id } => {
                if !guard.devices.contains_key(device_id) {
                    return None;
                }
            }
            AuthPrincipal::LaunchBearer | AuthPrincipal::LoopbackAnonymous => {}
        }
        Some(rec.principal)
    }

    /// 检查已鉴权主体当前是否仍处于有效状态（未被登出或吊销）。
    #[must_use]
    pub fn is_principal_active(&self, principal: &AuthPrincipal) -> bool {
        match principal {
            AuthPrincipal::LaunchBearer | AuthPrincipal::LoopbackAnonymous => true,
            AuthPrincipal::BrowserSession(tok) => {
                let now = Instant::now();
                let guard = self
                    .inner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.sessions.iter().any(|s| {
                    s.expires_at > now && constant_time_eq(s.token.as_bytes(), tok.as_bytes())
                })
            }
            AuthPrincipal::Device { device_id } => {
                let guard = self
                    .inner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.devices.contains_key(device_id)
            }
        }
    }

    pub fn register_device(&self, device_name: String) -> Result<DeviceCreated, &'static str> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.devices.len() >= MAX_PAIRED_DEVICES {
            return Err("too_many_devices");
        }
        let device_id = format!("dev-{}", uuid::Uuid::new_v4().simple());
        let token = generate_random_token_hex();
        let now_ms = now_epoch_ms();
        guard.devices.insert(
            device_id.clone(),
            PairedDeviceRecord {
                device_id: device_id.clone(),
                device_name: device_name.clone(),
                token: token.clone(),
                created_at_ms: now_ms,
                last_used_at_ms: now_ms,
            },
        );
        Ok(DeviceCreated {
            device_id,
            device_name,
            device_token: token,
            created_at_ms: now_ms,
        })
    }

    #[must_use]
    pub fn list_devices(&self) -> Vec<DeviceSummary> {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut list: Vec<DeviceSummary> = guard
            .devices
            .values()
            .map(|d| DeviceSummary {
                device_id: d.device_id.clone(),
                device_name: d.device_name.clone(),
                created_at_ms: d.created_at_ms,
                last_used_at_ms: d.last_used_at_ms,
            })
            .collect();
        list.sort_by_key(|d| d.created_at_ms);
        list
    }

    #[must_use]
    pub fn revoke_device(&self, device_id: &str) -> bool {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.devices.remove(device_id).is_some()
    }

    fn validate_device_token(&self, token: &str) -> Option<String> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let found_id = guard
            .devices
            .values()
            .find(|d| constant_time_eq(d.token.as_bytes(), token.as_bytes()))
            .map(|d| d.device_id.clone())?;
        if let Some(rec) = guard.devices.get_mut(&found_id) {
            rec.last_used_at_ms = now_epoch_ms();
        }
        Some(found_id)
    }
}

fn extract_bearer_token(headers: &HeaderMap) -> Option<&str> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let trimmed = raw.trim();
    if trimmed.len() < 7 || !trimmed[..7].eq_ignore_ascii_case("bearer ") {
        return None;
    }
    let tok = trimmed[7..].trim();
    (!tok.is_empty()).then_some(tok)
}

fn extract_session_cookie(headers: &HeaderMap) -> Option<String> {
    for val in headers.get_all(header::COOKIE) {
        let Ok(raw) = val.to_str() else {
            continue;
        };
        for pair in raw.split(';') {
            let trimmed = pair.trim();
            if let Some((k, v)) = trimmed.split_once('=') {
                if k.trim() == SESSION_COOKIE_NAME {
                    let tok = v.trim();
                    if !tok.is_empty() {
                        return Some(tok.to_string());
                    }
                }
            }
        }
    }
    None
}

/// `POST /v1/auth/exchange`：用 Launch Token 换取浏览器会话凭据。
pub(crate) async fn handle_exchange(
    req: Request<Incoming>,
    expected_bearer: Option<&str>,
    web_auth: &WebAuthState,
    body_read_timeout: Duration,
    peer_addr: SocketAddr,
) -> Response<ServerBody> {
    let is_https = web_auth.is_https_request(req.headers(), peer_addr);
    let body: ExchangeBody =
        match read_json_body_with_timeout(req, AUTH_BODY_MAX_BYTES, body_read_timeout).await {
            Ok(v) => v,
            Err(resp) => return resp,
        };
    let Some(expected) = expected_bearer else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "auth_not_enabled",
            "server is running without token authentication",
        );
    };
    if !constant_time_eq(body.token.trim().as_bytes(), expected.as_bytes()) {
        return error_response(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "invalid launch token",
        );
    }
    let (session_token, expires_in) = match web_auth.issue_browser_session() {
        Ok(v) => v,
        Err(code) => {
            return error_response(
                StatusCode::TOO_MANY_REQUESTS,
                code,
                "maximum active browser sessions reached",
            );
        }
    };
    if is_https {
        let mut resp = json_response(
            StatusCode::OK,
            &json!({
                "expiresInSecs": expires_in,
                "mode": "cookie",
            }),
        );
        let cookie_val = format!(
            "{SESSION_COOKIE_NAME}={session_token}; Path=/; HttpOnly; Secure; SameSite=Strict; Max-Age={expires_in}"
        );
        if let Ok(hv) = HeaderValue::from_str(&cookie_val) {
            resp.headers_mut().append(header::SET_COOKIE, hv);
        }
        return resp;
    }

    json_response(
        StatusCode::OK,
        &json!({
            "sessionToken": session_token,
            "expiresInSecs": expires_in,
            "mode": "memory_token",
        }),
    )
}

/// `POST /v1/auth/logout`：吊销当前浏览器会话令牌并在 HTTPS 下清除 Cookie。
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "explicit transport scheme flag"
)]
pub(crate) fn handle_logout(
    principal: &AuthPrincipal,
    is_https: bool,
    web_auth: &WebAuthState,
) -> Response<ServerBody> {
    let revoked = match principal {
        AuthPrincipal::BrowserSession(tok) => web_auth.revoke_browser_session(tok),
        _ => false,
    };
    let mut resp = json_response(StatusCode::OK, &json!({ "revoked": revoked }));
    if is_https {
        let clear_cookie =
            format!("{SESSION_COOKIE_NAME}=; Path=/; HttpOnly; Secure; SameSite=Strict; Max-Age=0");
        if let Ok(hv) = HeaderValue::from_str(&clear_cookie) {
            resp.headers_mut().append(header::SET_COOKIE, hv);
        }
    }
    resp
}

/// `POST /v1/auth/sse-ticket`：签发强制绑定单个 `sessionId` 的 30s 单次 SSE 票据。
pub(crate) async fn handle_sse_ticket(
    req: Request<Incoming>,
    web_auth: &WebAuthState,
    body_read_timeout: Duration,
) -> Response<ServerBody> {
    let body: SseTicketBody =
        match read_json_body_with_timeout(req, AUTH_BODY_MAX_BYTES, body_read_timeout).await {
            Ok(v) => v,
            Err(resp) => return resp,
        };
    let Some(sid) = body
        .session_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "missing_session_id",
            "sessionId is required for SSE ticket",
        );
    };
    if !is_valid_identifier(&sid) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_session_id",
            "invalid sessionId",
        );
    }
    match web_auth.issue_sse_ticket(sid) {
        Ok((ticket, expires_in)) => json_response(
            StatusCode::OK,
            &json!({
                "ticket": ticket,
                "expiresInSecs": expires_in,
            }),
        ),
        Err(code) => error_response(
            StatusCode::TOO_MANY_REQUESTS,
            code,
            "maximum pending SSE tickets reached",
        ),
    }
}

/// `POST /v1/auth/connect`：设备配对（Launch Token 或一次性配对码换可吊销 Device Token）。
pub(crate) async fn handle_connect(
    req: Request<Incoming>,
    expected_bearer: Option<&str>,
    web_auth: &WebAuthState,
    body_read_timeout: Duration,
) -> Response<ServerBody> {
    let body: ConnectBody =
        match read_json_body_with_timeout(req, AUTH_BODY_MAX_BYTES, body_read_timeout).await {
            Ok(v) => v,
            Err(resp) => return resp,
        };
    let device_name = body.device_name.trim().to_string();
    if device_name.is_empty()
        || device_name.len() > MAX_DEVICE_NAME_LEN
        || device_name.chars().any(char::is_control)
    {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_device_name",
            "deviceName must be 1..=64 printable characters",
        );
    }
    let provided = body.token.trim();
    let bearer_ok = expected_bearer
        .is_some_and(|expected| constant_time_eq(provided.as_bytes(), expected.as_bytes()));
    let pairing_ok = !bearer_ok && web_auth.consume_pairing_code(provided);
    if !bearer_ok && !pairing_ok {
        return error_response(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "invalid launch token or pairing code",
        );
    }
    match web_auth.register_device(device_name) {
        Ok(created) => match serde_json::to_value(created) {
            Ok(val) => json_response(StatusCode::CREATED, &val),
            Err(_) => error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "serialization_failed",
                "failed to serialize device credentials",
            ),
        },
        Err(code) => error_response(
            StatusCode::TOO_MANY_REQUESTS,
            code,
            "maximum paired devices reached",
        ),
    }
}

/// `GET /v1/auth/devices`：列出已配对设备元数据（不含密钥，禁止 Device 令牌越权访问）。
/// `POST /v1/auth/ws-ticket`（已鉴权）：签发 30s 一次性 WebSocket 票据，严格保留调用方主体权限。
pub(crate) fn handle_ws_ticket(
    principal: &AuthPrincipal,
    web_auth: &WebAuthState,
) -> Response<ServerBody> {
    match web_auth.issue_ws_ticket(principal.clone()) {
        Ok((ticket, expires_in)) => json_response(
            StatusCode::OK,
            &json!({
                "ticket": ticket,
                "expiresInSecs": expires_in,
            }),
        ),
        Err(code) => error_response(
            StatusCode::TOO_MANY_REQUESTS,
            code,
            "too many active WebSocket tickets",
        ),
    }
}

pub(crate) fn handle_list_devices(
    principal: &AuthPrincipal,
    web_auth: &WebAuthState,
) -> Response<ServerBody> {
    if !principal.can_manage_devices() {
        return error_response(
            StatusCode::FORBIDDEN,
            "forbidden_principal",
            "device tokens cannot manage paired devices",
        );
    }
    let devices = web_auth.list_devices();
    json_response(StatusCode::OK, &json!({ "devices": devices }))
}

/// `DELETE /v1/auth/devices/:id`：吊销指定设备（禁止 Device 令牌越权访问）。
pub(crate) fn handle_revoke_device(
    principal: &AuthPrincipal,
    device_id: &str,
    web_auth: &WebAuthState,
) -> Response<ServerBody> {
    if !principal.can_manage_devices() {
        return error_response(
            StatusCode::FORBIDDEN,
            "forbidden_principal",
            "device tokens cannot revoke paired devices",
        );
    }
    if !is_valid_identifier(device_id) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_device_id",
            "invalid device id",
        );
    }
    if web_auth.revoke_device(device_id) {
        json_response(
            StatusCode::OK,
            &json!({ "deviceId": device_id, "revoked": true }),
        )
    } else {
        error_response(
            StatusCode::NOT_FOUND,
            "device_not_found",
            "device not found",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_token_is_64_hex_and_unique() {
        let a = generate_launch_token();
        let b = generate_launch_token();
        assert_eq!(a.len(), 64);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn sse_ticket_is_single_use_and_strictly_scoped() {
        let auth = WebAuthState::new(vec![], false, false);
        let (ticket, ttl) = auth.issue_sse_ticket("sess-a".to_string()).unwrap();
        assert_eq!(ttl, SSE_TICKET_TTL_SECS);
        // 错误 session 消费失败且票据被移除防探测
        assert!(!auth.consume_sse_ticket(&ticket, "sess-b"));
        assert!(!auth.consume_sse_ticket(&ticket, "sess-a"));

        let (ticket2, _) = auth.issue_sse_ticket("sess-a".to_string()).unwrap();
        assert!(auth.consume_sse_ticket(&ticket2, "sess-a"));
        assert!(!auth.consume_sse_ticket(&ticket2, "sess-a"));
    }

    #[test]
    fn https_proxy_proto_requires_loopback_peer_and_uses_rightmost_hop() {
        let auth = WebAuthState::new(vec![], true, false);
        let loopback: SocketAddr = "127.0.0.1:54321".parse().unwrap();
        let remote: SocketAddr = "10.0.0.5:54321".parse().unwrap();

        let mut h_spoofed = HeaderMap::new();
        h_spoofed.insert("x-forwarded-proto", HeaderValue::from_static("https, http"));
        assert!(!auth.is_https_request(&h_spoofed, loopback));

        let mut h_valid = HeaderMap::new();
        h_valid.insert("x-forwarded-proto", HeaderValue::from_static("http, https"));
        assert!(auth.is_https_request(&h_valid, loopback));
        assert!(!auth.is_https_request(&h_valid, remote));
    }

    #[test]
    fn device_register_list_and_revoke_lifecycle() {
        let auth = WebAuthState::new(vec![], false, false);
        let created = auth.register_device("iPhone 16".to_string()).unwrap();
        assert_eq!(
            auth.validate_device_token(&created.device_token),
            Some(created.device_id.clone())
        );
        let list = auth.list_devices();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].device_name, "iPhone 16");
        assert!(auth.revoke_device(&created.device_id));
        assert_eq!(auth.validate_device_token(&created.device_token), None);
    }

    #[test]
    fn cors_origin_matching_rejects_wildcard() {
        let auth = WebAuthState::new(
            vec!["*".to_string(), "https://app.example.com/".to_string()],
            false,
            false,
        );
        assert_eq!(
            auth.match_cors_origin("https://app.example.com"),
            Some("https://app.example.com")
        );
        assert_eq!(auth.match_cors_origin("https://evil.example.com"), None);
        assert_eq!(auth.match_cors_origin("*"), None);
    }
}
