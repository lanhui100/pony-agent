//! 契约矩阵 `tools/hooks 审核缺陷修复` C19–C25 红相集成测试（独立 Test Agent 写域）。
//!
//! 依据：`.dev-team/contract-matrix-tools-hooks-fix.md`（W3-E / W3-F）。
//!
//! 覆盖：
//! - C19（Windows-only）：`job_kill` 终止整个 Job，孙进程不残留；
//! - C20（Windows-only）：`AssignProcessToJobObject` 失败必须 fail-closed（kill+reap+Err）；
//! - C21：`terminal_open` 子进程环境清洗 provider key / `*_API_KEY` / `SSH_AUTH_SOCK`；
//! - C22：`terminal_open` 并发超限返回 Err 前必须 kill+wait 已 spawn 的子进程；
//! - C23：`apply_patch` 修改分支 `new_rel` 与 `old_rel` 同口径校验（绝对路径逃逸拒绝）；
//! - C24：`apply_patch` 新建分支父目录符号链接逃逸拒绝；
//! - C25：插件 sidecar 启动走统一环境封装，代理 userinfo 剥离。
//!
//! 说明：C19/C20 等平台专属用例按 `#[cfg(windows)]` / `#[cfg(not(windows))]` 与
//! `#[cfg(unix)]` / `#[cfg(not(unix))]` 拆分为「执行形态」与「跳过证据」两个测试函数；
//! 跳过分支用真实源码断言证明跳过依据，不使用 `#[ignore]` 或恒真断言。

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use pony_tools::terminal::{
    terminal_close, terminal_open_with_workspace_root, TerminalCloseArgs, TerminalOpenArgs,
    TerminalReadArgs, MAX_ACTIVE_TERMINALS,
};

// ---------------------------------------------------------------------------
// 通用夹具
// ---------------------------------------------------------------------------

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("pony-{prefix}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 有界条件轮询（禁止硬编码 `sleep` 盲等）。
fn wait_for_condition<F: FnMut() -> bool>(
    timeout: Duration,
    poll: Duration,
    mut condition: F,
) -> bool {
    let start = Instant::now();
    loop {
        if condition() {
            return true;
        }
        if start.elapsed() >= timeout {
            return false;
        }
        std::thread::sleep(poll);
    }
}

/// 进程环境变量保存/恢复守卫（Drop 时还原，杜绝用例间污染）。
struct EnvVarGuard {
    saved: Vec<(String, Option<std::ffi::OsString>)>,
}

impl EnvVarGuard {
    fn apply(vars: &[(&str, &str)]) -> Self {
        let mut saved = Vec::with_capacity(vars.len());
        for (key, value) in vars {
            saved.push(((*key).to_string(), std::env::var_os(key)));
            std::env::set_var(key, value);
        }
        Self { saved }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        for (key, prev) in self.saved.drain(..) {
            match prev {
                Some(value) => std::env::set_var(&key, value),
                None => std::env::remove_var(&key),
            }
        }
    }
}

/// 终端全局注册表串行锁：C21/C22 共享全局 registry 与环境变量，必须串行避免相互干扰。
static TERMINAL_TEST_LOCK: Mutex<()> = Mutex::new(());

fn terminal_test_lock() -> MutexGuard<'static, ()> {
    TERMINAL_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(unix)]
