//! S3/MinIO 兼容对象存储适配器（实现 `BlobPort`）。
//!
//! 安全与可靠性设计：
//! - 严格 URL 与 SSRF 校验：拒绝非 http/https、userinfo、查询串、fragment、非根路径；
//!   默认拒绝私网/回环/链路本地/云元数据/NAT64/保留段 IP 与尾随点本地域名（含 DNS 解析后逐 IP 复验），
//!   仅当显式 `allow_private_endpoints = true` 时放行本地 MinIO/mock；
//! - 强制 `MAX_BLOB_SIZE_BYTES`（32 MiB）上传与下载上限，状态行、响应头与 chunk 长度行均使用流式有界读取，杜绝单行 OOM 与预分配放大；
//! - 构造期 fail-fast 校验 `region`、成对凭据、防 CRLF 注入与当前轻量无 TLS 传输边界；
//! - `get()` 回读后强制复验 SHA-256，防止远端静默损坏或篡改；
//! - 手写 `Debug` 脱敏 `secret_access_key`。
//!
//! 注意：`BlobPort` 为同步阻塞 I/O 接口，若在异步运行时（如 Tokio）中调用，请通过 `spawn_blocking` 隔离。

use crate::storage_port::{
    compute_sha256_hex, is_valid_sha256_hex, BlobPort, BlobRef, MAX_BLOB_SIZE_BYTES,
};
use sha2::{Digest, Sha256};
use std::fmt;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;
use url::Url;

const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;
const MAX_CHUNK_LINE_BYTES: usize = 4 * 1024;
const DEFAULT_S3_TIMEOUT: Duration = Duration::from_secs(15);

/// S3/MinIO 兼容存储配置（手写 `Debug` 脱敏密钥）。
#[derive(Clone)]
pub struct S3CompatibleConfig {
    pub endpoint: String,
    pub bucket: String,
    pub prefix: String,
    pub region: String,
    pub access_key_id: Option<String>,
    pub secret_access_key: Option<String>,
    /// 默认 `false`（fail-closed SSRF 防护）；仅本地 MinIO / 集成测试显式开启。
    pub allow_private_endpoints: bool,
    pub timeout: Duration,
}

impl fmt::Debug for S3CompatibleConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3CompatibleConfig")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .field("prefix", &self.prefix)
            .field("region", &self.region)
            .field("access_key_id", &self.access_key_id)
            .field(
                "secret_access_key",
                &self.secret_access_key.as_ref().map(|_| "[REDACTED]"),
            )
            .field("allow_private_endpoints", &self.allow_private_endpoints)
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl S3CompatibleConfig {
    #[must_use]
    pub fn new(endpoint: impl Into<String>, bucket: impl Into<String>) -> Self {
        Self {
            endpoint: endpoint.into(),
            bucket: bucket.into(),
            prefix: "blobs/".to_string(),
            region: "us-east-1".to_string(),
            access_key_id: None,
            secret_access_key: None,
            allow_private_endpoints: false,
            timeout: DEFAULT_S3_TIMEOUT,
        }
    }

    #[must_use]
    pub fn with_allow_private_endpoints(mut self, allow: bool) -> Self {
        self.allow_private_endpoints = allow;
        self
    }

    #[must_use]
    pub fn with_credentials(
        mut self,
        access_key_id: impl Into<String>,
        secret_access_key: impl Into<String>,
    ) -> Self {
        self.access_key_id = Some(access_key_id.into());
        self.secret_access_key = Some(secret_access_key.into());
        self
    }

    #[must_use]
    pub fn with_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.prefix = prefix.into();
        self
    }
}

/// 已通过 URL 与 SSRF 策略校验的远端目标。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedS3Endpoint {
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub host_header: String,
}

