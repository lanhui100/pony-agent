//! B1795665157821：Zstd 校验和分帧会话日志（`.jsonl.zstd`）。
//!
//! 每批追加编码为**一个独立的标准 Zstd 帧**并开启 32-bit XXH64 帧尾校验和
//!（`Encoder::include_checksum(true)`）：
//! 1. 多帧直接拼接即合法 `.jsonl.zstd` 文件（RFC 8878），无需重写历史前缀；
//! 2. 每帧自带校验和，读取时逐帧校验完整性，遇到进程崩溃留下的撕裂尾帧自动停在最后一个完整行；
//! 3. 兼容既有的单行 JSONL 事件格式（[`SessionLogEvent`] / `{"seq","ts","cmd"}`）。

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};

use super::log_store::{LogStoreError, SessionLogEvent};

/// 压缩后的会话日志文件名（与 `session.jsonl` 同目录）。
pub const SESSION_LOG_ZSTD_FILE_NAME: &str = "session.jsonl.zstd";

/// 默认 Zstd 压缩级别（3 = 速度与压缩率平衡，JSONL 文本典型压缩比 5x–10x）。
pub const DEFAULT_ZSTD_LEVEL: i32 = 3;

/// 将一批 JSONL 字节编码为单个带 XXH64 校验和的 Zstd 帧并追加写入 `zstd_path`。
pub fn append_checksummed_zstd_frame(
    zstd_path: &Path,
    jsonl_bytes: &[u8],
    level: i32,
) -> Result<u64, LogStoreError> {
    if jsonl_bytes.is_empty() {
        return Ok(0);
    }
    if let Some(parent) = zstd_path.parent() {
        fs::create_dir_all(parent).map_err(|source| LogStoreError::Io {
            context: format!("create zstd log parent dir `{}`", parent.display()),
            source,
        })?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(zstd_path)
        .map_err(|source| LogStoreError::Io {
            context: format!("open zstd log for append `{}`", zstd_path.display()),
            source,
        })?;

    let mut encoder = zstd::stream::write::Encoder::new(&mut file, level).map_err(|source| {
        LogStoreError::Io {
            context: format!("init zstd encoder for `{}`", zstd_path.display()),
            source,
        }
    })?;
    encoder.include_checksum(true).map_err(|source| LogStoreError::Io {
        context: format!("enable zstd frame checksum `{}`", zstd_path.display()),
        source,
    })?;
    encoder.write_all(jsonl_bytes).map_err(|source| LogStoreError::Io {
        context: format!("write zstd frame `{}`", zstd_path.display()),
        source,
    })?;
    let file_ref = encoder.finish().map_err(|source| LogStoreError::Io {
        context: format!("finish zstd frame `{}`", zstd_path.display()),
        source,
    })?;
    file_ref.sync_all().map_err(|source| LogStoreError::Io {
        context: format!("sync zstd log `{}`", zstd_path.display()),
        source,
    })?;
    let len = file_ref
        .metadata()
        .map(|m| m.len())
        .unwrap_or(0);
    Ok(len)
}


/// 容错解压 `.jsonl.zstd` 为 UTF-8 文本（撕裂尾帧时保留已完整解出的前缀）。
pub fn decode_zstd_to_string_tolerant(zstd_path: &Path) -> Result<String, LogStoreError> {
    let file = File::open(zstd_path).map_err(|source| LogStoreError::Io {
        context: format!("open zstd log `{}`", zstd_path.display()),
        source,
    })?;
    let mut decoder = zstd::stream::read::Decoder::new(BufReader::new(file)).map_err(|source| {
        LogStoreError::Io {
            context: format!("init zstd decoder `{}`", zstd_path.display()),
            source,
        }
    })?;
    decoder.window_log_max(31).map_err(|source| LogStoreError::Io {
        context: "configure zstd decoder window".to_string(),
        source,
    })?;
    let mut decompressed = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    loop {
        match decoder.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => decompressed.extend_from_slice(&chunk[..n]),
            Err(err) => {
                if decompressed.is_empty() {
                    return Err(LogStoreError::Io {
                        context: format!("decode zstd log `{}`", zstd_path.display()),
                        source: err,
                    });
                }
                break;
            }
        }
    }
    Ok(String::from_utf8_lossy(&decompressed).into_owned())
}

