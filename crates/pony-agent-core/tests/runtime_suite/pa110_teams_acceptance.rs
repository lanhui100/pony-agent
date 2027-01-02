//! PA-110: 智能体派生与协作编排工具族黑盒验收测试
//!
//! 契约依据：`management/task-system/03_TASKS/PA-110-agent-teams-and-subagent-tools.md`

use std::sync::Arc;
use pony_agent_core::agent::subagent_runtime::{
    active_subagent_engine, enter_active_subagent_scope, ScopedSubagentContextGuard, SubagentRunOutcome, SubagentRuntimeScope, SubagentTurnEngine,
};
use pony_agent_core::agent::tools::{
    subagent, team_task_create, team_task_list, team_task_update, workflow,
    SubagentArgs, TeamTaskAction, TeamTaskCreateArgs, TeamTaskUpdateArgs,
    WorkflowArgs, WorkflowStep,
};

/// 测试专用 Stub 引擎：返回确定性的 SubagentRunOutcome，无需真实大模型连接。
struct AcceptanceStubEngine;

impl SubagentTurnEngine for AcceptanceStubEngine {
    fn run_turn(&self, _prompt: &str, _timeout_ms: u64) -> Result<SubagentRunOutcome, String> {
        Ok(SubagentRunOutcome {
            final_text: "Analysis completed successfully: codebase structure verified.".to_string(),
            session_id: "stub-ac01-session".to_string(),
        })
    }
}

fn ensure_subagent_engine_installed() -> ScopedSubagentContextGuard {
    let scope = Arc::new(SubagentRuntimeScope::new(None));
    scope.set_engine(Arc::new(AcceptanceStubEngine));
    let guard = enter_active_subagent_scope(scope);
    assert!(
        active_subagent_engine().is_some(),
        "PA-110: subagent 作用域引擎注入后必须可读"
    );
    guard
}

fn enter_unwired_scope() -> ScopedSubagentContextGuard {
    let scope = Arc::new(SubagentRuntimeScope::new(None));
    scope.set_unwired();
    enter_active_subagent_scope(scope)
}

#[test]
fn test_ac01_subagent_dispatch() {
    // 说明：subagent() 设计为 fail-closed，未注入 HostTurnEngine 时必然返回 capability_unavailable。
    // 在真实桌面运行中，HostTurnEngine 负责建栈并连真实 Provider；
    // 本验收用例验收的是编排层的派发语义（生成 subagent_id、status="completed"、output 正确捕获并回传），
    // 因此在此注入轻量 Stub 引擎完成端到端派发校验。
    let _scope_guard = ensure_subagent_engine_installed();

    let args = SubagentArgs {
        prompt: "Analyze rust codebase".to_string(),
        description: "Codebase analysis".to_string(),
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
    };
    let res = subagent(args).expect("subagent call should succeed");
    assert!(!res.subagent_id.is_empty());
    assert_eq!(res.status, "completed");
    assert!(res.output.is_some());
}

#[test]
fn test_ac02_workflow_dag_execution() {
    let args = WorkflowArgs {
        name: "test-pipeline".to_string(),
        steps: vec![
            WorkflowStep {
                id: "step1".to_string(),
                action: "compile".to_string(),
                depends_on: vec![],
            },
            WorkflowStep {
                id: "step2".to_string(),
                action: "test".to_string(),
                depends_on: vec!["step1".to_string()],
            },
        ],
    };
    let err = workflow(args).expect_err("legacy workflow stub must be disabled");
    assert!(
        err.contains("workflow_unimplemented"),
        "expected workflow_unimplemented error, got: {err}"
    );
}