/// 严格校验 S3 Endpoint URL 与 SSRF 防护策略。
pub fn validate_s3_endpoint(
    raw_url: &str,
    allow_private_endpoints: bool,
) -> Result<ValidatedS3Endpoint, String> {
    let parsed = Url::parse(raw_url.trim())
        .map_err(|err| format!("invalid S3 endpoint `{raw_url}`: {err}"))?;
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return Err(format!(
            "unsupported S3 endpoint scheme `{scheme}` (expected http or https)"
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("S3 endpoint URL must not contain embedded userinfo credentials".to_string());
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("S3 endpoint URL must not contain query or fragment".to_string());
    }
    let path = parsed.path();
    if !path.is_empty() && path != "/" {
        return Err(format!(
            "S3 endpoint URL must use root path `/` only, got `{path}`"
        ));
    }
    let host_raw = parsed
        .host_str()
        .ok_or_else(|| "S3 endpoint URL missing host".to_string())?;
    let connect_host = host_raw
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();

    if !allow_private_endpoints {
        if is_forbidden_hostname(&connect_host) {
            return Err(format!(
                "SSRF guard blocked private/local S3 endpoint host `{connect_host}`"
            ));
        }
        if let Ok(ip) = connect_host.parse::<IpAddr>() {
            if is_non_public_ip(ip) {
                return Err(format!(
                    "SSRF guard blocked non-public S3 endpoint IP `{ip}`"
                ));
            }
        }
    }

    let default_port = if scheme == "https" { 443 } else { 80 };
    let port = parsed.port().unwrap_or(default_port);
    let formatted_host = if connect_host.contains(':') {
        format!("[{connect_host}]")
    } else {
        connect_host.clone()
    };
    // 按 AWS SigV4 与 HTTP/1.1 规范：默认端口（80/443）不拼接进 Host 头。
    let host_header = if port == default_port {
        formatted_host
    } else {
        format!("{formatted_host}:{port}")
    };

    Ok(ValidatedS3Endpoint {
        scheme: scheme.to_string(),
        host: connect_host,
        port,
        host_header,
    })
}

fn is_forbidden_hostname(host: &str) -> bool {
    let lower = host.trim_end_matches('.').to_ascii_lowercase();
    lower.is_empty()
        || lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower.ends_with(".internal")
        || lower == "metadata.google.internal"
}

fn is_non_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_non_public_v4(v4),
        IpAddr::V6(v6) => is_non_public_v6(v6),
    }
}

fn is_non_public_v4(ip: Ipv4Addr) -> bool {
    let oct = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_unspecified()
        || ip.is_multicast()
        // 0.0.0.0/8, 100.64.0.0/10 CGNAT, 169.254.0.0/16 metadata,
        // 192.0.0.0/24 IETF, 198.18.0.0/15 benchmark, 240.0.0.0/4 reserved
        || oct[0] == 0
        || (oct[0] == 100 && (oct[1] & 0b1100_0000) == 64)
        || (oct[0] == 169 && oct[1] == 254)
        || (oct[0] == 192 && oct[1] == 0 && oct[2] == 0)
        || (oct[0] == 198 && (oct[1] == 18 || oct[1] == 19))
        || oct[0] >= 240
}

fn is_non_public_v6(ip: Ipv6Addr) -> bool {
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return is_non_public_v4(mapped);
    }
    let seg = ip.segments();
    // NAT64 well-known prefix 64:ff9b::/96 and local-use 64:ff9b:1::/48
    let is_nat64 = (seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2] == 0 && seg[3] == 0 && seg[4] == 0 && seg[5] == 0)
        || (seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2] == 0x0001);
    // Deprecated IPv4-compatible ::a.b.c.d
    let is_v4_compat = seg[0] == 0 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0 && seg[4] == 0 && seg[5] == 0;
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || is_nat64
        || is_v4_compat
        // fc00::/7 Unique Local, fe80::/10 Link-Local, fec0::/10 Site-Local, 2002::/16 6to4, 2001::/32 Teredo
        || (seg[0] & 0xfe00) == 0xfc00
        || (seg[0] & 0xffc0) == 0xfe80
        || (seg[0] & 0xffc0) == 0xfec0
        || seg[0] == 0x2002
        || (seg[0] == 0x2001 && seg[1] == 0x0000)
}

fn validate_bucket(bucket: &str) -> Result<(), String> {
    if bucket.len() < 3 || bucket.len() > 63 {
        return Err("S3 bucket name must be 3..=63 characters".to_string());
    }
    if bucket.contains("..")
        || !bucket
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
    {
        return Err(format!("invalid S3 bucket name `{bucket}`"));
    }
    Ok(())
}

