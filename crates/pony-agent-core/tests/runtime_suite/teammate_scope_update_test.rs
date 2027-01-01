//! B1797337463915 验收测试：Lead 动态更新已派生队友的 `write_scopes` / `allowed_tools`。
//!
//! 覆盖：
//! 1. Lead 更新 `write_scopes` 后 `list_agents()` 立即反映，下一轮驱动沿用原 `session_id`
//!    并按新写域判定（新路径允许、旧路径拒绝）；传 `[]` 清空为只读（全路径拒绝）。
//! 2. 非 Lead（队友会话）调用 `update_teammate_scope` 被拒绝，原写域不被修改。
//! 3. 非法 `write_scopes`（如非尾部 `/**`）fail-fast 拒绝，且 `write_scopes` 与 `allowed_tools` 均保持原值。
//! 4. 同时省略 `write_scopes` 与 `allowed_tools` 时拒绝空补丁。

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use pony_agent_core::agent::orchestration::{
    self, list_agents, send_message, teammate_session_id, MessageDeliveryMode, SendMessageArgs,
    SpawnTeammateArgs, TeammateMember,
};
use pony_agent_core::agent::orchestration_registry::{with_team_registry, TeamRegistry};
use pony_agent_core::agent::subagent_runtime::{
    enter_active_subagent_scope, SubagentRunOutcome, SubagentRunRequest, SubagentRuntimeScope,
    SubagentTurnEngine,
};
use pony_agent_core::agent::tools::{ToolCall, ToolExecutionContext, ToolRouter};
use pony_protocol::tool_contract::TOOL_UPDATE_TEAMMATE_SCOPE;
use pony_tools::write_scope_match::rel_path_matches_write_scopes;
use serde_json::{json, Value};

#[derive(Debug, Clone, PartialEq, Eq)]
struct CapturedTurn {
    session_id: Option<String>,
    write_scopes: Option<Vec<String>>,
    allowed_tools: Option<Vec<String>>,
}

#[derive(Clone, Default)]
struct RecordingEngine {
    inner: Arc<(Mutex<Vec<CapturedTurn>>, Condvar)>,
}

impl RecordingEngine {
    fn new() -> Self {
        Self::default()
    }

    fn wait_for_turns(&self, expected: usize, timeout: Duration) -> Vec<CapturedTurn> {
        let (lock, cvar) = &*self.inner;
        let deadline = Instant::now() + timeout;
        let mut guard = lock.lock().expect("recording engine mutex poisoned");
        while guard.len() < expected {
            let now = Instant::now();
            assert!(
                now < deadline,
                "timed out waiting for {expected} turn(s); captured {}",
                guard.len()
            );
            let (next_guard, _) = cvar
                .wait_timeout(guard, deadline - now)
                .expect("recording engine condvar wait failed");
            guard = next_guard;
        }
        guard.clone()
    }
}

impl SubagentTurnEngine for RecordingEngine {
    fn run_turn(&self, _prompt: &str, _timeout_ms: u64) -> Result<SubagentRunOutcome, String> {
        Ok(SubagentRunOutcome {
            final_text: "stub-reply".to_string(),
            session_id: "stub-fallback".to_string(),
        })
    }

    fn run_turn_request(&self, request: &SubagentRunRequest<'_>) -> Result<SubagentRunOutcome, String> {
        let sid = request
            .session_id
            .map(str::to_string)
            .unwrap_or_else(|| "stub-generated".to_string());
        let (lock, cvar) = &*self.inner;
        let mut guard = lock.lock().expect("recording engine mutex poisoned");
        guard.push(CapturedTurn {
            session_id: request.session_id.map(str::to_string),
            write_scopes: request.write_scopes.map(<[String]>::to_vec),
            allowed_tools: request.allowed_tools.map(<[String]>::to_vec),
        });
        cvar.notify_all();
        Ok(SubagentRunOutcome {
            final_text: "stub-reply".to_string(),
            session_id: sid,
        })
    }
}

