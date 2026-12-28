//! Wave 4a 契约测试：
//! 1. `--permission-mode` 三档映射（`read-only`/`deny`、`workspace-write`、`full-access`）→ 标准 `Recipe` + `ExecutionPolicy.profile` 与 `allows_external_read()`；
//! 2. 新 CLI 标志（`--non-interactive`、`--allowed-tools`、`--disallowed-tools`、`--max-tool-hops`）解析、校验与非法值 exit 2 拒绝；
//! 3. `InteractiveRepl` 工具面收口（显式确认移除 `AskUser`/`PlanMode`/`AcpDelegate`）；
//! 4. 无头只读模式并行 `subagent` 契约验证（`ReadOnlySubagent` + `GitReadExtensions` 挂载，父子策略单调收紧且拒绝写/执行不挂起）。

use std::process::Command;

use pony_agent_core::agent::runtime::AgentRuntimeBuilder;
use pony_cli::invocation_mode::{
    select_cli_recipe_and_policy, CliInvocationMode, InvocationContext,
};
use pony_cli::parse_cli_args;
use pony_protocol::execution_policy::{
    ExecutionBudget, ExecutionPolicy, HostInteraction, PermissionProfile, ToolSpecPattern,
};
use pony_agent_core::agent::headless::OutputFormat;
use pony_agent_core::agent::tools::{ToolCall, ToolExecutionContext, ToolExecutor};

fn parse(args: &[&str]) -> Result<pony_cli::CliArgs, String> {
    let owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
    parse_cli_args(&owned)
}

#[test]
fn wave4a_permission_mode_three_tier_recipe_and_external_read_mapping() {
    // 1. read-only / read_only / deny -> headless_readonly + ReadOnly + !allows_external_read()
    for alias in ["read-only", "read_only", "deny"] {
        let args = parse(&["pony", "-p", "audit", "--permission-mode", alias])
            .expect("valid read-only alias");
        let (recipe, policy) = select_cli_recipe_and_policy(&args, CliInvocationMode::Headless);
        assert_eq!(recipe.id, "headless_readonly", "alias={alias}");
        assert_eq!(policy.interaction, HostInteraction::NonInteractive);
        assert_eq!(policy.profile, PermissionProfile::ReadOnly);
        assert!(!policy.profile.allows_external_read(), "alias={alias}");
    }

    // 2. workspace-write / workspace_write -> headless_workspace_write + WorkspaceWrite + !allows_external_read()
    for alias in ["workspace-write", "workspace_write"] {
        let args = parse(&["pony", "-p", "fix", "--permission-mode", alias])
            .expect("valid workspace-write alias");
        let (recipe, policy) = select_cli_recipe_and_policy(&args, CliInvocationMode::Headless);
        assert_eq!(recipe.id, "headless_workspace_write", "alias={alias}");
        assert_eq!(policy.interaction, HostInteraction::NonInteractive);
        assert_eq!(policy.profile, PermissionProfile::WorkspaceWrite);
        assert!(!policy.profile.allows_external_read(), "alias={alias}");
    }

    // 3. full-access / full_access -> headless_workspace_write + FullAccess + allows_external_read()
    for alias in ["full-access", "full_access"] {
        let args = parse(&["pony", "-p", "inspect", "--permission-mode", alias])
            .expect("valid full-access alias");
        let (recipe, policy) = select_cli_recipe_and_policy(&args, CliInvocationMode::Headless);
        assert_eq!(recipe.id, "headless_workspace_write", "alias={alias}");
        assert_eq!(policy.interaction, HostInteraction::NonInteractive);
        assert_eq!(policy.profile, PermissionProfile::FullAccess);
        assert!(
            policy.profile.allows_external_read(),
            "full-access must enable allows_external_read() (alias={alias})"
        );
    }

    // 4. Server -> interactive_full + Interactive
    let server_args = parse(&["pony"]).expect("default args");
    let (server_recipe, server_policy) =
        select_cli_recipe_and_policy(&server_args, CliInvocationMode::Server);
    assert_eq!(server_recipe.id, "interactive_full");
    assert_eq!(server_policy.interaction, HostInteraction::Interactive);
    assert!(
        server_policy.allow_global_skill_symlink_escape,
        "Server mode must inherit interactive_full's allow_global_skill_symlink_escape=true"
    );
}