/// 从 `.jsonl.zstd` 读取事件（校验和失败或撕裂尾帧时在最后一条完整事件处安全停下）。
pub fn read_zstd_events(
    zstd_path: &Path,
    after_seq: Option<u64>,
) -> Result<Vec<SessionLogEvent>, LogStoreError> {
    let file = File::open(zstd_path).map_err(|source| LogStoreError::Io {
        context: format!("open zstd log `{}`", zstd_path.display()),
        source,
    })?;
    let mut decoder = zstd::stream::read::Decoder::new(BufReader::new(file)).map_err(|source| {
        LogStoreError::Io {
            context: format!("init zstd decoder `{}`", zstd_path.display()),
            source,
        }
    })?;
    // 关键：允许读取多帧拼接流（each append is a separate checksummed frame）。
    decoder.window_log_max(31).map_err(|source| LogStoreError::Io {
        context: "configure zstd decoder window".to_string(),
        source,
    })?;

    let mut decompressed = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    loop {
        match decoder.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => decompressed.extend_from_slice(&chunk[..n]),
            Err(err) => {
                // 撕裂尾帧 / 校验和不匹配：如果已解出完整前缀，保留完整行，丢弃尾部残片；
                // 若连首帧都无法解出则显式报错。
                if decompressed.is_empty() {
                    return Err(LogStoreError::Io {
                        context: format!("decode zstd log `{}`", zstd_path.display()),
                        source: err,
                    });
                }
                break;
            }
        }
    }

    let mut events = Vec::new();
    let mut reader = BufReader::new(decompressed.as_slice());
    let mut line = String::new();
    let mut is_first_line = true;
    loop {
        line.clear();
        let read = reader.read_line(&mut line).map_err(|source| LogStoreError::Io {
            context: format!("read decoded zstd line `{}`", zstd_path.display()),
            source,
        })?;
        if read == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if is_first_line {
            is_first_line = false;
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
                if val.get("type").and_then(|v| v.as_str()) == Some("session") {
                    continue;
                }
            }
        }
        let Ok(event) = serde_json::from_str::<SessionLogEvent>(trimmed) else {
            break;
        };
        if let Some(floor) = after_seq {
            if event.seq <= floor {
                continue;
            }
        }
        events.push(event);
    }
    Ok(events)
}

/// 将明文 `session.jsonl` 压缩为校验和分帧 `session.jsonl.zstd`（原子写 + 回读校验）。
///
/// 返回 `(plain_bytes, zstd_bytes)`。
const FRAME_CHUNK_BYTES: usize = 256 * 1024;

#[expect(clippy::fn_params_excessive_bools, reason = "Explicit caller flag for retaining or removing plain source after verified roundtrip")]
pub fn compact_plain_log_to_zstd(
    plain_path: &Path,
    zstd_path: &Path,
    remove_plain: bool,
) -> Result<(u64, u64), LogStoreError> {
    let plain_bytes = fs::read(plain_path).map_err(|source| LogStoreError::Io {
        context: format!("read plain log `{}`", plain_path.display()),
        source,
    })?;
    let plain_len = u64::try_from(plain_bytes.len()).unwrap_or(u64::MAX);
    let tmp_path = tmp_zstd_path(zstd_path);
    if tmp_path.exists() {
        let _ = fs::remove_file(&tmp_path);
    }
    if plain_bytes.is_empty() {
        append_checksummed_zstd_frame(&tmp_path, b"", DEFAULT_ZSTD_LEVEL)?;
    } else {
        let mut offset = 0usize;
        while offset < plain_bytes.len() {
            let max_end = (offset + FRAME_CHUNK_BYTES).min(plain_bytes.len());
            let end = if max_end == plain_bytes.len() {
                max_end
            } else {
                // 尽量按换行符切帧边界
                plain_bytes[offset..max_end]
                    .iter()
                    .rposition(|&b| b == b'\n')
                    .map_or(max_end, |pos| offset + pos + 1)
            };
            append_checksummed_zstd_frame(&tmp_path, &plain_bytes[offset..end], DEFAULT_ZSTD_LEVEL)?;
            offset = end;
        }
    }

    // 回读校验：确保压缩后的字节流可完整解出并与原文一致
    let roundtrip = decode_all_zstd_bytes(&tmp_path)?;
    if roundtrip != plain_bytes {
        let _ = fs::remove_file(&tmp_path);
        return Err(LogStoreError::Serialize {
            reason: format!("zstd roundtrip mismatch for `{}`", plain_path.display()),
        });
    }

    fs::rename(&tmp_path, zstd_path).map_err(|source| LogStoreError::Io {
        context: format!("rename zstd log `{}`", zstd_path.display()),
        source,
    })?;
    let zstd_len = fs::metadata(zstd_path).map(|m| m.len()).unwrap_or(0);
    if remove_plain {
        let _ = fs::remove_file(plain_path);
    }
    Ok((plain_len, zstd_len))
}

