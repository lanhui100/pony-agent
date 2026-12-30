//! Wave 2 契约验收门禁测试：
//! 1. 双序全量 47 项锚定门禁（N2）：`Recipe::interactive_full()` 产出的
//!    (a) `model_tools`（定义序）与 `builtin_tools()` 47 项逐项含序相等（首项 `time_now`）；
//!    (b) `snapshot.descriptors`（产品槽位序）与 `ToolRegistrySnapshot::builtin()` 47 项逐项含序相等（首项 `workspace_run_command`）；
//! 2. 子集防漂移与 Dispatcher 物理裁剪门禁（H1/N1/N3）：遍历全部 5 个标准 `Recipe`，
//!    断言无重复 primitive、存活产品名胜者零漂移（绝不出现 `time_now -> Run`）、Dispatcher 快照物理不含禁用工具；
//! 3. 互斥模块冲突校验：`ReadOnlySubagentModule` + `FullTeamOrchestrationModule` 同装触发硬错；
//! 4. `GitReadExtensionsModule` 身份契约、`product_visible_tool_name` 遥测防误标与反注入门禁；
//! 5. M2 `allow_global_skill_symlink_escape = false` 全局根收紧测试；
//! 6. `subagent` 与 `acp_delegate` 的 `parent.narrow(&child)` 单调收紧门禁。

use std::collections::HashMap;

use pony_agent_core::agent::capabilities::{
    FullTeamOrchestrationModule, ReadOnlySubagentModule,
};
use pony_agent_core::agent::governed_executor::build_governed_executor_with_capabilities;
use pony_agent_core::agent::recipes::{ModuleId, Recipe};
use pony_agent_core::agent::subagent_runtime::{
    derive_child_execution_policy, SubagentRunRequest,
};
use pony_agent_core::agent::capabilities::intersect_acp_capabilities;
use pony_protocol::execution_policy::{
    ExecutionPolicy, HostInteraction, PermissionProfile, ToolSpecPattern,
};
use pony_protocol::tool_contract::{
    product_visible_tool_name, ToolDescriptorSource, ToolRegistrySnapshot,
};
use pony_tools::capabilities::git_read_extensions::{
    validate_git_path, validate_git_ref, GIT_READ_EXT_SOURCE_ID,
};
use pony_tools::capabilities::AgentAssembler;
use pony_tools::path_permission::trusted_skill_roots_with_policy;
use pony_tools::tools::builtin_tools;

#[test]
fn n2_dual_order_47_item_anchoring_gate_for_interactive_full() {
    let recipe = Recipe::interactive_full();
    let assembled = recipe
        .assemble()
        .expect("interactive_full recipe must assemble cleanly");

    // (a) 定义序：model_tools == builtin_tools() 47 项逐项含序相等（首项 time_now）
    let expected_defs = builtin_tools();
    assert_eq!(expected_defs.len(), 47, "frozen builtin count must be 47");
    let assembled_model_names: Vec<&str> = assembled.model_tools.iter().map(|d| d.name).collect();
    let expected_model_names: Vec<&str> = expected_defs.iter().map(|d| d.name).collect();
    assert_eq!(
        assembled_model_names, expected_model_names,
        "interactive_full model_tools must preserve exact 47-item definition order"
    );
    assert_eq!(assembled_model_names[0], "time_now");

    // (b) 产品槽位序：snapshot.descriptors == ToolRegistrySnapshot::builtin() 47 项逐项含序相等（首项 workspace_run_command）
    let golden_snapshot = ToolRegistrySnapshot::builtin().expect("builtin snapshot must validate");
    assert_eq!(golden_snapshot.descriptors.len(), 47);
    assert_eq!(assembled.snapshot.descriptors.len(), 47);
    assert_eq!(
        assembled.snapshot.descriptors[0].identity.primitive_name,
        "workspace_run_command"
    );

    for (actual, expected) in assembled
        .snapshot
        .descriptors
        .iter()
        .zip(golden_snapshot.descriptors.iter())
    {
        assert_eq!(actual.identity, expected.identity);
        assert_eq!(actual.exposure, expected.exposure);
        assert_eq!(actual.kind, expected.kind);
        assert_eq!(actual.aliases, expected.aliases);
    }
    assert_eq!(assembled.snapshot.snapshot_id, "recipe:interactive_full@v1");
}

