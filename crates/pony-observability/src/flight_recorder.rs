//! 后端与 OS 级低开销飞行记录仪（Flight Recorder）。
//!
//! 设计目标：
//! - 热路径（`git` spawn、`log_store::sync_all`、`AgentStateTracker` 写盘、同步 IPC 命令）
//!   仅执行 `AtomicU64` 累加与 CAS 取最大值（零锁、零分配、零 I/O），绝不反噬性能；
//! - 后台低频采样线程（默认 2s 周期）把窗口增量写入纯内存环形缓冲（450 帧 ≈ 15 分钟）；
//! - 仅当命中异常阈值（前端中/重度卡顿、单窗 `git_spawn >= 4`、`fsync_max >= 50ms`、
//!   `lease_lock_hold_max >= 50ms`、`sync_cmd_max >= 100ms`）或显式导出/退出时，才把
//!   自包含诊断快照写入 `<data_dir>/diagnostics/flight-recorder-latest.json` 及滚动异常文件
//!   `stall-incident-<ts>.json`（保留最近 10 份，**禁止调 `sync_all()`**）。

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 默认采样周期（毫秒）。
pub const SAMPLE_INTERVAL_MS: u64 = 2_000;
/// 内存环形缓冲容量（450 × 2s = 15 分钟）。
pub const RING_BUFFER_CAPACITY: usize = 450;
/// 自动异常落盘冷却时间（避免连续卡顿时高频写盘）。
pub const AUTO_DUMP_COOLDOWN_MS: u64 = 30_000;
/// 最多保留的异常快照文件数。
pub const MAX_INCIDENT_FILES: usize = 10;

/// 自动触发阈值。
pub const GIT_SPAWN_ANOMALY_THRESHOLD: u64 = 4;
pub const LOG_FSYNC_ANOMALY_MS: u64 = 50;
pub const LEASE_LOCK_HOLD_ANOMALY_MS: u64 = 50;
pub const SYNC_CMD_ANOMALY_MS: u64 = 100;
pub const FRONTEND_STALL_TRIGGER_MS: i64 = 200;

/// 全局开关（默认开启：用户确认 "默认开启，加开关"）。
static ENABLED: AtomicBool = AtomicBool::new(true);
static SAMPLER_STARTED: AtomicBool = AtomicBool::new(false);

// 热路径原子计数器（每个采样周期 swap(0) 消费）。
static GIT_SPAWN_COUNT: AtomicU64 = AtomicU64::new(0);
static GIT_SPAWN_MAX_MS: AtomicU64 = AtomicU64::new(0);
static GIT_NO_WINDOW_MISSING_COUNT: AtomicU64 = AtomicU64::new(0);

static LEASE_PERSIST_COUNT: AtomicU64 = AtomicU64::new(0);
static LEASE_PERSIST_MAX_MS: AtomicU64 = AtomicU64::new(0);
static LEASE_LOCK_HOLD_MAX_MS: AtomicU64 = AtomicU64::new(0);

static LOG_FSYNC_COUNT: AtomicU64 = AtomicU64::new(0);
static LOG_FSYNC_MAX_MS: AtomicU64 = AtomicU64::new(0);

static SYNC_CMD_COUNT: AtomicU64 = AtomicU64::new(0);
static SYNC_CMD_SLOW_COUNT: AtomicU64 = AtomicU64::new(0);
static SYNC_CMD_MAX_MS: AtomicU64 = AtomicU64::new(0);

static PENDING_FRONTEND_STALL_GAP_MS: AtomicI64 = AtomicI64::new(0);

// 瞬时状态计数（由宿主/核心层更新）。
static ACTIVE_SESSIONS: AtomicU64 = AtomicU64::new(0);
static ACTIVE_TEAMMATES: AtomicU64 = AtomicU64::new(0);
static ACTIVE_SUBAGENTS: AtomicU64 = AtomicU64::new(0);
static ORPHAN_WORKERS: AtomicU64 = AtomicU64::new(0);
static WAL_BYTES: AtomicU64 = AtomicU64::new(0);

