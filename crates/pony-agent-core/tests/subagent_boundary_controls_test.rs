use pony_agent_core::agent::orchestration::{
    drive_teammate_turn_in, send_message_in_workspace, spawn_teammate_in_workspace_with_provider_as,
    subagent_in_workspace_with_context, MessageDeliveryMode, SendMessageArgs, SpawnTeammateArgs,
    SubagentArgs, TeamCaller,
};
use pony_agent_core::agent::runtime::ToolSurfacePolicy;
use pony_agent_core::agent::subagent_runtime::{
    enter_active_subagent_scope, enter_subagent_depth, SubagentRunOutcome, SubagentRunRequest,
    SubagentRuntimeScope, SubagentTurnEngine, SUBAGENT_RECURSION_DEPTH_LIMIT,
    DEFAULT_SUBAGENT_DENIED_TOOLS,
};
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug)]
struct CapturedSubagentRequest {
    write_scopes: Option<Vec<String>>,
    allowed_tools: Option<Vec<String>>,
    denied_tools: Option<Vec<String>>,
}

struct CapturingEngine {
    captured: Arc<Mutex<Vec<CapturedSubagentRequest>>>,
}

impl SubagentTurnEngine for CapturingEngine {
    fn run_turn(&self, _prompt: &str, _timeout_ms: u64) -> Result<SubagentRunOutcome, String> {
        Ok(SubagentRunOutcome {
            final_text: "ok".to_string(),
            session_id: "captured-session".to_string(),
        })
    }

    fn run_turn_request(
        &self,
        request: &SubagentRunRequest<'_>,
    ) -> Result<SubagentRunOutcome, String> {
        self.captured.lock().unwrap().push(CapturedSubagentRequest {
            write_scopes: request.write_scopes.map(|s| s.to_vec()),
            allowed_tools: request.allowed_tools.map(|s| s.to_vec()),
            denied_tools: request.denied_tools.map(|s| s.to_vec()),
        });
        Ok(SubagentRunOutcome {
            final_text: "ok".to_string(),
            session_id: request
                .session_id
                .unwrap_or("captured-session")
                .to_string(),
        })
    }
}

#[test]
fn tool_surface_policy_matches_canonical_and_model_names_and_denied_wins() {
    let policy = ToolSurfacePolicy {
        allowed_tools: Some(vec!["Read".to_string(), "Write".to_string(), "subagent".to_string()]),
        denied_tools: vec!["workspace_write_file".to_string(), "Subagent".to_string()],
    };
    assert!(policy.is_allowed("Read"));
    assert!(policy.is_allowed("workspace_read_file"));
    assert!(!policy.is_allowed("Write"), "denied canonical name must block model name");
    assert!(!policy.is_allowed("workspace_write_file"));
    assert!(!policy.is_allowed("subagent"), "denied_tools must override allowed_tools");
    assert!(!policy.is_allowed("Run"), "unlisted tool must be blocked when allowed_tools is Some");
}

#[test]
fn subagent_recursion_denied_when_already_at_max_depth() {
    let scope = Arc::new(SubagentRuntimeScope::new(Some(4)));
    let captured = Arc::new(Mutex::new(Vec::new()));
    scope.set_engine(Arc::new(CapturingEngine {
        captured: Arc::clone(&captured),
    }));
    let _scope_guard = enter_active_subagent_scope(scope);
    let _depth_guard = enter_subagent_depth(SUBAGENT_RECURSION_DEPTH_LIMIT);

    let err = subagent_in_workspace_with_context(
        SubagentArgs {
            prompt: "nested task".to_string(),
            description: "nested".to_string(),
            run_in_background: Some(false),
            fork_from: None,
        resume_subagent_id: None,
        fork_context: Some(false),
            provider_id: None,
            model_id: None,
            write_scopes: None,
            allowed_tools: None,
            use_worktree: None,
            timeout_ms: None,
            model: None,
            tier: None,
            required_capabilities: None,
            reasoning_effort: None, preset: None,
            timeout: None,
            external_agent: None,
            name: None,
            role: None,
        },
        None,
        None,
        None,
        None,
    )
    .expect_err("nested subagent must be rejected");
    assert!(
        err.contains("subagent_recursion_denied"),
        "expected subagent_recursion_denied, got: {err}"
    );
    assert!(captured.lock().unwrap().is_empty());
}

