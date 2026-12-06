//! P1-3：SQLite 单写队列批量刷盘引擎（`SqliteSingleWriterSnapshotStore`）。
//!
//! 设计目标：
//! - 所有并发写入通过有界通道汇聚到单一后台写线程，在单次 `BEGIN IMMEDIATE ... COMMIT`
//!   事务内批量合并刷盘（group commit），彻底消除 20+ 并发线程高频写入时的 `SQLITE_BUSY`；
//! - 实现 [`SessionSnapshotPort`]，与 [`crate::storage_port::LocalBlobStore`] 组合成
//!   `CompositeStoragePort::local_sqlite(...)`，未来切换 PostgreSQL/S3 不改上层控制面；
//! - `Drop` 时发送优雅关闭信号并等待写线程把队列中残余批次全部落盘后退出，绝不丢数据。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension};

use crate::storage_port::SessionSnapshotPort;

/// 单写队列通道容量（防极端洪峰内存无界膨胀）。
pub const DEFAULT_WRITER_QUEUE_CAPACITY: usize = 1024;
/// 单次事务最多合并刷盘的写操作数。
pub const DEFAULT_MAX_BATCH_SIZE: usize = 64;

enum WriteOp {
    SaveSnapshot {
        session_id: String,
        payload: String,
        reply: mpsc::SyncSender<Result<(), String>>,
    },
    DeleteSnapshot {
        session_id: String,
        reply: mpsc::SyncSender<Result<bool, String>>,
    },
    Shutdown,
}

/// 单写队列可观测统计（验证批量合并与零 `SQLITE_BUSY`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SingleWriterStats {
    pub writes_committed: u64,
    pub batches_committed: u64,
}

struct SharedCounters {
    writes_committed: AtomicU64,
    batches_committed: AtomicU64,
}

/// 单机 SQLite 单写队列批量刷盘快照存储（实现 [`SessionSnapshotPort`]）。
pub struct SqliteSingleWriterSnapshotStore {
    db_path: PathBuf,
    tx: Mutex<Option<mpsc::SyncSender<WriteOp>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
    counters: Arc<SharedCounters>,
}

impl std::fmt::Debug for SqliteSingleWriterSnapshotStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteSingleWriterSnapshotStore")
            .field("db_path", &self.db_path)
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

fn open_configured_connection(db_path: &Path) -> Result<Connection, String> {
    if let Some(parent) = db_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create sqlite snapshot dir failed: {e}"))?;
        }
    }
    let conn = Connection::open(db_path)
        .map_err(|e| format!("open sqlite snapshot db {}: {e}", db_path.display()))?;
    conn.busy_timeout(Duration::from_secs(5))
        .map_err(|e| format!("set busy_timeout failed: {e}"))?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         CREATE TABLE IF NOT EXISTS session_snapshots (
             session_id TEXT PRIMARY KEY NOT NULL,
             payload TEXT NOT NULL,
             updated_at_ms INTEGER NOT NULL
         );",
    )
    .map_err(|e| format!("init sqlite snapshot schema failed: {e}"))?;
    Ok(conn)
}

/// 纯只读 WAL 连接：绝不执行 `PRAGMA journal_mode` 或 DDL，彻底避免与单写线程争用写/schema 锁。
fn open_readonly_connection(db_path: &Path) -> Result<Connection, String> {
    let conn = Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("open readonly sqlite snapshot db {}: {e}", db_path.display()))?;
    conn.busy_timeout(Duration::from_secs(5))
        .map_err(|e| format!("set readonly busy_timeout failed: {e}"))?;
    conn.execute_batch("PRAGMA query_only = ON;")
        .map_err(|e| format!("set query_only failed: {e}"))?;
    Ok(conn)
}