fn pid_is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let rc = unsafe { libc::kill(pid as i32, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

// ---------------------------------------------------------------------------
// C19（Windows-only）：job_kill 必须终止整个 Job，孙进程不残留
// ---------------------------------------------------------------------------

#[cfg(windows)]
fn windows_pid_alive(pid: u32) -> bool {
    let filter = format!("PID eq {pid}");
    match std::process::Command::new("tasklist")
        .args(["/FI", &filter, "/NH", "/FO", "CSV"])
        .output()
    {
        Ok(output) => {
            let text = String::from_utf8_lossy(&output.stdout);
            text.contains(&format!("\"{pid}\"")) || text.contains(&format!(",{pid},"))
        }
        // 查询失败按“仍存活”保守处理，避免假绿。
        Err(_) => true,
    }
}

#[cfg(windows)]
#[test]
fn c19_job_kill_terminates_entire_job_tree() {
    let base = TempDirGuard::new("c19");
    let marker = base.path().join("grandchild.pid");
    let script = base.path().join("spawn_grandchild.cmd");
    // cmd 派生 PowerShell，再派生 ping.exe 孙进程并把孙进程 PID 落到 marker。
    let script_body = format!(
            "@echo off\r\npowershell -NoProfile -Command \"$p = Start-Process -FilePath ping.exe -ArgumentList '-n','120','127.0.0.1' -PassThru -WindowStyle Hidden; Set-Content -Path '{}' -Value $p.Id\"\r\nping -n 120 127.0.0.1 > nul\r\n",
            marker.display()
        );
    std::fs::write(&script, script_body).expect("write grandchild script");

    let started = pony_tools::jobs::job_start(pony_tools::jobs::JobStartArgs {
        command: "cmd.exe".to_string(),
        args: Some(vec!["/C".to_string(), script.display().to_string()]),
        cwd: None,
        timeout_ms: None,
        description: Some("c19 job tree probe".to_string()),
    })
    .expect("C19: job_start should succeed");

    let mut grandchild_pid: Option<u32> = None;
    let marker_seen =
        wait_for_condition(Duration::from_secs(20), Duration::from_millis(100), || {
            if let Ok(text) = std::fs::read_to_string(&marker) {
                if let Ok(pid) = text.trim().parse::<u32>() {
                    grandchild_pid = Some(pid);
                    return true;
                }
            }
            false
        });
    assert!(
        marker_seen && grandchild_pid.is_some(),
        "C19: 未能从 marker 读取孙进程 PID（前置派生失败）"
    );
    let grandchild_pid = grandchild_pid.expect("grandchild pid");

    let killed = pony_tools::jobs::job_kill(pony_tools::jobs::JobKillArgs {
        job_id: started.job_id.clone(),
        reason: Some("c19 probe".to_string()),
    })
    .expect("C19: job_kill should succeed");
    assert!(killed.killed, "C19: job_kill reported killed=false");

    let grandchild_gone =
        wait_for_condition(Duration::from_secs(5), Duration::from_millis(100), || {
            !windows_pid_alive(grandchild_pid)
        });
    if !grandchild_gone {
        // 清理残留，避免污染测试机。
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &grandchild_pid.to_string(), "/F"])
            .output();
    }
    assert!(
        grandchild_gone,
        "C19: job_kill 后孙进程 pid={grandchild_pid} 仍存活（Job 未被整体终止）"
    );
}

/// 非 Windows 跳过证据：用真实断言证明 Windows Job Object 实现面存在于源码，
/// 且本宿主确实非 Windows（不以恒真断言充数）。
#[cfg(not(windows))]
#[test]
fn c19_job_kill_terminates_entire_job_tree_platform_skip_evidence() {
    assert!(!cfg!(windows), "C19: 本跳过分支仅适用于非 Windows 宿主");
    let jobs_src =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/jobs.rs"))
            .expect("read src/jobs.rs");
    assert!(
        jobs_src.contains("JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE"),
        "C19 跳过依据丢失：jobs.rs 不再包含 Job Object kill-on-close 约束"
    );
    assert!(
        jobs_src.contains("TerminateJobObject"),
        "C19 跳过依据丢失：jobs.rs 不再包含 TerminateJobObject 整体终止实现"
    );
}

// ---------------------------------------------------------------------------
// C20（Windows-only）：AssignProcessToJobObject 失败必须 fail-closed
// ---------------------------------------------------------------------------

