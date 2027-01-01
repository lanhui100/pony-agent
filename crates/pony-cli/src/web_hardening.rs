//! Milestone 4 (`pony web`) 安全与弱网/传输加固模块：
//! 1. 按 IP 鉴权失败限流器（`AuthRateLimiter`，有界内存防 OOM）；
//! 2. Cookie 写请求 CSRF `Origin` / `Sec-Fetch-Site` 校验；
//! 3. `X-Request-Id` 校验、生成与全响应透传；
//! 4. 跳过 SSE / 小体 / 不可压缩类型的 Gzip 响应压缩；
//! 5. 可选原生 TLS 证书与私钥加载（`tokio-rustls` + `ring`）。

use crate::http_server::{error_response, ServerBody};
use crate::web_auth::WebAuthState;
use bytes::Bytes;
use flate2::write::GzEncoder;
use flate2::Compression;
use http::header::{self, HeaderMap, HeaderName, HeaderValue};
use http::{Method, Response, StatusCode};
use rustls::ServerConfig;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use std::collections::HashMap;
use std::io::Write;
use std::net::IpAddr;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio_rustls::TlsAcceptor;

/// 默认单个 IP 在窗口内允许的最大鉴权失败（401）次数。
pub const DEFAULT_AUTH_RATE_LIMIT_MAX_FAILURES: u32 = 20;
/// 默认鉴权失败限流窗口时长。
pub const DEFAULT_AUTH_RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60);
/// 限流器内存中最多跟踪的 IP 数量上限（防止恶意源 IP 泛洪 OOM）。
pub const MAX_AUTH_RATE_LIMIT_KEYS: usize = 4096;
/// 允许透传的 `X-Request-Id` 最大长度。
pub const MAX_REQUEST_ID_LEN: usize = 64;
/// 触发 Gzip 压缩的最小响应体字节数。
pub const GZIP_MIN_BYTES: usize = 1024;

static REQUEST_ID_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy)]
struct FailureBucket {
    count: u32,
    window_start: Instant,
}

/// 按源 IP 限制鉴权失败次数（防暴力破解 Launch Token / SSE Ticket）。
///
/// 刻意**不在**成功鉴权时重置计数，避免攻击者利用低权限有效令牌反复清零窗口。
#[derive(Debug)]
pub struct AuthRateLimiter {
    max_failures: u32,
    window: Duration,
    max_keys: usize,
    buckets: Mutex<HashMap<IpAddr, FailureBucket>>,
}

impl AuthRateLimiter {
    #[must_use]
    pub fn new(max_failures: u32, window: Duration) -> Self {
        Self {
            max_failures,
            window,
            max_keys: MAX_AUTH_RATE_LIMIT_KEYS,
            buckets: Mutex::new(HashMap::new()),
        }
    }

    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.max_failures > 0 && !self.window.is_zero()
    }

    /// 检查该 IP 当前是否允许继续尝试鉴权；超限时返回 `Err(retry_after_secs)`（向上取整，>= 1）。
    pub fn check_allowed(&self, ip: IpAddr) -> Result<(), u64> {
        if !self.is_enabled() {
            return Ok(());
        }
        let key = normalize_client_ip(ip);
        let now = Instant::now();
        let mut guard = self.buckets.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(bucket) = guard.get(&key).copied() {
            let elapsed = now.saturating_duration_since(bucket.window_start);
            if elapsed >= self.window {
                guard.remove(&key);
                return Ok(());
            }
            if bucket.count >= self.max_failures {
                let rem = self.window.saturating_sub(elapsed);
                let remaining = (rem.as_secs() + u64::from(rem.subsec_nanos() > 0)).max(1);
                return Err(remaining);
            }
        }
        Ok(())
    }

    /// 记录一次鉴权失败（401）。
    pub fn record_failure(&self, ip: IpAddr) {
        if !self.is_enabled() {
            return;
        }
        let key = normalize_client_ip(ip);
        let now = Instant::now();
        let mut guard = self.buckets.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(bucket) = guard.get_mut(&key) {
            if now.saturating_duration_since(bucket.window_start) >= self.window {
                bucket.count = 1;
                bucket.window_start = now;
            } else {
                bucket.count = bucket.count.saturating_add(1);
            }
            return;
        }

        if guard.len() >= self.max_keys {
            guard.retain(|_, b| now.saturating_duration_since(b.window_start) < self.window);
        }
        if guard.len() >= self.max_keys {
            let evict_key = guard
                .iter()
                .filter(|(_, b)| b.count < self.max_failures)
                .min_by_key(|(_, b)| b.window_start)
                .or_else(|| guard.iter().min_by_key(|(_, b)| b.window_start))
                .map(|(k, _)| *k);
            if let Some(oldest_ip) = evict_key {
                guard.remove(&oldest_ip);
            }
        }
        guard.insert(
            key,
            FailureBucket {
                count: 1,
                window_start: now,
            },
        );
    }

    #[cfg(test)]
    fn tracked_len(&self) -> usize {
        self.buckets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }
}

