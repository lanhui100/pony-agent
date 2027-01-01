//! Ctrl+T 任务抽屉的**表现层不变量**（2026-11-22 批次 A）。
//!
//! 只锁三件事，均可在无 TTY 环境断言：
//! 1. 五个页签在「没有数据」时都是**恰好一行**空态（旧实现 2~3 行解释性长句）；
//! 2. 页签切换支持 `Tab/Shift+Tab`（`prev_tab/next_tab` 环绕，且切页签滚动归零）；
//! 3. 底部状态栏的后台任务段用「后台任务」而非旧词「作业」，且计数旁不再带 `⚠`。
//!
//! 数据接线（Plan/Tasks/Goal 真实数据源）与归属（Jobs 会话过滤、ACP 名册）由后续批次
//! 的测试覆盖，本文件不重复。

use super::*;

/// 打开抽屉（默认页签 Goal）的空状态机。
fn drawer_state() -> TuiState {

    TuiState {
        task_center: Some(task_center::TaskCenterState::new()),
        ..Default::default()
    }
}

/// 构造一条后台任务视图行（命令/描述/起始时刻都用固定值，断言只看措辞与计数）。
fn job_row(id: &str, status: jobs_panel::JobStatus) -> jobs_panel::JobViewRow {
    jobs_panel::JobViewRow {
        id: id.to_string(),
        command: "sleep 1".to_string(),
        description: None,
        status,
        started_at: 0,
        ended_at: None,
    }
}

#[test]
fn every_tab_without_items_is_exactly_one_line() {
    for tab in task_center::TaskCenterTab::ALL {
        let mut state = drawer_state();
        state.task_center.as_mut().expect("抽屉已打开").tab = tab;
        let lines = task_center::content_lines(&state);
        assert_eq!(
            lines.len(),
            1,
            "{tab:?} 空态必须恰一行（无数据时不得再输出解释性第二行）：{lines:?}"
        );
        assert!(
            !lines[0].0.trim().is_empty(),
            "{tab:?} 空态行不得是空白（否则抽屉看起来像渲染失败）"
        );
    }
}

#[test]
fn jobs_tab_synced_but_empty_is_one_line() {
    let mut state = drawer_state();
    state.task_center.as_mut().expect("抽屉已打开").tab = task_center::TaskCenterTab::Jobs;
    // 「同步了但为空」与「从未同步」是两个状态，但空态都只给一行。
    state.jobs_state = Some(jobs_panel::JobsViewState::default());
    let lines = task_center::content_lines(&state);
    assert_eq!(lines.len(), 1, "jobs 空态必须一行：{lines:?}");
    assert!(
        lines[0].0.contains("没有后台任务"),
        "空态文案应指向「没有后台任务」：{lines:?}"
    );
}

#[test]
fn tabs_cycle_with_wraparound_and_reset_scroll() {
    let mut center = task_center::TaskCenterState::new();
    assert_eq!(center.tab, task_center::TaskCenterTab::Goal);

    // Shift+Tab 从首页签回绕到末页签。
    center.prev_tab();
    assert_eq!(center.tab, task_center::TaskCenterTab::Jobs);

    // Tab 从末页签回绕到首页签。
    center.next_tab();
    assert_eq!(center.tab, task_center::TaskCenterTab::Goal);

    // 切页签必须把滚动偏移归零（否则新页签继承旧偏移，像内容丢失）。
    center.scroll = 9;
    center.next_tab();
    assert_eq!(center.tab, task_center::TaskCenterTab::Tasks);
    assert_eq!(center.scroll, 0);
}

#[test]
fn status_bar_uses_icon_and_short_wording_for_jobs() {
    // 决策 3A：底栏左槽是「语义图标 + 极简中文短词」，失败用 `✘N` 而非长句。
    let state = TuiState {
        jobs_state: Some(jobs_panel::JobsViewState {
        jobs: vec![
            job_row("job-running", jobs_panel::JobStatus::Running),
            job_row("job-failed", jobs_panel::JobStatus::Failed),
        ],
    }),
        ..Default::default()
    };
    let summary = task_summary(&state).expect("有在跑/失败作业时后台任务段必须出现");
    assert!(
        summary.contains("◈ 后台 1 (!1)"),
        "状态栏应报「◈ 后台 运行中数 (!失败数)」：{summary}"
    );
    assert!(
        !summary.contains('⚠'),
        "计数旁不得再出现警告图标：{summary}"
    );
    assert!(
        !summary.contains("作业") && !summary.contains("后台任务"),
        "旧长措辞不得再出现在状态栏：{summary}"
    );
}

#[test]
fn status_bar_background_task_segment_hides_when_nothing_to_report() {
    let mut state = TuiState::default();
    // 无快照 / 空快照 / 只有已完成作业 ⇒ 都不出段。
    assert!(task_summary(&state).is_none(), "无任务快照时不应有摘要段");
    state.jobs_state = Some(jobs_panel::JobsViewState::default());
    assert!(task_summary(&state).is_none(), "空快照不应有摘要段");
    state.jobs_state = Some(jobs_panel::JobsViewState {
        jobs: vec![job_row("job-done", jobs_panel::JobStatus::Completed)],
    });
    assert!(task_summary(&state).is_none(), "只有完成态不应有摘要段");
}

// ---------------------------------------------------------------------------
// 2026-11-25 重构：统一折行、Goal 层级、底栏 3A
// ---------------------------------------------------------------------------

/// 长目标在窄/标准宽度下必须自动换行（旧实现从不折行 ⇒ 右侧硬截断）。
#[test]
fn goal_objective_wraps_instead_of_being_truncated() {
    let mut state = drawer_state();
    state.task_center.as_mut().expect("抽屉已打开").tab = task_center::TaskCenterTab::Goal;
    let objective = "把底部任务抽屉的目标正文完整显示出来，不能因为宽度不足而在右侧被硬截断掉后半段内容";
    state.set_goal(TuiGoal {
        id: "goal-wrap".to_string(),
        objective: objective.to_string(),
        phase: GoalPhase::Active,
        activation: GoalActivation::Armed,
        round_count: 1,
        max_rounds: Some(5),
        revision: 1,
    });

    for width in [30usize, 60, 100] {
        let lines = task_center::build_lines(&state, width);
        let joined: String = lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("");
        let joined: String = joined.chars().filter(|c| !c.is_whitespace()).collect();
        assert!(
            joined.contains(&objective.chars().filter(|c| !c.is_whitespace()).collect::<String>()),
            "宽度 {width} 下目标正文必须完整可读（折行而非截断）：{joined}"
        );
        // 折行口径：任何渲染行都不得超过抽屉宽度。
        for line in &lines {
            let w: usize = line.spans.iter().map(|span| str_width(&span.content)).sum();
            assert!(w <= width, "宽度 {width} 下行宽 {w} 越界：{line:?}");
        }
    }
}

/// Goal 页签：阶段与轮次收拢在一行弱化状态里，命令提示在最末行（不与正文抢中心）。
#[test]
fn goal_tab_status_and_hint_are_demoted() {
    let mut state = drawer_state();
    state.task_center.as_mut().expect("抽屉已打开").tab = task_center::TaskCenterTab::Goal;
    state.set_goal(TuiGoal {
        id: "goal-hierarchy".to_string(),
        objective: "主体目标".to_string(),
        phase: GoalPhase::Active,
        activation: GoalActivation::Armed,
        round_count: 2,
        max_rounds: Some(8),
        revision: 1,
    });
    let lines = task_center::content_lines(&state);
    assert_eq!(lines[0].0.trim(), "主体目标", "目标正文是首行主体：{lines:?}");
    let status_index = lines
        .iter()
        .position(|(text, _)| text.contains("进行中") && text.contains("2/8 轮"))
        .expect("阶段与轮次必须在同一行");
    let hint_index = lines
        .iter()
        .position(|(text, _)| text.contains("/goal pause"))
        .expect("命令提示必须存在");
    assert!(hint_index > status_index, "命令提示必须弱化地排在状态之后：{lines:?}");
    assert_eq!(hint_index, lines.len() - 1, "命令提示必须是最后一行：{lines:?}");
}

