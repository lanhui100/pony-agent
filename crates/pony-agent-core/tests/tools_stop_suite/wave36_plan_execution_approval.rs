//! W36（2026-11-27 重写）：**Plan 模式审核闸门**取代原 `Draft → Executing` 审批面。
//!
//! 旧契约 `.dev-team/contracts/wave-36-pa138-145.md` §4 冻结的是 `PlanStore` 步骤机的
//! `plan_execution_approval` 证据（绑定 `(session_id, plan_id)` + TTL + 一次性消费）。
//! 步骤机已下线（ADR `2026-11-27-plan-mode-dsh-alignment-and-task-count`），审批面收敛为：
//!
//! | 旧契约 | 新契约（本文件） |
//! |---|---|
//! | 「宿主注入 `plan_execution_approval` 才能 Draft → Executing」 | 「**用户批准 `ExitPlanMode` 提交的方案**才能退出 Plan 模式」 |
//! | 模型参数不得伪造审批（C-141-3） | 模型参数只能**提交方案**（`ExitPlanMode`），批准只能由宿主 `plan_mode_review(true)` 落 |
//! | 一次性 `(session, plan)` 证据 | 审批是一次性状态迁移：批准后 `active=false`，再次进入需重新提交 |
//! | 审批不能解锁普通写工具（C-141-7） | 批准后写/执行工具**立即解锁**；未批准则一直被 `plan_mode_gate` 拦 |
//!
//! 断言 ID（C141′）：审批状态只能由宿主产生、会话隔离、批准前写工具被拦、批准后解锁、
//! 「继续规划」不放大权限、跨会话不得互相批准。

use pony_agent_core::agent::control_plane::HostControlPlaneBuilder;
use pony_agent_core::agent::dispatcher::DispatchContext;
use pony_agent_core::agent::dispatcher_composites::GovernedToolExecutor;
use pony_agent_core::agent::governed_executor::build_governed_executor;
use pony_agent_core::agent::runtime::AgentRuntimeBuilder;
use pony_agent_core::agent::session::SessionStore;
use pony_agent_core::agent::tools::{ToolCall, ToolExecutionContext, ToolExecutor};
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_workspace() -> PathBuf {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "pony-wave36-c141-{}-{seq}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("create c141 test workspace");
    root
}

fn session(name: &str) -> String {
    format!("c141-{name}-{}", uuid::Uuid::new_v4())
}

fn plan_control_plane() -> pony_agent_core::agent::control_plane::HostControlPlane {
    HostControlPlaneBuilder::new()
        .runtime(
            AgentRuntimeBuilder::new()
                .session_store(SessionStore::memory_only())
                .build(),
        )
        .build()
}

fn write_call(path: &str) -> ToolCall {
    ToolCall {
        call_id: Some(format!("call-{path}")),
        name: "workspace_write_file".to_string(),
        arguments: json!({ "path": path, "content": "hello", "description": "写入测试文件" }),
        plan: None,
    }
}

fn execute_in_session(
    executor: &GovernedToolExecutor,
    session_id: &str,
    call: &ToolCall,
) -> String {
    let exec_context = ToolExecutionContext {
        dispatch_context: Some(DispatchContext {
            session_id: Some(session_id.to_string()),
            ..DispatchContext::default()
        }),
        ..ToolExecutionContext::default()
    };
    executor.execute_with_context(call, &exec_context).status
}

