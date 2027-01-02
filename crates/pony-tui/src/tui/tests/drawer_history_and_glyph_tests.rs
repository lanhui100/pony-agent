//! Ctrl+T 任务抽屉的两个缺陷回归（契约真值 `.dev-team/contract-drawer-fix.md`）。
//!
//! 缺陷 1：完成态勾选 `✓`(U+2713) 在部分终端回落成彩色 emoji 字体，无视 ANSI 灰色；
//! `⏸`(U+23F8) / `⛔`(U+26D4) 更是 `Emoji_Presentation=Yes`，必然彩色。契约要求
//! 统一走 `text::GLYPH_CHECK`（`✓` + VS15 U+FE0E）、`GLYPH_PAUSED`(`‖`)、`GLYPH_CROSS`(`✘`)，
//! 且宽度必须把变体选择符算 0 宽（否则与 ratatui 的 unicode-width 差 1 列，折行逐行错位）。
//!
//! 缺陷 2：历史会话加载后 Agents / Tasks / Jobs 三页签空——这三块数据全在进程内内存表。
//! 契约要求从已持久化的会话 trace（`turn_trace_history[].tool_activities` 的
//! `arguments_text` / `result_text`）重建只读历史快照，且不被 500ms 常驻刷新刷回空。
//!
//! 分节：A 字形与宽度（A1~A4）、B 历史会话回填（B5~B8）、C 对抗破坏注入（C9~C10）。

use super::*;
use pony_agent_core::agent::session::TurnTraceRecord;
use pony_agent_core::agent::telemetry::TurnToolActivity;

// -----------------------------------------------------------------------------
// 夹具：真实落库形状的 trace / activity
// -----------------------------------------------------------------------------

/// 构造一条工具活动。`arguments` / `result` 直接给**落库原文**（字符串化 JSON），
/// 因此坏数据用例可以原样喂非法文本，不需要绕道。
fn activity(
    name: &str,
    status: &str,
    arguments: Option<&str>,
    result: Option<&str>,
) -> TurnToolActivity {
    TurnToolActivity {
        id: format!("act-{name}-{status}"),
        name: name.to_string(),
        canonical_tool_name: None,
        display_name_zh: None,
        status: status.to_string(),
        description: String::new(),
        arguments_text: arguments.map(str::to_string),
        result_text: result.map(str::to_string),
        duration_seconds: None,
        parent_activity_id: None,
        artifacts: None,
        error: None,
        capability_invocation: None,
    }
}

/// 构造一条只带 `tool_activities` 的 turn trace。
fn trace(turn_id: &str, activities: Vec<TurnToolActivity>) -> TurnTraceRecord {
    TurnTraceRecord {
        turn_id: turn_id.to_string(),
        phase: "completed".to_string(),
        tool_activities: activities,
        ..TurnTraceRecord::default()
    }
}

/// 每条用例唯一的会话 id：抽屉历史兜底与 live 源都按会话过滤，
/// 固定字符串会在并行用例之间串话。
fn unique_session(label: &str) -> String {
    format!("{label}-{}", uuid::Uuid::new_v4())
}

