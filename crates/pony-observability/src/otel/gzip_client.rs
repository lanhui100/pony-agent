//! 远端 OTLP/HTTP 导出的 gzip 压缩传输客户端。
//!
//! 仅对非回环远端端点启用：压缩 protobuf 请求体并附加 `Content-Encoding: gzip`，
//! 本机回环测试继续走未压缩传输以免破坏既有 wire 解析单测。

use std::future::Future;
use std::io::Write;
use std::pin::Pin;
use std::time::Duration;

use bytes::Bytes;
use flate2::write::GzEncoder;
use flate2::Compression;
use http::header::CONTENT_ENCODING;
use http::{HeaderValue, Request, Response};
use opentelemetry_http::{HttpClient, HttpError};

/// 带请求体 gzip 压缩的 reqwest OTLP 客户端。
#[derive(Clone, Debug)]
pub(super) struct GzipReqwestClient {
    client: reqwest::Client,
}

impl GzipReqwestClient {
    pub(super) fn new(timeout: Duration) -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .map_err(|err| format!("OTLP gzip reqwest 客户端构建失败：{err}"))?;
        Ok(Self { client })
    }
}

fn maybe_gzip_request(mut request: Request<Bytes>) -> Request<Bytes> {
    if request.headers().contains_key(CONTENT_ENCODING) || request.body().is_empty() {
        return request;
    }
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    if encoder.write_all(request.body()).is_ok() {
        if let Ok(compressed) = encoder.finish() {
            request
                .headers_mut()
                .insert(CONTENT_ENCODING, HeaderValue::from_static("gzip"));
            *request.body_mut() = Bytes::from(compressed);
        }
    }
    request
}

impl HttpClient for GzipReqwestClient {
    fn send_bytes<'life0, 'async_trait>(
        &'life0 self,
        request: Request<Bytes>,
    ) -> Pin<Box<dyn Future<Output = Result<Response<Bytes>, HttpError>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        let compressed = maybe_gzip_request(request);
        Box::pin(async move { self.client.send_bytes(compressed).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::GzDecoder;
    use std::io::Read as _;

    #[test]
    fn gzip_client_compresses_body_and_sets_content_encoding_header() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().expect("local_addr").port();

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let mut expected_total: Option<usize> = None;
            loop {
                if expected_total.is_some_and(|total| raw.len() >= total) {
                    break;
                }
                match stream.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        raw.extend_from_slice(&buf[..n]);
                        if expected_total.is_none() {
                            if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                                let hdrs = String::from_utf8_lossy(&raw[..end]).to_ascii_lowercase();
                                let len = hdrs
                                    .lines()
                                    .find_map(|line| line.strip_prefix("content-length:"))
                                    .and_then(|v| v.trim().parse::<usize>().ok())
                                    .unwrap_or(0);
                                expected_total = Some(end + 4 + len);
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            );
            raw
        });

        let payload = b"repeated-otel-protobuf-payload-".repeat(32);
        let req = Request::post(format!("http://127.0.0.1:{port}/v1/traces"))
            .body(Bytes::from(payload.clone()))
            .expect("build request");

        let client = GzipReqwestClient::new(Duration::from_millis(1_500)).expect("client");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        let resp = rt
            .block_on(client.send_bytes(req))
            .expect("gzip client request should succeed");
        assert_eq!(resp.status(), 200);

        let raw = server.join().expect("server join");
        let split = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("http headers end");
        let headers = String::from_utf8_lossy(&raw[..split]).to_ascii_lowercase();
        assert!(
            headers.contains("content-encoding: gzip"),
            "远端 gzip 客户端必须附加 Content-Encoding: gzip：{headers}"
        );
        let compressed = &raw[split + 4..];
        let mut decoder = GzDecoder::new(compressed);
        let mut decoded = Vec::new();
        decoder.read_to_end(&mut decoded).expect("valid gzip stream");
        assert_eq!(decoded, payload);
    }
}