static LAST_AUTO_DUMP_MS: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlightRecorderWindow {
    pub ts_wall_ms: u64,
    pub git_spawn_count: u64,
    pub git_spawn_max_ms: u64,
    pub git_no_window_missing_count: u64,
    pub lease_persist_count: u64,
    pub lease_persist_max_ms: u64,
    pub lease_lock_hold_max_ms: u64,
    pub log_fsync_count: u64,
    pub log_fsync_max_ms: u64,
    pub sync_cmd_count: u64,
    pub sync_cmd_slow_count: u64,
    pub sync_cmd_max_ms: u64,
    pub slowest_cmd_name: Option<String>,
    pub slowest_git_label: Option<String>,
    pub frontend_stall_gap_ms: i64,
    pub active_sessions: u64,
    pub active_teammates: u64,
    pub active_subagents: u64,
    pub orphan_workers: u64,
    pub wal_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anomaly_reason: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlightRecorderSummary {
    pub trigger: String,
    pub exported_at_ms: u64,
    pub enabled: bool,
    pub window_count: usize,
    pub anomaly_window_count: usize,
    pub total_git_spawns: u64,
    pub total_git_no_window_missing: u64,
    pub peak_git_spawn_max_ms: u64,
    pub total_lease_persists: u64,
    pub peak_lease_lock_hold_ms: u64,
    pub peak_lease_persist_ms: u64,
    pub total_log_fsyncs: u64,
    pub peak_log_fsync_ms: u64,
    pub total_sync_cmd_slow: u64,
    pub peak_sync_cmd_ms: u64,
    pub peak_frontend_stall_gap_ms: i64,
    pub latest_wal_bytes: u64,
    pub latest_active_teammates: u64,
    pub latest_active_subagents: u64,
    pub latest_orphan_workers: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlightRecorderSnapshot {
    pub schema_version: u32,
    pub summary: FlightRecorderSummary,
    pub timeline: Vec<FlightRecorderWindow>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub frontend_stalls: Vec<Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlightRecorderStatus {
    pub enabled: bool,
    pub diagnostics_dir: String,
    pub latest_file: Option<String>,
    pub incident_count: usize,
    pub ring_frames: usize,
}

struct RecorderMetaState {
    ring: VecDeque<FlightRecorderWindow>,
    slowest_cmd_name: Option<String>,
    slowest_git_label: Option<String>,
    last_frontend_stall_reason: Option<String>,
}

impl Default for RecorderMetaState {
    fn default() -> Self {
        Self {
            ring: VecDeque::with_capacity(RING_BUFFER_CAPACITY),
            slowest_cmd_name: None,
            slowest_git_label: None,
            last_frontend_stall_reason: None,
        }
    }
}

fn meta_state() -> &'static Mutex<RecorderMetaState> {
    static STATE: OnceLock<Mutex<RecorderMetaState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(RecorderMetaState::default()))
}

fn now_wall_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn update_max_u64(slot: &AtomicU64, value: u64) {
    let mut current = slot.load(Ordering::Relaxed);
    while value > current {
        match slot.compare_exchange_weak(current, value, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(actual) => current = actual,
        }
    }
}

fn update_max_i64(slot: &AtomicI64, value: i64) {
    let mut current = slot.load(Ordering::Relaxed);
    while value > current {
        match slot.compare_exchange_weak(current, value, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(actual) => current = actual,
        }
    }
}

#[must_use]
pub fn is_flight_recorder_enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

#[expect(clippy::fn_params_excessive_bools, reason = "公共布尔开关 setter 签名简洁清晰")]
pub fn set_flight_recorder_enabled(enabled: bool) {
    ENABLED.store(enabled, Ordering::Relaxed);
}

/// 记录一次 `git` 子进程调用（热路径无锁，仅慢调用尝试记录 label）。
#[expect(clippy::fn_params_excessive_bools, reason = "内部埋点 API 携带明确的 CREATE_NO_WINDOW 标记")]
pub fn record_git_spawn(duration_ms: u64, has_no_window: bool, label: &str) {
    if !is_flight_recorder_enabled() {
        return;
    }
    GIT_SPAWN_COUNT.fetch_add(1, Ordering::Relaxed);
    if !has_no_window {
        GIT_NO_WINDOW_MISSING_COUNT.fetch_add(1, Ordering::Relaxed);
    }
    let prev_max = GIT_SPAWN_MAX_MS.load(Ordering::Relaxed);
    if duration_ms > prev_max {
        update_max_u64(&GIT_SPAWN_MAX_MS, duration_ms);
        if let Ok(mut guard) = meta_state().try_lock() {
            guard.slowest_git_label = Some(label.to_string());
        }
    }
}

/// 记录一次 `AgentStateTracker` 写盘耗时与持锁时长。
pub fn record_lease_persist(duration_ms: u64, lock_hold_ms: u64) {
    if !is_flight_recorder_enabled() {
        return;
    }
    LEASE_PERSIST_COUNT.fetch_add(1, Ordering::Relaxed);
    update_max_u64(&LEASE_PERSIST_MAX_MS, duration_ms);
    update_max_u64(&LEASE_LOCK_HOLD_MAX_MS, lock_hold_ms);
}

/// 记录一次 `log_store::sync_all()`（Windows `FlushFileBuffers`）耗时。
pub fn record_log_fsync(duration_ms: u64) {
    if !is_flight_recorder_enabled() {
        return;
    }
    LOG_FSYNC_COUNT.fetch_add(1, Ordering::Relaxed);
    update_max_u64(&LOG_FSYNC_MAX_MS, duration_ms);
}

/// 记录一次 Tauri 命令耗时（> 50ms 计为慢命令）。
pub fn record_sync_cmd(name: &str, duration_ms: u64) {
    if !is_flight_recorder_enabled() {
        return;
    }
    SYNC_CMD_COUNT.fetch_add(1, Ordering::Relaxed);
    if duration_ms >= 50 {
        SYNC_CMD_SLOW_COUNT.fetch_add(1, Ordering::Relaxed);
    }
    let prev_max = SYNC_CMD_MAX_MS.load(Ordering::Relaxed);
    if duration_ms > prev_max {
        update_max_u64(&SYNC_CMD_MAX_MS, duration_ms);
        if let Ok(mut guard) = meta_state().try_lock() {
            guard.slowest_cmd_name = Some(name.to_string());
        }
    }
}

/// 记录前端上报的卡顿触发信号。
pub fn record_frontend_stall_trigger(stall_gap_ms: i64, reason: &str) {
    if !is_flight_recorder_enabled() || stall_gap_ms < FRONTEND_STALL_TRIGGER_MS {
        return;
    }
    update_max_i64(&PENDING_FRONTEND_STALL_GAP_MS, stall_gap_ms);
    if let Ok(mut guard) = meta_state().try_lock() {
        guard.last_frontend_stall_reason = Some(reason.to_string());
    }
}

/// 更新瞬时并发与 WAL 体积快照。
pub fn record_runtime_counts(
    active_sessions: u64,
    active_teammates: u64,
    active_subagents: u64,
    orphan_workers: u64,
    wal_bytes: u64,
) {
    ACTIVE_SESSIONS.store(active_sessions, Ordering::Relaxed);
    ACTIVE_TEAMMATES.store(active_teammates, Ordering::Relaxed);
    ACTIVE_SUBAGENTS.store(active_subagents, Ordering::Relaxed);
    ORPHAN_WORKERS.store(orphan_workers, Ordering::Relaxed);
    WAL_BYTES.store(wal_bytes, Ordering::Relaxed);
}

/// 默认诊断输出目录（与 `sessions.db` 同级的 `diagnostics/`）。
#[must_use]
pub fn default_diagnostics_dir() -> PathBuf {
    let db_path = pony_protocol::sqlite_paths::production_sqlite_path();
    let base = db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    base.join("diagnostics")
}

/// 采集当前原子窗口增量并压入内存环形缓冲，返回本窗命中的异常原因（如有）。
pub fn sample_window() -> FlightRecorderWindow {
    let git_spawn_count = GIT_SPAWN_COUNT.swap(0, Ordering::Relaxed);
    let git_spawn_max_ms = GIT_SPAWN_MAX_MS.swap(0, Ordering::Relaxed);
    let git_no_window_missing_count = GIT_NO_WINDOW_MISSING_COUNT.swap(0, Ordering::Relaxed);

    let lease_persist_count = LEASE_PERSIST_COUNT.swap(0, Ordering::Relaxed);
    let lease_persist_max_ms = LEASE_PERSIST_MAX_MS.swap(0, Ordering::Relaxed);
    let lease_lock_hold_max_ms = LEASE_LOCK_HOLD_MAX_MS.swap(0, Ordering::Relaxed);

    let log_fsync_count = LOG_FSYNC_COUNT.swap(0, Ordering::Relaxed);
    let log_fsync_max_ms = LOG_FSYNC_MAX_MS.swap(0, Ordering::Relaxed);

    let sync_cmd_count = SYNC_CMD_COUNT.swap(0, Ordering::Relaxed);
    let sync_cmd_slow_count = SYNC_CMD_SLOW_COUNT.swap(0, Ordering::Relaxed);
    let sync_cmd_max_ms = SYNC_CMD_MAX_MS.swap(0, Ordering::Relaxed);

    let frontend_stall_gap_ms = PENDING_FRONTEND_STALL_GAP_MS.swap(0, Ordering::Relaxed);

    let mut guard = meta_state()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let slowest_cmd_name = guard.slowest_cmd_name.take();
    let slowest_git_label = guard.slowest_git_label.take();
    let fe_reason = guard.last_frontend_stall_reason.take();

    let mut reasons = Vec::new();
    if frontend_stall_gap_ms >= FRONTEND_STALL_TRIGGER_MS {
        let suffix = fe_reason.as_deref().unwrap_or("frontend_stall");
        reasons.push(format!("frontend_stall:{frontend_stall_gap_ms}ms({suffix})"));
    }
    if git_spawn_count >= GIT_SPAWN_ANOMALY_THRESHOLD {
        reasons.push(format!("git_spawn_burst:{git_spawn_count}"));
    }
    if log_fsync_max_ms >= LOG_FSYNC_ANOMALY_MS {
        reasons.push(format!("slow_log_fsync:{log_fsync_max_ms}ms"));
    }
    if lease_lock_hold_max_ms >= LEASE_LOCK_HOLD_ANOMALY_MS {
        reasons.push(format!("slow_lease_lock:{lease_lock_hold_max_ms}ms"));
    }
    if sync_cmd_max_ms >= SYNC_CMD_ANOMALY_MS {
        reasons.push(format!(
            "slow_sync_cmd:{sync_cmd_max_ms}ms({})",
            slowest_cmd_name.as_deref().unwrap_or("unknown")
        ));
    }

    let window = FlightRecorderWindow {
        ts_wall_ms: now_wall_ms(),
        git_spawn_count,
        git_spawn_max_ms,
        git_no_window_missing_count,
        lease_persist_count,
        lease_persist_max_ms,
        lease_lock_hold_max_ms,
        log_fsync_count,
        log_fsync_max_ms,
        sync_cmd_count,
        sync_cmd_slow_count,
        sync_cmd_max_ms,
        slowest_cmd_name,
        slowest_git_label,
        frontend_stall_gap_ms,
        active_sessions: ACTIVE_SESSIONS.load(Ordering::Relaxed),
        active_teammates: ACTIVE_TEAMMATES.load(Ordering::Relaxed),
        active_subagents: ACTIVE_SUBAGENTS.load(Ordering::Relaxed),
        orphan_workers: ORPHAN_WORKERS.load(Ordering::Relaxed),
        wal_bytes: WAL_BYTES.load(Ordering::Relaxed),
        anomaly_reason: (!reasons.is_empty()).then(|| reasons.join("; ")),
    };

    if guard.ring.len() >= RING_BUFFER_CAPACITY {
        guard.ring.pop_front();
    }
    guard.ring.push_back(window.clone());
    window
}

/// 生成自包含诊断快照（汇总 + 时间线）。
#[must_use]
pub fn build_snapshot(trigger: &str, frontend_stalls: Vec<Value>) -> FlightRecorderSnapshot {
    let timeline: Vec<FlightRecorderWindow> = meta_state()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .ring
        .iter()
        .cloned()
        .collect();

    let mut summary = FlightRecorderSummary {
        trigger: trigger.to_string(),
        exported_at_ms: now_wall_ms(),
        enabled: is_flight_recorder_enabled(),
        window_count: timeline.len(),
        ..Default::default()
    };

    for w in &timeline {
        if w.anomaly_reason.is_some() {
            summary.anomaly_window_count += 1;
        }
        summary.total_git_spawns += w.git_spawn_count;
        summary.total_git_no_window_missing += w.git_no_window_missing_count;
        summary.peak_git_spawn_max_ms = summary.peak_git_spawn_max_ms.max(w.git_spawn_max_ms);
        summary.total_lease_persists += w.lease_persist_count;
        summary.peak_lease_lock_hold_ms =
            summary.peak_lease_lock_hold_ms.max(w.lease_lock_hold_max_ms);
        summary.peak_lease_persist_ms = summary.peak_lease_persist_ms.max(w.lease_persist_max_ms);
        summary.total_log_fsyncs += w.log_fsync_count;
        summary.peak_log_fsync_ms = summary.peak_log_fsync_ms.max(w.log_fsync_max_ms);
        summary.total_sync_cmd_slow += w.sync_cmd_slow_count;
        summary.peak_sync_cmd_ms = summary.peak_sync_cmd_ms.max(w.sync_cmd_max_ms);
        summary.peak_frontend_stall_gap_ms = summary
            .peak_frontend_stall_gap_ms
            .max(w.frontend_stall_gap_ms);
    }
    if let Some(last) = timeline.last() {
        summary.latest_wal_bytes = last.wal_bytes;
        summary.latest_active_teammates = last.active_teammates;
        summary.latest_active_subagents = last.active_subagents;
        summary.latest_orphan_workers = last.orphan_workers;
    }

    FlightRecorderSnapshot {
        schema_version: 1,
        summary,
        timeline,
        frontend_stalls,
    }
}

/// 将诊断快照写入 `dir/flight-recorder-latest.json` 与滚动异常文件（不调 `sync_all()`）。
#[expect(clippy::fn_params_excessive_bools, reason = "区分覆盖 latest 与额外保存滚动异常副本")]
pub fn dump_snapshot_to_dir(
    dir: &Path,
    trigger: &str,
    frontend_stalls: Vec<Value>,
    save_incident_copy: bool,
) -> Result<PathBuf, String> {
    fs::create_dir_all(dir)
        .map_err(|e| format!("create diagnostics dir `{}` failed: {e}", dir.display()))?;
    let snapshot = build_snapshot(trigger, frontend_stalls);
    let json = serde_json::to_string_pretty(&snapshot)
        .map_err(|e| format!("serialize flight recorder snapshot failed: {e}"))?;

    let latest_path = dir.join("flight-recorder-latest.json");
    let tmp_path = dir.join(format!("flight-recorder-latest.{}.tmp", std::process::id()));
    fs::write(&tmp_path, json.as_bytes())
        .map_err(|e| format!("write temp flight recorder snapshot failed: {e}"))?;
    if let Err(e) = fs::rename(&tmp_path, &latest_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("rename flight recorder snapshot failed: {e}"));
    }

    if save_incident_copy {
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
        let incident_path = dir.join(format!("stall-incident-{stamp}.json"));
        let _ = fs::write(&incident_path, json.as_bytes());
        prune_old_incidents(dir, MAX_INCIDENT_FILES);
    }

    Ok(latest_path)
}