#[test]
fn wave4a_new_cli_flags_parsing_and_policy_wiring() {
    let args = parse(&[
        "pony",
        "--non-interactive",
        "--permission-mode",
        "read-only",
        "--allowed-tools",
        "Read,GitLog",
        "--allowed-tools",
        "GitShow",
        "--disallowed-tools",
        "Write,Run",
        "--max-tool-hops",
        "12",
        "-p",
        "review diff",
    ])
    .expect("valid Wave 4a flags");

    assert!(args.non_interactive);
    assert_eq!(args.max_tool_hops, Some(12));
    assert_eq!(
        args.allowed_tools,
        Some(vec![
            ToolSpecPattern::tool_name("Read"),
            ToolSpecPattern::tool_name("GitLog"),
            ToolSpecPattern::tool_name("GitShow"),
        ])
    );
    assert_eq!(
        args.disallowed_tools,
        vec![
            ToolSpecPattern::tool_name("Write"),
            ToolSpecPattern::tool_name("Run"),
        ]
    );

    // `--non-interactive` 即使在双端 TTY + 无 `-p` + text 下也强制进入 Headless
    let mode = CliInvocationMode::detect(InvocationContext {
        has_prompt: false,
        output_format: OutputFormat::Text,
        non_interactive_flag: args.non_interactive,
        stdin_is_terminal: true,
        stderr_is_terminal: true,
        ci_env: false,
    });
    assert_eq!(mode, CliInvocationMode::Headless);

    let (recipe, policy) = select_cli_recipe_and_policy(&args, mode);
    assert_eq!(recipe.id, "headless_readonly");
    assert_eq!(policy.budget.max_tool_hops, Some(12));
    assert_eq!(policy.allowed_tools, args.allowed_tools);
    assert_eq!(policy.disallowed_tools, args.disallowed_tools);

    // 非法值必须被拒绝（含空 CSV 片段与通配符 fail-closed 拒绝）
    assert!(parse(&["pony", "--max-tool-hops", "0"]).is_err());
    assert!(parse(&["pony", "--max-tool-hops", "1001"]).is_err());
    assert!(parse(&["pony", "--max-tool-hops", "abc"]).is_err());
    assert!(parse(&["pony", "--allowed-tools", " , "]).is_err());
    assert!(parse(&["pony", "--allowed-tools", "Read,,Write"]).is_err());
    assert!(parse(&["pony", "--allowed-tools", ",Read"]).is_err());
    assert!(parse(&["pony", "--allowed-tools", "Read,"]).is_err());
    assert!(parse(&["pony", "--allowed-tools", "mcp__github__*"]).is_err());
    assert!(parse(&["pony", "--disallowed-tools", ""]).is_err());
    assert!(parse(&["pony", "--disallowed-tools", "Read,,Write"]).is_err());
    assert!(parse(&["pony", "--disallowed-tools", "mcp:*"]).is_err());
    assert!(parse(&["pony", "--disallowed-tools", "Read?"]).is_err());

    // 二进制入口对非法 `--max-tool-hops`、通配符 `--disallowed-tools` 及无输入 `--non-interactive` 均必须返回 Usage(2)
    let bin = pony_test_support::pony_bin();
    let output = Command::new(&bin)
        .args(["--max-tool-hops", "0", "-p", "hi"])
        .output()
        .expect("spawn pony");
    assert_eq!(output.status.code(), Some(2));

    let glob_output = Command::new(&bin)
        .args(["--disallowed-tools", "mcp__github__*", "-p", "hi"])
        .output()
        .expect("spawn pony with glob");
    assert_eq!(glob_output.status.code(), Some(2));

    // `--non-interactive` 在默认 text 模式下无 `-p` 且无管道输入时禁止进入 REPL，必须立即 exit 2
    let non_interactive_output = Command::new(&bin)
        .args(["--non-interactive", "--no-persist", "--api-key", "dummy-test-key"])
        .stdin(std::process::Stdio::null())
        .output()
        .expect("spawn pony --non-interactive without prompt");
    assert_eq!(
        non_interactive_output.status.code(),
        Some(2),
        "stderr={}",
        String::from_utf8_lossy(&non_interactive_output.stderr)
    );
    let stderr_text = String::from_utf8_lossy(&non_interactive_output.stderr);
    assert!(
        stderr_text.contains("--non-interactive"),
        "expected usage message mentioning --non-interactive, got: {stderr_text}"
    );
}

#[test]
fn wave4a_repl_tool_surface_explicitly_excludes_ask_plan_and_acp_delegate() {
    let args = parse(&["pony"]).expect("default repl args");
    let (recipe, policy) = select_cli_recipe_and_policy(&args, CliInvocationMode::InteractiveRepl);
    assert_eq!(recipe.id, "headless_workspace_write");
    assert_eq!(policy.interaction, HostInteraction::NonInteractive);

    let runtime = AgentRuntimeBuilder::new()
        .recipe_with_policy(recipe, policy)
        .expect("assemble repl runtime")
        .build();
    let assembled = runtime
        .assembled_capabilities()
        .expect("assembled capabilities present");

    // 显式记录 REPL 用户可见工具面收口：移除 AskUser / PlanMode / AcpDelegate
    for removed in ["ask_user", "echo_input", "plan_control", "acp_delegate"] {
        assert!(
            !assembled.active_primitives.contains(removed),
            "REPL must not mount interactive/ACP primitive `{removed}`"
        );
    }
    assert!(assembled.active_primitives.contains("workspace_read_file"));
    assert!(assembled.active_primitives.contains("workspace_write_file"));
    assert!(assembled.active_primitives.contains("workspace_run_command"));
}

