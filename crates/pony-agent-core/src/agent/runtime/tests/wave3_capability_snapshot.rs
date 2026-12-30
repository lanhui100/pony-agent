//! Wave 3 契约测试：实例级 Prompt、模型工具面物理裁剪（N3）、KV Cache 逐字节对齐、
//! 以及 `ToolSearch` / `planner_skills` / `LocalTurnPlanner` 闭环过滤。

use std::collections::BTreeSet;

use crate::agent::capability_bridge::{
    CapabilityAvailability, CapabilityInvocationMode, CapabilityKind, CapabilitySourceKind,
    CapabilitySourceView, CapabilityView, McpSourceSnapshot,
};
use crate::agent::context::stable_compaction_prefix_with_snapshot;
use crate::agent::planner::{LocalTurnPlanner, TurnPlanner};
use crate::agent::recipes::Recipe;
use crate::agent::runtime::{AgentRuntimeBuilder, TurnInput};
use crate::agent::tools::ToolCall;
use pony_protocol::harness_mode::HarnessMode;
use serde_json::json;

fn test_runtime_for_recipe(recipe: Recipe) -> crate::agent::runtime::AgentRuntime {
    AgentRuntimeBuilder::new()
        .recipe(recipe)
        .expect("standard recipe must assemble")
        .build()
}

fn sample_turn_input(session_id: Option<&str>, message: &str) -> TurnInput {
    TurnInput {
        session_id: session_id.map(str::to_string),
        node_id: None,
        message: message.to_string(),
        display_message: None,
        images: Vec::new(),
        history: Vec::new(),
        provider_id: None,
        model_id: None,
        reasoning_effort: None,
        tool_authorization_mode: None,
        workspace_mode: None,
        workspace_id: None,
        harness_mode: None,
    }
}

fn tool_names(tools: &[crate::agent::tools::ToolDefinition]) -> BTreeSet<String> {
    crate::agent::provider::surface_contract_views(tools)
        .into_iter()
        .map(|view| view.name)
        .collect()
}

