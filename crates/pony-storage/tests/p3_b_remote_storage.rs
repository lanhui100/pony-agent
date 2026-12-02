//! P3-B 端到端集成测试：本地 mock HTTP S3 server（含 SigV4 验签与 chunked 传输）+ `S3CompatibleBlobStore` + `PostgresStoragePort`。

#![cfg(feature = "remote-storage")]

use pony_storage::remote_storage::s3_blob::build_sigv4_authorization;
use pony_storage::remote_storage::{
    validate_s3_endpoint, InMemoryPostgresExecutor, PostgresConnectionConfig, PostgresStoragePort,
    S3CompatibleBlobStore, S3CompatibleConfig,
};
use pony_storage::storage_port::{
    compute_sha256_hex, externalize_text, resolve_text, BlobPort, ExternalizedPayload, StoragePort,
    MAX_BLOB_SIZE_BYTES,
};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

struct MockS3Server {
    addr: SocketAddr,
    objects: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    use_chunked: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockS3Server {
    fn start(expected_creds: Option<(&str, &str)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock S3");
        listener
            .set_nonblocking(true)
            .expect("set nonblocking mock S3");
        let addr = listener.local_addr().expect("local addr");
        let objects = Arc::new(Mutex::new(HashMap::new()));
        let use_chunked = Arc::new(AtomicBool::new(false));
        let shutdown = Arc::new(AtomicBool::new(false));
        let obj_clone = Arc::clone(&objects);
        let chunked_clone = Arc::clone(&use_chunked);
        let sd_clone = Arc::clone(&shutdown);
        let creds_owned = expected_creds.map(|(a, s)| (a.to_string(), s.to_string()));

        let handle = thread::spawn(move || {
            while !sd_clone.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        handle_mock_s3_conn(
                            stream,
                            &obj_clone,
                            creds_owned.as_ref(),
                            chunked_clone.load(Ordering::Relaxed),
                        );
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            addr,
            objects,
            use_chunked,
            shutdown,
            handle: Some(handle),
        }
    }

    fn endpoint(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn set_chunked(&self, enabled: bool) {
        self.use_chunked.store(enabled, Ordering::Relaxed);
    }

    fn tamper_object(&self, path: &str, bytes: Vec<u8>) {
        self.objects.lock().unwrap().insert(path.to_string(), bytes);
    }
}

impl Drop for MockS3Server {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(self.addr);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn handle_mock_s3_conn(
    stream: TcpStream,
    objects: &Arc<Mutex<HashMap<String, Vec<u8>>>>,
    expected_creds: Option<&(String, String)>,
    use_chunked: bool,
) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
    let mut req_line = String::new();
    if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
        return;
    }
    let parts: Vec<&str> = req_line.split_whitespace().collect();
    if parts.len() < 2 {
        return;
    }
    let method = parts[0];
    let path = parts[1].to_string();

    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let content_len = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; content_len];
    if content_len > 0 {
        let _ = reader.read_exact(&mut body);
    }

    let mut out = stream;
    // 真实核对 SigV4 签名与 x-amz-content-sha256
    if let Some((ak, sk)) = expected_creds {
        let actual_sha = compute_sha256_hex(&body);
        let hdr_sha = headers
            .get("x-amz-content-sha256")
            .map(String::as_str)
            .unwrap_or("");
        let amz_date = headers.get("x-amz-date").map(String::as_str).unwrap_or("");
        let host = headers.get("host").map(String::as_str).unwrap_or("");
        let got_auth = headers.get("authorization").map(String::as_str).unwrap_or("");
        let date_stamp = amz_date.get(..8).unwrap_or("");
        let expected_auth = build_sigv4_authorization(
            method,
            &path,
            host,
            &actual_sha,
            "us-east-1",
            date_stamp,
            amz_date,
            ak,
            sk,
        );
        if hdr_sha != actual_sha || got_auth != expected_auth {
            let _ = out.write_all(
                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            let _ = out.flush();
            return;
        }
    }

    match method {
        "PUT" => {
            objects.lock().unwrap().insert(path, body);
            let _ = out.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        }
        "GET" => {
            let found = objects.lock().unwrap().get(&path).cloned();
            match found {
                Some(data) if use_chunked => {
                    let _ = out.write_all(
                        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                    );
                    let mid = data.len() / 2;
                    for chunk in [&data[..mid], &data[mid..]] {
                        if !chunk.is_empty() {
                            let _ = out.write_all(format!("{:x}\r\n", chunk.len()).as_bytes());
                            let _ = out.write_all(chunk);
                            let _ = out.write_all(b"\r\n");
                        }
                    }
                    let _ = out.write_all(b"0\r\n\r\n");
                }
                Some(data) => {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        data.len()
                    );
                    let _ = out.write_all(hdr.as_bytes());
                    let _ = out.write_all(&data);
                }
                None => {
                    let _ = out.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                }
            }
        }
        "HEAD" => {
            let exists = objects.lock().unwrap().contains_key(&path);
            let resp = if exists {
                "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            } else {
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            };
            let _ = out.write_all(resp.as_bytes());
        }
        "DELETE" => {
            let removed = objects.lock().unwrap().remove(&path).is_some();
            let resp = if removed {
                "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            } else {
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            };
            let _ = out.write_all(resp.as_bytes());
        }
        _ => {
            let _ = out.write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        }
    }
    let _ = out.flush();
}

#[test]
fn s3_blob_store_e2e_sigv4_chunked_tamper_detection_and_size_limit() {
    let server = MockS3Server::start(Some(("AKIAEXAMPLE", "super-secret-s3-key")));
    let cfg = S3CompatibleConfig::new(server.endpoint(), "pony-blobs")
        .with_allow_private_endpoints(true)
        .with_prefix("tenant-a/blobs")
        .with_credentials("AKIAEXAMPLE", "super-secret-s3-key");

    // Debug 必须脱敏密钥
    let dbg = format!("{cfg:?}");
    assert!(!dbg.contains("super-secret-s3-key"));
    assert!(dbg.contains("[REDACTED]"));

    let store = S3CompatibleBlobStore::new(cfg).expect("create S3 store");

    // 1. 错误凭据被 MockS3Server SigV4 验签拒绝（403）
    let bad_store = S3CompatibleBlobStore::new(
        S3CompatibleConfig::new(server.endpoint(), "pony-blobs")
            .with_allow_private_endpoints(true)
            .with_credentials("AKIAEXAMPLE", "wrong-secret"),
    )
    .expect("bad creds store");
    assert!(bad_store.put(b"hello", "text/plain").is_err());

    // 2. 路径穿越、控制字符 content_type 与超过 MAX_BLOB_SIZE_BYTES 均被拒绝
    assert!(store.get("../etc/passwd").is_err());
    assert!(store.delete("not-a-sha256").is_err());
    assert!(store.put(b"abc", "text/plain\r\nX-Inject: 1").is_err());
    let oversized = vec![0u8; MAX_BLOB_SIZE_BYTES + 1];
    assert!(store.put(&oversized, "application/octet-stream").is_err());

    // 3. 完整 put / exists / get（普通 + chunked 传输）/ delete 往返
    let text = "remote-s3-content-addressed-payload-".repeat(20);
    let ext = externalize_text(&store, &text, 64, "text/plain").expect("externalize");
    let sha = match &ext {
        ExternalizedPayload::External { blob } => blob.sha256.clone(),
        ExternalizedPayload::Inline { .. } => panic!("expected externalized blob"),
    };
    assert!(store.exists(&sha).expect("exists"));
    assert_eq!(resolve_text(&store, &ext).expect("resolve"), text);

    // 切换服务端为 chunked 编码回读同样通过 SHA-256 校验
    server.set_chunked(true);
    assert_eq!(resolve_text(&store, &ext).expect("resolve chunked"), text);
    server.set_chunked(false);

    // 4. 远端篡改必须被 SHA-256 回读校验拦截
    let obj_path = format!("/pony-blobs/tenant-a/blobs/{}/{}", &sha[..2], sha);
    server.tamper_object(&obj_path, b"corrupted-by-mitm".to_vec());
    let err = store.get(&sha).expect_err("tampered object must fail SHA-256 check");
    assert!(err.contains("integrity mismatch"));

    // 5. 删除与再次查询 404 -> Ok(None) / Ok(false)
    assert!(store.delete(&sha).expect("delete"));
    assert!(!store.exists(&sha).expect("exists after delete"));
    assert_eq!(store.get(&sha).expect("get after delete"), None);
}

#[test]
fn s3_endpoint_ssrf_guard_header_injection_and_sigv4_determinism() {
    // SSRF：私网、回环、元数据、尾随点本地域名、NAT64 全部拦截
    for blocked in [
        "http://127.0.0.1:9000",
        "http://169.254.169.254",
        "http://10.0.0.1:9000",
        "http://0.1.2.3:9000",
        "http://localhost:9000",
        "http://localhost.:9000",
        "http://metadata.google.internal.",
        "http://[::1]:9000",
        "http://[64:ff9b::169.254.169.254]:80",
        "http://user:pass@s3.example.com",
        "http://s3.example.com/custom",
        "http://s3.example.com/?a=1",
    ] {
        assert!(
            validate_s3_endpoint(blocked, false).is_err(),
            "endpoint `{blocked}` should be blocked"
        );
    }

    // 默认端口不应拼接进 Host 头
    let https_ep = validate_s3_endpoint("https://s3.us-east-1.amazonaws.com", false).expect("https");
    assert_eq!(https_ep.host_header, "s3.us-east-1.amazonaws.com");
    // 构造期 fail-fast 拒绝 https:// 与 CRLF 注入的 region / access_key_id
    assert!(S3CompatibleBlobStore::new(S3CompatibleConfig::new(
        "https://s3.us-east-1.amazonaws.com",
        "pony-blobs"
    ))
    .is_err());

    let mut crlf_cfg =
        S3CompatibleConfig::new("http://127.0.0.1:9000", "pony-blobs").with_allow_private_endpoints(true);
    crlf_cfg.region = "us-east-1\r\nX-Evil: 1".to_string();
    assert!(S3CompatibleBlobStore::new(crlf_cfg).is_err());

    let half_cred = S3CompatibleConfig {
        access_key_id: Some("AKIAONLY".to_string()),
        ..S3CompatibleConfig::new("http://127.0.0.1:9000", "pony-blobs")
            .with_allow_private_endpoints(true)
    };
    assert!(S3CompatibleBlobStore::new(half_cred).is_err());

    // 确定性 SigV4 输出格式验证
    let auth = build_sigv4_authorization(
        "GET",
        "/bucket/key",
        "s3.us-east-1.amazonaws.com",
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        "us-east-1",
        "20261201",
        "20261201T000000Z",
        "AKIAIOSFODNN7EXAMPLE",
        "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
    );
    assert!(auth.starts_with(
        "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20261201/us-east-1/s3/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature="
    ));
}

#[test]
fn postgres_storage_port_ensure_schema_parameterized_sql_and_zero_change_swap() {
    let server = MockS3Server::start(None);
    let s3 = Arc::new(
        S3CompatibleBlobStore::new(
            S3CompatibleConfig::new(server.endpoint(), "pony-remote")
                .with_allow_private_endpoints(true),
        )
        .expect("s3"),
    );

    // 拒绝非法 SQL 标识符（防注入）
    assert!(PostgresConnectionConfig::new("postgres://u:pw@db.example.com:5432/pony")
        .unwrap()
        .with_schema_and_table("public; DROP TABLE x;--", "snapshots")
        .is_err());

    // DSN 中 userinfo 密码和查询参数密码均必须脱敏
    let pg_cfg = PostgresConnectionConfig::new(
        "postgres://pony:topsecret@db.example.com:5432/pony?password=qsecret&sslpassword=ssecret&sslmode=require",
    )
    .expect("pg config")
    .with_schema_and_table("agent_meta", "session_snaps")
    .expect("custom schema/table")
    .with_max_payload_bytes(1024)
    .expect("max payload");

    let dbg = format!("{pg_cfg:?}");
    assert!(!dbg.contains("topsecret"));
    assert!(!dbg.contains("qsecret"));
    assert!(!dbg.contains("ssecret"));
    assert!(dbg.contains("REDACTED"));

    let executor = Arc::new(InMemoryPostgresExecutor::new());
    let pg_port =
        PostgresStoragePort::new(pg_cfg, Arc::clone(&executor) as _, s3).expect("pg storage port");
    assert_eq!(pg_port.contract().qualified_table(), "\"agent_meta\".\"session_snaps\"");

    // 未调用 ensure_schema() 前读写报错
    assert!(pg_port.sessions().list_session_ids().is_err());
    pg_port.ensure_schema().expect("ensure schema");

    let storage: Arc<dyn StoragePort> = Arc::new(pg_port);
    assert_eq!(storage.backend_kind(), "postgres_remote");

    // 拒绝非法 session_id 与超限 payload
    assert!(storage.sessions().save_snapshot_json("bad\0id", "{}").is_err());
    assert!(storage
        .sessions()
        .save_snapshot_json("sess-big", &"x".repeat(2048))
        .is_err());

    // 含 SQL 注入字符串的 session_id 严格走 $1 参数绑定，并验证 UPSERT 覆盖与删除不存在会话
    let tricky_sid = "sess-1'; DROP TABLE pony_session_snapshots; --";
    storage
        .sessions()
        .save_snapshot_json(tricky_sid, r#"{"turn":1}"#)
        .expect("save v1");
    storage
        .sessions()
        .save_snapshot_json(tricky_sid, r#"{"turn":2}"#)
        .expect("upsert v2");
    assert_eq!(
        storage.sessions().load_snapshot_json(tricky_sid).expect("load"),
        Some(r#"{"turn":2}"#.to_string())
    );
    assert_eq!(
        storage.sessions().list_session_ids().expect("list"),
        vec![tricky_sid.to_string()]
    );

    let sql_log = executor.executed_sql_log();
    assert!(sql_log
        .iter()
        .any(|sql| sql.contains("CREATE TABLE IF NOT EXISTS \"agent_meta\".\"session_snaps\"")));
    assert!(sql_log.iter().all(|sql| !sql.contains("DROP TABLE")));

    // 上层通过 dyn StoragePort 零改动使用外部 BlobPort
    let ext = externalize_text(storage.blobs(), &"z".repeat(128), 32, "text/plain").expect("ext");
    assert_eq!(resolve_text(storage.blobs(), &ext).expect("res"), "z".repeat(128));

    assert!(storage.sessions().delete_snapshot(tricky_sid).expect("delete"));
    assert!(!storage.sessions().delete_snapshot("non-existent").expect("delete missing"));
    assert_eq!(
        storage.sessions().load_snapshot_json(tricky_sid).expect("after delete"),
        None
    );
}
