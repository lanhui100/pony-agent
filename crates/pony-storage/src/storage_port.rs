//! P1-C：可演进存储端口抽象（`StoragePort` / `BlobPort` / `SessionSnapshotPort`）
//! 与本地内容寻址大对象外置存储（`LocalBlobStore`）。
//!
//! 设计目标：
//! - 单机默认走本地文件系统（SHA-256 内容寻址 + 两级目录分片 + 原子 rename 写入），
//!   未来切换到 PostgreSQL / S3 / 对象存储只需实现相同 trait，不改动上层控制面；
//! - 严格校验 `sha256` 64 位小写十六进制格式，天然阻断路径穿越（`..` / `/` / `\`）；
//! - 提供 `ExternalizedPayload`（大于阈值自动外置、小载荷保持内联）用于剥离超大工具输出。

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// 默认大对象外置阈值：超过 16 KiB 的文本/工具输出自动外置为 Blob 引用。
pub const DEFAULT_BLOB_INLINE_THRESHOLD_BYTES: usize = 16 * 1024;
/// 单个 Blob 允许的最大字节数（32 MiB），防止异常大载荷打爆内存或磁盘。
pub const MAX_BLOB_SIZE_BYTES: usize = 32 * 1024 * 1024;

/// 内容寻址大对象引用指针（安全可序列化进 JSONL / SQLite / 线缆协议）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlobRef {
    pub blob_id: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub content_type: String,
}

/// 文本/工具输出的外置封装：小载荷内联，大载荷仅存指针。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "storage", rename_all = "snake_case")]
pub enum ExternalizedPayload {
    Inline { text: String },
    External { blob: BlobRef },
}

/// 校验字符串是否为合法的 64 位小写十六进制 SHA-256（杜绝路径穿越）。
pub fn is_valid_sha256_hex(candidate: &str) -> bool {
    candidate.len() == 64
        && candidate
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// 计算字节切片的小写十六进制 SHA-256。
pub fn compute_sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// 可演进大对象存储端口（单机 `LocalBlobStore` / 远期 S3 / GCS）。
pub trait BlobPort: Send + Sync {
    fn put(&self, bytes: &[u8], content_type: &str) -> Result<BlobRef, String>;
    fn get(&self, sha256: &str) -> Result<Option<Vec<u8>>, String>;
    fn delete(&self, sha256: &str) -> Result<bool, String>;
    fn exists(&self, sha256: &str) -> Result<bool, String>;
}

/// 可演进会话快照存储端口（单机 SQLite / 远期 PostgreSQL）。
pub trait SessionSnapshotPort: Send + Sync {
    fn load_snapshot_json(&self, session_id: &str) -> Result<Option<String>, String>;
    fn save_snapshot_json(&self, session_id: &str, payload: &str) -> Result<(), String>;
    fn delete_snapshot(&self, session_id: &str) -> Result<bool, String>;
    fn list_session_ids(&self) -> Result<Vec<String>, String>;
}

/// 统一存储端口门面：供 `HostControlPlane` 持有并在不改业务逻辑的前提下切换底层实现。
pub trait StoragePort: Send + Sync {
    fn blobs(&self) -> &dyn BlobPort;
    fn sessions(&self) -> &dyn SessionSnapshotPort;
    fn backend_kind(&self) -> &'static str;
}

/// 超过 `threshold_bytes` 自动写入 `BlobPort` 返回 `External`，否则保持 `Inline`。
pub fn externalize_text(
    blobs: &dyn BlobPort,
    text: &str,
    threshold_bytes: usize,
    content_type: &str,
) -> Result<ExternalizedPayload, String> {
    if text.len() <= threshold_bytes {
        return Ok(ExternalizedPayload::Inline {
            text: text.to_string(),
        });
    }
    let blob = blobs.put(text.as_bytes(), content_type)?;
    Ok(ExternalizedPayload::External { blob })
}

/// 将 `ExternalizedPayload` 还原为完整 UTF-8 文本（支持内联直返与外置按需回读）。
pub fn resolve_text(
    blobs: &dyn BlobPort,
    payload: &ExternalizedPayload,
) -> Result<String, String> {
    match payload {
        ExternalizedPayload::Inline { text } => Ok(text.clone()),
        ExternalizedPayload::External { blob } => {
            let bytes = blobs
                .get(&blob.sha256)?
                .ok_or_else(|| format!("blob not found: {}", blob.sha256))?;
            String::from_utf8(bytes)
                .map_err(|e| format!("blob {} is not valid utf-8: {e}", blob.sha256))
        }
    }
}

/// 本地文件系统内容寻址 Blob 存储（`<root>/<sha[0..2]>/<sha>`，原子 temp+rename 写入）。
#[derive(Debug, Clone)]
pub struct LocalBlobStore {
    root: PathBuf,
}

impl LocalBlobStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn shard_path(&self, sha256: &str) -> Result<PathBuf, String> {
        if !is_valid_sha256_hex(sha256) {
            return Err("invalid blob sha256 identifier".to_string());
        }
        Ok(self.root.join(&sha256[..2]).join(sha256))
    }
}

struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

impl BlobPort for LocalBlobStore {
    fn put(&self, bytes: &[u8], content_type: &str) -> Result<BlobRef, String> {
        if bytes.len() > MAX_BLOB_SIZE_BYTES {
            return Err(format!(
                "blob exceeds maximum size of {MAX_BLOB_SIZE_BYTES} bytes"
            ));
        }
        let sha256 = compute_sha256_hex(bytes);
        let final_path = self.shard_path(&sha256)?;
        let ct = if content_type.trim().is_empty() {
            "application/octet-stream".to_string()
        } else {
            content_type.trim().to_string()
        };

        let size_bytes = u64::try_from(bytes.len())
            .map_err(|_| "blob size exceeds u64::MAX".to_string())?;
        // 内容寻址去重 + 符号链接/截断损坏防护：
        // 仅当目标为普通文件且长度一致时短路返回；若为符号链接直接拒绝，长度不符则允许原子覆盖自愈。
        match fs::symlink_metadata(&final_path) {
            Ok(meta) => {
                if !meta.file_type().is_file() {
                    return Err(format!(
                        "refusing to overwrite non-regular blob path for {sha256}"
                    ));
                }
                if meta.len() == size_bytes {
                    return Ok(BlobRef {
                        blob_id: format!("sha256:{sha256}"),
                        sha256,
                        size_bytes,
                        content_type: ct,
                    });
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(format!("failed to inspect blob target {sha256}: {err}"));
            }
        }

        let parent = final_path
            .parent()
            .ok_or_else(|| "invalid blob shard parent".to_string())?;
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create blob dir {}: {e}", parent.display()))?;

        let tmp_path = parent.join(format!(".{sha256}.{}.tmp", Uuid::new_v4()));
        let mut tmp_guard = TempFileGuard {
            path: tmp_path.clone(),
            armed: true,
        };
        {
            let mut file = fs::File::create(&tmp_path)
                .map_err(|e| format!("failed to create blob temp file: {e}"))?;
            file.write_all(bytes)
                .map_err(|e| format!("failed to write blob bytes: {e}"))?;
            file.sync_all()
                .map_err(|e| format!("failed to sync blob temp file: {e}"))?;
        }

        match fs::rename(&tmp_path, &final_path) {
            Ok(()) => {
                tmp_guard.armed = false;
            }
            Err(rename_err) => {
                // 并发写同内容时，仅当目标确为普通文件且长度匹配才视作幂等成功。
                let committed_valid = fs::symlink_metadata(&final_path)
                    .is_ok_and(|m| m.file_type().is_file() && m.len() == size_bytes);
                if !committed_valid {
                    return Err(format!("failed to commit blob file: {rename_err}"));
                }
            }
        }

        Ok(BlobRef {
            blob_id: format!("sha256:{sha256}"),
            sha256,
            size_bytes,
            content_type: ct,
        })
    }

    fn get(&self, sha256: &str) -> Result<Option<Vec<u8>>, String> {
        let path = self.shard_path(sha256)?;
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(format!("failed to stat blob {sha256}: {err}")),
        };
        if !meta.file_type().is_file() {
            return Err(format!("blob path for {sha256} is not a regular file"));
        }
        let max_blob_bytes = u64::try_from(MAX_BLOB_SIZE_BYTES).unwrap_or(u64::MAX);
        if meta.len() > max_blob_bytes {
            return Err(format!(
                "blob {sha256} exceeds maximum size of {MAX_BLOB_SIZE_BYTES} bytes"
            ));
        }
        let bytes = fs::read(&path).map_err(|err| format!("failed to read blob {sha256}: {err}"))?;
        if compute_sha256_hex(&bytes) != sha256 {
            return Err(format!("blob integrity mismatch for {sha256}"));
        }
        Ok(Some(bytes))
    }