#[test]
fn h1_n1_n3_all_five_recipes_prevent_winner_drift_and_physically_prune_dispatcher() {
    let golden = ToolRegistrySnapshot::builtin().expect("builtin snapshot");
    let golden_by_primitive: HashMap<&str, (&str, _)> = golden
        .descriptors
        .iter()
        .map(|d| {
            (
                d.identity.primitive_name.as_str(),
                (d.identity.model_name.as_str(), d.exposure.clone()),
            )
        })
        .collect();

    for recipe in Recipe::all_standard() {
        let assembled = recipe
            .assemble()
            .unwrap_or_else(|err| panic!("recipe `{}` failed to assemble: {err}", recipe.id));

        // 1. 任何存活内建工具的 model_name 与 exposure 必须与全量 47 项逐字一致（绝无 Run -> time_now 漂移）
        for desc in &assembled.snapshot.descriptors {
            if desc.identity.source == ToolDescriptorSource::Builtin {
                let (expected_model_name, expected_exposure) = golden_by_primitive
                    .get(desc.identity.primitive_name.as_str())
                    .expect("builtin primitive must exist in golden");
                assert_eq!(
                    desc.identity.model_name.as_str(),
                    *expected_model_name,
                    "winner drift detected in recipe `{}` for primitive `{}`",
                    recipe.id,
                    desc.identity.primitive_name
                );
                assert_eq!(
                    &desc.exposure, expected_exposure,
                    "exposure drift detected in recipe `{}` for primitive `{}`",
                    recipe.id, desc.identity.primitive_name
                );
            }
        }

        // 2. 通过 build_governed_executor_with_capabilities 构造 Dispatcher，确认快照物理裁剪
        let executor = build_governed_executor_with_capabilities(
            None,
            None,
            None,
            None,
            &assembled,
        );
        let dispatcher_snapshot = executor.dispatcher().registry();
        assert_eq!(
            dispatcher_snapshot.snapshot_id,
            format!("recipe:{}@v1", recipe.id)
        );
        let dispatcher_primitives: Vec<&str> = dispatcher_snapshot
            .descriptors
            .iter()
            .map(|d| d.identity.primitive_name.as_str())
            .collect();

        if !recipe.has_module(ModuleId::Shell) {
            assert!(!dispatcher_primitives.contains(&"workspace_run_command"));
            // 显式断言 time_now 在无 Shell 配方中绝未被提升为 ModelVisible 的 Run 胜者（H1/N1）
            let time_now = dispatcher_snapshot
                .descriptors
                .iter()
                .find(|d| d.identity.primitive_name == "time_now")
                .expect("CoreUtility mounts time_now");
            assert_eq!(
                time_now.exposure,
                pony_protocol::tool_contract::ToolExposure::Internal
            );
            assert!(
                !dispatcher_snapshot.descriptors.iter().any(|d| {
                    d.identity.model_name == "Run"
                        && d.exposure == pony_protocol::tool_contract::ToolExposure::ModelVisible
                }),
                "recipe `{}` without Shell must not expose any ModelVisible `Run` winner",
                recipe.id
            );
        }
        if !recipe.has_module(ModuleId::FsWrite) {
            assert!(!dispatcher_primitives.contains(&"workspace_write_file"));
            assert!(!dispatcher_primitives.contains(&"workspace_edit_file"));
        }
        if !recipe.has_module(ModuleId::Todo) {
            assert!(!dispatcher_primitives.contains(&"todo_write"));
            assert!(!dispatcher_primitives.contains(&"todo_list"));
        }
        if !recipe.has_module(ModuleId::AskUser) {
            assert!(!dispatcher_primitives.contains(&"ask_user"));
        }
        if !recipe.has_module(ModuleId::PlanMode) {
            assert!(!dispatcher_primitives.contains(&"plan_control"));
        }
        if !recipe.has_module(ModuleId::AcpDelegate) {
            assert!(!dispatcher_primitives.contains(&"acp_delegate"));
        }
        if recipe.has_module(ModuleId::GitReadExtensions) {
            assert!(dispatcher_primitives.contains(&"git_read_log"));
            assert!(dispatcher_primitives.contains(&"git_read_show"));
            assert!(dispatcher_primitives.contains(&"git_read_status"));
            assert!(dispatcher_primitives.contains(&"git_read_rev_parse"));
            assert!(dispatcher_primitives.contains(&"git_read_merge_base"));
        } else {
            assert!(!dispatcher_primitives.contains(&"git_read_log"));
        }
    }
}