fn error_code(output: &str) -> Option<String> {
    let parsed: Value = serde_json::from_str(output).ok()?;
    parsed
        .get("error")
        .and_then(|error| error.get("code"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// C141′-1：审批只能由宿主产生——模型提交方案不等于批准。
#[test]
fn c141_1_submitting_a_plan_does_not_approve_it() {
    let cp = plan_control_plane();
    let target = session("submit-only");
    cp.plan_mode_set(&target, pony_tools::plan_mode::ModeToggle::Enter).expect("enter");
    cp.plan_mode_commit(&target);

    let submitted = cp.plan_mode_get(&target);
    assert_eq!(submitted["active"].as_bool(), Some(true), "提交方案后仍在 Plan 模式");
    assert_eq!(
        submitted["planApproved"].as_bool(),
        Some(false),
        "模型不能自己把方案标记为已批准"
    );
}

/// C141′-2：模型工具参数无法伪造批准（`ExitPlanMode` 只登记方案）。
#[test]
fn c141_2_model_arguments_cannot_forge_approval() {
    let cp = plan_control_plane();
    let target = session("forge");
    cp.plan_mode_set(&target, pony_tools::plan_mode::ModeToggle::Enter).expect("enter");
    cp.plan_mode_commit(&target);

    // 模型没有任何"带 approved 参数"的入口：ExitPlanMode 的 schema 只有 plan。
    let schema = pony_agent_core::agent::tools::builtin_tools()
        .into_iter()
        .find(|tool| tool.name == "plan_control")
        .expect("ExitPlanMode 必须在工具面")
        .input_schema;
    let properties = schema
        .get("properties")
        .and_then(Value::as_object)
        .expect("properties");
    assert!(
        !properties.contains_key("approved"),
        "schema 不得暴露任何批准入参（批准只能来自宿主）: {schema}"
    );
    assert!(properties.contains_key("plan"), "schema 必须只有 plan 入参: {schema}");
}

/// C141′-3：批准前写工具被 `plan_mode_gate` 拦，批准后立即解锁。
#[test]
fn c141_3_approval_unlocks_writes_only_after_the_host_decides() {
    let workspace = temp_workspace();
    let executor = build_governed_executor(Some(workspace.clone()), None);
    let cp = plan_control_plane();
    let target = session("unlock");
    cp.plan_mode_set(&target, pony_tools::plan_mode::ModeToggle::Enter).expect("enter");
    cp.plan_mode_commit(&target);

    let exec_context = ToolExecutionContext {
        dispatch_context: Some(DispatchContext {
            session_id: Some(target.clone()),
            ..DispatchContext::default()
        }),
        ..ToolExecutionContext::default()
    };
    let blocked = executor.execute_with_context(&write_call("before.txt"), &exec_context);
    assert_eq!(blocked.status, "error", "批准前写工具必须被拒: {}", blocked.output);
    assert_eq!(error_code(&blocked.output).as_deref(), Some("permission_denied"));
    assert!(!workspace.join("before.txt").exists(), "拒绝必须发生在副作用之前");

    // 宿主批准（必须先有提交的方案）。
    pony_agent_core::agent::plan_mode::submit_plan(&target, "# 方案");
    cp.plan_mode_review(&target, pony_tools::plan_mode::PlanReviewDecision::Approve).expect("approve");

    let allowed = execute_in_session(&executor, &target, &write_call("after.txt"));
    assert_eq!(allowed, "ok", "批准后写工具必须立刻解锁");
    assert!(workspace.join("after.txt").exists());

    let _ = fs::remove_dir_all(&workspace);
}

/// C141′-4：会话隔离——A 的批准不改变 B 的模式，反之亦然。
#[test]
fn c141_4_approval_is_scoped_to_one_session() {
    let cp = plan_control_plane();
    let session_a = session("scope-a");
    let session_b = session("scope-b");
    cp.plan_mode_set(&session_a, pony_tools::plan_mode::ModeToggle::Enter).expect("enter a");
    cp.plan_mode_commit(&session_a);
    cp.plan_mode_set(&session_b, pony_tools::plan_mode::ModeToggle::Enter).expect("enter b");
    cp.plan_mode_commit(&session_b);

    pony_agent_core::agent::plan_mode::submit_plan(&session_a, "# A 的方案");
    cp.plan_mode_review(&session_a, pony_tools::plan_mode::PlanReviewDecision::Approve).expect("approve a");

    assert_eq!(cp.plan_mode_get(&session_a)["active"].as_bool(), Some(false));
    assert_eq!(
        cp.plan_mode_get(&session_b)["active"].as_bool(),
        Some(true),
        "A 的批准不得让 B 退出 Plan 模式"
    );
}

/// C141′-5：批准是一次性状态迁移——再次进入必须重新提交方案。
#[test]
fn c141_5_approval_is_one_shot_per_plan() {
    let cp = plan_control_plane();
    let target = session("one-shot");
    cp.plan_mode_set(&target, pony_tools::plan_mode::ModeToggle::Enter).expect("enter");
    cp.plan_mode_commit(&target);
    pony_agent_core::agent::plan_mode::submit_plan(&target, "# 第一版方案");
    cp.plan_mode_review(&target, pony_tools::plan_mode::PlanReviewDecision::Approve).expect("approve");

    // 重新进入：方案仍是上一份（已批准标记保留），但模式重新激活后必须重新走审核。
    cp.plan_mode_set(&target, pony_tools::plan_mode::ModeToggle::Enter).expect("re-enter");
    cp.plan_mode_commit(&target);
    let state = cp.plan_mode_get(&target);
    assert_eq!(state["active"].as_bool(), Some(true), "重新进入必须重新锁定写权限");
    assert_eq!(
        state["planApproved"].as_bool(),
        Some(false),
        "重新进入后上一份方案不再算「已批准」"
    );
}

/// C141′-6：「继续规划」不放大权限——模式保持激活，写工具仍被拦。
#[test]
fn c141_6_keep_planning_keeps_the_write_gate_closed() {
    let workspace = temp_workspace();
    let executor = build_governed_executor(Some(workspace.clone()), None);
    let cp = plan_control_plane();
    let target = session("keep");
    cp.plan_mode_set(&target, pony_tools::plan_mode::ModeToggle::Enter).expect("enter");
    cp.plan_mode_commit(&target);
    pony_agent_core::agent::plan_mode::submit_plan(&target, "# 草案");

    cp.plan_mode_review(&target, pony_tools::plan_mode::PlanReviewDecision::KeepPlanning).expect("keep planning");
    let status = execute_in_session(&executor, &target, &write_call("still-blocked.txt"));
    assert_eq!(status, "error", "「继续规划」必须保持写门禁关闭");
    assert!(!workspace.join("still-blocked.txt").exists());

    let _ = fs::remove_dir_all(&workspace);
}

/// C141′-7：没有提交方案时批准必须 fail-closed（不许空批准换解锁）。
#[test]
fn c141_7_review_without_a_plan_fails_closed() {
    let cp = plan_control_plane();
    let target = session("no-plan");
    cp.plan_mode_set(&target, pony_tools::plan_mode::ModeToggle::Enter).expect("enter");
    cp.plan_mode_commit(&target);

    let error = cp
        .plan_mode_review(&target, pony_tools::plan_mode::PlanReviewDecision::Approve)
        .expect_err("无方案不得批准");
    assert!(error.starts_with("plan_review_no_plan:"), "{error}");
    assert_eq!(
        cp.plan_mode_get(&target)["active"].as_bool(),
        Some(true),
        "失败的批准不得改变模式状态"
    );
}


/// P0 闭环：`host_control_available = true` 时，ExitPlanMode 必须挂起为 WaitingHost（Interaction），
/// 携带 `intent: plan_review`，并在宿主回填「批准执行」后立即退出 Plan 模式、解锁写工具。
#[test]
fn p0_exit_plan_mode_suspends_as_waiting_host_and_unlocks_on_ask_approval() {
    let workspace = temp_workspace();
    let executor = build_governed_executor(Some(workspace.clone()), None);
    let dispatcher = std::sync::Arc::new(executor.dispatcher().clone());
    let ask_store: std::sync::Arc<dyn pony_agent_core::agent::ask_persistence::AskPersistenceStore> =
        std::sync::Arc::from(
            pony_agent_core::agent::ask_persistence::open_in_memory_ask_store()
                .expect("in-memory ask store"),
        );
    dispatcher.set_ask_store(std::sync::Arc::clone(&ask_store));
    let runtime = pony_agent_core::agent::runtime::AgentRuntimeBuilder::new()
        .session_store(pony_agent_core::agent::session::SessionStore::memory_only())
        .build();
    let cp = pony_agent_core::agent::control_plane::HostControlPlaneBuilder::new()
        .runtime(runtime)
        .ask_store(ask_store)
        .ask_dispatcher(std::sync::Arc::clone(&dispatcher))
        .build();

    let target = session("p0-approve");
    cp.plan_mode_set(&target, pony_tools::plan_mode::ModeToggle::Enter).expect("enter");
    cp.plan_mode_commit(&target);

    // 1. 激活期写工具被拦
    assert_eq!(execute_in_session(&executor, &target, &write_call("pre.txt")), "error");

    // 2. 模型调用 ExitPlanMode（宿主在线）→ WaitingHost + persisted Ask 带 plan_review intent
    let dispatch_ctx = DispatchContext {
        session_id: Some(target.clone()),
        turn_id: Some("turn-p0-1".to_string()),
        host_control_available: true,
        ..DispatchContext::default()
    };
    let outcome = dispatcher.dispatch_governed(
        pony_agent_core::agent::tool_runtime::ToolDispatchRequest {
            origin: pony_agent_core::agent::tool_runtime::InvocationOrigin::Model,
            descriptor_id: "builtin:plan_control".to_string(),
            call_id: "call-exit-plan-1".to_string(),
            arguments: json!({ "plan": "# 实施计划\n- 第一步：补齐挂起闭环", "description": "提交实施计划等待审核" }),
        },
        &dispatch_ctx,
    );
    let control = outcome
        .control_outcome
        .expect("host_control_available=true 时 ExitPlanMode 必须挂起为 WaitingHost");
    assert_eq!(
        control.kind,
        pony_agent_core::agent::tools::ToolControlKind::WaitingHost
    );

    let pending = cp.list_pending_asks(Some(&target));
    let pending_items = pending.as_array().expect("pending asks array");
    assert_eq!(pending_items.len(), 1);
    assert_eq!(
        pending_items[0]["intent"]["kind"].as_str(),
        Some("plan_review"),
        "待审 Ask 必须携带 plan_review 呈现意图: {}",
        pending_items[0]
    );
    assert_eq!(
        pending_items[0]["intent"]["plan"].as_str(),
        Some("# 实施计划\n- 第一步：补齐挂起闭环")
    );

    // 未批准前写工具仍然锁定
    assert_eq!(execute_in_session(&executor, &target, &write_call("mid.txt")), "error");

    // 3. 宿主回填「批准执行」→ Plan 模式自动退出、写工具解锁
    let answered = cp
        .answer_ask_in_session(
            &target,
            &control.request_id,
            1,
            json!({ "answer": "批准执行" }),
        )
        .expect("answer plan review");
    assert_eq!(answered["planReviewDecision"].as_str(), Some("approve"));
    assert_eq!(cp.plan_mode_get(&target)["active"].as_bool(), Some(false));
    assert_eq!(cp.plan_mode_get(&target)["planApproved"].as_bool(), Some(true));
    assert_eq!(execute_in_session(&executor, &target, &write_call("post.txt")), "ok");

    let _ = fs::remove_dir_all(&workspace);
}

/// P0 闭环：选择「继续规划」（含自由文本反馈）或取消（自由对话），均保持 Plan 模式激活且写门禁不松动。
#[test]
fn p0_exit_plan_mode_keep_planning_and_cancel_preserve_write_gate() {
    let workspace = temp_workspace();
    let executor = build_governed_executor(Some(workspace.clone()), None);
    let dispatcher = std::sync::Arc::new(executor.dispatcher().clone());
    let ask_store: std::sync::Arc<dyn pony_agent_core::agent::ask_persistence::AskPersistenceStore> =
        std::sync::Arc::from(
            pony_agent_core::agent::ask_persistence::open_in_memory_ask_store()
                .expect("in-memory ask store"),
        );
    dispatcher.set_ask_store(std::sync::Arc::clone(&ask_store));
    let runtime = pony_agent_core::agent::runtime::AgentRuntimeBuilder::new()
        .session_store(pony_agent_core::agent::session::SessionStore::memory_only())
        .build();
    let cp = pony_agent_core::agent::control_plane::HostControlPlaneBuilder::new()
        .runtime(runtime)
        .ask_store(ask_store)
        .ask_dispatcher(std::sync::Arc::clone(&dispatcher))
        .build();

    let target = session("p0-keep-cancel");
    cp.plan_mode_set(&target, pony_tools::plan_mode::ModeToggle::Enter).expect("enter");
    cp.plan_mode_commit(&target);

    let dispatch_ctx = DispatchContext {
        session_id: Some(target.clone()),
        turn_id: Some("turn-p0-2".to_string()),
        host_control_available: true,
        ..DispatchContext::default()
    };

    // 1. 继续规划 + 反馈
    let first = dispatcher
        .dispatch_governed(
            pony_agent_core::agent::tool_runtime::ToolDispatchRequest {
                origin: pony_agent_core::agent::tool_runtime::InvocationOrigin::Model,
                descriptor_id: "builtin:plan_control".to_string(),
                call_id: "call-exit-plan-2a".to_string(),
                arguments: json!({ "plan": "# 草案 v1\n- 步骤", "description": "提交草案 v1 等待审核" }),
            },
            &dispatch_ctx,
        )
        .control_outcome
        .expect("waiting host");
    let keep = cp
        .answer_ask_in_session(
            &target,
            &first.request_id,
            1,
            json!({ "answer": "继续规划", "feedback": "需要补充回滚策略" }),
        )
        .expect("keep planning answer");
    assert_eq!(keep["planReviewDecision"].as_str(), Some("keep_planning"));
    assert_eq!(cp.plan_mode_get(&target)["active"].as_bool(), Some(true));
    assert_eq!(execute_in_session(&executor, &target, &write_call("blocked-1.txt")), "error");

    // 2. 取消审阅（改为自由对话）
    let second = dispatcher
        .dispatch_governed(
            pony_agent_core::agent::tool_runtime::ToolDispatchRequest {
                origin: pony_agent_core::agent::tool_runtime::InvocationOrigin::Model,
                descriptor_id: "builtin:plan_control".to_string(),
                call_id: "call-exit-plan-2b".to_string(),
                arguments: json!({ "plan": "# 草案 v2\n- 步骤", "description": "提交草案 v2 等待审核" }),
            },
            &dispatch_ctx,
        )
        .control_outcome
        .expect("waiting host");
    let dismissed = cp
        .cancel_ask_in_session(&target, &second.request_id, 1)
        .expect("cancel plan review");
    assert_eq!(dismissed["planReviewDecision"].as_str(), Some("dismissed"));
    assert_eq!(cp.plan_mode_get(&target)["active"].as_bool(), Some(true));
    assert_eq!(execute_in_session(&executor, &target, &write_call("blocked-2.txt")), "error");

    let _ = fs::remove_dir_all(&workspace);
}


/// P0 红队回归：`/plan off` 退出后，过期 `plan_review` 自动作废；即使直接调用
/// `resolve_review_if_current` 也不会重激活已退出模式或用旧 revision 越权解锁新周期。
#[test]
fn p0_stale_plan_review_cannot_reactivate_or_unlock_new_cycle() {
    let workspace = temp_workspace();
    let executor = build_governed_executor(Some(workspace.clone()), None);
    let dispatcher = std::sync::Arc::new(executor.dispatcher().clone());
    let ask_store: std::sync::Arc<dyn pony_agent_core::agent::ask_persistence::AskPersistenceStore> =
        std::sync::Arc::from(
            pony_agent_core::agent::ask_persistence::open_in_memory_ask_store()
                .expect("in-memory ask store"),
        );
    dispatcher.set_ask_store(std::sync::Arc::clone(&ask_store));
    let runtime = pony_agent_core::agent::runtime::AgentRuntimeBuilder::new()
        .session_store(pony_agent_core::agent::session::SessionStore::memory_only())
        .build();
    let cp = pony_agent_core::agent::control_plane::HostControlPlaneBuilder::new()
        .runtime(runtime)
        .ask_store(ask_store)
        .ask_dispatcher(std::sync::Arc::clone(&dispatcher))
        .build();

    let target = session("p0-stale-rev");
    cp.plan_mode_set(&target, pony_tools::plan_mode::ModeToggle::Enter).expect("enter");
    cp.plan_mode_commit(&target);

    let dispatch_ctx = DispatchContext {
        session_id: Some(target.clone()),
        turn_id: Some("turn-stale-1".to_string()),
        host_control_available: true,
        ..DispatchContext::default()
    };
    let first = dispatcher
        .dispatch_governed(
            pony_agent_core::agent::tool_runtime::ToolDispatchRequest {
                origin: pony_agent_core::agent::tool_runtime::InvocationOrigin::Model,
                descriptor_id: "builtin:plan_control".to_string(),
                call_id: "call-stale-1".to_string(),
                arguments: json!({ "plan": "# 方案 v1\n- 步骤", "description": "提交方案 v1" }),
            },
            &dispatch_ctx,
        )
        .control_outcome
        .expect("waiting host");
    let first_rev = cp.plan_mode_get(&target)["revision"].as_u64().expect("rev");

    cp.plan_mode_set(&target, pony_tools::plan_mode::ModeToggle::Exit).expect("exit");
    assert_eq!(cp.list_pending_asks(Some(&target)).as_array().unwrap().len(), 0);
    assert_eq!(cp.plan_mode_get(&target)["active"].as_bool(), Some(false));
    assert!(
        !pony_tools::plan_mode::resolve_review_if_current(
            &target,
            pony_tools::plan_mode::PlanReviewDecision::KeepPlanning,
            Some(first_rev),
        ),
        "已退出 Plan 模式时 KeepPlanning 不得重新激活"
    );
    assert_eq!(cp.plan_mode_get(&target)["active"].as_bool(), Some(false));

    cp.plan_mode_set(&target, pony_tools::plan_mode::ModeToggle::Enter).expect("re-enter");
    cp.plan_mode_commit(&target);
    assert!(
        !pony_tools::plan_mode::resolve_review_if_current(
            &target,
            pony_tools::plan_mode::PlanReviewDecision::Approve,
            Some(first_rev),
        ),
        "旧 revision 审批不得越权解锁新周期"
    );
    assert_eq!(cp.plan_mode_get(&target)["active"].as_bool(), Some(true));
    assert!(cp.cancel_ask_in_session(&target, &first.request_id, 1).is_err());

    let _ = fs::remove_dir_all(&workspace);
}

/// P0 恢复回归：未落盘的 `Answered` plan_review 经 `sweep_unlanded_answer_landings` 重建时，
/// 必须解锁 Plan 模式并落地结构化 `effective_answer`（含 `builtin:plan_control` 工具名）。
#[test]
fn p0_sweep_rebuilds_plan_review_effective_answer_and_unlocks_writes() {
    let workspace = temp_workspace();
    let executor = build_governed_executor(Some(workspace.clone()), None);
    let dispatcher = std::sync::Arc::new(executor.dispatcher().clone());
    let ask_store: std::sync::Arc<dyn pony_agent_core::agent::ask_persistence::AskPersistenceStore> =
        std::sync::Arc::from(
            pony_agent_core::agent::ask_persistence::open_in_memory_ask_store()
                .expect("in-memory ask store"),
        );
    dispatcher.set_ask_store(std::sync::Arc::clone(&ask_store));
    let runtime = pony_agent_core::agent::runtime::AgentRuntimeBuilder::new()
        .session_store(pony_agent_core::agent::session::SessionStore::memory_only())
        .build();
    let cp = pony_agent_core::agent::control_plane::HostControlPlaneBuilder::new()
        .runtime(runtime)
        .ask_store(std::sync::Arc::clone(&ask_store))
        .ask_dispatcher(std::sync::Arc::clone(&dispatcher))
        .build();

    let target = session("p0-sweep");
    cp.plan_mode_set(&target, pony_tools::plan_mode::ModeToggle::Enter).expect("enter");
    cp.plan_mode_commit(&target);

    let dispatch_ctx = DispatchContext {
        session_id: Some(target.clone()),
        turn_id: Some("turn-sweep-1".to_string()),
        host_control_available: true,
        ..DispatchContext::default()
    };
    let control = dispatcher
        .dispatch_governed(
            pony_agent_core::agent::tool_runtime::ToolDispatchRequest {
                origin: pony_agent_core::agent::tool_runtime::InvocationOrigin::Model,
                descriptor_id: "builtin:plan_control".to_string(),
                call_id: "call-sweep-1".to_string(),
                arguments: json!({ "plan": "# 崩溃恢复方案\n- 步骤", "description": "提交方案" }),
            },
            &dispatch_ctx,
        )
        .control_outcome
        .expect("waiting host");

    let stored = ask_store
        .load_ask(&target, &control.request_id)
        .expect("load")
        .expect("persisted ask");
    ask_store
        .transition_scoped_with_answer(
            &target,
            &control.request_id,
            stored.version,
            &stored.nonce,
            pony_agent_core::agent::ask_persistence::AskLifecycleState::Pending,
            pony_agent_core::agent::ask_persistence::AskLifecycleState::Answered,
            &json!({ "answer": "批准执行" }),
        )
        .expect("simulate durable commit before crash");
    assert_eq!(cp.plan_mode_get(&target)["active"].as_bool(), Some(true));

    let rebuilt = cp.sweep_unlanded_answer_landings(&target);
    assert_eq!(rebuilt, 1);
    assert_eq!(cp.plan_mode_get(&target)["active"].as_bool(), Some(false));
    assert_eq!(cp.plan_mode_get(&target)["planApproved"].as_bool(), Some(true));
    assert_eq!(execute_in_session(&executor, &target, &write_call("after-sweep.txt")), "ok");

    let _ = fs::remove_dir_all(&workspace);
}