#[test]
fn subagent_validates_write_scopes_and_forwards_policy_to_engine() {
    let scope = Arc::new(SubagentRuntimeScope::new(Some(4)));
    let captured = Arc::new(Mutex::new(Vec::new()));
    scope.set_engine(Arc::new(CapturingEngine {
        captured: Arc::clone(&captured),
    }));
    let _scope_guard = enter_active_subagent_scope(scope);

    // Invalid write scope fails fast before engine invocation
    let invalid = subagent_in_workspace_with_context(
        SubagentArgs {
            prompt: "escape".to_string(),
            description: "invalid scope".to_string(),
            run_in_background: Some(false),
            fork_from: None,
        resume_subagent_id: None,
        fork_context: Some(false),
            provider_id: None,
            model_id: None,
            write_scopes: Some(vec!["../outside".to_string()]),
            allowed_tools: None,
            use_worktree: None,
            timeout: None,
            timeout_ms: None,
            model: None,
            tier: None,
            required_capabilities: None,
            reasoning_effort: None, preset: None, external_agent: None,
 name: None,
 role: None,
        },
        None,
        None,
        None,
        None,
    )
    .expect_err("invalid write scope must fail fast");
    assert!(invalid.contains("workspace-relative"), "{invalid}");
    assert!(captured.lock().unwrap().is_empty());

    // Valid write scopes + allowed_tools are forwarded along with default denied_tools
    subagent_in_workspace_with_context(
        SubagentArgs {
            prompt: "implement".to_string(),
            description: "scoped subagent".to_string(),
            run_in_background: Some(false),
            fork_from: None,
        resume_subagent_id: None,
        fork_context: Some(false),
            provider_id: None,
            model_id: None,
            write_scopes: Some(vec!["src/core".to_string()]),
            allowed_tools: Some(vec!["Read".to_string(), "Edit".to_string()]),
            use_worktree: None,
            timeout_ms: None,
            model: None,
            tier: None,
            required_capabilities: None,
            reasoning_effort: None, preset: None,
            timeout: None,
            external_agent: None,
            name: None,
            role: None,
        },
        None,
        None,
        None,
        None,
    )
    .expect("valid scoped subagent must succeed");

    let reqs = captured.lock().unwrap();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].write_scopes, Some(vec!["src/core".to_string()]));
    assert_eq!(
        reqs[0].allowed_tools,
        Some(vec!["Read".to_string(), "Edit".to_string()])
    );
    let denied = reqs[0].denied_tools.as_ref().expect("denied_tools must be set");
    for expected in DEFAULT_SUBAGENT_DENIED_TOOLS {
        assert!(
            denied.iter().any(|item| item == expected),
            "missing default denied tool {expected}"
        );
    }
}