fn decode_all_zstd_bytes(zstd_path: &Path) -> Result<Vec<u8>, LogStoreError> {
    let file = File::open(zstd_path).map_err(|source| LogStoreError::Io {
        context: format!("open zstd for verify `{}`", zstd_path.display()),
        source,
    })?;
    let mut decoder = zstd::stream::read::Decoder::new(BufReader::new(file)).map_err(|source| {
        LogStoreError::Io {
            context: format!("init zstd verify decoder `{}`", zstd_path.display()),
            source,
        }
    })?;
    let mut out = Vec::new();
    decoder.read_to_end(&mut out).map_err(|source| LogStoreError::Io {
        context: format!("verify zstd decode `{}`", zstd_path.display()),
        source,
    })?;
    Ok(out)
}

fn tmp_zstd_path(zstd_path: &Path) -> PathBuf {
    let file_name = zstd_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("session.jsonl.zstd");
    zstd_path.with_file_name(format!(".{file_name}.tmp.{}", std::process::id()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksummed_multiframe_append_and_compact_roundtrip() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("pony-zstd-test-{stamp}"));
        fs::create_dir_all(&dir).expect("mkdir");
        let zstd_path = dir.join(SESSION_LOG_ZSTD_FILE_NAME);

        let header = "{\"type\":\"session\",\"version\":1,\"id\":\"s1\",\"cwd\":\"/tmp\",\"createdAt\":1}\n";
        let ev0 = "{\"seq\":0,\"type\":\"user_message\",\"ts\":10,\"payload\":{\"text\":\"hello\"}}\n";
        let ev1 = "{\"seq\":1,\"type\":\"assistant_message\",\"ts\":20,\"payload\":{\"text\":\"world\"}}\n";

        append_checksummed_zstd_frame(&zstd_path, header.as_bytes(), DEFAULT_ZSTD_LEVEL)
            .expect("frame 0");
        append_checksummed_zstd_frame(&zstd_path, ev0.as_bytes(), DEFAULT_ZSTD_LEVEL)
            .expect("frame 1");
        append_checksummed_zstd_frame(&zstd_path, ev1.as_bytes(), DEFAULT_ZSTD_LEVEL)
            .expect("frame 2");

        let all = read_zstd_events(&zstd_path, None).expect("read all");
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].seq, 0);
        assert_eq!(all[1].seq, 1);

        let suffix = read_zstd_events(&zstd_path, Some(0)).expect("read suffix");
        assert_eq!(suffix.len(), 1);
        assert_eq!(suffix[0].seq, 1);

        // 模拟明文日志压缩迁移
        let plain_path = dir.join("session.jsonl");
        let zstd_compacted = dir.join("compacted.jsonl.zstd");
        let mut big = String::from(header);
        for i in 0..50u64 {
            big.push_str(&format!(
                "{{\"seq\":{i},\"type\":\"turn_event\",\"ts\":{ts},\"payload\":{{\"body\":\"repeated payload content for zstd compression ratio check {i}\"}}}}\n",
                ts = 100 + i
            ));
        }
        fs::write(&plain_path, big.as_bytes()).expect("write plain");
        let (plain_len, zstd_len) =
            compact_plain_log_to_zstd(&plain_path, &zstd_compacted, false).expect("compact");
        assert!(zstd_len < plain_len, "zstd ({zstd_len}) must shrink plain ({plain_len})");
        let compacted_events = read_zstd_events(&zstd_compacted, Some(47)).expect("read compacted");
        assert_eq!(compacted_events.len(), 2);
        assert_eq!(compacted_events[0].seq, 48);
        assert_eq!(compacted_events[1].seq, 49);

        let _ = fs::remove_dir_all(&dir);
    }
}