/// 抽屉仅保留四个任务相关页签（Goal / Tasks / Agents / Jobs），不包含冗余的 Plan 页签。
#[test]
fn drawer_tabs_exclude_plan_tab() {
    let labels: Vec<&str> = task_center::TaskCenterTab::ALL
        .iter()
        .map(|tab| tab.label())
        .collect();
    assert_eq!(labels, vec!["Goal", "Tasks", "Agents", "Jobs"]);
}

/// 底栏 3A：完成态 Goal 从常驻左槽隐藏（抽屉内仍可查看）。
#[test]
fn completed_goal_is_hidden_from_status_bar() {
    let mut state = TuiState::default();
    state.set_goal(TuiGoal {
        id: "goal-done".to_string(),
        objective: "已完成的目标".to_string(),
        phase: GoalPhase::Completed,
        activation: GoalActivation::Armed,
        round_count: 5,
        max_rounds: Some(5),
        revision: 2,
    });
    assert!(
        task_summary(&state).is_none(),
        "完成态目标必须从底栏消失：{:?}",
        task_summary(&state)
    );

    // 抽屉 Goal 页签仍能看到它。
    let mut drawer = state;
    drawer.task_center = Some(task_center::TaskCenterState::new());
    let joined = task_center::content_lines(&drawer)
        .iter()
        .map(|(text, _)| text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined.contains("已完成的目标"), "抽屉内仍可回看目标：{joined}");
}

/// 底栏 3A：Subagent 运行态计入 `⚡ 智能体`。
#[test]
fn running_subagent_counts_toward_agents_segment() {
    let mut state = TuiState {
        subagent_runs: vec![SubagentViewRow {
        session_id: "subagent-1".to_string(),
        description: "跑测试".to_string(),
        status: pony_agent_core::agent::orchestration::SubagentRunStatus::Running,
        started_at_ms: 0,
        finished_at_ms: None,
        error: None,
        model: None,
    }],
        ..Default::default()
    };
    state.task_glance.subagents_running = 1;
    let summary = task_summary(&state).expect("有运行中子代理时智能体段必须出现");
    assert!(summary.contains("◆ 智能体 1"), "子代理必须计入智能体段：{summary}");
}

/// 2026-11-28 回归：Ctrl+T → Goal 页签的挂起行必须是**一句自解释的话**。
///
/// 现场：用户报「`续轮暂停：等你作答｜本轮在等你作答/审批｜作答后自动继续` 完全不知道
/// 这句的设计意图」。三处判据：
/// 1. 同一事实只说一次（「等你作答」只出现一次，旧实现 headline + detail 各一遍）；
/// 2. 不外泄实现词「续轮」（用户侧无此概念）；
/// 3. 仍须表达「暂停 ≠ 终止」+ 解锁动作（`等你作答` + `作答后自动继续`），否则用户不会去作答。
#[test]
fn goal_tab_suspended_row_is_self_explanatory_once() {
    use pony_agent_core::agent::goal::GoalRoundStopReason;

    let mut state = drawer_state();
    state.task_center.as_mut().expect("抽屉已打开").tab = task_center::TaskCenterTab::Goal;
    state.set_goal(TuiGoal {
        id: "goal-suspended".to_string(),
        objective: "把抽屉里的每一句都写成用户读得懂的话".to_string(),
        phase: GoalPhase::Active,
        activation: GoalActivation::Armed,
        round_count: 2,
        max_rounds: Some(5),
        revision: 1,
    });
    let reason = GoalRoundStopReason::TurnSuspended;
    state.apply_goal_rounds_stopped(reason.clone(), reason.visible_line());

    let joined = task_center::content_lines(&state)
        .into_iter()
        .map(|(text, _)| text)
        .collect::<Vec<_>>()
        .join("\n");

    assert!(
        joined.contains("等你作答"),
        "挂起行必须说清在等什么：{joined}"
    );
    assert!(
        joined.contains("作答后自动继续"),
        "必须承诺「作答后自动继续」（否则用户以为目标已死）：{joined}"
    );
    assert_eq!(
        joined.matches("等你作答").count(),
        1,
        "「等你作答」只允许出现一次（旧实现 headline + detail 各说一遍）：{joined}"
    );
    // 不再枚举挂起入口：用户此刻只面对屏幕上那一个待回应面板，Ask 与审批的公共动作都是「作答」。
    assert!(
        !joined.contains("审批"),
        "Goal 页签不再枚举挂起入口（作答即两者的公共动作）：{joined}"
    );
    assert!(
        !joined.contains("续轮"),
        "Goal 页签不得对用户说「续轮」这类实现词：{joined}"
    );

    // 用户作答 ⇒ 新一轮起点（`begin_turn_usage`）⇒ 该行立刻消失，不残留过期结论。
    state.begin_turn_usage();
    let after = task_center::content_lines(&state)
        .into_iter()
        .map(|(text, _)| text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !after.contains("等你作答"),
        "作答后挂起行必须失效（否则面板在谎称还在等人）：{after}"
    );
}


/// 后台作业运行中时，底栏图标应按 `◈` ↔ `◇` 低频呼吸；流式态下 3 倍分频；纯失败态静态红 `◈` + `!N`。
#[test]
fn status_bar_jobs_running_icon_pulses_and_error_uses_bang() {
    let mut state = TuiState {
        jobs_state: Some(jobs_panel::JobsViewState {
        jobs: vec![
            job_row("job-running", jobs_panel::JobStatus::Running),
            job_row("job-failed", jobs_panel::JobStatus::Failed),
        ],
    }),
        ..Default::default()
    };

    // 空闲态（450ms tick）：奇偶拍在 `◈` 与 `◇` 之间交替。
    state.is_streaming = false;
    state.spinner_tick = 0;
    assert_eq!(task_summary(&state).as_deref(), Some("◈ 后台 1 (!1)"));
    state.spinner_tick = 1;
    assert_eq!(task_summary(&state).as_deref(), Some("◇ 后台 1 (!1)"));
    state.spinner_tick = 2;
    assert_eq!(task_summary(&state).as_deref(), Some("◈ 后台 1 (!1)"));

    // 流式态（160ms tick）：3 倍分频，避免随流式输出加速闪烁。
    state.is_streaming = true;
    state.spinner_tick = 0;
    assert_eq!(task_summary(&state).as_deref(), Some("◈ 后台 1 (!1)"));
    state.spinner_tick = 2;
    assert_eq!(task_summary(&state).as_deref(), Some("◈ 后台 1 (!1)"));
    state.spinner_tick = 3;
    assert_eq!(task_summary(&state).as_deref(), Some("◇ 后台 1 (!1)"));
    state.spinner_tick = 6;
    assert_eq!(task_summary(&state).as_deref(), Some("◈ 后台 1 (!1)"));

    // 纯失败态（无运行中作业）：保持静态 `◈` + `!1`，不呼吸。
    state.is_streaming = false;
    state.jobs_state = Some(jobs_panel::JobsViewState {
        jobs: vec![job_row("job-failed", jobs_panel::JobStatus::Failed)],
    });
    for tick in 0..4 {
        state.spinner_tick = tick;
        assert_eq!(task_summary(&state).as_deref(), Some("◈ 后台 !1"));
    }
}

/// 智能体段与任务段的异常计数统一使用 `!N`，不再出现 `✕N`。
#[test]
fn status_bar_agents_and_tasks_use_bang_badge() {
    let mut state = TuiState::default();
    state.task_glance.team_total = 4;
    state.task_glance.team_done = 1;
    state.task_glance.team_blocked = 2;
    state.task_glance.agents_running = 1;
    state.task_glance.agents_attention = 1;
    let summary = task_summary(&state).expect("摘要必须存在");
    assert!(
        summary.contains(&format!("{GLYPH_CHECK} 任务 1/4 (!2)")),
        "任务阻塞应为 (!2)：{summary}"
    );
    assert!(summary.contains("◆ 智能体 1 (!1)"), "智能体异常应为 (!1)：{summary}");

    state.task_glance.agents_running = 0;
    let failed_only = task_summary(&state).expect("摘要必须存在");
    assert!(failed_only.contains("◆ 智能体 !1"), "纯异常智能体应为 !1：{failed_only}");
}