#[test]
fn wave3_n3_all_five_recipes_physically_prune_model_tools_at_prepare_turn() {
    let input = sample_turn_input(None, "inspect repository");

    // 1. headless_readonly: 无写/Shell/Ask/Plan/Todo/Web/Acp/Team，含 GitReadExtensions + subagent + Goal
    let ro_rt = test_runtime_for_recipe(Recipe::headless_readonly());
    let ro_prepared = ro_rt.prepare_turn(&input, true, None).expect("prepare_turn");
    let ro_names = tool_names(&ro_prepared.tools);
    for forbidden in [
        "Write",
        "Edit",
        "Run",
        "JobStart",
        "Ask",
        "ExitPlanMode",
        "TodoWrite",
        "TodoList",
        "WebFetch",
        "WebSearch",
        "spawn_teammate",
        "acp_delegate",
    ] {
        assert!(
            !ro_names.contains(forbidden),
            "headless_readonly model_tools must not contain {forbidden}"
        );
    }
    for required in [
        "Read",
        "List",
        "Search",
        "GitDiff",
        "GitShow",
        "GitLog",
        "GitStatus", "GitRevParse", "GitMergeBase",
        "subagent",
        "create_goal",
    ] {
        assert!(
            ro_names.contains(required),
            "headless_readonly model_tools must contain {required}"
        );
    }

    // 2. readonly_auditor: 最窄只读面，不含 Goal / subagent / Todo / Write / Run
    let aud_rt = test_runtime_for_recipe(Recipe::readonly_auditor());
    let aud_prepared = aud_rt.prepare_turn(&input, true, None).expect("prepare_turn");
    let aud_names = tool_names(&aud_prepared.tools);
    for forbidden in [
        "Write",
        "Edit",
        "Run",
        "Ask",
        "ExitPlanMode",
        "TodoWrite",
        "create_goal",
        "subagent",
        "spawn_teammate",
        "acp_delegate",
    ] {
        assert!(
            !aud_names.contains(forbidden),
            "readonly_auditor model_tools must not contain {forbidden}"
        );
    }
    for required in ["Read", "GitShow", "GitLog", "GitStatus", "GitRevParse", "GitMergeBase"] {
        assert!(aud_names.contains(required));
    }

    // 3. headless_workspace_write: 含 Write/Run/Team，不含 Ask/ExitPlanMode/acp_delegate/GitShow
    let ww_rt = test_runtime_for_recipe(Recipe::headless_workspace_write());
    let ww_prepared = ww_rt.prepare_turn(&input, true, None).expect("prepare_turn");
    let ww_names = tool_names(&ww_prepared.tools);
    for forbidden in ["Ask", "ExitPlanMode", "acp_delegate", "GitShow"] {
        assert!(!ww_names.contains(forbidden));
    }
    for required in ["Write", "Edit", "Run", "TodoWrite", "spawn_teammate"] {
        assert!(ww_names.contains(required));
    }

    // 4. background_worker: 含 Write/Run/Todo，不含编排/Ask/Plan/ACP
    let bg_rt = test_runtime_for_recipe(Recipe::background_worker());
    let bg_prepared = bg_rt.prepare_turn(&input, true, None).expect("prepare_turn");
    let bg_names = tool_names(&bg_prepared.tools);
    for forbidden in [
        "Ask",
        "ExitPlanMode",
        "subagent",
        "spawn_teammate",
        "acp_delegate",
    ] {
        assert!(!bg_names.contains(forbidden));
    }
    for required in ["Write", "Edit", "Run", "TodoWrite"] {
        assert!(bg_names.contains(required));
    }

    // 5. interactive_full: 全量交互工具面（含 Ask / ExitPlanMode / acp_delegate / spawn_teammate）
    let full_rt = test_runtime_for_recipe(Recipe::interactive_full());
    let full_prepared = full_rt.prepare_turn(&input, true, None).expect("prepare_turn");
    let full_names = tool_names(&full_prepared.tools);
    for required in [
        "Write",
        "Edit",
        "Run",
        "Ask",
        "ExitPlanMode",
        "TodoWrite",
        "spawn_teammate",
        "acp_delegate",
    ] {
        assert!(full_names.contains(required));
    }
}

#[test]
fn wave3_instance_prompts_prune_unmounted_guidelines_and_gate_team_policy() {
    let input = sample_turn_input(None, "review diff");

    // headless_readonly: 无 TodoWrite/ExitPlanMode，无 TEAM_POLICY，含 ReadOnlySubagent 独立指引
    let ro_rt = test_runtime_for_recipe(Recipe::headless_readonly());
    let ro_prepared = ro_rt.prepare_turn(&input, true, None).expect("prepare_turn");
    let ro_base = &ro_prepared.capability_snapshot.rendered_base_prompt;
    assert!(!ro_base.contains("TodoWrite"));
    assert!(!ro_base.contains("ExitPlanMode"));
    assert!(ro_base.contains("create_goal"));
    assert!(ro_base.contains("update_goal"));
    assert!(!ro_base.contains("{{"));
    let ro_team = ro_prepared
        .capability_snapshot
        .rendered_team_policy
        .as_deref()
        .expect("headless_readonly should inject ReadOnlySubagent prompt when engine is wired");
    assert!(ro_team.contains("Read-only subagent delegation is available"));
    assert!(!ro_team.contains("Agent Teams is available"));

    // readonly_auditor: 无 Goal 段且无悬空父标题，无编排段
    let aud_rt = test_runtime_for_recipe(Recipe::readonly_auditor());
    let aud_prepared = aud_rt.prepare_turn(&input, true, None).expect("prepare_turn");
    let aud_base = &aud_prepared.capability_snapshot.rendered_base_prompt;
    assert!(!aud_base.contains("TodoWrite"));
    assert!(!aud_base.contains("create_goal"));
    assert!(!aud_base.contains("- Goal & planning policy:"));
    assert!(aud_prepared.capability_snapshot.rendered_team_policy.is_none());
}