fn spawn_args(
    name: &str,
    write_scopes: Option<Vec<String>>,
    allowed_tools: Option<Vec<String>>,
) -> SpawnTeammateArgs {
    SpawnTeammateArgs {
        name: name.to_string(),
        role: Some("worker".to_string()),
        description: "scope update acceptance".to_string(),
        prompt: String::new(),
        context: None,
        provider_id: None,
        model_id: None,
        write_scopes,
        allowed_tools,
        use_worktree: None,
        model: None,
        tier: None,
        required_capabilities: None,
        reasoning_effort: None,
        preset: None,
        timeout: None,
        external_agent: None,
    }
}

fn call_update_scope(
    router: &ToolRouter,
    session_id: Option<&str>,
    arguments: Value,
) -> Value {
    let call = ToolCall {
        call_id: None,
        name: TOOL_UPDATE_TEAMMATE_SCOPE.to_string(),
        arguments,
        plan: None,
    };
    let context = ToolExecutionContext {
        session_id: session_id.map(str::to_string),
        ..Default::default()
    };
    let result = router.execute_with_context(&call, &context);
    serde_json::from_str(&result.output)
        .expect("update_teammate_scope 输出必须是合法 JSON")
}

fn find_member(target: &str) -> TeammateMember {
    let roster = list_agents().expect("list_agents 必须成功");
    roster
        .agents
        .into_iter()
        .find(|m| m.target.eq_ignore_ascii_case(target))
        .unwrap_or_else(|| panic!("teammate `{target}` not found in list_agents()"))
}

fn path_allowed(scopes: &Option<Vec<String>>, rel_path: &str) -> bool {
    match scopes {
        None => true,
        Some(list) => rel_path_matches_write_scopes(rel_path, list),
    }
}