/// 宽屏底栏动态中槽预算：120 列终端下应完整显示子会话切换提示与排队组合提示，
/// 不再因硬编码 34 列在半词处截断，同时完整保留左槽摘要与右槽模型/权限且总宽不超限。
#[test]
fn status_line_uses_dynamic_middle_budget_on_wide_terminal() {
    let mut state = TuiState {
        model: "mock-team-model".to_string(),
        permission_mode: PermissionMode::WorkspaceWrite,
        ..Default::default()
    };
    state.task_glance.team_open = 2;
    state.task_glance.team_done = 1;
    state.task_glance.team_total = 3;

    let full_notice = "已进入队友 coder 的会话（Ctrl+↑ 或 /main 返回主会话）";
    state.set_status_notice(full_notice);
    let line = status_bar::status_line(&state, 120);
    let rendered: String = line.spans.iter().map(|span| span.content.as_ref()).collect();
    assert!(
        rendered.contains(full_notice),
        "120 列宽屏下不应半词截断子会话提示：{rendered}"
    );
    assert!(
        rendered.contains("任务 1/3"),
        "120 列宽屏展示完整中槽提示时左槽任务摘要必须完整保留：{rendered}"
    );
    assert!(
        rendered.contains("模式 · 审批") && rendered.contains("mock-team-model"),
        "宽屏展示完整中槽提示时不得挤掉右槽权限或模型：{rendered}"
    );
    assert!(
        str_width(&rendered) <= 120,
        "宽屏底栏渲染总宽不得超过终端宽度（实测 {}）：{rendered}",
        str_width(&rendered)
    );

    // 流式期长队列拦截提示 + 排队计数：120 列下完整展示，不截断。
    state.is_streaming = true;
    state.status_notice = None;
    state.queued_user_messages.push("follow-up".to_string());
    state.queue_notice = Some((
        "本轮进行中：先停止或等待结束后再切换会话".to_string(),
        std::time::Instant::now(),
    ));
    let stream_line = status_bar::status_line(&state, 120);
    let stream_rendered: String = stream_line
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert!(
        stream_rendered.contains("本轮进行中：先停止或等待结束后再切换会话 · 排队 1 条"),
        "120 列宽屏下应完整显示流式拦截提示与排队计数：{stream_rendered}"
    );
    assert!(
        str_width(&stream_rendered) <= 120,
        "流式宽屏底栏总宽不得超限（实测 {}）：{stream_rendered}",
        str_width(&stream_rendered)
    );
}

/// 窄屏与超长提示边界：
/// 1) 120 列下超长提示按真实剩余空间裁剪，不挤掉右槽权限且不超宽；
/// 2) 窄屏（48 列）保持既有让位顺序（先丢权限、再丢中槽，保留模型身份）且不 panic。
#[test]
fn status_line_dynamic_middle_budget_respects_overflow_and_narrow_drop_order() {
    let mut state = TuiState {
        model: "mock-team-model".to_string(),
        permission_mode: PermissionMode::WorkspaceWrite,
        ..Default::default()
    };
    state.task_glance.team_open = 2;
    state.task_glance.team_total = 3;

    let overlong = "这是一条非常长的状态提示用于验证宽屏超长裁剪不会挤掉左右槽且总宽严格不超限".repeat(2);
    state.set_status_notice(overlong.clone());
    let wide = status_bar::status_line(&state, 120);
    let wide_text: String = wide.spans.iter().map(|span| span.content.as_ref()).collect();
    assert!(
        wide_text.contains("模式 · 审批") && wide_text.contains("mock-team-model"),
        "超长提示应按中槽预算裁剪，不得挤掉右槽权限：{wide_text}"
    );
    assert!(
        wide_text.contains("这是一条非常长的状态提示") && !wide_text.contains(&overlong) && str_width(&wide_text) <= 120,
        "超长提示应省略并严格不超 120 列（实测 {}）：{wide_text}",
        str_width(&wide_text)
    );

    // 精确中等宽度边界（width = 78，因「模式 · 审批」比原「权限 · 工作区」窄 2 列）：
    // 必须先让位右槽模式，不得保留模式而截断左槽摘要，且总宽严格不超限。
    let mid_78 = status_bar::status_line(&state, 78);
    let mid_78_text: String = mid_78.spans.iter().map(|span| span.content.as_ref()).collect();
    assert!(
        mid_78_text.contains("任务 0/3") && !mid_78_text.contains("模式 · 审批"),
        "78 列精确边界应先让位模式而非截断左槽摘要：{mid_78_text}"
    );
    assert!(
        str_width(&mid_78_text) <= 78,
        "78 列边界总宽不得超限（实测 {}）：{mid_78_text}",
        str_width(&mid_78_text)
    );

    // 无左槽的精确边界（width = 67 与 51）：不得因 pad==0 补分隔符导致 +3 列溢出。
    let mut no_left = state.clone();
    no_left.task_glance = TaskGlance::default();
    for exact_w in [67usize, 51, 48, 10, 1] {
        let l = status_bar::status_line(&no_left, exact_w);
        let t: String = l.spans.iter().map(|span| span.content.as_ref()).collect();
        assert!(
            str_width(&t) <= exact_w,
            "width={exact_w} 底栏总宽不得超限（实测 {}）：{t}",
            str_width(&t)
        );
    }

    // 窄屏 48 列：右槽权限与中槽依次让位，模型身份必须留存。
    let narrow = status_bar::status_line(&state, 48);
    let narrow_text: String = narrow.spans.iter().map(|span| span.content.as_ref()).collect();
    assert!(
        narrow_text.contains("mock-team-model") && !narrow_text.contains("模式 · 审批"),
        "48 列窄屏应先让位权限并保留模型身份：{narrow_text}"
    );
    assert!(
        str_width(&narrow_text) <= 48,
        "窄屏底栏总宽不得超限（实测 {}）：{narrow_text}",
        str_width(&narrow_text)
    );
}


/// 回归守卫：Ctrl+T 任务抽屉四个页签（Goal / Tasks / Agents / Jobs）中的完成态勾选图标
/// 必须统一使用非 Emoji 文本字符 `✓`（U+2713），其中 Agents 页签为清晰浅灰 `theme::INK_SOFT`，其余页签为 `theme::CHECK`（灰），
/// 禁止出现 `✔`（U+2714，在 macOS/Windows 等终端会被渲染为紫色/彩色 Emoji 而忽略 ANSI 灰色）。
#[test]
fn task_center_all_tabs_render_completed_check_as_non_emoji_gray() {
    let mut state = TuiState::default();
    state.set_goal(TuiGoal {
        id: "goal-done".into(),
        objective: "已完成目标".into(),
        phase: GoalPhase::Completed,
        activation: GoalActivation::Armed,
        round_count: 2,
        max_rounds: Some(5),
        revision: 1,
    });
    state.todos_state = Some(vec![TuiTask {
        id: "todo-done".into(),
        subject: "已完成待办".into(),
        status: TuiTaskStatus::Completed,
        owner: None,
        blocked_by: vec![],
        write_scopes: vec![],
    }]);
    state.subagent_runs = vec![SubagentViewRow {
        session_id: "subagent-done".into(),
        description: "已完成子代理".into(),
        status: pony_agent_core::agent::orchestration::SubagentRunStatus::Completed,
        started_at_ms: 0,
        finished_at_ms: None,
        error: None,
        model: None,
    }];
    state.jobs_state = Some(jobs_panel::JobsViewState {
        jobs: vec![job_row("job-done", jobs_panel::JobStatus::Completed)],
    });

    for tab in TaskCenterTab::ALL {
        state.task_center = Some(TaskCenterState::open_tab(tab));
        let rows = task_center::rows(&state);
        let mut saw_check = false;
        for row in &rows {
            for span in row {
                assert!(
                    !span.content.contains('✔'),
                    "{tab:?} 页签不得包含 Emoji 码位 `✔` (U+2714)，实际 span={span:?}"
                );
                if span.content.contains('✓') {
                    saw_check = true;
                    let expected_fg = if tab == TaskCenterTab::Agents {
                        theme::INK_SOFT
                    } else {
                        theme::CHECK
                    };
                    assert_eq!(
                        span.style.fg,
                        Some(expected_fg),
                        "{tab:?} 页签的 `✓` 图标必须使用预期浅灰/灰阶色，实际 style={:?}",
                        span.style
                    );
                }
            }
        }
        assert!(saw_check, "{tab:?} 页签应渲染至少一个完成态 `✓` 图标");
    }
}

