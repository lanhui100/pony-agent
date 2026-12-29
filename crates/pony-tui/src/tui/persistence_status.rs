//! 退出提示需要的**持久化事实采集**（ADR 0106 遗留能力，P1 后仍保留）。
//!
//! 历史事故：第二个 `pony` TUI 抢不到 `sessions.db.lock` → 静默降级只读 → 每轮提交失败 →
//! 退出时仍打印 `pony resume <id>` 的假承诺。ADR 0106 用「启动即拒绝」解决；
//! **ADR 0107 §5 P1 已取代该锁语义**（多进程可写、`<db>.lock` 只服务维护），
//! 故启动预检退役，只保留本模块的第二项职责：
//!
//! - [`session_persistence_evidence`] / [`SaveFailureWitness`]：退出提示所需的**事实**
//!   （该 id 到底落没落库、本次运行期间有没有保存失败），文案骨架在 `tui/terminal.rs`。
//!
//! 纪律：判定函数是**纯函数**（可单测），IO 只出现在「采集事实」的薄函数里。

use std::path::{Path, PathBuf};

use pony_agent_core::agent::session::SessionStore;
use pony_agent_core::agent::sqlite_session::default_sqlite_path;

use super::PersistenceEvidence;

/// 该会话 id 是否**真的**在会话库里（有可恢复历史）。
///
/// 数据源是既有 API `SessionStore::new().list_sessions()`（只读；`list_sessions` 只返回
/// `session_is_persistable` 的行，因此「0 轮、无任何内容」的会话会被判 `NotPersisted`——
/// 那本来也没有可恢复历史，与用户直觉一致）。
///
/// **接线点**：另一位队友正在加廉价的 `session_exists(id)`；切换时只改这一处（函数签名与
/// 语义不变），调用点 `run_tui` 无需改动。
pub fn session_persistence_evidence(session_id: &str) -> PersistenceEvidence {
    // P1：退出路径同样不能整库装载（一次 `SessionStore::new()` = 日志 fold + 自愈 + 可能的
    // 整包回写）。这里只发一条只读 SELECT；失败才退回整库视图（慢但语义不变）。
    let db_path = default_sqlite_path();
    let cheap = pony_agent_core::agent::session::load_session_meta_rows(&db_path)
        .map(|rows| rows.iter().any(|row| row.conversation_id == session_id));
    let persisted = match cheap {
        Ok(persisted) => persisted,
        Err(error) => {
            eprintln!(
                "[pony-agent][session] persistence_evidence_fallback：快速查询失败，退回整库视图（{error}）"
            );
            SessionStore::new()
                .list_sessions()
                .iter()
                .any(|session| session.conversation_id == session_id)
        }
    };
    if persisted {
        PersistenceEvidence::Persisted
    } else {
        PersistenceEvidence::NotPersisted
    }
}

/// 运行期「保存失败」的目击者：只扫描**本次运行新增**的那段运行日志。
///
/// 为什么用日志而不是计数器：提交失败目前只 `eprintln!`（`store_stage0::commit_store`），
/// 而 TUI 的 stderr 已被 dup2 进运行日志——那段日志就是现成的、零侵入的事实源。记录启动
/// 时的文件长度，退出时只看新增部分，历史运行里的旧失败不会被算进本次。
#[derive(Debug)]
pub struct SaveFailureWitness {
    path: Option<PathBuf>,
    offset: u64,
}

/// 提交/落盘失败在现场留下的字样（覆盖 `commit_store` 与 ADR 0107 `persist_commands_batch` 两条写路径）。
const SAVE_FAILURE_MARKERS: [&str; 10] = [
    "数据可能丢失",
    "commit_boundary_failed",
    "attempt to write a readonly database",
    "single_instance_lock_denied",
    "save_to_backend 失败",
    "append_turn batch persist failed",
    "会话日志（真源）写入失败",
    "epoch_precheck_unavailable",
    "SQLite batch command busy 重试耗尽",
    "session_writer_busy",
];

/// 单次扫描上限：日志轮转异常时不要把退出流程拖成一次整文件读。
const MAX_SCAN_BYTES: u64 = 1024 * 1024;

impl SaveFailureWitness {
    /// 记录「本次运行的日志起点」（在 stderr 重定向**之前**调用）。
    pub fn capture(path: Option<&Path>) -> Self {
        let offset = path
            .and_then(|path| std::fs::metadata(path).ok())
            .map_or(0, |metadata| metadata.len());
        Self {
            path: path.map(Path::to_path_buf),
            offset,
        }
    }