/// 契约 2.1 全量样例：覆盖 6 类工具 + `planned` + 未知工具名。
///
/// JSON 形状逐字取自真实工具返回值（`todo_write` 整表、`team_task_*` 的
/// `{ok,tool,result}` 包装、`subagent` 的 `{subagent_id,status,output}`、
/// `acp_delegate` 的 `{ok,tool,agent,sessionId}`、`job_start` 的 `{job_id,pid,status}`）。
fn full_history_traces() -> Vec<TurnTraceRecord> {
    vec![
        trace(
            "turn-1",
            vec![
                activity(
                    "TodoWrite",
                    "done",
                    Some(
                        r#"{"todos":[{"content":"读契约","status":"completed"},{"content":"写测试","status":"in_progress"},{"content":"跑门禁","status":"pending"}]}"#,
                    ),
                    Some(r#"{"ok":true,"tool":"todo_write","result":{"count":3}}"#),
                ),
                activity(
                    "team_task_create",
                    "done",
                    Some(r#"{"subject":"E. 补验收测试","description":"建任务"}"#),
                    Some(
                        r#"{"ok":true,"tool":"team_task_create","result":{"task_id":"task-e","subject":"E. 补验收测试","description":"建任务","status":"pending","owner":null,"revision":1,"blocked_by":[],"write_scopes":["crates/x/tests/"],"created_at_ms":1797047655143}}"#,
                    ),
                ),
                // planned：只是计划、没有执行 ⇒ 不得产生条目。
                activity(
                    "team_task_create",
                    "planned",
                    Some(r#"{"subject":"不该出现"}"#),
                    None,
                ),
                // 未知工具名 ⇒ 静默忽略。
                activity(
                    "totally_unknown_tool",
                    "done",
                    Some("{}"),
                    Some(r#"{"ok":true}"#),
                ),
            ],
        ),
        trace(
            "turn-2",
            vec![
                activity(
                    "team_task_update",
                    "done",
                    Some(
                        r#"{"task_id":"task-e","expected_revision":1,"action":"claim","owner":"test-agent"}"#,
                    ),
                    Some(
                        r#"{"ok":true,"tool":"team_task_update","result":{"task_id":"task-e","subject":"E. 补验收测试","description":"建任务","status":"in_progress","owner":"test-agent","revision":2,"blocked_by":[],"write_scopes":["crates/x/tests/"],"created_at_ms":1797047655143}}"#,
                    ),
                ),
                activity(
                    "subagent",
                    "done",
                    Some(r#"{"description":"重派 Lane A 窄范围后端审核","prompt":"x"}"#),
                    Some(
                        r#"{"ok":true,"tool":"subagent","result":{"subagent_id":"subagent-ok","status":"completed","output":"done"}}"#,
                    ),
                ),
                // 子代理失败面：`{ok:false, error:{message}}`，没有 result 对象。
                activity(
                    "subagent",
                    "error",
                    Some(r#"{"description":"失败的子代理","prompt":"y"}"#),
                    Some(
                        r#"{"ok":false,"tool":"subagent","error":{"code":"subagent_failed","message":"子代理超时"}}"#,
                    ),
                ),
                activity(
                    "acp_delegate",
                    "done",
                    Some(
                        r#"{"agent":"antigravity","cwd":"/tmp/work","description":"外部 agent 审核 PR","prompt":"z"}"#,
                    ),
                    Some(
                        r#"{"ok":true,"tool":"acp_delegate","agent":"antigravity","sessionId":"acp-session-1","stopReason":"end_turn"}"#,
                    ),
                ),
                activity(
                    "JobStart",
                    "done",
                    Some(
                        r#"{"command":"npm","args":["run","cli:build"],"description":"后台执行 release 构建"}"#,
                    ),
                    Some(
                        r#"{"ok":true,"tool":"job_start","result":{"job_id":"job-1","pid":42,"status":"running"}}"#,
                    ),
                ),
            ],
        ),
    ]
}

// -----------------------------------------------------------------------------
// A 字形与宽度
// -----------------------------------------------------------------------------

/// 契约 1.1 列出的「必须消失」的彩色 emoji 表现码位（`Emoji_Presentation=Yes` 或
/// 彩色 emoji 字体优先候选）。它们一旦出现在面板渲染路径，就必然无视 ANSI 前景色。
const FORBIDDEN_EMOJI_GLYPHS: [char; 4] = ['\u{2714}', '\u{26D4}', '\u{23F8}', '\u{2705}'];

/// 断言一段渲染文本里没有裸 `✓`（每个 `✓` 后面必须紧跟 VS15 U+FE0E），
/// 且不含任何彩色 emoji 表现码位。
fn assert_text_presentation_only(text: &str, context: &str) {
    for forbidden in FORBIDDEN_EMOJI_GLYPHS {
        assert!(
            !text.contains(forbidden),
            "{context} 出现了必然彩色的 emoji 表现码位 U+{:04X}：{text:?}",
            forbidden as u32
        );
    }
    let chars: Vec<char> = text.chars().collect();
    for (index, ch) in chars.iter().enumerate() {
        if *ch != '\u{2713}' {
            continue;
        }
        assert_eq!(
            chars.get(index + 1),
            Some(&'\u{fe0e}'),
            "{context} 里的 `✓` 缺 VS15（U+FE0E），终端会回落彩色字形：{text:?}"
        );
    }
}

/// 契约 1.1 + 1.2：唯一完成标记常量带 VS15，且变体选择符与 ZWJ 必须 0 宽。
#[test]
fn a1_check_glyph_carries_vs15_and_width_is_one() {
    // Arrange + Act
    let glyph = crate::tui::text::GLYPH_CHECK;

    // Assert：`✓` + VS15 ⇒ 显示宽度恰好 1 列（VS15 不得再算 1 列）。
    assert_eq!(
        glyph.chars().count(),
        2,
        "GLYPH_CHECK 必须是 `✓` + VS15：{glyph:?}"
    );
    assert_eq!(glyph.chars().next(), Some('\u{2713}'));
    assert_eq!(glyph.chars().nth(1), Some('\u{fe0e}'));
    assert_eq!(
        crate::tui::text::str_width(glyph),
        1,
        "GLYPH_CHECK 的显示宽度必须是 1 列（VS15 零宽）"
    );
    assert_eq!(
        crate::tui::text::char_width('\u{fe0e}'),
        0,
        "VS15（U+FE0E）必须判 0 宽，否则与 ratatui 的 unicode-width 差 1 列"
    );
    // 同族：整个变体选择符区段与 ZWJ 都必须 0 宽。
    for cp in ['\u{fe00}', '\u{fe0e}', '\u{fe0f}', '\u{200d}'] {
        assert_eq!(
            crate::tui::text::char_width(cp),
            0,
            "U+{:04X} 必须判 0 宽",
            cp as u32
        );
    }

    // 契约 1.1 的替代字形：暂停/否定态必须换成纯文本单宽码位，且否定态全 TUI 唯一。
    assert_eq!(crate::tui::text::GLYPH_PAUSED, "‖");
    assert_eq!(crate::tui::text::GLYPH_CROSS, "✘");
    assert_eq!(crate::tui::text::GLYPH_BLOCKED, crate::tui::text::GLYPH_CROSS);
    assert_text_presentation_only(crate::tui::text::GLYPH_PAUSED, "GLYPH_PAUSED");
    assert_text_presentation_only(crate::tui::text::GLYPH_CROSS, "GLYPH_CROSS");
    // 交叉断言：消息区的失败字形必须与抽屉共用同一个常量，否则两处会再次漂移成两种叉。
    assert_eq!(
        crate::tui::render_text::GLYPH_FAIL,
        crate::tui::text::GLYPH_CROSS,
        "消息区失败字形必须与抽屉共用同一个常量"
    );
}

/// 构造「完成态」抽屉状态：四个页签各自的完成数据都填满。
fn completed_drawer_state(tab: task_center::TaskCenterTab) -> TuiState {
    let mut state = TuiState {
        session_id: "contract-drawer-glyph".to_string(),
        task_center: Some(task_center::TaskCenterState::open_tab(tab)),
        ..Default::default()
    };
    match tab {
        task_center::TaskCenterTab::Goal => state.set_goal(TuiGoal {
            id: "goal-glyph".to_string(),
            objective: "把勾选字形修成纯文本".to_string(),
            phase: GoalPhase::Completed,
            activation: GoalActivation::Armed,
            round_count: 1,
            max_rounds: Some(3),
            revision: 1,
        }),
        task_center::TaskCenterTab::Tasks => {
            state.todos_state = Some(vec![TuiTask {
                id: "todo-glyph".to_string(),
                subject: "已完成待办".to_string(),
                status: TuiTaskStatus::Completed,
                owner: None,
                blocked_by: Vec::new(),
                write_scopes: Vec::new(),
            }]);
            state.update_task_board(vec![TuiTask {
                id: "team-glyph".to_string(),
                subject: "已完成团队任务".to_string(),
                status: TuiTaskStatus::Completed,
                owner: Some("lead".to_string()),
                blocked_by: Vec::new(),
                write_scopes: Vec::new(),
            }]);
        }
        task_center::TaskCenterTab::Agents => {
            state.subagent_runs = vec![SubagentViewRow {
                session_id: "subagent-glyph".to_string(),
                description: "已完成的子智能体".to_string(),
                status: pony_agent_core::agent::orchestration::SubagentRunStatus::Completed,
                started_at_ms: 0,
                finished_at_ms: None,
                error: None,
                model: None,
            }];
            state.agent_roster_state = Some(AgentRosterState::new(vec![AgentRosterEntry {
                target: "executor-glyph".to_string(),
                name: "executor-glyph".to_string(),
                role: "executor".to_string(),
                status: "completed".to_string(),
                pending_inbox: 0,
                driving: false,
                session_id: Some("teammate-session-glyph".to_string()),
                model: None,
                started_at_ms: None,
                finished_at_ms: None,
                last_error: None,
            }]));
        }
        task_center::TaskCenterTab::Jobs => {
            state.jobs_state = Some(jobs_panel::JobsViewState {
                jobs: vec![jobs_panel::JobViewRow {
                    id: "job-glyph".to_string(),
                    command: "cargo test".to_string(),
                    description: Some("跑单测".to_string()),
                    status: jobs_panel::JobStatus::Completed,
                    started_at: 0,
                    ended_at: None,
                }],
            });
        }
    }
    state
}

/// 契约 1.1：四个页签的完成态行里，勾选必须带 VS15 且配色恒灰
/// （Agents 页签允许 `theme::INK_SOFT`，其余必须 `theme::CHECK`）。
#[test]
fn a2_all_tabs_completed_rows_use_text_presentation_check_only() {
    for tab in task_center::TaskCenterTab::ALL {
        // Arrange
        let state = completed_drawer_state(tab);
        // Act
        let rows = task_center::rows(&state);

        // Assert：页签确实渲染出了内容（防空转断言）。
        assert!(!rows.is_empty(), "{tab:?} 页签必须至少有一行");

        let mut saw_check = false;
        for row in &rows {
            for span in row {
                let text = span.content.as_ref();
                assert_text_presentation_only(text, &format!("{tab:?} 页签 span"));

                if !text.contains('\u{2713}') {
                    continue;
                }
                saw_check = true;
                let fg = span.style.fg;
                let allowed: &[ratatui::style::Color] = if tab == task_center::TaskCenterTab::Agents
                {
                    &[theme::CHECK, theme::INK_SOFT]
                } else {
                    &[theme::CHECK]
                };
                assert!(
                    fg.is_some_and(|color| allowed.contains(&color)),
                    "{tab:?} 页签的勾选必须恒灰（允许 {allowed:?}），实际 fg={fg:?}：{text:?}"
                );
                assert!(
                    text.contains('\u{fe0e}'),
                    "{tab:?} 页签的勾选 span 必须含 VS15：{text:?}"
                );
            }
        }
        assert!(
            saw_check,
            "{tab:?} 页签的完成态数据必须渲染出勾选，否则本用例无鉴别力"
        );
    }
}

/// 契约 1.1：状态条 / Jobs 面板 / 作业详情顶栏同样不得出现裸 `✓` 或彩色 emoji 码位。
#[test]
fn a3_status_bar_jobs_panel_and_job_detail_have_no_bare_check() {
    // Arrange：任务摘要段要出现勾选 ⇒ done < total；Jobs 面板要出现完成态行。
    let mut state = TuiState {
        session_id: "contract-drawer-status".to_string(),
        ..Default::default()
    };
    state.task_glance.todos_done = 1;
    state.task_glance.todos_total = 3;
    state.jobs_state = Some(jobs_panel::JobsViewState {
        jobs: vec![jobs_panel::JobViewRow {
            id: "job-status".to_string(),
            command: "cargo test".to_string(),
            description: Some("跑单测".to_string()),
            status: jobs_panel::JobStatus::Completed,
            started_at: 0,
            ended_at: None,
        }],
    });

    // Act + Assert：状态条整行。
    let status = status_bar::status_line(&state, 120);
    let status_text: String = status
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert!(
        status_text.contains('\u{2713}'),
        "状态条任务摘要段必须渲染勾选（否则本用例无鉴别力）：{status_text:?}"
    );
    assert_text_presentation_only(&status_text, "状态条");

    // Act + Assert：Jobs 面板结构化行。
    let job_rows = jobs_panel::styled_lines(&state, None);
    let job_text: String = job_rows
        .iter()
        .flat_map(|row| row.iter())
        .map(|span| span.content.as_ref())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        job_text.contains('\u{2713}'),
        "Jobs 面板的完成态行必须渲染勾选（否则本用例无鉴别力）：{job_text:?}"
    );
    assert_text_presentation_only(&job_text, "Jobs 面板");

    // Act + Assert：作业详情顶栏（`detail_render_lines` 的首行 meta）。
    state.job_detail = Some(jobs_panel::JobDetailState::new(
        "job-detail".to_string(),
        "cargo test".to_string(),
        Some("跑单测".to_string()),
        jobs_panel::JobStatus::Completed,
        0,
        Some(0),
        0,
    ));
    let detail_text = jobs_panel::detail_render_lines(&state).join("\n");
    assert!(
        detail_text.contains('\u{2713}'),
        "作业详情顶栏必须渲染完成标记（否则本用例无鉴别力）：{detail_text:?}"
    );
    assert_text_presentation_only(&detail_text, "作业详情顶栏");
}

/// 契约 1.2：折行回归——12 条带勾选的已完成任务在 40 列宽度下渲染，
/// 每一渲染行宽度 ≤ 40，且 `Line::width()`（ratatui/unicode-width）与 `str_width` 逐行一致。
///
/// 二者不一致正是「VS15 被多算一列」的直接症状：本仓宽度会把每行算多 12 列，
/// 折行位置与右对齐随之整体错位。
#[test]
fn a4_wrapped_lines_fit_width_and_agree_with_ratatui_width() {
    // Arrange：12 条完成态任务，标题长度足以触发折行。
    let state = TuiState {
        session_id: "contract-drawer-wrap".to_string(),
        task_center: Some(task_center::TaskCenterState::open_tab(
        task_center::TaskCenterTab::Tasks,
    )),
        todos_state: Some(
        (0..12)
            .map(|index| TuiTask {
                id: format!("wrap-{index}"),
                subject: format!("已完成的长标题待办第{index}项用于触发折行校验"),
                status: TuiTaskStatus::Completed,
                owner: None,
                blocked_by: Vec::new(),
                write_scopes: Vec::new(),
            })
            .collect(),
    ),
        ..Default::default()
    };

    // Act
    let lines = task_center::build_lines(&state, 40);

    // Assert
    assert!(!lines.is_empty(), "折行结果不得为空");
    assert!(
        lines.len() > 12,
        "12 条长标题在 40 列下必然折行（当前 {} 行）",
        lines.len()
    );
    for (index, line) in lines.iter().enumerate() {
        let text: String = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        let our_width = crate::tui::text::str_width(&text);
        assert!(
            our_width <= 40,
            "第 {index} 行宽度 {our_width} 超过 40 列：{text:?}"
        );
        assert_eq!(
            line.width(),
            our_width,
            "第 {index} 行 ratatui 宽度与本仓 str_width 不一致（VS15 宽度口径漂移）：{text:?}"
        );
    }
}

// -----------------------------------------------------------------------------
// B 历史会话回填
// -----------------------------------------------------------------------------

/// 契约 2.1：`from_traces` 必须按工具语义重建五类视图，且 `planned` 与未知工具不产条目。
#[test]
fn b5_from_traces_rebuilds_all_five_view_kinds() {
    // Arrange
    let traces = full_history_traces();

    // Act
    let snapshot = crate::tui::session_history::from_traces(&traces);

    // Assert：todos 是最后一次 `todo_write` 的整表（3 条，顺序与状态原样）。
    assert_eq!(
        snapshot.todos.len(),
        3,
        "todos 必须是最后一次整表：{snapshot:?}"
    );
    assert_eq!(snapshot.todos[0].subject, "读契约");
    assert_eq!(snapshot.todos[0].status, TuiTaskStatus::Completed);
    assert_eq!(snapshot.todos[1].status, TuiTaskStatus::InProgress);
    assert_eq!(snapshot.todos[2].status, TuiTaskStatus::Pending);

    // Assert：team_tasks 按 task_id upsert —— create + update 只留一条，且状态/owner 是后写的。
    assert_eq!(
        snapshot.team_tasks.len(),
        1,
        "同一 task_id 必须 upsert 去重：{snapshot:?}"
    );
    let team = &snapshot.team_tasks[0];
    assert_eq!(team.id, "task-e");
    assert_eq!(team.subject, "E. 补验收测试");
    assert_eq!(team.status, TuiTaskStatus::InProgress);
    assert_eq!(team.owner.as_deref(), Some("test-agent"));
    assert_eq!(team.write_scopes, vec!["crates/x/tests/".to_string()]);

    // Assert：subagents 两条（成功 + 失败），状态分别是 completed / failed。
    assert_eq!(
        snapshot.subagents.len(),
        2,
        "成功与失败各一条子代理：{snapshot:?}"
    );
    let ok = snapshot
        .subagents
        .iter()
        .find(|row| row.session_id == "subagent-ok")
        .expect("必须回填成功的子代理行");
    assert_eq!(
        ok.status,
        pony_agent_core::agent::orchestration::SubagentRunStatus::Completed
    );
    assert_eq!(ok.description, "重派 Lane A 窄范围后端审核");
    assert_eq!(ok.started_at_ms, 0, "历史无起始时刻，必须为 0 而不是编造");
    assert!(ok.error.is_none(), "成功行不得带错误：{ok:?}");

    // Assert：jobs 含 job_start 的 job_id 与描述；状态恒 Completed（进程已结束）。
    assert_eq!(
        snapshot.jobs.len(),
        1,
        "job_start 必须回填一条：{snapshot:?}"
    );
    let job = &snapshot.jobs[0];
    assert_eq!(job.id, "job-1");
    assert_eq!(job.description.as_deref(), Some("后台执行 release 构建"));
    assert_eq!(job.command, "npm run cli:build");
    assert_eq!(
        job.status,
        jobs_panel::JobStatus::Completed,
        "历史作业进程必然已结束，绝不能是 Running"
    );

    // Assert：acp 含 agent_id 与 ACP 会话 id。
    assert_eq!(
        snapshot.acp.len(),
        1,
        "acp_delegate 必须回填一条：{snapshot:?}"
    );
    assert_eq!(snapshot.acp[0].agent_id, "antigravity");
    assert_eq!(snapshot.acp[0].acp_session_id, "acp-session-1");
    assert_eq!(snapshot.acp[0].cwd, "/tmp/work");
    assert_eq!(
        snapshot.acp[0].description.as_deref(),
        Some("外部 agent 审核 PR")
    );

    // Assert：`planned` 的「不该出现」与未知工具名都不得产生任何条目。
    let all_text = format!("{snapshot:?}");
    assert!(
        !all_text.contains("不该出现"),
        "`status=planned` 的 activity 不得产生条目：{all_text}"
    );
    assert!(
        !all_text.contains("totally_unknown_tool"),
        "未知工具名不得产生条目：{all_text}"
    );
    assert!(!snapshot.is_empty());
}

/// 把历史快照装进抽屉，并清空全部 live 字段——模拟「进程重启 / pony resume 之后」。
fn history_only_state(tab: task_center::TaskCenterTab) -> TuiState {
    let mut state = TuiState {
        session_id: unique_session("contract-drawer-history"),
        task_center: Some(task_center::TaskCenterState::open_tab(tab)),
        history_snapshot: Some(crate::tui::session_history::from_traces(
        &full_history_traces(),
    )),
        ..Default::default()
    };
    // live 源全部清空：内存表在重启后必然为空。
    state.todos_state = None;
    state.task_board_state = None;
    state.agent_roster_state = None;
    state.subagent_runs = Vec::new();
    state.acp_delegates = Vec::new();
    state.jobs_state = None;
    state
}

/// 契约 1.3：`clean_tool_name_display` 必须把 VS15 一并剥掉，不得残留零宽变体选择符。
///
/// 为什么这条有鉴别力：历史工具名若以 `✓` + VS15 开头，只剥 `✓` 会在串首留下零宽字符，
/// 后续宽度计算与去重比较都会悄悄跑偏（宽度算 0 却仍参与字符串相等比较）。
#[test]
fn a5_clean_tool_name_display_strips_vs15() {
    let check = crate::tui::text::GLYPH_CHECK;

    // 五种历史形态：带 VS15 的勾选前缀 / 裸勾选 / `✔` 前缀 / 圆点前缀 / 带 `·` 后缀。
    // 只覆盖契约 1.3 的真实形态（单个前缀符号 + 工具名），不构造叠加双勾选的非契约输入。
    for raw in [
        format!("{check}Run"),
        format!("{check} Run · 细节"),
        "✓Run".to_string(),
        format!("✔{check}Run"),
        format!("●{check}Run"),
    ] {
        let cleaned = crate::tui::text::clean_tool_name_display(&raw);
        assert!(
            !cleaned.contains('\u{fe0e}'),
            "清洗结果不得含 VS15（零宽变体选择符）：raw={raw:?} cleaned={cleaned:?}"
        );
        assert!(
            !cleaned.starts_with(['✓', '✔', '●']),
            "清洗结果不得残留勾选/圆点前缀：raw={raw:?} cleaned={cleaned:?}"
        );
        assert_eq!(
            crate::tui::text::str_width(&cleaned),
            cleaned.chars().count(),
            "清洗结果不得含零宽字符（否则宽度与字符数不一致）：raw={raw:?}"
        );
    }
    // 契约主形态：`✓` + VS15 前缀必须剥得干干净净。
    assert_eq!(
        crate::tui::text::clean_tool_name_display(&format!("{check}Run")),
        "Run",
        "带 VS15 的勾选前缀必须整段剥掉"
    );
}

/// 契约 2.3：live 全空且快照非空时，Tasks / Agents / Jobs 三页签必须渲染历史条目。
#[test]
fn b6_history_snapshot_backfills_tasks_agents_and_jobs_tabs() {
    // --- Tasks 页签：历史 todo 与历史团队任务正文都要可见。
    let tasks_state = history_only_state(task_center::TaskCenterTab::Tasks);
    let tasks_text = task_center::content_lines(&tasks_state)
        .into_iter()
        .map(|(text, _)| text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        tasks_text.contains("读契约"),
        "Tasks 页签必须显示历史 todo 正文：{tasks_text}"
    );
    assert!(
        tasks_text.contains("E. 补验收测试"),
        "Tasks 页签必须显示历史团队任务标题：{tasks_text}"
    );
    assert!(
        tasks_text.contains("本会话历史（只读）"),
        "Tasks 页签历史兜底必须有「本会话历史（只读）」标题：{tasks_text}"
    );

    // --- Agents 页签：历史子智能体 description 与 ACP 委派都要可见。
    let agents_state = history_only_state(task_center::TaskCenterTab::Agents);
    let agents_text = task_center::content_lines(&agents_state)
        .into_iter()
        .map(|(text, _)| text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        agents_text.contains("重派 Lane A 窄范围后端审核"),
        "Agents 页签必须显示历史子智能体描述：{agents_text}"
    );
    assert!(
        agents_text.contains("antigravity"),
        "Agents 页签必须显示历史 ACP 委派的 agent：{agents_text}"
    );
    assert!(
        agents_text.contains("子智能体（历史）") && agents_text.contains("ACP 委派（历史）"),
        "Agents 页签历史兜底必须有「子智能体（历史）」/「ACP 委派（历史）」分区标题：{agents_text}"
    );

    // --- Jobs 页签：历史作业描述与「不可打开详情」提示都要可见。
    let jobs_state = history_only_state(task_center::TaskCenterTab::Jobs);
    let jobs_text = task_center::content_lines(&jobs_state)
        .into_iter()
        .map(|(text, _)| text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        jobs_text.contains("后台执行 release 构建"),
        "Jobs 页签必须显示历史作业描述：{jobs_text}"
    );
    assert!(
        jobs_text.contains("历史作业不可打开详情"),
        "Jobs 页签必须提示历史作业不可打开详情：{jobs_text}"
    );

    // --- 契约 2.3：历史行一律不可选中（可选范围只看 live 源）。
    assert_eq!(
        task_center::selectable_count(&agents_state),
        0,
        "历史子智能体 / ACP 行不得进入可选范围"
    );
    assert!(
        task_center::agent_picks(&agents_state).is_empty(),
        "历史行不得产生 agent_picks"
    );
    assert_eq!(
        task_center::selectable_count(&jobs_state),
        0,
        "历史作业行不得进入可选范围（进程已结束，无法打开详情）"
    );
}

/// 契约 2.2：500ms 常驻刷新（`sync_drawer_live_sources`）不得触碰历史快照。
///
/// 这是「回填后不会被刷回空」的唯一保证：live 表在历史会话里恒空，
/// 一旦刷新把它当成权威源覆盖，用户会看到回填的条目在 500ms 后整体消失。
#[test]
fn b7_live_resync_does_not_wipe_history_snapshot() {
    // Arrange
    let mut state = history_only_state(task_center::TaskCenterTab::Tasks);
    let before = state
        .history_snapshot
        .clone()
        .expect("前置：历史快照必须已装入");
    let before_text = task_center::content_lines(&state)
        .into_iter()
        .map(|(text, _)| text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        before_text.contains("E. 补验收测试"),
        "前置：刷新前必须能看到历史团队任务：{before_text}"
    );

    // Act：模拟常驻刷新。
    let control_plane = pony_agent_core::agent::control_plane::HostControlPlane::new();
    crate::tui::projection::sync_drawer_live_sources(&mut state, &control_plane);

    // Assert：快照逐字未变，且抽屉仍然渲染历史条目。
    assert_eq!(
        state.history_snapshot.as_ref(),
        Some(&before),
        "常驻刷新不得改动 history_snapshot"
    );
    let after_text = task_center::content_lines(&state)
        .into_iter()
        .map(|(text, _)| text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        after_text.contains("E. 补验收测试"),
        "常驻刷新后历史团队任务必须仍在：{after_text}"
    );
    assert!(
        after_text.contains("读契约"),
        "常驻刷新后历史 todo 必须仍在：{after_text}"
    );
}

/// 契约 2.2：`reset_session_scope()`（`/clear` 与切会话共用）必须清空历史快照。
#[test]
fn b8_reset_session_scope_clears_history_snapshot() {
    // Arrange
    let mut state = history_only_state(task_center::TaskCenterTab::Agents);
    assert!(state.history_snapshot.is_some(), "前置：历史快照必须已装入");

    // Act
    state.reset_session_scope();

    // Assert
    assert!(
        state.history_snapshot.is_none(),
        "切会话/清空后历史快照必须清空，否则会把上一会话的历史当成本会话"
    );
}

// -----------------------------------------------------------------------------
// C 对抗破坏注入
// -----------------------------------------------------------------------------

/// 契约 2.1 容错：非法 JSON / 空串 / `null` / 类型不符一律跳过，不 panic、不造行。
#[test]
fn c9_malformed_payloads_are_skipped_without_panic_or_fabrication() {
    // Arrange：每条都是「本来能产出条目」的工具，但载荷坏了。
    let garbage = "x".repeat(200_000);
    let traces = vec![trace(
        "turn-bad",
        vec![
            // 非法 JSON。
            activity(
                "todo_write",
                "done",
                Some("{not json"),
                Some("{also not json"),
            ),
            // 空串。
            activity("team_task_create", "done", Some(""), Some("")),
            // null（字面量 "null" 与字段缺失两种形态）。
            activity("job_start", "done", Some("null"), Some("null")),
            activity("subagent", "done", None, None),
            // 类型错：todos 是字符串。
            activity(
                "todo_write",
                "done",
                Some(r#"{"todos":"oops"}"#),
                Some("{}"),
            ),
            // 类型错：task_id 是数字、status 是数组。
            activity(
                "team_task_create",
                "done",
                Some("{}"),
                Some(r#"{"ok":true,"result":{"task_id":42,"subject":"x","status":["pending"]}}"#),
            ),
            // ok=false 的失败调用：不得造出成功条目。
            activity(
                "team_task_update",
                "done",
                Some("{}"),
                Some(r#"{"ok":false,"error":{"message":"boom"}}"#),
            ),
            // sessionId 缺失的 ACP 委派。
            activity(
                "acp_delegate",
                "done",
                Some(r#"{"agent":"antigravity"}"#),
                Some(r#"{"ok":true,"tool":"acp_delegate","agent":"antigravity"}"#),
            ),
            // 超长垃圾串（不得拖死解析）。
            activity("job_start", "done", Some(&garbage), Some("{}")),
        ],
    )];

    // Act：不 panic 即通过第一道门。
    let snapshot = crate::tui::session_history::from_traces(&traces);

    // Assert：一条伪造条目都没有。
    assert!(
        snapshot.is_empty(),
        "坏载荷必须整条跳过、不得造行：{snapshot:?}"
    );
    assert!(snapshot.todos.is_empty());
    assert!(snapshot.team_tasks.is_empty());
    assert!(snapshot.subagents.is_empty());
    assert!(snapshot.acp.is_empty());
    assert!(snapshot.jobs.is_empty());
}

/// 契约 2.1 去重：重复 `job_id` / `task_id` 必须 upsert，后者覆盖前者。
#[test]
fn c10_duplicate_job_and_task_ids_upsert_with_later_winning() {
    // Arrange：同一 job_id 两次（描述不同），同一 task_id 两次（状态/owner 不同）。
    let traces = vec![trace(
        "turn-dup",
        vec![
            activity(
                "job_start",
                "done",
                Some(r#"{"command":"npm","args":["run","a"],"description":"第一次描述"}"#),
                Some(
                    r#"{"ok":true,"tool":"job_start","result":{"job_id":"job-dup","pid":1,"status":"running"}}"#,
                ),
            ),
            activity(
                "job_start",
                "done",
                Some(r#"{"command":"npm","args":["run","b"],"description":"第二次描述"}"#),
                Some(
                    r#"{"ok":true,"tool":"job_start","result":{"job_id":"job-dup","pid":2,"status":"running"}}"#,
                ),
            ),
            activity(
                "team_task_create",
                "done",
                Some("{}"),
                Some(
                    r#"{"ok":true,"tool":"team_task_create","result":{"task_id":"task-dup","subject":"原始标题","description":"d","status":"pending","owner":null,"revision":1,"blocked_by":[],"write_scopes":[],"created_at_ms":1}}"#,
                ),
            ),
            activity(
                "team_task_update",
                "done",
                Some("{}"),
                Some(
                    r#"{"ok":true,"tool":"team_task_update","result":{"task_id":"task-dup","subject":"原始标题","description":"d","status":"completed","owner":"lead","revision":2,"blocked_by":[],"write_scopes":[],"created_at_ms":1}}"#,
                ),
            ),
        ],
    )];

    // Act
    let snapshot = crate::tui::session_history::from_traces(&traces);

    // Assert：各只留一条，且是后写的版本。
    assert_eq!(snapshot.jobs.len(), 1, "重复 job_id 必须去重：{snapshot:?}");
    assert_eq!(snapshot.jobs[0].id, "job-dup");
    assert_eq!(
        snapshot.jobs[0].description.as_deref(),
        Some("第二次描述"),
        "后写必须覆盖前写"
    );
    assert_eq!(snapshot.jobs[0].command, "npm run b");

    assert_eq!(
        snapshot.team_tasks.len(),
        1,
        "重复 task_id 必须去重：{snapshot:?}"
    );
    let task = &snapshot.team_tasks[0];
    assert_eq!(task.id, "task-dup");
    assert_eq!(task.status, TuiTaskStatus::Completed, "后写的状态必须覆盖");
    assert_eq!(task.owner.as_deref(), Some("lead"), "后写的 owner 必须覆盖");
}

// -----------------------------------------------------------------------------
// D 抽屉页签计数徽标（live / resume 历史态 / 空态 + Agents running/total）
// -----------------------------------------------------------------------------

fn render_drawer_tab_bar_with_hit_map(
    state: &TuiState,
) -> (String, task_center::TaskCenterHitMap) {
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    let backend = TestBackend::new(100, 12);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    let mut captured: Option<task_center::TaskCenterHitMap> = None;
    terminal
        .draw(|frame| {
            let area = frame.area();
            captured = task_center::render_with_hit_map(frame, area, state);
        })
        .expect("draw task center");
    let buf = terminal.backend().buffer();
    // 第 0 行是顶部分隔细线，第 1 行是页签栏（跳过宽字符右侧占位 cell，还原真实视觉文本）。
    let mut row = String::new();
    let mut skip_placeholder = false;
    for x in 0..100u16 {
        if skip_placeholder {
            skip_placeholder = false;
            continue;
        }
        let sym = buf[(x, 1)].symbol();
        row.push_str(sym);
        if str_width(sym) == 2 {
            skip_placeholder = true;
        }
    }
    let row = row.trim_end().to_string();
    (row, captured.expect("drawer hit map must be produced"))
}

fn render_drawer_tab_bar_text(state: &TuiState) -> String {
    render_drawer_tab_bar_with_hit_map(state).0
}

fn build_live_drawer_badge_state() -> TuiState {
    use pony_agent_core::agent::orchestration::SubagentRunStatus;

    let mut state = TuiState::default();
    state.session_id = unique_session("drawer-badges-live");
    state.return_session_id = Some("main-session".to_string());
    state.task_center = Some(task_center::TaskCenterState::open_tab(
        task_center::TaskCenterTab::Agents,
    ));

    // Tasks: 2 todos (1 done) + 2 team tasks (1 done) => 2/4
    state.todos_state = Some(vec![
        TuiTask {
            id: "todo-1".to_string(),
            subject: "已完成待办".to_string(),
            status: TuiTaskStatus::Completed,
            owner: None,
            blocked_by: Vec::new(),
            write_scopes: Vec::new(),
        },
        TuiTask {
            id: "todo-2".to_string(),
            subject: "进行中待办".to_string(),
            status: TuiTaskStatus::InProgress,
            owner: None,
            blocked_by: Vec::new(),
            write_scopes: Vec::new(),
        },
    ]);
    state.task_board_state = Some(TaskBoardState {
        is_collapsed: false,
        selected_index: 0,
        tasks: vec![
            TuiTask {
                id: "team-1".to_string(),
                subject: "已完成团队任务".to_string(),
                status: TuiTaskStatus::Completed,
                owner: Some("coder".to_string()),
                blocked_by: Vec::new(),
                write_scopes: Vec::new(),
            },
            TuiTask {
                id: "team-2".to_string(),
                subject: "待处理团队任务".to_string(),
                status: TuiTaskStatus::Pending,
                owner: None,
                blocked_by: Vec::new(),
                write_scopes: Vec::new(),
            },
        ],
    });

    // Agents:
    // - lead（宿主伪成员，必须排除）
    // - 2 teammates: 1 running + 1 completed
    // - 2 subagents: 1 Running + 1 Failed
    // - 1 ACP delegate（live 恒 running）
    // => running = 1 + 1 + 1 = 3, total = 2 + 2 + 1 = 5 => "3/5"
    state.agent_roster_state = Some(AgentRosterState {
        selected: 0,
        entries: vec![
            AgentRosterEntry {
                target: "lead".to_string(),
                name: "lead".to_string(),
                role: "lead".to_string(),
                status: "running".to_string(),
                session_id: Some("main-session".to_string()),
                driving: true,
                pending_inbox: 0,
                model: None,
                started_at_ms: None,
                finished_at_ms: None,
                last_error: None,
            },
            AgentRosterEntry {
                target: "coder".to_string(),
                name: "coder".to_string(),
                role: "teammate".to_string(),
                status: "running".to_string(),
                session_id: Some("sess-coder".to_string()),
                driving: true,
                pending_inbox: 0,
                model: None,
                started_at_ms: None,
                finished_at_ms: None,
                last_error: None,
            },
            AgentRosterEntry {
                target: "reviewer".to_string(),
                name: "reviewer".to_string(),
                role: "teammate".to_string(),
                status: "completed".to_string(),
                session_id: Some("sess-reviewer".to_string()),
                driving: false,
                pending_inbox: 0,
                model: None,
                started_at_ms: None,
                finished_at_ms: None,
                last_error: None,
            },
        ],
    });
    state.subagent_runs = vec![
        SubagentViewRow {
            session_id: "sub-1".to_string(),
            description: "运行中子代理".to_string(),
            status: SubagentRunStatus::Running,
            started_at_ms: 1000,
            finished_at_ms: None,
            error: None,
            model: None,
        },
        SubagentViewRow {
            session_id: "sub-2".to_string(),
            description: "已失败子代理".to_string(),
            status: SubagentRunStatus::Failed,
            started_at_ms: 1000,
            finished_at_ms: Some(2000),
            error: Some("timeout".to_string()),
            model: None,
        },
    ];
    state.acp_delegates = vec![AcpDelegateRow {
        delegate_id: 1,
        agent_id: "codex".to_string(),
        acp_session_id: "acp-live-1".to_string(),
        host_session_id: Some(state.session_id.clone()),
        cwd: "/tmp/work".to_string(),
        description: Some("外部代码审查".to_string()),
        started_at_ms: 1000,
    }];

    // Jobs: 1 running + 1 completed => total = 2 => "2"
    state.jobs_state = Some(jobs_panel::JobsViewState {
        jobs: vec![
            jobs_panel::JobViewRow {
                id: "job-run".to_string(),
                command: "cargo test".to_string(),
                description: Some("运行测试".to_string()),
                status: jobs_panel::JobStatus::Running,
                started_at: 100,
                ended_at: None,
            },
            jobs_panel::JobViewRow {
                id: "job-done".to_string(),
                command: "cargo fmt".to_string(),
                description: Some("格式化检查".to_string()),
                status: jobs_panel::JobStatus::Completed,
                started_at: 90,
                ended_at: None,
            },
        ],
    });

    state
}

/// Live 态各页签计数：Tasks 为 done/total、Agents 为 running/total（排除 lead 与返回主会话）、Jobs 为列出总数。
#[test]
fn d11_tab_badges_in_live_mode_and_agents_running_over_total() {
    use pony_agent_core::agent::orchestration::SubagentRunStatus;

    let mut state = build_live_drawer_badge_state();

    assert_eq!(
        task_center::tab_badge(&state, task_center::TaskCenterTab::Goal),
        None
    );
    assert_eq!(
        task_center::tab_badge(&state, task_center::TaskCenterTab::Tasks).as_deref(),
        Some("2/4")
    );
    assert_eq!(
        task_center::tab_badge(&state, task_center::TaskCenterTab::Agents).as_deref(),
        Some("3/5")
    );
    assert_eq!(
        task_center::tab_badge(&state, task_center::TaskCenterTab::Jobs).as_deref(),
        Some("2")
    );

    let (tab_bar, hit_map) = render_drawer_tab_bar_with_hit_map(&state);
    assert!(
        tab_bar.contains("任务 2/4")
            && tab_bar.contains("▸ 团队 3/5")
            && tab_bar.contains("后台任务 2"),
        "live 态页签栏必须渲染完整计数，实际 = {tab_bar:?}"
    );
    // 验证页签点击区间随 `Agents 3/5` 宽度自动右移：4 个页签非空且严格有序不重叠。
    assert_eq!(hit_map.tabs.len(), 4, "页签 hit-map 必须包含 4 个页签");
    for window in hit_map.tabs.windows(2) {
        let (left_tab, left_start, left_end) = window[0];
        let (right_tab, right_start, right_end) = window[1];
        assert!(
            left_start < left_end && right_start < right_end,
            "页签区间必须非空：{left_tab:?}=({left_start}..{left_end}), {right_tab:?}=({right_start}..{right_end})"
        );
        assert!(
            left_end < right_start,
            "相邻页签 hit-map 不得重叠：{left_tab:?} end={left_end}, {right_tab:?} start={right_start}"
        );
    }

    // Live 态 WaitingApproval 子智能体计为运行中且不得重复计入总数（1/2 而非 1/3）。
    state.agent_roster_state = None;
    state.acp_delegates.clear();
    state.subagent_runs[0].status = SubagentRunStatus::WaitingApproval;
    assert_eq!(
        task_center::tab_badge(&state, task_center::TaskCenterTab::Agents).as_deref(),
        Some("1/2")
    );

    // Live 态全部 agent 结束后仍应显示 0/N，不得消失。
    state.subagent_runs[0].status = SubagentRunStatus::Completed;
    assert_eq!(
        task_center::tab_badge(&state, task_center::TaskCenterTab::Agents).as_deref(),
        Some("0/2")
    );
}

/// Resume / 历史态（live 表全空、仅 history_snapshot 非空）：各页签计数不得消失，且 Agents 恒为 0/总数。
#[test]
fn d12_tab_badges_in_resume_history_mode_never_disappear() {
    use pony_agent_core::agent::orchestration::SubagentRunStatus;

    let state = history_only_state(task_center::TaskCenterTab::Tasks);
    // full_history_traces: 3 todos (1 done) + 1 team task (in_progress) = 1/4;
    // 2 subagents + 1 acp = 0/3; 1 job = 1.
    assert_eq!(
        task_center::tab_badge(&state, task_center::TaskCenterTab::Goal),
        None
    );
    assert_eq!(
        task_center::tab_badge(&state, task_center::TaskCenterTab::Tasks).as_deref(),
        Some("1/4")
    );
    assert_eq!(
        task_center::tab_badge(&state, task_center::TaskCenterTab::Agents).as_deref(),
        Some("0/3")
    );
    assert_eq!(
        task_center::tab_badge(&state, task_center::TaskCenterTab::Jobs).as_deref(),
        Some("1")
    );

    let tab_bar = render_drawer_tab_bar_text(&state);
    assert!(
        tab_bar.contains("▸ 任务 1/4")
            && tab_bar.contains("团队 0/3")
            && tab_bar.contains("后台任务 1"),
        "resume 历史态页签栏必须保留各页签计数，实际 = {tab_bar:?}"
    );

    // 即使历史子智能体落库状态残存 Running，且名册里只有 lead 伪成员，仍回落历史且运行中恒为 0。
    let mut stale_running = history_only_state(task_center::TaskCenterTab::Agents);
    stale_running.agent_roster_state = Some(AgentRosterState {
        selected: 0,
        entries: vec![AgentRosterEntry {
            target: "lead".to_string(),
            name: "lead".to_string(),
            role: "lead".to_string(),
            status: "running".to_string(),
            session_id: Some("main".to_string()),
            driving: true,
            pending_inbox: 0,
            model: None,
            started_at_ms: None,
            finished_at_ms: None,
            last_error: None,
        }],
    });
    if let Some(snapshot) = stale_running.history_snapshot.as_mut() {
        snapshot.subagents[0].status = SubagentRunStatus::Running;
    }
    assert_eq!(
        task_center::tab_badge(&stale_running, task_center::TaskCenterTab::Agents).as_deref(),
        Some("0/3"),
        "历史快照中残存 Running 状态不得在 Agents 徽标里谎报运行中"
    );
}

/// 0 条空态（live 与 history 均为空）：所有页签均不显示 0 或 0/0 噪声计数。
#[test]
fn d13_tab_badges_are_hidden_when_empty() {
    let state = TuiState {
        task_center: Some(task_center::TaskCenterState::open_tab(
        task_center::TaskCenterTab::Goal,
    )),
        history_snapshot: Some(crate::SessionHistorySnapshot::default()),
        ..Default::default()
    };

    for tab in task_center::TaskCenterTab::ALL {
        assert_eq!(
            task_center::tab_badge(&state, tab),
            None,
            "空态下 {tab:?} 不应显示计数徽标"
        );
    }

    let tab_bar = render_drawer_tab_bar_text(&state);
    assert!(
        tab_bar.contains("▸ 目标")
            && tab_bar.contains("任务")
            && tab_bar.contains("团队")
            && tab_bar.contains("后台任务"),
        "空态页签栏必须完整显示四个页签名称，实际 = {tab_bar:?}"
    );
    assert!(
        !tab_bar.contains("0/0") && !tab_bar.contains("后台任务 0") && !tab_bar.contains("团队 0"),
        "空态页签栏不得出现 0 或 0/0 噪声，实际 = {tab_bar:?}"
    );
}

#[test]
fn drawer_tab_bar_hint_only_advertises_tab_switching() {
    let state = TuiState {
        task_center: Some(task_center::TaskCenterState::open_tab(
        task_center::TaskCenterTab::Goal,
    )),
        ..Default::default()
    };
    let tab_bar = render_drawer_tab_bar_text(&state);
    // TestBackend 逐 cell dump：宽字符 CJK 每字占两格，中间会夹填充空格，断言前先压掉空白。
    let compact: String = tab_bar.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(
        compact.contains("Tab切页签"),
        "页签栏提示必须只宣传 Tab 切页签，实际 = {tab_bar:?}"
    );
    assert!(
        !compact.contains("←→") && !compact.contains("←/→"),
        "页签栏提示不得再宣传左右键切页签（避免与输入框光标冲突），实际 = {tab_bar:?}"
    );
}
