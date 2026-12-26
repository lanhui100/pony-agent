//! Redis `SessionBackend` 适配层与纯 `std` RESP2 协议编解码器（Step 3，`remote-storage` feature）。
//!
//! - 零额外第三方依赖，内置 `TcpRespExecutor`（直连真实 Redis/Valkey TCP 端点）与
//!   `InMemoryRedisExecutor`（供单测与离线验证）；
//! - 严格按 `{key_prefix}:{tenant_id}:...` 命名空间隔离租户，`Debug` 输出基于 `url::Url` 脱敏密码；
//! - RESP2 解码器强制单行上限、CRLF 严格校验、单帧字节上限与递归深度上限防内存放大攻击。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pony_protocol::capability_types::{McpSourceSnapshot, SkillSourceSnapshot};
use url::Url;

use crate::session::{
    AttachmentAssetMap, PersistedStore, SessionAttachmentIndex, SessionBackend, SessionState,
    TargetedSessionLoad,
};

pub const MAX_RESP_LINE_BYTES: usize = 64 * 1024;
pub const MAX_RESP_BULK_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_RESP_ARRAY_LEN: usize = 10_000;
pub const MAX_RESP_DEPTH: usize = 16;

/// RESP2 值表示。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RespValue {
    SimpleString(String),
    BulkString(Vec<u8>),
    Integer(i64),
    Array(Vec<RespValue>),
    Null,
}

/// Redis 连接与键空间配置（`Debug` 自动脱敏 URL 密码）。
#[derive(Clone)]
pub struct RedisBackendConfig {
    pub url: String,
    pub key_prefix: String,
    pub tenant_id: String,
    pub ttl_seconds: Option<u64>,
}

impl fmt::Debug for RedisBackendConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RedisBackendConfig")
            .field("url", &redact_redis_url(&self.url))
            .field("key_prefix", &self.key_prefix)
            .field("tenant_id", &self.tenant_id)
            .field("ttl_seconds", &self.ttl_seconds)
            .finish()
    }
}

/// 基于 `url::Url` 脱敏 `redis://user:pass@host:6379/0` 中的密码段（含 `@` 特殊字符也不泄漏）。
#[must_use]
pub fn redact_redis_url(raw: &str) -> String {
    let Ok(mut parsed) = Url::parse(raw.trim()) else {
        return "[INVALID_REDIS_URL]".to_string();
    };
    if parsed.password().is_some() {
        let _ = parsed.set_password(Some("REDACTED"));
    }
    parsed.to_string()
}

impl RedisBackendConfig {
    pub fn new(
        url: impl Into<String>,
        key_prefix: impl Into<String>,
        tenant_id: impl Into<String>,
        ttl_seconds: Option<u64>,
    ) -> Result<Self, String> {
        let url = url.into();
        let parsed = Url::parse(url.trim())
            .map_err(|err| format!("invalid redis url: {err}"))?;
        match parsed.scheme() {
            "redis" => {}
            "rediss" => {
                return Err(
                    "rediss:// TLS transport is not supported by plaintext TcpRespExecutor; provide a TLS-enabled RedisCommandExecutor or use redis:// on a trusted loopback/private network"
                        .to_string(),
                );
            }
            other => {
                return Err(format!("unsupported redis url scheme `{other}`; expected redis://"));
            }
        }
        let key_prefix = key_prefix.into();
        if key_prefix.trim().is_empty() || key_prefix.contains(':') {
            return Err("redis key_prefix must be non-empty and must not contain `:`".to_string());
        }
        let tenant_id = tenant_id.into();
        if tenant_id.trim().is_empty() || tenant_id.contains(':') {
            return Err("redis tenant_id must be non-empty and must not contain `:`".to_string());
        }
        Ok(Self {
            url,
            key_prefix,
            tenant_id,
            ttl_seconds,
        })
    }
}