#[test]
fn teammate_persists_write_scopes_and_allowed_tools_across_multiple_turns() {
    let scope = Arc::new(SubagentRuntimeScope::new(Some(4)));
    let captured = Arc::new(Mutex::new(Vec::new()));
    scope.set_engine(Arc::new(CapturingEngine {
        captured: Arc::clone(&captured),
    }));
    let _scope_guard = enter_active_subagent_scope(scope);

    let unique_name = format!("scoped-teammate-{}", uuid::Uuid::new_v4());
    let spawned = spawn_teammate_in_workspace_with_provider_as(
        SpawnTeammateArgs {
            name: unique_name,
            role: Some("tester".to_string()),
            description: "scoped tester".to_string(),
            prompt: String::new(),
            context: None,
            provider_id: None,
            model_id: None,
            write_scopes: Some(vec!["tests/".to_string()]),
            allowed_tools: Some(vec!["Read".to_string(), "Write".to_string()]),
            use_worktree: None,
            model: None,
            tier: None,
            required_capabilities: None,
            reasoning_effort: None, preset: None,
            timeout: None,
            external_agent: None,
            name: None,
            role: None,
        },
        None,
        None,
        &TeamCaller::lead(),
    )
    .expect("spawn scoped teammate must succeed");

    // Turn 1 via inbox + drive_teammate_turn_in
    send_message_in_workspace(
        SendMessageArgs {
            target: spawned.member.target.clone(),
            message: "round 1".to_string(),
            mode: Some(MessageDeliveryMode::Queue),
        },
        None,
    )
    .expect("enqueue round 1");
    // Wait briefly or drive directly; since send_message auto-drives in background when engine is wired,
    // wait until captured has at least 1 entry, then send round 2 and verify both turns kept the exact scopes.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while captured.lock().unwrap().is_empty() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    if captured.lock().unwrap().is_empty() {
        let _ = drive_teammate_turn_in(&spawned.member.target, None);
    }

    send_message_in_workspace(
        SendMessageArgs {
            target: spawned.member.target.clone(),
            message: "round 2".to_string(),
            mode: Some(MessageDeliveryMode::Queue),
        },
        None,
    )
    .expect("enqueue round 2");
    let deadline2 = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while captured.lock().unwrap().len() < 2 && std::time::Instant::now() < deadline2 {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    if captured.lock().unwrap().len() < 2 {
        let _ = drive_teammate_turn_in(&spawned.member.target, None);
    }

    let reqs = captured.lock().unwrap();
    assert!(reqs.len() >= 2, "expected at least 2 turns, got {}", reqs.len());
    for req in reqs.iter() {
        assert_eq!(req.write_scopes, Some(vec!["tests/".to_string()]));
        assert_eq!(
            req.allowed_tools,
            Some(vec!["Read".to_string(), "Write".to_string()])
        );
        let denied = req.denied_tools.as_ref().expect("denied_tools must be set");
        assert!(denied.iter().any(|t| t == "subagent"));
        assert!(denied.iter().any(|t| t == "spawn_teammate"));
    }
}