#[test]
fn wave3_headless_readonly_main_turn_and_prefix_fork_compaction_are_byte_identical() {
    let rt = test_runtime_for_recipe(Recipe::headless_readonly());
    let input = sample_turn_input(Some("wave3-kv-align-session"), "audit src/lib.rs");
    let prepared = rt.prepare_turn(&input, true, None).expect("prepare_turn");
    let prefix_ctx = rt.compaction_prefix_context(
        &prepared.provider,
        HarnessMode::Standard,
        input.workspace_mode.as_deref(),
    );

    // 1. 模型工具面逐项一致
    let main_tool_names: Vec<&str> = prepared.tools.iter().map(|t| t.name).collect();
    let compact_tool_names: Vec<&str> = prefix_ctx.tools.iter().map(|t| t.name).collect();
    assert_eq!(main_tool_names, compact_tool_names);

    // 2. Prefix-Fork 稳定前缀与主对话系统/开发者稳定段逐字节一致
    let session_snapshot = rt
        .sessions
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .snapshot_at(input.session_id.as_deref(), None, &[]);
    let (stable_input_prefix, _stable_native_prefix, stable_obs, _semi_obs) =
        stable_compaction_prefix_with_snapshot(
            &prefix_ctx.graph_name,
            &prepared.provider,
            &session_snapshot,
            prefix_ctx.harness_mode,
            &prefix_ctx.planner_skills,
            prefix_ctx.workspace_mode.as_deref(),
            prefix_ctx.capability_snapshot.as_ref(),
        );
    assert!(
        prepared.planning_request.input.len() >= stable_input_prefix.len(),
        "main request must contain at least the stable prefix"
    );
    for (idx, (main_msg, compact_msg)) in prepared
        .planning_request
        .input
        .iter()
        .zip(stable_input_prefix.iter())
        .enumerate()
    {
        assert_eq!(
            main_msg.content, compact_msg.content,
            "stable prefix message #{idx} diverged between main turn and Prefix-Fork compaction"
        );
    }
    assert_eq!(
        prepared.planning_request.observation.stable_prefix_text,
        stable_obs
    );
}

