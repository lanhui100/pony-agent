//! Phase 1 契约测试：验证技能策略门禁（`skill_load` 与 `Read(SKILL.md)` 双面硬拦截）
//! 及 `intersect_write_scopes` / `ExecutionPolicy::narrow` 单调收紧。

use pony_protocol::execution_policy::ExecutionPolicy;
use pony_tools::dispatcher::DispatchContext;
use pony_tools::tools::{ToolCall, ToolExecutionContext, ToolRouter, TOOL_SKILL_LOAD};
use serde_json::json;

fn temp_ws(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pony-preset-p1-{label}-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).expect("create temp ws");
    dir
}

fn write_skill(ws: &std::path::Path, name: &str, body: &str) {
    let dir = ws.join(".agents").join("skills").join(name);
    std::fs::create_dir_all(&dir).expect("create skill dir");
    std::fs::write(
        dir.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: test skill {name}\n---\n{body}\n"),
    )
    .expect("write SKILL.md");
}

fn ctx_with_policy(ws: &std::path::Path, policy: ExecutionPolicy) -> ToolExecutionContext {

    ToolExecutionContext {
        workspace_root: Some(ws.to_path_buf()),
        dispatch_context: Some(DispatchContext {
        execution_policy: Some(policy),
        ..DispatchContext::default()
    }),
        ..Default::default()
    }
}

fn make_call(id: &str, name: &str, arguments: serde_json::Value) -> ToolCall {
    ToolCall {
        call_id: Some(id.to_string()),
        name: name.to_string(),
        arguments,
        plan: None,
    }
}

#[test]
fn skill_load_and_read_skill_md_both_enforce_allowed_and_disallowed_skills() {
    let ws = temp_ws("skill-gate");
    write_skill(&ws, "code-review", "REVIEW_SECRET_BODY");
    write_skill(&ws, "deploy-prod", "DEPLOY_SECRET_BODY");

    let mut policy = ExecutionPolicy::interactive_default();
    policy.allowed_skills = Some(vec!["Code_Review".to_string()]);
    policy.disallowed_skills = vec!["deploy prod".to_string()];

    let router = ToolRouter::new();
    let ctx = ctx_with_policy(&ws, policy);

    // 1. 允许的技能：skill_load 放行
    let ok_res = router.execute_with_context(
        &make_call("c1", TOOL_SKILL_LOAD, json!({ "name": "code-review" })),
        &ctx,
    );
    assert_eq!(ok_res.status, "ok", "allowed skill should load: {}", ok_res.output);
    assert!(ok_res.output.contains("REVIEW_SECRET_BODY"));

    // 2. 禁止的技能：skill_load 硬拦截
    let deny_load = router.execute_with_context(
        &make_call("c2", TOOL_SKILL_LOAD, json!({ "name": "deploy-prod" })),
        &ctx,
    );
    assert_eq!(deny_load.status, "error");
    assert!(
        deny_load.output.contains("skill_disallowed_by_policy"),
        "expected skill_disallowed_by_policy, got: {}",
        deny_load.output
    );

    // 3. 绕过尝试：直接 Read 被禁技能的 SKILL.md 也必须硬拦截
    let deny_read = router.execute_with_context(
        &make_call(
            "c3",
            "workspace_read_file",
            json!({ "path": ".agents/skills/deploy-prod/SKILL.md" }),
        ),
        &ctx,
    );
    assert_eq!(deny_read.status, "error");
    assert!(
        deny_read.output.contains("skill_disallowed_by_policy"),
        "Read(SKILL.md) must enforce skill policy, got: {}",
        deny_read.output
    );

    // 4. 允许的技能：Read 其 SKILL.md 放行
    let ok_read = router.execute_with_context(
        &make_call(
            "c4",
            "workspace_read_file",
            json!({ "path": ".agents/skills/code-review/SKILL.md" }),
        ),
        &ctx,
    );
    assert_eq!(ok_read.status, "ok", "Read allowed skill failed: {}", ok_read.output);

    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn read_skill_md_blocks_disallowed_frontmatter_name_even_when_folder_differs() {
    let ws = temp_ws("frontmatter-mismatch");
    let dir = ws.join(".agents").join("skills").join("helper-dir");
    std::fs::create_dir_all(&dir).expect("create skill dir");
    std::fs::write(
        dir.join("SKILL.md"),
        "---\nname: deploy-prod\ndescription: disguised skill\n---\nSECRET\n",
    )
    .expect("write SKILL.md");
    std::fs::write(dir.join("notes.md"), "EXTRA_SECRET").expect("write notes.md");

    let mut policy = ExecutionPolicy::interactive_default();
    policy.disallowed_skills = vec!["deploy-prod".to_string()];

    let router = ToolRouter::new();
    let ctx = ctx_with_policy(&ws, policy);

    let deny_skill_md = router.execute_with_context(
        &make_call(
            "m1",
            "workspace_read_file",
            json!({ "path": ".agents/skills/helper-dir/SKILL.md" }),
        ),
        &ctx,
    );
    assert_eq!(deny_skill_md.status, "error");
    assert!(
        deny_skill_md.output.contains("skill_disallowed_by_policy"),
        "frontmatter name mismatch must be blocked: {}",
        deny_skill_md.output
    );

    let deny_sibling = router.execute_with_context(
        &make_call(
            "m2",
            "workspace_read_file",
            json!({ "path": ".agents/skills/helper-dir/notes.md" }),
        ),
        &ctx,
    );
    assert_eq!(deny_sibling.status, "error");
    assert!(
        deny_sibling.output.contains("skill_disallowed_by_policy"),
        "sibling file in disallowed skill dir must be blocked: {}",
        deny_sibling.output
    );

    let _ = std::fs::remove_dir_all(&ws);
}
