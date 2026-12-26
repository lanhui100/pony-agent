//! Milestone 4 (`pony web`) 安全与弱网/传输加固集成测试：
//! - 按 IP 鉴权失败限流（401 -> 429 + Retry-After，有效鉴权不重置窗口，覆盖 exchange/connect/SSE ticket）
//! - Cookie 写请求 CSRF Origin / Sec-Fetch-Site 校验（含无效 Bearer 回退 Cookie 场景）
//! - X-Request-Id 合法透传 / 非法替换 / 自动生成
//! - Gzip 响应压缩（大响应压缩 + Vary + W/"...-gzip" 304 匹配，SSE 与 gzip;q=0 严格跳过）
//! - HTTP/1.1 Keep-Alive 单 TCP 连接复用
//! - 可选原生 TLS 证书成对校验与真实 HTTPS 握手

use flate2::read::GzDecoder;
use pony_agent_core::agent::control_plane::HostControlPlaneBuilder;
use pony_agent_core::agent::runtime::AgentRuntimeBuilder;
use pony_cli::http_server::{HttpControlPlaneServer, HttpServerConfig};
use std::io::Read;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

struct TempDir(PathBuf);
impl TempDir {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "pony-web-m4-{prefix}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("create tempdir");
        Self(dir)
    }
    fn path(&self) -> &std::path::Path {
        &self.0
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn build_plane() -> Arc<pony_agent_core::agent::control_plane::HostControlPlane> {
    let runtime = AgentRuntimeBuilder::new().build();
    Arc::new(HostControlPlaneBuilder::new().runtime(runtime).build())
}

struct RawResp {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl RawResp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn body_str(&self) -> String {
        String::from_utf8_lossy(&self.body).to_string()
    }
}

async fn send_raw(addr: SocketAddr, raw_req: &str) -> RawResp {
    let mut stream = TcpStream::connect(addr).await.expect("connect");
    stream.write_all(raw_req.as_bytes()).await.expect("write");
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.expect("read");
    parse_raw_http(&buf)
}

fn parse_raw_http(buf: &[u8]) -> RawResp {
    let split = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("http header/body separator");
    let head = String::from_utf8_lossy(&buf[..split]);
    let mut lines = head.split("\r\n");
    let status_line = lines.next().expect("status line");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("status u16");
    let mut headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    let body = buf[split + 4..].to_vec();
    RawResp {
        status,
        headers,
        body,
    }
}

fn extract_cookie_pair(resp: &RawResp) -> Option<String> {
    for (k, v) in &resp.headers {
        if k.eq_ignore_ascii_case("set-cookie") {
            if let Some(pair) = v.split(';').next() {
                return Some(pair.trim().to_string());
            }
        }
    }
    None
}

#[tokio::test]
async fn rate_limiter_blocks_brute_force_and_ignores_interleaved_success() {
    let cfg = HttpServerConfig::loopback(0)
        .with_bearer_token(Some("secret-token-m4".to_string()))
        .with_auth_rate_limit(3, Duration::from_secs(60));
    let handle = HttpControlPlaneServer::bind(build_plane(), cfg)
        .await
        .expect("bind");
    let addr = handle.local_addr();

    // 1. First failure via /v1/auth/exchange
    let body = r#"{"token":"wrong-1"}"#;
    let r1 = send_raw(
        addr,
        &format!(
            "POST /v1/auth/exchange HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ),
    )
    .await;
    assert_eq!(r1.status, 401);

    // 2. Interleaved valid request MUST NOT reset failure window
    let ok = send_raw(
        addr,
        &format!(
            "GET /v1/sessions HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer secret-token-m4\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(ok.status, 200);

    // 3. Second failure via /v1/auth/connect
    let connect_body = r#"{"token":"wrong-2","deviceName":"Phone"}"#;
    let r2 = send_raw(
        addr,
        &format!(
            "POST /v1/auth/connect HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{connect_body}",
            connect_body.len()
        ),
    )
    .await;
    assert_eq!(r2.status, 401);

    // 4. Third failure via invalid SSE ticket
    let r3 = send_raw(
        addr,
        &format!(
            "GET /v1/sessions/sess-1/events?ticket=bad-ticket HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(r3.status, 401);

    // 5. Fourth attempt triggers 429 Too Many Requests + Retry-After + X-Request-Id
    let r4 = send_raw(
        addr,
        &format!(
            "GET /v1/sessions HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer secret-token-m4\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(r4.status, 429);
    let retry_after: u64 = r4
        .header("retry-after")
        .expect("Retry-After header")
        .parse()
        .expect("numeric Retry-After");
    assert!(retry_after >= 1);
    assert!(r4.header("x-request-id").is_some());
    assert!(r4.body_str().contains("rate_limited"));

    handle.shutdown().await;
}

#[tokio::test]
async fn csrf_guards_cookie_mutations_including_invalid_bearer_fallback() {
    let cfg = HttpServerConfig::loopback(0)
        .with_bearer_token(Some("secret-csrf-m4".to_string()))
        .with_trust_proxy_proto(true)
        .with_cors_origins(vec!["https://trusted.example".to_string()]);
    let handle = HttpControlPlaneServer::bind(build_plane(), cfg)
        .await
        .expect("bind");
    let addr = handle.local_addr();

    // Exchange launch token over trusted HTTPS proxy to get __Host-pony_session cookie
    let ex_body = r#"{"token":"secret-csrf-m4"}"#;
    let ex = send_raw(
        addr,
        &format!(
            "POST /v1/auth/exchange HTTP/1.1\r\nHost: {addr}\r\nX-Forwarded-Proto: https\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{ex_body}",
            ex_body.len()
        ),
    )
    .await;
    assert_eq!(ex.status, 200);
    let cookie = extract_cookie_pair(&ex).expect("session cookie");
    assert!(cookie.starts_with("__Host-pony_session="));

    // 1. Cross-origin Origin header -> 403 csrf_origin_rejected
    let evil = send_raw(
        addr,
        &format!(
            "POST /v1/sessions HTTP/1.1\r\nHost: {addr}\r\nX-Forwarded-Proto: https\r\nCookie: {cookie}\r\nOrigin: https://evil.example\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
        ),
    )
    .await;
    assert_eq!(evil.status, 403);
    assert!(evil.body_str().contains("csrf_origin_rejected"));

    // 2. Origin: null -> 403
    let null_origin = send_raw(
        addr,
        &format!(
            "POST /v1/sessions HTTP/1.1\r\nHost: {addr}\r\nX-Forwarded-Proto: https\r\nCookie: {cookie}\r\nOrigin: null\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
        ),
    )
    .await;
    assert_eq!(null_origin.status, 403);

    // 3. No Origin + Sec-Fetch-Site: cross-site -> 403
    let sfs = send_raw(
        addr,
        &format!(
            "POST /v1/sessions HTTP/1.1\r\nHost: {addr}\r\nX-Forwarded-Proto: https\r\nCookie: {cookie}\r\nSec-Fetch-Site: cross-site\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
        ),
    )
    .await;
    assert_eq!(sfs.status, 403);

    // 4. Invalid Bearer falling back to valid Cookie with evil Origin -> MUST still reject 403
    let fallback = send_raw(
        addr,
        &format!(
            "POST /v1/sessions HTTP/1.1\r\nHost: {addr}\r\nX-Forwarded-Proto: https\r\nAuthorization: Bearer invalid-token\r\nCookie: {cookie}\r\nOrigin: https://evil.example\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
        ),
    )
    .await;
    assert_eq!(fallback.status, 403);

    // 5. Same-origin Origin matching Host -> 201 Created
    let same = send_raw(
        addr,
        &format!(
            "POST /v1/sessions HTTP/1.1\r\nHost: {addr}\r\nX-Forwarded-Proto: https\r\nCookie: {cookie}\r\nOrigin: https://{addr}\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
        ),
    )
    .await;
    assert_eq!(same.status, 201);

    // 6. Explicit CORS allowlist Origin -> 201 Created + exposes X-Request-Id
    let cors_ok = send_raw(
        addr,
        &format!(
            "POST /v1/sessions HTTP/1.1\r\nHost: {addr}\r\nX-Forwarded-Proto: https\r\nCookie: {cookie}\r\nOrigin: https://trusted.example\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
        ),
    )
    .await;
    assert_eq!(cors_ok.status, 201);
    assert_eq!(
        cors_ok.header("access-control-expose-headers"),
        Some("X-Request-Id")
    );

    // 7. Cookie GET with cross-origin Origin -> allowed (200)
    let get_ok = send_raw(
        addr,
        &format!(
            "GET /v1/sessions HTTP/1.1\r\nHost: {addr}\r\nX-Forwarded-Proto: https\r\nCookie: {cookie}\r\nOrigin: https://evil.example\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(get_ok.status, 200);

    // 7b. Cookie POST with neither Origin nor Sec-Fetch-Site -> fail-closed 403
    let missing_hdrs = send_raw(
        addr,
        &format!(
            "POST /v1/sessions HTTP/1.1\r\nHost: {addr}\r\nX-Forwarded-Proto: https\r\nCookie: {cookie}\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
        ),
    )
    .await;
    assert_eq!(missing_hdrs.status, 403);

    // 7c. Cookie DELETE with cross-origin Origin -> 403
    let del_evil = send_raw(
        addr,
        &format!(
            "DELETE /v1/auth/devices/dev-1 HTTP/1.1\r\nHost: {addr}\r\nX-Forwarded-Proto: https\r\nCookie: {cookie}\r\nOrigin: https://evil.example\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(del_evil.status, 403);

    // 8. Bearer POST with evil Origin -> allowed (201)
    let bearer_ok = send_raw(
        addr,
        &format!(
            "POST /v1/sessions HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer secret-csrf-m4\r\nOrigin: https://evil.example\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
        ),
    )
    .await;
    assert_eq!(bearer_ok.status, 201);

    handle.shutdown().await;
}

#[tokio::test]
async fn request_id_gzip_etag_and_sse_bypass_work_correctly() {
    let tmp = TempDir::new("test");
    std::fs::write(
        tmp.path().join("index.html"),
        "<html><body>ok</body></html>",
    )
    .expect("index");
    let big_js = "console.log('pony-web-m4-gzip-payload');\n".repeat(80);
    std::fs::write(tmp.path().join("app.js"), &big_js).expect("app.js");

    let cfg = HttpServerConfig::loopback(0)
        .with_bearer_token(Some("secret-gzip-m4".to_string()))
        .with_web_dir(Some(tmp.path().to_path_buf()));
    let handle = HttpControlPlaneServer::bind(build_plane(), cfg)
        .await
        .expect("bind");
    let addr = handle.local_addr();

    // 1. Valid X-Request-Id echoed verbatim
    let r_id = send_raw(
        addr,
        &format!(
            "GET /livez HTTP/1.1\r\nHost: {addr}\r\nX-Request-Id: trace_m4-01.ok\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(r_id.status, 200);
    assert_eq!(r_id.header("x-request-id"), Some("trace_m4-01.ok"));

    // 2. Invalid X-Request-Id sanitized (replaced with generated req-...)
    let r_bad_id = send_raw(
        addr,
        &format!(
            "GET /livez HTTP/1.1\r\nHost: {addr}\r\nX-Request-Id: bad id/slash\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    let gen_id = r_bad_id.header("x-request-id").expect("generated id");
    assert!(gen_id.starts_with("req-"));

    // 3. Gzip compression on large static asset + weak -gzip ETag + 304 match
    let gz_resp = send_raw(
        addr,
        &format!(
            "GET /app.js HTTP/1.1\r\nHost: {addr}\r\nAccept-Encoding: gzip, deflate\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(gz_resp.status, 200);
    assert_eq!(gz_resp.header("content-encoding"), Some("gzip"));
    assert!(gz_resp
        .header("vary")
        .unwrap_or("")
        .to_ascii_lowercase()
        .contains("accept-encoding"));
    let gz_etag = gz_resp.header("etag").expect("etag").to_string();
    assert!(gz_etag.starts_with("W/\"") && gz_etag.ends_with("-gzip\""));
    let mut decoder = GzDecoder::new(gz_resp.body.as_slice());
    let mut decoded = String::new();
    decoder.read_to_string(&mut decoded).expect("gunzip");
    assert_eq!(decoded, big_js);

    // Conditional GET with W/"...-gzip" returns 304 Not Modified
    let not_mod = send_raw(
        addr,
        &format!(
            "GET /app.js HTTP/1.1\r\nHost: {addr}\r\nAccept-Encoding: gzip\r\nIf-None-Match: {gz_etag}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(not_mod.status, 304);
    assert!(not_mod.header("content-encoding").is_none());
    assert!(not_mod
        .header("vary")
        .unwrap_or("")
        .to_ascii_lowercase()
        .contains("accept-encoding"));
    assert_eq!(not_mod.header("etag"), Some(gz_etag.as_str()));

    // HEAD request skips gzip
    let head_resp = send_raw(
        addr,
        &format!(
            "HEAD /app.js HTTP/1.1\r\nHost: {addr}\r\nAccept-Encoding: gzip\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(head_resp.status, 200);
    assert!(head_resp.header("content-encoding").is_none());

    // 4. Accept-Encoding: gzip;q=0 skips compression
    let q0 = send_raw(
        addr,
        &format!(
            "GET /app.js HTTP/1.1\r\nHost: {addr}\r\nAccept-Encoding: gzip;q=0\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(q0.status, 200);
    assert!(q0.header("content-encoding").is_none());
    assert!(q0
        .header("vary")
        .unwrap_or("")
        .to_ascii_lowercase()
        .contains("accept-encoding"));
    assert_eq!(q0.body_str(), big_js);

    // 5. SSE stream with Accept-Encoding: gzip is strictly NOT compressed
    let mut sse_stream = TcpStream::connect(addr).await.expect("connect sse");
    sse_stream
        .write_all(
            format!(
                "GET /v1/sessions/sess-gzip-check/events HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer secret-gzip-m4\r\nAccept-Encoding: gzip\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .expect("write sse");
    let mut sse_buf = vec![0u8; 2048];
    let n = tokio::time::timeout(Duration::from_secs(3), sse_stream.read(&mut sse_buf))
        .await
        .expect("sse timeout")
        .expect("sse read");
    let sse_head = String::from_utf8_lossy(&sse_buf[..n]);
    assert!(sse_head.contains("200 OK"));
    assert!(sse_head.to_ascii_lowercase().contains("text/event-stream"));
    assert!(!sse_head
        .to_ascii_lowercase()
        .contains("content-encoding: gzip"));
    assert!(sse_head.to_ascii_lowercase().contains("x-request-id:"));
    drop(sse_stream);

    handle.shutdown().await;
}

#[tokio::test]
async fn http1_keep_alive_reuses_single_tcp_connection() {
    let handle = HttpControlPlaneServer::bind(build_plane(), HttpServerConfig::loopback(0))
        .await
        .expect("bind");
    let addr = handle.local_addr();

    let mut stream = TcpStream::connect(addr).await.expect("connect");
    let req1 = format!(
        "GET /livez HTTP/1.1\r\nHost: {addr}\r\nConnection: keep-alive\r\nX-Request-Id: ka-1\r\n\r\n"
    );
    stream.write_all(req1.as_bytes()).await.expect("write 1");

    let mut buf1 = vec![0u8; 1024];
    let n1 = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut buf1))
        .await
        .expect("read1 timeout")
        .expect("read1");
    let s1 = String::from_utf8_lossy(&buf1[..n1]);
    assert!(s1.contains("200 OK"));
    assert!(s1.contains("ka-1"));

    // Send second request on the exact same TCP connection
    let req2 = format!(
        "GET /readyz HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nX-Request-Id: ka-2\r\n\r\n"
    );
    stream.write_all(req2.as_bytes()).await.expect("write 2");

    let mut buf2 = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), stream.read_to_end(&mut buf2))
        .await
        .expect("read2 timeout")
        .expect("read2");
    let s2 = String::from_utf8_lossy(&buf2);
    assert!(s2.contains("200 OK"));
    assert!(s2.contains("ka-2"));
    assert!(s2.contains("ready"));

    handle.shutdown().await;
}

#[tokio::test]
async fn tls_config_validation_is_fail_closed_and_serves_https_when_configured() {
    // 1. Cert without key & key without cert -> fail closed
    let bad_cfg_a = HttpServerConfig::loopback(0)
        .with_tls_paths(Some(PathBuf::from("/nonexistent/cert.pem")), None);
    let err_a = HttpControlPlaneServer::bind(build_plane(), bad_cfg_a)
        .await
        .expect_err("must reject cert without key");
    assert!(err_a.contains("tls_cert_path"));

    let bad_cfg_b = HttpServerConfig::loopback(0)
        .with_tls_paths(None, Some(PathBuf::from("/nonexistent/key.pem")));
    let err_b = HttpControlPlaneServer::bind(build_plane(), bad_cfg_b)
        .await
        .expect_err("must reject key without cert");
    assert!(err_b.contains("tls_key_path"));

    let tmp = TempDir::new("test");
    let corrupt_cert = tmp.path().join("corrupt.pem");
    let corrupt_key = tmp.path().join("corrupt.key");
    std::fs::write(&corrupt_cert, "not-a-pem").expect("write corrupt cert");
    std::fs::write(&corrupt_key, "not-a-key").expect("write corrupt key");
    let bad_pem_cfg =
        HttpServerConfig::loopback(0).with_tls_paths(Some(corrupt_cert), Some(corrupt_key));
    assert!(HttpControlPlaneServer::bind(build_plane(), bad_pem_cfg)
        .await
        .is_err());

    // 2. Generate ephemeral self-signed cert via openssl and assert live HTTPS handshake
    let cert_path = tmp.path().join("cert.pem");
    let key_path = tmp.path().join("key.pem");
    let openssl_out = std::process::Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-keyout",
            key_path.to_str().expect("key str"),
            "-out",
            cert_path.to_str().expect("cert str"),
            "-days",
            "1",
            "-nodes",
            "-subj",
            "/CN=127.0.0.1",
            "-addext",
            "subjectAltName=IP:127.0.0.1,DNS:localhost",
        ])
        .output()
        .expect("openssl must be installed to run TLS integration test");
    assert!(
        openssl_out.status.success(),
        "openssl failed: {}",
        String::from_utf8_lossy(&openssl_out.stderr)
    );

    let cfg = HttpServerConfig::loopback(0)
        .with_bearer_token(Some("secret-tls-m4".to_string()))
        .with_tls_paths(Some(cert_path), Some(key_path));
    let handle = HttpControlPlaneServer::bind(build_plane(), cfg)
        .await
        .expect("bind TLS server");
    let addr = handle.local_addr();

    // Verify HTTPS /v1/auth/exchange on a blocking worker with --noproxy '*'
    let url = format!("https://{addr}/v1/auth/exchange");
    let curl_out = tokio::task::spawn_blocking(move || {
        std::process::Command::new("curl")
            .args([
                "--noproxy",
                "*",
                "--max-time",
                "5",
                "-sk",
                "-i",
                "-X",
                "POST",
                "-H",
                "Content-Type: application/json",
                "-d",
                r#"{"token":"secret-tls-m4"}"#,
                &url,
            ])
            .output()
    })
    .await
    .expect("spawn_blocking");

    {
        let out = curl_out.expect("curl must be installed to run TLS integration test");
        assert!(
            out.status.success(),
            "curl HTTPS failed: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("200 OK"), "unexpected HTTPS response: {text}");
        assert!(
            text.contains("__Host-pony_session="),
            "native TLS must set __Host- Secure cookie: {text}"
        );
        assert!(text.contains("Secure"), "cookie must be Secure: {text}");
        assert!(
            text.to_ascii_lowercase().contains("x-request-id:"),
            "must include X-Request-Id: {text}"
        );
    }

    handle.shutdown().await;
}