#[test]
fn goal_tab_and_panel_hide_rounds_stopped_when_completed_or_paused() {
    let reason = pony_agent_core::agent::goal::GoalRoundStopReason::TurnSuspended;
    for phase in [GoalPhase::Completed, GoalPhase::Paused] {
        let mut state = TuiState {
            task_center: Some(TaskCenterState::open_tab(TaskCenterTab::Goal)),
            ..Default::default()
        };
        let mut goal = TuiGoal::new("g-1".into(), "完成任务".into(), Some(5));
        goal.phase = phase;
        goal.round_count = 2;
        state.goal_state = Some(goal);
        state.goal_rounds_stopped = Some(reason.clone());

        let drawer_text: String = task_center::content_lines(&state)
            .into_iter()
            .map(|(line, _)| line)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !drawer_text.contains(&reason.visible_line()),
            "{phase:?} 态下 Goal 抽屉不得显示残留的续轮停止行: {drawer_text}"
        );
        let panel_text = goal_panel::render_lines(&state).join("\n");
        assert!(
            !panel_text.contains(&reason.visible_line()),
            "{phase:?} 态下 Ctrl+G 面板不得显示残留的续轮停止行: {panel_text}"
        );
    }

    // set_goal 切到 Completed/Paused 以及 clear_goal_banner 都应清理 goal_rounds_stopped
    let mut state = TuiState {
        goal_rounds_stopped: Some(reason.clone()),
        ..Default::default()
    };
    let mut paused_goal = TuiGoal::new("g-2".into(), "暂停".into(), Some(5));
    paused_goal.phase = GoalPhase::Paused;
    paused_goal.round_count = 1;
    state.set_goal(paused_goal);
    assert!(state.goal_rounds_stopped.is_none());

    state.goal_rounds_stopped = Some(reason);
    state.clear_goal_banner();
    assert!(state.goal_rounds_stopped.is_none());
}

#[test]
fn agents_tab_animates_4dot_braille_hides_inbox_emoji_and_uses_trailing_labels() {
    let mut state = TuiState {
        task_center: Some(TaskCenterState::open_tab(TaskCenterTab::Agents)),
        agent_roster_state: Some(AgentRosterState::new(vec![AgentRosterEntry {
        target: "tm-1".into(),
        name: "coder".into(),
        role: "dev".into(),
        status: "running".into(),
        pending_inbox: 3,
        driving: true,
        session_id: Some("sess-1".into()),
        model: None,
        started_at_ms: None,
        finished_at_ms: None,
        last_error: None,
    }])),
        subagent_runs: vec![SubagentViewRow {
        session_id: "sub-done".into(),
        description: "清理代码".into(),
        status: pony_agent_core::agent::orchestration::SubagentRunStatus::Completed,
        started_at_ms: 0,
        finished_at_ms: None,
        error: None,
        model: None,
    }],
        spinner_tick: 0,
        ..Default::default()
    };
    let lines_t0 = task_center::content_lines(&state);
    let coder_t0 = lines_t0.iter().find(|(t, _)| t.contains("coder")).unwrap().0.clone();
    assert!(coder_t0.starts_with("⣾ "), "tick=0 应为 4 点高盲文帧 ⣾: {coder_t0}");
    assert!(coder_t0.ends_with(" · 运行中"), "后方应只显示纯中文状态标签: {coder_t0}");
    assert!(!coder_t0.contains('✉'), "不得显示尾部 ✉ 图标: {coder_t0}");

    state.spinner_tick = 3;
    let lines_t3 = task_center::content_lines(&state);
    let coder_t3 = lines_t3.iter().find(|(t, _)| t.contains("coder")).unwrap().0.clone();
    assert!(coder_t3.starts_with("⢿ "), "tick=3 应切到第 4 帧 ⢿: {coder_t3}");

    let sub_done = lines_t0.iter().find(|(t, _)| t.contains("清理代码")).unwrap().0.clone();
    assert!(
        sub_done.starts_with(&format!("{GLYPH_CHECK} ")),
        "完成态必须用 GLYPH_CHECK（含 VS15）：{sub_done}"
    );
    assert!(!sub_done.contains("已完成"), "子智能体行首图标已表达状态，行尾不再显示状态文字标签：{sub_done}");
    assert!(sub_done.ends_with("清理代码"), "无耗时且已完成时行尾直接结束于描述：{sub_done}");
    assert!(task_center::has_running_agents_in_drawer(&state));
}

#[test]
fn task_center_selection_has_no_leading_bar_and_highlights_full_row() {
    let mut state = TuiState {
        task_center: Some(TaskCenterState::open_tab(TaskCenterTab::Agents)),
        subagent_runs: vec![
        SubagentViewRow {
            session_id: "sub-1".into(),
            description: "第一条".into(),
            status: pony_agent_core::agent::orchestration::SubagentRunStatus::Completed,
            started_at_ms: 0,
            finished_at_ms: None,
            error: None,
            model: None,
        },
        SubagentViewRow {
            session_id: "sub-2".into(),
            description: "第二条".into(),
            status: pony_agent_core::agent::orchestration::SubagentRunStatus::Completed,
            started_at_ms: 0,
            finished_at_ms: None,
            error: None,
            model: None,
        },
    ],
        ..Default::default()
    };

    // 选中第 0 行与第 1 行时，两行文本内容与前缀列宽完全不变（无 ▏ 抖动）
    let before = task_center::content_lines(&state);
    let row0_sel = before.iter().find(|(t, _)| t.contains("第一条")).unwrap().0.clone();
    assert!(!row0_sel.contains('▏'), "选中行不得包含前方竖线 ▏: {row0_sel}");

    task_center::move_selection(&mut state, 1);
    let after = task_center::content_lines(&state);
    let row0_unsel = after.iter().find(|(t, _)| t.contains("第一条")).unwrap().0.clone();
    assert_eq!(row0_sel, row0_unsel, "切换选中态时行文本与列位置不得发生任何偏移");

    // 渲染到测试终端，确认选中行整行铺满 SURFACE_SEL 底色
    let backend = ratatui::backend::TestBackend::new(60, 10);
    let mut terminal = ratatui::Terminal::new(backend).expect("创建测试终端");
    terminal
        .draw(|f| {
            let _ = task_center::render_with_hit_map(f, f.area(), &state);
        })
        .expect("渲染抽屉");
    let buf = terminal.backend().buffer();
    let mut found_selected_bg = false;
    for y in 0..10 {
        let row_str: String = (0..60).map(|x| buf[(x, y)].symbol()).collect();
        let compact: String = row_str.chars().filter(|c| !c.is_whitespace()).collect();
        if compact.contains("第二条") {
            found_selected_bg = true;
            assert!(!row_str.contains('▏'));
            let mut x = 0u16;
            while x < 60 {
                let cell = &buf[(x, y)];
                assert_eq!(
                    cell.bg,
                    theme::SURFACE_SEL,
                    "选中行第 {x} 列应铺满 SURFACE_SEL 底色"
                );
                let step = Span::raw(cell.symbol()).width().max(1) as u16;
                x = x.saturating_add(step);
            }
        }
    }
    assert!(found_selected_bg, "未在渲染缓冲中找到选中的第二条");
}

#[test]
fn late_goal_rounds_stopped_ignored_when_paused_or_completed_and_cleared_on_resume() {
    let reason = pony_agent_core::agent::goal::GoalRoundStopReason::Cancelled;
    for phase in [GoalPhase::Completed, GoalPhase::Paused] {
        let mut state = TuiState::default();
        let mut goal = TuiGoal::new("g-late".into(), "目标".into(), Some(5));
        goal.phase = phase;
        state.set_goal(goal);
        state.status_text = "目标已更新".into();

        state.apply_goal_rounds_stopped(reason.clone(), reason.visible_line());
        assert!(
            state.goal_rounds_stopped.is_none(),
            "{phase:?} 态收到迟到 GoalRoundsStopped 不得回写 goal_rounds_stopped"
        );
        assert_eq!(
            state.status_text, "目标已更新",
            "{phase:?} 态收到迟到 GoalRoundsStopped 不得覆盖 status_text"
        );
    }

    // Blocked 态仍展示停止原因；从 Blocked 切回 Active（resume）或切换新目标 id 时应清空旧原因
    let mut state = TuiState {
        task_center: Some(TaskCenterState::open_tab(TaskCenterTab::Goal)),
        ..Default::default()
    };
    let mut blocked = TuiGoal::new("g-blk".into(), "阻塞目标".into(), Some(5));
    blocked.phase = GoalPhase::Blocked;
    state.set_goal(blocked);
    state.apply_goal_rounds_stopped(reason.clone(), reason.visible_line());
    let blocked_text: String = task_center::content_lines(&state)
        .into_iter()
        .map(|(line, _)| line)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(blocked_text.contains(&reason.visible_line()));

    let active_resumed = TuiGoal::new("g-blk".into(), "阻塞目标".into(), Some(5));
    state.set_goal(active_resumed);
    assert!(state.goal_rounds_stopped.is_none(), "从非 Active 切回 Active 必须清空旧停止原因");
}