    fn delete(&self, sha256: &str) -> Result<bool, String> {
        let path = self.shard_path(sha256)?;
        match fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(format!("failed to delete blob {sha256}: {err}")),
        }
    }

    fn exists(&self, sha256: &str) -> Result<bool, String> {
        let path = self.shard_path(sha256)?;
        Ok(path.exists())
    }
}

/// 纯内存 Blob 存储实现（供内存模式 `HostControlPlane` 与单测使用，零磁盘副作用）。
#[derive(Debug, Default)]
pub struct InMemoryBlobStore {
    blobs: Mutex<HashMap<String, Vec<u8>>>,
}

impl InMemoryBlobStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl BlobPort for InMemoryBlobStore {
    fn put(&self, bytes: &[u8], content_type: &str) -> Result<BlobRef, String> {
        if bytes.len() > MAX_BLOB_SIZE_BYTES {
            return Err(format!(
                "blob exceeds maximum size of {MAX_BLOB_SIZE_BYTES} bytes"
            ));
        }
        let sha256 = compute_sha256_hex(bytes);
        let ct = if content_type.trim().is_empty() {
            "application/octet-stream".to_string()
        } else {
            content_type.trim().to_string()
        };
        let mut guard = self.blobs.lock().unwrap_or_else(PoisonError::into_inner);
        guard.entry(sha256.clone()).or_insert_with(|| bytes.to_vec());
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
        if !is_valid_sha256_hex(sha256) {
            return Err("invalid blob sha256 identifier".to_string());
        }
        let guard = self.blobs.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(guard.get(sha256).cloned())
    }

    fn delete(&self, sha256: &str) -> Result<bool, String> {
        if !is_valid_sha256_hex(sha256) {
            return Err("invalid blob sha256 identifier".to_string());
        }
        let mut guard = self.blobs.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(guard.remove(sha256).is_some())
    }

    fn exists(&self, sha256: &str) -> Result<bool, String> {
        if !is_valid_sha256_hex(sha256) {
            return Err("invalid blob sha256 identifier".to_string());
        }
        let guard = self.blobs.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(guard.contains_key(sha256))
    }
}

/// 纯内存会话快照存储实现。
#[derive(Debug, Default)]
pub struct InMemorySnapshotStore {
    snapshots: Mutex<HashMap<String, String>>,
}

impl InMemorySnapshotStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl SessionSnapshotPort for InMemorySnapshotStore {
    fn load_snapshot_json(&self, session_id: &str) -> Result<Option<String>, String> {
        let key = session_id.trim();
        if key.is_empty() {
            return Err("session_id cannot be empty".to_string());
        }
        let guard = self
            .snapshots
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Ok(guard.get(key).cloned())
    }

    fn save_snapshot_json(&self, session_id: &str, payload: &str) -> Result<(), String> {
        let key = session_id.trim();
        if key.is_empty() {
            return Err("session_id cannot be empty".to_string());
        }
        let mut guard = self
            .snapshots
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.insert(key.to_string(), payload.to_string());
        Ok(())
    }

    fn delete_snapshot(&self, session_id: &str) -> Result<bool, String> {
        let key = session_id.trim();
        if key.is_empty() {
            return Ok(false);
        }
        let mut guard = self
            .snapshots
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Ok(guard.remove(key).is_some())
    }

    fn list_session_ids(&self) -> Result<Vec<String>, String> {
        let guard = self
            .snapshots
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut ids: Vec<String> = guard.keys().cloned().collect();
        ids.sort();
        Ok(ids)
    }
}

/// 可组合的本地/内存 `StoragePort` 实现。
pub struct CompositeStoragePort {
    blobs: Arc<dyn BlobPort>,
    sessions: Arc<dyn SessionSnapshotPort>,
    backend_kind: &'static str,
}

impl std::fmt::Debug for CompositeStoragePort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompositeStoragePort")
            .field("backend_kind", &self.backend_kind)
            .finish_non_exhaustive()
    }
}

impl CompositeStoragePort {
    pub fn in_memory() -> Self {
        Self {
            blobs: Arc::new(InMemoryBlobStore::new()),
            sessions: Arc::new(InMemorySnapshotStore::new()),
            backend_kind: "in_memory",
        }
    }

    pub fn local_fs(blob_root: impl Into<PathBuf>) -> Self {
        Self {
            blobs: Arc::new(LocalBlobStore::new(blob_root)),
            sessions: Arc::new(InMemorySnapshotStore::new()),
            backend_kind: "local_fs",
        }
    }

