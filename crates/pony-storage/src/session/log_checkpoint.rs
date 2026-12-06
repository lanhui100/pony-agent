//! B1795665157821：有界、可丢弃的会话 Checkpoint（`asOfSeq` 水位 + 摘要）与冷会话后缀重放。
//!
//! 契约：
//! 1. Checkpoint **不是真源**——只是按 `as_of_seq` 截断的历史投影缓存，Zstd 压缩存储在
//!    `<session_dir>/checkpoint.zstd`；丢失或损坏时静默丢弃并回退从 `seq 0` 重放。
//! 2. 历史列表与 trace 列表有界裁剪（默认仅保留最近 `MAX_CHECKPOINT_HISTORY_ITEMS` 条），
//!    防止长会话启动装载把内存撑爆。
//! 3. 读取会话时若命中 Checkpoint，仅重放 `seq > as_of_seq` 的增量后缀事件，避免全库/全日志扫描。

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::log_store::{LogStoreError, SessionLogEvent, SessionLogStore};
use super::log_zstd::{read_zstd_events, DEFAULT_ZSTD_LEVEL, SESSION_LOG_ZSTD_FILE_NAME};
use super::{TurnHistoryMessage, TurnTraceRecord};

pub const SESSION_CHECKPOINT_FILE_NAME: &str = "checkpoint.zstd";
pub const CHECKPOINT_FORMAT_VERSION: u32 = 1;
pub const MAX_CHECKPOINT_HISTORY_ITEMS: usize = 200;
pub const MAX_CHECKPOINT_TRACE_ITEMS: usize = 100;

/// 有界可丢弃 Checkpoint（`asOfSeq` 水位 + 摘要 + 最近有界历史窗口）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionCheckpoint {
    pub version: u32,
    pub session_id: String,
    pub as_of_seq: u64,
    pub turn_count: usize,
    pub summary: String,
    #[serde(default)]
    pub history: Vec<TurnHistoryMessage>,
    #[serde(default)]
    pub turn_trace_history: Vec<TurnTraceRecord>,
    pub updated_at_ms: u64,
}

impl SessionCheckpoint {
    /// 按有界窗口裁剪构造 Checkpoint（丢弃过老前缀，保留摘要与水位）。
    pub fn bounded(
        session_id: impl Into<String>,
        as_of_seq: u64,
        turn_count: usize,
        summary: impl Into<String>,
        history: &[TurnHistoryMessage],
        turn_trace_history: &[TurnTraceRecord],
        updated_at_ms: u64,
    ) -> Self {
        let hist_start = history.len().saturating_sub(MAX_CHECKPOINT_HISTORY_ITEMS);
        let trace_start = turn_trace_history
            .len()
            .saturating_sub(MAX_CHECKPOINT_TRACE_ITEMS);
        Self {
            version: CHECKPOINT_FORMAT_VERSION,
            session_id: session_id.into(),
            as_of_seq,
            turn_count,
            summary: summary.into(),
            history: history[hist_start..].to_vec(),
            turn_trace_history: turn_trace_history[trace_start..].to_vec(),
            updated_at_ms,
        }
    }
}

/// 原子写入 Zstd 压缩的 Checkpoint（写临时文件 + rename）。
pub fn save_checkpoint(
    checkpoint_path: &Path,
    checkpoint: &SessionCheckpoint,
) -> Result<(), LogStoreError> {
    if let Some(parent) = checkpoint_path.parent() {
        fs::create_dir_all(parent).map_err(|source| LogStoreError::Io {
            context: format!("create checkpoint parent `{}`", parent.display()),
            source,
        })?;
    }
    let json = serde_json::to_vec(checkpoint).map_err(|e| LogStoreError::Serialize {
        reason: format!("serialize checkpoint: {e}"),
    })?;
    let tmp = tmp_checkpoint_path(checkpoint_path);
    let file = File::create(&tmp).map_err(|source| LogStoreError::Io {
        context: format!("create checkpoint tmp `{}`", tmp.display()),
        source,
    })?;
    let mut encoder = zstd::stream::write::Encoder::new(file, DEFAULT_ZSTD_LEVEL).map_err(|source| {
        LogStoreError::Io {
            context: format!("init checkpoint encoder `{}`", tmp.display()),
            source,
        }
    })?;
    encoder.include_checksum(true).map_err(|source| LogStoreError::Io {
        context: "enable checkpoint checksum".to_string(),
        source,
    })?;
    encoder.write_all(&json).map_err(|source| LogStoreError::Io {
        context: "write checkpoint payload".to_string(),
        source,
    })?;
    let file_ref = encoder.finish().map_err(|source| LogStoreError::Io {
        context: "finish checkpoint frame".to_string(),
        source,
    })?;
    file_ref.sync_all().map_err(|source| LogStoreError::Io {
        context: "sync checkpoint tmp".to_string(),
        source,
    })?;
    fs::rename(&tmp, checkpoint_path).map_err(|source| LogStoreError::Io {
        context: format!("rename checkpoint `{}`", checkpoint_path.display()),
        source,
    })?;
    Ok(())
}