/// 归一化客户端 IP：将 IPv4-mapped IPv6 (`::ffff:a.b.c.d`) 折叠为 IPv4，
/// 并将非回环 IPv6 按 `/64` 前缀聚合，防止单个 `/64` 旋转低位绕过限流。
#[must_use]
pub fn normalize_client_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return IpAddr::V4(mapped);
            }
            if v6.is_loopback() {
                return IpAddr::V6(v6);
            }
            let seg = v6.segments();
            IpAddr::V6(std::net::Ipv6Addr::new(
                seg[0], seg[1], seg[2], seg[3], 0, 0, 0, 0,
            ))
        }
    }
}

pub(crate) fn rate_limited_response(retry_after_secs: u64) -> Response<ServerBody> {
    let mut resp = error_response(
        StatusCode::TOO_MANY_REQUESTS,
        "rate_limited",
        "too many failed authentication attempts",
    );
    if let Ok(val) = HeaderValue::from_str(&retry_after_secs.max(1).to_string()) {
        resp.headers_mut().insert(header::RETRY_AFTER, val);
    }
    resp
}

#[must_use]
pub fn is_state_mutating_method(method: &Method) -> bool {
    matches!(
        *method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    )
}

/// 校验基于 Cookie 的写请求（`POST`/`PUT`/`PATCH`/`DELETE`）的 `Origin` / `Sec-Fetch-Site`。
#[expect(
    clippy::result_large_err,
    reason = "HTTP error Response<ServerBody> returned directly on rejection"
)]
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "explicit transport scheme flag"
)]
pub(crate) fn check_csrf_for_cookie_request(
    headers: &HeaderMap,
    method: &Method,
    is_https: bool,
    web_auth: &WebAuthState,
) -> Result<(), Response<ServerBody>> {
    if !is_state_mutating_method(method) {
        return Ok(());
    }

    let origin_count = headers.get_all(header::ORIGIN).iter().count();
    if origin_count > 1 {
        return Err(csrf_rejected_response());
    }
    if let Some(origin_val) = headers.get(header::ORIGIN) {
        let Ok(origin_str) = origin_val.to_str() else {
            return Err(csrf_rejected_response());
        };
        let trimmed = origin_str.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("null") {
            return Err(csrf_rejected_response());
        }
        if web_auth.match_cors_origin(trimmed).is_some() {
            return Ok(());
        }
        let host_ok = headers
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|host| origin_matches_host(trimmed, host, is_https));
        if host_ok {
            return Ok(());
        }
        return Err(csrf_rejected_response());
    }

    if let Some(sfs_val) = headers.get("sec-fetch-site") {
        let Ok(sfs) = sfs_val.to_str() else {
            return Err(csrf_rejected_response());
        };
        let normalized = sfs.trim();
        if normalized.eq_ignore_ascii_case("same-origin") || normalized.eq_ignore_ascii_case("none")
        {
            return Ok(());
        }
        return Err(csrf_rejected_response());
    }

    // Fail-closed: Cookie 写请求缺少 Origin 与 Sec-Fetch-Site 时拒绝。
    Err(csrf_rejected_response())
}