    /// P1-3：单机生产默认组合（SQLite 单写队列批量刷盘快照 + 内容寻址本地 Blob 存储）。
    pub fn local_sqlite(
        sqlite_path: impl AsRef<Path>,
        blob_root: impl Into<PathBuf>,
    ) -> Result<Self, String> {
        let sessions = crate::sqlite_single_writer::SqliteSingleWriterSnapshotStore::open(
            sqlite_path.as_ref(),
        )?;
        Ok(Self {
            blobs: Arc::new(LocalBlobStore::new(blob_root)),
            sessions: Arc::new(sessions),
            backend_kind: "local_sqlite",
        })
    }

    pub fn custom(
        blobs: Arc<dyn BlobPort>,
        sessions: Arc<dyn SessionSnapshotPort>,
        backend_kind: &'static str,
    ) -> Self {
        Self {
            blobs,
            sessions,
            backend_kind,
        }
    }
}

impl StoragePort for CompositeStoragePort {
    fn blobs(&self) -> &dyn BlobPort {
        self.blobs.as_ref()
    }

    fn sessions(&self) -> &dyn SessionSnapshotPort {
        self.sessions.as_ref()
    }

    fn backend_kind(&self) -> &'static str {
        self.backend_kind
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_blob_store_deduplicates_roundtrips_and_blocks_path_traversal() {
        let dir = std::env::temp_dir().join(format!("pony-blob-test-{}", Uuid::new_v4()));
        let store = LocalBlobStore::new(&dir);

        // 1. 路径穿越输入必须被严格拒绝
        assert!(store.get("../etc/passwd").is_err());
        assert!(store.get("abc/def").is_err());
        assert!(store.delete("not-a-sha256").is_err());

        // 2. 小载荷内联，大载荷自动外置并可完整回读
        let small = externalize_text(&store, "hello", 64, "text/plain").expect("small");
        assert!(matches!(small, ExternalizedPayload::Inline { .. }));
        assert_eq!(resolve_text(&store, &small).expect("resolve small"), "hello");

        let large_text = "x".repeat(256);
        let ext = externalize_text(&store, &large_text, 64, "text/plain").expect("large");
        let sha = match &ext {
            ExternalizedPayload::External { blob } => {
                assert_eq!(blob.size_bytes, 256);
                blob.sha256.clone()
            }
            ExternalizedPayload::Inline { .. } => panic!("expected externalized blob"),
        };
        assert!(store.exists(&sha).expect("exists"));
        assert_eq!(resolve_text(&store, &ext).expect("resolve large"), large_text);

        // 3. 相同内容幂等去重 + 删除生效
        let ext2 = externalize_text(&store, &large_text, 64, "text/plain").expect("dedup");
        assert_eq!(ext, ext2);
        assert!(store.delete(&sha).expect("delete"));
        assert!(!store.exists(&sha).expect("exists after delete"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_blob_store_handles_concurrent_puts_tamper_detection_and_size_limit() {
        let dir = std::env::temp_dir().join(format!("pony-blob-race-{}", Uuid::new_v4()));
        let store = Arc::new(LocalBlobStore::new(&dir));
        let payload = b"concurrent-content-addressed-payload".repeat(32);

        // 1. 8 线程并发写入同一内容均成功且无残余 .tmp 文件
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let s = Arc::clone(&store);
            let b = Arc::clone(&barrier);
            let p = payload.clone();
            handles.push(std::thread::spawn(move || {
                b.wait();
                s.put(&p, "application/octet-stream").expect("concurrent put")
            }));
        }
        let refs: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let sha = refs[0].sha256.clone();
        for r in &refs {
            assert_eq!(r.sha256, sha);
        }
        assert_eq!(store.get(&sha).expect("get").as_deref(), Some(payload.as_slice()));

        // 2. 磁盘篡改触发 blob integrity mismatch，且截断损坏可通过重传自愈
        let shard = dir.join(&sha[..2]).join(&sha);
        fs::write(&shard, b"corrupted").expect("tamper");
        let err = store.get(&sha).expect_err("tampered blob must fail integrity check");
        assert!(err.contains("blob integrity mismatch"));

        // 截断文件（长度不符）重传应原子覆盖自愈
        store.put(&payload, "application/octet-stream").expect("self-heal put");
        assert_eq!(store.get(&sha).expect("healed get").as_deref(), Some(payload.as_slice()));

        // 3. 超过 MAX_BLOB_SIZE_BYTES 拒绝写入
        let oversized = vec![0u8; MAX_BLOB_SIZE_BYTES + 1];
        assert!(store.put(&oversized, "application/octet-stream").is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
