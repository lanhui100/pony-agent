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
            fork_context: Some(false),
            provider_id: None,
            model_id: None,
            write_scopes: None,
            allowed_tools: None,
            use_worktree: None,
            timeout_ms: None,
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
            fork_context: Some(false),
            provider_id: None,
            model_id: None,
            write_scopes: Some(vec!["../outside".to_string()]),
            allowed_tools: None,
            use_worktree: None,
            timeout_ms: None,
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
            fork_context: Some(false),
            provider_id: None,
            model_id: None,
            write_scopes: Some(vec!["src/core".to_string()]),
            allowed_tools: Some(vec!["Read".to_string(), "Edit".to_string()]),
            use_worktree: None,
            timeout_ms: None,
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
                fork_context: Some(false),
                provider_id: None,
                model_id: None,
                write_scopes: Some(vec![bad.to_string()]),
                allowed_tools: None,
                use_worktree: None,
                timeout_ms: None,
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
