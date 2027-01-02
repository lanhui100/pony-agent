//! Ctrl+T 任务抽屉的**数据接线**（2026-11-22 批次 B）：
//! Plan / Tasks / Goal 三个页签的投影必须读到真实、会话作用域的数据源。
//!
//! 覆盖的根因（旧实现「从没显示过」）：
//! 1. Plan：只有 `/plan` / `/approve` 会投影计划，且投影固定取 `plan_list().first()`
//!    ⇒ 会话产生第二份计划后永远显示最早那份；
//! 2. Tasks：抽屉读的是进程全局 Team 看板，单会话 TUI 下几乎恒空（会话 todo 从未接线）；
//! 3. Goal：没有打开抽屉时的同步点，只有轮末事件回写。

use super::*;
use pony_agent_core::agent::todo::{todo_write, TodoWriteArgs};

/// 会话作用域的 todo 写入（真实存储，不做 mock；session 用测试专属名避免串扰）。
fn write_todos(session: &str, items: Vec<(&str, StoreTodoStatus)>) {
    let todos = items
        .into_iter()
        .map(|(content, status)| TodoItem::new(content, status))
        .collect();
    todo_write(TodoWriteArgs {
        todos,
        session_id: Some(session.to_string()),
    })
    .expect("todo_write 必须成功");
}

#[test]
fn drawer_tasks_tab_reads_session_todos_not_team_board() {
    let session = "b268-session-todos";
    write_todos(
        session,
        vec![
            ("实现抽屉数据接线", StoreTodoStatus::Completed),
            ("补测试", StoreTodoStatus::InProgress),
        ],
    );

    let mut state = TuiState {
        session_id: session.to_string(),
        task_center: Some(task_center::TaskCenterState::new()),
        ..Default::default()
    };
    state.task_center.as_mut().unwrap().tab = task_center::TaskCenterTab::Tasks;

    sync_todos_from_store(&mut state);
    let lines = task_center::content_lines(&state);
    assert_eq!(lines.len(), 3, "一行进度 + 两条待办：{lines:?}");
    assert!(lines[0].0.contains("1/2"), "进度必须是 1/2：{lines:?}");
    assert!(
        lines.iter().any(|(text, _)| text.contains("实现抽屉数据接线")),
        "必须显示本会话 todo 正文：{lines:?}"
    );

    // 反例：别的会话没有 todo ⇒ 抽屉回到一行空态（会话隔离，不串话）。
    let mut other = TuiState {
        session_id: "b268-session-todos-other".to_string(),
        ..Default::default()
    };
    sync_todos_from_store(&mut other);
    assert!(other.todos_state.is_none(), "空会话不得有 todo 快照");
}

#[test]
fn tasks_tab_merges_session_todos_and_team_tasks() {
    // 需求：Tasks 页签同时承载主 Agent 会话 Todo 与 Agent Team 团队 Tasks，
    // 两者皆有值时分成两段（各自带进度），只有一方时直接列表（不加冗余分组头）。
    let mut state = TuiState {
        task_center: Some(task_center::TaskCenterState::new()),
        ..Default::default()
    };
    state.task_center.as_mut().unwrap().tab = task_center::TaskCenterTab::Tasks;
    state.todos_state = Some(vec![TuiTask {
        id: "todo-1".to_string(),
        subject: "本会话待办".to_string(),
        status: TuiTaskStatus::InProgress,
        owner: None,
        blocked_by: Vec::new(),
        write_scopes: Vec::new(),
    }]);
    state.update_task_board(vec![TuiTask {
        id: "team-1".to_string(),
        subject: "团队任务".to_string(),
        status: TuiTaskStatus::Pending,
        owner: None,
        blocked_by: Vec::new(),
        write_scopes: Vec::new(),
    }]);
    let lines = task_center::content_lines(&state);
    let joined = lines
        .iter()
        .map(|(text, _)| text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined.contains("本会话待办 0/1"), "必须有会话待办分区：{joined}");
    assert!(joined.contains("团队任务 0/1"), "必须有团队任务分区：{joined}");
    assert!(joined.contains("本会话待办\n") || joined.contains("本会话待办"), "{joined}");
    assert!(joined.contains("团队任务"), "{joined}");

    // 只有团队任务时：单段直接列表，不出现「本会话待办」空标题。
    let mut team_only = TuiState {
        task_center: Some(task_center::TaskCenterState::new()),
        ..Default::default()
    };
    team_only.task_center.as_mut().unwrap().tab = task_center::TaskCenterTab::Tasks;
    team_only.update_task_board(vec![TuiTask {
        id: "team-2".to_string(),
        subject: "仅团队".to_string(),
        status: TuiTaskStatus::Pending,
        owner: None,
        blocked_by: Vec::new(),
        write_scopes: Vec::new(),
    }]);
    let lines = task_center::content_lines(&team_only);
    let joined = lines
        .iter()
        .map(|(text, _)| text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!joined.contains("本会话待办"), "单段不得有空分组头：{joined}");
    assert!(joined.contains("仅团队"), "{joined}");
}