#[test]
fn drawer_running_clock_excludes_waiting_approval_and_failed_driving_teammates() {
    let state = TuiState {
        task_center: Some(TaskCenterState::open_tab(TaskCenterTab::Agents)),
        agent_roster_state: Some(AgentRosterState::new(vec![AgentRosterEntry {
        target: "tm-fail".into(),
        name: "failed-dev".into(),
        role: "dev".into(),
        status: "failed".into(),
        pending_inbox: 0,
        driving: true,
        session_id: Some("sess-fail".into()),
        model: None,
        started_at_ms: None,
        finished_at_ms: None,
        last_error: None,
    }])),
        subagent_runs: vec![SubagentViewRow {
        session_id: "sub-wait".into(),
        description: "等待审批".into(),
        status: pony_agent_core::agent::orchestration::SubagentRunStatus::WaitingApproval,
        started_at_ms: 0,
        finished_at_ms: None,
        error: None,
        model: None,
    }],
        ..Default::default()
    };
    assert!(
        !task_center::has_running_agents_in_drawer(&state),
        "静态 WaitingApproval 与 failed+driving 队友不应触发 160ms 空转"
    );
}

#[test]
fn agents_tab_covers_error_completed_teammate_and_acp_braille_labels() {
    let state = TuiState {
        task_center: Some(TaskCenterState::open_tab(TaskCenterTab::Agents)),
        spinner_tick: 2,
        agent_roster_state: Some(AgentRosterState::new(vec![AgentRosterEntry {
        target: "tm-done".into(),
        name: "reviewer".into(),
        role: "review".into(),
        status: "completed".into(),
        pending_inbox: 2,
        driving: false,
        session_id: Some("sess-done".into()),
        model: None,
        started_at_ms: None,
        finished_at_ms: None,
        last_error: None,
    }])),
        subagent_runs: vec![
        SubagentViewRow {
            session_id: "sub-err".into(),
            description: "拉取代码".into(),
            status: pony_agent_core::agent::orchestration::SubagentRunStatus::Failed,
            started_at_ms: 0,
            finished_at_ms: None,
            error: Some("timeout".into()),
            model: None,
        },
        SubagentViewRow {
            session_id: "sub-fail-empty".into(),
            description: "空错误失败".into(),
            status: pony_agent_core::agent::orchestration::SubagentRunStatus::Failed,
            started_at_ms: 0,
            finished_at_ms: None,
            error: None,
            model: None,
        },
    ],
        acp_delegates: vec![AcpDelegateRow {
        delegate_id: 1,
        agent_id: "codex".into(),
        acp_session_id: "acp-1".into(),
        host_session_id: None,
        cwd: "/tmp/repo".into(),
        started_at_ms: 0,
        description: Some("修复脚本".into()),
    }],
        ..Default::default()
    };

    let lines = task_center::content_lines(&state);
    let find = |needle: &str| {
        lines
            .iter()
            .find(|(t, _)| t.contains(needle))
            .unwrap()
            .0
            .clone()
    };
    let rev = find("reviewer");
    assert!(
        rev.starts_with(&format!("{GLYPH_CHECK} "))
            && rev.ends_with(" · 已完成")
            && !rev.contains('✉'),
        "{rev}"
    );
    let failed_with_err = find("拉取代码");
    assert!(failed_with_err.starts_with("✘ "), "{failed_with_err}");
    assert!(
        failed_with_err.ends_with(&format!(" · 错误：{ERROR_SUMMARY_TRANSIENT}")),
        "{failed_with_err}"
    );
    assert!(!failed_with_err.contains("timeout"), "不得直接透出原始错误文本：{failed_with_err}");
    assert!(!failed_with_err.contains("失败"), "子智能体行尾不再重复「失败」标签：{failed_with_err}");
    let failed_empty = find("空错误失败");
    assert!(failed_empty.starts_with("✘ "), "{failed_empty}");
    assert!(failed_empty.ends_with("空错误失败"), "空错误失败行尾不附带状态文字标签：{failed_empty}");
    let acp = find("修复脚本");
    assert!(acp.starts_with("⣻ ") && acp.ends_with(" · 运行中"), "{acp}");
}

#[test]
fn jobs_tab_and_cjk_wrapped_selection_have_full_row_highlight_and_readable_fg() {
    // 1) Jobs 页签无 ▏、零偏移、选中行整行铺满 SURFACE_SEL 且 GHOST 提亮为 MUTED
    let mut state = TuiState {
        task_center: Some(TaskCenterState::open_tab(TaskCenterTab::Jobs)),
        ..Default::default()
    };
    let mut j1 = job_row("job-1", jobs_panel::JobStatus::Running);
    j1.description = Some("构建任务一".into());
    let mut j2 = job_row("job-2", jobs_panel::JobStatus::Completed);
    j2.description = Some("测试任务二".into());
    state.jobs_state = Some(jobs_panel::JobsViewState {
        jobs: vec![j1, j2],
    });
    let row0_sel = task_center::content_lines(&state)
        .into_iter()
        .find(|(t, _)| t.contains("构建任务一"))
        .unwrap()
        .0;
    assert!(!row0_sel.contains('▏'));
    task_center::move_selection(&mut state, 1);
    let row0_unsel = task_center::content_lines(&state)
        .into_iter()
        .find(|(t, _)| t.contains("构建任务一"))
        .unwrap()
        .0;
    assert_eq!(row0_sel, row0_unsel);

    // 2) 窄宽度下 CJK 长文案折行，每一条续行均铺满 SURFACE_SEL 且不出现 GHOST 低对比度前景
    let narrow_state = TuiState {
        task_center: Some(TaskCenterState::open_tab(TaskCenterTab::Agents)),
        subagent_runs: vec![SubagentViewRow {
        session_id: "sub-cjk".into(),
        description: "这是一段非常长的中文子智能体任务描述用来触发窄终端折行".into(),
        status: pony_agent_core::agent::orchestration::SubagentRunStatus::Completed,
        started_at_ms: 1,
        finished_at_ms: None,
        error: None,
        model: None,
    }],
        ..Default::default()
    };
    let backend = ratatui::backend::TestBackend::new(28, 12);
    let mut terminal = ratatui::Terminal::new(backend).expect("创建窄终端");
    terminal
        .draw(|f| {
            let _ = task_center::render_with_hit_map(f, f.area(), &narrow_state);
        })
        .expect("渲染窄抽屉");
    let buf = terminal.backend().buffer();
    let mut highlighted_rows = 0usize;
    for y in 0..12 {
        if buf[(0, y)].bg == theme::SURFACE_SEL {
            highlighted_rows += 1;
            let mut x = 0u16;
            while x < 28 {
                let cell = &buf[(x, y)];
                assert_eq!(cell.bg, theme::SURFACE_SEL);
                assert_ne!(cell.fg, theme::GHOST, "选中行内不应残留低对比度 theme::GHOST");
                let step = Span::raw(cell.symbol()).width().max(1) as u16;
                x = x.saturating_add(step);
            }
        }
    }
    assert!(highlighted_rows >= 2, "长中文描述在 28 列宽下应折为多行且每行均高亮，实际 {highlighted_rows}");
}


