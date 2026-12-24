//! Asynchronous background job lifecycle tool family (PA-105).
//!
//! Provides `job_start`, `job_output`, `job_kill`, and `job_list` tools.
//!
//! Design & Invariants:
//! - Background asynchronous child process spawning: non-blocking start returning `job_id` and `pid`.
//! - Output incremental reading: ring buffer with monotonically increasing cursor and `offset`.
//! - Blocking wait with bounded timeout support in `job_output`.
//! - Process tree cascading kill & reap (Windows: Job Object kill-on-close; POSIX: Process group setpgid + killpg).
//! - History retention: retains terminated jobs up to `MAX_HISTORY_JOBS` for `job_list` and output inspection.
//! - Fail-closed path traversal validation for `cwd`.
//! - Thread-safe global registry with UUID job keys.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use pony_protocol::budget::CancellationToken;
use crate::process::ProcessManager;
use crate::tool_runtime::{ProcessBackend, ProcessPollResult, ProcessState};

#[cfg(windows)]
use std::os::windows::io::AsRawHandle;
#[cfg(unix)]
use std::os::unix::process::CommandExt;

/// Max buffer capacity per job: 2MB.
pub const JOB_BUFFER_CAP: usize = 2 * 1024 * 1024;

/// Maximum retained completed/killed jobs in history.
pub const MAX_HISTORY_JOBS: usize = 64;

/// 契约 B012：跨会话访问作业的错误码（`error.code` 与 `error.kind` 同值）。
pub const JOB_NOT_OWNED_CODE: &str = "job_not_owned";

/// 契约 B012：作业归属判定。仅当**双方都有 owner 且不相等**时拒绝；任一侧为 `None`
/// （内部直调 / 未提供会话上下文）一律放行，保持既有单测与内部调用不受限。
fn ensure_owned(job: &JobSession, caller: Option<&str>) -> Result<(), String> {
    match (job.owner.as_deref(), caller) {
        (Some(owner), Some(caller)) if owner != caller => {
            // message 不得含任何作业输出/命令行，避免拒绝响应成为泄露通道。
            Err(format!("{JOB_NOT_OWNED_CODE}: job not owned by caller"))
        }
        _ => Ok(()),
    }
}

