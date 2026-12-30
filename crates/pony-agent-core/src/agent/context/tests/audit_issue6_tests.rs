//! Issue #6 回归测试：volatile 上下文注入执行边界摘要、安全提示与活跃后台任务引导。

use super::*;

#[test]
fn audit_issue6_volatile_notes_include_execution_boundary_safety_and_active_jobs_guidance() {
    struct JobCleanupGuard {
        session_id: String,
        job_ids: Vec<String>,
    }
    impl Drop for JobCleanupGuard {
        fn drop(&mut self) {
            for job_id in self.job_ids.drain(..) {
                let _ = pony_tools::jobs::job_kill_scoped(
                    pony_tools::jobs::JobKillArgs {
                        job_id,
                        reason: Some("test cleanup".to_string()),
                    },
                    Some(&self.session_id),
                );
            }
        }
    }

    let builder = DefaultTurnContextBuilder;
    let mut session = session_snapshot(Vec::new(), Vec::new(), None);
    session.env_info = Some(EnvironmentInfo {
        cwd: "/tmp/demo-ws".to_string(),
        platform: "linux".to_string(),
        shell: Some("bash".to_string()),
        os_version: None,
        current_date: "2026-12-23".to_string(),
        timezone: Some("UTC".to_string()),
        is_git_repo: true,
        git_branch: Some("main".to_string()),
    });
    let mut retrieved =
        builder.retrieve_context_state("check status", &[], None, &session, None, None);
    retrieved.turn_context.execution_boundary_summary = Some(
        pony_tools::sandbox::execution_boundary_summary(
            &pony_tools::sandbox::HostApprovedUnsandboxedBackend::new(),
            false,
        ),
    );
    let provider = provider_manager("gpt-test", 4096, ProviderModelCapabilities::default());
    let notes = volatile_context_notes(&provider, &retrieved, &[], None, None);
    let env_line = notes
        .body
        .iter()
        .find(|line| line.starts_with("Environment: "))
        .expect("Environment line must be present");
    assert!(
        env_line.contains("Execution: Run=host-unsandboxed(approved); JobStart=host-unsandboxed."),
        "env_line={env_line}"
    );
    assert!(
        env_line.contains("Safety: before mutating live configs or services, run a read-only syntax/dry-run check or backup first, then verify health after applying."),
        "env_line={env_line}"
    );

    let sid = format!("sess-issue6-ctx-{}", uuid::Uuid::new_v4());
    let mut cleanup = JobCleanupGuard {
        session_id: sid.clone(),
        job_ids: Vec::new(),
    };
    let j1 = pony_tools::jobs::job_start_scoped(
        pony_tools::jobs::JobStartArgs {
            command: "sleep".to_string(),
            args: Some(vec!["30".to_string()]),
            cwd: None,
            timeout_ms: None,
            description: Some("first job".to_string()),
        },
        None,
        Some(&sid),
    )
    .expect("start j1");
    cleanup.job_ids.push(j1.job_id);
    let j2 = pony_tools::jobs::job_start_scoped(
        pony_tools::jobs::JobStartArgs {
            command: "sleep".to_string(),
            args: Some(vec!["30".to_string()]),
            cwd: None,
            timeout_ms: None,
            description: Some("second job".to_string()),
        },
        None,
        Some(&sid),
    )
    .expect("start j2");
    cleanup.job_ids.push(j2.job_id);

    let jobs_section =
        render_active_background_jobs_section(&sid, None).expect("active jobs section");
    assert!(
        jobs_section.contains("2 active;"),
        "jobs_section={jobs_section}"
    );
    assert!(
        jobs_section.contains("before finishing your turn, poll with `JobOutput(jobId=...)` or stop unused jobs with `JobKill(jobId=...)`"),
        "jobs_section={jobs_section}"
    );
}