#[test]
fn subagent_rows_omit_trailing_status_labels_and_freeze_elapsed_after_completion() {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0);
    // 2 小时前启动，但 42 秒后即已完成：若误用 now 计时会变成 2h0m，冻结后必须恒定为 42s。
    let two_hours_ago_ms = now_ms.saturating_sub(2 * 3600 * 1000);
    let completed_end_ms = two_hours_ago_ms + 42_000;
    // 正在运行的子智能体：15 秒前启动，应显示实时计时。
    let running_start_ms = now_ms.saturating_sub(15_000);

    let state = TuiState {
        task_center: Some(TaskCenterState::open_tab(TaskCenterTab::Agents)),
        spinner_tick: 1,
        subagent_runs: vec![
        SubagentViewRow {
            session_id: "sub-running".into(),
            description: "代码库调研".into(),
            status: pony_agent_core::agent::orchestration::SubagentRunStatus::Running,
            started_at_ms: running_start_ms,
            finished_at_ms: None,
            error: None,
            model: None,
        },
        SubagentViewRow {
            session_id: "sub-done-frozen".into(),
            description: "已冻结的审核".into(),
            status: pony_agent_core::agent::orchestration::SubagentRunStatus::Completed,
            started_at_ms: two_hours_ago_ms,
            finished_at_ms: Some(completed_end_ms),
            error: None,
            model: None,
        },
        SubagentViewRow {
            session_id: "sub-done-no-end".into(),
            description: "无结束时刻的完成项".into(),
            status: pony_agent_core::agent::orchestration::SubagentRunStatus::Completed,
            started_at_ms: two_hours_ago_ms,
            finished_at_ms: None,
            error: None,
            model: None,
        },
        SubagentViewRow {
            session_id: "sub-wait".into(),
            description: "审批阻塞项".into(),
            status: pony_agent_core::agent::orchestration::SubagentRunStatus::WaitingApproval,
            started_at_ms: two_hours_ago_ms,
            finished_at_ms: Some(two_hours_ago_ms + 9_000),
            error: None,
            model: None,
        },
    ],
        ..Default::default()
    };

    let lines = task_center::content_lines(&state);
    let find = |needle: &str| {
        lines
            .iter()
            .find(|(t, _)| t.contains(needle))
            .unwrap_or_else(|| panic!("未找到 {needle}: {lines:?}"))
            .0
            .clone()
    };

    let running_line = find("代码库调研");
    assert!(running_line.starts_with("⣽ "), "{running_line}");
    assert!(running_line.contains(" · ") && running_line.ends_with('s'), "运行中子智能体应显示实时计时：{running_line}");
    assert!(!running_line.contains("运行中"), "运行中子智能体行尾不再显示「运行中」标签：{running_line}");

    let frozen_line = find("已冻结的审核");
    assert!(frozen_line.starts_with(&format!("{GLYPH_CHECK} ")), "{frozen_line}");
    assert!(
        frozen_line.ends_with(" · 42s"),
        "已完成子智能体耗时必须冻结在 finished_at_ms - started_at_ms (42s)，不得继续随当前时间增长：{frozen_line}"
    );
    assert!(!frozen_line.contains("已完成"), "{frozen_line}");

    let no_end_line = find("无结束时刻的完成项");
    assert!(no_end_line.starts_with(&format!("{GLYPH_CHECK} ")), "{no_end_line}");
    assert!(
        no_end_line.ends_with("无结束时刻的完成项"),
        "已完成且缺少 finished_at_ms 时不得回落 now 继续计时：{no_end_line}"
    );

    let wait_line = find("审批阻塞项");
    assert!(wait_line.starts_with(&format!("{GLYPH_PAUSED} ")), "{wait_line}");
    assert!(wait_line.ends_with(" · 9s"), "{wait_line}");
    assert!(!wait_line.contains("待审批"), "{wait_line}");
}

#[test]
fn agents_tab_renders_faint_model_name_and_right_aligned_elapsed_for_teammates_and_subagents() {
    use crate::tui::protocol::{AgentRosterEntry, AgentRosterState, SubagentViewRow};
    use crate::tui::theme;
    use std::time::{SystemTime, UNIX_EPOCH};

    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let ten_secs_ago = now_ms.saturating_sub(10_000);
    let two_hours_ago = now_ms.saturating_sub(7_200_000);

    let mut state = TuiState::default();
    let mut center = TaskCenterState::new();
    center.tab = TaskCenterTab::Agents;
    state.task_center = Some(center);
    // 让选中行指向第 0 个可选条目（alice），同时测试未选中条目（bob / sub-done）的 GHOST 轻显色。
    state.agent_roster_state = Some(AgentRosterState {
        selected: 0,
        entries: vec![
            AgentRosterEntry {
                target: "alice".into(),
                name: "alice".into(),
                role: "审核员".into(),
                status: "running".into(),
                pending_inbox: 0,
                driving: true,
                session_id: Some("sess-alice".into()),
                model: Some("claude-sonnet-4".into()),
                started_at_ms: Some(ten_secs_ago),
                finished_at_ms: None,
                last_error: None,
            },
            AgentRosterEntry {
                target: "bob".into(),
                name: "bob".into(),
                role: "teammate".into(),
                status: "inactive".into(),
                pending_inbox: 0,
                driving: false,
                session_id: Some("sess-bob".into()),
                model: Some("gpt-5-mini".into()),
                started_at_ms: Some(two_hours_ago),
                finished_at_ms: Some(two_hours_ago + 35_000),
                last_error: None,
            },
        ],
    });
    state.subagent_runs = vec![SubagentViewRow {
        session_id: "sub-done".into(),
        description: "安全复核".into(),
        status: pony_agent_core::agent::orchestration::SubagentRunStatus::Completed,
        started_at_ms: two_hours_ago,
        finished_at_ms: Some(two_hours_ago + 42_000),
        error: None,
        model: Some("gemini-2.5-pro".into()),
    }];

    let width = 80usize;
    let lines = task_center::build_lines(&state, width);
    let find_line = |needle: &str| {
        lines
            .iter()
            .find(|line| {
                let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
                text.contains(needle)
            })
            .unwrap_or_else(|| panic!("未找到 {needle}"))
    };

    // 1. 选中队友（alice）：模型名在名字/角色后轻显（选中态从 GHOST 提亮为 MUTED），实时计时右对齐至 width。
    let alice = find_line("alice");
    assert_eq!(alice.width(), width, "选中队友行应铺满整行宽度");
    let alice_model = alice
        .spans
        .iter()
        .find(|s| s.content.contains("claude-sonnet-4"))
        .expect("队友行应包含模型名");
    assert_eq!(alice_model.style.fg, Some(theme::MUTED));
    let alice_last = alice.spans.last().expect("应有右对齐计时片段");
    assert!(
        alice_last.content.ends_with('s'),
        "运行中队友末尾应为实时计时：{:?}",
        alice_last.content
    );
    assert_eq!(alice_last.style.fg, Some(theme::MUTED));

    // 2. 未选中队友（bob）：模型名使用 GHOST 轻显色，冻结耗时 35s 贴右对齐至 width。
    let bob = find_line("bob");
    assert_eq!(bob.width(), width, "未选中队友行含右对齐计时时总宽应贴齐 width");
    let bob_model = bob
        .spans
        .iter()
        .find(|s| s.content.contains("gpt-5-mini"))
        .expect("未选中队友行应包含模型名");
    assert_eq!(bob_model.style.fg, Some(theme::GHOST));
    let bob_last = bob.spans.last().expect("应有右对齐计时片段");
    assert_eq!(bob_last.content.as_ref(), "35s");
    assert_eq!(bob_last.style.fg, Some(theme::GHOST));

    // 3. 未选中子智能体（安全复核）：模型名使用 GHOST 轻显色，冻结耗时 42s 贴右对齐至 width。
    let sub = find_line("安全复核");
    assert_eq!(sub.width(), width, "子智能体行含右对齐计时时总宽应贴齐 width");
    let sub_model = sub
        .spans
        .iter()
        .find(|s| s.content.contains("gemini-2.5-pro"))
        .expect("子智能体行应包含模型名");
    assert_eq!(sub_model.style.fg, Some(theme::GHOST));
    let sub_last = sub.spans.last().expect("应有右对齐计时片段");
    assert_eq!(sub_last.content.as_ref(), "42s");
    assert_eq!(sub_last.style.fg, Some(theme::GHOST));
    let sub_text: String = sub.spans.iter().map(|s| s.content.as_ref()).collect();
    assert!(
        !sub_text.contains(" · 42s"),
        "渲染态耗时应右对齐贴边，不再以「 · 42s」紧跟正文：{sub_text}"
    );
}