/// 针对 Cookie 鉴权的 `GET /v1/ws` 升级请求执行严格 CSWSH 防护（fail-closed）：
/// 必须存在唯一、非空、非 `"null"` 的 `Origin`，且精确匹配 CORS 白名单或当前 `Host` + 协议。
#[expect(
    clippy::result_large_err,
    reason = "HTTP error Response<ServerBody> returned directly on rejection"
)]
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "explicit transport scheme flag"
)]
pub(crate) fn check_cswsh_for_cookie_ws(
    headers: &HeaderMap,
    is_https: bool,
    web_auth: &WebAuthState,
) -> Result<(), Response<ServerBody>> {
    let origin_count = headers.get_all(header::ORIGIN).iter().count();
    if origin_count != 1 {
        return Err(csrf_rejected_response());
    }
    let Some(origin_val) = headers.get(header::ORIGIN) else {
        return Err(csrf_rejected_response());
    };
    let Ok(origin_str) = origin_val.to_str() else {
        return Err(csrf_rejected_response());
    };
    let trimmed = origin_str.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("null") {
        return Err(csrf_rejected_response());
    }
    if web_auth.match_cors_origin(trimmed).is_some() {
        return Ok(());
    }
    let host_ok = headers.get_all(header::HOST).iter().count() == 1
        && headers
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|host| origin_matches_host(trimmed, host, is_https));
    if host_ok {
        return Ok(());
    }
    Err(csrf_rejected_response())
}

/// 针对 Ticket 鉴权的 WebSocket 升级请求执行 CSWSH 防护：
/// - 若不存在任何 `Origin` 请求头（CLI / 桌面 / 移动端等非浏览器原生客户端），放行；
/// - 只要存在至少 1 个 `Origin` 请求头，则复用 `check_cswsh_for_cookie_ws` 的严格校验。
#[expect(
    clippy::result_large_err,
    reason = "HTTP error Response<ServerBody> returned directly on rejection"
)]
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "explicit transport scheme flag"
)]
pub(crate) fn check_cswsh_for_ticket_ws(
    headers: &HeaderMap,
    is_https: bool,
    web_auth: &WebAuthState,
) -> Result<(), Response<ServerBody>> {
    if headers.get_all(header::ORIGIN).iter().next().is_none() {
        return Ok(());
    }
    check_cswsh_for_cookie_ws(headers, is_https, web_auth)
}

fn csrf_rejected_response() -> Response<ServerBody> {
    error_response(
        StatusCode::FORBIDDEN,
        "csrf_origin_rejected",
        "cross-origin cookie request rejected",
    )
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "explicit transport scheme flag"
)]
fn origin_matches_host(origin: &str, host_header: &str, is_https: bool) -> bool {
    let Some((scheme, orig_host, orig_port)) = parse_http_origin(origin) else {
        return false;
    };
    let expected_scheme = if is_https { "https" } else { "http" };
    if !scheme.eq_ignore_ascii_case(expected_scheme) {
        return false;
    }
    let default_port = if is_https { 443 } else { 80 };
    let Some((hdr_host, hdr_port)) = parse_host_header(host_header.trim(), default_port) else {
        return false;
    };
    orig_port == hdr_port && orig_host.eq_ignore_ascii_case(hdr_host)
}

fn parse_http_origin(raw: &str) -> Option<(&str, &str, u16)> {
    let (scheme, rest) = raw.split_once("://")?;
    let default_port = if scheme.eq_ignore_ascii_case("https") {
        443
    } else if scheme.eq_ignore_ascii_case("http") {
        80
    } else {
        return None;
    };
    let authority = rest.strip_suffix('/').unwrap_or(rest);
    if authority.is_empty()
        || authority.contains('/')
        || authority.contains('?')
        || authority.contains('#')
        || authority.contains('@')
    {
        return None;
    }
    let (host, port) = parse_host_header(authority, default_port)?;
    Some((scheme, host, port))
}

fn parse_host_header(raw: &str, default_port: u16) -> Option<(&str, u16)> {
    if raw.is_empty() || raw.contains(char::is_whitespace) || raw.contains('/') {
        return None;
    }
    if let Some(after_open) = raw.strip_prefix('[') {
        let end = after_open.find(']')?;
        let host = &raw[..=end + 1];
        let rest = &after_open[end + 1..];
        if rest.is_empty() {
            return Some((host, default_port));
        }
        let port_str = rest.strip_prefix(':')?;
        let port = port_str.parse::<u16>().ok()?;
        return Some((host, port));
    }
    match raw.rsplit_once(':') {
        Some((host, port_str)) if !host.is_empty() && !host.contains(':') => {
            let port = port_str.parse::<u16>().ok()?;
            Some((host, port))
        }
        Some(_) => None,
        None => Some((raw, default_port)),
    }
}