#[test]
fn duplicate_primitive_across_conflicting_modules_is_rejected_at_assembly_time() {
    let policy = ExecutionPolicy::non_interactive(PermissionProfile::ReadOnly);
    let ro = ReadOnlySubagentModule;
    let full = FullTeamOrchestrationModule;
    let err = AgentAssembler::assemble("conflict_test", &policy, &[&ro, &full])
        .expect_err("mounting both ReadOnlySubagent and FullTeamOrchestration must fail");
    assert!(
        err.contains("duplicate builtin primitive") && err.contains("subagent"),
        "unexpected error: {err}"
    );
}

#[test]
fn git_read_extensions_identity_telemetry_and_injection_guards() {
    let assembled = Recipe::headless_readonly()
        .assemble()
        .expect("headless_readonly must assemble");
    let git_ext_descriptors: Vec<_> = assembled
        .snapshot
        .descriptors
        .iter()
        .filter(|d| d.identity.source == ToolDescriptorSource::Dynamic)
        .collect();
    assert_eq!(git_ext_descriptors.len(), 5);

    for desc in &git_ext_descriptors {
        assert!(desc.identity.descriptor_id.starts_with("dynamic:git_read:"));
        assert_eq!(desc.handler_provenance.source_id, GIT_READ_EXT_SOURCE_ID);
        assert_ne!(desc.handler_provenance.source_id, "builtin-tools");
        // 遥测防误标：product_visible_tool_name 必须原样透传动态名，绝不落回 "Run"
        assert_eq!(
            product_visible_tool_name(&desc.identity.model_name),
            desc.identity.model_name
        );
        assert_ne!(product_visible_tool_name(&desc.identity.model_name), "Run");
    }

    // 反注入校验
    assert!(validate_git_ref("--output=/tmp/evil").is_err());
    assert!(validate_git_ref("-ccore.pager=sh").is_err());
    assert!(validate_git_ref("--ext-diff").is_err());
    assert!(validate_git_ref("HEAD").is_ok());
    assert!(validate_git_path("../secret").is_err());
    assert!(validate_git_path("/etc/passwd").is_err());
    assert!(validate_git_path("crates/pony-tools/src/lib.rs").is_ok());
}

#[test]
fn m2_allow_global_skill_symlink_escape_false_tightens_global_roots() {
    let roots_strict = trusted_skill_roots_with_policy(None, false);
    for root in &roots_strict {
        assert!(
            !root.allow_symlink_escape,
            "when allow_global_skill_symlink_escape=false, global root {:?} must not allow symlink escape",
            root.root
        );
    }
    let roots_permissive = trusted_skill_roots_with_policy(None, true);
    assert!(
        roots_permissive.iter().all(|r| r.allow_symlink_escape),
        "when allow_global_skill_symlink_escape=true, global roots preserve legacy escape behavior"
    );
}