#[test]
fn test_ac03_team_tasks_lifecycle_and_cas() {
    let create_args = TeamTaskCreateArgs {
        subject: "Implement PTY".to_string(),
        description: "Task description".to_string(),
        write_scopes: Some(vec!["src/agent/terminal.rs".to_string()]),
        blocked_by: None,
    };
    let task = team_task_create(create_args).expect("task create should succeed");
    assert_eq!(task.status, "pending");
    assert_eq!(task.revision, 1);

    // 认领
    let claim_args = TeamTaskUpdateArgs {
        task_id: task.task_id.clone(),
        expected_revision: task.revision,
        action: TeamTaskAction::Claim,
        owner: Some("executor-1".to_string()),
        subject: None,
        description: None,
        write_scopes: None,
        blocked_by: None,
    };
    let claimed = team_task_update(claim_args).expect("claim should succeed");
    assert_eq!(claimed.status, "in_progress");
    assert_eq!(claimed.revision, 2);

    // CAS 保护验证：旧 revision 应失败
    let stale_args = TeamTaskUpdateArgs {
        task_id: task.task_id.clone(),
        expected_revision: 1,
        action: TeamTaskAction::Complete,
        owner: None,
        subject: None,
        description: None,
        write_scopes: None,
        blocked_by: None,
    };
    assert!(team_task_update(stale_args).is_err(), "Stale update must fail");

    // 正确完成
    let comp_args = TeamTaskUpdateArgs {
        task_id: task.task_id.clone(),
        expected_revision: 2,
        action: TeamTaskAction::Complete,
        owner: None,
        subject: None,
        description: None,
        write_scopes: None,
        blocked_by: None,
    };
    let completed = team_task_update(comp_args).expect("complete should succeed");
    assert_eq!(completed.status, "completed");

    let list = team_task_list().expect("list should succeed");
    assert!(list.tasks.iter().any(|t| t.task_id == task.task_id));
}

#[test]
fn test_ac04_agent_teams_roster_and_mailbox() {
    let _scope_guard = enter_unwired_scope();
    use pony_agent_core::agent::tools::{list_agents, send_message, spawn_teammate, ListAgentsResult, SendMessageArgs, SpawnTeammateArgs};

    // 默认名册包含 Lead
    let initial_roster: ListAgentsResult = list_agents().expect("list_agents should succeed");
    assert!(initial_roster.agents.iter().any(|a| a.target == "lead"));

    // 动态派生 Teammate
    let spawn_res = spawn_teammate(SpawnTeammateArgs {
        name: "test-evaluator".to_string(),
        role: Some("evaluator".to_string()),
        description: "Evaluates security risks".to_string(),
        prompt: "Review diffs".to_string(),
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
        name: None,
        role: None,
    }).expect("spawn_teammate should succeed");

    assert_eq!(spawn_res.member.target, "test-evaluator");

    // 向 Teammate 投递消息
    let msg_res = send_message(SendMessageArgs {
        target: "test-evaluator".to_string(),
        message: "Verify sandbox boundaries".to_string(),
        mode: None,
    }).expect("send_message should succeed");
    assert!(msg_res.delivered);

    // 向不存在的目标投递必须失败
    let fail_res = send_message(SendMessageArgs {
        target: "non-existent-agent".to_string(),
        message: "hello".to_string(),
        mode: None,
    });
    assert!(fail_res.is_err());
}

