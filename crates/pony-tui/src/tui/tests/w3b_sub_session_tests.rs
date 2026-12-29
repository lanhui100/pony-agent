//! 原 `tui.rs` 内联测试模块 `mod w3b_sub_session_tests`（Step1 机械外移，断言零改动）。

use super::*;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

fn roster_entry(target: &str, session: Option<&str>) -> AgentRosterEntry {
    AgentRosterEntry {
        target: target.to_string(),
        name: format!("{target}-name"),
        role: "executor".to_string(),
        status: "inactive".to_string(),
        pending_inbox: 0,
        driving: false,
        session_id: session.map(str::to_string),
        model: None,
        started_at_ms: None,
        finished_at_ms: None,
        last_error: None,
    }
}

fn context(position: Option<(usize, usize)>) -> SubSessionContext {
    SubSessionContext {
        target: "worker-1".to_string(),
        name: "Ada".to_string(),
        role: "executor".to_string(),
        position,
        showing_placeholder: false,
    }
}

#[test]
fn shortcut_only_ctrl_arrows() {
    let key = |code, modifiers| KeyEvent::new(code, modifiers);
    assert_eq!(
        sub_session_shortcut(&key(KeyCode::Up, KeyModifiers::CONTROL)),
        Some(SubSessionShortcut::ReturnToMain)
    );
    assert_eq!(
        sub_session_shortcut(&key(KeyCode::Right, KeyModifiers::CONTROL)),
        Some(SubSessionShortcut::Switch(SubSessionStep::Next))
    );
    assert_eq!(
        sub_session_shortcut(&key(KeyCode::Left, KeyModifiers::CONTROL)),
        Some(SubSessionShortcut::Switch(SubSessionStep::Prev))
    );
    // 裸方向键 / Ctrl+Char / Alt+Up 一律不消费（保持原有光标与输入语义）。
    assert_eq!(sub_session_shortcut(&key(KeyCode::Left, KeyModifiers::NONE)), None);
    assert_eq!(sub_session_shortcut(&key(KeyCode::Up, KeyModifiers::NONE)), None);
    assert_eq!(
        sub_session_shortcut(&key(KeyCode::Char('a'), KeyModifiers::CONTROL)),
        None
    );
    assert_eq!(sub_session_shortcut(&key(KeyCode::Up, KeyModifiers::ALT)), None);
}

#[test]
fn candidates_drop_lead_sessionless_and_unloadable() {
    let entries = vec![
        roster_entry("lead", Some("sess-lead")),
        roster_entry("worker-1", Some("sess-1")),
        roster_entry("worker-2", None),
        roster_entry("worker-3", Some("sess-3")),
    ];
    let candidates =
        sub_session_candidates(&entries, |session_id| session_id != "sess-3");
    let targets: Vec<&str> = candidates
        .iter()
        .map(|candidate| candidate.target.as_str())
        .collect();
    assert_eq!(targets, vec!["worker-1"], "只保留真实可加载的非 lead 会话");
    assert_eq!(candidates[0].session_id, "sess-1");
    assert_eq!(candidates[0].name, "worker-1-name");
}

#[test]
fn step_wraps_and_handles_miss() {
    let entries = vec![
        roster_entry("worker-1", Some("sess-1")),
        roster_entry("worker-2", Some("sess-2")),
        roster_entry("worker-3", Some("sess-3")),
    ];
    let candidates = sub_session_candidates(&entries, |_| true);
    let target = |step, current: Option<&str>| {
        step_sub_session_target(&candidates, current, step)
            .map(|candidate| candidate.target.clone())
    };
    assert_eq!(target(SubSessionStep::Next, Some("worker-3")), Some("worker-1".into()));
    assert_eq!(target(SubSessionStep::Prev, Some("worker-1")), Some("worker-3".into()));
    assert_eq!(target(SubSessionStep::Next, Some("worker-1")), Some("worker-2".into()));
    assert_eq!(target(SubSessionStep::Next, None), Some("worker-1".into()));
    assert_eq!(target(SubSessionStep::Prev, None), Some("worker-3".into()));
    // 当前目标不在候选序列里 ⇒ Next 取首个、Prev 取末个。
    assert_eq!(target(SubSessionStep::Next, Some("gone")), Some("worker-1".into()));
    assert_eq!(target(SubSessionStep::Prev, Some("gone")), Some("worker-3".into()));
    assert!(step_sub_session_target(&[], None, SubSessionStep::Next).is_none());
}