#[test]
fn agents_tab_narrow_width_wraps_right_aligned_timer_and_preserves_offset() {
    use crate::tui::protocol::SubagentViewRow;
    use crate::tui::theme;
    use std::time::{SystemTime, UNIX_EPOCH};

    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let start_ms = now_ms.saturating_sub(120_000);

    let mut state = TuiState::default();
    let mut center = TaskCenterState::new();
    center.tab = TaskCenterTab::Agents;
    center.selected_index = 1;
    state.task_center = Some(center);
    state.subagent_runs = vec![
        SubagentViewRow {
            session_id: "sub-narrow-1".into(),
            description: "超长子智能体任务描述用于触发窄屏折行".into(),
            status: pony_agent_core::agent::orchestration::SubagentRunStatus::Failed,
            started_at_ms: start_ms,
            finished_at_ms: Some(start_ms + 42_000),
            error: Some("工具超时".into()),
            model: Some("claude-sonnet-4".into()),
        },
        SubagentViewRow {
            session_id: "sub-narrow-2".into(),
            description: "第二项任务".into(),
            status: pony_agent_core::agent::orchestration::SubagentRunStatus::Completed,
            started_at_ms: start_ms,
            finished_at_ms: Some(start_ms + 7_000),
            error: None,
            model: Some("gpt-5-mini".into()),
        },
    ];

    let width = 30usize;
    let lines = task_center::build_lines(&state, width);
    // 第 0 项被折行后，第 1 项的 selection_line_offset 必须与实际渲染行号严格一致。
    let offset = task_center::selection_line_offset(&state, width).expect("selected offset");
    let selected_text: String = lines[offset]
        .spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect();
    assert!(
        selected_text.contains("第二项任务"),
        "折行后 selection_line_offset 必须精准指向第二项任务，实际 lines[{offset}]={selected_text:?}"
    );
    assert_eq!(lines[offset].width(), width);

    // 第 0 项包含 model + error + 右对齐 42s，且每行不超过 width。
    for line in &lines {
        assert!(line.width() <= width, "渲染行宽度不得超出 {width}: {:?}", line);
    }
    let timer_line = lines
        .iter()
        .find(|line| line.spans.last().is_some_and(|s| s.content.as_ref() == "42s"))
        .expect("窄屏折行后 42s 仍应右对齐渲染");
    assert_eq!(timer_line.width(), width);
    assert_eq!(timer_line.spans.last().unwrap().style.fg, Some(theme::GHOST));
}

#[test]
fn drawer_live_subagent_errors_render_user_facing_enum_without_raw_leak() {
    use pony_agent_core::agent::orchestration::SubagentRunStatus;

    let cases: [(&str, &str, &str, &[&str]); 6] = [
        (
            "鉴权失败子代理",
            "provider 返回错误状态：401 Unauthorized；耗时=4ms",
            ERROR_SUMMARY_AUTH,
            &["401", "Unauthorized"],
        ),
        (
            "限流失败子代理",
            r#"provider 返回错误状态：429 Too Many Requests；耗时=18ms；响应正文：{"error":{"type":"exceeded_current_quota_error","message":"You've reached your 5-hour usage limit, resets at 06:01 UTC"}}"#,
            ERROR_SUMMARY_RATE_LIMITED,
            &["429", "Too Many Requests", "exceeded_current_quota_error"],
        ),
        (
            "非法工具调用子代理",
            r#"provider 返回错误状态：400 Bad Request；耗时=3194ms；响应正文：{"error":{"code":"INVALID_TOOL_CALL"}}"#,
            ERROR_SUMMARY_INVALID_TOOL_CALL,
            &["400", "INVALID_TOOL_CALL", "{\"error\""],
        ),
        (
            "错误请求子代理",
            "provider 返回错误状态：400 Bad Request；耗时=12ms",
            ERROR_SUMMARY_BAD_REQUEST,
            &["400", "Bad Request"],
        ),
        (
            "超时失败子代理",
            "followup_sync:attempt=1/5 failed class=TransientRetryable timeout after 45001ms",
            ERROR_SUMMARY_TRANSIENT,
            &["timeout", "TransientRetryable", "45001ms"],
        ),
        (
            "未知异常子代理",
            "panic at provider::stream stacktrace: unexpected invariant violation",
            ERROR_SUMMARY_GENERIC,
            &["panic", "stacktrace", "provider::stream"],
        ),
    ];

    let state = TuiState {
        task_center: Some(TaskCenterState::open_tab(TaskCenterTab::Agents)),
        subagent_runs: cases
        .iter()
        .enumerate()
        .map(|(idx, (desc, raw, _, _))| SubagentViewRow {
            session_id: format!("sub-enum-{idx}"),
            description: (*desc).to_string(),
            status: SubagentRunStatus::Failed,
            started_at_ms: 0,
            finished_at_ms: None,
            error: Some((*raw).to_string()),
            model: None,
        })
        .collect(),
        ..Default::default()
    };

    let lines = task_center::content_lines(&state);
    for (desc, _, expected_summary, forbidden) in cases {
        let line = lines
            .iter()
            .find(|(text, _)| text.contains(desc))
            .map(|(text, _)| text.as_str())
            .unwrap_or_else(|| panic!("未找到子智能体行 {desc}: {lines:?}"));
        let expected_fragment = format!(" · {ERROR_SUMMARY_PREFIX}{expected_summary}");
        assert!(
            line.contains(&expected_fragment),
            "子智能体行应展示主消息同源错误枚举文案（期望含 {expected_fragment:?}），实际：{line:?}"
        );
        for raw_token in forbidden {
            assert!(
                !line.contains(raw_token),
                "子智能体行不得泄露底层原始报错片段 {raw_token:?}：{line:?}"
            );
        }
    }
}