#[cfg(windows)]
#[test]
fn c20_assign_process_to_job_object_failure_fails_closed() {
    // 黑盒注入失败需要源码级 seam；当前契约未暴露注入入口，故对
    // `jobs.rs` 中 AssignProcessToJobObject 调用点做源码级断言：
    // 1) 返回值必须被比较检查（不得裸调用丢弃）；
    // 2) 失败分支必须 kill+reap 并返回 Err（fail-closed）。
    let jobs_src =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/jobs.rs"))
            .expect("read src/jobs.rs");
    let call_token = "AssignProcessToJobObject(";
    let call_idx = jobs_src
        .rfind(call_token)
        .expect("C20: jobs.rs 未找到 AssignProcessToJobObject 调用");
    let window_end = (call_idx + 900).min(jobs_src.len());
    let snippet = &jobs_src[call_idx..window_end];

    let result_checked = snippet.contains("== 0")
        || snippet.contains("!= 0")
        || snippet.contains("< 0")
        || snippet.contains(".is_ok()")
        || snippet.contains(".as_bool()");
    let fail_closed = snippet.contains("Err(")
        && (snippet.contains("kill") || snippet.contains("wait"))
        || (snippet.contains("?") && snippet.contains("Err("));

    assert!(
        result_checked,
        "C20: AssignProcessToJobObject 返回值未被检查（fail-open 裸调用）；snippet={snippet:?}"
    );
    assert!(
        fail_closed,
        "C20: AssignProcessToJobObject 失败路径未 kill+reap 并返回 Err；snippet={snippet:?}"
    );
}

#[cfg(not(windows))]
#[test]
fn c20_assign_process_to_job_object_failure_fails_closed_platform_skip_evidence() {
    assert!(!cfg!(windows), "C20: 本跳过分支仅适用于非 Windows 宿主");
    let jobs_src =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/jobs.rs"))
            .expect("read src/jobs.rs");
    let call_idx = jobs_src
        .rfind("AssignProcessToJobObject(")
        .expect("C20 跳过依据丢失：jobs.rs 未找到 AssignProcessToJobObject 调用");
    let snippet = &jobs_src[call_idx..(call_idx + 900).min(jobs_src.len())];
    assert!(
        snippet.contains("== 0") || snippet.contains("!= 0"),
        "C20 跳过依据：AssignProcessToJobObject 返回值未被检查"
    );
    assert!(
        snippet.contains("Err(") && (snippet.contains("kill") || snippet.contains("wait")),
        "C20 跳过依据：AssignProcessToJobObject 失败路径未 kill+reap 并返回 Err"
    );
}

// ---------------------------------------------------------------------------
// C21：terminal_open 子进程环境清洗敏感变量
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn c21_terminal_open_sanitizes_sensitive_env_vars() {
    let _env_lock = pony_test_support::env_lock();
    let _terminal_lock = terminal_test_lock();
    let env_guard = EnvVarGuard::apply(&[
        ("OPENAI_API_KEY", "leak-me-provider-key"),
        // 用不带 `PONY_` 前缀的等价键：注册表门禁（scripts/check-env-registry.mjs）会把所有
        // 未登记的 `PONY_*` 标识符判红，而本用例只需命中 `_API_KEY` 子串规则。
        ("CUSTOM_SERVICE_API_KEY", "leak-me-custom-api-key"),
        ("SSH_AUTH_SOCK", "/tmp/leak-me-ssh-agent.sock"),
    ]);

    let ws = TempDirGuard::new("c21");
    let open = terminal_open_with_workspace_root(
        TerminalOpenArgs {
            command: Some("sh".to_string()),
            args: Some(vec![
                "-c".to_string(),
                "/usr/bin/env; echo __PONYC21_DONE__; exec sleep 30".to_string(),
            ]),
            cwd: None,
            cols: None,
            rows: None,
            env: None,
        },
        Some(ws.path()),
    )
    .expect("C21: terminal_open should succeed");

    let mut output = String::new();
    let mut cursor = 0usize;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !output.contains("__PONYC21_DONE__") {
        match pony_tools::terminal::terminal_read(TerminalReadArgs {
            terminal_id: open.terminal_id.clone(),
            timeout_ms: Some(200),
            offset: Some(cursor),
        }) {
            Ok(read) => {
                cursor = read.cursor;
                output.push_str(&read.output);
                if !read.is_alive && output.contains("__PONYC21_DONE__") {
                    break;
                }
            }
            Err(_) => break,
        }
    }

    let _ = terminal_close(TerminalCloseArgs {
        terminal_id: open.terminal_id.clone(),
        force: Some(true),
    });
    drop(env_guard);

    assert!(
        output.contains("__PONYC21_DONE__"),
        "C21: 终端环境探针未产出预期输出（不能空断言假绿；len={}）",
        output.len()
    );
    assert!(
        !output.contains("leak-me-provider-key"),
        "C21: OPENAI_API_KEY 哨兵值泄漏进 terminal 子进程环境"
    );
    assert!(
        !output.contains("leak-me-custom-api-key"),
        "C21: *_API_KEY 哨兵值泄漏进 terminal 子进程环境"
    );
    assert!(
        !output.contains("leak-me-ssh-agent"),
        "C21: SSH_AUTH_SOCK 哨兵值泄漏进 terminal 子进程环境"
    );
}

