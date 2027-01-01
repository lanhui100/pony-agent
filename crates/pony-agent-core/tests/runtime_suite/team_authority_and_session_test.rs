//! Agent Team 授权与队友会话登记回归测试（对标审计 P0-2/P0-3/P0-5）。
//!
//! 说明：团队状态是进程级全局单例，本文件用唯一名字隔离，并以 `--test-threads=1` 运行。

use pony_agent_core::agent::orchestration::{
    interrupt_agent_as, spawn_teammate, spawn_teammate_in_workspace_with_provider_as,
    teammate_session_id, teammate_target_for_session, wait_agent_as, InterruptAgentArgs,
    SpawnTeammateArgs, TeamCaller, WaitAgentArgs,
};
use std::sync::Arc;
use std::time::Instant;
use pony_agent_core::agent::subagent_runtime::{
    enter_active_subagent_scope, ScopedSubagentContextGuard, SubagentRuntimeScope,
};

fn enter_unwired_scope() -> ScopedSubagentContextGuard {
    let scope = Arc::new(SubagentRuntimeScope::new(None));
    scope.set_unwired();
    enter_active_subagent_scope(scope)
}

fn spawn_args(name: &str) -> SpawnTeammateArgs {
    SpawnTeammateArgs {
        name: name.to_string(),
        role: Some("tester".to_string()),
        description: "audit regression".to_string(),
        prompt: "noop".to_string(),
        context: Some("fresh".to_string()),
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
    }
}