fn now_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn flush_batch(conn: &mut Connection, batch: Vec<WriteOp>, counters: &SharedCounters) {
    if batch.is_empty() {
        return;
    }
    let now_ms = now_unix_ms();
    let mut results: Vec<Result<bool, String>> = Vec::with_capacity(batch.len());
    let tx_res = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| format!("begin immediate snapshot tx: {e}"));

    let committed_ops = match tx_res {
        Ok(tx) => {
            let mut ok_count = 0u64;
            for op in &batch {
                match op {
                    WriteOp::SaveSnapshot {
                        session_id,
                        payload,
                        ..
                    } => {
                        let res = tx
                            .execute(
                                "INSERT INTO session_snapshots (session_id, payload, updated_at_ms)
                                 VALUES (?1, ?2, ?3)
                                 ON CONFLICT(session_id) DO UPDATE SET
                                     payload = excluded.payload,
                                     updated_at_ms = excluded.updated_at_ms",
                                rusqlite::params![session_id, payload, now_ms],
                            )
                            .map(|_| true)
                            .map_err(|e| format!("upsert session snapshot failed: {e}"));
                        if res.is_ok() {
                            ok_count += 1;
                        }
                        results.push(res);
                    }
                    WriteOp::DeleteSnapshot { session_id, .. } => {
                        let res = tx
                            .execute(
                                "DELETE FROM session_snapshots WHERE session_id = ?1",
                                [session_id],
                            )
                            .map(|rows| rows > 0)
                            .map_err(|e| format!("delete session snapshot failed: {e}"));
                        if res.is_ok() {
                            ok_count += 1;
                        }
                        results.push(res);
                    }
                    WriteOp::Shutdown => results.push(Ok(false)),
                }
            }
            if let Err(err) = tx.commit() {
                let msg = format!("commit snapshot batch tx: {err}");
                for r in &mut results {
                    *r = Err(msg.clone());
                }
                0
            } else {
                ok_count
            }
        }
        Err(err) => {
            for _ in &batch {
                results.push(Err(err.clone()));
            }
            0
        }
    };

    if committed_ops > 0 {
        counters
            .writes_committed
            .fetch_add(committed_ops, Ordering::Relaxed);
        counters.batches_committed.fetch_add(1, Ordering::Relaxed);
    }

    for (op, res) in batch.into_iter().zip(results) {
        match op {
            WriteOp::SaveSnapshot { reply, .. } => {
                let _ = reply.send(res.map(|_| ()));
            }
            WriteOp::DeleteSnapshot { reply, .. } => {
                let _ = reply.send(res);
            }
            WriteOp::Shutdown => {}
        }
    }
}

impl SqliteSingleWriterSnapshotStore {
    /// 打开（或初始化）带单写批量刷盘队列的 SQLite 快照存储。
    pub fn open(db_path: impl Into<PathBuf>) -> Result<Self, String> {
        let db_path = db_path.into();
        let mut conn = open_configured_connection(&db_path)?;
        let (tx, rx) = mpsc::sync_channel::<WriteOp>(DEFAULT_WRITER_QUEUE_CAPACITY);
        let counters = Arc::new(SharedCounters {
            writes_committed: AtomicU64::new(0),
            batches_committed: AtomicU64::new(0),
        });
        let worker_counters = Arc::clone(&counters);
        let worker = std::thread::Builder::new()
            .name("pony-sqlite-single-writer".to_string())
            .spawn(move || {
                let mut batch = Vec::with_capacity(DEFAULT_MAX_BATCH_SIZE);
                while let Ok(first) = rx.recv() {
                    if matches!(first, WriteOp::Shutdown) {
                        break;
                    }
                    batch.push(first);
                    let mut saw_shutdown = false;
                    while batch.len() < DEFAULT_MAX_BATCH_SIZE {
                        match rx.try_recv() {
                            Ok(WriteOp::Shutdown) => {
                                saw_shutdown = true;
                                break;
                            }
                            Ok(op) => batch.push(op),
                            Err(_) => break,
                        }
                    }
                    flush_batch(&mut conn, std::mem::take(&mut batch), &worker_counters);
                    if saw_shutdown {
                        break;
                    }
                }
            })
            .map_err(|e| format!("spawn sqlite single-writer thread failed: {e}"))?;

        Ok(Self {
            db_path,
            tx: Mutex::new(Some(tx)),
            worker: Mutex::new(Some(worker)),
            counters,
        })
    }

    /// 返回单写队列已提交写操作数与事务批次数统计。
    pub fn stats(&self) -> SingleWriterStats {
        SingleWriterStats {
            writes_committed: self.counters.writes_committed.load(Ordering::Relaxed),
            batches_committed: self.counters.batches_committed.load(Ordering::Relaxed),
        }
    }