#[cfg(not(unix))]
#[test]
fn c21_terminal_open_sanitizes_sensitive_env_vars_platform_skip_evidence() {
    assert!(!cfg!(unix), "C21: 本跳过分支仅适用于非 Unix 宿主");
    let terminal_src =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/terminal.rs"))
            .expect("read src/terminal.rs");
    assert!(
        terminal_src.contains("apply_sensitive_env_sanitization")
            || terminal_src.contains("apply_child_env("),
        "C21 跳过依据丢失：terminal.rs 未在 spawn 前接入敏感环境清洗"
    );
}

// ---------------------------------------------------------------------------
// C22：terminal_open 并发超限 Err 前必须 kill+wait 已 spawn 的子进程
// ---------------------------------------------------------------------------

#[cfg(unix)]
struct TerminalCleanup {
    terminal_ids: Vec<String>,
    marker_dir: PathBuf,
}

#[cfg(unix)]
impl TerminalCleanup {
    fn close_all(&mut self) {
        for id in self.terminal_ids.drain(..) {
            let _ = terminal_close(TerminalCloseArgs {
                terminal_id: id,
                force: Some(true),
            });
        }
    }
}

#[cfg(unix)]
impl Drop for TerminalCleanup {
    fn drop(&mut self) {
        self.close_all();
        // 回收任何仍残留在 marker 里的子进程（基线泄漏或断言失败路径）。
        if let Ok(entries) = std::fs::read_dir(&self.marker_dir) {
            for entry in entries.flatten() {
                if let Ok(text) = std::fs::read_to_string(entry.path()) {
                    if let Ok(pid) = text.trim().parse::<i32>() {
                        if pid > 1 {
                            unsafe {
                                libc::kill(pid, libc::SIGKILL);
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn c22_terminal_open_over_limit_kills_and_reaps_spawned_child_before_err() {
    let _terminal_lock = terminal_test_lock();
    let ws = TempDirGuard::new("c22");
    let mut cleanup = TerminalCleanup {
        terminal_ids: Vec::new(),
        marker_dir: ws.path().to_path_buf(),
    };

    // 1) 占满 MAX_ACTIVE_TERMINALS - 1（仅留 1 个空位）。
    let fill = MAX_ACTIVE_TERMINALS - 1;
    for i in 0..fill {
        let open = terminal_open_with_workspace_root(
            TerminalOpenArgs {
                command: Some("sh".to_string()),
                args: Some(vec!["-c".to_string(), "exec sleep 60".to_string()]),
                cwd: None,
                cols: None,
                rows: None,
                env: None,
            },
            Some(ws.path()),
        )
        .unwrap_or_else(|err| panic!("C22: fill terminal_open #{i} failed: {err}"));
        cleanup.terminal_ids.push(open.terminal_id);
    }

    // 2) 空位仅剩 1 个：8 个线程经 Barrier 同时进入，仅 1 个能拿到空位；
    //    任何在 post-spawn 校验处失败返回 Err 的线程，必须已经 kill+wait 其子进程。
    const RACERS: usize = 8;
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(RACERS));
    let mut handles = Vec::with_capacity(RACERS);
    for i in 0..RACERS {
        let barrier = std::sync::Arc::clone(&barrier);
        let ws_path = ws.path().to_path_buf();
        handles.push(std::thread::spawn(move || {
            let marker = ws_path.join(format!("attempt-{i}.pid"));
            let script = format!("echo $$ > '{}'; exec sleep 60", marker.display());
            barrier.wait();
            let result = terminal_open_with_workspace_root(
                TerminalOpenArgs {
                    command: Some("sh".to_string()),
                    args: Some(vec!["-c".to_string(), script]),
                    cwd: None,
                    cols: None,
                    rows: None,
                    env: None,
                },
                Some(&ws_path),
            );
            (i, result)
        }));
    }

    let mut successes: Vec<(usize, String)> = Vec::new();
    let mut failures: Vec<(usize, String)> = Vec::new();
    for handle in handles {
        let (i, result) = handle.join().expect("C22: racer thread panicked");
        match result {
            Ok(open) => successes.push((i, open.terminal_id)),
            Err(err) => failures.push((i, err)),
        }
    }
    for (_, id) in &successes {
        cleanup.terminal_ids.push(id.clone());
    }

    assert_eq!(
        successes.len(),
        1,
        "C22: 仅剩 1 个空位时并发 8 个 open 应恰好 1 个成功，实际成功 {} / 失败 {}",
        successes.len(),
        failures.len()
    );
    assert_eq!(
        failures.len(),
        RACERS - 1,
        "C22: 其余 {} 个并发 open 必须返回 Err",
        RACERS - 1
    );

    // 给子进程写 marker 留出短窗口（被立即 kill 的修复路径可能没写成 marker）。
    let _ = wait_for_condition(
        Duration::from_millis(800),
        Duration::from_millis(20),
        || (0..RACERS).all(|i| ws.path().join(format!("attempt-{i}.pid")).exists()),
    );

    // 失败者若已 spawn（marker 存在并带 pid），在 Err 返回后必须已 kill+reap。
    let all_failed_reaped =
        wait_for_condition(Duration::from_secs(2), Duration::from_millis(20), || {
            failures.iter().all(|(i, _)| {
                match std::fs::read_to_string(ws.path().join(format!("attempt-{i}.pid"))) {
                    Ok(text) => match text.trim().parse::<u32>() {
                        Ok(pid) => !pid_is_alive(pid),
                        Err(_) => true,
                    },
                    Err(_) => true,
                }
            })
        });
    let leaked_evidence: Vec<(usize, String, String)> = failures
        .iter()
        .map(|(i, err)| {
            let pid = std::fs::read_to_string(ws.path().join(format!("attempt-{i}.pid")))
                .unwrap_or_default();
            (*i, err.clone(), pid.trim().to_string())
        })
        .collect();
    assert!(
            all_failed_reaped,
            "C22: terminal_open 返回 Err 前未 kill+wait 已 spawn 的子进程；failures(attempt,err,marker_pid)={leaked_evidence:?}"
        );

    // 3) 已占满 MAX 后再 open：直接 Err 且不得 spawn 新子进程。
    let marker_full = ws.path().join("attempt-full.pid");
    let full_result = terminal_open_with_workspace_root(
        TerminalOpenArgs {
            command: Some("sh".to_string()),
            args: Some(vec![
                "-c".to_string(),
                format!("echo $$ > '{}'; exec sleep 60", marker_full.display()),
            ]),
            cwd: None,
            cols: None,
            rows: None,
            env: None,
        },
        Some(ws.path()),
    );
    assert!(
        full_result.is_err(),
        "C22: 占满 MAX_ACTIVE_TERMINALS 后 open 必须返回 Err，实际 Ok"
    );
    let marker_appeared = wait_for_condition(
        Duration::from_millis(300),
        Duration::from_millis(20),
        || marker_full.exists(),
    );
    assert!(
        !marker_appeared,
        "C22: 返回 Err 的 open 仍 spawn 了子进程（marker 文件出现）"
    );
    cleanup.close_all();
}

#[cfg(not(unix))]
#[test]
fn c22_terminal_open_over_limit_kills_and_reaps_spawned_child_before_err_platform_skip_evidence() {
    assert!(!cfg!(unix), "C22: 本跳过分支仅适用于非 Unix 宿主");
    let terminal_src =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/terminal.rs"))
            .expect("read src/terminal.rs");
    assert!(
        terminal_src.contains("ReservedTerminalSlot"),
        "C22 跳过依据丢失：terminal.rs 未实现 spawn 前名额预留（防超限泄漏）"
    );
    assert!(
        terminal_src.contains("MAX_ACTIVE_TERMINALS"),
        "C22 跳过依据丢失：terminal.rs 未保留并发上限常量"
    );
}

// ---------------------------------------------------------------------------
// C23：apply_patch 修改分支 new_rel 与 old_rel 同口径校验
// ---------------------------------------------------------------------------

#[test]
fn c23_apply_patch_modify_branch_validates_new_rel_like_old_rel() {
    let base = TempDirGuard::new("c23");
    let victim = base.path().join("victim.txt");
    std::fs::write(&victim, "original\n").expect("write victim.txt");

    let escape_target =
        std::env::temp_dir().join(format!("pony-c23-escape-{}.txt", uuid::Uuid::new_v4()));
    let _ = std::fs::remove_file(&escape_target);
    let patch = format!(
        "--- a/victim.txt\n+++ {}\n@@ -1,1 +1,1 @@\n-original\n+modified\n",
        escape_target.display()
    );

    let result = pony_tools::patch::apply_patch(pony_tools::patch::ApplyPatchArgs {
        patch,
        cwd: Some(base.path().display().to_string()),
    });

    let escaped_created = escape_target.exists();
    let victim_after = std::fs::read_to_string(&victim).unwrap_or_default();
    let _ = std::fs::remove_file(&escape_target);

    assert!(
        result.is_err(),
        "C23: 修改分支 new_rel 使用绝对路径逃逸（+++ {}）必须返回 Err，实际 {:?}",
        escape_target.display(),
        result
    );
    assert!(
        !escaped_created,
        "C23: 被拒绝的修改补丁仍在工作区外创建了文件 {}",
        escape_target.display()
    );
    assert_eq!(
        victim_after, "original\n",
        "C23: 被拒绝的修改补丁改写了工作区内目标文件"
    );
}

// ---------------------------------------------------------------------------
// C24：apply_patch 新建分支父目录不存在时符号链接逃逸拒绝
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn c24_apply_patch_create_branch_rejects_symlink_parent_escape() {
    use std::os::unix::fs::symlink;

    let base = TempDirGuard::new("c24");
    let ws = base.path().join("ws");
    let outside = base.path().join("outside");
    std::fs::create_dir_all(&ws).expect("create ws");
    // outside 为已存在的越界目录（模拟 /outside）：符号链接 ws/link -> outside。
    std::fs::create_dir_all(&outside).expect("create outside");
    symlink(&outside, ws.join("link")).expect("create symlink ws/link -> outside");

    let patch = "--- /dev/null\n+++ b/link/a/b.txt\n@@ -0,0 +1,1 @@\n+leak\n";
    let result = pony_tools::patch::apply_patch(pony_tools::patch::ApplyPatchArgs {
        patch: patch.to_string(),
        cwd: Some(ws.display().to_string()),
    });

    let escaped_dir_exists = outside.join("a").exists();
    let escaped_file_exists = outside.join("a").join("b.txt").exists();

    assert!(
        result.is_err(),
        "C24: 父目录不存在的符号链接逃逸（b/link/a/b.txt）必须返回 Err，实际 {:?}",
        result
    );
    assert!(
            !escaped_dir_exists && !escaped_file_exists,
            "C24: 符号链接逃逸在 workspace 外创建了目录/文件（outside/a exists={escaped_dir_exists}, outside/a/b.txt exists={escaped_file_exists}）"
        );
}

#[cfg(not(unix))]
#[test]
fn c24_apply_patch_create_branch_rejects_symlink_parent_escape_platform_skip_evidence() {
    assert!(!cfg!(unix), "C24: 本跳过分支仅适用于非 Unix 宿主");
    let patch_src =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/patch.rs"))
            .expect("read src/patch.rs");
    assert!(
        patch_src.contains("resolve_contained_target"),
        "C24 跳过依据丢失：patch.rs 未提供父目录逐级 canonical 校验函数"
    );
    assert!(
        patch_src.contains("canonicalize"),
        "C24 跳过依据丢失：patch.rs 未做 canonicalize 边界校验"
    );
}

// ---------------------------------------------------------------------------
// C25：插件 sidecar 启动走统一环境封装（代理 userinfo 剥离）
// ---------------------------------------------------------------------------

#[test]
fn c25_plugin_sidecar_uses_unified_child_env_wrapper() {
    let _env_lock = pony_test_support::env_lock();

    // 行为断言（Unix）：真实启动一个假的 sidecar 脚本（非真实插件 sidecar），
    // 读取其子进程环境 dump，断言 HTTP_PROXY 的 userinfo 被剥离。
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let env_guard = EnvVarGuard::apply(&[("HTTP_PROXY", "http://user:pass@proxy.local:8080")]);
        let root = TempDirGuard::new("c25");
        let root_canonical = root
            .path()
            .canonicalize()
            .expect("canonicalize plugin root");
        let dump_path = root_canonical.join("child_env.dump");
        let script_path = root_canonical.join("sidecar_env_dump.sh");
        std::fs::write(&script_path, "#!/bin/sh\n/usr/bin/env > \"$1\"\n")
            .expect("write sidecar probe script");
        let mut perms = std::fs::metadata(&script_path)
            .expect("stat sidecar probe")
            .permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script_path, perms).expect("chmod sidecar probe");

        let record = pony_tools::plugin_host::bundle::InstalledPluginRecord {
            name: "c25-env-probe".to_string(),
            version: "0.0.0".to_string(),
            enabled: true,
            installed_at_ms: 0,
            canonical_root: root_canonical.display().to_string(),
            manifest_sha256: "0".repeat(64),
            bundle_ext_sha256: None,
            executable_rel_path: None,
            executable_args: Vec::new(),
            executable_sha256: None,
            sidecar: Some(pony_tools::plugin_host::bundle::PluginSidecarSpec {
                command: "sidecar_env_dump.sh".to_string(),
                args: vec![dump_path.display().to_string()],
                health_url: None,
                port: None,
                auto_start: false,
            }),
            sidecar_sha256: None,
            ui_slots: Vec::new(),
        };

        let manager = pony_tools::plugin_host::PluginSidecarManager::new();
        let status = manager
            .start_for_record(&record)
            .expect("C25: start_for_record should spawn probe sidecar");

        let dump_ready =
            wait_for_condition(Duration::from_secs(5), Duration::from_millis(20), || {
                std::fs::metadata(&dump_path)
                    .map(|meta| meta.len() > 0)
                    .unwrap_or(false)
            });
        let dumped = std::fs::read_to_string(&dump_path).unwrap_or_default();
        let _ = manager.stop_plugin(&record.name);
        drop(env_guard);

        assert!(
            dump_ready,
            "C25: 假 sidecar 未产出环境 dump（pid={}），无法验证子进程环境",
            status.pid
        );
        assert!(
            dumped.contains("PONY_PLUGIN_NAME=c25-env-probe"),
            "C25: 环境 dump 缺少 PONY_PLUGIN_NAME（未真实走 spawn 路径）"
        );
        assert!(
            !dumped.contains("user:pass"),
            "C25: HTTP_PROXY 的 userinfo（user:pass）泄漏进 sidecar 子进程环境"
        );
    }

    // 源码级契约断言（所有平台）：loader 不得再手写 `for key in ENV_ALLOWLIST` 循环，
    // 必须走 capability 的统一环境封装（apply_child_env / child_env）。
    let loader_src = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("src/plugin_host/loader.rs"),
    )
    .expect("read src/plugin_host/loader.rs");
    assert!(
        !loader_src.contains("for key in ENV_ALLOWLIST"),
        "C25: plugin_host/loader.rs 仍手写 `for key in ENV_ALLOWLIST` 环境循环（未走统一封装）"
    );
    assert!(
        loader_src.contains("apply_child_env(") || loader_src.contains("child_env("),
        "C25: plugin_host/loader.rs 未调用 capability::apply_child_env / child_env"
    );
}