#[test]
fn badge_text_formats_position() {
    assert_eq!(
        sub_session_badge_text(&context(Some((2, 5)))),
        "子智能体 · Ada（executor） 2/5 · Ctrl+↑ 返回主会话 · Ctrl+←/→ 切换"
    );
    assert_eq!(
        sub_session_badge_text(&context(None)),
        "子智能体 · Ada（executor） · Ctrl+↑ 返回主会话 · Ctrl+←/→ 切换"
    );
}

#[test]
fn roster_command_accepts_agents_and_teams() {
    assert!(is_agent_roster_command("/agents"));
    assert!(is_agent_roster_command("  /TEAMS "));
    assert!(!is_agent_roster_command("/tasks"));
    assert!(!is_agent_roster_command("/agents worker-1"));
}

#[test]
fn badge_render_survives_narrow_terminal() {
    use pony_agent_core::agent::orchestration::SubagentRunStatus;

    let mut state = TuiState {
        session_id: "narrow-sub".to_string(),
        model: "claude-sonnet-4".to_string(),
        permission_mode: PermissionMode::WorkspaceWrite,
        sub_session: Some(context(Some((1, 2)))),
        ..Default::default()
    };
    state.subagent_runs.push(SubagentViewRow {
        session_id: "narrow-sub".to_string(),
        description: "Ada".to_string(),
        status: SubagentRunStatus::WaitingApproval,
        started_at_ms: 0,
        finished_at_ms: None,
        error: None,
        model: None,
    });
    for width in [0usize, 1, 2, 3, 8, 10, 14, 16, 18, 20, 24, 40, 60, 80, 120] {
        let line = status_bar::status_line(&state, width);
        let rendered: String = line.spans.iter().map(|span| span.content.as_ref()).collect();
        assert!(
            str_width(&rendered) <= width,
            "width={width} 子会话状态条不得超宽（实测 {}）：{rendered}",
            str_width(&rendered)
        );
    }
}

fn render_ui(state: &mut TuiState, width: u16, height: u16) -> ratatui::buffer::Buffer {
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height))
        .expect("TestBackend 应可创建");
    terminal.draw(|f| ui(f, state)).expect("ui 渲染不得失败");
    terminal.backend().buffer().clone()
}

/// 行内文本匹配：宽字符的右侧占位 cell 是空白，故与断言串比较前先去空白。
fn find_row(buf: &ratatui::buffer::Buffer, needle: &str) -> Option<u16> {
    (0..buf.area.height).find(|y| {
        let text: String = (0..buf.area.width)
            .flat_map(|x| buf[(x, *y)].symbol().chars())
            .filter(|c| !c.is_whitespace())
            .collect();
        text.contains(needle)
    })
}