/// Plan 模式投影：只认 `active` / `plan` / `planApproved`，**没有步骤清单**。
#[test]
fn plan_mode_projection_maps_mode_state_and_plan_body() {
    // 未激活且无方案 ⇒ None（抽屉不留空页签）。
    assert!(PlanModeState::from_projection(&serde_json::json!({
        "active": false,
        "plan": null,
    }))
    .is_none());

    // 激活但方案未提交 ⇒ 有状态、无正文。
    let active = PlanModeState::from_projection(&serde_json::json!({
        "active": true,
        "plan": null,
        "planApproved": false,
        "revision": 2,
    }))
    .expect("激活必须投影成功");
    assert!(active.active);
    assert!(active.plan.is_none());
    assert_eq!(active.marker(), Some("◇ Plan 模式"));

    // 已提交方案 ⇒ 正文进抽屉，未批准。
    let submitted = PlanModeState::from_projection(&serde_json::json!({
        "active": true,
        "plan": "# 方案\n- 第一步",
        "planApproved": false,
        "revision": 3,
    }))
    .expect("有方案必须投影成功");
    assert_eq!(submitted.plan.as_deref(), Some("# 方案\n- 第一步"));
    assert!(!submitted.plan_approved);

    // 未激活但有方案 ⇒ 保留（可回看最近一次方案）。
    let approved = PlanModeState::from_projection(&serde_json::json!({
        "active": false,
        "plan": "# 已批准方案",
        "planApproved": true,
        "revision": 4,
    }))
    .expect("已批准方案必须可回看");
    assert!(!approved.active);
    assert!(approved.plan_approved);
    assert_eq!(
        approved.marker(),
        None,
        "未激活时底栏不得出现模式标识"
    );
}

#[test]
fn drawer_goal_tab_renders_current_goal() {
    let mut state = TuiState {
        task_center: Some(task_center::TaskCenterState::new()),
        ..Default::default()
    };
    // 抽屉默认页签就是 Goal；设置真实目标快照后必须显示目标正文与轮次。
    state.set_goal(TuiGoal {
        id: "goal-b268".to_string(),
        objective: "把抽屉的三个页签接上真实数据".to_string(),
        phase: GoalPhase::Active,
        activation: GoalActivation::Armed,
        round_count: 2,
        max_rounds: Some(5),
        revision: 3,
    });
    let lines = task_center::content_lines(&state);
    assert!(
        lines.iter().any(|(text, _)| text.contains("把抽屉的三个页签接上真实数据")),
        "Goal 页签必须显示目标正文：{lines:?}"
    );
    assert!(
        lines.iter().any(|(text, _)| text.contains("2/5 轮")),
        "Goal 页签必须显示真实轮次：{lines:?}"
    );
    // 决策：阶段/轮次收拢成一行弱化状态，不再各占一行中心位置。
    assert!(
        lines
            .iter()
            .any(|(text, _)| text.contains("进行中") && text.contains("2/5 轮")),
        "阶段与轮次必须在同一行：{lines:?}"
    );
}

#[test]
fn drawer_agents_tab_reads_attached_control_plane_team_registry() {
    use pony_agent_core::agent::orchestration::{
        register_subagent_run, spawn_teammate_in_workspace_with_provider_for_host_as,
        SpawnTeammateArgs, TeamCaller,
    };

    let control_plane = std::sync::Arc::new(HostControlPlane::builder().build());
    let host_sid = format!("drawer-agents-cp-reg-{}", std::process::id());
    control_plane.with_team_registry(|| {
        let caller = TeamCaller::from_session(Some(&host_sid));
        spawn_teammate_in_workspace_with_provider_for_host_as(
            SpawnTeammateArgs {
                name: "claire".to_string(),
                role: Some("存储".to_string()),
                description: "同步多智能体状态".to_string(),
                prompt: String::new(),
                context: Some("fresh".to_string()),
                provider_id: None,
                model_id: None,
                model: None,
                tier: None,
                required_capabilities: None,
                reasoning_effort: None,
                write_scopes: None,
                allowed_tools: None,
                use_worktree: None,
                preset: None,
                timeout: None,
                external_agent: None,
            },
            None,
            None,
            Some(&host_sid),
            &caller,
        )
        .expect("spawn_teammate in control_plane registry must succeed");
        register_subagent_run("subagent-drawer-cp-1", "核对 TUI 面板", Some(&host_sid));
    });

    let decoy_plane = std::sync::Arc::new(HostControlPlane::builder().build());
    decoy_plane.with_team_registry(|| {
        register_subagent_run("subagent-drawer-decoy-1", "其他实例子智能体", Some(&host_sid));
    });

    let mut state = TuiState::default();
    state.session_id = host_sid.clone();
    state.task_center = Some(task_center::TaskCenterState::open_tab(
        task_center::TaskCenterTab::Agents,
    ));

    // 负向对照：未绑定 control_plane.team_registry() 前不应读取到私有注册表中的队友或子智能体
    crate::tui::status_bar::sync_task_glance(&mut state, &control_plane);
    let before_lines = task_center::content_lines(&state);
    assert!(
        !before_lines.iter().any(|(text, _)| {
            text.contains("Claire") || text.contains("claire") || text.contains("核对 TUI 面板")
        }),
        "未绑定前不应穿透读取私有 TeamRegistry：{before_lines:?}"
    );

    state.attach_team_registry(std::sync::Arc::clone(control_plane.team_registry()));
    crate::tui::status_bar::sync_task_glance(&mut state, &control_plane);
    let lines = task_center::content_lines(&state);
    assert!(
        lines.iter().any(|(text, _)| text.contains("Claire") && text.contains("存储")),
        "Agents 页签必须从控制面绑定的 TeamRegistry 显示队友：{lines:?}"
    );
    assert!(
        lines.iter().any(|(text, _)| text.contains("核对 TUI 面板")),
        "Agents 页签必须从控制面绑定的 TeamRegistry 显示子智能体：{lines:?}"
    );
    assert!(
        !lines.iter().any(|(text, _)| text.contains("其他实例子智能体")),
        "Agents 页签不得串入其他控制面实例的注册表数据：{lines:?}"
    );
}