#[test]
fn lead_updates_teammate_write_scopes_and_next_turn_enforces_new_scope() {
    with_team_registry(Arc::new(TeamRegistry::new()), || {
        let engine = RecordingEngine::new();
        let scope = Arc::new(SubagentRuntimeScope::new(None));
        scope.set_engine(Arc::new(engine.clone()) as Arc<dyn SubagentTurnEngine>);
        let _scope_guard = enter_active_subagent_scope(scope);

        let name = format!("scope-alpha-{}", std::process::id());
        let spawned = orchestration::spawn_teammate_in_workspace(
            spawn_args(
                &name,
                Some(vec!["crates/old/**".into()]),
                Some(vec!["Read".into(), "Edit".into()]),
            ),
            None,
        )
        .expect("spawn 必须成功");
        let target = spawned.member.target.clone();

        // 首轮驱动建立基线 session_id 与旧写域。
        send_message(SendMessageArgs {
            target: target.clone(),
            message: "initial task".to_string(),
            mode: Some(MessageDeliveryMode::Queue),
        })
        .expect("initial send_message 必须成功");
        let turns = engine.wait_for_turns(1, Duration::from_secs(5));
        let initial_session_id = turns[0].session_id.clone();
        assert!(initial_session_id.is_some(), "队友应持有固定 session_id");
        assert_eq!(turns[0].write_scopes, Some(vec!["crates/old/**".into()]));

        // Lead 动态更新 write_scopes；省略 allowed_tools（保持不变）。
        let router = ToolRouter::new();
        let resp = call_update_scope(
            &router,
            None,
            json!({
                "target": target.to_uppercase(),
                "write_scopes": ["crates/new/**"],
            }),
        );
        assert_eq!(resp["ok"], json!(true), "Lead 更新应成功: {resp}");

        let member = find_member(&target);
        assert_eq!(member.write_scopes, Some(vec!["crates/new/**".into()]));

        // 下一轮沿用原 session_id 并切到新写域。
        send_message(SendMessageArgs {
            target: target.clone(),
            message: "follow-up task".to_string(),
            mode: Some(MessageDeliveryMode::Queue),
        })
        .expect("follow-up send_message 必须成功");
        let turns = engine.wait_for_turns(2, Duration::from_secs(5));
        let second = &turns[1];
        assert_eq!(second.session_id, initial_session_id, "不得重建会话");
        assert_eq!(second.write_scopes, Some(vec!["crates/new/**".into()]));
        assert_eq!(
            second.allowed_tools,
            Some(vec!["Read".into(), "Edit".into()]),
            "未传 allowed_tools 必须保持不变"
        );
        assert!(
            path_allowed(&second.write_scopes, "crates/new/lib.rs"),
            "新写域路径必须允许"
        );
        assert!(
            !path_allowed(&second.write_scopes, "crates/old/lib.rs"),
            "旧写域路径必须拒绝"
        );

        // 显式传空数组 [] ⇒ 清空为只读。
        let clear_resp = call_update_scope(
            &router,
            None,
            json!({
                "target": target,
                "write_scopes": [],
            }),
        );
        assert_eq!(clear_resp["ok"], json!(true), "清空为只读应成功: {clear_resp}");
        assert_eq!(find_member(&target).write_scopes, Some(vec![]));

        send_message(SendMessageArgs {
            target: target.clone(),
            message: "read-only task".to_string(),
            mode: Some(MessageDeliveryMode::Queue),
        })
        .expect("read-only send_message 必须成功");
        let turns = engine.wait_for_turns(3, Duration::from_secs(5));
        let third = &turns[2];
        assert_eq!(third.session_id, initial_session_id);
        assert_eq!(third.write_scopes, Some(vec![]));
        assert!(!path_allowed(&third.write_scopes, "crates/new/lib.rs"));
        assert!(!path_allowed(&third.write_scopes, "crates/old/lib.rs"));

        // 显式传 allowed_tools: [] ⇒ 清除自定义工具白名单限制（恢复队友默认可用工具集，下发 None 而非 Some([]) 全禁）。
        let clear_tools_resp = call_update_scope(
            &router,
            None,
            json!({
                "target": target,
                "allowed_tools": [],
            }),
        );
        assert_eq!(
            clear_tools_resp["ok"],
            json!(true),
            "清空工具白名单应成功: {clear_tools_resp}"
        );
        assert!(
            clear_tools_resp.get("allowed_tools").is_none()
                || clear_tools_resp["allowed_tools"].is_null(),
            "清空后响应中的 allowed_tools 必须缺席/为 null（None）: {clear_tools_resp}"
        );

        send_message(SendMessageArgs {
            target: target.clone(),
            message: "restored default tools task".to_string(),
            mode: Some(MessageDeliveryMode::Queue),
        })
        .expect("restored default tools send_message 必须成功");
        let turns = engine.wait_for_turns(4, Duration::from_secs(5));
        let fourth = &turns[3];
        assert_eq!(fourth.session_id, initial_session_id);
        assert_eq!(
            fourth.allowed_tools, None,
            "allowed_tools=[] 必须清除白名单限制（下发 None 以恢复队友默认工具集，而非 Some([]) 全禁）"
        );
        assert_eq!(
            fourth.write_scopes,
            Some(vec![]),
            "未传 write_scopes 时既有只读写域必须保持不变"
        );
    });
}