/// 作业归属会话 id 归一化：`trim()` 后为空一律视为「无归属」（`None`）。
fn normalize_job_owner(owner: Option<&str>) -> Option<String> {
    owner
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

/// 列表接口（`job_list_scoped`）的会话可见性判定：
/// - `caller == None`（内部/单测无作用域直调 `job_list`）⇒ 返回全部作业；
/// - `caller == Some(raw)` ⇒ 先 `trim()`，空串 fail-closed 不可见，否则严格只返回
///   `job.owner == Some(target)`（`owner = None` 的无归属作业不再暴露给具体会话）。
fn is_visible_to_list_caller(job: &JobSession, caller: Option<&str>) -> bool {
    let Some(raw) = caller else {
        return true;
    };
    let target = raw.trim();
    if target.is_empty() {
        return false;
    }
    job.owner.as_deref() == Some(target)
}

/// 作业描述归一化：`trim()` 后为空一律视为「无描述」（`None`），避免 TUI 渲染出空行。
fn normalize_job_description(description: Option<&str>) -> Option<String> {
    description
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobStartArgs {
    pub command: String,
    pub args: Option<Vec<String>>,
    pub cwd: Option<String>,
    /// 工具 schema 声明 `timeoutMs`（camelCase），结构体是 snake_case：两种拼法都收。
    #[serde(alias = "timeoutMs")]
    pub timeout_ms: Option<u64>,
    /// 面向用户的中文任务描述（schema 已强制模型提供）：TUI Jobs 页签优先展示它，
    /// 避免把冗长原始 shell 命令直接摊给用户。空串/纯空白按「无描述」处理。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobStartResult {
    pub job_id: String,
    pub pid: u32,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobOutputArgs {
    /// schema 口径是 `jobId`；模型也常发 `job_id`，两种拼法都收（见 stream_support 的别名归一）。
    #[serde(alias = "jobId")]
    pub job_id: String,
    pub wait: Option<bool>,
    #[serde(alias = "timeoutMs")]
    pub timeout_ms: Option<u64>,
    pub offset: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobOutputResult {
    pub job_id: String,
    pub status: String,
    pub output: String,
    pub cursor: usize,
    pub exit_code: Option<i32>,
    /// promoted job 的粘性截断证据（`Some`）；`job_start` 自建作业不追踪截断（`None`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdout_truncated: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr_truncated: Option<bool>,
    /// 当调用方请求的 `timeout_ms` 超出等待上限并被截断时透传原始请求值（未截断时为 `None`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_timeout_ms: Option<u64>,
    /// 发生等待超时截断时实际生效的上限毫秒数（未截断时为 `None`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_timeout_ms: Option<u64>,
    /// 当请求的 `timeout_ms` 超出上限被截断时为 `Some(true)`（未截断时省略）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_clamped: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobKillArgs {
    #[serde(alias = "jobId")]
    pub job_id: String,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobKillResult {
    pub job_id: String,
    pub killed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobListArgs {}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobListItem {
    pub job_id: String,
    pub command: String,
    pub status: String,
    pub pid: u32,
    pub started_at: u64,
    /// 作业来源：`owned`（`job_start` 自建）或 `promoted`（Run 到期转后台）。
    pub kind: String,
    /// 面向用户的中文描述（`job_start` 的 `description` / promote 时继承的 Run 描述）；
    /// `None` = 调用方未提供（TUI 回退展示精简命令）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobListResult {
    pub jobs: Vec<JobListItem>,
}

/// Circular ring buffer with absolute sequence cursor tracking.
struct RingBuffer {
    data: VecDeque<u8>,
    head_cursor: usize,
    max_cap: usize,
}

impl RingBuffer {
    fn new(max_cap: usize) -> Self {
        Self {
            data: VecDeque::new(),
            head_cursor: 0,
            max_cap,
        }
    }

    /// 追加字节；返回**因容量上限被丢弃的字节数**（契约 CT-P7b：promoted 路径据此置
    /// truncated 标记，禁止静默丢字节）。
    fn push(&mut self, chunk: &[u8]) -> usize {
        let mut dropped = 0usize;
        for &b in chunk {
            if self.data.len() >= self.max_cap {
                self.data.pop_front();
                self.head_cursor = self.head_cursor.saturating_add(1);
                dropped = dropped.saturating_add(1);
            }
            self.data.push_back(b);
        }
        dropped
    }

    fn total_written(&self) -> usize {
        self.head_cursor + self.data.len()
    }

    fn read_from(&self, offset: usize) -> (Vec<u8>, usize) {
        let total = self.total_written();
        if offset >= total {
            return (Vec::new(), total);
        }
        let start_idx = if offset <= self.head_cursor {
            0
        } else {
            offset - self.head_cursor
        };
        let mut slice = Vec::with_capacity(self.data.len().saturating_sub(start_idx));
        for i in start_idx..self.data.len() {
            slice.push(self.data[i]);
        }
        (slice, total)
    }

    /// 仅复制尾部最多 `max_bytes` 字节，并返回头部是否发生截断（供预览避免克隆完整 2 MiB 缓冲）。
    fn read_tail(&self, max_bytes: usize) -> (Vec<u8>, bool) {
        let len = self.data.len();
        let take = len.min(max_bytes);
        let start_idx = len.saturating_sub(take);
        let truncated_head = self.head_cursor > 0 || start_idx > 0;
        let mut slice = Vec::with_capacity(take);
        for i in start_idx..len {
            slice.push(self.data[i]);
        }
        (slice, truncated_head)
    }
}

/// 当环形缓冲头部发生截断时，跳过最多 3 个残缺的 UTF-8 续字节（`10xxxxxx`），避免首字符出现 U+FFFD。
fn skip_leading_utf8_continuations(bytes: &[u8]) -> &[u8] {
    let mut skip = 0usize;
    while skip < 3 && skip < bytes.len() && (bytes[skip] & 0xC0) == 0x80 {
        skip += 1;
    }
    &bytes[skip..]
}

/// 后台 job 的来源（契约 v4 / B005）。
enum JobKind {
    /// [`job_start`] 自建作业：本结构持有 `Child` 所有权，状态靠 `try_wait`。
    Owned,
    /// Run 到期 promote 而来：进程所有权仍在 [`ProcessManager`]，此处只持租借三元组，
    /// 状态与增量输出靠 `manager.poll()`（`poll` 取走即清空，须持续追加进 ring buffer）。
    Promoted {
        manager: ProcessManager,
        session_id: String,
        handle: String,
    },
}

impl JobKind {
    fn label(&self) -> &'static str {
        match self {
            Self::Owned => "owned",
            Self::Promoted { .. } => "promoted",
        }
    }
}

/// B1797122317934：后台作业进入终态（含非 0 退出）时向主会话推送的即时结算事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobSettlementEvent {
    pub owner_session_id: String,
    pub job_id: String,
    pub description: String,
    pub command_line: String,
    /// `"completed"` / `"failed"` / `"timeout"` / `"killed"`
    pub status: String,
    pub exit_code: Option<i32>,
    pub output_preview: Option<String>,
    pub stderr_preview: Option<String>,
    pub settled_at_ms: u64,
}

pub type JobSettlementHook = Arc<dyn Fn(JobSettlementEvent) + Send + Sync>;

fn settlement_hook_slot() -> &'static std::sync::RwLock<Option<JobSettlementHook>> {
    static HOOK: OnceLock<std::sync::RwLock<Option<JobSettlementHook>>> = OnceLock::new();
    HOOK.get_or_init(|| std::sync::RwLock::new(None))
}

/// 注册后台作业终态结算回调（由 `pony-agent-core` 接入既有 settlement 总线）。
pub fn set_job_settlement_hook(hook: JobSettlementHook) {
    let mut guard = settlement_hook_slot()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *guard = Some(hook);
}

fn emit_job_settlement_event(event: JobSettlementEvent) {
    let hook = settlement_hook_slot()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if let Some(cb) = hook {
        cb(event);
    }
}

const JOB_STDERR_BUFFER_CAP: usize = 4096;

/// Internal job session representation.
struct JobSession {
    job_id: String,
    command_line: String,
    pid: u32,
    started_at: u64,
    child: Mutex<Option<Child>>,
    buffer: Arc<Mutex<RingBuffer>>,
    /// 独立保留 stderr 尾部（最大 4 KiB），供非 0 退出结算通知携带清晰 stderr 摘要。
    stderr_buffer: Arc<Mutex<RingBuffer>>,
    /// 终态结算通知一次性闸门（避免 update_status / watcher / kill 重复投递）。
    settlement_notified: AtomicBool,
    /// `emit_job_settlement_event` 完成后置位，消除「终态已翻但结算尚未入队」之间的微小竞态窗口。
    settlement_delivered: AtomicBool,
    /// Owned 作业 stdout/stderr 读取线程 EOF 完成标记（避免进程刚退出时漏读尾段输出）。
    stdout_done: Arc<AtomicBool>,
    stderr_done: Arc<AtomicBool>,
    status: Mutex<String>, // "running", "completed", "failed", "killed"
    exit_code: Mutex<Option<i32>>,
    is_alive: Arc<AtomicBool>,
    deadline: Option<Instant>,
    /// promoted job 的粘性截断标记（`job_start` 自建作业恒 false，不对外声称）。
    stdout_truncated: AtomicBool,
    stderr_truncated: AtomicBool,
    /// B008：promoted 作业进入终态后，`ProcessManager` 里的条目是否已回收（一次性开关）。
    released: AtomicBool,
    /// B012：作业归属的会话 id（`job_start` / promote 时的 `ToolExecutionContext.session_id`）。
    /// `None` = 无归属（内部直调 / 未提供上下文），对任意 caller 放行。
    owner: Option<String>,
    /// 面向用户的中文描述（`job_start` 的 `description` / promote 继承的 Run 描述）。
    /// 只做展示，不参与归属判定与生命周期。
    description: Option<String>,
    /// B013：promote 时移交的临时脚本（Windows `<ws>/.tmp/pony-agent-run-{sid}.cmd`）。
    /// 前台 Run 在 promote 路径上**不得**自己删除它（进程仍可能读该脚本），清理责任移交
    /// job 生命周期：在终态回收点（[`JobSession::release_promoted_entry`]）删除，POSIX 恒 `None`。
    cleanup_script: Option<PathBuf>,
    /// B009：promoted 作业继承的取消令牌。promote 后前台 Run 的 `CommandCancelWatcher` 会随函数
    /// 返回被 drop，用户 Stop 就再也停不下这条命令；watcher 线程改由此字段判定取消。
    cancel: Option<Arc<CancellationToken>>,
    kind: JobKind,
    /// C19：Owned 作业的 Job Object 句柄（kill/timeout 时 `TerminateJobObject` + drop 走 kill-on-close）。
    #[cfg(windows)]
    job: Mutex<Option<std::os::windows::io::OwnedHandle>>,
}

impl JobSession {
    fn update_status(&self) -> (String, Option<i32>) {
        let mut status_guard = self.status.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if *status_guard != "running" {
            let code = *self.exit_code.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            return (status_guard.clone(), code);
        }

        // 契约 v4 / B005：promoted 作业的进程归 `ProcessManager`，此处**不再**走 `child.try_wait`
        // （本作业没有 Child 所有权）；每次状态查询都用 `poll` 取增量并追加进 ring buffer。
        if let JobKind::Promoted {
            manager,
            session_id,
            handle,
        } = &self.kind
        {
            let outcome = match manager.poll(session_id, handle) {
                Ok(result) => {
                    self.append_poll_output(&result);
                    if result.state == ProcessState::Exited {
                        let code = result.exit_code;
                        *self.exit_code.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = code;
                        self.is_alive.store(false, Ordering::Release);
                        let status = if code == Some(0) {
                            "completed".to_string()
                        } else {
                            "failed".to_string()
                        };
                        *status_guard = status.clone();
                        Some((status, code))
                    } else {
                        None
                    }
                }
                Err(_) => {
                    // handle 已被回收（session shutdown / 已被 kill）：按终态收敛，已读输出保留。
                    self.is_alive.store(false, Ordering::Release);
                    *status_guard = "failed".to_string();
                    let code = *self.exit_code.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    Some(("failed".to_string(), code))
                }
            };
            // B008：终态后回收 ProcessManager 条目。必须在**释放 `status` 锁之后**再进
            // ProcessManager（那里还会取 child/state 锁），避免跨模块持锁。
            drop(status_guard);
            if let Some((ref st, code)) = outcome {
                self.release_promoted_entry(manager, session_id, handle);
                self.emit_settlement_if_needed(st, code);
            }
            return outcome.unwrap_or_else(|| ("running".to_string(), None));
        }

        // Check if deadline passed
        if let Some(dl) = self.deadline {
            if Instant::now() >= dl {
                // Timeout reached: mark "killing" and take child under short lock, then terminate unlocked
                // so concurrent job_list / non-blocking job_output calls never stall during the grace period.
                *status_guard = "killing".to_string();
                self.is_alive.store(false, Ordering::Release);
                let child = self
                    .child
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                drop(status_guard);

                let code = self.terminate_owned_child_unlocked(child, resolve_kill_grace_duration());
                let mut status_guard = self
                    .status
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                *self
                    .exit_code
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = code;
                *status_guard = "failed".to_string();
                drop(status_guard);
                self.wait_for_pipes_drained(Duration::from_millis(250));
                self.emit_settlement_if_needed("timeout", code);
                return ("failed".to_string(), code);
            }
        }

        let mut child_guard = self.child.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let result = if let Some(child) = child_guard.as_mut() {
            match child.try_wait() {
                Ok(Some(exit_status)) => {
                    self.is_alive.store(false, Ordering::Release);
                    let code = exit_status.code();
                    *self.exit_code.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = code;
                    let st = if exit_status.success() {
                        "completed".to_string()
                    } else {
                        "failed".to_string()
                    };
                    *status_guard = st.clone();
                    (st, code, true)
                }
                Ok(None) => ("running".to_string(), None, false),
                Err(_) => {
                    self.is_alive.store(false, Ordering::Release);
                    *status_guard = "failed".to_string();
                    ("failed".to_string(), None, true)
                }
            }
        } else {
            (
                status_guard.clone(),
                *self.exit_code.lock().unwrap_or_else(std::sync::PoisonError::into_inner),
                false,
            )
        };
        drop(child_guard);
        drop(status_guard);
        if result.2 {
            self.wait_for_pipes_drained(Duration::from_millis(250));
            self.emit_settlement_if_needed(&result.0, result.1);
        }
        (result.0, result.1)
    }

    /// 把一次 `poll` 的增量输出与截断标记并入本作业的 ring buffer（promoted 路径专用）。
    ///
    /// 契约 CT-P7b：ring buffer 自身的容量溢出也算截断 —— `push` 返回被丢弃字节数，
    /// 非零即置对应流的 truncated 标记，`job_output` 会以 `stdoutTruncated/stderrTruncated`
    /// 透传，绝不静默丢字节。
    fn append_poll_output(&self, result: &ProcessPollResult) {
        {
            let mut buffer = self.buffer.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if !result.stdout.is_empty() && buffer.push(result.stdout.as_bytes()) > 0 {
                self.stdout_truncated.store(true, Ordering::Release);
            }
            if !result.stderr.is_empty() {
                if buffer.push(result.stderr.as_bytes()) > 0 {
                    self.stderr_truncated.store(true, Ordering::Release);
                }
                let _ = self
                    .stderr_buffer
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(result.stderr.as_bytes());
            }
        }
        if result.stdout_truncated {
            self.stdout_truncated.store(true, Ordering::Release);
        }
        if result.stderr_truncated {
            self.stderr_truncated.store(true, Ordering::Release);
        }
    }

    /// B008：promoted 作业进入终态后回收 `ProcessManager` 里的条目。
    ///
    /// 复用既有回收机制：`ProcessManager::kill_inner` 对「已退出」的条目会移除 entry
    /// （**不新造 release API**）。`released.swap(true, AcqRel)` 保证只调一次；调用方必须在
    /// **释放 `status` 锁之后**调用，避免持锁跨模块（ProcessManager 还要取 child/state 锁）。
    /// 回收失败不改变作业语义：ring buffer 里已读内容不受影响，`job_output` 仍可读到终态输出。
    fn release_promoted_entry(&self, manager: &ProcessManager, session_id: &str, handle: &str) {
        if self.released.swap(true, Ordering::AcqRel) {
            return;
        }
        // B008（Windows 实测）：`cancel` 之后子进程的退出状态是**异步**可见的，首次
        // `kill_if_exists` 可能仍走「running ⇒ 保留条目」分支，导致条目泄漏（CI Windows 实测
        // `tracked=true`）。故做有界重试；最终仍失败只 warn，不改变作业语义。
        let mut released = false;
        for _ in 0..5 {
            if let Err(error) = manager.kill_if_exists(session_id, handle) {
                tracing::error!(target: "pony_core", error = %error, "[jobs] promoted entry release failed for `{handle}`");
            }
            if !manager.is_tracked(session_id, handle) {
                released = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if !released {
            eprintln!("[jobs] promoted entry still tracked after release retries: `{handle}`");
        }
        // B013：终态之后才删临时脚本（promote 路径前台不删，进程此前可能仍在读它）。
        // 失败**只**打 warn：不改 status、不 panic、不把 killed 变 failed，也不影响 ring buffer。
        if let Some(path) = self.cleanup_script.as_deref() {
            if let Err(error) = std::fs::remove_file(path) {
                eprintln!(
                    "[jobs] promoted cleanup script removal failed for `{}`: {error}",
                    path.display()
                );
            }
        }
    }

    /// 等待 Owned 作业的 stdout/stderr 读取线程到达 EOF（设上限防孙进程继承句柄卡死）。
    fn wait_for_pipes_drained(&self, max_wait: Duration) {
        let start = Instant::now();
        while !(self.stdout_done.load(Ordering::Acquire)
            && self.stderr_done.load(Ordering::Acquire))
        {
            if start.elapsed() >= max_wait {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn emit_settlement_if_needed(&self, status: &str, exit_code: Option<i32>) {
        struct MarkDeliveredOnDrop<'a>(&'a AtomicBool);
        impl Drop for MarkDeliveredOnDrop<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        if status == "running" {
            return;
        }
        let Some(owner_session_id) = self.owner.clone() else {
            self.settlement_delivered.store(true, Ordering::Release);
            return;
        };
        if self.settlement_notified.swap(true, Ordering::AcqRel) {
            return;
        }
        let _delivered_guard = MarkDeliveredOnDrop(&self.settlement_delivered);
        let output_preview = {
            let (slice, truncated_head) = self
                .buffer
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .read_tail(4096);
            let bytes = if truncated_head {
                skip_leading_utf8_continuations(&slice)
            } else {
                &slice
            };
            let text = crate::process::decode_process_output(bytes);
            let trimmed = text.trim();
            if trimmed.is_empty() {
                None
            } else {
                let tail: String = trimmed
                    .chars()
                    .rev()
                    .take(600)
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect();
                Some(tail)
            }
        };
        let stderr_preview = {
            let (slice, truncated_head) = self
                .stderr_buffer
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .read_tail(2048);
            let bytes = if truncated_head {
                skip_leading_utf8_continuations(&slice)
            } else {
                &slice
            };
            let text = crate::process::decode_process_output(bytes);
            let trimmed = text.trim();
            if trimmed.is_empty() {
                None
            } else {
                let tail: String = trimmed
                    .chars()
                    .rev()
                    .take(400)
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect();
                Some(tail)
            }
        };
        let description = self
            .description
            .clone()
            .unwrap_or_else(|| self.command_line.clone());
        let settled_at_ms = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
        )
        .unwrap_or(u64::MAX);
        emit_job_settlement_event(JobSettlementEvent {
            owner_session_id,
            job_id: self.job_id.clone(),
            description,
            command_line: self.command_line.clone(),
            status: status.to_string(),
            exit_code,
            output_preview,
            stderr_preview,
            settled_at_ms,
        });
    }

    fn kill_internal(&self, reason: Option<&str>) -> bool {
        // 契约 v4 / B005：promoted 作业的终止走 `ProcessManager::cancel`（自有进程树语义），
        // 不走 `child.kill`（此处无 Child 所有权）。
        if let JobKind::Promoted {
            manager,
            session_id,
            handle,
        } = &self.kind
        {
            let mut status_guard = self.status.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if *status_guard != "running" {
                return false;
            }
            if let Err(error) = manager.cancel(session_id, handle) {
                if manager.is_tracked(session_id, handle) {
                    tracing::error!(target: "pony_core", error = %error, "[jobs] promoted job cancel failed for `{handle}`");
                    return false;
                }
            }
            // 取一次终态与残余输出作证据（进程已被终止；状态由下面收敛）。
            if let Ok(result) = manager.poll(session_id, handle) {
                self.append_poll_output(&result);
                *self.exit_code.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = result.exit_code;
            }
            self.is_alive.store(false, Ordering::Release);
            *status_guard = "killed".to_string();
            let code = *self.exit_code.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            // B008：kill 后同步回收条目（放锁后再进 ProcessManager）。
            drop(status_guard);
            self.release_promoted_entry(manager, session_id, handle);
            self.emit_settlement_if_needed("killed", code);
            return true;
        }

        self.kill_owned_with_grace(reason, resolve_kill_grace_duration())
    }

    fn kill_owned_with_grace(&self, _reason: Option<&str>, grace: Duration) -> bool {
        // 与 update_status 保持严格一致的加锁顺序：先 status，再 child（消除 AB-BA 死锁）。
        // 短持锁切换到 "killing" 并取走 Child，释放锁后再执行宽限期等待，避免阻塞 job_list / 非阻塞 job_output。
        let mut status_guard = self.status.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if *status_guard != "running" {
            return false;
        }
        *status_guard = "killing".to_string();
        self.is_alive.store(false, Ordering::Release);
        let child = self
            .child
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        drop(status_guard);

        let code = self.terminate_owned_child_unlocked(child, grace);

        let mut status_guard = self.status.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *self.exit_code.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = code;
        if *status_guard == "killing" {
            *status_guard = "killed".to_string();
        }
        drop(status_guard);
        self.emit_settlement_if_needed("killed", code);
        true
    }

    fn terminate_owned_child_unlocked(&self, child: Option<Child>, grace: Duration) -> Option<i32> {
        #[cfg(unix)]
        {
            let mut child_opt = child;
            terminate_unix_process_tree(self.pid as i32, &mut child_opt, grace)
        }

        #[cfg(windows)]
        {
            let _ = grace;
            use windows_sys::Win32::System::JobObjects::TerminateJobObject;
            // C19：先整体终止 Job（含孙进程），再 drop 句柄走 kill-on-close 兜底。
            let job_handle = self
                .job
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            if let Some(job_handle) = job_handle {
                // SAFETY: `job_handle` 是本会话持有的有效作业对象句柄（刚刚 take 出来、尚未 drop），
                // `TerminateJobObject` 只对该句柄管理的进程生效；失败以返回值表示，不会产生 UB。
                unsafe {
                    let _ = TerminateJobObject(job_handle.as_raw_handle(), 1);
                }
                drop(job_handle);
            }
            if let Some(mut child) = child {
                let _ = child.kill();
                let start = Instant::now();
                let timeout = Duration::from_millis(500);
                while start.elapsed() < timeout {
                    if let Ok(Some(status)) = child.try_wait() {
                        return status.code().or(Some(137));
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                let _ = child.kill();
                let status = child.wait().ok();
                return status.and_then(|s| s.code()).or(Some(137));
            }
            None
        }
    }
}

/// 显式后台作业注册表句柄（B1795916673642）：支持单进程并发隔离，进程级入口保留为薄默认。
#[derive(Clone, Default)]
pub struct JobRegistryHandle {
    inner: Arc<Mutex<JobRegistry>>,
}

impl std::fmt::Debug for JobRegistryHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JobRegistryHandle")
            .field("active_count", &self.len())
            .finish()
    }
}

impl JobRegistryHandle {
    /// 创建独立隔离的作业注册表实例（供显式依赖注入与并发单测使用）。
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(JobRegistry::new())),
        }
    }

    /// 进程级默认薄入口。
    pub fn global() -> &'static Self {
        static GLOBAL: OnceLock<JobRegistryHandle> = OnceLock::new();
        GLOBAL.get_or_init(Self::new)
    }

    /// 当前追踪的作业数量。
    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .map(|g| g.active_jobs.len())
            .unwrap_or(0)
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 判断指定 ID 的作业是否存在。
    pub fn contains(&self, job_id: &str) -> bool {
        self.inner
            .lock()
            .ok()
            .is_some_and(|g| g.active_jobs.contains_key(job_id))
    }

    /// 按插入顺序列出全部追踪作业 ID。
    pub fn job_ids(&self) -> Vec<String> {
        self.inner
            .lock()
            .map(|g| g.order.iter().cloned().collect())
            .unwrap_or_default()
    }
}

struct JobRegistry {
    active_jobs: HashMap<String, Arc<JobSession>>,
    order: VecDeque<String>,
}

impl Default for JobRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl JobRegistry {
    fn new() -> Self {
        Self {
            active_jobs: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn insert(&mut self, job_id: String, session: Arc<JobSession>) {
        self.active_jobs.insert(job_id.clone(), session);
        self.order.push_back(job_id);

        // Enforce max history jobs retention
        while self.order.len() > MAX_HISTORY_JOBS {
            if let Some(old_id) = self.order.pop_front() {
                // If it is dead/finished, remove it from active_jobs (non-blocking atomic check under registry lock)
                if let Some(s) = self.active_jobs.get(&old_id) {
                    if !s.is_alive.load(Ordering::Acquire)
                        && s.settlement_delivered.load(Ordering::Acquire)
                    {
                        self.active_jobs.remove(&old_id);
                    } else {
                        // Keep running jobs
                        self.order.push_back(old_id);
                        break;
                    }
                }
            }
        }
    }

    fn get(&self, job_id: &str) -> Option<Arc<JobSession>> {
        let normalized = job_id.strip_prefix("job:").unwrap_or(job_id);
        self.active_jobs
            .get(job_id)
            .or_else(|| self.active_jobs.get(normalized))
            .cloned()
    }

    pub fn list(&self) -> Vec<Arc<JobSession>> {
        self.order
            .iter()
            .filter_map(|job_id| self.active_jobs.get(job_id).cloned())
            .collect()
    }
}

fn registry() -> &'static Mutex<JobRegistry> {
    JobRegistryHandle::global().inner.as_ref()
}

/// Session-anchored cwd validator (fail-closed on traversal / outside-anchor).
/// `workspace_root=Some(ws)` pins resolution to the session workspace;
/// `None` falls back to `compute_default_workspace_root()` → process cwd (legacy/compat path).
fn validate_and_resolve_cwd_with_root(
    cwd_opt: Option<&str>,
    workspace_root: Option<&Path>,
) -> Result<PathBuf, String> {
    let (join_base, canonical_workspace) = resolve_cwd_anchor(workspace_root)?;

    let path_str = match cwd_opt {
        Some(s) if !s.trim().is_empty() => s.trim(),
        _ => return Ok(canonical_workspace),
    };

    let path = Path::new(path_str);
    let candidate = if path.is_absolute() {
        path.to_path_buf()
    } else {
        join_base.join(path)
    };

    if !candidate.exists() || !candidate.is_dir() {
        return Err(format!("cwd does not exist or is not a directory: {path_str}"));
    }

    let canonical = candidate
        .canonicalize()
        .map_err(|e| format!("invalid cwd: {e}"))?;

    if !canonical.starts_with(&canonical_workspace) {
        return Err(format!("Cwd outside workspace or traversal denied: {path_str}"));
    }

    Ok(canonical)
}

/// Resolves the cwd anchor: returns `(join_base, canonical_anchor)`.
fn resolve_cwd_anchor(workspace_root: Option<&Path>) -> Result<(PathBuf, PathBuf), String> {
    if let Some(ws) = workspace_root {
        let base = ws.to_path_buf();
        let canonical = base
            .canonicalize()
            .map_err(|e| format!("canonicalize workspace root: {e}"))?;
        return Ok((base, canonical));
    }
    // Legacy/compat anchor (side-effect free): compute_default path is used as-is when it
    // already exists; missing dir falls back to process cwd. Directory creation belongs
    // solely to bootstrap_default_workspace — this path must never touch ~/pony_agent.
    if let Some(def) = crate::workspace::compute_default_workspace_root() {
        if let Ok(canonical) = def.canonicalize() {
            return Ok((def, canonical));
        }
    }
    let current_dir = std::env::current_dir().map_err(|e| format!("current_dir failed: {e}"))?;
    let canonical_workspace = current_dir
        .canonicalize()
        .map_err(|e| format!("canonicalize current dir: {e}"))?;
    Ok((current_dir, canonical_workspace))
}

/// C19/C20：创建带 kill-on-close 的私有 Job Object；创建或配置失败一律 fail-closed。
#[cfg(windows)]
fn create_job_object() -> Result<std::os::windows::io::OwnedHandle, String> {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::JobObjects::{
        CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    // SAFETY: 两个参数都是 `null`，Windows 会创建匿名（未命名）作业对象；失败时返回
    // null 或 INVALID_HANDLE_VALUE，下面立即判空并返回 Err，不把无效句柄传给后续调用。
    let raw = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if raw.is_null() || raw == INVALID_HANDLE_VALUE {
        return Err(format!(
            "Failed to create job object: {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: `raw` 已在上一行确认为有效的非空、非 INVALID_HANDLE_VALUE 句柄，且本函数独占
    // 其所有权（没有任何其它地方持有同一 raw），交给 `OwnedHandle` 后由它负责关闭。
    let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
    // SAFETY: `JOBOBJECT_EXTENDED_LIMIT_INFORMATION` 是 POD 结构体，全零位模式合法
    // （对应「所有 LimitFlags 关闭、所有计数为 0」的默认作业配置）。
    let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: `handle` 是有效的作业对象句柄；`&info` 指向本地已初始化的结构体，长度按
    // `size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>()` 精确传入，与 InfoClass 匹配。
    let configured = unsafe {
        SetInformationJobObject(
            handle.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const _,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if configured == 0 {
        return Err(format!(
            "Failed to configure job object: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(handle)
}

/// C20：Assign/resume 失败后的 fail-closed 清理：终止整个 Job，再 kill + reap 直系子进程。
#[cfg(windows)]
fn kill_and_reap_job_child(
    job: std::os::windows::io::RawHandle,
    child: &mut Child,
) -> String {
    use windows_sys::Win32::System::JobObjects::TerminateJobObject;

    let mut failures = Vec::new();
    // SAFETY: `job` 是本模块 `create_job_object()` 返回并持有所有权的有效作业对象句柄，
    // 调用期间调用方仍持有该句柄（未关闭）；退出码 1 由 Windows 写入被终止进程。
    if unsafe { TerminateJobObject(job, 1) } == 0 {
        failures.push(format!(
            "TerminateJobObject failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    if let Err(error) = child.kill() {
        failures.push(format!("child kill failed: {error}"));
    }
    match child.wait() {
        Ok(status) => failures.push(format!("reaped status={status}")),
        Err(error) => failures.push(format!("child wait failed: {error}")),
    }
    failures.join("; ")
}


const INTERACTIVE_SHELLS: &[&str] = &[
    "bash",
    "sh",
    "zsh",
    "fish",
    "dash",
    "ash",
    "ksh",
    "csh",
    "tcsh",
    "pwsh",
    "powershell",
    "cmd",
];

fn is_bare_interactive_shell_invocation(cmd_args: &[String]) -> bool {
    let non_empty: Vec<&str> = cmd_args
        .iter()
        .map(|a| a.trim())
        .filter(|a| !a.is_empty())
        .collect();
    if non_empty.is_empty() {
        return true;
    }
    // All arguments are shell flags (no script path or command payload) and explicitly request interactive mode (e.g. `-i`, `-il`, `--interactive`).
    let all_flags = non_empty.iter().all(|a| a.starts_with('-'));
    if !all_flags {
        return false;
    }
    non_empty.iter().any(|a| {
        *a == "-i"
            || *a == "--interactive"
            || (a.starts_with('-')
                && !a.starts_with("--")
                && a[1..].contains('i')
                && !a[1..].contains('c'))
    })
}

fn validate_job_start_args(args: &JobStartArgs) -> Result<(), String> {
    let raw_basename = Path::new(&args.command)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&args.command)
        .to_ascii_lowercase();
    let basename = raw_basename.strip_suffix(".exe").unwrap_or(&raw_basename);
    let cmd_args = args.args.as_deref().unwrap_or(&[]);
    if INTERACTIVE_SHELLS.contains(&basename) && is_bare_interactive_shell_invocation(cmd_args) {
        return Err(format!(
            "Refusing to start interactive shell `{}` without a command or script because stdin is null; pass `-c \"<command>\"` (or script path) in `args`.",
            args.command
        ));
    }
    if matches!(args.timeout_ms, Some(0)) {
        return Err(
            "Invalid `timeout_ms`: must be > 0 (omit `timeout_ms` to run without a timeout)."
                .to_string(),
        );
    }
    Ok(())
}

const DEFAULT_KILL_GRACE_MS: u64 = 2_000;
#[cfg(unix)]
const FINAL_REAP_TIMEOUT_MS: u64 = 500;

fn resolve_kill_grace_duration() -> Duration {
    let ms = std::env::var("PONY_JOB_KILL_GRACE_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map_or(DEFAULT_KILL_GRACE_MS, |v| v.clamp(50, 30_000));
    Duration::from_millis(ms)
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ProcIdentity {
    pid: i32,
    start_time_ticks: Option<u64>,
    pgid: i32,
}

#[cfg(unix)]
#[inline]
fn is_safe_target_pid(pid: i32, self_pid: u32) -> bool {
    pid > 1 && u32::try_from(pid).is_ok_and(|p| p != self_pid)
}

#[cfg(unix)]
#[inline]
fn is_safe_target_pgid(pgid: i32, self_pgid: i32) -> bool {
    pgid > 1 && pgid != self_pgid
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy)]
struct LinuxProcStat {
    pid: i32,
    ppid: i32,
    pgid: i32,
    state: char,
    start_time_ticks: u64,
}

#[cfg(target_os = "linux")]
fn read_linux_proc_stat(pid: i32) -> Option<LinuxProcStat> {
    let raw = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rparen = raw.rfind(')')?;
    let after = raw.get(rparen + 2..)?;
    let mut parts = after.split_whitespace();
    let state = parts.next()?.chars().next()?;
    let parent_id = parts.next()?.parse::<i32>().ok()?;
    let group_id = parts.next()?.parse::<i32>().ok()?;
    // Fields after ") ": 0=state, 1=ppid, 2=pgrp, ..., 19=starttime (field 22 overall).
    let start_time_ticks = parts.nth(16)?.parse::<u64>().ok()?;
    Some(LinuxProcStat {
        pid,
        ppid: parent_id,
        pgid: group_id,
        state,
        start_time_ticks,
    })
}

#[cfg(target_os = "linux")]
fn snapshot_descendants(root_pid: i32) -> Vec<ProcIdentity> {
    use std::collections::{HashMap, HashSet, VecDeque};

    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut by_ppid: HashMap<i32, Vec<LinuxProcStat>> = HashMap::new();
    for entry in entries.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse::<i32>().ok()) else {
            continue;
        };
        if let Some(st) = read_linux_proc_stat(pid) {
            by_ppid.entry(st.ppid).or_default().push(st);
        }
    }

    let mut out = Vec::new();
    let mut visited = HashSet::from([root_pid]);
    let mut queue = VecDeque::from([root_pid]);
    while let Some(cur) = queue.pop_front() {
        if let Some(children) = by_ppid.get(&cur) {
            for st in children {
                if visited.insert(st.pid) {
                    out.push(ProcIdentity {
                        pid: st.pid,
                        start_time_ticks: Some(st.start_time_ticks),
                        pgid: st.pgid,
                    });
                    queue.push_back(st.pid);
                }
            }
        }
    }
    out
}

#[cfg(all(unix, not(target_os = "linux")))]
fn snapshot_descendants(_root_pid: i32) -> Vec<ProcIdentity> {
    Vec::new()
}

#[cfg(target_os = "linux")]
fn proc_identity_still_alive(id: ProcIdentity) -> bool {
    let Some(st) = read_linux_proc_stat(id.pid) else {
        return false;
    };
    if st.state == 'Z' {
        return false;
    }
    id.start_time_ticks.is_none_or(|ticks| st.start_time_ticks == ticks)
}

#[cfg(all(unix, not(target_os = "linux")))]
fn proc_identity_still_alive(id: ProcIdentity) -> bool {
    // SAFETY: `id.pid > 1` is verified and signal 0 only probes process existence without sending a signal.
    id.pid > 1 && unsafe { libc::kill(id.pid, 0) == 0 }
}

#[cfg(target_os = "linux")]
fn pgid_has_live_members(pgid: i32) -> bool {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        // SAFETY: `pgid > 1` is verified and signal 0 only probes process-group existence.
        return pgid > 1 && unsafe { libc::killpg(pgid, 0) == 0 };
    };
    for entry in entries.flatten() {
        let Some(entry_pid) = entry.file_name().to_str().and_then(|s| s.parse::<i32>().ok()) else {
            continue;
        };
        if let Some(st) = read_linux_proc_stat(entry_pid) {
            if st.pgid == pgid && st.state != 'Z' {
                return true;
            }
        }
    }
    false
}

#[cfg(all(unix, not(target_os = "linux")))]
fn pgid_has_live_members(pgid: i32) -> bool {
    // SAFETY: `pgid > 1` is verified and signal 0 only probes process-group existence.
    pgid > 1 && unsafe { libc::killpg(pgid, 0) == 0 }
}

/// 对照 deepseek-harness `subprocess-local`：Unix 两阶段级联终止（`SIGTERM` → 宽限期轮询 → `SIGKILL`），
/// 配合 Linux `/proc` 后代树快照与 `(pid, starttime)` 防 PID 复用守卫，兼顾优雅清理（`tilt`/`docker run`）
/// 与脱离 PGID 的孙进程兜底清理。
#[cfg(unix)]
fn terminate_unix_process_tree(
    root_pid: i32,
    child_guard: &mut Option<Child>,
    grace: Duration,
) -> Option<i32> {
    use std::collections::HashMap;
    use std::os::unix::process::ExitStatusExt;

    let self_pid = std::process::id();
    // SAFETY: `getpgrp()` is a read-only POSIX syscall with no preconditions.
    let own_group = unsafe { libc::getpgrp() };
    let target_pgid = root_pid;

    // 1. 先快照后代树，避免父进程先退出后脱离原 PGID 的孙进程被 reparent 到 PID 1 失联。
    let mut tracked: HashMap<(i32, Option<u64>), ProcIdentity> = HashMap::new();
    for desc in snapshot_descendants(root_pid) {
        tracked.insert((desc.pid, desc.start_time_ticks), desc);
    }

    // 2. 第一阶段：SIGTERM（先发给进程组，再补发给脱离原 PGID 的后代）。
    if is_safe_target_pgid(target_pgid, own_group) {
        // SAFETY: `target_pgid > 1` and `target_pgid != own_group` are verified by `is_safe_target_pgid`.
        unsafe {
            let _ = libc::killpg(target_pgid, libc::SIGTERM);
        }
    }
    for desc in tracked.values() {
        if desc.pgid != target_pgid
            && is_safe_target_pid(desc.pid, self_pid)
            && proc_identity_still_alive(*desc)
        {
            // SAFETY: `desc.pid` is verified safe and identity-checked via `(pid, starttime)`.
            unsafe {
                let _ = libc::kill(desc.pid, libc::SIGTERM);
            }
        }
    }

    // 3. 宽限期轮询：正常响应 SIGTERM 的进程 <20ms 即退出并立刻返回。
    let mut child = child_guard.take();
    let mut exit_code: Option<i32> = None;
    let grace_start = Instant::now();
    let mut sleep_ms = 10u64;
    while grace_start.elapsed() < grace {
        if let Some(ref mut ch) = child {
            if let Ok(Some(status)) = ch.try_wait() {
                exit_code = status
                    .code()
                    .or_else(|| status.signal().map(|sig| 128 + sig));
                child = None;
            }
        }
        let group_alive = is_safe_target_pgid(target_pgid, own_group) && pgid_has_live_members(target_pgid);
        let detached_alive = tracked
            .values()
            .any(|d| d.pgid != target_pgid && is_safe_target_pid(d.pid, self_pid) && proc_identity_still_alive(*d));
        if child.is_none() && !group_alive && !detached_alive {
            return exit_code.or(Some(143));
        }
        std::thread::sleep(Duration::from_millis(sleep_ms));
        sleep_ms = (sleep_ms * 2).min(50);
    }

    // 4. 第二阶段：宽限期满仍有存活成员 → 仅在主子进程尚未被收割（root_pid 不可复用）时重扫后代树并强杀 root_pid。
    if child.is_some() {
        for desc in snapshot_descendants(root_pid) {
            tracked.entry((desc.pid, desc.start_time_ticks)).or_insert(desc);
        }
    }
    if is_safe_target_pgid(target_pgid, own_group)
        && (child.is_some() || pgid_has_live_members(target_pgid))
    {
        // SAFETY: `target_pgid > 1` and `target_pgid != own_group` are verified by `is_safe_target_pgid`.
        unsafe {
            let _ = libc::killpg(target_pgid, libc::SIGKILL);
        }
    }
    if child.is_some() && is_safe_target_pid(root_pid, self_pid) {
        // SAFETY: `child` is still unreaped (no PID reuse) and `root_pid` is verified safe.
        unsafe {
            let _ = libc::kill(root_pid, libc::SIGKILL);
        }
    }
    for desc in tracked.values() {
        if is_safe_target_pid(desc.pid, self_pid) && proc_identity_still_alive(*desc) {
            // SAFETY: `desc.pid` is verified safe and identity-checked via `(pid, starttime)`.
            unsafe {
                let _ = libc::kill(desc.pid, libc::SIGKILL);
            }
        }
    }

    // 5. 有界收割主子进程，避免极端 D 状态阻塞。
    if let Some(mut ch) = child {
        let _ = ch.kill();
        let reap_start = Instant::now();
        let reap_budget = Duration::from_millis(FINAL_REAP_TIMEOUT_MS);
        while reap_start.elapsed() < reap_budget {
            if let Ok(Some(status)) = ch.try_wait() {
                exit_code = status
                    .code()
                    .or_else(|| status.signal().map(|sig| 128 + sig))
                    .or(Some(137));
                return exit_code;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    exit_code.or(Some(137))
}

pub fn job_start(args: JobStartArgs) -> Result<JobStartResult, String> {
    job_start_with_workspace_root(args, None)
}

/// Session-anchored variant (TASK-2-WIRE target): `workspace_root=Some(ws)` pins the default
/// cwd and the boundary check to the session workspace root.
/// 无归属的 `job_start_with_workspace_root`（内部/单测直调路径，等价 `owner = None`）。
///
/// 契约 B012 只约束**工具路径**；既有直接调用方（内部逻辑、冻结集成测试）保持原签名不受限。
pub fn job_start_with_workspace_root(
    args: JobStartArgs,
    workspace_root: Option<&Path>,
) -> Result<JobStartResult, String> {
    job_start_scoped(args, workspace_root, None)
}

/// 带会话归属的 `job_start`（工具路径用）：`owner` 记入 `JobSession.owner`，供后续
/// `job_output_scoped` / `job_kill_scoped` / `job_list_scoped` 做归属校验。
pub fn job_start_scoped(
    args: JobStartArgs,
    workspace_root: Option<&Path>,
    owner: Option<&str>,
) -> Result<JobStartResult, String> {
    job_start_scoped_with_env(args, workspace_root, owner, &[])
}

/// 显式 DI 入口：由宿主/ToolRouter 注入会话级附加环境变量（如队友 git 身份），替代 L0 全局 host_hooks。
struct DrainDoneGuard(Arc<AtomicBool>);
impl Drop for DrainDoneGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

pub fn job_start_scoped_with_env(
    args: JobStartArgs,
    workspace_root: Option<&Path>,
    owner: Option<&str>,
    extra_env: &[(String, String)],
) -> Result<JobStartResult, String> {
    validate_job_start_args(&args)?;
    let cwd = validate_and_resolve_cwd_with_root(args.cwd.as_deref(), workspace_root)?;

    let mut command = Command::new(&args.command);
    let command_line = if let Some(ref cmd_args) = args.args {
        command.args(cmd_args);
        format!("{} {}", args.command, cmd_args.join(" "))
    } else {
        args.command.clone()
    };

    if crate::process::is_sensitive_env_sanitization_active() {
        crate::process::apply_sensitive_env_sanitization(&mut command);
    }
    command.current_dir(&cwd);
    command.stdin(Stdio::null());
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());

    // B1795571360795：队友会话起的后台作业同样带角色 git 身份，否则 `git commit` 的 author
    // 恒为宿主配置，`git log` 无法区分 Lead 与队友产出。宿主/未知会话 ⇒ 空表，行为不变。
    for (key, value) in extra_env {
        command.env(key, value);
    }

    // Windows：P2-1/C20 以 CREATE_SUSPENDED 创建子进程，使 Job 纳管严格先于子进程执行，
    // 并同时带 CREATE_NO_WINDOW（无可见控制台窗口，与 Run/ProcessManager 一致）。
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(
            windows_sys::Win32::System::Threading::CREATE_NO_WINDOW
                | windows_sys::Win32::System::Threading::CREATE_SUSPENDED,
        );
    }

    #[cfg(unix)]
    unsafe {
        command.pre_exec(|| {
            // Put child in its own process group to reap descendants cleanly
            libc::setpgid(0, 0);
            Ok(())
        });
    }

    #[cfg(windows)]
    let job = create_job_object()?;

    let mut child = command
        .spawn()
        .map_err(|e| format!("Failed to spawn `{}`: {e}", args.command))?;
    let pid = child.id();

    // C20：检查 AssignProcessToJobObject 返回值；纳管或恢复失败一律 fail-closed
    // （TerminateJobObject + kill + reap + 返回 Err），绝不静默继续。
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
        // SAFETY: `job` 与 `child` 两个句柄在本次调用期间都有效（`job` 由本函数持有、
        // `child` 刚刚 spawn 且以 CREATE_SUSPENDED 启动尚未执行用户代码），因此纳管先于子进程运行；
        // 返回值为 0 表示失败，下面按 fail-closed 清理。
        let assign_ok = unsafe {
            AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle())
        };
        if assign_ok == 0 {
            let assign_error = std::io::Error::last_os_error();
            let cleanup = kill_and_reap_job_child(job.as_raw_handle(), &mut child);
            return Err(format!(
                "Failed to assign `{}` to job object: {assign_error}; cleanup={cleanup}",
                args.command
            ));
        }
        if let Err(resume_error) = crate::process::resume_process(child.as_raw_handle()) {
            let cleanup = kill_and_reap_job_child(job.as_raw_handle(), &mut child);
            return Err(format!(
                "Failed to resume suspended child for `{}`: {resume_error}; cleanup={cleanup}",
                args.command
            ));
        }
    }

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let ring_buffer = Arc::new(Mutex::new(RingBuffer::new(JOB_BUFFER_CAP)));
    let stderr_buffer = Arc::new(Mutex::new(RingBuffer::new(JOB_STDERR_BUFFER_CAP)));
    let is_alive = Arc::new(AtomicBool::new(true));
    let stdout_done = Arc::new(AtomicBool::new(stdout.is_none()));
    let stderr_done = Arc::new(AtomicBool::new(stderr.is_none()));

    if let Some(mut out) = stdout {
        let buf = Arc::clone(&ring_buffer);
        let done_flag = Arc::clone(&stdout_done);
        let spawned = std::thread::Builder::new()
            .name("job-stdout-drain".to_string())
            .spawn(move || {
                let _guard = DrainDoneGuard(done_flag);
                let mut temp = [0u8; 4096];
                loop {
                    match out.read(&mut temp) {
                        Ok(0) => break,
                        Ok(n) => {
                            // owned 作业不追踪截断（CT-P7b 只要求 promoted 路径透传）。
                            let _ = buf.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(&temp[..n]);
                        }
                        Err(_) => break,
                    }
                }
            });
        if spawned.is_err() {
            stdout_done.store(true, Ordering::Release);
        }
    }

    if let Some(mut err) = stderr {
        let buf = Arc::clone(&ring_buffer);
        let err_buf = Arc::clone(&stderr_buffer);
        let done_flag = Arc::clone(&stderr_done);
        let spawned = std::thread::Builder::new()
            .name("job-stderr-drain".to_string())
            .spawn(move || {
                let _guard = DrainDoneGuard(done_flag);
                let mut temp = [0u8; 4096];
                loop {
                    match err.read(&mut temp) {
                        Ok(0) => break,
                        Ok(n) => {
                            // owned 作业不追踪截断（CT-P7b 只要求 promoted 路径透传）。
                            let _ = buf.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(&temp[..n]);
                            let _ = err_buf.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(&temp[..n]);
                        }
                        Err(_) => break,
                    }
                }
            });
        if spawned.is_err() {
            stderr_done.store(true, Ordering::Release);
        }
    }

    let job_id = uuid::Uuid::new_v4().to_string();
    let started_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let deadline = args
        .timeout_ms
        .map(|ms| Instant::now() + Duration::from_millis(ms));

    let session = Arc::new(JobSession {
        job_id: job_id.clone(),
        command_line,
        pid,
        started_at,
        child: Mutex::new(Some(child)),
        buffer: ring_buffer,
        stderr_buffer,
        settlement_notified: AtomicBool::new(false),
        settlement_delivered: AtomicBool::new(false),
        stdout_done,
        stderr_done,
        status: Mutex::new("running".to_string()),
        exit_code: Mutex::new(None),
        is_alive,
        deadline,
        stdout_truncated: AtomicBool::new(false),
        stderr_truncated: AtomicBool::new(false),
        released: AtomicBool::new(false),
        owner: normalize_job_owner(owner),
        description: normalize_job_description(args.description.as_deref()),
        cleanup_script: None,
        cancel: None,
        kind: JobKind::Owned,
        #[cfg(windows)]
        job: Mutex::new(Some(job)),
    });

    registry().lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(job_id.clone(), Arc::clone(&session));
    if session.owner.is_some() {
        spawn_completion_watcher(Arc::downgrade(&session));
    }

    Ok(JobStartResult {
        job_id,
        pid,
        status: "running".to_string(),
    })
}

/// 契约 v4 / B005：把一个仍在前台 `Run` 里运行的进程登记为后台 promoted 作业。
///
/// 设计 §1：不搬移 `Child` 所有权，jobs 侧只持 `(ProcessManager, session_id, handle)` 租借
/// 三元组；后续输出靠「首读快照 + 每次 `poll` 追加」。`first_stdout` / `first_stderr` 是
/// promote 时刻已经累计读到的输出，`*_truncated` 是对应流的粘性截断标记（设计 §4 要求透传）。
///
/// 失败（registry 不可用等）返回 `Err`，调用方负责回落到既有「kill + timeout 错误」路径。
/// B009：`cancel` 是前台 Run 继承的 turn 取消令牌。promote 之后前台 Run 的
/// `CommandCancelWatcher` 随函数返回被 drop，用户 Stop 再也停不下命令；因此注册时额外 spawn
/// 一个**短生命周期** watcher 线程（20ms tick）：令牌取消 ⇒ `kill_internal` 落 `killed`；
/// 作业进入终态（或 `JobSession` 被回收）⇒ 线程立即退出，禁止常驻泄漏。
// 参数个数由契约可测接缝固定（manager + 租借三元组 + 命令行 + 首读快照 + 两个截断标记 +
// 取消令牌 + owner + 待清理脚本）；不合并成结构体是为了让接缝与调用点逐字对应契约签名，避免额外类型。
#[allow(clippy::too_many_arguments)]
pub fn register_promoted(
    manager: ProcessManager,
    session_id: String,
    handle: String,
    command_line: String,
    first_stdout: &str,
    first_stderr: &str,
    stdout_truncated: bool,
    stderr_truncated: bool,
    cancel: Option<Arc<CancellationToken>>,
    owner: Option<&str>,
    cleanup_script: Option<PathBuf>,
) -> Result<String, String> {
    Ok(register_promoted_spec(PromotedJobSpec {
        manager,
        session_id,
        handle,
        command_line,
        first_stdout: first_stdout.to_string(),
        first_stderr: first_stderr.to_string(),
        stdout_truncated,
        stderr_truncated,
        cancel,
        owner: owner.map(str::to_string),
        cleanup_script,
        description: None,
    }))
}

/// promote 作业的登记入参（结构体形态：新增字段不再扩散到调用点参数列表）。
///
/// 字段语义与 [`register_promoted`] 逐项对应，额外带 `description`（面向用户的中文描述）。
///
/// 不 derive `Debug`：`ProcessManager` 未实现 `Debug`，而该字段只是句柄载体。
#[derive(Clone)]
#[expect(
    missing_debug_implementations,
    reason = "ProcessManager 未实现 Debug；本结构只是登记入参载体，排障靠 job_id/command_line"
)]
pub struct PromotedJobSpec {
    pub manager: ProcessManager,
    pub session_id: String,
    pub handle: String,
    pub command_line: String,
    pub first_stdout: String,
    pub first_stderr: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub cancel: Option<Arc<CancellationToken>>,
    pub owner: Option<String>,
    pub cleanup_script: Option<PathBuf>,
    /// 面向用户的中文描述（Run 的 `description` 参数）：TUI Jobs 页签优先展示它。
    pub description: Option<String>,
}

/// 带描述的 promote 登记：与 [`register_promoted`] 同一实现，只多透传 `description`。
pub fn register_promoted_with_description(spec: PromotedJobSpec) -> Result<String, String> {
    Ok(register_promoted_spec(spec))
}

/// [`register_promoted`] 与 [`register_promoted_with_description`] 的共用实现。
///
/// 返回裸 `String`：登记路径不产生可恢复失败（registry 锁走毒锁恢复），`Result` 外壳只由
/// 两个公开入口为兼容既有 `Result` 签名而保留。
fn register_promoted_spec(spec: PromotedJobSpec) -> String {
    let buffer = Arc::new(Mutex::new(RingBuffer::new(JOB_BUFFER_CAP)));
    let stderr_buffer = Arc::new(Mutex::new(RingBuffer::new(JOB_STDERR_BUFFER_CAP)));
    // 契约 CT-P7b：首读快照若本身已超过 ring buffer 容量，同样置 truncated 标记。
    let mut stdout_truncated = spec.stdout_truncated;
    let mut stderr_truncated = spec.stderr_truncated;
    {
        let mut buffer_guard = buffer.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !spec.first_stdout.is_empty() && buffer_guard.push(spec.first_stdout.as_bytes()) > 0 {
            stdout_truncated = true;
        }
        if !spec.first_stderr.is_empty() {
            if buffer_guard.push(spec.first_stderr.as_bytes()) > 0 {
                stderr_truncated = true;
            }
            let _ = stderr_buffer
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(spec.first_stderr.as_bytes());
        }
    }

    let job_id = uuid::Uuid::new_v4().to_string();
    let started_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let session = Arc::new(JobSession {
        job_id: job_id.clone(),
        command_line: spec.command_line,
        // promoted 作业的进程 pid 未单独暴露（所有权仍在 ProcessManager），固定为 0。
        pid: 0,
        started_at,
        // 无 Child 所有权：promoted 分支不读该字段。
        child: Mutex::new(None),
        buffer,
        stderr_buffer,
        settlement_notified: AtomicBool::new(false),
        settlement_delivered: AtomicBool::new(false),
        stdout_done: Arc::new(AtomicBool::new(true)),
        stderr_done: Arc::new(AtomicBool::new(true)),
        status: Mutex::new("running".to_string()),
        exit_code: Mutex::new(None),
        is_alive: Arc::new(AtomicBool::new(true)),
        // promote 语义：到期不杀、无作业级 deadline（超时已由前台 Run 承担）。
        deadline: None,
        stdout_truncated: AtomicBool::new(stdout_truncated),
        stderr_truncated: AtomicBool::new(stderr_truncated),
        released: AtomicBool::new(false),
        owner: normalize_job_owner(spec.owner.as_deref()),
        description: normalize_job_description(spec.description.as_deref()),
        cleanup_script: spec.cleanup_script,
        cancel: spec.cancel.clone(),
        kind: JobKind::Promoted {
            manager: spec.manager,
            session_id: spec.session_id,
            handle: spec.handle,
        },
        #[cfg(windows)]
        job: Mutex::new(None),
    });

    registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(job_id.clone(), session.clone());
    spawn_cancel_watcher(Arc::downgrade(&session));
    job_id
}

/// B1797122317934：Owned 作业的轻量退出观察者（15ms tick，进入终态即退出）。
///
/// 进程一旦退出（无论 exit 0 还是非 0）即调用 `update_status()` 推进终态并触发即时结算通知，
/// 避免主 agent 被动等待 `job_output(timeout_ms)` 超时兜底。
fn spawn_completion_watcher(weak: std::sync::Weak<JobSession>) {
    std::thread::Builder::new()
        .name("job-completion-watch".to_string())
        .spawn(move || {
            const TICK: Duration = Duration::from_millis(15);
            loop {
                let Some(session) = weak.upgrade() else {
                    return;
                };
                let (status, _) = session.update_status();
                if status != "running" {
                    return;
                }
                drop(session);
                std::thread::sleep(TICK);
            }
        })
        .ok();
}

/// B009：promoted 作业的取消观察者（短生命周期，20ms tick）。
///
/// 退出条件（三者任一即退出，保证不常驻）：
/// 1. `JobSession` 已被回收（`Weak::upgrade` 失败）；
/// 2. 作业已进入终态（`status != "running"`，含被 `job_kill` 或自然结束）；
/// 3. 令牌已取消 ⇒ 调 [`JobSession::kill_internal`] 落 `killed` 后退出。
fn spawn_cancel_watcher(weak: std::sync::Weak<JobSession>) {
    std::thread::Builder::new()
        .name("promoted-cancel-watch".to_string())
        .spawn(move || {
            const TICK: Duration = Duration::from_millis(20);
            loop {
                let Some(session) = weak.upgrade() else {
                    return;
                };
                let cancelled = session
                    .cancel
                    .as_ref()
                    .is_some_and(|token| token.is_cancelled());
                if cancelled {
                    let _ = session.kill_internal(Some("cancelled"));
                    return;
                }
                if session.owner.is_some() {
                    // 仅对归属会话的 promoted 作业主动推进终态探测，进程一退出即刻触发 settlement。
                    let (status, _) = session.update_status();
                    if status != "running" {
                        return;
                    }
                } else {
                    let status = session
                        .status
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    if status != "running" {
                        return;
                    }
                }
                drop(session);
                std::thread::sleep(TICK);
            }
        })
        .ok();
}

/// 无归属校验的 `job_output`（内部/单测直调路径，等价 `caller = None`）。
///
/// 契约 B012 只约束**工具路径**；既有直接调用方（内部逻辑、冻结集成测试）保持原签名不受限。
pub fn job_output(args: JobOutputArgs) -> Result<JobOutputResult, String> {
    job_output_scoped(args, None)
}

/// 带调用方归属的 `job_output`（工具路径用）：`caller` 与作业 owner 都有值且不等 ⇒
/// `job_not_owned`，且**在校验通过前不读任何输出**。
pub fn job_output_scoped(
    args: JobOutputArgs,
    caller: Option<&str>,
) -> Result<JobOutputResult, String> {
    let session = registry()
        .lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&args.job_id)
        .ok_or_else(|| format!("Job `{}` not found", args.job_id))?;
    // 契约 B012：归属校验先于任何输出读取（拒绝响应不得夹带作业输出）。
    ensure_owned(&session, caller)?;

    // 显式传入正数 timeout_ms 且未显式指定 wait=false 时默认开启阻塞等待，
    // 避免模型只传 timeoutMs 期望等待却触发 0ms 空返轮询；
    // 同时对隐式/显式等待分别施加硬上限，避免超大 timeoutMs 长时间卡住工具线程。
    if matches!(args.wait, Some(true)) && matches!(args.timeout_ms, Some(0)) {
        return Err(
            "Invalid `timeout_ms`: must be > 0 when `wait=true` (omit `wait` or pass `wait=false` for an immediate non-blocking snapshot)."
                .to_string(),
        );
    }
    let implicit_wait = args.wait.is_none() && args.timeout_ms.is_some_and(|ms| ms > 0);
    let should_wait = args.wait.unwrap_or(implicit_wait);
    let max_wait_ms: u64 = if implicit_wait { 30_000 } else { 300_000 };
    let requested_ms = args.timeout_ms.unwrap_or(30_000);
    let effective_ms = requested_ms.min(max_wait_ms);
    let (requested_timeout_ms, effective_timeout_ms, timeout_clamped) =
        if should_wait && args.timeout_ms.is_some_and(|ms| ms > max_wait_ms) {
            (Some(requested_ms), Some(effective_ms), Some(true))
        } else {
            (None, None, None)
        };
    let timeout = Duration::from_millis(effective_ms);
    let offset = args.offset.unwrap_or(0);
    let start = Instant::now();

    loop {
        let (status, exit_code) = session.update_status();

        let is_running = status == "running" || status == "killing";

        if !should_wait || !is_running || start.elapsed() >= timeout {
            // Drain output
            let (slice, new_cursor) = session.buffer.lock().unwrap_or_else(std::sync::PoisonError::into_inner).read_from(offset);
            let output = crate::process::decode_process_output(&slice);

            // promoted 作业透传粘性截断证据；`job_start` 自建作业不追踪截断（None）。
            let (stdout_truncated, stderr_truncated) = match session.kind {
                JobKind::Promoted { .. } => (
                    Some(session.stdout_truncated.load(Ordering::Acquire)),
                    Some(session.stderr_truncated.load(Ordering::Acquire)),
                ),
                JobKind::Owned => (None, None),
            };

            return Ok(JobOutputResult {
                job_id: session.job_id.clone(),
                status,
                output,
                cursor: new_cursor,
                exit_code,
                stdout_truncated,
                stderr_truncated,
                requested_timeout_ms,
                effective_timeout_ms,
                timeout_clamped,
            });
        }

        std::thread::sleep(Duration::from_millis(20));
    }
}

/// 无归属校验的 `job_kill`（内部/单测直调路径，等价 `caller = None`）。
pub fn job_kill(args: JobKillArgs) -> Result<JobKillResult, String> {
    job_kill_scoped(args, None)
}

/// 带调用方归属的 `job_kill`（工具路径用）：归属校验**必须早于** `kill_internal`，
/// 否则就是「拒了但照杀」。
pub fn job_kill_scoped(args: JobKillArgs, caller: Option<&str>) -> Result<JobKillResult, String> {
    let session = registry()
        .lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&args.job_id)
        .ok_or_else(|| format!("Job `{}` not found", args.job_id))?;
    // 契约 B012：归属校验**必须在 kill_internal 之前**，否则就是「拒了但照杀」。
    ensure_owned(&session, caller)?;

    let killed = session.kill_internal(args.reason.as_deref());

    Ok(JobKillResult {
        job_id: args.job_id,
        killed,
    })
}

/// P0-2：按会话归属级联终止该会话名下的全部活跃后台作业及其子进程组（POSIX `killpg` / Windows Job Object）。
///
/// 锁外执行 `kill_internal`：先持锁收集匹配的 `Arc<JobSession>`，释放注册表锁后再逐一终止，
/// 避免持全局锁等待进程回收造成其他会话阻塞或重入死锁。
pub fn kill_jobs_for_session(session_id: &str, reason: Option<&str>) -> usize {
    let target = session_id.trim();
    if target.is_empty() {
        return 0;
    }
    let targets: Vec<Arc<JobSession>> = {
        let guard = registry()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .list()
            .into_iter()
            .filter(|session| session.owner.as_deref() == Some(target))
            .collect()
    };
    let mut killed_count = 0usize;
    for session in targets {
        if session.kill_internal(reason) {
            killed_count += 1;
        }
    }
    killed_count
}

/// 检查指定会话名下是否仍有处于 `running` 态或终态结算尚在投递途中的后台作业（`Owned` 与 `Promoted` 均计入）。
///
/// 遵循与 [`kill_jobs_for_session`] / [`job_list_scoped`] 相同的锁序约束：
/// 先在注册表锁内按归属收集 `Arc<JobSession>`，释放注册表锁后再逐一检查最新状态
/// （顺带触发刚退出作业的终态转换与 settlement 钩子），避免持全局锁等待子进程或锁重入。
pub fn has_running_jobs_for_session(session_id: &str) -> bool {
    let target = session_id.trim();
    if target.is_empty() {
        return false;
    }
    let sessions: Vec<Arc<JobSession>> = {
        let guard = registry()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .list()
            .into_iter()
            .filter(|session| is_visible_to_list_caller(session, Some(target)))
            .collect()
    };
    let mut has_active = false;
    for session in sessions {
        if session.is_alive.load(Ordering::Acquire) {
            let (status, _) = session.update_status();
            if status == "running" {
                has_active = true;
                continue;
            }
        }
        // 进程刚翻到终态、但后台 watcher 仍在等管道排空或派发 settlement 钩子时，
        // 仍视作在途作业，避免调用方在结算尚未入队前误判为「无活跃作业」。
        if !session.settlement_delivered.load(Ordering::Acquire) {
            has_active = true;
        }
    }
    has_active
}

/// 无归属过滤的 `job_list`（内部/单测直调路径，等价 `caller = None`）。
pub fn job_list(_args: JobListArgs) -> Result<JobListResult, String> {
    job_list_scoped(_args, None)
}

/// 带调用方归属的 `job_list`（工具路径与 TUI Jobs 页签共用）：
/// - `caller = Some(session)`：严格只保留 `owner == Some(session)` 的作业（无归属或空白 caller 不暴露）；
/// - `caller = None`：内部无作用域直调（`job_list`），返回全部作业。
pub fn job_list_scoped(_args: JobListArgs, caller: Option<&str>) -> Result<JobListResult, String> {
    // 遵循与 `has_running_jobs_for_session` 一致的锁序：先在注册表锁内按归属收集 Arc，
    // 释放全局锁后再逐个调用 `update_status()`，避免持锁回调外部 ProcessManager 或 settlement 钩子。
    let sessions: Vec<Arc<JobSession>> = {
        let guard = registry()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .list()
            .into_iter()
            // 契约 B012：非本会话归属的作业**直接过滤掉**（列表接口泄露存在性同样算泄露），
            // 而不是返回错误 —— 错误会让调用方区分「不存在」与「存在但无权」。
            .filter(|session| is_visible_to_list_caller(session, caller))
            .collect()
    };
    let jobs = sessions
        .into_iter()
        .map(|session| {
            let (status, _) = session.update_status();
            JobListItem {
                job_id: session.job_id.clone(),
                command: session.command_line.clone(),
                status,
                pid: session.pid,
                started_at: session.started_at,
                kind: session.kind.label().to_string(),
                description: session.description.clone(),
            }
        })
        .collect();
    Ok(JobListResult { jobs })
}

/// 供 Compaction Checkpoint 与 Volatile `<system-reminder>` 使用的活跃后台作业快照：
/// - 严格按 `owner == Some(session_id)` 隔离（空串/空白 fail-closed 返回空）；
/// - 仅返回 `running` / `killing` 状态的作业；
/// - 按 `(started_at, job_id)` 稳定排序，避免 HashMap 遍历抖动破坏 KV-Cache 前缀去重。
pub fn list_active_jobs_for_session(session_id: &str) -> Vec<JobListItem> {
    let target = session_id.trim();
    if target.is_empty() {
        return Vec::new();
    }
    let sessions: Vec<Arc<JobSession>> = {
        let guard = registry()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .list()
            .into_iter()
            .filter(|session| is_visible_to_list_caller(session, Some(target)))
            .collect()
    };
    let mut active: Vec<JobListItem> = Vec::new();
    for session in sessions {
        let (status, _) = session.update_status();
        if matches!(status.as_str(), "running" | "killing") {
            active.push(JobListItem {
                job_id: session.job_id.clone(),
                command: session.command_line.clone(),
                status,
                pid: session.pid,
                started_at: session.started_at,
                kind: session.kind.label().to_string(),
                description: session.description.clone(),
            });
        }
    }
    active.sort_by(|a, b| a.started_at.cmp(&b.started_at).then_with(|| a.job_id.cmp(&b.job_id)));
    active
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool_runtime::{ProcessStartRequest, SandboxRequest};

    /// 被 promote 的作业在进入终态后，必须把 `ProcessManager` 里的条目回收掉（B008）。
    ///
    /// 断言口径：`ProcessManager::is_tracked` —— 回收只删条目，不影响 ring buffer 里已读内容
    /// （`job_output` 仍能读到终态输出，由 `run_timeout_promote_test` 的 P2/P3/P5 覆盖）。
    fn sandbox_request() -> SandboxRequest {
        SandboxRequest {
            workspace_root: ".".to_string(),
            allow_network: false,
            environment_allowlist: Vec::new(),
            isolate_environment: false,
        }
    }

    fn start(manager: &ProcessManager, session_id: &str, program: &str, args: &[&str]) -> String {
        manager
            .start(&ProcessStartRequest {
                session_id: session_id.to_string(),
                program: program.to_string(),
                arguments: args.iter().map(|arg| arg.to_string()).collect(),
                cwd: None,
                sandbox: sandbox_request(),
            })
            .expect("start must succeed")
    }

    /// 轮询进程直到终态（或超时），返回终态那次 poll 的结果（含最后一段输出）。
    /// 轮询到进程退出，**累积**每次 poll 的输出（`manager.poll` 每次都会排空缓冲区）。
    ///
    /// 为什么必须累积：`poll` 是「取走」语义——若某次 poll 看到 `Running`（进程还没退出）
    /// 但它已经把此前的 stdout 排空返回，那么丢弃这次结果就等于**丢输出**。旧实现在这里
    /// 直接丢弃中间结果，只在「恰好由终态那次 poll 拿到输出」时才正确；Linux 上时序通常如此，
    /// Windows CI 上 `cmd /C echo done` 更快，输出被一次 `Running` 的 poll 取走 ⇒ 断言
    /// `output=""` 失败（jobs.rs:1091）。
    fn poll_until_exited(
        manager: &ProcessManager,
        session_id: &str,
        handle: &str,
    ) -> Option<ProcessPollResult> {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut stdout = String::new();
        let mut stderr = String::new();
        let mut stdout_truncated = false;
        let mut stderr_truncated = false;
        while Instant::now() < deadline {
            let result = manager.poll(session_id, handle).expect("poll must succeed");
            stdout.push_str(&result.stdout);
            stderr.push_str(&result.stderr);
            stdout_truncated |= result.stdout_truncated;
            stderr_truncated |= result.stderr_truncated;
            if result.state == ProcessState::Exited {
                return Some(ProcessPollResult {
                    state: result.state,
                    exit_code: result.exit_code,
                    stdout,
                    stderr,
                    stdout_truncated,
                    stderr_truncated,
                });
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        None
    }

    /// 自然结束的 promoted 作业：`update_status` 检出终态后条目被回收。
    #[test]
    fn promoted_job_releases_manager_entry_after_natural_exit() {
        let manager = ProcessManager::new();
        let session_id = "b008-natural";
        #[cfg(windows)]
        let handle = start(&manager, session_id, "cmd", &["/C", "echo done"]);
        #[cfg(not(windows))]
        let handle = start(&manager, session_id, "sh", &["-c", "echo done"]);

        let first_read = poll_until_exited(&manager, session_id, &handle)
            .expect("helper command must exit before the deadline");

        // 用终态那次 poll 的输出作为 promote 首读快照（真实链路里快照来自 Run 的 poll 累积）。
        let job_id = register_promoted(
            manager.clone(),
            session_id.to_string(),
            handle.clone(),
            "echo done".to_string(),
            &first_read.stdout,
            &first_read.stderr,
            first_read.stdout_truncated,
            first_read.stderr_truncated,
            None,
            None,
            None,
        )
        .expect("register_promoted must succeed");
        assert!(
            manager.is_tracked(session_id, &handle),
            "注册后条目应仍被 ProcessManager 追踪"
        );

        // 驱动到终态：update_status → poll 看到 Exited → 置 completed → 回收条目。
        // 终态读取：CI 实测存在「进程刚退出、管道尚未排空」的窄窗（首读快照为空），
        // 故按 offset=0 做有界重试，仍为空才判失败（不放过真实的数据丢失）。
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut out = job_output(JobOutputArgs {
            job_id: job_id.clone(),
            wait: Some(true),
            timeout_ms: Some(5_000),
            offset: None,
        })
        .expect("job_output must succeed");
        while out.output.is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            out = job_output(JobOutputArgs {
                job_id: job_id.clone(),
                wait: Some(false),
                timeout_ms: Some(0),
                offset: Some(0),
            })
            .expect("job_output must succeed");
        }
        assert_eq!(out.status, "completed", "natural exit must converge to completed");
        assert_eq!(out.exit_code, Some(0), "exit code must be preserved");
        assert!(
            out.output.contains("done"),
            "回收不得影响已读输出，实际 output={:?}",
            out.output
        );
        let tracked_after_terminal = manager.is_tracked(session_id, &handle);
        eprintln!(
            "[b008] natural exit: tracked_after_register=true tracked_after_terminal={tracked_after_terminal}"
        );
        assert!(
            !tracked_after_terminal,
            "B008：promoted 作业终态后 ProcessManager 条目必须被回收（不得残留泄漏）"
        );

        // 幂等：再读一次终态仍可读（回收只删 ProcessManager 条目，ring buffer 不变）。
        let again = job_output(JobOutputArgs {
            job_id,
            wait: Some(false),
            timeout_ms: Some(0),
            offset: None,
        })
        .expect("job_output after release must still succeed");
        assert_eq!(again.status, "completed", "回收后仍须读到终态状态");
        assert!(
            again.output.contains("done"),
            "回收后 ring buffer 内容必须保留，实际 output={:?}",
            again.output
        );
    }

    /// B009：promote 后取消令牌生效 —— watcher 终止进程组、作业落 `killed`、条目被回收。
    ///
    /// 同时输出物理证据：cancel→终态耗时、进程组（pgid）是否已无存活成员。
    #[test]
    fn promoted_job_cancel_token_terminates_process_group() {
        let manager = ProcessManager::new();
        let session_id = "b009-cancel";
        #[cfg(windows)]
        let handle = start(
            &manager,
            session_id,
            "cmd",
            &["/C", "ping -n 6 127.0.0.1 >nul & echo done"],
        );
        #[cfg(not(windows))]
        let handle = start(&manager, session_id, "sh", &["-c", "sleep 5; echo done"]);

        // 进程组长的 pid（= pgid）：必须在 cancel 之前取，回收后条目就没了。
        let pgid = manager.pid_of(session_id, &handle).expect("pid_of");

        let token = Arc::new(CancellationToken::new());
        let job_id = register_promoted(
            manager.clone(),
            session_id.to_string(),
            handle.clone(),
            "cancel watch".to_string(),
            "",
            "",
            false,
            false,
            Some(token.clone()),
            None,
            None,
        )
        .expect("register_promoted must succeed");

        let before = job_output(JobOutputArgs {
            job_id: job_id.clone(),
            wait: Some(false),
            timeout_ms: Some(0),
            offset: None,
        })
        .expect("job_output before cancel");
        assert_eq!(before.status, "running", "cancel 之前作业必须仍在运行");

        // Act：等价于用户 Stop。
        let started = Instant::now();
        token.cancel();
        let mut status = "running".to_string();
        while started.elapsed() < Duration::from_secs(1) {
            status = job_output(JobOutputArgs {
                job_id: job_id.clone(),
                wait: Some(false),
                timeout_ms: Some(0),
                offset: None,
            })
            .expect("job_output after cancel")
            .status;
            if status != "running" {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let elapsed = started.elapsed();

        #[cfg(unix)]
        let pgid_alive = {
            // SAFETY：只发信号 0（探针），不读写内存。
            let rc = unsafe { libc::killpg(pgid as i32, 0) };
            rc == 0
        };
        #[cfg(windows)]
        let pgid_alive = false; // Windows 走 Job Object（kill-on-close），无 POSIX 进程组。
        // kill_internal 先写 status="killed" 并释放锁，再异步调用 release_promoted_entry
        // 清理 ProcessManager 条目（至多 20×10ms 重试）；等待回收收口，不与 status 解锁时序耦合。
        let release_started = Instant::now();
        while manager.is_tracked(session_id, &handle)
            && release_started.elapsed() < Duration::from_millis(500)
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        eprintln!(
            "[b009] cancel → status={status} in {elapsed:?}; pgid={pgid} alive={pgid_alive}; tracked={}",
            manager.is_tracked(session_id, &handle)
        );

        assert_ne!(status, "running", "B009：cancel 后 1s 内作业必须离开 running");
        assert_eq!(status, "killed", "B009：取消后的终态必须是 killed");
        assert!(
            !pgid_alive,
            "B009：cancel 后进程组（pgid={pgid}）内不得再有存活进程（否则孙进程变孤儿继续跑）"
        );
        assert!(
            !manager.is_tracked(session_id, &handle),
            "B009/B008：cancel 后 ProcessManager 条目必须被回收"
        );
    }

    /// 被 `job_kill` 终止的 promoted 作业：kill 路径同样回收条目。
    #[test]
    fn promoted_job_releases_manager_entry_after_job_kill() {
        let manager = ProcessManager::new();
        let session_id = "b008-killed";
        #[cfg(windows)]
        let handle = start(&manager, session_id, "cmd", &["/C", "ping -n 6 127.0.0.1 >nul"]);
        #[cfg(not(windows))]
        let handle = start(&manager, session_id, "sh", &["-c", "sleep 5"]);

        let job_id = register_promoted(
            manager.clone(),
            session_id.to_string(),
            handle.clone(),
            "long running".to_string(),
            "",
            "",
            false,
            false,
            None,
            None,
            None,
        )
        .expect("register_promoted must succeed");

        let killed = job_kill(JobKillArgs {
            job_id: job_id.clone(),
            reason: Some("b008".to_string()),
        })
        .expect("job_kill must succeed");
        assert!(killed.killed, "running promoted job must report killed=true");
        let tracked_after_kill = manager.is_tracked(session_id, &handle);
        eprintln!("[b008] job_kill: tracked_after_kill={tracked_after_kill}");
        assert!(
            !tracked_after_kill,
            "B008：promoted 作业被 kill 后 ProcessManager 条目必须被回收（不得残留泄漏）"
        );

        let out = job_output(JobOutputArgs {
            job_id,
            wait: Some(false),
            timeout_ms: Some(0),
            offset: None,
        })
        .expect("job_output after kill must still succeed");
        assert_eq!(out.status, "killed", "kill 后仍必须能读到终态状态");
    }

    /// 2026-11-25：`job_start` 的中文描述必须透传到 `job_list`（TUI Jobs 页签的唯一主文案来源）。
    #[test]
    fn job_description_round_trips_through_job_list() {
        let owner = "job-description-owner";
        let started = job_start_scoped(
            JobStartArgs {
                command: "sh".to_string(),
                args: Some(vec!["-c".to_string(), "sleep 5".to_string()]),
                cwd: None,
                timeout_ms: None,
                description: Some("  构建前端产物  ".to_string()),
            },
            None,
            Some(owner),
        )
        .expect("job_start 必须成功");

        let listed = job_list_scoped(JobListArgs {}, Some(owner)).expect("job_list 必须成功");
        let item = listed
            .jobs
            .iter()
            .find(|item| item.job_id == started.job_id)
            .expect("刚启动的作业必须出现在列表里");
        assert_eq!(
            item.description.as_deref(),
            Some("构建前端产物"),
            "描述必须原样透传并 trim"
        );

        // 纯空白描述 = 无描述（不得渲染出空行）。
        let blank = job_start_scoped(
            JobStartArgs {
                command: "sh".to_string(),
                args: Some(vec!["-c".to_string(), "sleep 5".to_string()]),
                cwd: None,
                timeout_ms: None,
                description: Some("   ".to_string()),
            },
            None,
            Some(owner),
        )
        .expect("job_start 必须成功");
        let listed = job_list_scoped(JobListArgs {}, Some(owner)).expect("job_list 必须成功");
        let blank_item = listed
            .jobs
            .iter()
            .find(|item| item.job_id == blank.job_id)
            .expect("作业必须出现在列表里");
        assert!(blank_item.description.is_none(), "空白描述必须归一化为 None");

        // 清场：两条 sleep 作业都不留进程。
        for job_id in [started.job_id, blank.job_id] {
            let _ = job_kill_scoped(
                JobKillArgs {
                    job_id,
                    reason: Some("test cleanup".to_string()),
                },
                Some(owner),
            );
        }
    }
}

#[cfg(test)]
mod registry_handle_isolation_tests {
    use super::JobRegistryHandle;

    #[test]
    fn isolated_job_registry_handles_do_not_share_state() {
        let a = JobRegistryHandle::new();
        let b = JobRegistryHandle::new();
        {
            let mut guard = a
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.order.push_back("job-iso-1".to_string());
        }
        assert_eq!(a.job_ids(), vec!["job-iso-1".to_string()]);
        assert!(b.job_ids().is_empty());
        assert!(b.is_empty());
    }

    #[test]
    fn kill_jobs_for_session_terminates_only_target_session_process_groups() {
        use crate::jobs::{
            job_kill_scoped, job_list_scoped, job_start_scoped, kill_jobs_for_session,
            JobKillArgs, JobListArgs, JobStartArgs,
        };
        let suffix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let owner_a = format!("p02-owner-a-{suffix}");
        let owner_b = format!("p02-owner-b-{suffix}");
        let (cmd, cmd_args) = if cfg!(windows) {
            ("cmd".to_string(), Some(vec!["/C".to_string(), "ping -n 30 127.0.0.1 >nul".to_string()]))
        } else {
            ("sleep".to_string(), Some(vec!["30".to_string()]))
        };
        let job_a = job_start_scoped(
            JobStartArgs {
                command: cmd.clone(),
                args: cmd_args.clone(),
                cwd: None,
                timeout_ms: None,
                description: Some("p02-a".to_string()),
            },
            None,
            Some(&owner_a),
        )
        .expect("start job_a");
        let job_b = job_start_scoped(
            JobStartArgs {
                command: cmd,
                args: cmd_args.clone(),
                cwd: None,
                timeout_ms: None,
                description: Some("p02-b".to_string()),
            },
            None,
            Some(&owner_b),
        )
        .expect("start job_b");

        let started = std::time::Instant::now();
        let killed = kill_jobs_for_session(&owner_a, Some("session_tree_cancelled"));
        assert_eq!(killed, 1, "应恰好终止 owner_a 名下 1 个后台作业");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "级联终止后台作业进程组应在 1s 内完成"
        );

        let list_a = job_list_scoped(JobListArgs {}, Some(&owner_a)).expect("list_a");
        assert_eq!(list_a.jobs.len(), 1);
        assert_ne!(list_a.jobs[0].status, "running");

        let list_b = job_list_scoped(JobListArgs {}, Some(&owner_b)).expect("list_b");
        assert_eq!(list_b.jobs.len(), 1);
        assert_eq!(list_b.jobs[0].status, "running", "无关会话作业不得受影响");

        let _ = job_kill_scoped(
            JobKillArgs {
                job_id: job_b.job_id,
                reason: Some("test_cleanup".to_string()),
            },
            Some(&owner_b),
        );
        let _ = job_a.job_id;
    }

    #[test]
    fn pr253_ring_buffer_tail_utf8_prefix_lookup_and_idempotent_kill() {
        use super::*;
        // 1. RingBuffer::read_tail + skip_leading_utf8_continuations avoids U+FFFD on split CJK
        let mut rb = RingBuffer::new(10);
        rb.push("中文测试数据".as_bytes()); // 18 bytes -> head_cursor = 8, starts mid-UTF-8 char
        let (tail, truncated) = rb.read_tail(10);
        assert!(truncated);
        let clean = skip_leading_utf8_continuations(&tail);
        let decoded = crate::process::decode_process_output(clean);
        assert!(!decoded.contains('\u{FFFD}'), "不应出现首部 UTF-8 替换字符：{decoded:?}");
        assert!(decoded.ends_with("数据"), "尾部内容应完整保留：{decoded:?}");

        // 2. Owned job: job: prefix lookup tolerance + kill after exit returns false (no duplicate killpg)
        let owner = format!("pr253-jobs-owner-{}", uuid::Uuid::new_v4());
        let started = job_start_scoped(
            JobStartArgs {
                command: "sh".to_string(),
                args: Some(vec!["-c".to_string(), "echo ok".to_string()]),
                cwd: None,
                timeout_ms: Some(5_000),
                description: Some("quick-exit".to_string()),
            },
            None,
            Some(&owner),
        )
        .expect("start quick-exit");
        let prefixed = format!("job:{}", started.job_id);
        let out = job_output_scoped(
            JobOutputArgs {
                job_id: prefixed.clone(),
                offset: Some(0),
                wait: Some(true),
                timeout_ms: Some(3_000),
            },
            Some(&owner),
        )
        .expect("job_output should accept job: prefix");
        assert_eq!(out.status, "completed");
        let kill_res = job_kill_scoped(JobKillArgs { job_id: prefixed, reason: None }, Some(&owner))
            .expect("job_kill lookup should succeed");
        assert!(!kill_res.killed, "已退出作业不得重复执行 kill");
    }

    #[test]
    fn has_running_jobs_for_session_tracks_lifecycle_and_isolates_owners() {
        use super::*;
        assert!(!has_running_jobs_for_session(""));
        assert!(!has_running_jobs_for_session("   "));

        let owner_a = format!("running-check-a-{}", uuid::Uuid::new_v4());
        let owner_b = format!("running-check-b-{}", uuid::Uuid::new_v4());
        assert!(!has_running_jobs_for_session(&owner_a));

        #[cfg(unix)]
        let (cmd, cmd_args) = ("sh".to_string(), Some(vec!["-c".to_string(), "sleep 5".to_string()]));
        #[cfg(windows)]
        let (cmd, cmd_args) = (
            "cmd".to_string(),
            Some(vec!["/C".to_string(), "ping -n 6 127.0.0.1 >nul".to_string()]),
        );

        let started = job_start_scoped(
            JobStartArgs {
                command: cmd,
                args: cmd_args,
                cwd: None,
                timeout_ms: Some(10_000),
                description: Some("running-job-check".to_string()),
            },
            None,
            Some(&owner_a),
        )
        .expect("start running job");

        assert!(has_running_jobs_for_session(&owner_a), "运行中作业应对归属会话可见");
        assert!(!has_running_jobs_for_session(&owner_b), "无关会话不得看到他人运行中作业");

        let killed = job_kill_scoped(
            JobKillArgs {
                job_id: started.job_id,
                reason: Some("test_cleanup".to_string()),
            },
            Some(&owner_a),
        )
        .expect("kill running job");
        assert!(killed.killed);
        assert!(
            !has_running_jobs_for_session(&owner_a),
            "终止并完成结算投递后应返回 false"
        );
    }

    #[test]
    fn job_output_waits_when_positive_timeout_ms_given_without_wait_flag() {
        use super::*;
        #[cfg(unix)]
        let (cmd, cmd_args) = (
            "sh".to_string(),
            Some(vec![
                "-c".to_string(),
                "sleep 0.15; echo done-after-wait".to_string(),
            ]),
        );
        #[cfg(windows)]
        let (cmd, cmd_args) = (
            "cmd".to_string(),
            Some(vec![
                "/C".to_string(),
                "ping -n 2 127.0.0.1 >nul && echo done-after-wait".to_string(),
            ]),
        );
        let started = job_start(JobStartArgs {
            command: cmd,
            args: cmd_args,
            cwd: None,
            timeout_ms: Some(5_000),
            description: Some("implicit-wait-test".to_string()),
        })
        .expect("start job");

        let out = job_output(JobOutputArgs {
            job_id: started.job_id.clone(),
            wait: None,
            timeout_ms: Some(5_000),
            offset: Some(0),
        })
        .expect("job_output must wait when timeout_ms > 0");

        assert_eq!(out.status, "completed");
        assert!(
            out.output.contains("done-after-wait"),
            "expected completed output after implicit wait, got: {:?}",
            out.output
        );
    }

    #[test]
    fn job_output_respects_explicit_wait_false_even_with_timeout_ms() {
        use super::*;
        #[cfg(unix)]
        let (cmd, cmd_args) = (
            "sh".to_string(),
            Some(vec!["-c".to_string(), "sleep 1; echo late".to_string()]),
        );
        #[cfg(windows)]
        let (cmd, cmd_args) = (
            "cmd".to_string(),
            Some(vec![
                "/C".to_string(),
                "ping -n 3 127.0.0.1 >nul && echo late".to_string(),
            ]),
        );
        let started = job_start(JobStartArgs {
            command: cmd,
            args: cmd_args,
            cwd: None,
            timeout_ms: Some(5_000),
            description: Some("explicit-no-wait-test".to_string()),
        })
        .expect("start job");

        let start = Instant::now();
        let out = job_output(JobOutputArgs {
            job_id: started.job_id.clone(),
            wait: Some(false),
            timeout_ms: Some(5_000),
            offset: Some(0),
        })
        .expect("job_output non-blocking");

        let _ = job_kill(JobKillArgs {
            job_id: started.job_id,
            reason: Some("test cleanup".to_string()),
        });
        assert_eq!(out.status, "running");
        assert!(
            start.elapsed() < Duration::from_millis(400),
            "explicit wait=false must return immediately, elapsed={:?}",
            start.elapsed()
        );
    }

}

#[cfg(test)]
mod audit_issue2_tests {
    use super::*;

    #[test]
    fn audit_issue2_job_start_rejects_empty_interactive_shell_and_zero_timeout() {
        for shell in ["bash", "/bin/sh", "zsh", "fish", "dash"] {
            let err = job_start(JobStartArgs {
                command: shell.to_string(),
                args: None,
                cwd: None,
                timeout_ms: None,
                description: None,
            })
            .expect_err("bare interactive shell with no args must be rejected");
            assert!(err.contains("-c"), "error should guide `-c`: {err}");
        }

        let err_zero = job_start(JobStartArgs {
            command: "echo".to_string(),
            args: Some(vec!["hi".to_string()]),
            cwd: None,
            timeout_ms: Some(0),
            description: None,
        })
        .expect_err("timeout_ms=0 must be rejected");
        assert!(err_zero.contains("timeout_ms"), "unexpected error: {err_zero}");
    }

    #[test]
    fn audit_issue2_job_output_exposes_timeout_clamping_only_when_clamped() {
        let started = job_start(JobStartArgs {
            command: "sh".to_string(),
            args: Some(vec!["-c".to_string(), "echo done".to_string()]),
            cwd: None,
            timeout_ms: Some(5_000),
            description: None,
        })
        .expect("start short job");

        let normal = job_output(JobOutputArgs {
            job_id: started.job_id.clone(),
            offset: None,
            wait: Some(true),
            timeout_ms: Some(5_000),
        })
        .expect("normal job_output");
        assert_eq!(normal.timeout_clamped, None);
        assert_eq!(normal.requested_timeout_ms, None);
        assert_eq!(normal.effective_timeout_ms, None);
        let serialized_normal = serde_json::to_string(&normal).expect("serialize");
        assert!(!serialized_normal.contains("timeout_clamped"));

        let clamped = job_output(JobOutputArgs {
            job_id: started.job_id,
            offset: None,
            wait: Some(true),
            timeout_ms: Some(600_000),
        })
        .expect("clamped job_output");
        assert_eq!(clamped.timeout_clamped, Some(true));
        assert_eq!(clamped.requested_timeout_ms, Some(600_000));
        assert_eq!(clamped.effective_timeout_ms, Some(300_000));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn audit_issue2_kill_graceful_sigterm_and_detached_pgid_grandchild() {
        let dir = std::env::temp_dir().join(format!("pony-jobs-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create tempdir");

        // 1. Graceful SIGTERM handler cleans up grandchild & writes sentinel quickly (< 1.5s)
        let sentinel = dir.join("graceful_sentinel");
        let ready = dir.join("ready_pid");
        let script = format!(
            "sleep 60 & child=$!; trap 'kill $child 2>/dev/null; touch \"{}\"; exit 0' TERM; echo $child > \"{}\"; wait",
            sentinel.display(),
            ready.display()
        );
        let started = job_start(JobStartArgs {
            command: "sh".to_string(),
            args: Some(vec!["-c".to_string(), script]),
            cwd: None,
            timeout_ms: Some(15_000),
            description: None,
        })
        .expect("start graceful job");

        let wait_ready = Instant::now();
        while !ready.exists() && wait_ready.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(ready.exists(), "child failed to become ready");
        let child_pid: i32 = std::fs::read_to_string(&ready)
            .expect("read ready")
            .trim()
            .parse()
            .expect("parse grandchild pid");

        let t0 = Instant::now();
        let killed = job_kill(JobKillArgs {
            job_id: started.job_id,
            reason: Some("test_graceful".to_string()),
        })
        .expect("job_kill graceful");
        assert!(killed.killed);
        assert!(
            t0.elapsed() < Duration::from_millis(1_500),
            "graceful SIGTERM should exit well before full 2s grace, elapsed={:?}",
            t0.elapsed()
        );
        assert!(sentinel.exists(), "SIGTERM trap sentinel was not created");
        assert!(
            read_linux_proc_stat(child_pid).is_none_or(|s| s.state == 'Z'),
            "grandchild {child_pid} still alive after graceful kill"
        );

        // 2. Detached PGID grandchild via setsid must also be terminated
        let detached_ready = dir.join("detached_pid");
        let py_script = format!(
            "import subprocess, time; p = subprocess.Popen(['sleep', '60'], start_new_session=True); open({:?}, 'w').write(str(p.pid)); time.sleep(60)",
            detached_ready.to_string_lossy()
        );
        let started2 = job_start(JobStartArgs {
            command: "python3".to_string(),
            args: Some(vec!["-c".to_string(), py_script]),
            cwd: None,
            timeout_ms: Some(15_000),
            description: None,
        })
        .expect("start detached grandchild job");

        let wait_ready2 = Instant::now();
        while !detached_ready.exists() && wait_ready2.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(detached_ready.exists(), "detached grandchild failed to start");
        let detached_pid: i32 = std::fs::read_to_string(&detached_ready)
            .expect("read detached pid")
            .trim()
            .parse()
            .expect("parse detached pid");

        let killed2 = job_kill(JobKillArgs {
            job_id: started2.job_id,
            reason: Some("test_detached".to_string()),
        })
        .expect("job_kill detached");
        assert!(killed2.killed);
        assert!(
            read_linux_proc_stat(detached_pid).is_none_or(|s| s.state == 'Z'),
            "detached setsid grandchild {detached_pid} survived job_kill"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn audit_issue2_rejects_blank_and_interactive_shell_args_and_zero_wait_timeout() {
        for (cmd, args) in [
            ("bash", Some(vec!["".to_string()])),
            ("sh", Some(vec!["   ".to_string()])),
            ("bash", Some(vec!["-i".to_string()])),
            ("zsh", Some(vec!["-il".to_string()])),
            ("CMD.EXE", None),
            ("pwsh.exe", Some(vec![])),
        ] {
            let err = job_start(JobStartArgs {
                command: cmd.to_string(),
                args,
                cwd: None,
                timeout_ms: None,
                description: None,
            })
            .expect_err(&format!("expected rejection for {cmd}"));
            assert!(err.contains("interactive shell"), "unexpected err: {err}");
        }

        let started = job_start(JobStartArgs {
            command: "sh".to_string(),
            args: Some(vec!["-c".to_string(), "echo ok".to_string()]),
            cwd: None,
            timeout_ms: Some(5_000),
            description: None,
        })
        .expect("start short job");
        let err = job_output(JobOutputArgs {
            job_id: started.job_id,
            offset: None,
            wait: Some(true),
            timeout_ms: Some(0),
        })
        .expect_err("wait=true with timeout_ms=0 must error");
        assert!(err.contains("timeout_ms"), "unexpected err: {err}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn audit_issue2_sigkill_escalation_when_sigterm_ignored_and_unlocked_status() {
        let dir = std::env::temp_dir().join(format!("pony-jobs-sigkill-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create tempdir");
        let ready = dir.join("ready");
        let script = format!("trap '' TERM; touch \"{}\"; sleep 30", ready.display());

        let started = job_start(JobStartArgs {
            command: "sh".to_string(),
            args: Some(vec!["-c".to_string(), script]),
            cwd: None,
            timeout_ms: Some(30_000),
            description: None,
        })
        .expect("start term-ignoring job");

        let wait_ready = Instant::now();
        while !ready.exists() && wait_ready.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(ready.exists(), "term-ignoring shell did not become ready");

        let session = registry()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&started.job_id)
            .expect("session exists");

        // Run kill_owned_with_grace on a background thread with 200ms grace and verify
        // non-blocking job_output returns immediately without blocking on the grace period.
        let session_bg = Arc::clone(&session);
        let kill_handle = std::thread::spawn(move || {
            session_bg.kill_owned_with_grace(Some("test_sigkill"), Duration::from_millis(200))
        });

        std::thread::sleep(Duration::from_millis(30));
        let poll_start = Instant::now();
        let snap = job_output(JobOutputArgs {
            job_id: started.job_id.clone(),
            offset: None,
            wait: Some(false),
            timeout_ms: None,
        })
        .expect("non-blocking job_output during kill grace");
        assert!(
            poll_start.elapsed() < Duration::from_millis(120),
            "non-blocking job_output blocked on kill grace: {:?}",
            poll_start.elapsed()
        );
        assert!(
            snap.status == "killing" || snap.status == "killed",
            "unexpected status during kill: {}",
            snap.status
        );

        assert!(kill_handle.join().expect("kill thread joined"));
        let final_out = job_output(JobOutputArgs {
            job_id: started.job_id,
            offset: None,
            wait: Some(false),
            timeout_ms: None,
        })
        .expect("final job_output");
        assert_eq!(final_out.status, "killed");
        assert_eq!(final_out.exit_code, Some(137));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn audit_issue3_list_active_jobs_for_session_filters_owner_and_active_status() {
        assert!(list_active_jobs_for_session("").is_empty());
        assert!(list_active_jobs_for_session("   ").is_empty());

        let owner_a = format!("issue3-owner-a-{}", uuid::Uuid::new_v4());
        let owner_b = format!("issue3-owner-b-{}", uuid::Uuid::new_v4());

        let job_a = job_start_scoped(
            JobStartArgs {
                command: "sh".to_string(),
                args: Some(vec!["-c".to_string(), "sleep 30".to_string()]),
                cwd: None,
                timeout_ms: Some(30_000),
                description: Some("phase6-k6-load".to_string()),
            },
            None,
            Some(&owner_a),
        )
        .expect("start job_a");

        let job_b = job_start_scoped(
            JobStartArgs {
                command: "sh".to_string(),
                args: Some(vec!["-c".to_string(), "sleep 30".to_string()]),
                cwd: None,
                timeout_ms: Some(30_000),
                description: Some("other-session-job".to_string()),
            },
            None,
            Some(&owner_b),
        )
        .expect("start job_b");

        let active_a = list_active_jobs_for_session(&owner_a);
        assert_eq!(active_a.len(), 1);
        assert_eq!(active_a[0].job_id, job_a.job_id);
        assert_eq!(active_a[0].status, "running");
        assert_eq!(active_a[0].description.as_deref(), Some("phase6-k6-load"));

        // Kill job_a and verify it disappears from active snapshot
        let _ = job_kill_scoped(
            JobKillArgs {
                job_id: job_a.job_id.clone(),
                reason: Some("test_done".to_string()),
            },
            Some(&owner_a),
        );
        assert!(list_active_jobs_for_session(&owner_a).is_empty());

        // Cleanup job_b
        let _ = job_kill_scoped(
            JobKillArgs {
                job_id: job_b.job_id,
                reason: Some("test_cleanup".to_string()),
            },
            Some(&owner_b),
        );
    }
}
