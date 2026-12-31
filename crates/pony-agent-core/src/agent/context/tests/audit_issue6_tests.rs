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

#[test]
fn build_request_confirms_attached_images_for_vision_model_on_first_turn() {
    let builder = DefaultTurnContextBuilder;
    let provider = provider_manager(
        "deepseek-free",
        4096,
        ProviderModelCapabilities {
            context_window_tokens: Some(128_000),
            supports_tools: true,
            supports_streaming: true,
            supports_image_input: true,
            supports_reasoning: true,
            ..Default::default()
        },
    );
    let session = session_snapshot(Vec::new(), Vec::new(), None);
    let images = vec![TurnInputImage {
        data_url: "data:image/png;base64,ZmFrZV9pbWFnZV9kYXRh".to_string(),
        mime_type: "image/png".to_string(),
        name: Some("diagnostic.png".to_string()),
    }];

    let retrieved = builder.retrieve_context_state(
        "帮我看下这张截图里有什么问题",
        &images,
        None,
        &session,
        None,
        None,
    );
    let request = builder.build_request("graph-a", &provider, &retrieved, &[]);

    assert_eq!(request.images.len(), 1);
    assert!(
        request.native_messages.iter().any(|m| {
            m.get("role").and_then(|v| v.as_str()) == Some("user")
                && m.get("content")
                    .and_then(|c| c.as_array())
                    .is_some_and(|blocks| {
                        blocks
                            .iter()
                            .any(|b| b.get("type").and_then(|t| t.as_str()) == Some("image_url"))
                    })
        }),
        "native_messages must contain user message with structured image_url content block"
    );

    let developer_texts: Vec<&str> = request
        .input
        .iter()
        .filter(|m| matches!(m.role, ProviderRole::Developer))
        .map(|m| m.content.as_str())
        .collect();
    assert!(
        developer_texts
            .iter()
            .any(|t| t.contains("included directly in the current user message")),
        "vision model with attached image must be told images are attached directly"
    );
    assert!(
        developer_texts
            .iter()
            .all(|t| !t.contains("only sends text")),
        "must not inject misleading text-only disclaimer when image is attached"
    );
}
