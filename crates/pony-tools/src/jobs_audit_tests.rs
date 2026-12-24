//! Issue #2 & #3 后台作业生命周期与活跃作业快照回归测试（独立文件，避免 jobs.rs 超出 3000 行门禁）。

use super::*;
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
#[test]
fn audit_issue2_job_kill_graceful_sigterm_and_detached_grandchild_cleanup() {
    let dir = std::env::temp_dir().join(format!("pony-jobs-kill-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("create tempdir");

    // 1. Graceful SIGTERM: traps TERM, kills child, creates sentinel, exits promptly (< 1.5s)
    let sentinel = dir.join("term_received");
    let ready = dir.join("ready");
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