fn validate_region(region: &str) -> Result<(), String> {
    if region.is_empty() || region.len() > 64 {
        return Err("S3 region must be 1..=64 characters".to_string());
    }
    if !region
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(format!("invalid S3 region `{region}`"));
    }
    Ok(())
}

fn validate_credentials(
    access_key_id: Option<&str>,
    secret_access_key: Option<&str>,
) -> Result<(), String> {
    match (access_key_id, secret_access_key) {
        (None, None) => Ok(()),
        (Some(ak), Some(sk)) => {
            if ak.is_empty() || sk.is_empty() {
                return Err("S3 access_key_id and secret_access_key must be non-empty".to_string());
            }
            if !ak
                .bytes()
                .all(|b| (0x21..=0x7e).contains(&b) && b != b'/' && b != b',')
            {
                return Err("S3 access_key_id contains forbidden characters".to_string());
            }
            if !sk.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
                return Err("S3 secret_access_key contains forbidden characters".to_string());
            }
            Ok(())
        }
        _ => Err("S3 access_key_id and secret_access_key must be configured together".to_string()),
    }
}

fn validate_content_type(ct: &str) -> Result<String, String> {
    let trimmed = ct.trim();
    if trimmed.is_empty() {
        return Ok("application/octet-stream".to_string());
    }
    if trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("content_type contains forbidden control characters".to_string());
    }
    Ok(trimmed.to_string())
}

fn normalize_prefix(prefix: &str) -> Result<String, String> {
    let trimmed = prefix.trim_matches('/');
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.contains("..")
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/'))
    {
        return Err(format!("invalid S3 object prefix `{prefix}`"));
    }
    Ok(format!("{trimmed}/"))
}

/// S3/MinIO 兼容对象存储实现（Path-Style HTTP/1.1 + SHA-256 内容寻址与回读校验）。
pub struct S3CompatibleBlobStore {
    endpoint: ValidatedS3Endpoint,
    config: S3CompatibleConfig,
    normalized_prefix: String,
}

impl fmt::Debug for S3CompatibleBlobStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3CompatibleBlobStore")
            .field("endpoint", &self.endpoint)
            .field("config", &self.config)
            .field("normalized_prefix", &self.normalized_prefix)
            .finish()
    }
}

impl S3CompatibleBlobStore {
    pub fn new(config: S3CompatibleConfig) -> Result<Self, String> {
        let endpoint = validate_s3_endpoint(&config.endpoint, config.allow_private_endpoints)?;
        if endpoint.scheme != "http" {
            return Err(
                "lightweight remote-storage S3 client supports http:// directly (terminate TLS via local proxy)"
                    .to_string(),
            );
        }
        validate_bucket(&config.bucket)?;
        validate_region(&config.region)?;
        validate_credentials(
            config.access_key_id.as_deref(),
            config.secret_access_key.as_deref(),
        )?;
        let normalized_prefix = normalize_prefix(&config.prefix)?;
        Ok(Self {
            endpoint,
            config,
            normalized_prefix,
        })
    }

    /// 构造内容寻址对象路径：`/<bucket>/<prefix><sha[0..2]>/<sha>`。
    fn object_path(&self, sha256: &str) -> Result<String, String> {
        if !is_valid_sha256_hex(sha256) {
            return Err("invalid blob sha256 identifier".to_string());
        }
        Ok(format!(
            "/{}/{}{}/{}",
            self.config.bucket,
            self.normalized_prefix,
            &sha256[..2],
            sha256
        ))
    }