#[test]
fn phase2_git_write_scope_guard_detects_run_command_bypass_and_ignores_preexisting_dirty() {
    use pony_agent_core::agent::subagent_runtime::{
        capture_git_dirty_snapshot, detect_git_write_scope_violations,
    };
    use std::process::Command;

    let repo = std::env::temp_dir().join(format!(
        "pony_phase2_git_guard_{}_{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::create_dir_all(repo.join("tests")).unwrap();
    std::fs::write(repo.join("src/lib.rs"), "pub fn a() {}\n").unwrap();
    std::fs::write(repo.join("tests/spec.rs"), "// baseline\n").unwrap();
    std::fs::write(repo.join("README.md"), "baseline\n").unwrap();

    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(&repo)
            .output()
            .expect("run git");
        assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
    };
    git(&["init", "-q"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test"]);
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "init"]);

    // Pre-existing dirty file outside scope must NOT be blamed on the subagent
    std::fs::write(repo.join("README.md"), "dirty before subagent\n").unwrap();

    let before = capture_git_dirty_snapshot(&repo).expect("git snapshot must succeed");

    // Subagent writes inside allowed scope `src` -> allowed
    std::fs::write(repo.join("src/lib.rs"), "pub fn a() -> i32 { 1 }\n").unwrap();
    let ok_violations = detect_git_write_scope_violations(&repo, &before, &["src".to_string()]);
    assert!(ok_violations.is_empty(), "expected no violations, got {:?}", ok_violations);

    // Subagent bypasses via run_command and modifies `tests/spec.rs` -> violation!
    std::fs::write(repo.join("tests/spec.rs"), "// tampered via shell!\n").unwrap();
    let violations = detect_git_write_scope_violations(&repo, &before, &["src".to_string()]);
    assert_eq!(violations, vec!["tests/spec.rs".to_string()]);

    // Strict read-only `[]` flags BOTH `src/lib.rs` and `tests/spec.rs`, but still ignores untouched README.md
    let ro_violations = detect_git_write_scope_violations(&repo, &before, &[]);
    assert_eq!(
        ro_violations,
        vec!["src/lib.rs".to_string(), "tests/spec.rs".to_string()]
    );

    let _ = std::fs::remove_dir_all(&repo);
}

#[test]
fn phase2_host_turn_engine_pre_cancelled_token_aborts_immediately() {
    use pony_agent_core::agent::subagent_runtime::HostTurnEngine;

    let engine = HostTurnEngine::new();
    let cancel = Arc::new(pony_protocol::budget::CancellationToken::new());
    cancel.cancel();

    let mut req = SubagentRunRequest::new("should abort immediately", 5_000);
    req.cancellation = Some(&cancel);
    match engine.run_turn_request(&req) {
        Err(err) => assert_eq!(err, "subagent_cancelled"),
        Ok(_) => panic!("pre-cancelled token must abort immediately"),
    }
}


#[test]
fn phase3_git_worktree_lease_isolates_edits_exports_patch_and_cleans_up() {
    use pony_agent_core::agent::subagent_runtime::GitWorktreeLease;
    use std::process::Command;

    let repo = std::env::temp_dir().join(format!(
        "pony_phase3_worktree_{}_{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(repo.join("src/lib.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();

    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(&repo)
            .output()
            .expect("run git");
        assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
    };
    git(&["init", "-q"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test"]);
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "init"]);

    let lease = GitWorktreeLease::create(&repo, "subagent-wt-test").expect("create worktree lease");
    let wt_path = lease.worktree_path().to_path_buf();
    assert!(wt_path.is_dir());

    // Edit inside isolated worktree
    std::fs::write(wt_path.join("src/lib.rs"), "pub fn v() -> i32 { 42 }\n").unwrap();

    // Main workspace remains completely untouched
    let main_content = std::fs::read_to_string(repo.join("src/lib.rs")).unwrap();
    assert_eq!(main_content, "pub fn v() -> i32 { 1 }\n");

    // Lead can inspect changed files and unified diff patch
    assert_eq!(lease.changed_files(), vec!["src/lib.rs".to_string()]);
    let patch = lease.diff_patch().expect("export worktree diff");
    assert!(patch.contains("-pub fn v() -> i32 { 1 }"));
    assert!(patch.contains("+pub fn v() -> i32 { 42 }"));

    // Cleanup removes worktree cleanly
    lease.cleanup().expect("cleanup worktree");
    assert!(!wt_path.exists());

    let _ = std::fs::remove_dir_all(&repo);
}


#[test]
fn adversarial_p0_git_mv_commit_hiding_and_worktree_drop_cleanup() {
    use pony_agent_core::agent::subagent_runtime::{
        capture_git_dirty_snapshot, detect_git_write_scope_violations, GitWorktreeLease,
    };
    use std::process::Command;

    let repo = std::env::temp_dir().join(format!(
        "pony_adv_p0_git_{}_{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::create_dir_all(repo.join("tests")).unwrap();
    std::fs::write(repo.join("src/lib.rs"), "pub fn a() {}\n").unwrap();
    std::fs::write(repo.join("tests/spec.rs"), "// spec\n").unwrap();

    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(&repo)
            .output()
            .expect("run git");
        assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
    };
    git(&["init", "-q"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test"]);
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "init"]);

    // 1) git mv tests/spec.rs src/moved.rs must still report tests/spec.rs as violation!
    let before_mv = capture_git_dirty_snapshot(&repo).unwrap();
    git(&["mv", "tests/spec.rs", "src/moved.rs"]);
    let mv_violations = detect_git_write_scope_violations(&repo, &before_mv, &["src".to_string()]);
    assert!(
        mv_violations.iter().any(|p| p == "tests/spec.rs"),
        "git mv out-of-scope source must be caught, got {:?}",
        mv_violations
    );

    // 2) git commit hiding out-of-scope change must be caught via HEAD OID diff!
    git(&["commit", "-q", "-m", "hide move"]);
    let commit_violations =
        detect_git_write_scope_violations(&repo, &before_mv, &["src".to_string()]);
    assert!(
        commit_violations.iter().any(|p| p == "tests/spec.rs"),
        "git commit hiding must be caught via HEAD diff, got {:?}",
        commit_violations
    );

    // 3) GitWorktreeLease Drop automatically removes worktree when not kept
    let dropped_path = {
        let lease = GitWorktreeLease::create(&repo, "drop-auto-clean").unwrap();
        let p = lease.worktree_path().to_path_buf();
        assert!(p.is_dir());
        p
    };
    assert!(
        !dropped_path.exists(),
        "GitWorktreeLease Drop must clean up worktree automatically"
    );

    let _ = std::fs::remove_dir_all(&repo);
}

#[test]
fn adversarial_p0_recursion_denied_for_spawn_teammate_and_workflow_and_dot_scope_rejected() {
    use pony_agent_core::agent::orchestration::{workflow, WorkflowArgs, WorkflowStep};

    let _depth_guard = enter_subagent_depth(SUBAGENT_RECURSION_DEPTH_LIMIT);

    let wf_err = workflow(WorkflowArgs {
        name: "nested-wf".to_string(),
        steps: vec![WorkflowStep {
            id: "s1".to_string(),
            action: "noop".to_string(),
            depends_on: Vec::new(),
        }],
    })
    .expect_err("nested workflow must be denied");
    assert!(wf_err.contains("subagent_recursion_denied"), "{wf_err}");

    let tm_err = spawn_teammate_in_workspace_with_provider_as(
        SpawnTeammateArgs {
            name: "nested-tm".to_string(),
            role: Some("tester".to_string()),
            description: "nested".to_string(),
            prompt: "hi".to_string(),
            context: None,
            provider_id: None,
            model_id: None,
            write_scopes: None,
            allowed_tools: None,
            use_worktree: None,
            model: None,
            tier: None,
            required_capabilities: None,
            reasoning_effort: None, preset: None,
            timeout: None,
            external_agent: None,
            name: None,
            role: None,
        },
        None,
        None,
        &TeamCaller::lead(),
    )
    .expect_err("nested spawn_teammate must be denied");
    assert!(tm_err.contains("subagent_recursion_denied"), "{tm_err}");

    drop(_depth_guard);

    // "." and Windows drive prefix must be rejected by normalize_write_scopes
    for bad in [".", "./src", "C:\\temp"] {
        let err = subagent_in_workspace_with_context(
            SubagentArgs {
                prompt: "p".to_string(),
                description: "d".to_string(),
                run_in_background: Some(false),
                fork_from: None,
        resume_subagent_id: None,
        fork_context: Some(false),
                provider_id: None,
                model_id: None,
                write_scopes: Some(vec![bad.to_string()]),
                allowed_tools: None,
                use_worktree: None,
                timeout_ms: None,
                model: None,
                tier: None,
                required_capabilities: None,
                reasoning_effort: None, preset: None,
                timeout: None,
                external_agent: None,
                name: None,
                role: None,
            },
            None,
            None,
            None,
            None,
        )
        .expect_err(&format!("bad write scope `{bad}` must be rejected"));
        assert!(err.contains("write scope"), "{err}");
    }
}

#[test]
fn detect_git_write_scope_violations_excludes_concurrent_peer_scopes_but_catches_third_party() {
    use pony_agent_core::agent::subagent_runtime::{
        capture_git_dirty_snapshot, detect_git_write_scope_violations_excluding_peers,
    };
    use std::process::Command;

    let repo = std::env::temp_dir().join(format!(
        "pony_peer_scope_test_{}_{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(repo.join("scripts")).unwrap();
    std::fs::write(repo.join("scripts/a.mjs"), "// gate\n").unwrap();
    std::fs::write(repo.join("package.json"), "{}\n").unwrap();

    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(&repo)
            .output()
            .expect("run git");
        assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
    };
    git(&["init", "-q"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test"]);
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "init"]);

    let before = capture_git_dirty_snapshot(&repo).unwrap();
    // Self modifies scripts/a.mjs (own scope), peer creates scripts/a.spec.mjs (peer scope)
    std::fs::write(repo.join("scripts/a.mjs"), "// gate updated\n").unwrap();
    std::fs::write(repo.join("scripts/a.spec.mjs"), "// peer spec\n").unwrap();

    let own = vec!["scripts/a.mjs".to_string()];
    let peer = vec!["scripts/a.spec.mjs".to_string()];
    let clean_violations =
        detect_git_write_scope_violations_excluding_peers(&repo, &before, &own, &peer);
    assert!(
        clean_violations.is_empty(),
        "concurrent peer writes within peer_scopes must not trigger false violation, got {:?}",
        clean_violations
    );

    // Third-party file outside both own and peer scopes must still be caught!
    std::fs::write(repo.join("package.json"), "{\"version\":\"9.9.9\"}\n").unwrap();
    let third_party_violations =
        detect_git_write_scope_violations_excluding_peers(&repo, &before, &own, &peer);
    assert_eq!(third_party_violations, vec!["package.json".to_string()]);

    let _ = std::fs::remove_dir_all(&repo);
}

fn test_streaming_selection(base_url: String) -> pony_agent_core::agent::config::ResolvedProviderSelection {
    use pony_agent_core::agent::config::{
        ProviderModelCapabilities, ResolvedProviderSelection, ThinkingParamPattern,
    };
    use pony_protocol::provider_types::{ProviderAuthType, ProviderProtocol};
    ResolvedProviderSelection {
        requested_name: "test-stream".to_string(),
        provider_name: "test-stream".to_string(),
        protocol: ProviderProtocol::OpenAiCompletions,
        base_url,
        auth_type: ProviderAuthType::Bearer,
        api_key_env_var: "TEST_API_KEY".to_string(),
        api_key: Some("test-key".to_string()),
        model: "test-model".to_string(),
        temperature: 0.0,
        max_output_tokens: 1024,
        reasoning_effort: None,
        reasoning_budget_tokens: None,
        capabilities: ProviderModelCapabilities {
            supports_tools: true,
            supports_streaming: true,
            ..Default::default()
        },
        thinking_param_pattern: ThinkingParamPattern::None,
    }
}

#[test]
fn host_turn_engine_uses_streaming_path_and_handles_sse_chunks() {
    use pony_agent_core::agent::subagent_runtime::HostTurnEngine;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind sse server");
    let addr = listener.local_addr().expect("local addr");
    let recorded_bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let bodies_ref = Arc::clone(&recorded_bodies);

    let sse_body = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"流式子代理\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"完成。\"}}]}\n\n",
        "data: [DONE]\n\n"
    );
    let server_handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept request");
        let mut raw = Vec::new();
        let mut buf = [0_u8; 4096];
        let mut content_length = 0usize;
        let mut header_end = None;
        loop {
            let n = stream.read(&mut buf).expect("read request");
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&buf[..n]);
            if header_end.is_none() {
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = Some(pos + 4);
                    let hdr = String::from_utf8_lossy(&raw[..pos + 4]);
                    for line in hdr.lines() {
                        if let Some(val) = line.strip_prefix("content-length:").or_else(|| line.strip_prefix("Content-Length:")) {
                            content_length = val.trim().parse().unwrap_or(0);
                        }
                    }
                }
            }
            if let Some(end) = header_end {
                if raw.len() >= end + content_length {
                    bodies_ref
                        .lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&raw[end..end + content_length]).into_owned());
                    break;
                }
            }
        }
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            sse_body.len(),
            sse_body
        );
        stream.write_all(resp.as_bytes()).expect("write sse");
        let _ = stream.flush();
    });

    let ws = std::env::temp_dir().join(format!("pony_subagent_sse_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&ws).unwrap();
    let engine = HostTurnEngine::new().with_workspace_root(Some(ws.clone()));
    let selection = test_streaming_selection(format!("http://{addr}/v1"));
    let req = SubagentRunRequest {
        prompt: "reply with ok",
        timeout_ms: 10_000,
        workspace_root: Some(&ws),
        provider_selection: Some(&selection),
        ..SubagentRunRequest::new("reply with ok", 10_000)
    };
    let outcome = engine
        .run_turn_request(&req)
        .expect("HostTurnEngine streaming SSE turn must succeed");
    server_handle.join().expect("server join");

    assert_eq!(outcome.final_text, "流式子代理完成。");
    let bodies = recorded_bodies.lock().unwrap();
    assert_eq!(bodies.len(), 1);
    let sent: serde_json::Value = serde_json::from_str(&bodies[0]).expect("request json");
    assert_eq!(
        sent.get("stream").and_then(serde_json::Value::as_bool),
        Some(true),
        "HostTurnEngine must send stream=true"
    );
    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn host_turn_engine_streaming_cancellation_aborts_inflight_sse_turn() {
    use pony_agent_core::agent::subagent_runtime::HostTurnEngine;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    use std::time::{Duration, Instant};

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind slow sse server");
    listener.set_nonblocking(true).expect("nonblocking listener");
    let addr = listener.local_addr().expect("local addr");
    let stop_server = Arc::new(AtomicBool::new(false));
    let server_stop = Arc::clone(&stop_server);
    let server_handle = std::thread::spawn(move || {
        while !server_stop.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let mut buf = [0_u8; 4096];
                    let _ = stream.read(&mut buf);
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n",
                    );
                    let _ = stream.flush();
                    // Hold connection open well past timeout_ms, polling stop_server so early
                    // client abort/timeout wakes the thread promptly without hanging join().
                    let hold_started = Instant::now();
                    while !server_stop.load(Ordering::Acquire)
                        && hold_started.elapsed() < Duration::from_secs(4)
                    {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    break;
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let ws = std::env::temp_dir().join(format!("pony_subagent_sse_cancel_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&ws).unwrap();
    let engine = HostTurnEngine::new().with_workspace_root(Some(ws.clone()));
    let selection = test_streaming_selection(format!("http://{addr}/v1"));
    let req = SubagentRunRequest {
        prompt: "hang",
        timeout_ms: 200,
        workspace_root: Some(&ws),
        provider_selection: Some(&selection),
        ..SubagentRunRequest::new("hang", 200)
    };
    let started = Instant::now();
    let result = engine.run_turn_request(&req);
    let elapsed = started.elapsed();
    stop_server.store(true, Ordering::Release);
    let _ = server_handle.join();
    let _ = std::fs::remove_dir_all(&ws);

    let err = match result {
        Err(e) => e,
        Ok(ok) => panic!("hung SSE stream must hit subagent_timeout, got final_text={}", ok.final_text),
    };
    assert!(err.starts_with("subagent_timeout"), "unexpected error: {err}");
    assert!(
        elapsed < Duration::from_secs(2),
        "cancellation took too long: {elapsed:?}"
    );
}

#[test]
fn host_turn_engine_streaming_enforces_max_tokens_budget_on_single_hop() {
    use pony_agent_core::agent::subagent_runtime::HostTurnEngine;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind sse budget server");
    let addr = listener.local_addr().expect("local addr");
    let sse_body = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"超出预算的回复\"}}],\"usage\":{\"prompt_tokens\":80,\"completion_tokens\":40,\"total_tokens\":120}}\n\n",
        "data: [DONE]\n\n"
    );
    let server_handle = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0_u8; 4096];
            let _ = stream.read(&mut buf);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse_body.len(),
                sse_body
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });

    let ws = std::env::temp_dir().join(format!("pony_subagent_max_tok_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&ws).unwrap();
    let engine = HostTurnEngine::new().with_workspace_root(Some(ws.clone()));
    let selection = test_streaming_selection(format!("http://{addr}/v1"));
    let req = SubagentRunRequest {
        prompt: "reply",
        timeout_ms: 10_000,
        workspace_root: Some(&ws),
        provider_selection: Some(&selection),
        max_tokens: Some(50),
        ..SubagentRunRequest::new("reply", 10_000)
    };
    let err = engine
        .run_turn_request(&req)
        .expect_err("failed turn returns Err carrying token_budget_exceeded");
    server_handle.join().expect("server join");

    assert!(
        err.contains("token_budget_exceeded"),
        "expected token_budget_exceeded in error, got: {err}"
    );
    let _ = std::fs::remove_dir_all(&ws);
}

// ─────────────── P0-3：写域 matcher 单源（`**` 通配）与后置检测同源 ───────────────
//
// 覆盖审计会话 `pa_01a2564b-7d84-7b30-b1c1-ae3e79e1261f` 的实证缺陷：模型按惯例写的
// `.dev-team/audit-agent-team/**` 里的 `**` 被当字面路径段、永远匹配不上，导致 teammate
// 连自己写域内的 `capability-matrix.md` / `test-receipts.md` 都被判 `write_scope_violation`。

#[test]
fn p0_trailing_recursive_wildcard_scope_is_honored_by_post_turn_detection() {
    use pony_agent_core::agent::subagent_runtime::{
        capture_git_dirty_snapshot, detect_git_write_scope_violations,
    };
    use std::process::Command;

    let repo = std::env::temp_dir().join(format!(
        "pony_p0_glob_scope_{}_{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(repo.join(".dev-team/audit-agent-team/nested")).unwrap();
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(repo.join(".dev-team/audit-agent-team/REPORT.md"), "baseline\n").unwrap();
    std::fs::write(repo.join("src/lib.rs"), "pub fn a() {}\n").unwrap();

    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(&repo)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-q"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test"]);
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "init"]);

    let scopes = vec![".dev-team/audit-agent-team/**".to_string()];
    let before = capture_git_dirty_snapshot(&repo).expect("git snapshot must succeed");

    // 写域内（含嵌套）必须放行 —— 这是审计会话里被误杀的那一类。
    std::fs::write(repo.join(".dev-team/audit-agent-team/REPORT.md"), "teammate output\n").unwrap();
    std::fs::write(
        repo.join(".dev-team/audit-agent-team/nested/deep.md"),
        "nested output\n",
    )
    .unwrap();
    let in_scope = detect_git_write_scope_violations(&repo, &before, &scopes);
    assert!(
        in_scope.is_empty(),
        "写域内文件（含 `**` 嵌套）不得判越界：{in_scope:?}"
    );

    // 写域外仍必须被检出 —— 通配不得退化成全放行。
    std::fs::write(repo.join("src/lib.rs"), "pub fn a() -> i32 { 1 }\n").unwrap();
    let out_of_scope = detect_git_write_scope_violations(&repo, &before, &scopes);
    assert_eq!(
        out_of_scope,
        vec!["src/lib.rs".to_string()],
        "写域外改动必须仍被检出"
    );

    let _ = std::fs::remove_dir_all(&repo);
}

/// P0-4：后置写域违例按**归因可信度**分级 —— 共享工作区不得硬失败。
///
/// 实证（审计会话 `pa_01a2564b-7d84-7b30-b1c1-ae3e79e1261f`）：两个 teammate 的写域都是
/// `.dev-team/audit-agent-team/**`，却因宿主会话同期改的 `package.json` / `backlog/log/…`
/// 被判 `write_scope_violation` 硬失败，Lead 只能自己 `claim(owner=lead)` 补完，任务板
/// owner 失真。归因不可证时硬失败是**把别人的改动算到队友头上**，故必须降级为告警。
///
/// 隔离 worktree 下归因确定，硬门不得被削弱（本用例同时钉住这一侧）。
#[test]
fn p0_shared_workspace_violation_downgrades_to_warning_but_isolated_stays_hard_failure() {
    use pony_agent_core::agent::subagent_runtime::{
        classify_write_scope_violation, format_shared_workspace_scope_warning,
        WorkspaceIsolation, WriteScopeViolationDisposition,
    };

    // 共享工作区：归因不可证 ⇒ 只告警，不中止 turn。
    assert_eq!(
        classify_write_scope_violation(WorkspaceIsolation::SharedWorkspace),
        WriteScopeViolationDisposition::Warning,
        "共享工作区必须降级为告警：宿主/并发改动混进同一 git 差集，归因不可证"
    );

    // 隔离 worktree：归因确定 ⇒ 维持硬失败（fail-closed 不得被削弱）。
    assert_eq!(
        classify_write_scope_violation(WorkspaceIsolation::IsolatedWorktree),
        WriteScopeViolationDisposition::HardFailure,
        "隔离 worktree 必须维持硬失败：diff 只可能来自本子智能体"
    );

    // 降级后可见性不得丢：疑似越界路径仍逐条出现在回传文本里。
    let warning = format_shared_workspace_scope_warning(
        &[".dev-team/audit-agent-team/**".to_string()],
        &["package.json".to_string(), "backlog/log/x.jsonl".to_string()],
    );
    assert!(
        warning.contains("package.json") && warning.contains("backlog/log/x.jsonl"),
        "告警必须逐条列出疑似越界路径：{warning}"
    );
    assert!(
        warning.contains("shared workspace") && warning.contains("attribution unverified"),
        "告警必须标明归因未核实，避免被读成已确认越界：{warning}"
    );
    assert!(
        !warning.contains("write_scope_violation"),
        "告警文本不得复用硬失败错误码，否则会被当成已判违规：{warning}"
    );
}