#[test]
fn badge_row_appears_only_in_sub_session() {
    let mut main_state = TuiState::default();
    main_state.task_glance.team_open = 2;
    main_state.task_glance.team_done = 1;
    main_state.task_glance.team_total = 3;
    let main = render_ui(&mut main_state, 100, 24);
    assert!(
        find_row(&main, "子智能体").is_none(),
        "主会话不得出现子会话徽标"
    );
    assert_eq!(
        find_row(&main, "任务1/3"),
        Some(main.area.height - 1),
        "主会话底部状态行左槽应正常展示主会话任务摘要"
    );

    let mut sub_state = TuiState::default();
    sub_state.task_glance.team_open = 2;
    sub_state.task_glance.team_done = 1;
    sub_state.task_glance.team_total = 3;
    sub_state.sub_session = Some(context(Some((1, 2))));
    let sub = render_ui(&mut sub_state, 100, 24);
    let row = find_row(&sub, "子智能体").expect("子会话必须在底部状态行左槽渲染身份信息");
    assert_eq!(
        row,
        sub.area.height - 1,
        "子会话状态与快捷键必须合并进底部状态行（不再在输入框下方堆叠额外一行）"
    );
    assert!(find_row(&sub, "»").is_some(), "子会话状态行必须有 `»` 标记");
    let chevron_col = (0..sub.area.width)
        .find(|&x| sub[(x, row)].symbol() == "»")
        .expect("子会话状态行应包含 `»` 符号单元格");
    assert_eq!(
        sub[(chevron_col, row)].bg,
        theme::SUB_PILL_BG,
        "子会话底栏前缀应带有低饱和胶囊底色"
    );
    assert!(
        find_row(&sub, "Ctrl+↑").is_some(),
        "子会话状态行必须包含返回主会话快捷键提醒"
    );
    assert!(
        find_row(&sub, "任务1/3").is_none(),
        "进入子会话后底部左侧不得再堆叠或残留主会话任务摘要"
    );
}

#[test]
fn sub_session_status_bar_shows_live_status_and_progressive_shortcuts() {
    use pony_agent_core::agent::orchestration::SubagentRunStatus;

    let mut state = TuiState {
        session_id: "sub-sess-1".to_string(),
        model: "mock-model".to_string(),
        permission_mode: PermissionMode::WorkspaceWrite,
        ..Default::default()
    };
    state.task_glance.team_open = 2;
    state.task_glance.team_total = 3;
    state.sub_session = Some(context(Some((1, 2))));
    state.subagent_runs.push(SubagentViewRow {
        session_id: "sub-sess-1".to_string(),
        description: "Ada".to_string(),
        status: SubagentRunStatus::Running,
        started_at_ms: 0,
        finished_at_ms: None,
        error: None,
        model: None,
    });

    for (status, expected, expected_bg) in [
        (SubagentRunStatus::Running, "运行中", theme::SUB_PILL_BG),
        (SubagentRunStatus::WaitingApproval, "待审批", theme::SUB_PILL_WARN_BG),
        (SubagentRunStatus::Failed, "失败", theme::SUB_PILL_DANGER_BG),
        (SubagentRunStatus::Completed, "已完成", theme::SURFACE_SEL),
    ] {
        state.subagent_runs[0].status = status;
        let line = status_bar::status_line(&state, 120);
        let pill_span = line
            .spans
            .iter()
            .find(|span| span.content.contains("» 子智能体"))
            .expect("子会话状态栏必须渲染 `» 子智能体` 胶囊");
        assert_eq!(
            pill_span.style.bg,
            Some(expected_bg),
            "状态 {expected} 应使用对应的低饱和胶囊底色"
        );
        let rendered: String = line.spans.iter().map(|span| span.content.as_ref()).collect();
        assert!(
            rendered.contains(" » 子智能体  Ada（executor） 1/2")
                && rendered.contains(expected)
                && rendered.contains("Ctrl+↑ 返回主会话 · Ctrl+←/→ 切换"),
            "120 列应完整展示子会话胶囊、身份、状态({expected})与快捷键：{rendered}"
        );
        assert!(
            !rendered.contains("任务 0/3"),
            "子会话状态行不得混入主会话任务摘要：{rendered}"
        );
    }

    // 中等宽度（80 列）：先压缩权限与快捷键为紧凑档，仍保留子会话身份、状态、快捷键与模型。
    state.subagent_runs[0].status = SubagentRunStatus::Running;
    let mid = status_bar::status_line(&state, 80);
    let mid_text: String = mid.spans.iter().map(|span| span.content.as_ref()).collect();
    assert!(
        mid_text.contains("» 子智能体") && mid_text.contains("Ada（executor） 1/2")
            && mid_text.contains("运行中")
            && mid_text.contains("Ctrl+↑")
            && mid_text.contains("mock-model"),
        "80 列应渐进压缩快捷键并同时保留身份、状态与模型：{mid_text}"
    );
    assert!(str_width(&mid_text) <= 80);

    // 队友会话（不在 subagent_runs 中）流式期间显示「运行中」，空闲时不附加冗余状态词。
    state.subagent_runs.clear();
    state.is_streaming = true;
    let teammate_running: String = status_bar::status_line(&state, 120)
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert!(
        teammate_running.contains("运行中"),
        "队友会话流式期间应展示运行中状态：{teammate_running}"
    );
    state.is_streaming = false;
    let teammate_idle: String = status_bar::status_line(&state, 120)
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert!(
        teammate_idle.contains(" » 子智能体  Ada（executor） 1/2 · Ctrl+↑ 返回主会话"),
        "队友空闲态应展示身份与快捷键提醒：{teammate_idle}"
    );
}