/// AC-05 队列/插队（Steer）顺序语义。
///
/// ## wave-61 v1.3 迁移说明（Lead 一票裁决，Test Agent 执行）
///
/// - **旧断言**：3 次 `orchestration/tools::send_message(...)`（Queue、Queue、Steer）后
///   `drain_inbox` 必须原样读到 **3 条**消息（`messages[0]`=插队，`[1]`/`[2]`=常规）。
/// - **新断言**：同样 3 次入队改经 additive seam `orchestration::enqueue_message(...)`（纯入队，
///   不驱动、不改状态机），`drain_inbox` 的四条顺序断言**逐字不变**。
/// - **理由**：Executor 按 wave-61 C7 让 `send_message` 在入队后**立即后台驱动**队友 turn（真实执行），
///   后台消费会把队列读空，与本用例「队列语义」的观测面互斥（实测竞态 `left:4 / right:3`、
///   复跑为 `0`）。队列顺序语义改由 `enqueue_message` 这条纯入队 seam 验证；
///   「入队即真实驱动 + 回执」语义由 wave-61 `c7_send_message_drives_teammate_turn` 覆盖。
/// - **未放宽**：断言条数、顺序、`is_steer` 标志、`messages.len()==3` 精确相等全部保持原样；
///   下方 `interrupt_agent` 段一字未改。
#[test]
fn test_ac05_message_queuing_and_steering() {
    let _scope_guard = enter_unwired_scope();
    use pony_agent_core::agent::orchestration::enqueue_message;
    use pony_agent_core::agent::tools::{
        drain_inbox, interrupt_agent, spawn_teammate, InterruptAgentArgs, MessageDeliveryMode,
        ReadInboxArgs, SendMessageArgs, SpawnTeammateArgs, TeammateStatus,
    };

    let target = "steer-worker".to_string();
    spawn_teammate(SpawnTeammateArgs {
        name: "steer-worker".to_string(),
        role: Some("worker".to_string()),
        description: "Worker for steering test".to_string(),
        prompt: "Run tasks".to_string(),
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
    }).unwrap();

    // 1. 发送普通排队消息 (Queue / FIFO)
    //    wave-61 v1.3：改用纯入队 seam（不驱动），避免后台消费与本用例的顺序观测竞态。
    enqueue_message(SendMessageArgs {
        target: target.clone(),
        message: "Regular task 1".to_string(),
        mode: Some(MessageDeliveryMode::Queue),
    }).unwrap();

    enqueue_message(SendMessageArgs {
        target: target.clone(),
        message: "Regular task 2".to_string(),
        mode: Some(MessageDeliveryMode::Queue),
    }).unwrap();

    // 2. 发送紧急插队消息 (Steer / Head Priority)
    enqueue_message(SendMessageArgs {
        target: target.clone(),
        message: "Emergency steer instruction!".to_string(),
        mode: Some(MessageDeliveryMode::Steer),
    }).unwrap();

    // 3. 消费信箱并检验顺序：插队消息应排在首位
    let inbox = drain_inbox(ReadInboxArgs { target: target.clone() }).unwrap();
    assert_eq!(inbox.messages.len(), 3);
    assert_eq!(inbox.messages[0].content, "Emergency steer instruction!");
    assert!(inbox.messages[0].is_steer);
    assert_eq!(inbox.messages[1].content, "Regular task 1");
    assert_eq!(inbox.messages[2].content, "Regular task 2");

    // 4. 打断智能体中断状态测试
    let int_res = interrupt_agent(InterruptAgentArgs {
        target: target.clone(),
        reason: Some("Manual user interrupt".to_string()),
    }).unwrap();
    assert!(int_res.success);
    // B1795535505312：中断是独立终态，与「正常收口」的 Inactive 可区分。
    assert_eq!(int_res.new_status, TeammateStatus::Interrupted);
}

// ─────────────────────────────────────────────────────────────────────────────
// Wave-61 C1.7：团队/子代理工具的中文展示名（工具消息行中文映射）
// ─────────────────────────────────────────────────────────────────────────────

/// C1.7：9 项团队/子代理工具的 `display_name_zh` 必须全部非空且为约定中文名。
///
/// 回归背景：`tool_display_metadata_for_name` 原按 CamelCase 产品名匹配，而团队工具的产品名
/// 是小写原名透传（`model_visible_tool_name_opt` 的 C1.6 分支），导致工具消息行
/// `display_name_zh == None`，只能回落显示英文 `canonicalToolName`/`toolName`。
#[test]
fn test_ac06_team_tool_display_name_zh() {
    use pony_agent_core::agent::tools::tool_display_metadata_for_name;

    let expected = [
        ("subagent", "子代理"),
        ("spawn_teammate", "派生队友"),
        ("list_agents", "队友列表"),
        ("send_message", "发消息"),
        ("interrupt_agent", "中断队友"),
        ("drain_inbox", "读信箱"),
        ("team_task_create", "建任务"),
        ("team_task_update", "更新任务"),
        ("team_task_list", "任务板"),
    ];

    for (name, zh) in expected {
        let display = tool_display_metadata_for_name(name);
        assert_eq!(
            display.display_name_zh.as_deref(),
            Some(zh),
            "{name} 的工具消息中文展示名必须为 {zh}"
        );
    }
}