fn prune_old_incidents(dir: &Path, keep: usize) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(String, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_str()?.to_string();
            if name.starts_with("stall-incident-") && Path::new(&name).extension().is_some_and(|e| e.eq_ignore_ascii_case("json")) {
                Some((name, entry.path()))
            } else {
                None
            }
        })
        .collect();
    if files.len() <= keep {
        return;
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let remove_count = files.len() - keep;
    for (_, path) in files.into_iter().take(remove_count) {
        let _ = fs::remove_file(path);
    }
}

/// 查询当前飞行记录仪状态与诊断目录元数据。
#[must_use]
pub fn status_in_dir(dir: &Path) -> FlightRecorderStatus {
    let latest_path = dir.join("flight-recorder-latest.json");
    let latest_file = latest_path
        .exists()
        .then(|| latest_path.to_string_lossy().to_string());
    let incident_count = fs::read_dir(dir).map_or(0, |entries| {
        entries
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with("stall-incident-") && Path::new(n).extension().is_some_and(|e| e.eq_ignore_ascii_case("json")))
            })
            .count()
    });
    let ring_frames = meta_state()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .ring
        .len();
    FlightRecorderStatus {
        enabled: is_flight_recorder_enabled(),
        diagnostics_dir: dir.to_string_lossy().to_string(),
        latest_file,
        incident_count,
        ring_frames,
    }
}