/// 任务看板只展示状态符号与标题：内部 uuid 不得上屏，状态不用 `[x]` 方括号形态。
#[test]
fn task_board_hides_uuid_and_uses_status_marks() {
    let mut state = TuiState {
        mode: InteractionMode::TaskBoard,
        task_board_state: Some(TaskBoardState::new(vec![
        TuiTask {
            id: "task-0000-1111-2222".into(),
            subject: "已完成项".into(),
            status: TuiTaskStatus::Completed,
            owner: Some("worker-1".into()),
            blocked_by: vec![],
            write_scopes: vec![],
        },
        TuiTask {
            id: "task-2222-3333-4444".into(),
            subject: "进行中前置项".into(),
            status: TuiTaskStatus::InProgress,
            owner: Some("worker-1".into()),
            blocked_by: vec!["task-0000-1111-2222".into()],
            write_scopes: vec![],
        },
        TuiTask {
            id: "task-3333-4444-5555".into(),
            subject: "待办项".into(),
            status: TuiTaskStatus::Pending,
            owner: Some("worker-2".into()),
            blocked_by: vec!["task-0000-1111-2222".into(), "task-2222-3333-4444".into()],
            write_scopes: vec![],
        },
    ])),
        ..Default::default()
    };

    let buf = render_ui(&mut state, 100, 30);
    assert!(
        find_row(&buf, "task-").is_none(),
        "任务看板不得渲染内部 task_id/uuid"
    );
    assert!(
        find_row(&buf, GLYPH_CHECK).is_some(),
        "Completed 必须用 GLYPH_CHECK（含 VS15）标记"
    );
    assert!(find_row(&buf, "○").is_some(), "Pending 必须用 `○` 标记");
    assert!(
        find_row(&buf, &format!("[{GLYPH_CHECK}]")).is_none(),
        "状态标记不得保留 `[ ]` 方括号形态"
    );
    assert!(
        find_row(&buf, "worker-1").is_some(),
        "@owner 右列必须保留"
    );
    assert!(
        find_row(&buf, &format!("{GLYPH_BLOCKED}1")).is_some(),
        "blocked_by 计数后缀必须保留"
    );
    assert!(find_row(&buf, "已完成项").is_some(), "标题必须保留");
}