/// 可插拔 RESP 命令执行接缝。
pub trait RedisCommandExecutor: Send + Sync + fmt::Debug {
    fn execute_command(&self, args: &[&str]) -> Result<RespValue, String>;
}

/// 编码一条 RESP2 Array 命令。
#[must_use]
pub fn encode_resp_command(args: &[&str]) -> Vec<u8> {
    let mut out = format!("*{}\r\n", args.len()).into_bytes();
    for arg in args {
        out.extend_from_slice(format!("${}\r\n", arg.len()).as_bytes());
        out.extend_from_slice(arg.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out
}

/// 从带缓冲的读端解码一条 RESP2 帧（强制行上限、严格 CRLF、字节上限与递归深度上限）。
pub fn decode_resp_frame<R: BufRead>(reader: &mut R) -> Result<RespValue, String> {
    decode_resp_frame_depth(reader, 0)
}

fn read_crlf_line<R: BufRead>(reader: &mut R) -> Result<String, String> {
    let mut buf = Vec::with_capacity(64);
    loop {
        let available = reader
            .fill_buf()
            .map_err(|err| format!("resp read error: {err}"))?;
        if available.is_empty() {
            return Err("unexpected EOF while reading RESP line".to_string());
        }
        if let Some(nl_pos) = available.iter().position(|&b| b == b'\n') {
            let take = nl_pos + 1;
            if buf.len() + take > MAX_RESP_LINE_BYTES {
                return Err(format!("RESP line exceeded limit {MAX_RESP_LINE_BYTES}"));
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            break;
        }
        let chunk_len = available.len();
        if buf.len() + chunk_len > MAX_RESP_LINE_BYTES {
            return Err(format!("RESP line exceeded limit {MAX_RESP_LINE_BYTES}"));
        }
        buf.extend_from_slice(available);
        reader.consume(chunk_len);
    }
    if !buf.ends_with(b"\r\n") {
        return Err("RESP line missing CRLF terminator".to_string());
    }
    buf.truncate(buf.len() - 2);
    String::from_utf8(buf).map_err(|err| format!("RESP line is not valid UTF-8: {err}"))
}

fn decode_resp_frame_depth<R: BufRead>(reader: &mut R, depth: usize) -> Result<RespValue, String> {
    if depth > MAX_RESP_DEPTH {
        return Err("RESP nesting exceeded maximum depth".to_string());
    }
    let line = read_crlf_line(reader)?;
    let mut chars = line.chars();
    let Some(prefix) = chars.next() else {
        return Err("empty RESP frame".to_string());
    };
    let body = chars.as_str();
    match prefix {
        '+' => Ok(RespValue::SimpleString(body.to_string())),
        '-' => Err(format!("redis error: {body}")),
        ':' => body
            .parse::<i64>()
            .map(RespValue::Integer)
            .map_err(|err| format!("invalid RESP integer `{body}`: {err}")),
        '$' => {
            let len: isize = body
                .parse()
                .map_err(|err| format!("invalid RESP bulk length `{body}`: {err}"))?;
            if len == -1 {
                return Ok(RespValue::Null);
            }
            if len < -1 {
                return Err(format!("invalid negative RESP bulk length `{len}`"));
            }
            let len_usize = usize::try_from(len)
                .map_err(|_| format!("invalid RESP bulk length `{len}`"))?;
            if len_usize > MAX_RESP_BULK_BYTES {
                return Err(format!(
                    "RESP bulk string length {len_usize} exceeds limit {MAX_RESP_BULK_BYTES}"
                ));
            }
            let mut buf = vec![0u8; len_usize];
            reader
                .read_exact(&mut buf)
                .map_err(|err| format!("RESP bulk read failed: {err}"))?;
            let mut crlf = [0u8; 2];
            reader
                .read_exact(&mut crlf)
                .map_err(|err| format!("RESP bulk trailer read failed: {err}"))?;
            if crlf != *b"\r\n" {
                return Err("RESP bulk string missing CRLF trailer".to_string());
            }
            Ok(RespValue::BulkString(buf))
        }
        '*' => {
            let count: isize = body
                .parse()
                .map_err(|err| format!("invalid RESP array length `{body}`: {err}"))?;
            if count == -1 {
                return Ok(RespValue::Null);
            }
            if count < -1 {
                return Err(format!("invalid negative RESP array length `{count}`"));
            }
            let count_usize = usize::try_from(count)
                .map_err(|_| format!("invalid RESP array length `{count}`"))?;
            if count_usize > MAX_RESP_ARRAY_LEN {
                return Err(format!(
                    "RESP array length {count_usize} exceeds limit {MAX_RESP_ARRAY_LEN}"
                ));
            }
            let mut items = Vec::with_capacity(count_usize.min(1024));
            for _ in 0..count_usize {
                items.push(decode_resp_frame_depth(reader, depth + 1)?);
            }
            Ok(RespValue::Array(items))
        }
        other => Err(format!("unknown RESP prefix `{other}`")),
    }
}

/// 零外部依赖的 `std::net::TcpStream` RESP2 执行器。
pub struct TcpRespExecutor {
    addr: String,
    timeout: Duration,
    password: Option<String>,
}

impl fmt::Debug for TcpRespExecutor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TcpRespExecutor")
            .field("addr", &self.addr)
            .field("timeout_ms", &self.timeout.as_millis())
            .field("has_password", &self.password.is_some())
            .finish()
    }
}

impl TcpRespExecutor {
    #[must_use]
    pub fn new(addr: impl Into<String>, timeout: Duration, password: Option<String>) -> Self {
        Self {
            addr: addr.into(),
            timeout,
            password,
        }
    }
}

impl RedisCommandExecutor for TcpRespExecutor {
    fn execute_command(&self, args: &[&str]) -> Result<RespValue, String> {
        let mut stream = TcpStream::connect(&self.addr)
            .map_err(|err| format!("redis tcp connect `{}` failed: {err}", self.addr))?;
        let _ = stream.set_read_timeout(Some(self.timeout));
        let _ = stream.set_write_timeout(Some(self.timeout));

        if let Some(pwd) = self.password.as_deref() {
            let auth_wire = encode_resp_command(&["AUTH", pwd]);
            stream
                .write_all(&auth_wire)
                .map_err(|err| format!("redis AUTH write failed: {err}"))?;
            let mut reader = BufReader::new(&stream);
            let auth_resp = decode_resp_frame(&mut reader)?;
            if auth_resp != RespValue::SimpleString("OK".to_string()) {
                return Err(format!("redis AUTH rejected: {auth_resp:?}"));
            }
        }

        let wire = encode_resp_command(args);
        stream
            .write_all(&wire)
            .map_err(|err| format!("redis write failed: {err}"))?;
        let mut reader = BufReader::new(&stream);
        decode_resp_frame(&mut reader)
    }
}

/// 内存 Redis 执行器（与真实 Redis 语义一致：`INCR`/`GET`/`SET` 共享同一 KV 空间）。
#[derive(Debug, Default)]
pub struct InMemoryRedisExecutor {
    kv: Mutex<BTreeMap<String, Vec<u8>>>,
    sets: Mutex<BTreeMap<String, BTreeSet<String>>>,
}

impl InMemoryRedisExecutor {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl RedisCommandExecutor for InMemoryRedisExecutor {
    fn execute_command(&self, args: &[&str]) -> Result<RespValue, String> {
        let Some(cmd) = args.first() else {
            return Err("empty redis command".to_string());
        };
        match cmd.to_ascii_uppercase().as_str() {
            "GET" => {
                let key = args.get(1).copied().unwrap_or("");
                let guard = self.kv.lock().unwrap_or_else(|e| e.into_inner());
                Ok(guard
                    .get(key)
                    .map(|v| RespValue::BulkString(v.clone()))
                    .unwrap_or(RespValue::Null))
            }
            "SET" => {
                let key = args.get(1).copied().unwrap_or("").to_string();
                let val = args.get(2).copied().unwrap_or("").as_bytes().to_vec();
                let mut guard = self.kv.lock().unwrap_or_else(|e| e.into_inner());
                guard.insert(key, val);
                Ok(RespValue::SimpleString("OK".to_string()))
            }
            "DEL" => {
                let key = args.get(1).copied().unwrap_or("");
                let mut guard = self.kv.lock().unwrap_or_else(|e| e.into_inner());
                let removed = i64::from(guard.remove(key).is_some());
                Ok(RespValue::Integer(removed))
            }
            "INCR" => {
                let key = args.get(1).copied().unwrap_or("").to_string();
                let mut guard = self.kv.lock().unwrap_or_else(|e| e.into_inner());
                let current = match guard.get(&key) {
                    Some(bytes) => std::str::from_utf8(bytes)
                        .ok()
                        .and_then(|s| s.parse::<i64>().ok())
                        .ok_or_else(|| "ERR value is not an integer or out of range".to_string())?,
                    None => 0,
                };
                let next = current + 1;
                guard.insert(key, next.to_string().into_bytes());
                Ok(RespValue::Integer(next))
            }
            "EXPIRE" => {
                let key = args.get(1).copied().unwrap_or("");
                let kv_has = self
                    .kv
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .contains_key(key);
                let set_has = self
                    .sets
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .contains_key(key);
                Ok(RespValue::Integer(i64::from(kv_has || set_has)))
            }
            "SADD" => {
                let key = args.get(1).copied().unwrap_or("").to_string();
                let member = args.get(2).copied().unwrap_or("").to_string();
                let mut guard = self.sets.lock().unwrap_or_else(|e| e.into_inner());
                let inserted = i64::from(guard.entry(key).or_default().insert(member));
                Ok(RespValue::Integer(inserted))
            }
            "SREM" => {
                let key = args.get(1).copied().unwrap_or("");
                let member = args.get(2).copied().unwrap_or("");
                let mut guard = self.sets.lock().unwrap_or_else(|e| e.into_inner());
                let removed = guard
                    .get_mut(key)
                    .map(|s| i64::from(s.remove(member)))
                    .unwrap_or(0);
                Ok(RespValue::Integer(removed))
            }
            "SMEMBERS" => {
                let key = args.get(1).copied().unwrap_or("");
                let guard = self.sets.lock().unwrap_or_else(|e| e.into_inner());
                let items = guard
                    .get(key)
                    .map(|s| {
                        s.iter()
                            .map(|m| RespValue::BulkString(m.as_bytes().to_vec()))
                            .collect()
                    })
                    .unwrap_or_default();
                Ok(RespValue::Array(items))
            }
            other => Err(format!("unsupported in-memory redis command `{other}`")),
        }
    }
}

/// 基于 [`RedisCommandExecutor`] 的多租户 `SessionBackend` 适配器。
pub struct RedisSessionBackend {
    config: RedisBackendConfig,
    executor: Arc<dyn RedisCommandExecutor>,
}

impl fmt::Debug for RedisSessionBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RedisSessionBackend")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl RedisSessionBackend {
    #[must_use]
    pub fn new(config: RedisBackendConfig, executor: Arc<dyn RedisCommandExecutor>) -> Self {
        Self { config, executor }
    }

    fn session_key(&self, session_id: &str) -> String {
        format!(
            "{}:{}:session:{session_id}",
            self.config.key_prefix, self.config.tenant_id
        )
    }

    fn index_key(&self) -> String {
        format!("{}:{}:sessions", self.config.key_prefix, self.config.tenant_id)
    }

    fn version_key(&self, session_id: &str) -> String {
        format!(
            "{}:{}:ver:{session_id}",
            self.config.key_prefix, self.config.tenant_id
        )
    }
}

impl SessionBackend for RedisSessionBackend {
    fn load_store(&self) -> Option<PersistedStore> {
        let index_key = self.index_key();
        let RespValue::Array(members) =
            self.executor.execute_command(&["SMEMBERS", &index_key]).ok()?
        else {
            return Some(PersistedStore::default());
        };
        let mut store = PersistedStore::default();
        for member in members {
            let RespValue::BulkString(bytes) = member else {
                continue;
            };
            let Ok(sid) = String::from_utf8(bytes) else {
                continue;
            };
            if let TargetedSessionLoad::Loaded(state) = self.load_session_targeted(&sid) {
                store.sessions.insert(sid, *state);
            }
        }
        Some(store)
    }

    fn save_store(&self, store: &PersistedStore) -> Result<(), String> {
        for (sid, state) in &store.sessions {
            if !self.upsert_session(sid, state) {
                return Err(format!("failed to save session `{sid}` to redis backend"));
            }
        }
        Ok(())
    }

    fn attachment_root(&self) -> Option<PathBuf> {
        None
    }

    fn skip_default_workspace_bootstrap(&self) -> bool {
        true
    }

    fn supports_targeted_session_load(&self) -> bool {
        true
    }

    fn session_version(&self, session_id: &str) -> Option<u64> {
        let key = self.version_key(session_id);
        let resp = self.executor.execute_command(&["GET", &key]).ok()?;
        match resp {
            RespValue::BulkString(bytes) => String::from_utf8(bytes).ok()?.parse::<u64>().ok(),
            RespValue::Integer(n) => u64::try_from(n).ok(),
            _ => None,
        }
    }

    fn load_session_targeted(&self, session_id: &str) -> TargetedSessionLoad {
        let key = self.session_key(session_id);
        match self.executor.execute_command(&["GET", &key]) {
            Ok(RespValue::BulkString(bytes)) => match serde_json::from_slice::<SessionState>(&bytes)
            {
                Ok(state) => TargetedSessionLoad::Loaded(Box::new(state)),
                Err(_) => TargetedSessionLoad::NotFound,
            },
            Ok(RespValue::Null) => TargetedSessionLoad::NotFound,
            Ok(_) => TargetedSessionLoad::NotFound,
            Err(_) => TargetedSessionLoad::Unsupported,
        }
    }

    fn upsert_session(&self, session_id: &str, session: &SessionState) -> bool {
        let Ok(payload) = serde_json::to_string(session) else {
            return false;
        };
        let key = self.session_key(session_id);
        let set_res = if let Some(ttl) = self.config.ttl_seconds {
            let ttl_str = ttl.to_string();
            self.executor
                .execute_command(&["SET", &key, &payload, "EX", &ttl_str])
        } else {
            self.executor.execute_command(&["SET", &key, &payload])
        };
        if set_res.is_err() {
            return false;
        }
        let idx = self.index_key();
        let _ = self.executor.execute_command(&["SADD", &idx, session_id]);
        let ver_key = self.version_key(session_id);
        let _ = self.executor.execute_command(&["INCR", &ver_key]);
        if let Some(ttl) = self.config.ttl_seconds {
            let ttl_str = ttl.to_string();
            let _ = self.executor.execute_command(&["EXPIRE", &ver_key, &ttl_str]);
            let _ = self.executor.execute_command(&["EXPIRE", &idx, &ttl_str]);
        }
        true
    }

    fn remove_session(
        &self,
        session_id: &str,
        _attachment_assets: &AttachmentAssetMap,
        _session_attachment_index: &SessionAttachmentIndex,
        _mcp_source_snapshots: &HashMap<String, McpSourceSnapshot>,
        _skill_source_snapshots: &HashMap<String, SkillSourceSnapshot>,
    ) -> bool {
        let key = self.session_key(session_id);
        let idx = self.index_key();
        let ver_key = self.version_key(session_id);
        let _ = self.executor.execute_command(&["SREM", &idx, session_id]);
        let _ = self.executor.execute_command(&["DEL", &ver_key]);
        self.executor.execute_command(&["DEL", &key]).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Read};
    use std::net::TcpListener;

    #[test]
    fn resp2_encode_decode_roundtrip_and_redaction() {
        let cfg = RedisBackendConfig::new(
            "redis://default:my%40secretpw@127.0.0.1:6379/0",
            "pony",
            "tenant-1",
            Some(3600),
        )
        .expect("cfg");
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("secretpw"), "password leaked in Debug: {dbg}");
        assert!(dbg.contains("REDACTED"), "expected REDACTED in Debug: {dbg}");

        // Reject plaintext rediss://
        assert!(
            RedisBackendConfig::new("rediss://127.0.0.1:6379/0", "pony", "t1", None).is_err()
        );

        let wire = encode_resp_command(&["SET", "k1", "hello"]);
        assert_eq!(wire, b"*3\r\n$3\r\nSET\r\n$2\r\nk1\r\n$5\r\nhello\r\n");

        let mut cursor = Cursor::new(b"*2\r\n$3\r\nfoo\r\n:42\r\n".as_slice());
        let decoded = decode_resp_frame(&mut cursor).expect("decode");
        assert_eq!(
            decoded,
            RespValue::Array(vec![
                RespValue::BulkString(b"foo".to_vec()),
                RespValue::Integer(42),
            ])
        );

        // Missing CRLF must fail
        let mut bad_crlf = Cursor::new(b"+OK\n".as_slice());
        assert!(decode_resp_frame(&mut bad_crlf).is_err());

        // Invalid negative bulk length (-2) must fail
        let mut bad_neg = Cursor::new(b"$-2\r\n".as_slice());
        assert!(decode_resp_frame(&mut bad_neg).is_err());
    }

    #[test]
    fn redis_session_backend_roundtrip_and_tenant_isolation() {
        let exec: Arc<dyn RedisCommandExecutor> = Arc::new(InMemoryRedisExecutor::new());
        let cfg_a = RedisBackendConfig::new("redis://127.0.0.1:6379", "pony", "tenant-a", Some(60))
            .expect("cfg_a");
        let cfg_b = RedisBackendConfig::new("redis://127.0.0.1:6379", "pony", "tenant-b", Some(60))
            .expect("cfg_b");
        let ba = RedisSessionBackend::new(cfg_a, Arc::clone(&exec));
        let bb = RedisSessionBackend::new(cfg_b, exec);

        let s: SessionState = serde_json::from_value(serde_json::json!({
            "conversationId": "s1",
            "title": "Redis Session A",
            "summary": "",
            "history": [],
            "turnCount": 0,
            "updatedAtMs": 1_700_000_000_000u64
        }))
        .expect("sample session");
        assert!(ba.upsert_session("s1", &s));
        assert_eq!(ba.session_version("s1"), Some(1));
        assert!(ba.upsert_session("s1", &s));
        assert_eq!(ba.session_version("s1"), Some(2));

        assert!(matches!(
            bb.load_session_targeted("s1"),
            TargetedSessionLoad::NotFound
        ));
        assert!(matches!(
            ba.load_session_targeted("s1"),
            TargetedSessionLoad::Loaded(loaded) if loaded.title == "Redis Session A"
        ));
    }

    #[test]
    fn tcp_resp_executor_talks_to_loopback_mock() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let t = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buf = [0u8; 256];
            let _ = stream.read(&mut buf);
            stream.write_all(b"+PONG\r\n").expect("write pong");
        });
        let exec = TcpRespExecutor::new(addr.to_string(), Duration::from_secs(2), None);
        let res = exec.execute_command(&["PING"]).expect("ping");
        assert_eq!(res, RespValue::SimpleString("PONG".to_string()));
        t.join().expect("join");
    }
}