/// 加载 Checkpoint；不存在或损坏时返回 `None`（可丢弃语义，绝不阻塞恢复）。
pub fn load_checkpoint_if_valid(checkpoint_path: &Path) -> Option<SessionCheckpoint> {
    let file = File::open(checkpoint_path).ok()?;
    let mut decoder = zstd::stream::read::Decoder::new(file).ok()?;
    let mut raw = Vec::new();
    decoder.read_to_end(&mut raw).ok()?;
    let cp: SessionCheckpoint = serde_json::from_slice(&raw).ok()?;
    if cp.version != CHECKPOINT_FORMAT_VERSION || cp.session_id.trim().is_empty() {
        return None;
    }
    Some(cp)
}

/// 冷会话按需后缀重放结果：若存在有效 Checkpoint，则只重放 `seq > as_of_seq` 的后缀事件；
/// 否则从 `seq 0` 全量重放（优先 `.jsonl.zstd`，回退 `.jsonl`）。
#[derive(Debug)]
pub struct CheckpointSuffixReplay {
    pub checkpoint: Option<SessionCheckpoint>,
    pub tail_events: Vec<SessionLogEvent>,
}

pub fn replay_session_from_checkpoint_or_log(
    log_store: &SessionLogStore,
    session_id: &str,
) -> Result<CheckpointSuffixReplay, LogStoreError> {
    let session_dir = log_store.resolve_session_dir(session_id)?;
    let cp_path = session_dir.join(SESSION_CHECKPOINT_FILE_NAME);
    let checkpoint = load_checkpoint_if_valid(&cp_path);
    let after_seq = checkpoint.as_ref().map(|cp| cp.as_of_seq);

    let zstd_path = session_dir.join(SESSION_LOG_ZSTD_FILE_NAME);
    let tail_events = if zstd_path.is_file() {
        read_zstd_events(&zstd_path, after_seq)?
    } else {
        let mut reader = log_store.open_read(session_id, after_seq)?;
        reader.collect_events()?
    };

    Ok(CheckpointSuffixReplay {
        checkpoint,
        tail_events,
    })
}

fn tmp_checkpoint_path(checkpoint_path: &Path) -> PathBuf {
    let name = checkpoint_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("checkpoint.zstd");
    checkpoint_path.with_file_name(format!(".{name}.tmp.{}", std::process::id()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::log_zstd::append_checksummed_zstd_frame;

    #[test]
    fn bounded_checkpoint_and_suffix_replay_skips_prefix() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root = std::env::temp_dir().join(format!("pony-cp-test-{stamp}"));
        let store = SessionLogStore::new(&root);
        let log_dir = root.join("--tmp--").join("s1");
        fs::create_dir_all(&log_dir).expect("mkdir");

        // 写 3 条事件到 .jsonl.zstd
        let zstd_path = log_dir.join(SESSION_LOG_ZSTD_FILE_NAME);
        let payload = concat!(
            "{\"type\":\"session\",\"version\":1,\"id\":\"s1\",\"cwd\":\"/tmp\",\"createdAt\":1}\n",
            "{\"seq\":0,\"type\":\"user_message\",\"ts\":10,\"payload\":{\"text\":\"m0\"}}\n",
            "{\"seq\":1,\"type\":\"assistant_message\",\"ts\":20,\"payload\":{\"text\":\"m1\"}}\n",
            "{\"seq\":2,\"type\":\"user_message\",\"ts\":30,\"payload\":{\"text\":\"m2\"}}\n",
        );
        append_checksummed_zstd_frame(&zstd_path, payload.as_bytes(), DEFAULT_ZSTD_LEVEL)
            .expect("write zstd");

        // 保存 asOfSeq = 1 的有界 checkpoint（验证超长历史裁剪）
        let long_history: Vec<TurnHistoryMessage> = (0..250)
            .map(|i| TurnHistoryMessage {
                role: "user".into(),
                kind: None,
                content: format!("msg-{i}"),
                reasoning_content: None,
                attachments: Vec::new(),
                model_name: None,
                turn_id: None,
                status: None,
                token_count: None,
            })
            .collect();
        let cp = SessionCheckpoint::bounded("s1", 1, 2, "sum", &long_history, &[], 20);
        assert_eq!(cp.history.len(), MAX_CHECKPOINT_HISTORY_ITEMS);
        assert_eq!(cp.history.first().unwrap().content, "msg-50");
        let cp_path = log_dir.join(SESSION_CHECKPOINT_FILE_NAME);
        save_checkpoint(&cp_path, &cp).expect("save cp");

        // 后缀重放只读 seq > 1（即 seq == 2）
        let replay = replay_session_from_checkpoint_or_log(&store, "s1").expect("replay");
        assert_eq!(replay.checkpoint.as_ref().unwrap().as_of_seq, 1);
        assert_eq!(replay.tail_events.len(), 1);
        assert_eq!(replay.tail_events[0].seq, 2);

        // 损坏 checkpoint 必须静默丢弃并回退全量重放（seq 0..=2）
        fs::write(&cp_path, b"corrupted-checkpoint-bytes").expect("corrupt cp");
        let fallback = replay_session_from_checkpoint_or_log(&store, "s1").expect("fallback");
        assert!(fallback.checkpoint.is_none());
        assert_eq!(fallback.tail_events.len(), 3);

        let _ = fs::remove_dir_all(&root);
    }
}