#[test]
fn tasks_tab_and_board_hide_resolved_or_completed_blockers() {
    let tasks = vec![
        TuiTask {
            id: "t1".into(),
            subject: "设计规范".into(),
            status: TuiTaskStatus::Completed,
            owner: Some("architect".into()),
            blocked_by: vec![],
            write_scopes: vec![],
        },
        TuiTask {
            id: "t2".into(),
            subject: "实现核心模块".into(),
            status: TuiTaskStatus::Completed,
            owner: Some("coder".into()),
            blocked_by: vec!["t1".into()],
            write_scopes: vec![],
        },
        TuiTask {
            id: "t3".into(),
            subject: "已解锁待审".into(),
            status: TuiTaskStatus::Pending,
            owner: None,
            blocked_by: vec!["t2".into()],
            write_scopes: vec![],
        },
        TuiTask {
            id: "t4".into(),
            subject: "仍被阻塞的发布".into(),
            status: TuiTaskStatus::Pending,
            owner: None,
            blocked_by: vec!["t2".into(), "t3".into()],
            write_scopes: vec![],
        },
    ];

    // 1. Ctrl+T 抽屉 Tasks 页签
    let state = TuiState {
        task_board_state: Some(TaskBoardState::new(tasks.clone())),
        task_center: Some(TaskCenterState::open_tab(TaskCenterTab::Tasks)),
        ..Default::default()
    };
    let lines = task_center::content_lines(&state);
    let t2_line = &lines.iter().find(|(l, _)| l.contains("实现核心模块")).expect("t2").0;
    let t3_line = &lines.iter().find(|(l, _)| l.contains("已解锁待审")).expect("t3").0;
    let t4_line = &lines.iter().find(|(l, _)| l.contains("仍被阻塞的发布")).expect("t4").0;
    assert!(!t2_line.contains(GLYPH_BLOCKED), "已完成任务不得再显示阻塞计数: {t2_line}");
    assert!(!t3_line.contains(GLYPH_BLOCKED), "前置依赖已全部完成时不得再显示阻塞计数: {t3_line}");
    assert!(
        t4_line.contains(&format!("{GLYPH_BLOCKED}1")),
        "只应统计尚未完成的阻塞依赖数: {t4_line}"
    );

    // 2. 独立 TaskBoard 面板同口径
    let mut board_state = TuiState {
        mode: InteractionMode::TaskBoard,
        task_board_state: Some(TaskBoardState::new(tasks)),
        ..Default::default()
    };
    let buf = render_ui(&mut board_state, 100, 30);
    let y_t2 = find_row(&buf, "实现核心模块").expect("board t2");
    let y_t3 = find_row(&buf, "已解锁待审").expect("board t3");
    let y_t4 = find_row(&buf, "仍被阻塞的发布").expect("board t4");
    assert_eq!(
        find_row(&buf, &format!("{GLYPH_BLOCKED}1")),
        Some(y_t4),
        "TaskBoard 仅未解阻塞任务行应显示阻塞计数"
    );
    let row_has_blocker =
        |y: u16| -> bool { (0..buf.area.width).any(|x| buf[(x, y)].symbol().starts_with(GLYPH_BLOCKED)) };
    assert!(!row_has_blocker(y_t2), "TaskBoard 已完成任务不得显示阻塞计数");
    assert!(!row_has_blocker(y_t3), "TaskBoard 已解锁任务不得显示阻塞计数");
    assert!(row_has_blocker(y_t4), "TaskBoard 仍被阻塞任务必须显示阻塞计数");
}

#[test]
fn sub_session_status_bar_preserves_middle_notice_and_queue_before_dropping() {
    use pony_agent_core::agent::orchestration::SubagentRunStatus;

    let mut state = TuiState {
        session_id: "sub-sess-notice".to_string(),
        model: "gemini-3.8-flash".to_string(),
        permission_mode: PermissionMode::WorkspaceWrite,
        sub_session: Some(context(Some((1, 2)))),
        ..Default::default()
    };
    state.subagent_runs.push(SubagentViewRow {
        session_id: "sub-sess-notice".to_string(),
        description: "Ada".to_string(),
        status: SubagentRunStatus::Running,
        started_at_ms: 0,
        finished_at_ms: None,
        error: None,
        model: None,
    });
    state.set_status_notice("只有一个子智能体会话，无法切换");

    let line = status_bar::status_line(&state, 120);
    let rendered: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
    assert!(
        rendered.contains("只有一个子智能体会话，无法切换"),
        "120 列下中槽瞬时提示必须保留（先压缩静态快捷键而非吞掉提示）：{rendered}"
    );
    assert!(
        rendered.contains("» 子智能体") && rendered.contains("运行中"),
        "保留中槽提示的同时仍应保留子会话胶囊与实时状态：{rendered}"
    );
    assert!(str_width(&rendered) <= 120);

    // 排队计数在子会话流式期也必须可见
    state.status_notice = None;
    state.is_streaming = true;
    state.queued_user_messages.push("next".to_string());
    let q_line = status_bar::status_line(&state, 120);
    let q_text: String = q_line.spans.iter().map(|s| s.content.as_ref()).collect();
    assert!(
        q_text.contains("排队 1 条") && q_text.contains("» 子智能体"),
        "子会话 120 列下排队计数必须可见：{q_text}"
    );
    assert!(str_width(&q_text) <= 120);
}