/// 校验外部传入的 `X-Request-Id` 是否安全（仅 ASCII 字母数字与 `-`/`_`/`.`，长度 1..=64）。
#[must_use]
pub fn is_valid_request_id(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= MAX_REQUEST_ID_LEN
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// 提取合法的入站 `X-Request-Id`，否则生成一个新的 `req-<seq>-<rand>`。
#[must_use]
pub fn resolve_request_id(headers: &HeaderMap) -> String {
    if let Some(raw) = headers.get("x-request-id").and_then(|v| v.to_str().ok()) {
        let trimmed = raw.trim();
        if is_valid_request_id(trimmed) {
            return trimmed.to_string();
        }
    }
    let seq = REQUEST_ID_SEQ.fetch_add(1, Ordering::Relaxed);
    let uuid = uuid::Uuid::new_v4();
    let bytes = uuid.as_bytes();
    let rand = u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]);
    format!("req-{seq:x}-{rand:016x}")
}

/// 将 `x-request-id` 响应头附加到 HTTP 响应。
pub(crate) fn attach_request_id(resp: &mut Response<ServerBody>, request_id: &str) {
    if let Ok(val) = HeaderValue::from_str(request_id) {
        resp.headers_mut()
            .insert(HeaderName::from_static("x-request-id"), val);
    }
}

/// 对满足条件的静态/JSON 响应执行 Gzip 压缩；严格跳过 SSE 流、`HEAD`、`204`/`304`、
/// 已有 `Content-Encoding`、不可压缩媒体类型以及小于 1024 字节的响应体。
pub(crate) fn maybe_compress_response(
    req_accept_encoding: Option<&str>,
    method: &Method,
    mut resp: Response<ServerBody>,
) -> Response<ServerBody> {
    let client_wants_gzip = accepts_gzip(req_accept_encoding);
    if resp.status() == StatusCode::NOT_MODIFIED {
        if resp.headers().contains_key(header::ETAG) {
            append_vary_accept_encoding(resp.headers_mut());
            if client_wants_gzip {
                rewrite_etag_for_gzip(resp.headers_mut());
            }
        }
        return resp;
    }
    if *method == Method::HEAD
        || resp.status().is_informational()
        || resp.status() == StatusCode::NO_CONTENT
        || resp.headers().contains_key(header::CONTENT_ENCODING)
    {
        return resp;
    }
    let content_type = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    if !is_compressible_content_type(content_type) {
        return resp;
    }

    let raw_bytes = match resp.body() {
        ServerBody::Static(Some(bytes)) if bytes.len() >= GZIP_MIN_BYTES => bytes.clone(),
        _ => return resp,
    };

    // 符合压缩条件的响应无论本次是否压缩，都携带 Vary: Accept-Encoding（RFC 9110 §12.5.5）。
    append_vary_accept_encoding(resp.headers_mut());
    if !client_wants_gzip {
        return resp;
    }

    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    if encoder.write_all(&raw_bytes).is_err() {
        return resp;
    }
    let Ok(compressed) = encoder.finish() else {
        return resp;
    };
    if compressed.len() >= raw_bytes.len() {
        return resp;
    }

    let len = compressed.len();
    *resp.body_mut() = ServerBody::Static(Some(Bytes::from(compressed)));
    resp.headers_mut()
        .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    if let Ok(len_val) = HeaderValue::from_str(&len.to_string()) {
        resp.headers_mut().insert(header::CONTENT_LENGTH, len_val);
    }
    rewrite_etag_for_gzip(resp.headers_mut());
    resp
}

fn accepts_gzip(accept_encoding: Option<&str>) -> bool {
    let Some(raw) = accept_encoding else {
        return false;
    };
    for part in raw.split(',') {
        let mut pieces = part.split(';').map(str::trim);
        let Some(coding) = pieces.next() else {
            continue;
        };
        if !coding.eq_ignore_ascii_case("gzip") && !coding.eq_ignore_ascii_case("x-gzip") {
            continue;
        }
        let mut q = 1.0_f32;
        let mut valid = true;
        for param in pieces {
            if let Some((k, v)) = param.split_once('=') {
                if k.trim().eq_ignore_ascii_case("q") {
                    match v.trim().parse::<f32>() {
                        Ok(parsed) if parsed.is_finite() && (0.0..=1.0).contains(&parsed) => {
                            q = parsed;
                        }
                        _ => valid = false,
                    }
                }
            }
        }
        if valid && q > 0.0 {
            return true;
        }
    }
    false
}