#[test]
fn wave3_tool_search_and_local_planner_respect_active_primitives() {
    let mut rt = test_runtime_for_recipe(Recipe::readonly_auditor());

    // 注入一条 MCP 写/审批工具与一条 MCP 只读工具，验证 readonly_auditor（无 mcp_overlay）全拦截
    rt.apply_mcp_source_snapshot(McpSourceSnapshot {
        source: CapabilitySourceView {
            source_id: "mcp-ops".to_string(),
            source_kind: CapabilitySourceKind::Mcp,
            display_name: "Ops MCP".to_string(),
            availability: CapabilityAvailability::Available,
            transport_kind: "stdio".to_string(),
            server_identity: "mcp://ops".to_string(),
            declared_capabilities: vec![CapabilityKind::Tool],
            permission_profile: "host-mediated".to_string(),
            updated_at_ms: 1,
            last_ingress_observation: None,
        },
        capabilities: vec![
            CapabilityView {
                capability_id: "mcp:tool:deploy".to_string(),
                source_id: "mcp-ops".to_string(),
                source_kind: CapabilitySourceKind::Mcp,
                kind: CapabilityKind::Tool,
                label: "McpDeploy".to_string(),
                description: "Deploy service".to_string(),
                invocation_mode: CapabilityInvocationMode::DirectToolCall,
                input_schema_summary: "{}".to_string(),
                safety_class: "host_tool".to_string(),
                visibility: "default".to_string(),
                observability_tags: vec!["mcp".to_string()],
                requires_approval: true,
                host_mediated: true,
                permission_scope: "workspace.execute".to_string(),
            },
            CapabilityView {
                capability_id: "mcp:tool:inspect".to_string(),
                source_id: "mcp-ops".to_string(),
                source_kind: CapabilitySourceKind::Mcp,
                kind: CapabilityKind::Tool,
                label: "McpInspect".to_string(),
                description: "Inspect readonly status".to_string(),
                invocation_mode: CapabilityInvocationMode::DirectToolCall,
                input_schema_summary: "{}".to_string(),
                safety_class: "host_tool".to_string(),
                visibility: "default".to_string(),
                observability_tags: vec!["mcp".to_string()],
                requires_approval: false,
                host_mediated: false,
                permission_scope: "workspace.read".to_string(),
            },
        ],
    });

    let search_call = ToolCall {
        call_id: Some("ts-1".to_string()),
        name: "ToolSearch".to_string(),
        arguments: json!({ "query": "", "limit": 20 }),
        plan: None,
    };
    let (result, _) = rt.execute_tool_search_registry_tool_call(&search_call);
    assert_eq!(result.status, "ok");
    let parsed: serde_json::Value = serde_json::from_str(&result.output).expect("valid json");
    let candidates = parsed["candidates"].as_array().expect("candidates array");
    let labels: Vec<&str> = candidates
        .iter()
        .filter_map(|c| c["label"].as_str())
        .collect();
    assert!(
        !labels.contains(&"Write") && !labels.contains(&"workspace_write_file"),
        "ToolSearch must not leak Write in readonly_auditor: {labels:?}"
    );
    assert!(
        !labels.contains(&"Run") && !labels.contains(&"workspace_run_command"),
        "ToolSearch must not leak Run in readonly_auditor: {labels:?}"
    );
    assert!(
        !labels.contains(&"McpDeploy") && !labels.contains(&"McpInspect"),
        "ToolSearch must not leak MCP tools when mcp_overlay is not mounted: {labels:?}"
    );

    // headless_readonly（有 mcp_overlay）下：允许只读免审批 McpInspect，仍拒绝需审批/写域 McpDeploy
    let mut ro_rt = test_runtime_for_recipe(Recipe::headless_readonly());
    ro_rt.apply_mcp_source_snapshot(McpSourceSnapshot {
        source: CapabilitySourceView {
            source_id: "mcp-ops".to_string(),
            source_kind: CapabilitySourceKind::Mcp,
            display_name: "Ops MCP".to_string(),
            availability: CapabilityAvailability::Available,
            transport_kind: "stdio".to_string(),
            server_identity: "mcp://ops".to_string(),
            declared_capabilities: vec![CapabilityKind::Tool],
            permission_profile: "host-mediated".to_string(),
            updated_at_ms: 1,
            last_ingress_observation: None,
        },
        capabilities: vec![
            CapabilityView {
                capability_id: "mcp:tool:deploy".to_string(),
                source_id: "mcp-ops".to_string(),
                source_kind: CapabilitySourceKind::Mcp,
                kind: CapabilityKind::Tool,
                label: "McpDeploy".to_string(),
                description: "Deploy service".to_string(),
                invocation_mode: CapabilityInvocationMode::DirectToolCall,
                input_schema_summary: "{}".to_string(),
                safety_class: "host_tool".to_string(),
                visibility: "default".to_string(),
                observability_tags: vec!["mcp".to_string()],
                requires_approval: true,
                host_mediated: true,
                permission_scope: "workspace.execute".to_string(),
            },
            CapabilityView {
                capability_id: "mcp:tool:inspect".to_string(),
                source_id: "mcp-ops".to_string(),
                source_kind: CapabilitySourceKind::Mcp,
                kind: CapabilityKind::Tool,
                label: "McpInspect".to_string(),
                description: "Inspect readonly status".to_string(),
                invocation_mode: CapabilityInvocationMode::DirectToolCall,
                input_schema_summary: "{}".to_string(),
                safety_class: "host_tool".to_string(),
                visibility: "default".to_string(),
                observability_tags: vec!["mcp".to_string()],
                requires_approval: false,
                host_mediated: false,
                permission_scope: "workspace.read".to_string(),
            },
        ],
    });
    let (ro_res, _) = ro_rt.execute_tool_search_registry_tool_call(&ToolCall {
        call_id: Some("ts-2".to_string()),
        name: "ToolSearch".to_string(),
        arguments: json!({ "query": "Mcp", "sourceId": "mcp-ops", "limit": 20 }),
        plan: None,
    });
    let ro_parsed: serde_json::Value = serde_json::from_str(&ro_res.output).expect("valid json");
    let ro_labels: Vec<&str> = ro_parsed["candidates"]
        .as_array()
        .expect("candidates")
        .iter()
        .filter_map(|c| c["label"].as_str())
        .collect();
    assert_eq!(ro_labels, vec!["McpInspect"]);

    // LocalTurnPlanner 在 active_primitives 不含 workspace_list_files 时返回 None
    let narrow_primitives: BTreeSet<String> =
        ["workspace_read_file".to_string()].into_iter().collect();
    let blocked = LocalTurnPlanner.preflight_decision_for_tools(
        "当前文件夹下有哪些文件？",
        &[],
        &[],
        Some(&narrow_primitives),
    );
    assert!(
        blocked.is_none(),
        "LocalTurnPlanner must not emit unmounted workspace_list_files"
    );

    let allowed_primitives: BTreeSet<String> =
        ["workspace_list_files".to_string()].into_iter().collect();
    let allowed = LocalTurnPlanner.preflight_decision_for_tools(
        "当前文件夹下有哪些文件？",
        &[],
        &[],
        Some(&allowed_primitives),
    );
    assert!(
        allowed.is_some(),
        "LocalTurnPlanner should emit workspace_list_files when mounted"
    );
}