#[test]
fn sub_session_long_name_preserves_status_tag_and_return_shortcut() {
    use pony_agent_core::agent::orchestration::SubagentRunStatus;

    let mut state = TuiState {
        session_id: "sub-sess-long".to_string(),
        model: "claude-sonnet-4".to_string(),
        permission_mode: PermissionMode::WorkspaceWrite,
        sub_session: Some(SubSessionContext {
        target: "sub-1".to_string(),
        name: "分析 crates/pony-tui 状态条宽度预算与窄屏溢出问题 · Ctrl+fake".to_string(),
        role: "subagent".to_string(),
        position: Some((1, 2)),
        showing_placeholder: false,
        }),
        ..Default::default()
    };
    state.subagent_runs.push(SubagentViewRow {
        session_id: "sub-sess-long".to_string(),
        description: "long".to_string(),
        status: SubagentRunStatus::WaitingApproval,
        started_at_ms: 0,
        finished_at_ms: None,
        error: None,
        model: None,
    });

    for width in [80usize, 100, 120] {
        let line = status_bar::status_line(&state, width);
        let rendered: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(
            rendered.contains("» 子智能体")
                && rendered.contains("待审批")
                && rendered.contains("Ctrl+↑"),
            "width={width} 超长名称应仅截断名称段，必须保留胶囊、待审批状态与 Ctrl+↑：{rendered}"
        );
        assert!(str_width(&rendered) <= width);
    }
}