    fn resolve_and_connect(&self) -> Result<TcpStream, String> {
        let addrs: Vec<SocketAddr> = (self.endpoint.host.as_str(), self.endpoint.port)
            .to_socket_addrs()
            .map_err(|err| format!("failed to resolve S3 host `{}`: {err}", self.endpoint.host))?
            .collect();
        if addrs.is_empty() {
            return Err(format!(
                "S3 host `{}` resolved to no addresses",
                self.endpoint.host
            ));
        }
        if !self.config.allow_private_endpoints {
            for addr in &addrs {
                if is_non_public_ip(addr.ip()) {
                    return Err(format!(
                        "SSRF guard blocked resolved non-public IP `{}` for host `{}`",
                        addr.ip(),
                        self.endpoint.host
                    ));
                }
            }
        }
        let mut last_err = None;
        for addr in addrs {
            match TcpStream::connect_timeout(&addr, self.config.timeout) {
                Ok(stream) => {
                    stream
                        .set_read_timeout(Some(self.config.timeout))
                        .map_err(|err| format!("failed to set S3 read timeout: {err}"))?;
                    stream
                        .set_write_timeout(Some(self.config.timeout))
                        .map_err(|err| format!("failed to set S3 write timeout: {err}"))?;
                    return Ok(stream);
                }
                Err(err) => last_err = Some(err),
            }
        }
        Err(format!(
            "failed to connect to S3 endpoint {}: {}",
            self.endpoint.host_header,
            last_err.map_or_else(|| "no reachable address".to_string(), |e| e.to_string())
        ))
    }

    fn send_http(
        &self,
        method: &str,
        path: &str,
        content_type: Option<&str>,
        payload: &[u8],
        expect_body: bool,
    ) -> Result<(u16, Vec<u8>), String> {
        let mut stream = self.resolve_and_connect()?;
        let payload_sha256 = compute_sha256_hex(payload);

        let mut req = String::with_capacity(256);
        req.push_str(&format!("{method} {path} HTTP/1.1\r\n"));
        req.push_str(&format!("Host: {}\r\n", self.endpoint.host_header));
        req.push_str("Connection: close\r\n");
        if method == "PUT" || !payload.is_empty() {
            req.push_str(&format!("Content-Length: {}\r\n", payload.len()));
        }
        req.push_str(&format!("x-amz-content-sha256: {payload_sha256}\r\n"));
        if let Some(ct) = content_type {
            req.push_str(&format!("Content-Type: {ct}\r\n"));
        }
        if let (Some(ak), Some(sk)) = (
            self.config.access_key_id.as_deref(),
            self.config.secret_access_key.as_deref(),
        ) {
            let now = chrono::Utc::now();
            let date_stamp = now.format("%Y%m%d").to_string();
            let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
            let auth_header = build_sigv4_authorization(
                method,
                path,
                &self.endpoint.host_header,
                &payload_sha256,
                &self.config.region,
                &date_stamp,
                &amz_date,
                ak,
                sk,
            );
            req.push_str(&format!("x-amz-date: {amz_date}\r\n"));
            req.push_str(&format!("Authorization: {auth_header}\r\n"));
        }
        req.push_str("\r\n");

        stream
            .write_all(req.as_bytes())
            .and_then(|()| stream.write_all(payload))
            .and_then(|()| stream.flush())
            .map_err(|err| format!("S3 HTTP write failed: {err}"))?;

        read_bounded_http_response(stream, expect_body, MAX_BLOB_SIZE_BYTES)
    }
}

impl BlobPort for S3CompatibleBlobStore {
    fn put(&self, bytes: &[u8], content_type: &str) -> Result<BlobRef, String> {
        if bytes.len() > MAX_BLOB_SIZE_BYTES {
            return Err(format!(
                "blob exceeds maximum size of {MAX_BLOB_SIZE_BYTES} bytes"
            ));
        }
        let ct = validate_content_type(content_type)?;
        let sha256 = compute_sha256_hex(bytes);
        let path = self.object_path(&sha256)?;
        let (status, _) = self.send_http("PUT", &path, Some(&ct), bytes, false)?;
        if !(200..300).contains(&status) {
            return Err(format!("S3 PUT `{path}` failed with HTTP {status}"));
        }
        let size_bytes = u64::try_from(bytes.len())
            .map_err(|_| "blob size exceeds u64::MAX".to_string())?;
        Ok(BlobRef {
            blob_id: format!("sha256:{sha256}"),
            sha256,
            size_bytes,
            content_type: ct,
        })
    }

    fn get(&self, sha256: &str) -> Result<Option<Vec<u8>>, String> {
        let path = self.object_path(sha256)?;
        let (status, body) = self.send_http("GET", &path, None, &[], true)?;
        if status == 404 {
            return Ok(None);
        }
        if !(200..300).contains(&status) {
            return Err(format!("S3 GET `{path}` failed with HTTP {status}"));
        }
        if body.len() > MAX_BLOB_SIZE_BYTES {
            return Err(format!(
                "S3 blob {sha256} exceeds maximum size of {MAX_BLOB_SIZE_BYTES} bytes"
            ));
        }
        if compute_sha256_hex(&body) != sha256 {
            return Err(format!("S3 blob integrity mismatch for {sha256}"));
        }
        Ok(Some(body))
    }