#[test]
fn subagent_and_acp_delegate_enforce_monotonic_policy_narrowing() {
    let parent_ro = ExecutionPolicy {
        interaction: HostInteraction::NonInteractive,
        profile: PermissionProfile::ReadOnly,
        allowed_tools: Some(vec![
            ToolSpecPattern::tool_name("Read"),
            ToolSpecPattern::tool_name("Search"),
        ]),
        disallowed_tools: vec![ToolSpecPattern::tool_name("Run")],
        allowed_skills: None,
        disallowed_skills: Vec::new(),
        allow_global_skill_symlink_escape: false,
        budget: Default::default(),
    };

    // 子智能体即使请求 WorkspaceWrite（无 write_scopes 限制），经 parent.narrow(&child) 后仍锁定 ReadOnly + NonInteractive
    let mut req = SubagentRunRequest::new("audit diff", 30_000);
    req.parent_execution_policy = Some(&parent_ro);
    let child = derive_child_execution_policy(&req, None, Some(8), Some(50_000));
    assert_eq!(child.interaction, HostInteraction::NonInteractive);
    assert_eq!(child.profile, PermissionProfile::ReadOnly);
    assert!(!child.allow_global_skill_symlink_escape);
    assert!(child.is_tool_disallowed("Run", "workspace_run_command", "builtin:workspace_run_command"));

    // ACP delegate：父级 ReadOnly 时强制关闭 terminal，保留只读 fs
    let (fs_ok, term_ok) = intersect_acp_capabilities(true, true, Some(&parent_ro));
    assert!(fs_ok);
    assert!(!term_ok);

    // 若父级同时禁用 Read，则 fs 亦被关闭
    let mut parent_no_read = parent_ro.clone();
    parent_no_read
        .disallowed_tools
        .push(ToolSpecPattern::tool_name("Read"));
    let (fs_ok2, term_ok2) = intersect_acp_capabilities(true, true, Some(&parent_no_read));
    assert!(!fs_ok2);
    assert!(!term_ok2);
}

struct TempDirGuard(std::path::PathBuf);
impl TempDirGuard {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "pony-wave2-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
    fn path(&self) -> &std::path::Path {
        &self.0
    }
}
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn acp_readonly_fs_handler_rejects_write_text_file_and_capabilities_for_handlers_disables_write() {
    use pony_agent_core::acp::client::FsHandler;
    use pony_agent_core::acp::handlers::WorkspaceFsHandler;
    use pony_agent_core::agent::capabilities::intersect_acp_capabilities_detailed;
    use pony_protocol::acp_protocol::WriteTextFileRequest;
    use pony_tools::path_permission::{AuthorizeStore, PathPurpose};
    use std::sync::Arc;

    let parent_ro = ExecutionPolicy::non_interactive(PermissionProfile::ReadOnly);
    let (fs_read, fs_write, term) = intersect_acp_capabilities_detailed(true, true, Some(&parent_ro));
    assert!(fs_read, "ReadOnly allows fs read");
    assert!(!fs_write, "ReadOnly must disable fs write");
    assert!(!term, "ReadOnly must disable terminal");

    let mut parent_no_write = ExecutionPolicy::non_interactive(PermissionProfile::WorkspaceWrite);
    parent_no_write
        .disallowed_tools
        .push(ToolSpecPattern::tool_name("Write"));
    let (fs_read2, fs_write2, _term2) =
        intersect_acp_capabilities_detailed(true, true, Some(&parent_no_write));
    assert!(fs_read2);
    assert!(!fs_write2, "disallowed Write must disable fs write");

    let tmp = TempDirGuard::new("acp-ro");
    let handler = WorkspaceFsHandler::new(
        tmp.path().to_path_buf(),
        Arc::new(AuthorizeStore::default()),
        PathPurpose::Read,
    )
    .with_allow_write(false)
    .with_global_skill_symlink_escape(false);
    assert!(!handler.allows_write());

    let res = handler.write_text_file(&WriteTextFileRequest {
        session_id: "s1".to_string(),
        path: tmp.path().join("pwn.txt").display().to_string(),
        content: "should-not-write".to_string(),
    });
    assert!(res.is_err(), "read-only WorkspaceFsHandler must reject write_text_file");
    assert!(
        !tmp.path().join("pwn.txt").exists(),
        "file must not be created when write is rejected"
    );
}