#[test]
fn teammate_cannot_call_update_teammate_scope() {
    with_team_registry(Arc::new(TeamRegistry::new()), || {
        let engine = RecordingEngine::new();
        let scope = Arc::new(SubagentRuntimeScope::new(None));
        scope.set_engine(Arc::new(engine.clone()) as Arc<dyn SubagentTurnEngine>);
        let _scope_guard = enter_active_subagent_scope(scope);

        let name = format!("scope-beta-{}", std::process::id());
        let spawned = orchestration::spawn_teammate_in_workspace(
            spawn_args(&name, Some(vec!["crates/safe/**".into()]), None),
            None,
        )
        .expect("spawn 必须成功");
        let target = spawned.member.target.clone();

        send_message(SendMessageArgs {
            target: target.clone(),
            message: "register session".to_string(),
            mode: Some(MessageDeliveryMode::Queue),
        })
        .expect("send_message 必须成功");
        let _ = engine.wait_for_turns(1, Duration::from_secs(5));

        let teammate_sid = teammate_session_id(&target).expect("队友 session_id 必须已登记");
        let router = ToolRouter::new();
        let resp = call_update_scope(
            &router,
            Some(&teammate_sid),
            json!({
                "target": target,
                "write_scopes": ["crates/other/**"],
            }),
        );
        assert_eq!(resp["ok"], json!(false), "队友调用必须被拒绝: {resp}");
        assert_eq!(
            find_member(&target).write_scopes,
            Some(vec!["crates/safe/**".into()]),
            "被拒后原写域不得被改动"
        );
    });
}

#[test]
fn invalid_write_scopes_fails_fast_without_mutating_prior_state() {
    with_team_registry(Arc::new(TeamRegistry::new()), || {
        let engine = RecordingEngine::new();
        let scope = Arc::new(SubagentRuntimeScope::new(None));
        scope.set_engine(Arc::new(engine.clone()) as Arc<dyn SubagentTurnEngine>);
        let _scope_guard = enter_active_subagent_scope(scope);

        let name = format!("scope-gamma-{}", std::process::id());
        let spawned = orchestration::spawn_teammate_in_workspace(
            spawn_args(
                &name,
                Some(vec!["crates/safe/**".into()]),
                Some(vec!["Read".into()]),
            ),
            None,
        )
        .expect("spawn 必须成功");
        let target = spawned.member.target.clone();

        let router = ToolRouter::new();
        let resp = call_update_scope(
            &router,
            None,
            json!({
                "target": target,
                "write_scopes": ["src/**/bad.rs"],
                "allowed_tools": ["Edit"],
            }),
        );
        assert_eq!(resp["ok"], json!(false), "非法写域必须 fail-fast 拒绝: {resp}");
        assert_eq!(
            find_member(&target).write_scopes,
            Some(vec!["crates/safe/**".into()])
        );

        send_message(SendMessageArgs {
            target: target.clone(),
            message: "verify unchanged".to_string(),
            mode: Some(MessageDeliveryMode::Queue),
        })
        .expect("send_message 必须成功");
        let turns = engine.wait_for_turns(1, Duration::from_secs(5));
        assert_eq!(turns[0].write_scopes, Some(vec!["crates/safe/**".into()]));
        assert_eq!(turns[0].allowed_tools, Some(vec!["Read".into()]));
    });
}

#[test]
fn update_teammate_scope_rejects_empty_patch() {
    with_team_registry(Arc::new(TeamRegistry::new()), || {
        let engine = RecordingEngine::new();
        let scope = Arc::new(SubagentRuntimeScope::new(None));
        scope.set_engine(Arc::new(engine) as Arc<dyn SubagentTurnEngine>);
        let _scope_guard = enter_active_subagent_scope(scope);

        let name = format!("scope-delta-{}", std::process::id());
        let spawned = orchestration::spawn_teammate_in_workspace(
            spawn_args(&name, Some(vec!["crates/keep/**".into()]), None),
            None,
        )
        .expect("spawn 必须成功");
        let target = spawned.member.target.clone();

        let router = ToolRouter::new();
        let resp = call_update_scope(
            &router,
            None,
            json!({
                "target": target,
            }),
        );
        assert_eq!(resp["ok"], json!(false), "空补丁必须拒绝: {resp}");
        assert_eq!(
            find_member(&target).write_scopes,
            Some(vec!["crates/keep/**".into()])
        );
    });
}