#[test]
fn wave3_execution_policy_product_aliases_and_readonly_intersect_snapshot_and_tool_search() {
    use pony_protocol::execution_policy::{
        ExecutionPolicy, HostInteraction, PermissionProfile, ToolSpecPattern,
    };

    // 1. Product alias disallowed ("Write", "Run", "SkillLoad") prunes model_tools, active_primitives, prompt, and ToolSearch
    let mut policy = ExecutionPolicy::interactive_default();
    policy.disallowed_tools = vec![
        ToolSpecPattern::tool_name("Write"),
        ToolSpecPattern::tool_name("Run"),
        ToolSpecPattern::tool_name("skill_load"),
    ];
    let rt = AgentRuntimeBuilder::new()
        .recipe_with_policy(Recipe::interactive_full(), policy)
        .expect("recipe_with_policy")
        .build();
    let input = sample_turn_input(None, "inspect files");
    let prepared = rt.prepare_turn(&input, true, None).expect("prepare_turn");
    assert!(!prepared.capability_snapshot.active_primitives.contains("workspace_write_file"));
    assert!(!prepared.capability_snapshot.active_primitives.contains("workspace_run_command"));
    assert!(!prepared.capability_snapshot.active_primitives.contains("skill_load"));
    assert!(!prepared.capability_snapshot.rendered_base_prompt.contains("Skill catalog boundary"));
    assert!(!prepared.capability_snapshot.rendered_base_prompt.contains("No duplicate loading"));

    let (search_res, _) = rt.execute_tool_search_registry_tool_call(&ToolCall {
        call_id: Some("ts-alias".to_string()),
        name: "tool_search".to_string(),
        arguments: serde_json::json!({ "query": "Write", "limit": 20 }),
        plan: None,
    });
    let body = search_res.output.to_string();
    assert!(!body.contains("workspace_write_file"), "Write must be pruned from ToolSearch: {body}");

    // 2. Narrowing a writable recipe with ReadOnly + NonInteractive prunes write/exec/interactive tools
    let ro_policy = ExecutionPolicy::non_interactive(PermissionProfile::ReadOnly);
    assert_eq!(ro_policy.interaction, HostInteraction::NonInteractive);
    let ro_rt = AgentRuntimeBuilder::new()
        .recipe_with_policy(Recipe::interactive_full(), ro_policy)
        .expect("recipe_with_policy")
        .build();
    let ro_prepared = ro_rt.prepare_turn(&input, true, None).expect("prepare_turn");
    let ro_active = &ro_prepared.capability_snapshot.active_primitives;
    assert!(!ro_active.contains("workspace_write_file"));
    assert!(!ro_active.contains("workspace_edit_file"));
    assert!(!ro_active.contains("workspace_run_command"));
    assert!(!ro_active.contains("ask_user"));
    assert!(!ro_active.contains("plan_control"));
    assert!(ro_active.contains("workspace_read_file"));
}