#[test]
fn drawer_history_subagent_errors_render_user_facing_enum_without_raw_leak() {
    use pony_agent_core::agent::session::TurnTraceRecord;
    use pony_agent_core::agent::telemetry::TurnToolActivity;

    let make_activity = |id: &str, desc: &str, result: &str| TurnToolActivity {
        id: id.to_string(),
        name: "subagent".to_string(),
        canonical_tool_name: Some("subagent".to_string()),
        display_name_zh: None,
        status: "done".to_string(),
        description: String::new(),
        arguments_text: Some(format!(r#"{{"description":"{desc}","prompt":"x"}}"#)),
        result_text: Some(result.to_string()),
        duration_seconds: None,
        parent_activity_id: None,
        artifacts: None,
        error: None,
        capability_invocation: None,
    };

    let traces = vec![TurnTraceRecord {
        turn_id: "turn-hist-err".to_string(),
        title: String::new(),
        phase: "completed".to_string(),
        tool_activities: vec![
            make_activity(
                "act-auth",
                "历史鉴权子代理",
                r#"{"ok":false,"error":{"message":"provider 返回错误状态：401 Unauthorized；耗时=9ms"}}"#,
            ),
            make_activity(
                "act-rate",
                "历史限流子代理",
                r#"{"ok":true,"result":{"subagent_id":"sub-hist-429","status":"failed","error":"provider 返回错误状态：429 Too Many Requests；耗时=18ms"}}"#,
            ),
        ],
        ..TurnTraceRecord::default()
    }];

    let state = TuiState {
        task_center: Some(TaskCenterState::open_tab(TaskCenterTab::Agents)),
        history_snapshot: Some(session_history::from_traces(&traces)),
        ..Default::default()
    };

    let lines = task_center::content_lines(&state);
    let auth_line = lines
        .iter()
        .find(|(text, _)| text.contains("历史鉴权子代理"))
        .map(|(text, _)| text.as_str())
        .expect("应渲染历史鉴权失败子代理");
    assert!(
        auth_line.contains(&format!(" · {ERROR_SUMMARY_PREFIX}{ERROR_SUMMARY_AUTH}")),
        "历史子代理应复用权威错误枚举映射：{auth_line:?}"
    );
    assert!(!auth_line.contains("401") && !auth_line.contains("Unauthorized"));

    let rate_line = lines
        .iter()
        .find(|(text, _)| text.contains("历史限流子代理"))
        .map(|(text, _)| text.as_str())
        .expect("应渲染历史限流失败子代理");
    assert!(
        rate_line.contains(&format!(" · {ERROR_SUMMARY_PREFIX}{ERROR_SUMMARY_RATE_LIMITED}")),
        "历史子代理限流错误应复用权威错误枚举映射：{rate_line:?}"
    );
    assert!(!rate_line.contains("429") && !rate_line.contains("Too Many Requests"));
}

#[test]
fn drawer_failed_teammate_renders_user_facing_enum_and_preserves_none_fallback() {
    let state = TuiState {
        task_center: Some(TaskCenterState::open_tab(TaskCenterTab::Agents)),
        agent_roster_state: Some(AgentRosterState::new(vec![
        AgentRosterEntry {
            target: "tm-auth-fail".into(),
            name: "鉴权队友".into(),
            role: "reviewer".into(),
            status: "failed".into(),
            pending_inbox: 0,
            driving: false,
            session_id: Some("sess-tm-auth".into()),
            model: None,
            started_at_ms: None,
            finished_at_ms: None,
            last_error: Some("provider 返回错误状态：401 Unauthorized；耗时=4ms".into()),
        },
        AgentRosterEntry {
            target: "tm-no-err".into(),
            name: "无详情队友".into(),
            role: "worker".into(),
            status: "failed".into(),
            pending_inbox: 0,
            driving: false,
            session_id: Some("sess-tm-none".into()),
            model: None,
            started_at_ms: None,
            finished_at_ms: None,
            last_error: None,
        },
    ])),
        ..Default::default()
    };

    let lines = task_center::content_lines(&state);
    let auth_line = lines
        .iter()
        .find(|(text, _)| text.contains("鉴权队友"))
        .map(|(text, _)| text.as_str())
        .expect("应渲染带 last_error 的失败队友");
    assert!(
        auth_line.ends_with(&format!(" · {ERROR_SUMMARY_PREFIX}{ERROR_SUMMARY_AUTH}")),
        "失败队友有 last_error 时应渲染映射后的错误枚举文案：{auth_line:?}"
    );
    assert!(!auth_line.contains("401") && !auth_line.contains("Unauthorized"));

    let fallback_line = lines
        .iter()
        .find(|(text, _)| text.contains("无详情队友"))
        .map(|(text, _)| text.as_str())
        .expect("应渲染无 last_error 的失败队友");
    assert!(
        fallback_line.ends_with(" · 失败"),
        "无 last_error 时保留「失败」状态词：{fallback_line:?}"
    );
}

#[test]
fn drawer_agent_error_rendering_is_idempotent_for_pre_mapped_text() {
    use pony_agent_core::agent::orchestration::SubagentRunStatus;

    let mapped_auth = format!("{ERROR_SUMMARY_PREFIX}{ERROR_SUMMARY_AUTH}");
    let double_transient = format!("{ERROR_SUMMARY_PREFIX}{ERROR_SUMMARY_PREFIX}{ERROR_SUMMARY_TRANSIENT}");

    let state = TuiState {
        task_center: Some(TaskCenterState::open_tab(TaskCenterTab::Agents)),
        agent_roster_state: Some(AgentRosterState::new(vec![AgentRosterEntry {
        target: "tm-mapped".into(),
        name: "幂等队友".into(),
        role: "worker".into(),
        status: "failed".into(),
        pending_inbox: 0,
        driving: false,
        session_id: Some("sess-tm-mapped".into()),
        model: None,
        started_at_ms: None,
        finished_at_ms: None,
        last_error: Some(mapped_auth.clone()),
    }])),
        subagent_runs: vec![SubagentViewRow {
        session_id: "sub-mapped".into(),
        description: "幂等子代理".into(),
        status: SubagentRunStatus::Failed,
        started_at_ms: 0,
        finished_at_ms: None,
        error: Some(double_transient),
        model: None,
    }],
        ..Default::default()
    };

    let lines = task_center::content_lines(&state);
    let tm_line = lines
        .iter()
        .find(|(text, _)| text.contains("幂等队友"))
        .map(|(text, _)| text.as_str())
        .expect("幂等队友行");
    assert!(tm_line.ends_with(&format!(" · {mapped_auth}")), "{tm_line:?}");
    assert!(!tm_line.contains("错误：错误："), "{tm_line:?}");

    let sub_line = lines
        .iter()
        .find(|(text, _)| text.contains("幂等子代理"))
        .map(|(text, _)| text.as_str())
        .expect("幂等子代理行");
    assert!(
        sub_line.ends_with(&format!(" · {ERROR_SUMMARY_PREFIX}{ERROR_SUMMARY_TRANSIENT}")),
        "{sub_line:?}"
    );
    assert!(!sub_line.contains("错误：错误："), "{sub_line:?}");
    assert!(!sub_line.contains(ERROR_SUMMARY_GENERIC), "{sub_line:?}");
}

#[test]
fn enter_unpersisted_failed_teammate_maps_last_error_without_raw_leak() {
    let control_plane = pony_agent_core::agent::control_plane::HostControlPlane::new();
    let goal_cancel = crate::GoalRoundCancelToken::new();
    let in_flight = crate::tui::runtime_bridge::TurnLoopInFlightRegistry::default();
    let mut state = TuiState {
        session_id: "main-tm-err".to_string(),
        task_center: Some(TaskCenterState::open_tab(TaskCenterTab::Agents)),
        agent_roster_state: Some(AgentRosterState::new(vec![AgentRosterEntry {
        target: "tm-failed-detail".into(),
        name: "鉴权失败队友".into(),
        role: "reviewer".into(),
        status: "failed".into(),
        pending_inbox: 0,
        driving: false,
        session_id: Some("sess-tm-unpersisted".into()),
        model: None,
        started_at_ms: None,
        finished_at_ms: None,
        last_error: Some("provider 返回错误状态：401 Unauthorized；耗时=4ms".into()),
    }])),
        ..Default::default()
    };

    assert!(crate::tui::runtime_bridge::enter_teammate_session(
        &mut state,
        &control_plane,
        "tm-failed-detail",
        &goal_cancel,
        &in_flight,
    ));
    assert!(
        state.messages.iter().any(|m| {
            m.content.contains("执行失败")
                && m.content.contains(&format!("{ERROR_SUMMARY_PREFIX}{ERROR_SUMMARY_AUTH}"))
                && !m.content.contains("401")
                && !m.content.contains("Unauthorized")
        }),
        "未落盘失败队友详情回退应展示映射后的错误枚举文案且不泄露原文: {:?}",
        state.messages
    );
}


#[test]
fn drawer_non_failed_subagent_ignores_stale_error_in_live_and_history_modes() {
    use pony_agent_core::agent::orchestration::SubagentRunStatus;

    let live = TuiState {
        task_center: Some(TaskCenterState::open_tab(TaskCenterTab::Agents)),
        subagent_runs: vec![SubagentViewRow {
        session_id: "sub-done-stale".into(),
        description: "已完成子代理".into(),
        status: SubagentRunStatus::Completed,
        started_at_ms: 0,
        finished_at_ms: None,
        error: Some("provider 返回错误状态：401 Unauthorized；耗时=4ms".into()),
        model: None,
    }],
        ..Default::default()
    };
    let live_line = task_center::content_lines(&live)
        .into_iter()
        .find(|(text, _)| text.contains("已完成子代理"))
        .map(|(text, _)| text)
        .expect("live 已完成子代理行");
    assert!(
        !live_line.contains(ERROR_SUMMARY_PREFIX) && !live_line.contains("401"),
        "非 Failed 子代理不得显示错误后缀: {live_line:?}"
    );

    let mut hist = TuiState {
        task_center: Some(TaskCenterState::open_tab(TaskCenterTab::Agents)),
        ..Default::default()
    };
    hist.history_snapshot = Some(session_history::SessionHistorySnapshot {
        subagents: vec![SubagentViewRow {
            session_id: "sub-hist-done".into(),
            description: "历史已完成子代理".into(),
            status: SubagentRunStatus::Completed,
            started_at_ms: 0,
            finished_at_ms: None,
            error: Some("timeout".into()),
            model: None,
        }],
        ..session_history::SessionHistorySnapshot::default()
    });
    let hist_line = task_center::content_lines(&hist)
        .into_iter()
        .find(|(text, _)| text.contains("历史已完成子代理"))
        .map(|(text, _)| text)
        .expect("历史已完成子代理行");
    assert!(
        !hist_line.contains(ERROR_SUMMARY_PREFIX) && !hist_line.contains("timeout"),
        "历史非 Failed 子代理不得显示错误后缀: {hist_line:?}"
    );
}