/// 启动后台低频采样线程（进程内幂等，仅启动一次）。
pub fn start_background_sampler<F>(diagnostics_dir: PathBuf, collect_counts: F)
where
    F: Fn() -> (u64, u64, u64, u64, u64) + Send + 'static,
{
    if SAMPLER_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("pony-flight-recorder".to_string())
        .spawn(move || loop {
            std::thread::sleep(Duration::from_millis(SAMPLE_INTERVAL_MS));
            if !is_flight_recorder_enabled() {
                continue;
            }
            let (sessions, teammates, subagents, orphans, wal_bytes) = collect_counts();
            record_runtime_counts(sessions, teammates, subagents, orphans, wal_bytes);
            let window = sample_window();
            if let Some(reason) = window.anomaly_reason.as_deref() {
                let now = window.ts_wall_ms;
                let last = LAST_AUTO_DUMP_MS.load(Ordering::Relaxed);
                if now.saturating_sub(last) >= AUTO_DUMP_COOLDOWN_MS {
                    LAST_AUTO_DUMP_MS.store(now, Ordering::Relaxed);
                    let _ = dump_snapshot_to_dir(&diagnostics_dir, reason, Vec::new(), true);
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_diag_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pony-flight-recorder-{tag}-{}-{}",
            std::process::id(),
            now_wall_ms()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp diag dir");
        dir
    }

    #[test]
    fn sample_window_detects_anomaly_and_resets_counters() {
        set_flight_recorder_enabled(true);
        // 先排空可能的其他并行测试残留
        let _ = sample_window();

        for _ in 0..GIT_SPAWN_ANOMALY_THRESHOLD {
            record_git_spawn(12, true, "git_status");
        }
        record_log_fsync(80);
        record_lease_persist(25, 60);
        record_sync_cmd("team_get_roster", 120);

        let window = sample_window();
        assert!(window.git_spawn_count >= GIT_SPAWN_ANOMALY_THRESHOLD);
        assert!(window.log_fsync_max_ms >= 80);
        assert!(window.lease_lock_hold_max_ms >= 60);
        assert!(window.sync_cmd_max_ms >= 120);
        let reason = window.anomaly_reason.expect("must detect anomaly");
        assert!(reason.contains("git_spawn_burst"), "actual: {reason}");
        assert!(reason.contains("slow_log_fsync"), "actual: {reason}");
        assert!(reason.contains("slow_lease_lock"), "actual: {reason}");
        assert!(reason.contains("slow_sync_cmd"), "actual: {reason}");

        // 下一窗应归零
        let next = sample_window();
        assert_eq!(next.git_spawn_count, 0);
        assert_eq!(next.log_fsync_count, 0);
        assert_eq!(next.sync_cmd_count, 0);
    }

    #[test]
    fn dump_snapshot_writes_latest_and_prunes_old_incidents() {
        let dir = temp_diag_dir("prune");
        for i in 0..(MAX_INCIDENT_FILES + 3) {
            let name = format!("stall-incident-20270102-0000{i:02}.json");
            fs::write(dir.join(name), "{}").expect("seed incident");
        }

        let latest = dump_snapshot_to_dir(&dir, "unit_test", Vec::new(), true)
            .expect("dump snapshot must succeed");
        assert!(latest.exists(), "flight-recorder-latest.json must exist");
        let raw = fs::read_to_string(&latest).expect("read latest");
        let parsed: FlightRecorderSnapshot = serde_json::from_str(&raw).expect("valid snapshot json");
        assert_eq!(parsed.schema_version, 1);
        assert_eq!(parsed.summary.trigger, "unit_test");

        let status = status_in_dir(&dir);
        assert!(
            status.incident_count <= MAX_INCIDENT_FILES,
            "must prune to at most {MAX_INCIDENT_FILES}, got {}",
            status.incident_count
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