    /// 删除指定内容寻址对象；注意标准 AWS S3 对不存在的对象可能返回 204（此处视 2xx 为 `true`、404 为 `false`）。
    fn delete(&self, sha256: &str) -> Result<bool, String> {
        let path = self.object_path(sha256)?;
        let (status, _) = self.send_http("DELETE", &path, None, &[], false)?;
        if status == 404 {
            return Ok(false);
        }
        if (200..300).contains(&status) {
            return Ok(true);
        }
        Err(format!("S3 DELETE `{path}` failed with HTTP {status}"))
    }

    fn exists(&self, sha256: &str) -> Result<bool, String> {
        let path = self.object_path(sha256)?;
        let (status, _) = self.send_http("HEAD", &path, None, &[], false)?;
        if status == 404 {
            return Ok(false);
        }
        if (200..300).contains(&status) {
            return Ok(true);
        }
        Err(format!("S3 HEAD `{path}` failed with HTTP {status}"))
    }
}

/// 严格有界读取单行（至 `\n` 或达到 `max_len` 立即拒绝），防止无 `\n` 流式 OOM。
fn read_bounded_line<R: BufRead>(reader: &mut R, max_len: usize) -> Result<String, String> {
    if max_len == 0 {
        return Err("HTTP line exceeds remaining header budget".to_string());
    }
    let mut buf = Vec::new();
    let limit = u64::try_from(max_len.saturating_add(1)).unwrap_or(u64::MAX);
    let n = reader
        .take(limit)
        .read_until(b'\n', &mut buf)
        .map_err(|err| format!("failed to read bounded HTTP line: {err}"))?;
    if n == 0 {
        return Ok(String::new());
    }
    if buf.len() > max_len || !buf.ends_with(b"\n") {
        return Err(format!("HTTP line exceeds bounded limit ({max_len} bytes)"));
    }
    String::from_utf8(buf).map_err(|err| format!("HTTP line is not valid UTF-8: {err}"))
}

fn read_bounded_http_response(
    stream: TcpStream,
    expect_body: bool,
    max_body_bytes: usize,
) -> Result<(u16, Vec<u8>), String> {
    let mut reader = BufReader::new(stream);
    let mut remaining_header_budget = MAX_HTTP_HEADER_BYTES;

    let status_line = read_bounded_line(&mut reader, remaining_header_budget)?;
    if status_line.is_empty() {
        return Err("unexpected EOF reading S3 HTTP status line".to_string());
    }
    remaining_header_budget = remaining_header_budget.saturating_sub(status_line.len());

    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| format!("malformed S3 HTTP status line: `{status_line}`"))?
        .parse()
        .map_err(|_| format!("invalid S3 HTTP status code in `{status_line}`"))?;

    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    loop {
        let line = read_bounded_line(&mut reader, remaining_header_budget)?;
        if line.is_empty() {
            return Err("unexpected EOF reading S3 HTTP headers".to_string());
        }
        remaining_header_budget = remaining_header_budget.saturating_sub(line.len());
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                let parsed = v
                    .trim()
                    .parse::<usize>()
                    .map_err(|_| format!("invalid Content-Length `{}`", v.trim()))?;
                if let Some(prev) = content_length {
                    if prev != parsed {
                        return Err("conflicting duplicate Content-Length headers".to_string());
                    }
                }
                content_length = Some(parsed);
            } else if k.eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            }
        }
    }

    if !expect_body {
        return Ok((status, Vec::new()));
    }
    if is_chunked {
        let body = read_chunked_body(&mut reader, max_body_bytes)?;
        return Ok((status, body));
    }
    if let Some(len) = content_length {
        if len > max_body_bytes {
            return Err(format!(
                "S3 response body ({len} bytes) exceeds limit of {max_body_bytes} bytes"
            ));
        }
        // 流式渐进读取，避免按伪造大 Content-Length 预先一次性分配 32 MiB。
        let mut buf = Vec::new();
        let read_n = reader
            .take(u64::try_from(len).unwrap_or(u64::MAX))
            .read_to_end(&mut buf)
            .map_err(|err| format!("failed to read S3 response body: {err}"))?;
        if read_n != len {
            return Err(format!(
                "truncated S3 response body: expected {len} bytes, got {read_n}"
            ));
        }
        return Ok((status, buf));
    }
    let limit = u64::try_from(max_body_bytes.saturating_add(1)).unwrap_or(u64::MAX);
    let mut buf = Vec::new();
    reader
        .take(limit)
        .read_to_end(&mut buf)
        .map_err(|err| format!("failed to read S3 response body: {err}"))?;
    if buf.len() > max_body_bytes {
        return Err(format!(
            "S3 response body exceeds limit of {max_body_bytes} bytes"
        ));
    }
    Ok((status, buf))
}