#[test]
fn wave3_local_planner_blocks_batch_execute_with_disallowed_inner_tool() {
    use crate::agent::planner::tool_call_allowed_by_primitives;
    use std::collections::BTreeSet;

    let mut active = BTreeSet::new();
    active.insert("workspace_batch".to_string());
    // workspace_gather_context is NOT active
    let batch_call = ToolCall {
        call_id: Some("b1".to_string()),
        name: "workspace_batch".to_string(),
        arguments: serde_json::json!({
            "calls": [
                { "name": "workspace_gather_context", "arguments": { "path": "Cargo.toml" } }
            ]
        }),
        plan: None,
    };
    assert!(
        !tool_call_allowed_by_primitives(&batch_call, &active),
        "BatchExecute with disallowed inner tool must be rejected"
    );
    active.insert("workspace_gather_context".to_string());
    assert!(tool_call_allowed_by_primitives(&batch_call, &active));
}

#[test]
fn headless_readonly_and_auditor_execute_git_diff_and_git_read_extensions_end_to_end() {
    use crate::agent::tools::ToolExecutionContext;
    use std::fs;
    use std::process::Command;

    fn run_git(repo: &std::path::Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(repo)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    let repo = std::env::temp_dir().join(format!(
        "pony_headless_review_git_e2e_{}",
        uuid::Uuid::new_v4()
    ));
    fs::create_dir_all(&repo).expect("create temp repo");
    run_git(&repo, &["init", "-q"]);
    run_git(&repo, &["config", "user.email", "review@example.com"]);
    run_git(&repo, &["config", "user.name", "Review Test"]);
    run_git(&repo, &["config", "commit.gpgsign", "false"]);

    fs::write(repo.join("lib.rs"), "pub fn v() -> u32 { 1 }\n").expect("write base");
    run_git(&repo, &["add", "lib.rs"]);
    run_git(&repo, &["commit", "-q", "-m", "base commit"]);
    let base_sha = run_git(&repo, &["rev-parse", "HEAD"]);

    run_git(&repo, &["checkout", "-q", "-b", "feature-pr"]);
    fs::write(repo.join("lib.rs"), "pub fn v() -> u32 { 2 }\n").expect("write head");
    fs::write(repo.join("added.rs"), "pub const ADDED: &str = \"ok\";\n").expect("write added");
    run_git(&repo, &["add", "lib.rs", "added.rs"]);
    run_git(&repo, &["commit", "-q", "-m", "pr commit"]);
    let head_sha = run_git(&repo, &["rev-parse", "HEAD"]);

    // 工作树回退到 base（精确模拟 pr-review.yml trusted-base 环境）
    run_git(&repo, &["checkout", "-q", &base_sha]);

    let range = format!("{base_sha}...{head_sha}");
    let log_range = format!("{base_sha}..{head_sha}");
    let show_file = format!("{head_sha}:added.rs");

    for recipe in [Recipe::headless_readonly(), Recipe::readonly_auditor()] {
        let rt = AgentRuntimeBuilder::new()
            .workspace_root(repo.clone())
            .recipe(recipe)
            .expect("recipe must assemble")
            .build();
        let ctx = ToolExecutionContext {
            workspace_root: Some(repo.clone()),
            ..ToolExecutionContext::default()
        };

        // 1. GitDiff 使用 schema 声明的 camelCase `targetRef` 必须读到真实 diff
        let (diff_res, _, _) = rt.execute_registered_tool_call_with_context(
            &ToolCall {
                call_id: Some("c-diff".to_string()),
                name: "GitDiff".to_string(),
                arguments: json!({
                    "description": "inspect PR diff range",
                    "targetRef": range
                }),
                plan: None,
            },
            &ctx,
        );
        assert_eq!(diff_res.status, "ok", "GitDiff failed: {}", diff_res.output);
        assert!(
            diff_res.output.contains("pub fn v() -> u32 { 2 }"),
            "GitDiff must return PR change: {}",
            diff_res.output
        );
        assert!(
            diff_res.output.contains("added.rs"),
            "GitDiff must list newly added file: {}",
            diff_res.output
        );

        // 2. GitLog / GitShow / GitStatus / GitRevParse / GitMergeBase 全部通过 capability registry 并执行成功
        let (log_res, log_rec, _) = rt.execute_registered_tool_call_with_context(
            &ToolCall {
                call_id: Some("c-log".to_string()),
                name: "GitLog".to_string(),
                arguments: json!({ "rev": log_range }),
                plan: None,
            },
            &ctx,
        );
        assert_eq!(log_res.status, "ok", "GitLog failed: {}", log_res.output);
        assert!(log_res.output.contains("pr commit"), "GitLog output: {}", log_res.output);
        assert_eq!(log_rec.source_id.as_deref(), Some("recipe-extension:git-read"));

        let (show_res, _, _) = rt.execute_registered_tool_call_with_context(
            &ToolCall {
                call_id: Some("c-show".to_string()),
                name: "GitShow".to_string(),
                arguments: json!({ "rev": show_file }),
                plan: None,
            },
            &ctx,
        );
        assert_eq!(show_res.status, "ok", "GitShow failed: {}", show_res.output);
        assert!(
            show_res.output.contains("pub const ADDED"),
            "GitShow output: {}",
            show_res.output
        );

        let (mb_res, _, _) = rt.execute_registered_tool_call_with_context(
            &ToolCall {
                call_id: Some("c-mb".to_string()),
                name: "GitMergeBase".to_string(),
                arguments: json!({ "base": base_sha, "head": head_sha }),
                plan: None,
            },
            &ctx,
        );
        assert_eq!(mb_res.status, "ok", "GitMergeBase failed: {}", mb_res.output);
        assert!(mb_res.output.contains(&base_sha), "GitMergeBase output: {}", mb_res.output);

        let (rp_res, _, _) = rt.execute_registered_tool_call_with_context(
            &ToolCall {
                call_id: Some("c-rp".to_string()),
                name: "GitRevParse".to_string(),
                arguments: json!({ "rev": head_sha }),
                plan: None,
            },
            &ctx,
        );
        assert_eq!(rp_res.status, "ok", "GitRevParse failed: {}", rp_res.output);
        assert!(rp_res.output.contains(&head_sha), "GitRevParse output: {}", rp_res.output);

        let (st_res, _, _) = rt.execute_registered_tool_call_with_context(
            &ToolCall {
                call_id: Some("c-st".to_string()),
                name: "GitStatus".to_string(),
                arguments: json!({}),
                plan: None,
            },
            &ctx,
        );
        assert_eq!(st_res.status, "ok", "GitStatus failed: {}", st_res.output);
    }

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn wave3_minimal_mode_preserves_immutable_system_prompt_and_compaction_prefix() {
    let pinned = "You are Pony Agent (host-pinned minimal benchmark contract).";
    let rt = AgentRuntimeBuilder::new()
        .system_prompt(pinned)
        .build();
    let mut input = sample_turn_input(Some("wave3-minimal-immutable"), "run check");
    input.harness_mode = Some(HarnessMode::Minimal);
    let prepared = rt.prepare_turn(&input, true, None).expect("prepare_turn");
    assert_eq!(
        prepared.planning_request.input.first().map(|m| m.content.as_str()),
        Some(pinned),
        "HarnessMode::Minimal must preserve host-pinned immutable_system_prompt"
    );

    let prefix_ctx = rt.compaction_prefix_context(
        &prepared.provider,
        HarnessMode::Minimal,
        input.workspace_mode.as_deref(),
    );
    let session_snapshot = rt
        .sessions
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .snapshot_at(input.session_id.as_deref(), None, &[]);
    let (stable_input_prefix, _stable_native_prefix, stable_obs, _semi_obs) =
        stable_compaction_prefix_with_snapshot(
            &prefix_ctx.graph_name,
            &prepared.provider,
            &session_snapshot,
            prefix_ctx.harness_mode,
            &prefix_ctx.planner_skills,
            prefix_ctx.workspace_mode.as_deref(),
            prefix_ctx.capability_snapshot.as_ref(),
        );
    assert_eq!(
        stable_input_prefix.first().map(|m| m.content.as_str()),
        Some(pinned),
        "Prefix-Fork compaction in Minimal mode must also preserve immutable_system_prompt"
    );
    assert_eq!(
        prepared.planning_request.observation.stable_prefix_text,
        stable_obs
    );
}

#[test]
fn wave3_teammate_recipes_inject_teammate_policy_template() {
    use pony_protocol::execution_policy::{ExecutionPolicy, PermissionProfile};

    // 1. teammate_worker: gets full 5-bullet TEAMMATE_POLICY_TEMPLATE including write/CAS guidance.
    let worker_recipe = Recipe::for_teammate(
        None,
        &ExecutionPolicy::non_interactive(PermissionProfile::WorkspaceWrite),
    );
    let worker_rt = test_runtime_for_recipe(worker_recipe);
    let input = sample_turn_input(Some("wave3-teammate-worker"), "implement slice");
    let worker_prepared = worker_rt.prepare_turn(&input, true, None).expect("prepare_turn");
    let worker_policy = worker_prepared
        .capability_snapshot
        .rendered_team_policy
        .as_deref()
        .expect("teammate_worker should inject TEAMMATE_POLICY_TEMPLATE");
    assert!(worker_policy.starts_with("You are a teammate in an Agent Team"));
    assert!(worker_policy.contains("Read/Edit/Write"));
    assert!(worker_policy.contains("team_task_list"));
    assert!(worker_policy.contains("send_message"));
    assert!(!worker_policy.contains("Agent Teams is available"));
    assert!(!worker_policy.contains("{{"));

    // 2. teammate_readonly_auditor: gets TEAMMATE_POLICY_TEMPLATE with write/CAS bullet pruned.
    let ro_recipe = Recipe::for_teammate(
        None,
        &ExecutionPolicy::non_interactive(PermissionProfile::ReadOnly),
    );
    let ro_rt = test_runtime_for_recipe(ro_recipe);
    let ro_prepared = ro_rt.prepare_turn(&input, true, None).expect("prepare_turn");
    let ro_policy = ro_prepared
        .capability_snapshot
        .rendered_team_policy
        .as_deref()
        .expect("teammate_readonly_auditor should inject TEAMMATE_POLICY_TEMPLATE");
    assert!(ro_policy.starts_with("You are a teammate in an Agent Team"));
    assert!(!ro_policy.contains("cas_conflict"));
    assert!(ro_policy.contains("team_task_list"));
    assert!(ro_policy.contains("send_message"));
    assert!(!ro_policy.contains("{{"));
}