fn is_compressible_content_type(content_type: Option<&str>) -> bool {
    let Some(raw) = content_type else {
        return false;
    };
    let mime = raw.split(';').next().unwrap_or("").trim();
    if mime.eq_ignore_ascii_case("text/event-stream") {
        return false;
    }
    let lower = mime.to_ascii_lowercase();
    if lower.starts_with("image/") || lower.starts_with("font/") {
        return false;
    }
    lower.starts_with("text/")
        || matches!(
            lower.as_str(),
            "application/json"
                | "application/javascript"
                | "application/xml"
                | "application/wasm"
                | "application/xhtml+xml"
        )
}

fn append_vary_accept_encoding(headers: &mut HeaderMap) {
    let existing = headers
        .get_all(header::VARY)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect::<Vec<_>>()
        .join(", ");
    if existing
        .split(',')
        .any(|item| item.trim().eq_ignore_ascii_case("accept-encoding"))
    {
        return;
    }
    let next = if existing.is_empty() {
        "Accept-Encoding".to_string()
    } else {
        format!("{existing}, Accept-Encoding")
    };
    if let Ok(val) = HeaderValue::from_str(&next) {
        headers.insert(header::VARY, val);
    }
}

fn rewrite_etag_for_gzip(headers: &mut HeaderMap) {
    let Some(etag) = headers
        .get(header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .map(ToString::to_string)
    else {
        return;
    };
    let inner = etag.strip_prefix("W/").unwrap_or(&etag).trim_matches('"');
    if inner.is_empty() || inner.ends_with("-gzip") {
        return;
    }
    if let Ok(val) = HeaderValue::from_str(&format!("W/\"{inner}-gzip\"")) {
        headers.insert(header::ETAG, val);
    }
}

/// 从 PEM 证书链与私钥文件加载 `tokio_rustls::TlsAcceptor`（强制 HTTP/1.1 ALPN）。
pub(crate) fn load_tls_acceptor(cert_path: &Path, key_path: &Path) -> Result<TlsAcceptor, String> {
    let cert_iter = CertificateDer::pem_file_iter(cert_path).map_err(|e| {
        format!(
            "failed to open TLS certificate '{}': {e}",
            cert_path.display()
        )
    })?;
    let mut certs = Vec::new();
    for item in cert_iter {
        let cert = item.map_err(|e| {
            format!(
                "failed to parse TLS certificate '{}': {e}",
                cert_path.display()
            )
        })?;
        certs.push(cert);
    }
    if certs.is_empty() {
        return Err(format!(
            "TLS certificate file '{}' contains no PEM certificates",
            cert_path.display()
        ));
    }

    let key = PrivateKeyDer::from_pem_file(key_path).map_err(|e| {
        format!(
            "failed to load TLS private key '{}': {e}",
            key_path.display()
        )
    })?;

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut tls_cfg = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("failed to configure TLS protocol versions: {e}"))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| format!("invalid TLS certificate/key pair: {e}"))?;
    tls_cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(tls_cfg)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn rate_limiter_enforces_cap_and_bounds_memory() {
        let limiter = AuthRateLimiter::new(2, Duration::from_secs(60));
        let ip = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1));
        assert!(limiter.check_allowed(ip).is_ok());
        limiter.record_failure(ip);
        assert!(limiter.check_allowed(ip).is_ok());
        limiter.record_failure(ip);
        assert!(limiter.check_allowed(ip).is_err());

        for i in 0..5000u32 {
            let synth = IpAddr::V4(Ipv4Addr::from(0x0A00_0000 | i));
            limiter.record_failure(synth);
        }
        assert!(limiter.tracked_len() <= MAX_AUTH_RATE_LIMIT_KEYS);
    }

    #[test]
    fn origin_matches_host_handles_default_ports_and_ipv6() {
        assert!(origin_matches_host(
            "https://example.com",
            "example.com",
            true
        ));
        assert!(origin_matches_host(
            "https://example.com",
            "example.com:443",
            true
        ));
        assert!(origin_matches_host(
            "http://[::1]:8787",
            "[::1]:8787",
            false
        ));
        assert!(!origin_matches_host(
            "http://example.com",
            "example.com",
            true
        ));
        assert!(!origin_matches_host(
            "https://evil@example.com",
            "example.com",
            true
        ));
        assert!(!origin_matches_host(
            "https://example.com/path",
            "example.com",
            true
        ));
    }

    #[test]
    fn request_id_validation_and_generation() {
        assert!(is_valid_request_id("abc-123_XYZ.9"));
        assert!(!is_valid_request_id(""));
        assert!(!is_valid_request_id("has space"));
        assert!(!is_valid_request_id(&"a".repeat(65)));

        let mut headers = HeaderMap::new();
        headers.insert("x-request-id", HeaderValue::from_static("req_ok-1"));
        assert_eq!(resolve_request_id(&headers), "req_ok-1");

        headers.insert("x-request-id", HeaderValue::from_static("bad/id"));
        let generated = resolve_request_id(&headers);
        assert!(generated.starts_with("req-"));
        assert!(is_valid_request_id(&generated));
    }

    #[test]
    fn gzip_skips_sse_small_bodies_and_q0_and_compresses_large_json() {
        assert!(accepts_gzip(Some("br, gzip, deflate")));
        assert!(!accepts_gzip(Some("gzip;q=0")));
        assert!(!accepts_gzip(Some("br, deflate")));

        let large_json = format!("{{\"data\":\"{}\"}}", "pony".repeat(512));
        let resp = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
            .header(header::ETAG, "W/\"123-456\"")
            .body(ServerBody::Static(Some(Bytes::from(large_json))))
            .unwrap();
        let compressed = maybe_compress_response(Some("gzip"), &Method::GET, resp);
        assert_eq!(
            compressed.headers().get(header::CONTENT_ENCODING).unwrap(),
            "gzip"
        );
        assert_eq!(
            compressed.headers().get(header::ETAG).unwrap(),
            "W/\"123-456-gzip\""
        );
        assert!(compressed
            .headers()
            .get(header::VARY)
            .unwrap()
            .to_str()
            .unwrap()
            .contains("Accept-Encoding"));

        // SSE content-type must never be compressed
        let sse = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
            .body(ServerBody::Static(Some(Bytes::from(
                "data: x\n\n".repeat(300),
            ))))
            .unwrap();
        let sse_out = maybe_compress_response(Some("gzip"), &Method::GET, sse);
        assert!(sse_out.headers().get(header::CONTENT_ENCODING).is_none());
    }

    #[test]
    fn rate_limiter_normalizes_ipv6_and_prefers_evicting_unlocked_buckets() {
        let v4 = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
        let mapped = IpAddr::V6(Ipv4Addr::new(10, 0, 0, 1).to_ipv6_mapped());
        assert_eq!(normalize_client_ip(mapped), v4);

        let v6_a: IpAddr = "2001:db8:abcd:1234::1".parse().unwrap();
        let v6_b: IpAddr = "2001:db8:abcd:1234::9999".parse().unwrap();
        assert_eq!(normalize_client_ip(v6_a), normalize_client_ip(v6_b));

        let fast = AuthRateLimiter::new(1, Duration::from_millis(20));
        fast.record_failure(v4);
        assert!(fast.check_allowed(v4).is_err());
        std::thread::sleep(Duration::from_millis(30));
        assert!(fast.check_allowed(v4).is_ok());

        let mut limiter = AuthRateLimiter::new(2, Duration::from_secs(60));
        limiter.max_keys = 2;
        let locked_ip = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
        let unlocked_ip = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2));
        let third_ip = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 3));
        limiter.record_failure(locked_ip);
        limiter.record_failure(locked_ip);
        assert!(limiter.check_allowed(locked_ip).is_err());
        limiter.record_failure(unlocked_ip);
        limiter.record_failure(third_ip);
        assert!(limiter.check_allowed(locked_ip).is_err());
    }

    #[test]
    fn gzip_handles_small_body_head_204_304_and_non_compressible_types() {
        let small =
            crate::http_server::json_response(StatusCode::OK, &serde_json::json!({"ok": true}));
        let out = maybe_compress_response(Some("gzip"), &Method::GET, small);
        assert!(out.headers().get(header::CONTENT_ENCODING).is_none());
        assert!(out.headers().get(header::VARY).is_none());

        let big = crate::http_server::json_response(
            StatusCode::OK,
            &serde_json::json!({"data": "x".repeat(2048)}),
        );
        let out_plain = maybe_compress_response(None, &Method::GET, big);
        assert!(out_plain.headers().get(header::CONTENT_ENCODING).is_none());
        assert_eq!(
            out_plain
                .headers()
                .get(header::VARY)
                .and_then(|v| v.to_str().ok()),
            Some("Accept-Encoding")
        );

        let big_head = crate::http_server::json_response(
            StatusCode::OK,
            &serde_json::json!({"data": "x".repeat(2048)}),
        );
        let out_head = maybe_compress_response(Some("gzip"), &Method::HEAD, big_head);
        assert!(out_head.headers().get(header::CONTENT_ENCODING).is_none());

        let not_mod = Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(header::ETAG, r#"W/"123-456""#)
            .body(ServerBody::Static(None))
            .unwrap();
        let out_304 = maybe_compress_response(Some("gzip"), &Method::GET, not_mod);
        assert_eq!(
            out_304
                .headers()
                .get(header::VARY)
                .and_then(|v| v.to_str().ok()),
            Some("Accept-Encoding")
        );
        assert_eq!(
            out_304
                .headers()
                .get(header::ETAG)
                .and_then(|v| v.to_str().ok()),
            Some(r#"W/"123-456-gzip""#)
        );

        let img = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "image/png")
            .body(ServerBody::Static(Some(Bytes::from(vec![0u8; 2048]))))
            .unwrap();
        let out_img = maybe_compress_response(Some("gzip"), &Method::GET, img);
        assert!(out_img.headers().get(header::CONTENT_ENCODING).is_none());
    }

    #[test]
    fn check_cswsh_for_ticket_ws_enforces_origin_when_present() {
        let web_auth =
            WebAuthState::new(vec!["https://allowed.example".to_string()], false, false);

        // 1. 无 Origin 请求头 -> 非浏览器原生客户端放行
        let no_origin = HeaderMap::new();
        assert!(check_cswsh_for_ticket_ws(&no_origin, false, &web_auth).is_ok());

        // 2. 恶意跨站 Origin -> 拒绝 403
        let mut evil = HeaderMap::new();
        evil.insert(header::HOST, HeaderValue::from_static("127.0.0.1:8787"));
        evil.insert(header::ORIGIN, HeaderValue::from_static("https://evil.example"));
        let err = check_cswsh_for_ticket_ws(&evil, false, &web_auth).unwrap_err();
        assert_eq!(err.status(), StatusCode::FORBIDDEN);

        // 3. "null" Origin -> 拒绝 403
        let mut null_origin = HeaderMap::new();
        null_origin.insert(header::HOST, HeaderValue::from_static("127.0.0.1:8787"));
        null_origin.insert(header::ORIGIN, HeaderValue::from_static("null"));
        let err = check_cswsh_for_ticket_ws(&null_origin, false, &web_auth).unwrap_err();
        assert_eq!(err.status(), StatusCode::FORBIDDEN);

        // 4. 重复 Origin -> 拒绝 403
        let mut dup_origin = HeaderMap::new();
        dup_origin.insert(header::HOST, HeaderValue::from_static("127.0.0.1:8787"));
        dup_origin.append(
            header::ORIGIN,
            HeaderValue::from_static("http://127.0.0.1:8787"),
        );
        dup_origin.append(
            header::ORIGIN,
            HeaderValue::from_static("http://127.0.0.1:8787"),
        );
        let err = check_cswsh_for_ticket_ws(&dup_origin, false, &web_auth).unwrap_err();
        assert_eq!(err.status(), StatusCode::FORBIDDEN);

        // 5. 同源 Origin -> 放行
        let mut same_origin = HeaderMap::new();
        same_origin.insert(header::HOST, HeaderValue::from_static("127.0.0.1:8787"));
        same_origin.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://127.0.0.1:8787"),
        );
        assert!(check_cswsh_for_ticket_ws(&same_origin, false, &web_auth).is_ok());

        // 6. CORS 白名单 Origin -> 放行
        let mut cors_origin = HeaderMap::new();
        cors_origin.insert(header::HOST, HeaderValue::from_static("127.0.0.1:8787"));
        cors_origin.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://allowed.example"),
        );
        assert!(check_cswsh_for_ticket_ws(&cors_origin, false, &web_auth).is_ok());
    }
}