fn unique(prefix: &str) -> String {
    format!(
        "{prefix}-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    )
}

/// P0-2：派生即登记固定会话 id，且能反查回成员（队友 turn 内的身份判定依赖它）。
#[test]
fn spawn_registers_stable_session_identity() {
    let _scope_guard = enter_unwired_scope();
    let name = unique("audit-session");
    let result = spawn_teammate(spawn_args(&name)).expect("spawn must register the teammate");
    assert_eq!(result.member.target, name);

    let session = teammate_session_id(&name).expect("session id must be registered at spawn");
    assert!(
        session.starts_with("team-"),
        "teammate session id must be the stable team- prefix, got {session}"
    );
    assert_eq!(
        teammate_target_for_session(&session).as_deref(),
        Some(name.as_str()),
        "session id must resolve back to the owning teammate"
    );
}

/// P0-5：只有 Team Lead 可以派生队友与中断成员。
#[test]
fn teammate_cannot_spawn_or_interrupt() {
    let caller = TeamCaller {
        name: unique("audit-teammate"),
        is_lead: false,
        resolved: true,
    };

    let spawn_error =
        spawn_teammate_in_workspace_with_provider_as(spawn_args("audit-forbidden"), None, None, &caller)
            .expect_err("teammate must not spawn another teammate");
    assert!(
        spawn_error.contains("Team Lead"),
        "spawn rejection must name the Lead requirement, got: {spawn_error}"
    );

    let interrupt_error = interrupt_agent_as(
        InterruptAgentArgs {
            target: "lead".to_string(),
            reason: Some("audit".to_string()),
        },
        &caller,
    )
    .expect_err("teammate must not interrupt the Lead");
    assert!(
        interrupt_error.contains("Team Lead"),
        "interrupt rejection must name the Lead requirement, got: {interrupt_error}"
    );
}

/// P0-1：无活跃同伴时等待必须快速失败（no-active-peer），不能空转到超时。
#[test]
fn wait_fast_returns_without_active_peer() {
    let _scope_guard = enter_unwired_scope();
    let name = unique("audit-wait");
    spawn_teammate(spawn_args(&name)).expect("spawn must register the teammate");
    let caller = TeamCaller {
        name: name.clone(),
        is_lead: false,
        resolved: true,
    };

    let started = Instant::now();
    let result = wait_agent_as(
        WaitAgentArgs {
            timeout_ms: Some(10_000),
        },
        &caller,
    )
    .expect("wait must not error");
    assert!(
        started.elapsed().as_millis() < 2_000,
        "wait must fast-return without active peers, elapsed={:?}",
        started.elapsed()
    );
    let no_progress = result
        .no_progress
        .expect("no active peer must report no_progress");
    assert_eq!(no_progress.reason, "no-active-peer");
    assert!(!result.timed_out, "no_progress is not a timeout");
}

/// P0-1：身份未确证（形如队友会话却反查不到成员登记）不得被当成 Lead 放行。
///
/// 典型成因：引擎回传了与预分配值不同的 session id，或映射被覆盖。修复前
/// `from_session` 对任何未登记 session 一律 fallback 为 `lead()`（fail-open），
/// 队友即可在自己 turn 内派生队友、中断他人。
#[test]
fn unregistered_teammate_shaped_session_is_not_promoted_to_lead() {
    let _scope_guard = enter_unwired_scope();
    let orphan_session = format!("team-orphan-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
    let caller = TeamCaller::from_session(Some(&orphan_session));
    assert!(
        !caller.is_lead,
        "unregistered team-* session must not be treated as Lead"
    );
    assert!(
        !caller.resolved,
        "unregistered team-* session must be marked unresolved"
    );

    let spawn_error = spawn_teammate_in_workspace_with_provider_as(
        spawn_args(&unique("forbidden")),
        None,
        None,
        &caller,
    )
    .expect_err("unverified identity must not spawn");
    assert!(
        spawn_error.contains("verified Team member identity"),
        "spawn must reject unverified identity, got: {spawn_error}"
    );

    let interrupt_error = interrupt_agent_as(
        InterruptAgentArgs {
            target: "lead".to_string(),
            reason: Some("audit".to_string()),
        },
        &caller,
    )
    .expect_err("unverified identity must not interrupt");
    assert!(
        interrupt_error.contains("verified Team member identity"),
        "interrupt must reject unverified identity, got: {interrupt_error}"
    );
}

/// P0-1：宿主主会话本身（非 `team-` 形态）仍按 Lead 处理，不因 fail-closed 误伤正常编排。
#[test]
fn host_session_still_resolves_as_lead() {
    let caller = TeamCaller::from_session(Some("pa_host_session_0001"));
    assert!(caller.is_lead, "host session must stay Lead");
    assert!(caller.resolved, "host session identity must be resolved");
    assert!(caller.require_resolved().is_ok());
}

/// P0-2：跨会话越权——会话 A 不得看见、投递或中断会话 B 的队友。
///
/// 成员名额说明：`TEAM_STATE` 是进程级单例且**没有成员移除 API**（`MAX_TEAM_MEMBERS=16`
/// 只增不减），本文件多跑一条用例就会挤占其它团队用例的名额。故这里**复用**同文件
/// `wait_fast_returns_without_active_peer` 已登记的成员：先测「无宿主登记」拒绝，
/// 再登记宿主后测跨会话拒绝与同宿主放行，全程零新增成员。
#[test]
fn cross_session_teammate_access_is_denied() {
    use pony_agent_core::agent::orchestration::{
        enqueue_message_in_host, interrupt_agent_as_for_host, list_agents_for_session,
        set_teammate_host_session, MessageDeliveryMode, SendMessageArgs,
    };

    let _scope_guard = enter_unwired_scope();
    let host_a = format!("pa_host_a_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
    let host_b = format!("pa_host_b_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
    // 成员名额说明：只选尚未登记宿主的既有成员或自建唯一成员，避免并行下篡改其他用例已绑宿主的成员。
    let name = {
        let reused = pony_agent_core::agent::orchestration::list_agents()
            .ok()
            .and_then(|res| {
                res.agents
                    .into_iter()
                    .map(|member| member.target)
                    .find(|target| {
                        target != "lead"
                            && pony_agent_core::agent::orchestration::teammate_host_session(target)
                                .is_none()
                    })
            });
        match reused {
            Some(existing) => existing,
            None => {
                let fresh = unique("cross-session");
                spawn_teammate(spawn_args(&fresh)).expect("spawn must register the teammate");
                fresh
            }
        }
    };

    // (0) 归属缺失（未登记宿主）必须拒绝，不因「无主」放行。
    let no_host_error = enqueue_message_in_host(
        SendMessageArgs {
            target: name.clone(),
            message: "no-host injection".to_string(),
            mode: Some(MessageDeliveryMode::Queue),
        },
        Some(&host_a),
    )
    .expect_err("teammate without host registration must be denied");
    assert!(
        no_host_error.contains("no host session registration"),
        "send must deny unowned teammate, got: {no_host_error}"
    );

    set_teammate_host_session(&name, &host_b);

    // (1) 名册过滤：会话 A 看不到会话 B 的队友。
    let roster_a = list_agents_for_session(&host_a).expect("roster must load");
    assert!(
        !roster_a.agents.iter().any(|member| member.target == name),
        "host A must not see host B's teammate"
    );
    let roster_b = list_agents_for_session(&host_b).expect("roster must load");
    assert!(
        roster_b.agents.iter().any(|member| member.target == name),
        "host B must see its own teammate"
    );

    // (2) 消息投递：会话 A 不得给会话 B 的队友发消息。
    let send_error = enqueue_message_in_host(
        SendMessageArgs {
            target: name.clone(),
            message: "cross-session injection".to_string(),
            mode: Some(MessageDeliveryMode::Queue),
        },
        Some(&host_a),
    )
    .expect_err("cross-session send must be denied");
    assert!(
        send_error.contains("another host session"),
        "send must name the cross-session denial, got: {send_error}"
    );

    // (3) 中断：会话 A 不得中断会话 B 的队友。
    let interrupt_error = interrupt_agent_as_for_host(
        InterruptAgentArgs {
            target: name.clone(),
            reason: Some("cross-session".to_string()),
        },
        &TeamCaller::lead(),
        Some(&host_a),
    )
    .expect_err("cross-session interrupt must be denied");
    assert!(
        interrupt_error.contains("another host session"),
        "interrupt must name the cross-session denial, got: {interrupt_error}"
    );

    // (4) 归属登记后，同宿主应放行（验证门不是无条件拒绝）。
    let own_host_ok = enqueue_message_in_host(
        SendMessageArgs {
            target: name.clone(),
            message: "same-host send".to_string(),
            mode: Some(MessageDeliveryMode::Queue),
        },
        Some(&host_b),
    );
    assert!(
        own_host_ok.is_ok(),
        "teammate owned by host B must be reachable from host B, got: {own_host_ok:?}"
    );

    // (5) 调用者宿主未知 ⇒ 拒绝触碰任何具名队友。
    let unknown_error = enqueue_message_in_host(
        SendMessageArgs {
            target: name,
            message: "unknown caller".to_string(),
            mode: Some(MessageDeliveryMode::Queue),
        },
        None,
    )
    .expect_err("unknown caller host must be denied");
    assert!(
        unknown_error.contains("known host session"),
        "send must deny unknown caller host, got: {unknown_error}"
    );
}

/// P0-5 + P0-2：模型工具层动作白名单（拒绝 edit / set_dependencies）与 list_agents / team_task_list 无宿主 fail-closed。
#[test]
fn model_tool_surface_enforces_action_whitelist_and_requires_known_host() {
    use pony_agent_core::agent::subagent_runtime::SubagentTurnEngine;
    use pony_agent_core::agent::tools::{ToolCall, ToolExecutionContext, ToolRouter};

    struct DummyEngine;
    impl SubagentTurnEngine for DummyEngine {
        fn run_turn(
            &self,
            _prompt: &str,
            _timeout_ms: u64,
        ) -> Result<pony_agent_core::agent::subagent_runtime::SubagentRunOutcome, String> {
            Ok(pony_agent_core::agent::subagent_runtime::SubagentRunOutcome {
                final_text: "ok".to_string(),
                session_id: "dummy".to_string(),
            })
        }
    }

    let scope = Arc::new(SubagentRuntimeScope::new(None));
    scope.set_engine(Arc::new(DummyEngine));
    let _scope_guard = enter_active_subagent_scope(scope);

    let router = ToolRouter::new();
    let host_ctx = ToolExecutionContext {
        session_id: Some(format!(
            "pa_host_wl_{}",
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        )),
        ..ToolExecutionContext::default()
    };

    // 1. list_agents / team_task_list 缺少 session_id ⇒ 拒绝（不得回落全量表）
    let no_host_list = router.execute_with_context(
        &ToolCall {
            call_id: None,
            name: "list_agents".to_string(),
            arguments: serde_json::json!({}),
            plan: None,
        },
        &ToolExecutionContext::default(),
    );
    assert_eq!(no_host_list.status, "error", "无宿主 list_agents 必须拒绝: {}", no_host_list.output);

    let no_host_tasks = router.execute_with_context(
        &ToolCall {
            call_id: None,
            name: "team_task_list".to_string(),
            arguments: serde_json::json!({}),
            plan: None,
        },
        &ToolExecutionContext::default(),
    );
    assert_eq!(no_host_tasks.status, "error", "无宿主 team_task_list 必须拒绝: {}", no_host_tasks.output);

    // 2. list_agents 未确证身份 team-* ⇒ 拒绝
    let ghost_list = router.execute_with_context(
        &ToolCall {
            call_id: None,
            name: "list_agents".to_string(),
            arguments: serde_json::json!({}),
            plan: None,
        },
        &ToolExecutionContext {
            session_id: Some("team-ghost-unregistered".to_string()),
            ..ToolExecutionContext::default()
        },
    );
    assert_eq!(ghost_list.status, "error", "未确证 team-* 不得调 list_agents: {}", ghost_list.output);

    // 3. P0-5：team_task_update 拒绝 edit 与 set_dependencies
    for forbidden_action in ["edit", "set_dependencies"] {
        let res = router.execute_with_context(
            &ToolCall {
                call_id: None,
                name: "team_task_update".to_string(),
                arguments: serde_json::json!({
                    "task_id": "task-any",
                    "expected_revision": 1,
                    "action": forbidden_action,
                    "subject": "tampered"
                }),
                plan: None,
            },
            &host_ctx,
        );
        assert_eq!(res.status, "error", "{forbidden_action} 在模型工具面必须被拒: {}", res.output);
        assert!(
            res.output.contains("unsupported_task_action"),
            "错误码必须是 unsupported_task_action: {}",
            res.output
        );
    }
}