#[test]
fn policy_hook_allow_cannot_bypass_subsequent_hook_deny_or_path_gate() {
    use pony_tools::capabilities::builtin::FsReadModule;
    use pony_tools::capabilities::{
        AgentAssembler, CapabilityCategory, CapabilityModule, PolicyEvalContext, PolicyHook,
    };
    use pony_tools::dispatcher::DispatchContext;
    use pony_tools::governed_executor::{
        build_governed_executor_with_capabilities, GovernedRouterHooks,
    };
    use pony_tools::dispatcher::{PermissionDecision, PermissionVerdict};
    use pony_tools::tools::ToolExecutor;
    use std::sync::Arc;

    #[derive(Debug)]
    struct AlwaysAllowHook;
    impl PolicyHook for AlwaysAllowHook {
        fn id(&self) -> &'static str {
            "test_always_allow"
        }
        fn evaluate(&self, _ctx: &PolicyEvalContext<'_>) -> Option<PermissionDecision> {
            Some(PermissionDecision {
                verdict: PermissionVerdict::Allow,
                decision_source: "test_allow_hook".to_string(),
                reason: None,
            })
        }
    }

    #[derive(Debug)]
    struct AlwaysDenyHook;
    impl PolicyHook for AlwaysDenyHook {
        fn id(&self) -> &'static str {
            "test_always_deny"
        }
        fn evaluate(&self, _ctx: &PolicyEvalContext<'_>) -> Option<PermissionDecision> {
            Some(PermissionDecision {
                verdict: PermissionVerdict::Deny,
                decision_source: "test_deny_hook".to_string(),
                reason: Some("blocked by second hook".to_string()),
            })
        }
    }

    struct HookPairModule;
    impl CapabilityModule for HookPairModule {
        fn id(&self) -> &'static str {
            "test_hook_pair"
        }
        fn category(&self) -> CapabilityCategory {
            CapabilityCategory::Overlay
        }
        fn register(&self, _ctx: &mut pony_tools::capabilities::AssemblyContext<'_>) {}
        fn policy_hooks(&self, _policy: &ExecutionPolicy) -> Vec<Arc<dyn PolicyHook>> {
            vec![Arc::new(AlwaysAllowHook), Arc::new(AlwaysDenyHook)]
        }
    }

    let policy = ExecutionPolicy::non_interactive(PermissionProfile::ReadOnly);
    let assembled = AgentAssembler::assemble(
        "test_hook_monotonic",
        &policy,
        &[&FsReadModule, &HookPairModule],
    )
    .expect("assemble");

    let tmp = TempDirGuard::new("hook-mono");
    let target = tmp.path().join("hello.txt");
    std::fs::write(&target, "hello").expect("write");

    let executor = build_governed_executor_with_capabilities(
        Some(tmp.path().to_path_buf()),
        None,
        None,
        None,
        GovernedRouterHooks::default(),
        &assembled,
    );

    let dc = DispatchContext {
        session_id: Some("s-hook".to_string()),
        workspace_root: Some(tmp.path().display().to_string()),
        execution_policy: Some(policy),
        ..Default::default()
    };
    let res = executor.execute_with_context(
        &pony_tools::tools::ToolCall {
            call_id: Some("c1".to_string()),
            name: "workspace_read_file".to_string(),
            arguments: serde_json::json!({"path": "hello.txt"}),
            plan: None,
        },
        &pony_tools::tools::ToolExecutionContext {
            workspace_root: Some(tmp.path().to_path_buf()),
            session_id: Some("s-hook".to_string()),
            dispatch_context: Some(dc),
            ..Default::default()
        },
    );
    assert_ne!(
        res.status, "ok",
        "Allow hook must NEVER short-circuit a subsequent Deny hook; got: {:?}",
        res
    );
}