#[test]
fn wave4a_headless_readonly_parallel_subagent_and_write_denial_contract() {
    let args = parse(&[
        "pony",
        "--non-interactive",
        "--permission-mode",
        "read-only",
        "--max-tool-hops",
        "8",
        "-p",
        "parallel read-only audit",
    ])
    .expect("valid headless readonly args");
    let (recipe, parent_policy) =
        select_cli_recipe_and_policy(&args, CliInvocationMode::Headless);
    assert_eq!(recipe.id, "headless_readonly");

    let runtime = AgentRuntimeBuilder::new()
        .recipe_with_policy(recipe, parent_policy.clone())
        .expect("assemble headless_readonly runtime")
        .build();
    let assembled = runtime
        .assembled_capabilities()
        .expect("assembled capabilities present");

    // 1. 挂载 ReadOnlySubagent + GitReadExtensions，物理不含写/Shell/Team/Ask/Plan
    assert!(assembled.active_primitives.contains("subagent"));
    let model_names: std::collections::BTreeSet<&str> =
        assembled.model_tools.iter().map(|t| t.name).collect();
    for ext in ["GitLog", "GitShow", "GitStatus", "GitRevParse", "GitMergeBase"] {
        assert!(
            model_names.contains(ext),
            "headless_readonly must mount GitReadExtensions `{ext}` in model_tools"
        );
    }
    for forbidden in [
        "workspace_write_file",
        "workspace_edit_file",
        "workspace_run_command",
        "spawn_teammate",
        "ask_user",
        "plan_control",
    ] {
        assert!(
            !assembled.active_primitives.contains(forbidden),
            "headless_readonly must not mount `{forbidden}`"
        );
    }

    // 2. 并行子智能体策略单调收紧：即使子请求试图提权到 WorkspaceWrite + Interactive，narrow() 仍强制 ReadOnly + NonInteractive + max_tool_hops <= 8
    let handles: Vec<_> = (0..3)
        .map(|idx| {
            let parent = parent_policy.clone();
            std::thread::spawn(move || {
                let escalated_child = ExecutionPolicy {
                    interaction: HostInteraction::Interactive,
                    profile: PermissionProfile::WorkspaceWrite,
                    allowed_tools: None,
                    disallowed_tools: Vec::new(),
                    allowed_skills: None,
                    disallowed_skills: Vec::new(),
                    allow_global_skill_symlink_escape: true,
                    budget: ExecutionBudget {
                        max_tool_hops: Some(50 + idx),
                        timeout_secs: Some(600),
                        ..ExecutionBudget::default()
                    },
                };
                let narrowed = parent.narrow(&escalated_child);
                assert_eq!(narrowed.interaction, HostInteraction::NonInteractive);
                assert_eq!(narrowed.profile, PermissionProfile::ReadOnly);
                assert!(!narrowed.allow_global_skill_symlink_escape);
                assert_eq!(narrowed.budget.max_tool_hops, Some(8));

                // 在只读子执行器上直接调用写工具，必须立即返回 error（非挂起）
                let child_rt = AgentRuntimeBuilder::new()
                    .recipe_with_policy(
                        pony_agent_core::agent::recipes::Recipe::readonly_auditor(),
                        narrowed.clone(),
                    )
                    .expect("assemble readonly_auditor")
                    .build();
                let child_assembled = child_rt
                    .assembled_capabilities()
                    .expect("child assembled")
                    .clone();
                let child_exec =
                    pony_agent_core::agent::governed_executor::build_governed_executor_with_capabilities(
                        Some(std::env::temp_dir()),
                        None,
                        None,
                        None,
                        child_assembled.as_ref(),
                    );
                let res = child_exec.execute_with_context(
                    &ToolCall {
                        call_id: Some(format!("child-write-{idx}")),
                        name: "workspace_write_file".to_string(),
                        arguments: serde_json::json!({
                            "path": "should_not_exist.txt",
                            "content": "blocked"
                        }),
                        plan: None,
                    },
                    &ToolExecutionContext::default(),
                );
                assert_eq!(res.status, "error");
            })
        })
        .collect();

    for handle in handles {
        handle.join().expect("parallel readonly subagent thread succeeded");
    }
}