    /// 本次运行期间是否出现过保存失败（读不到日志 ⇒ `false`，不阻塞退出）。
    #[expect(clippy::items_after_statements, reason = "局部常量/辅助项紧邻使用点定义以保持上下文集中")]
    #[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
    pub fn observed_save_failure(&self) -> bool {
        let Some(path) = self.path.as_deref() else {
            return false;
        };
        let Ok(file) = std::fs::File::open(path) else {
            return false;
        };
        let len = file.metadata().map(|metadata| metadata.len()).unwrap_or(0);
        if len <= self.offset {
            return false;
        }
        use std::io::{Read, Seek, SeekFrom};
        let mut file = file;
        if self.offset > 0 && file.seek(SeekFrom::Start(self.offset)).is_err() {
            return false;
        }
        let take = (len - self.offset).min(MAX_SCAN_BYTES) as usize;
        let mut buffer = vec![0u8; take];
        if file.read_exact(&mut buffer).is_err() {
            return false;
        }
        segment_reports_save_failure(&String::from_utf8_lossy(&buffer))
    }
}

/// 纯判定：这段日志里有没有保存失败的痕迹。
fn segment_reports_save_failure(segment: &str) -> bool {
    SAVE_FAILURE_MARKERS
        .iter()
        .any(|marker| segment.contains(marker))
}

/// 退出提示里要展示的运行日志路径（缺省日志路径也告诉用户，便于自查）。
pub fn runtime_log_display(path: Option<&Path>) -> String {
    match path {
        Some(path) => path.display().to_string(),
        None => super::tui_runtime_log_path().map_or_else(|| "(未启用运行日志)".to_string(), |path| path.display().to_string()),
    }
}

/// 退出提示的**唯一接线点**（顺序敏感）。
///
/// 先取「本次运行有没有保存失败」，再查库：查库本身可能往运行日志追加诊断行，顺序颠倒会把
/// 自查噪声算成运行期失败（= 对用户谎报数据丢失）。
pub fn emit_exit_hint(
    session_id: &str,
    save_failure_witness: &SaveFailureWitness,
    runtime_log_path: Option<&Path>,
) {
    let save_failure_observed = save_failure_witness.observed_save_failure();
    let evidence = session_persistence_evidence(session_id);
    super::print_resume_hint_with_evidence(
        session_id,
        evidence,
        save_failure_observed,
        &runtime_log_display(runtime_log_path),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_failure_segment_detection_matches_commit_store_messages() {
        assert!(segment_reports_save_failure(
            "[pony-agent][session] save_to_backend 失败：commit_boundary_failed（数据可能丢失）"
        ));
        assert!(segment_reports_save_failure(
            "commit_boundary_failed: begin immediate tx: attempt to write a readonly database"
        ));
        assert!(segment_reports_save_failure(
            "single_instance_lock_denied: /x/sessions.db.lock holder pid=1 cmd=pony since=1"
        ));
        assert!(segment_reports_save_failure(
            "[pony-agent][session] append_turn_with_kind_and_trace error: BackendFailure(\"append_turn batch persist failed: Failed\")"
        ));
        assert!(segment_reports_save_failure(
            "[pony-agent][session] 会话日志（真源）写入失败，SQLite 索引未改动：Permission denied"
        ));
        assert!(segment_reports_save_failure(
            "[pony-agent][session] epoch_precheck_unavailable（fail-closed：不写日志、整批 Failed）：unable to open database"
        ));
        assert!(segment_reports_save_failure(
            "[pony-agent][session] SQLite batch command busy 重试耗尽（attempt=2，共 15000ms）：database is locked"
        ));
        assert!(segment_reports_save_failure(
            "[pony-agent][session] session_writer_busy: 同一会话正被另一个进程写，本次写入拒绝（不影响其它会话）：locked"
        ));
        assert!(
            !segment_reports_save_failure(
                "[pony-agent][session] commit_boundary_committed: label=save_to_backend session_count=1 elapsed_ms=3"
            ),
            "成功提交的日志不得被判成保存失败"
        );
        assert!(
            !segment_reports_save_failure(
                "[pony-agent][session] index_deferred: session=pa_1 outcome=LogPersisted total=1 （会话日志已落盘、SQLite 索引滞后）"
            ),
            "日志已落盘的索引滞后不得误报为数据丢失"
        );
    }

    #[test]
    fn witness_only_scans_bytes_written_after_capture() {
        let dir = std::env::temp_dir().join(format!(
            "pony-save-failure-witness-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let log = dir.join("tui-runtime.log");
        // 上一次运行留下的失败痕迹必须**不**算进本次。
        std::fs::write(&log, "旧记录：commit_boundary_failed（数据可能丢失）\n").expect("seed log");
        let witness = SaveFailureWitness::capture(Some(&log));
        assert!(
            !witness.observed_save_failure(),
            "启动前已有的旧痕迹不得算作本次运行失败"
        );
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&log)
            .expect("open log");
        writeln!(file, "本次：save_to_backend 失败：commit_boundary_failed（数据可能丢失）")
            .expect("append log");
        assert!(
            witness.observed_save_failure(),
            "本次运行新增的失败痕迹必须被识别"
        );
        let _ = std::fs::remove_file(&log);
        let _ = std::fs::remove_dir(&dir);
    }
}
