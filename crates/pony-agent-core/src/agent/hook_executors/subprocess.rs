//! Subprocess Hook 执行器（stdin JSON `HookEvent` → stdout JSON `HookDecision`）。
//!
//! 并发排空 stdout/stderr（带单流字节上限防 OOM）并在独立线程写入 stdin，
//! 彻底消除 OS 管道缓冲区满导致的死锁，且所有错误/超时路径均严格 `kill() + wait()` 回收子进程。

use std::fmt;
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use pony_protocol::unified_hooks::{
    HookDecision, HookError, HookEvent, HookExecutor, HookFuture, HookPoint, HookTransport,
};

const MAX_HOOK_OUTPUT_BYTES: usize = 1024 * 1024; // 1 MiB per stream
const MAX_HOOK_TIMEOUT_MS: u64 = 300_000;

/// 通过子进程 stdin/stdout JSON 协议调用脚本/CLI Hook 的执行器。
pub struct SubprocessHookExecutor {
    id: String,
    points: Vec<HookPoint>,
    command: String,
    args: Vec<String>,
    timeout: Duration,
    transport: HookTransport,
}

impl fmt::Debug for SubprocessHookExecutor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SubprocessHookExecutor")
            .field("id", &self.id)
            .field("command", &self.command)
            .field("args", &self.args)
            .field("timeout_ms", &self.timeout.as_millis())
            .finish()
    }
}

impl SubprocessHookExecutor {
    #[must_use]
    pub fn new(
        id: impl Into<String>,
        points: Vec<HookPoint>,
        command: impl Into<String>,
        args: Vec<String>,
        timeout_ms: u64,
    ) -> Self {
        let command = command.into();
        let clamped_ms = timeout_ms.clamp(1, MAX_HOOK_TIMEOUT_MS);
        let transport = HookTransport::Subprocess {
            command: command.clone(),
            args: args.clone(),
            timeout_ms: clamped_ms,
        };
        Self {
            id: id.into(),
            points,
            command,
            args,
            timeout: Duration::from_millis(clamped_ms),
            transport,
        }
    }
}

fn read_pipe_bounded<R: Read>(mut reader: R, limit: usize) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut chunk = [0_u8; 8192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if buf.len() < limit {
                    let take = n.min(limit.saturating_sub(buf.len()));
                    buf.extend_from_slice(&chunk[..take]);
                }
                // 超过上限后仍继续排空管道，避免子进程阻塞在 write()
            }
            Err(_) => break,
        }
    }
    buf
}

fn run_subprocess_blocking(
    id: &str,
    command: &str,
    args: &[String],
    timeout: Duration,
    payload_bytes: Vec<u8>,
) -> Result<HookDecision, HookError> {
    let mut child = Command::new(command)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| {
            HookError::non_retryable(
                "hook_subprocess_spawn_failed",
                format!("failed to spawn subprocess hook `{id}` ({command}): {err}"),
            )
        })?;

    // 1. 独立线程并发写入 stdin（避免子进程先写大量 stdout 导致双端管道死锁，也不阻塞超时计时）
    let stdin_handle = child.stdin.take().map(|mut stdin| {
        thread::spawn(move || {
            let _ = stdin.write_all(&payload_bytes);
            drop(stdin);
        })
    });

    // 2. 独立线程并发排空 stdout / stderr（防 >64KB 管道满死锁，且内存有 1MiB 硬上限）
    let stdout_handle = child
        .stdout
        .take()
        .map(|stdout| thread::spawn(move || read_pipe_bounded(stdout, MAX_HOOK_OUTPUT_BYTES)));
    let stderr_handle = child
        .stderr
        .take()
        .map(|stderr| thread::spawn(move || read_pipe_bounded(stderr, MAX_HOOK_OUTPUT_BYTES)));

    // 3. 受控超时等待子进程退出；超时或异常一律 kill + wait 防止僵尸进程
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    // 超时后直接 detach 管道读写线程，避免子进程派生孙进程继承 FD 时拖长超时返回
                    drop(stdin_handle);
                    drop(stdout_handle);
                    drop(stderr_handle);
                    return Err(HookError::retryable(
                        "hook_timeout",
                        format!(
                            "subprocess hook `{id}` timed out after {}ms",
                            timeout.as_millis()
                        ),
                    ));
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(HookError::non_retryable(
                    "hook_subprocess_wait_failed",
                    format!("subprocess hook `{id}` wait failed: {err}"),
                ));
            }
        }
    };

    if let Some(h) = stdin_handle {
        let _ = h.join();
    }
    let stdout_bytes = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr_bytes = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr_bytes);
        let preview: String = stderr.trim().chars().take(256).collect();
        return Err(HookError::non_retryable(
            "hook_subprocess_nonzero_exit",
            format!("subprocess hook `{id}` exited with {status}: {preview}"),
        ));
    }

    let stdout = String::from_utf8_lossy(&stdout_bytes);
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Ok(HookDecision::Allow);
    }

    serde_json::from_str::<HookDecision>(trimmed).map_err(|err| {
        HookError::non_retryable(
            "hook_invalid_decision_json",
            format!("subprocess hook `{id}` returned invalid HookDecision JSON: {err}"),
        )
    })
}

impl HookExecutor for SubprocessHookExecutor {
    fn id(&self) -> &str {
        &self.id
    }

    fn transport(&self) -> &HookTransport {
        &self.transport
    }

    fn supported_points(&self) -> &[HookPoint] {
        &self.points
    }

    fn invoke<'a>(&'a self, event: &'a HookEvent) -> HookFuture<'a, Result<HookDecision, HookError>> {
        let id = self.id.clone();
        let command = self.command.clone();
        let args = self.args.clone();
        let timeout = self.timeout;
        let payload = serde_json::to_vec(event);
        Box::pin(async move {
            let payload_bytes = payload.map_err(|err| {
                HookError::non_retryable(
                    "hook_payload_serialize_failed",
                    format!("failed to serialize hook payload: {err}"),
                )
            })?;
            tokio::task::spawn_blocking(move || {
                run_subprocess_blocking(&id, &command, &args, timeout, payload_bytes)
            })
            .await
            .map_err(|err| {
                HookError::non_retryable(
                    "hook_subprocess_join_failed",
                    format!("subprocess hook task panicked: {err}"),
                )
            })?
        })
    }
}