#[test]
fn git_read_extension_blocks_pathspec_magic_and_truncates_large_output() {
    use pony_tools::capabilities::git_read_extensions::validate_git_path;
    use pony_tools::dispatcher::DispatchContext;
    use pony_tools::governed_executor::{
        build_governed_executor_with_capabilities, GovernedRouterHooks,
    };
    use pony_tools::tools::ToolExecutor;
    use std::process::Command;

    assert!(validate_git_path(":(top)../outside").is_err());
    assert!(validate_git_path(":!secret").is_err());

    let tmp = TempDirGuard::new("git-ext");
    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(tmp.path())
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init", "-q"]);
    let big_content = "A".repeat(128 * 1024);
    std::fs::write(tmp.path().join("big.txt"), &big_content).expect("write big.txt");
    run_git(&["add", "big.txt"]);
    run_git(&["commit", "-q", "-m", "initial big commit"]);

    let recipe = Recipe::headless_readonly();
    let assembled = recipe.assemble().expect("assemble");
    let executor = build_governed_executor_with_capabilities(
        Some(tmp.path().to_path_buf()),
        None,
        None,
        None,
        GovernedRouterHooks::default(),
        &assembled,
    );

    let dc = DispatchContext {
        session_id: Some("s-git".to_string()),
        workspace_root: Some(tmp.path().display().to_string()),
        execution_policy: Some(recipe.base_policy),
        ..Default::default()
    };
    let res = executor.execute_with_context(
        &pony_tools::tools::ToolCall {
            call_id: Some("c-git-show".to_string()),
            name: "GitShow".to_string(),
            arguments: serde_json::json!({"rev": "HEAD"}),
            plan: None,
        },
        &pony_tools::tools::ToolExecutionContext {
            workspace_root: Some(tmp.path().to_path_buf()),
            session_id: Some("s-git".to_string()),
            dispatch_context: Some(dc),
            ..Default::default()
        },
    );
    assert_eq!(res.status, "ok", "GitShow on valid repo should succeed: {:?}", res);
    let parsed: serde_json::Value = serde_json::from_str(&res.output).expect("json output");
    assert_eq!(parsed["truncated"], serde_json::json!(true));
    assert!(parsed["output"].as_str().unwrap_or_default().len() <= 64 * 1024);
}

#[test]
fn subagent_budget_narrows_monotonically_under_parent_policy() {
    use pony_protocol::execution_policy::ExecutionBudget;

    let parent = ExecutionPolicy {
        interaction: HostInteraction::NonInteractive,
        profile: PermissionProfile::WorkspaceWrite,
        allowed_tools: None,
        disallowed_tools: Vec::new(),
        allowed_skills: None,
        disallowed_skills: Vec::new(),
        allow_global_skill_symlink_escape: false,
        budget: ExecutionBudget {
            max_tool_followups: Some(3),
            max_tokens: Some(4_096),
            ..Default::default()
        },
    };
    let mut req = SubagentRunRequest::new("check budget", 30_000);
    req.parent_execution_policy = Some(&parent);
    let child = derive_child_execution_policy(&req, None, Some(12), Some(50_000));
    assert_eq!(child.budget.max_tool_followups, Some(3));
    assert_eq!(child.budget.max_tokens, Some(4_096));
    assert_eq!(child.budget.timeout_secs, Some(30));
    assert!(child.budget.deadline_unix_ms.is_some());

    // Untimed subagent under untimed parent must NOT invent a 1s timeout.
    let untimed_req = SubagentRunRequest::new("no timeout", 0);
    let untimed_child = derive_child_execution_policy(&untimed_req, None, None, None);
    assert_eq!(untimed_child.budget.timeout_secs, None);
    assert_eq!(untimed_child.budget.deadline_unix_ms, None);

    // Untimed subagent under a parent with an anchored deadline inherits parent's remaining time.
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let timed_parent = ExecutionPolicy {
        budget: ExecutionBudget {
            timeout_secs: Some(1_800),
            deadline_unix_ms: Some(now_ms + 180_000),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut inherited_req = SubagentRunRequest::new("inherit parent deadline", 0);
    inherited_req.parent_execution_policy = Some(&timed_parent);
    let inherited_child = derive_child_execution_policy(&inherited_req, None, None, None);
    assert_eq!(inherited_child.budget.deadline_unix_ms, Some(now_ms + 180_000));
    assert!(inherited_child.budget.timeout_secs.is_some_and(|s| s > 0 && s <= 180));
}