fn read_chunked_body<R: BufRead>(reader: &mut R, max_bytes: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let size_line = read_bounded_line(reader, MAX_CHUNK_LINE_BYTES)?;
        if size_line.is_empty() {
            return Err("unexpected EOF in chunked S3 response".to_string());
        }
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(size_hex, 16)
            .map_err(|_| format!("invalid chunk size `{size_hex}`"))?;
        if chunk_len == 0 {
            break;
        }
        if out.len().saturating_add(chunk_len) > max_bytes {
            return Err(format!(
                "chunked S3 response exceeds limit of {max_bytes} bytes"
            ));
        }
        let read_n = reader
            .take(u64::try_from(chunk_len).unwrap_or(u64::MAX))
            .read_to_end(&mut out)
            .map_err(|err| format!("failed to read chunk payload: {err}"))?;
        if read_n != chunk_len {
            return Err("truncated chunk payload in S3 response".to_string());
        }
        let mut crlf = [0u8; 2];
        reader
            .read_exact(&mut crlf)
            .map_err(|err| format!("failed to read chunk CRLF: {err}"))?;
        if crlf != *b"\r\n" {
            return Err("malformed chunk terminator (expected CRLF)".to_string());
        }
    }
    Ok(out)
}

fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut block_key = [0u8; 64];
    if key.len() > 64 {
        let digest = Sha256::digest(key);
        block_key[..32].copy_from_slice(&digest);
    } else {
        block_key[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= block_key[i];
        opad[i] ^= block_key[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(msg);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    let out = outer.finalize();
    let mut res = [0u8; 32];
    res.copy_from_slice(&out);
    res
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// 按 AWS SigV4 规范生成 `Authorization` 头（抽离时间参数便于确定性测试向量验证）。
#[allow(clippy::too_many_arguments)]
pub fn build_sigv4_authorization(
    method: &str,
    canonical_uri: &str,
    host_header: &str,
    payload_sha256: &str,
    region: &str,
    date_stamp: &str,
    amz_date: &str,
    access_key: &str,
    secret_key: &str,
) -> String {
    let signed_headers = "host;x-amz-content-sha256;x-amz-date";
    let canonical_headers = format!(
        "host:{host_header}\nx-amz-content-sha256:{payload_sha256}\nx-amz-date:{amz_date}\n"
    );
    let canonical_request =
        format!("{method}\n{canonical_uri}\n\n{canonical_headers}\n{signed_headers}\n{payload_sha256}");
    let canonical_hash = compute_sha256_hex(canonical_request.as_bytes());
    let credential_scope = format!("{date_stamp}/{region}/s3/aws4_request");
    let string_to_sign =
        format!("AWS4-HMAC-SHA256\n{amz_date}\n{credential_scope}\n{canonical_hash}");

    let k_date = hmac_sha256(format!("AWS4{secret_key}").as_bytes(), date_stamp.as_bytes());
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, b"s3");
    let k_signing = hmac_sha256(&k_service, b"aws4_request");
    let sig = hex_lower(&hmac_sha256(&k_signing, string_to_sign.as_bytes()));

    format!(
        "AWS4-HMAC-SHA256 Credential={access_key}/{credential_scope}, SignedHeaders={signed_headers}, Signature={sig}"
    )
}