    fn send_op(&self, op: WriteOp) -> Result<(), String> {
        let sender = {
            let guard = self
                .tx
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.clone()
        };
        let Some(tx) = sender else {
            return Err("sqlite single-writer already shut down".to_string());
        };
        tx.send(op)
            .map_err(|_| "sqlite single-writer channel disconnected".to_string())
    }
}

impl Drop for SqliteSingleWriterSnapshotStore {
    fn drop(&mut self) {
        if let Some(tx) = self
            .tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = tx.send(WriteOp::Shutdown);
        }
        if let Some(handle) = self
            .worker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = handle.join();
        }
    }
}

impl SessionSnapshotPort for SqliteSingleWriterSnapshotStore {
    fn load_snapshot_json(&self, session_id: &str) -> Result<Option<String>, String> {
        let key = session_id.trim();
        if key.is_empty() {
            return Ok(None);
        }
        let conn = open_readonly_connection(&self.db_path)?;
        conn.query_row(
            "SELECT payload FROM session_snapshots WHERE session_id = ?1",
            [key],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|e| format!("load session snapshot failed: {e}"))
    }

    fn save_snapshot_json(&self, session_id: &str, payload: &str) -> Result<(), String> {
        let key = session_id.trim();
        if key.is_empty() {
            return Err("session_id cannot be empty".to_string());
        }
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.send_op(WriteOp::SaveSnapshot {
            session_id: key.to_string(),
            payload: payload.to_string(),
            reply: reply_tx,
        })?;
        reply_rx
            .recv()
            .map_err(|_| "sqlite single-writer reply channel closed".to_string())?
    }

    fn delete_snapshot(&self, session_id: &str) -> Result<bool, String> {
        let key = session_id.trim();
        if key.is_empty() {
            return Ok(false);
        }
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.send_op(WriteOp::DeleteSnapshot {
            session_id: key.to_string(),
            reply: reply_tx,
        })?;
        reply_rx
            .recv()
            .map_err(|_| "sqlite single-writer reply channel closed".to_string())?
    }

    fn list_session_ids(&self) -> Result<Vec<String>, String> {
        let conn = open_readonly_connection(&self.db_path)?;
        let mut stmt = conn
            .prepare("SELECT session_id FROM session_snapshots ORDER BY updated_at_ms DESC, session_id ASC")
            .map_err(|e| format!("prepare list_session_ids failed: {e}"))?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| format!("query list_session_ids failed: {e}"))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| format!("read session_id row failed: {e}"))?);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_single_writer_20_concurrent_writers_zero_busy() {
        let dir = std::env::temp_dir().join(format!(
            "pony-sqlite-sw-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let db_path = dir.join("snapshots.db");
        let store = Arc::new(SqliteSingleWriterSnapshotStore::open(&db_path).expect("open store"));

        let mut handles = Vec::new();
        for worker_idx in 0..20usize {
            let s = Arc::clone(&store);
            handles.push(std::thread::spawn(move || {
                for step in 0..25usize {
                    let sid = format!("worker-{worker_idx}-sess-{step}");
                    let payload = format!(r#"{{"worker":{worker_idx},"step":{step}}}"#);
                    s.save_snapshot_json(&sid, &payload)
                        .expect("20-way concurrent write must not hit SQLITE_BUSY");
                }
            }));
        }
        for reader_idx in 0..4usize {
            let s = Arc::clone(&store);
            handles.push(std::thread::spawn(move || {
                for step in 0..25usize {
                    let _ = s
                        .load_snapshot_json(&format!("worker-{}-sess-{step}", reader_idx % 20))
                        .expect("concurrent readonly load must not hit SQLITE_BUSY");
                    let _ = s
                        .list_session_ids()
                        .expect("concurrent readonly list must not hit SQLITE_BUSY");
                }
            }));
        }
        for h in handles {
            h.join().expect("worker thread must not panic");
        }

        let stats = store.stats();
        assert_eq!(stats.writes_committed, 500);
        assert!(stats.batches_committed >= 1);
        assert_eq!(store.list_session_ids().expect("list").len(), 500);
        assert_eq!(
            store
                .load_snapshot_json("worker-19-sess-24")
                .expect("load")
                .as_deref(),
            Some(r#"{"worker":19,"step":24}"#)
        );
        assert!(store.delete_snapshot("worker-0-sess-0").expect("delete"));
        assert!(!store.delete_snapshot("worker-0-sess-0").expect("delete again"));
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