#[test]
fn sub_session_narrow_pill_never_shears_bg_and_handles_followup_and_teammate_status() {
    use pony_agent_core::agent::orchestration::SubagentRunStatus;

    // 1. 20..34 列窄屏：胶囊不被劈成有底色+无底色省略号，总宽严格不超限
    let mut state = TuiState {
        model: "claude-sonnet-4".to_string(),
        permission_mode: PermissionMode::WorkspaceWrite,
        sub_session: Some(context(Some((1, 2)))),
        ..Default::default()
    };
    for width in 20usize..=34 {
        let line = status_bar::status_line(&state, width);
        let rendered: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(str_width(&rendered) <= width, "width={width} 超宽：{rendered}");
        // 若渲染了胶囊，则必须保持完整 ` » 子智能体 `（不得把右缘劈裂成无底色 `…`）
        if rendered.contains("»") {
            assert!(
                rendered.contains(" » 子智能体 "),
                "width={width} 胶囊必须完整不被劈裂：{rendered:?}"
            );
        }
    }

    // 2. 已完成/失败子智能体收到追问流式输出时，优先显示「运行中」而非陈旧终态
    state.session_id = "sub-followup".to_string();
    state.subagent_runs.push(SubagentViewRow {
        session_id: "sub-followup".to_string(),
        description: "Ada".to_string(),
        status: SubagentRunStatus::Completed,
        started_at_ms: 0,
        finished_at_ms: Some(10),
        error: None,
        model: None,
    });
    state.is_streaming = true;
    let followup: String = status_bar::status_line(&state, 120)
        .spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect();
    assert!(
        followup.contains("运行中") && !followup.contains("已完成"),
        "已完成子智能体追问流式期间应显示运行中：{followup}"
    );

    // 3. 队友关闭抽屉后，通过 task_glance 同步的失败/中断/运行/未知态及 target 校验
    state.subagent_runs.clear();
    state.is_streaming = false;
    state.turn_in_flight = false;
    let target = state.sub_session.as_ref().unwrap().target.clone();

    // target 不匹配时不得误读陈旧队友快照
    state.task_glance.active_teammate_target = Some("other-teammate".to_string());
    state.task_glance.active_teammate_status = Some("failed".to_string());
    let mismatch_text: String = status_bar::status_line(&state, 120)
        .spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect();
    assert!(
        !mismatch_text.contains("失败"),
        "target 不匹配时不得复用旧队友失败状态：{mismatch_text}"
    );

    // target 匹配时准确反映 failed / interrupted / driving / unknown
    state.task_glance.active_teammate_target = Some(target);
    let failed_tm = status_bar::status_line(&state, 120);
    let failed_text: String = failed_tm.spans.iter().map(|s| s.content.as_ref()).collect();
    let failed_pill = failed_tm
        .spans
        .iter()
        .find(|s| s.content.contains("» 子智能体"))
        .expect("应含胶囊");
    assert!(failed_text.contains("失败"), "失败队友应显示失败标签：{failed_text}");
    assert_eq!(failed_pill.style.bg, Some(theme::SUB_PILL_DANGER_BG));

    state.task_glance.active_teammate_status = Some("interrupted".to_string());
    let interrupted_tm = status_bar::status_line(&state, 120);
    let interrupted_text: String = interrupted_tm.spans.iter().map(|s| s.content.as_ref()).collect();
    let interrupted_pill = interrupted_tm
        .spans
        .iter()
        .find(|s| s.content.contains("» 子智能体"))
        .expect("应含胶囊");
    assert!(
        interrupted_text.contains("已中断"),
        "中断队友应显示已中断标签：{interrupted_text}"
    );
    assert_eq!(interrupted_pill.style.bg, Some(theme::SUB_PILL_WARN_BG));

    state.task_glance.active_teammate_status = Some("idle".to_string());
    state.task_glance.active_teammate_driving = true;
    let driving_text: String = status_bar::status_line(&state, 120)
        .spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect();
    assert!(driving_text.contains("运行中"), "后台 driving 队友应显示运行中：{driving_text}");

    state.task_glance.active_teammate_status = Some("mystery_state".to_string());
    state.task_glance.active_teammate_driving = false;
    let unknown_tm = status_bar::status_line(&state, 120);
    let unknown_text: String = unknown_tm.spans.iter().map(|s| s.content.as_ref()).collect();
    let unknown_pill = unknown_tm
        .spans
        .iter()
        .find(|s| s.content.contains("» 子智能体"))
        .expect("应含胶囊");
    assert!(
        !unknown_text.contains("失败")
            && !unknown_text.contains("已中断")
            && !unknown_text.contains("运行中"),
        "未知队友状态应安全降级为无状态标签：{unknown_text}"
    );
    assert_eq!(unknown_pill.style.bg, Some(theme::SUB_PILL_BG));

    // 4. sub_session_detail_text 去重与空字段安全边界
    let dedup_ctx = SubSessionContext {
        target: "sub-dedup".to_string(),
        name: "子智能体".to_string(),
        role: "subagent".to_string(),
        position: Some((1, 2)),
        showing_placeholder: false,
    };
    assert_eq!(sub_session_detail_text(&dedup_ctx), "（subagent） 1/2");
    let empty_ctx = SubSessionContext {
        target: "sub-empty".to_string(),
        name: String::new(),
        role: String::new(),
        position: None,
        showing_placeholder: false,
    };
    assert_eq!(sub_session_detail_text(&empty_ctx), "（）");
}
