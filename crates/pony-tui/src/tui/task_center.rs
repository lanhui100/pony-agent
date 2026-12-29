//! 底部**任务抽屉**：`Goal / Tasks / Agents / Jobs` 四个页签的统一入口。
//!
//! 为什么是抽屉而不是居中弹窗：TUI 的对话正文按 `Paragraph::scroll(offset)` 做窗口切片，
//! 「保留最新消息可见」若靠顶部下拉就得额外做滚动锚点补偿；而抽屉插在输入框基座之上、
//! 参与底部几何，正文区高度自动缩短 ⇒ 最新消息天然在屏（ADR
//! `2026-11-17-tui-task-visibility-bottom-drawer`）。
//!
//! 渲染纪律（2026-11-25 重构，ADR `2026-11-25-tui-drawer-ux-and-subagent-visibility`）：
//! - **单一折行口径**：[`build_lines`] 按内容宽度折行，[`height_for_width`] 与 [`render`]
//!   都从它派生 —— 布局预留高度与真实渲染行数必须逐行一致（否则底部呼吸行被截断）；
//! - **面向用户的极简分层**：语义图标 > 英文状态词；主文案（目标正文/任务标题/作业描述）
//!   占据视觉中心，内部实现字段（pid / owned / promoted / task_id）一律不上屏；
//! - **会话归属**：团队名册 / 团队任务 / 子代理按宿主会话过滤（见 `projection`）。

use std::collections::HashSet;

use super::session_history::HistoryTeammateRow;
use super::{Span, Style, theme, TuiState, GoalPhase, severity_for_goal_stop, severity_style, goal_panel, TuiGoal, GLYPH_PAUSED, GLYPH_BLOCKED, GLYPH_CHECK, SessionHistorySnapshot, TuiTask, TuiTaskStatus, GLYPH_CROSS, AgentRosterEntry, agent_running_frame, format_user_facing_error_line, SubagentViewRow, AcpDelegateRow, jobs_panel, Modifier, Line, wrap_line, RAIL, Rect, blank, Frame, hairline, Paragraph, status_bar, str_width};

/// 抽屉页签（顺序即展示顺序：从「远处目标」到「近处执行」）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskCenterTab {
    Goal,
    Tasks,
    Agents,
    Jobs,
}

impl TaskCenterTab {
    pub const ALL: [TaskCenterTab; 4] = [
        TaskCenterTab::Goal,
        TaskCenterTab::Tasks,
        TaskCenterTab::Agents,
        TaskCenterTab::Jobs,
    ];

    pub fn label(self) -> &'static str {
        match self {
            TaskCenterTab::Goal => "Goal",
            TaskCenterTab::Tasks => "Tasks",
            TaskCenterTab::Agents => "Agents",
            TaskCenterTab::Jobs => "Jobs",
        }
    }

    #[must_use]
    pub fn next(self) -> Self {
        match self {
            TaskCenterTab::Goal => TaskCenterTab::Tasks,
            TaskCenterTab::Tasks => TaskCenterTab::Agents,
            TaskCenterTab::Agents => TaskCenterTab::Jobs,
            TaskCenterTab::Jobs => TaskCenterTab::Goal,
        }
    }

    #[must_use]
    pub fn prev(self) -> Self {
        match self {
            TaskCenterTab::Goal => TaskCenterTab::Jobs,
            TaskCenterTab::Tasks => TaskCenterTab::Goal,
            TaskCenterTab::Agents => TaskCenterTab::Tasks,
            TaskCenterTab::Jobs => TaskCenterTab::Agents,
        }
    }

    /// 该页签是否有「可选行」（决策 1A：只有 Agents / Jobs 支持行焦点）。
    pub fn has_selectable_rows(self) -> bool {
        matches!(self, TaskCenterTab::Agents | TaskCenterTab::Jobs)
    }
}

/// 抽屉状态：当前页签 + 内容滚动偏移 + 行焦点（`None` 在 `TuiState` 里表示抽屉关闭）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskCenterState {
    pub tab: TaskCenterTab,
    pub scroll: usize,
    /// 行焦点（仅 Agents / Jobs 页签有意义；0 起，越界由渲染与操作层钳制）。
    pub selected_index: usize,
}

impl TaskCenterState {
    pub fn new() -> Self {
        Self {
            tab: TaskCenterTab::Goal,
            scroll: 0,
            selected_index: 0,
        }
    }

    /// 直接打开指定页签（`/tasks` / `/agents` 的单一真值源入口，决策 2A）。
    pub fn open_tab(tab: TaskCenterTab) -> Self {
        Self {
            tab,
            scroll: 0,
            selected_index: 0,
        }
    }

    /// 切页签：滚动与行焦点归零（否则新页签会继承上一页的偏移与选中，看起来像「内容丢了」）。
    pub fn next_tab(&mut self) {
        self.tab = self.tab.next();
        self.scroll = 0;
        self.selected_index = 0;
    }

    pub fn prev_tab(&mut self) {
        self.tab = self.tab.prev();
        self.scroll = 0;
        self.selected_index = 0;
    }
}

impl Default for TaskCenterState {
    fn default() -> Self {
        Self::new()
    }
}

// -----------------------------------------------------------------------------
// 样式与行原语
// -----------------------------------------------------------------------------

/// 一条**逻辑行**：若干带样式的片段。折行在渲染层按宽度统一处理。
pub(crate) type Row = Vec<Span<'static>>;

/// 行是否处于「行焦点选中」态。
///
/// 用枚举而不是 `bool`：本仓 `clippy::fn_params_excessive_bools` 阈值为 0（新增 bool 入参即判红），
/// 且调用点 `selected: true` 不可读。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RowSelection {
    Selected,
    Unselected,
}

impl RowSelection {
    /// 由「当前选中索引 == 该行索引」推出选中态。
    ///
    /// 入参是 `Option<usize>` 而非 `bool`：本仓 `fn_params_excessive_bools` 阈值为 0，
    /// 且调用点 `from_match(selected == Some(i))` 把比较留在调用方更易读。
    pub(crate) fn from_match(selected: Option<usize>, index: usize) -> Self {
        if selected == Some(index) {
            Self::Selected
        } else {
            Self::Unselected
        }
    }

    /// 选中态判定（跨模块 `jobs_panel` 也用它，避免各自复制 `matches!`）。
    pub(crate) fn is_selected(self) -> bool {
        matches!(self, Self::Selected)
    }
}

fn style_ink() -> Style {
    Style::default().fg(theme::INK)
}

fn style_ink_soft() -> Style {
    Style::default().fg(theme::INK_SOFT)
}

fn style_muted() -> Style {
    Style::default().fg(theme::MUTED)
}

fn style_faint() -> Style {
    Style::default().fg(theme::GHOST)
}

fn style_accent() -> Style {
    Style::default().fg(theme::ACCENT)
}

fn style_danger() -> Style {
    Style::default().fg(theme::DANGER)
}

fn style_warn() -> Style {
    Style::default().fg(theme::WARN)
}

/// 勾选/完成标记（[`GLYPH_CHECK`]，含 VS15 强制文本呈现）专用：恒灰（token 见 `theme::CHECK`）。
fn style_check() -> Style {
    Style::default().fg(theme::CHECK)
}

fn style_disabled() -> Style {
    Style::default().fg(theme::GHOST)
}

/// 空逻辑行（段落间距）。
fn gap_row() -> Row {
    Vec::new()
}

/// 单片段逻辑行。
fn simple_row(text: impl Into<String>, style: Style) -> Row {
    vec![Span::styled(text.into(), style)]
}

// -----------------------------------------------------------------------------
// 行焦点：可选条目抽象（Agents / Jobs 共用）
// -----------------------------------------------------------------------------

/// Agents 页签里一个**可进入**的条目（决策 1A 的 `Enter` 目标）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentPick {
    /// 返回进入子会话前保存的主会话（仅在子会话内出现）。
    ReturnToMain,
    /// 队友子会话（`target` 用于 `enter_teammate_session`）。
    Teammate { target: String, session_id: String },
    /// 子智能体会话（`session_id` 直接进入）。
    Subagent { session_id: String },
}

/// 当前 Agents 页签的可选条目序列（顺序与渲染顺序一致，只含**能进入**的行）。
pub fn agent_picks(state: &TuiState) -> Vec<AgentPick> {
    let mut picks = Vec::new();
    if state.return_session_id.is_some() {
        picks.push(AgentPick::ReturnToMain);
    }
    if let Some(roster) = state.agent_roster_state.as_ref() {
        for entry in &roster.entries {
            if entry.target == "lead" {
                continue;
            }
            if let Some(session_id) = entry.session_id.clone() {
                picks.push(AgentPick::Teammate {
                    target: entry.target.clone(),
                    session_id,
                });
            }
        }
    }
    for run in &state.subagent_runs {
        picks.push(AgentPick::Subagent {
            session_id: run.session_id.clone(),
        });
    }
    picks
}

/// 当前页签的可选行数（决策 1A：决定 `↑↓` 是否移动行焦点而不是滚动抽屉）。
pub fn selectable_count(state: &TuiState) -> usize {
    let Some(center) = state.task_center.as_ref() else {
        return 0;
    };
    match center.tab {
        TaskCenterTab::Agents => agent_picks(state).len(),
        TaskCenterTab::Jobs => state
            .jobs_state
            .as_ref()
            .map_or(0, |view| view.jobs.len()),
        _ => 0,
    }
}

/// 移动行焦点并夹到可选范围内（`↑` = `-1`、`↓` = `+1`）；无可选行时不动。
pub fn move_selection(state: &mut TuiState, delta: isize) {
    let count = selectable_count(state);
    if count == 0 {
        return;
    }
    let Some(center) = state.task_center.as_mut() else {
        return;
    };
    let next = if delta >= 0 {
        center
            .selected_index
            .saturating_add(delta.unsigned_abs())
            .min(count - 1)
    } else {
        center.selected_index.saturating_sub(delta.unsigned_abs())
    };
    center.selected_index = next.min(count - 1);
}

// -----------------------------------------------------------------------------
// Goal 页签
// -----------------------------------------------------------------------------

/// `Goal` 页签的行：目标正文是主体（自动换行铺在最上方），阶段/轮次收拢成一行弱化状态，
/// 命令提示用最弱色放在末尾。
fn goal_rows(state: &TuiState) -> Vec<Row> {
    let Some(goal) = state.goal_state.as_ref() else {
        return vec![simple_row(
            "暂无目标 · 输入 /goal <目标描述> 设定",
            style_faint(),
        )];
    };
    let mut rows: Vec<Row> = Vec::new();
    let objective = goal.objective.trim();
    if objective.is_empty() {
        rows.push(simple_row("（目标描述为空）", style_muted()));
    } else {
        // 目标正文按源换行拆段（每段再由渲染层按宽度折行），保留用户原始断句。
        for part in objective.lines() {
            rows.push(simple_row(part.trim().to_string(), style_ink()));
        }
    }
    rows.push(gap_row());
    let show_stopped = matches!(goal.phase, GoalPhase::Active | GoalPhase::Blocked);
    let active_stopped = if show_stopped {
        state.goal_rounds_stopped.as_ref()
    } else {
        None
    };
    rows.push(goal_status_row(goal, active_stopped));
    if let Some(reason) = active_stopped {
        // 自动续轮已停：仅在 Active/Blocked 阶段显示，Completed/Paused 态不再展示矛盾提示。
        let severity = severity_for_goal_stop(reason.severity());
        rows.push(simple_row(
            reason.visible_line(),
            severity_style(severity, style_muted()),
        ));
    }
    rows.push(gap_row());
    rows.push(simple_row(goal_panel::GOAL_PANEL_HINT, style_faint()));
    rows
}

/// 目标状态行：`{图标} {阶段} · {round}/{max} 轮`（只有图标带语义色）。
fn goal_status_row(
    goal: &TuiGoal,
    stopped: Option<&pony_agent_core::agent::goal::GoalRoundStopReason>,
) -> Row {
    let (glyph, glyph_style) = match goal.phase {
        GoalPhase::Active => {
            if stopped.is_some() {
                ("◎", style_warn())
            } else {
                ("◎", style_accent())
            }
        }
        GoalPhase::Paused => (GLYPH_PAUSED, style_muted()),
        GoalPhase::Blocked => (GLYPH_BLOCKED, style_danger()),
        GoalPhase::Completed => (GLYPH_CHECK, style_check()),
    };
    let rounds = match goal.max_rounds {
        Some(max) => format!("{}/{max} 轮", goal.round_count),
        None => format!("{} 轮", goal.round_count),
    };
    vec![
        Span::styled(glyph, glyph_style),
        Span::raw(" "),
        Span::styled(phase_text(goal.phase), style_muted()),
        Span::styled(format!(" · {rounds}"), style_faint()),
    ]
}

fn phase_text(phase: GoalPhase) -> &'static str {
    match phase {
        GoalPhase::Active => "进行中",
        GoalPhase::Completed => "已完成",
        GoalPhase::Blocked => "已阻塞",
        GoalPhase::Paused => "已暂停",
    }
}

// -----------------------------------------------------------------------------
// Tasks 页签（会话 todo + 团队任务）
// -----------------------------------------------------------------------------

fn tasks_rows(state: &TuiState) -> Vec<Row> {
    let todos = state.todos_state.as_deref().unwrap_or(&[]);
    let team = state
        .task_board_state
        .as_ref()
        .map_or(&[][..], |board| board.tasks.as_slice());
    if todos.is_empty() && team.is_empty() {
        // 历史兜底：live 两源（会话 todo / 团队看板）**同时为空**时才回落到本会话历史快照。
        // 为什么不与 live 并列：历史与 live 是同一批任务的两个时态，并列会让同一条任务
        // 在抽屉里出现两行（其中一行不可交互），用户无法判断哪一行才是「现在」。
        if let Some(snapshot) = state
            .history_snapshot
            .as_ref()
            .filter(|snapshot| snapshot.has_task_rows())
        {
            return history_task_rows(snapshot);
        }
        return vec![simple_row("当前没有任务", style_faint())];
    }
    task_group_rows(todos, team)
}

/// Tasks 页签的历史兜底行：首行「只读」标题 + 与 live 逐字同源的任务排版。
fn history_task_rows(snapshot: &SessionHistorySnapshot) -> Vec<Row> {
    let mut rows = vec![simple_row("本会话历史（只读）", style_muted())];
    rows.extend(task_group_rows(&snapshot.todos, &snapshot.team_tasks));
    rows
}

/// 任务分组排版（live 与历史兜底共用）：会话 todo 分区 + 团队任务分区，
/// 两块都非空时插呼吸行与各自的分区标题。
fn task_group_rows(todos: &[TuiTask], team: &[TuiTask]) -> Vec<Row> {
    let mut rows: Vec<Row> = Vec::new();
    let both = !todos.is_empty() && !team.is_empty();
    if !todos.is_empty() {
        let completed_ids = completed_task_ids(todos);
        let header = if both {
            format!("本会话待办{}", task_progress(todos))
        } else {
            format!("任务{}", task_progress(todos))
        };
        rows.push(simple_row(header, style_muted()));
        rows.extend(todos.iter().map(|task| task_row(task, &completed_ids)));
    }
    if !team.is_empty() {
        if both {
            rows.push(gap_row());
        }
        let completed_ids = completed_task_ids(team);
        let header = if both {
            format!("团队任务{}", task_progress(team))
        } else {
            format!("任务{}", task_progress(team))
        };
        rows.push(simple_row(header, style_muted()));
        rows.extend(team.iter().map(|task| task_row(task, &completed_ids)));
    }
    rows
}

/// 已完成任务 id 集合（与 `status_bar::sync_task_glance` 同源口径）。
pub(crate) fn completed_task_ids(tasks: &[TuiTask]) -> HashSet<&str> {
    tasks
        .iter()
        .filter(|task| task.status == TuiTaskStatus::Completed)
        .map(|task| task.id.as_str())
        .collect()
}

/// 未解阻塞依赖数：已完成任务恒为 0；其余任务只统计尚未完成的 `blocked_by` 条目。
pub(crate) fn unresolved_blocker_count(task: &TuiTask, completed_ids: &HashSet<&str>) -> usize {
    if task.status == TuiTaskStatus::Completed {
        return 0;
    }
    task.blocked_by
        .iter()
        .filter(|dep| !completed_ids.contains(dep.as_str()))
        .count()
}

/// 进度后缀：` 2/4`（完成数/总数）。
fn task_progress(tasks: &[TuiTask]) -> String {
    let completed = tasks
        .iter()
        .filter(|task| task.status == TuiTaskStatus::Completed)
        .count();
    format!(" {}/{}", completed, tasks.len())
}

fn task_row(task: &TuiTask, completed_ids: &HashSet<&str>) -> Row {
    let (glyph, glyph_style) = match task.status {
        TuiTaskStatus::Completed => (GLYPH_CHECK, style_check()),
        TuiTaskStatus::InProgress => ("●", style_accent()),
        TuiTaskStatus::Pending => ("○", style_faint()),
        TuiTaskStatus::Blocked => (GLYPH_CROSS, style_danger()),
    };
    let text_style = if task.status == TuiTaskStatus::Completed {
        style_muted()
    } else {
        style_ink_soft()
    };
    let mut row = vec![
        Span::styled(glyph, glyph_style),
        Span::raw(" "),
        Span::styled(task.subject.clone(), text_style),
    ];
    if let Some(owner) = task.owner.as_deref().filter(|owner| !owner.trim().is_empty()) {
        row.push(Span::styled(format!(" @{owner}"), style_faint()));
    }
    let unresolved = unresolved_blocker_count(task, completed_ids);
    if unresolved > 0 {
        row.push(Span::styled(format!(" {GLYPH_BLOCKED}{unresolved}"), style_warn()));
    }
    row
}

// -----------------------------------------------------------------------------
// Agents 页签（队友 + 子智能体 + ACP 委派）
// -----------------------------------------------------------------------------

/// 队友可进入提示（逐字冻结，供渲染与测试共用）。
pub(crate) const AGENTS_HINT: &str = "↑↓ 选择 · Enter 进入会话 · Ctrl+↑ 返回主会话";
/// 流式期 Agents 页签底部提示：明确告知可进入实时视图且后台继续运行。
pub(crate) const AGENTS_STREAMING_HINT: &str = "↑↓ 选择 · Enter 进入实时视图（后台继续运行） · Esc 关闭";

fn has_non_main_agent_sections(state: &TuiState) -> bool {
    let has_teammates = state
        .agent_roster_state
        .as_ref()
        .is_some_and(|roster| roster.entries.iter().any(|entry| entry.target != "lead"));
    has_teammates || !state.subagent_runs.is_empty() || !state.acp_delegates.is_empty()
}

/// 队友当前是否处于运行态（与 `teammate_status_visual` 同源：排除终态 `failed`/`interrupted`）。
fn is_teammate_running(entry: &AgentRosterEntry) -> bool {
    !entry.status.eq_ignore_ascii_case("failed")
        && !entry.status.eq_ignore_ascii_case("interrupted")
        && (entry.driving || entry.status.eq_ignore_ascii_case("running"))
}

/// 抽屉正停留在 Agents 页签且存在需要驱动 4 点高旋转动效的条目。
///
/// 与渲染严格同源：仅在真正渲染盲文动效帧时返回 `true`（排除静态 `WaitingApproval` 与终态队友），
/// 避免在静态界面下无意义地 160ms 空转重绘。
pub(crate) fn has_running_agents_in_drawer(state: &TuiState) -> bool {
    let Some(center) = state.task_center.as_ref() else {
        return false;
    };
    if center.tab != TaskCenterTab::Agents {
        return false;
    }
    let has_running_teammate = state.agent_roster_state.as_ref().is_some_and(|roster| {
        roster
            .entries
            .iter()
            .any(|entry| entry.target != "lead" && is_teammate_running(entry))
    });
    let has_running_subagent = state.subagent_runs.iter().any(|run| {
        matches!(
            run.status,
            pony_agent_core::agent::orchestration::SubagentRunStatus::Running
        )
    });
    has_running_teammate || has_running_subagent || !state.acp_delegates.is_empty()
}

fn return_to_main_row(selection: RowSelection) -> Row {
    vec![
        Span::styled("↩", style_accent()),
        Span::raw(" "),
        Span::styled("返回主会话", select_body_style(selection)),
        Span::styled("（Ctrl+↑ / /main）", style_faint()),
    ]
}

/// 队友状态映射：行首符号（运行中为 4 点高盲文动效）+ 行尾纯中文状态词 + 统一语义色。
fn teammate_status_visual(
    entry: &AgentRosterEntry,
    spinner_tick: usize,
) -> (&'static str, &'static str, Style) {
    if entry.status.eq_ignore_ascii_case("failed") {
        (GLYPH_CROSS, "失败", style_danger())
    } else if entry.status.eq_ignore_ascii_case("interrupted") {
        ("⊘", "已中断", style_warn())
    } else if is_teammate_running(entry) {
        (agent_running_frame(spinner_tick), "运行中", style_accent())
    } else if entry.status.eq_ignore_ascii_case("provisioning") {
        ("◌", "启动中", style_accent())
    } else if entry.status.eq_ignore_ascii_case("completed")
        || entry.status.eq_ignore_ascii_case("done")
    {
        (GLYPH_CHECK, "已完成", style_ink_soft())
    } else if entry.status.eq_ignore_ascii_case("inactive") {
        ("○", "空闲", style_faint())
    } else {
        ("○", "排队中", style_muted())
    }
}

/// 在 Agents 布局里开一个新分区：前面已有内容时先垫一空行（分区间距），再放分区标题。
///
/// 间距是**阅读必需**而不是装饰：三块内容（队友 / 子智能体 / ACP 委派）紧贴时读起来像
/// 一整张表，用户分不清「这行是队友还是子智能体」。空行不占可选槽位（`None`）。
/// 逻辑排版行：主内容片段 + 可选右对齐尾部片段（例如 Agents 页签中的耗时）。
struct LayoutRow {
    spans: Row,
    right: Option<Span<'static>>,
}

impl LayoutRow {
    fn plain(spans: Row) -> Self {
        Self { spans, right: None }
    }

    fn with_right(spans: Row, right: Option<Span<'static>>) -> Self {
        Self { spans, right }
    }

    fn is_empty(&self) -> bool {
        self.spans.is_empty() && self.right.is_none()
    }

    fn into_flat_row(mut self) -> Row {
        if let Some(right) = self.right {
            if !right.content.is_empty() {
                self.spans
                    .push(Span::styled(format!(" · {}", right.content), right.style));
            }
        }
        self.spans
    }
}

fn push_agent_section(out: &mut Vec<(LayoutRow, Option<usize>)>, title: &str) {
    if !out.is_empty() {
        out.push((LayoutRow::plain(gap_row()), None));
    }
    out.push((LayoutRow::plain(simple_row(title, style_muted())), None));
}

/// Agents 页签的**唯一布局真值源**：逻辑行 + 该行对应的可选条目下标。
///
/// 渲染（[`agents_layout_rows`]）、鼠标命中表（[`row_pick_indices`]）与 `↑↓` 定位
/// （[`agents_selected_row`]）三处全部从本函数派生。此前三处各自复刻「分区标题 / 可选槽位 /
/// 空行」的规则，任何一次布局调整（例如给分区之间补间距）都会让「鼠标点第 N 行」与
/// 「↑↓ 选第 N 项」错位到别的行上。
fn agents_layout(state: &TuiState) -> Vec<(LayoutRow, Option<usize>)> {
    let selected = state
        .task_center
        .as_ref()
        .map(|center| center.selected_index);
    let current_session_id = state.session_id.as_str();
    let mut out: Vec<(LayoutRow, Option<usize>)> = Vec::new();
    let mut pick_index = 0usize;
    if state.return_session_id.is_some() {
        let selection = RowSelection::from_match(selected, pick_index);
        out.push((
            LayoutRow::plain(return_to_main_row(selection)),
            Some(pick_index),
        ));
        pick_index += 1;
    }
    if let Some(roster) = state.agent_roster_state.as_ref() {
        let teammates: Vec<&AgentRosterEntry> = roster
            .entries
            .iter()
            .filter(|entry| entry.target != "lead")
            .collect();
        if !teammates.is_empty() {
            push_agent_section(&mut out, "队友");
            for entry in teammates {
                // 只有「能进入」的行才占用一个可选槽位（顺序与 `agent_picks` 一致）。
                let pick = if entry.session_id.is_some() {
                    let index = pick_index;
                    pick_index += 1;
                    Some(index)
                } else {
                    None
                };
                let selection = pick.map_or(RowSelection::Unselected, |index| {
                    RowSelection::from_match(selected, index)
                });
                out.push((
                    teammate_row(state, entry, selection, current_session_id, state.spinner_tick),
                    pick,
                ));
            }
        }
    }
    if !state.subagent_runs.is_empty() {
        push_agent_section(&mut out, "子智能体");
        for run in &state.subagent_runs {
            let index = pick_index;
            pick_index += 1;
            let selection = RowSelection::from_match(selected, index);
            out.push((
                subagent_row(state, run, selection, current_session_id, state.spinner_tick),
                Some(index),
            ));
        }
    }
    if !state.acp_delegates.is_empty() {
        push_agent_section(&mut out, "ACP 委派 · 外部进程");
        for delegate in &state.acp_delegates {
            out.push((LayoutRow::plain(acp_row(delegate, state.spinner_tick)), None));
        }
    }
    // 历史兜底：live 三源（非 lead 名册 / 子智能体运行表 / ACP 活跃注册表）**全空**时才补历史分区。
    // 为什么不与 live 并列：历史行不可选中（子会话不保证仍能加载），混进 live 列表会让同一
    // 子会话出现两次，且行焦点要跨过一串「按了没反应」的行。
    if let Some(history) = history_agent_section(state) {
        if !out.is_empty() {
            out.push((LayoutRow::plain(gap_row()), None));
        }
        out.extend(history.into_iter().map(|row| (LayoutRow::plain(row), None)));
    }
    if out.is_empty() {
        return vec![(
            LayoutRow::plain(simple_row("当前没有子智能体", style_faint())),
            None,
        )];
    }
    if pick_index > 0 {
        out.push((LayoutRow::plain(gap_row()), None));
        let hint = if state.is_streaming || state.turn_in_flight {
            AGENTS_STREAMING_HINT
        } else {
            AGENTS_HINT
        };
        out.push((LayoutRow::plain(simple_row(hint, style_faint())), None));
    }
    out
}

/// Agents 页签的排版行（渲染用；口径与 [`agents_layout`] 同源）。
fn agents_layout_rows(state: &TuiState) -> Vec<LayoutRow> {
    agents_layout(state)
        .into_iter()
        .map(|(row, _pick)| row)
        .collect()
}

/// Agents 页签历史兜底分区的**唯一判据**：live 三源全空 + 快照有 agent 条目 ⇒ `Some(rows)`。
///
/// 抽成函数是为了让 [`agents_layout_rows`] 与 [`row_pick_indices`] 共用同一判据：
/// 两处条件一旦漂移，鼠标命中与键盘选中的行号就会错位。
fn history_agent_section(state: &TuiState) -> Option<Vec<Row>> {
    if has_non_main_agent_sections(state) {
        return None;
    }
    let snapshot = state
        .history_snapshot
        .as_ref()
        .filter(|snapshot| snapshot.has_agent_rows())?;
    Some(history_agent_rows(state, snapshot))
}

/// Agents 页签的历史兜底分区（契约 2.3）：`队友（历史）` / `子智能体（历史）` / `ACP 委派（历史）`。
///
/// 顺序固定为 队友 → 子智能体 → ACP。行一律不可选中：历史子会话未必还能加载，把不可进入的行
/// 算进 `pick_index` 会让 `↑↓` 与鼠标命中指到一个按了没反应的行上（键位提示也就不该出现）。
fn history_agent_rows(state: &TuiState, snapshot: &SessionHistorySnapshot) -> Vec<Row> {
    let mut rows: Vec<Row> = Vec::new();
    if !snapshot.teammates.is_empty() {
        rows.push(simple_row("队友（历史）", style_muted()));
        rows.extend(
            snapshot
                .teammates
                .iter()
                .map(|teammate| history_teammate_row(state, teammate)),
        );
    }
    if !snapshot.subagents.is_empty() {
        if !rows.is_empty() {
            rows.push(gap_row());
        }
        rows.push(simple_row("子智能体（历史）", style_muted()));
        rows.extend(
            snapshot
                .subagents
                .iter()
                .map(|run| history_subagent_row(state, run)),
        );
    }
    if !snapshot.acp.is_empty() {
        if !rows.is_empty() {
            rows.push(gap_row());
        }
        rows.push(simple_row("ACP 委派（历史）", style_muted()));
        rows.extend(snapshot.acp.iter().map(history_acp_row));
    }
    rows
}

/// 历史队友行：风格与 [`history_subagent_row`] 同源（行首状态字形 + 描述 + role + model + 失败错误），
/// 但**绝不含 `[当前]`**（历史行不属于当前会话）且**不画转动帧**（历史进程已结束）。
fn history_teammate_row(state: &TuiState, teammate: &HistoryTeammateRow) -> Row {
    let status = teammate.status.trim();
    let (glyph, status_style) = if status.eq_ignore_ascii_case("failed") {
        (GLYPH_CROSS, style_danger())
    } else if status.eq_ignore_ascii_case("interrupted") {
        ("⊘", style_warn())
    } else if matches!(
        status.to_ascii_lowercase().as_str(),
        "waiting_user" | "needs_you" | "waiting_approval" | "approval"
    ) {
        (GLYPH_PAUSED, style_warn())
    } else if status.eq_ignore_ascii_case("completed") || status.eq_ignore_ascii_case("done") {
        (GLYPH_CHECK, style_ink_soft())
    } else {
        // running / active / provisioning / inactive / 未知：历史进程已结束，一律静态 ○。
        ("○", style_faint())
    };
    let text = {
        let description = teammate.description.trim();
        if !description.is_empty() {
            description.to_string()
        } else if !teammate.name.trim().is_empty() {
            teammate.name.trim().to_string()
        } else {
            teammate.target.trim().to_string()
        }
    };
    let mut row = vec![
        Span::styled(glyph, status_style),
        Span::raw(" "),
        Span::styled(text, select_body_style(RowSelection::Unselected)),
    ];
    if let Some(role) = teammate.role.as_deref().and_then(meaningful_teammate_role) {
        row.push(Span::styled(format!("（{role}）"), style_muted()));
    }
    if let Some(model) = teammate
        .model
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        let label = state.resolve_model_display_label(model);
        row.push(Span::styled(format!(" {label}"), style_faint()));
    }
    if status.eq_ignore_ascii_case("failed") {
        if let Some(error) = teammate
            .error
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            row.push(Span::styled(
                format!(" · {}", format_user_facing_error_line(error)),
                style_danger(),
            ));
        }
    }
    row
}

/// 历史子智能体行：与 live 同一套符号语法（行首图标已表达状态，行尾不再附带状态文字标签），
/// 且**绝不含 `[当前]` 标记**（历史行不属于当前会话）。
fn history_subagent_row(state: &TuiState, run: &SubagentViewRow) -> Row {
    use pony_agent_core::agent::orchestration::SubagentRunStatus;
    let (glyph, status_style) = match run.status {
        SubagentRunStatus::Failed => (GLYPH_CROSS, style_danger()),
        SubagentRunStatus::WaitingApproval => (GLYPH_PAUSED, style_warn()),
        // 历史记录里不该有真正在跑的条目（进程已结束），但落库状态可能是 `running`：
        // 不画动效帧，避免界面谎报「还在跑」。
        SubagentRunStatus::Running => ("○", style_faint()),
        SubagentRunStatus::Completed => (GLYPH_CHECK, style_ink_soft()),
    };
    let text = if run.description.trim().is_empty() {
        "子智能体".to_string()
    } else {
        run.description.trim().to_string()
    };
    let mut row = vec![
        Span::styled(glyph, status_style),
        Span::raw(" "),
        Span::styled(text, select_body_style(RowSelection::Unselected)),
    ];
    if let Some(model) = run
        .model
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        let label = state.resolve_model_display_label(model);
        row.push(Span::styled(format!(" {label}"), style_faint()));
    }
    if matches!(run.status, SubagentRunStatus::Failed) {
        if let Some(error) = run
            .error
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            row.push(Span::styled(
                format!(" · {}", format_user_facing_error_line(error)),
                style_danger(),
            ));
        }
    }
    row
}

/// 历史 ACP 委派行：委派已结束，故不画转动帧、不写「运行中」。
fn history_acp_row(delegate: &AcpDelegateRow) -> Row {
    let label = delegate
        .description
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map_or_else(|| last_path_segment(&delegate.cwd), str::to_string);
    vec![
        Span::styled("○", style_faint()),
        Span::raw(" "),
        Span::styled(delegate.agent_id.clone(), style_muted()),
        Span::raw(" "),
        Span::styled(label, style_ink_soft()),
        Span::styled(" [外部进程 · 已结束]", style_disabled()),
    ]
}

/// `spawn_teammate` 未显式指定 `role` 时后端填的占位角色（真值源：
/// `pony_agent_core::agent::orchestration::register_teammate` 的
/// `role.unwrap_or_else(|| "teammate")`）。它不携带分工信息，上屏只会变成
/// 「名字（teammate）」这种同义反复。
const DEFAULT_TEAMMATE_ROLE: &str = "teammate";

/// 队友行尾的角色徽标：空白与默认占位角色一律返回 `None`（不上屏）。
fn meaningful_teammate_role(role: &str) -> Option<&str> {
    let role = role.trim();
    (!role.is_empty() && !role.eq_ignore_ascii_case(DEFAULT_TEAMMATE_ROLE)).then_some(role)
}

fn teammate_elapsed(entry: &AgentRosterEntry) -> String {
    if is_teammate_running(entry) {
        entry
            .started_at_ms
            .map(jobs_panel::format_elapsed_ms)
            .unwrap_or_default()
    } else {
        match (entry.started_at_ms, entry.finished_at_ms) {
            (Some(started_at_ms), Some(finished_at_ms)) => {
                jobs_panel::format_elapsed_ms_between(started_at_ms, finished_at_ms)
            }
            _ => String::new(),
        }
    }
}

fn teammate_row(
    state: &TuiState,
    entry: &AgentRosterEntry,
    selection: RowSelection,
    current_session_id: &str,
    spinner_tick: usize,
) -> LayoutRow {
    let (glyph, status_label, status_style) = teammate_status_visual(entry, spinner_tick);
    let mut row = vec![
        Span::styled(glyph, status_style),
        Span::raw(" "),
        Span::styled(entry.name.clone(), select_body_style(selection)),
    ];
    if let Some(role) = meaningful_teammate_role(&entry.role) {
        row.push(Span::styled(format!("（{role}）"), style_muted()));
    }
    if let Some(model) = entry
        .model
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        let label = state.resolve_model_display_label(model);
        row.push(Span::styled(format!(" {label}"), style_faint()));
    }
    if entry.session_id.as_deref() == Some(current_session_id) {
        row.push(Span::styled(" [当前]", style_accent()));
    }
    if entry.status.eq_ignore_ascii_case("failed") {
        if let Some(error) = entry
            .last_error
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            row.push(Span::styled(
                format!(" · {}", format_user_facing_error_line(error)),
                style_danger(),
            ));
        } else {
            row.push(Span::styled(format!(" · {status_label}"), status_style));
        }
    } else {
        row.push(Span::styled(format!(" · {status_label}"), status_style));
    }
    let elapsed = teammate_elapsed(entry);
    let right = (!elapsed.is_empty()).then(|| Span::styled(elapsed, style_faint()));
    LayoutRow::with_right(row, right)
}

fn subagent_row(
    state: &TuiState,
    run: &SubagentViewRow,
    selection: RowSelection,
    current_session_id: &str,
    spinner_tick: usize,
) -> LayoutRow {
    use pony_agent_core::agent::orchestration::SubagentRunStatus;
    let (glyph, status_style) = match run.status {
        SubagentRunStatus::Failed => (GLYPH_CROSS, style_danger()),
        SubagentRunStatus::WaitingApproval => (GLYPH_PAUSED, style_warn()),
        SubagentRunStatus::Running => (agent_running_frame(spinner_tick), style_accent()),
        SubagentRunStatus::Completed => (GLYPH_CHECK, style_ink_soft()),
    };
    let text = if run.description.trim().is_empty() {
        "子智能体".to_string()
    } else {
        run.description.trim().to_string()
    };
    let mut row = vec![
        Span::styled(glyph, status_style),
        Span::raw(" "),
        Span::styled(text, select_body_style(selection)),
    ];
    if let Some(model) = run
        .model
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        let label = state.resolve_model_display_label(model);
        row.push(Span::styled(format!(" {label}"), style_faint()));
    }
    if run.session_id == current_session_id {
        row.push(Span::styled(" [当前]", style_accent()));
    }
    if matches!(run.status, SubagentRunStatus::Failed) {
        if let Some(error) = run
            .error
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            row.push(Span::styled(
                format!(" · {}", format_user_facing_error_line(error)),
                style_danger(),
            ));
        }
    }
    let elapsed = match run.status {
        SubagentRunStatus::Running => jobs_panel::format_elapsed_ms(run.started_at_ms),
        SubagentRunStatus::WaitingApproval => run
            .finished_at_ms
            .map(|ended_at_ms| jobs_panel::format_elapsed_ms_between(run.started_at_ms, ended_at_ms))
            .unwrap_or_default(),
        SubagentRunStatus::Completed | SubagentRunStatus::Failed => run
            .finished_at_ms
            .map(|ended_at_ms| jobs_panel::format_elapsed_ms_between(run.started_at_ms, ended_at_ms))
            .unwrap_or_default(),
    };
    let right = (!elapsed.is_empty()).then(|| Span::styled(elapsed, style_faint()));
    LayoutRow::with_right(row, right)
}

fn acp_row(delegate: &AcpDelegateRow, spinner_tick: usize) -> Row {
    let label = delegate
        .description
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map_or_else(|| last_path_segment(&delegate.cwd), str::to_string);
    vec![
        Span::styled(agent_running_frame(spinner_tick), style_accent()),
        Span::raw(" "),
        Span::styled(delegate.agent_id.clone(), style_muted()),
        Span::raw(" "),
        Span::styled(label, style_ink_soft()),
        Span::styled(" [外部进程 · 不可切入]", style_disabled()),
        Span::styled(" · 运行中", style_accent()),
    ]
}

/// `cwd` 末段目录名（无分隔符时回落原文）。
fn last_path_segment(path: &str) -> String {
    path.rsplit(['/', '\\'])
        .find(|segment| !segment.is_empty())
        .unwrap_or(path)
        .to_string()
}

fn select_body_style(selection: RowSelection) -> Style {
    if selection.is_selected() {
        style_ink()
            .bg(theme::SURFACE_SEL)
            .add_modifier(Modifier::BOLD)
    } else {
        style_ink()
    }
}

/// 给选中显示行铺满整行 `SURFACE_SEL` 底色（含左侧 `RAIL` 缩进与行尾补齐空格，零横向抖动）。
///
/// 在 `SURFACE_SEL` 底色上把极弱前景色 `theme::GHOST` 自动提亮至 `theme::MUTED`，保证选中行内
/// 快捷键提示、耗时与「空闲」状态仍清晰可读。
fn highlight_selected_line(line: Line<'static>, width: usize) -> Line<'static> {
    let current_width = line.width();
    let mut spans: Vec<Span<'static>> = line
        .spans
        .into_iter()
        .map(|span| {
            let mut style = span.style.bg(theme::SURFACE_SEL);
            if style.fg == Some(theme::GHOST) {
                style = style.fg(theme::MUTED);
            }
            Span::styled(span.content, style)
        })
        .collect();
    if width > current_width {
        spans.push(Span::styled(
            " ".repeat(width - current_width),
            Style::default().bg(theme::SURFACE_SEL),
        ));
    }
    Line::from(spans).style(Style::default().bg(theme::SURFACE_SEL))
}

// -----------------------------------------------------------------------------
// Jobs 页签
// -----------------------------------------------------------------------------

fn jobs_rows(state: &TuiState) -> Vec<Row> {
    let selected = state
        .task_center
        .as_ref()
        .map(|center| center.selected_index);
    jobs_panel::styled_lines(state, selected)
}

// -----------------------------------------------------------------------------
// 行装配（唯一真值）
// -----------------------------------------------------------------------------

/// 当前页签的排版行（未折行）：含可选右对齐尾部片段。
fn layout_rows(state: &TuiState) -> Vec<LayoutRow> {
    let Some(center) = state.task_center.as_ref() else {
        return Vec::new();
    };
    match center.tab {
        TaskCenterTab::Goal => goal_rows(state).into_iter().map(LayoutRow::plain).collect(),
        TaskCenterTab::Tasks => tasks_rows(state).into_iter().map(LayoutRow::plain).collect(),
        TaskCenterTab::Agents => agents_layout_rows(state),
        TaskCenterTab::Jobs => jobs_rows(state).into_iter().map(LayoutRow::plain).collect(),
    }
}

/// 当前页签的逻辑行（未折行，右对齐片段平铺为 `" · <right>"`）：供 `content_lines` 与既有单测使用。
pub(crate) fn rows(state: &TuiState) -> Vec<Row> {
    layout_rows(state)
        .into_iter()
        .map(LayoutRow::into_flat_row)
        .collect()
}

/// 逻辑行 → `(纯文本, 首片段样式)`：保持既有测试与 `task_center_lines` 导出可用。
pub fn content_lines(state: &TuiState) -> Vec<(String, Style)> {
    rows(state)
        .into_iter()
        .map(|row| {
            let text: String = row.iter().map(|span| span.content.as_ref()).collect();
            let style = row.first().map_or_else(style_ink, |span| span.style);
            (text, style)
        })
        .collect()
}

/// 把一条非空 `LayoutRow` 按 `body_width` 折行，并把 `right` 片段右对齐贴在最后一行末尾。
fn wrap_layout_row(row: LayoutRow, body_width: usize) -> Vec<Line<'static>> {
    let mut wrapped = if row.spans.is_empty() {
        Vec::new()
    } else {
        wrap_line(&Line::from(row.spans), body_width)
    };
    if let Some(right) = row.right.filter(|span| !span.content.is_empty()) {
        let right_w = right.width();
        let fits_last = wrapped
            .last()
            .is_some_and(|last| last.width() + 1 + right_w <= body_width);
        if fits_last {
            if let Some(last) = wrapped.last_mut() {
                let pad = body_width.saturating_sub(last.width() + right_w);
                last.spans.push(Span::raw(" ".repeat(pad)));
                last.spans.push(right);
            }
        } else {
            let pad = body_width.saturating_sub(right_w);
            let mut spans = Vec::with_capacity(2);
            if pad > 0 {
                spans.push(Span::raw(" ".repeat(pad)));
            }
            spans.push(right);
            wrapped.push(Line::from(spans));
        }
    }
    wrapped
}

// -----------------------------------------------------------------------------
// 折行与几何
// -----------------------------------------------------------------------------

/// 抽屉页签与内容之间的呼吸行数（没有它页签栏会贴住内容，读起来像内容的标题）。
const TAB_CONTENT_GAP: u16 = 1;

/// 固定开销（发丝线 1 + 页签 1 + 呼吸行）：布局与渲染共用的**唯一**口径。
const CHROME_ROWS: u16 = 2 + TAB_CONTENT_GAP;

/// 兼容口径下的内容宽度（既有单测用 `height(state, available)`，不传宽度）。
pub(crate) const DEFAULT_CONTENT_WIDTH: usize = 100;

/// 抽屉高度上限：正文区的 2/3（留 1/3 给最新消息），至少 4 行。
#[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
#[expect(clippy::cast_possible_truncation, reason = "领域数值范围受限（时间戳/长度/终端坐标），截断转换在契约边界内安全")]
fn height_cap(available_height: u16) -> u16 {
    let two_thirds = (u32::from(available_height) * 2 / 3) as u16;
    two_thirds.max(4)
}

/// 把逻辑行按 `width`（含 `RAIL` 前缀列）折行 → 渲染行。
///
/// 渲染（[`render`]）与高度（[`height_for_width`]）都从这里派生，
/// 保证「布局预留 N 行 == 实际画 N 行」。
pub(crate) fn build_lines(state: &TuiState, width: usize) -> Vec<Line<'static>> {
    build_lines_with_picks(state, width).0
}

/// 给内容行加 `RAIL` 前缀（左缩进与页签栏对齐）。
fn prefix_rail(line: Line<'static>) -> Line<'static> {
    let mut spans = vec![Span::raw(" ".repeat(RAIL))];
    spans.extend(line.spans);
    Line::from(spans)
}

/// 抽屉高度（渲染与布局共用的**唯一**口径）。
#[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
#[expect(clippy::cast_possible_truncation, reason = "领域数值范围受限（时间戳/长度/终端坐标），截断转换在契约边界内安全")]
pub(crate) fn height_for_width(state: &TuiState, available_height: u16, width: usize) -> u16 {
    if state.task_center.is_none() {
        return 0;
    }
    let cap = height_cap(available_height);
    let content = build_lines(state, width).len() as u16;
    (CHROME_ROWS + content.min(cap.saturating_sub(CHROME_ROWS).max(1))).min(cap)
}

/// 兼容包装：默认内容宽度下的抽屉高度（既有单测调用）。
pub fn height(state: &TuiState, available_height: u16) -> u16 {
    height_for_width(state, available_height, DEFAULT_CONTENT_WIDTH)
}

/// 选中条目在**折行后**内容序列中的起始行号（供 `↑↓` 自动滚动到可见）。
pub fn selection_line_offset(state: &TuiState, width: usize) -> Option<usize> {
    let center = state.task_center.as_ref()?;
    if !center.tab.has_selectable_rows() {
        return None;
    }
    let body_width = width.saturating_sub(RAIL).max(1);
    let target_row = selected_row_index(state)?;
    let mut offset = 0usize;
    for (index, row) in layout_rows(state).into_iter().enumerate() {
        if index == target_row {
            return Some(offset);
        }
        let wrapped = if row.is_empty() {
            1
        } else {
            wrap_layout_row(row, body_width).len()
        };
        offset += wrapped;
    }
    None
}

/// 选中条目对应的**逻辑行下标**（无选中/无行 ⇒ `None`）。
fn selected_row_index(state: &TuiState) -> Option<usize> {
    let center = state.task_center.as_ref()?;
    match center.tab {
        TaskCenterTab::Agents => agents_selected_row(state, center.selected_index),
        TaskCenterTab::Jobs => jobs_selected_row(state, center.selected_index),
        _ => None,
    }
}

/// Agents 页签：第 N 个可选条目对应的逻辑行下标。
fn agents_selected_row(state: &TuiState, selected: usize) -> Option<usize> {
    agents_layout(state)
        .into_iter()
        .position(|(_row, pick)| pick == Some(selected))
}

/// Jobs 页签：第 N 条作业对应的逻辑行下标（首行是统计行）。
fn jobs_selected_row(state: &TuiState, selected: usize) -> Option<usize> {
    let view = state.jobs_state.as_ref()?;
    if view.jobs.is_empty() {
        return None;
    }
    let index = 1 + selected; // 0 = 统计行
    (index <= view.jobs.len()).then_some(index)
}

// -----------------------------------------------------------------------------
// 渲染
// -----------------------------------------------------------------------------

/// 最近一帧渲染出的抽屉鼠标命中表（供开启鼠标捕获时左键切页签与选行/进入）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskCenterHitMap {
    /// 产出本命中表时的抽屉页签（防止重绘前陈旧命中表跨页签误触发）。
    pub tab: TaskCenterTab,
    /// 抽屉整体矩形。
    pub rect: Rect,
    /// 页签栏所在屏幕行号。
    pub tab_row_y: u16,
    /// 每个页签在屏幕上的半开列区间 `(tab, x_start, x_end)`。
    pub tabs: Vec<(TaskCenterTab, u16, u16)>,
    /// 可见内容区每个屏幕行对应的可选条目下标 `(screen_y, pick_index)`。
    pub row_picks: Vec<(u16, usize)>,
}

/// 抽屉鼠标点击命中结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TaskCenterClickHit {
    Tab(TaskCenterTab),
    Row(usize),
    InsideDrawer,
}

/// 判断屏幕坐标 `(x, y)` 是否命中抽屉页签、可选行或抽屉空白区域。
pub(crate) fn hit_test(hit_map: &TaskCenterHitMap, x: u16, y: u16) -> Option<TaskCenterClickHit> {
    let r = hit_map.rect;
    let x_end = r.x.saturating_add(r.width);
    let y_end = r.y.saturating_add(r.height);
    if r.width == 0 || r.height == 0 || x < r.x || x >= x_end || y < r.y || y >= y_end {
        return None;
    }
    if y == hit_map.tab_row_y {
        for &(tab, start, end) in &hit_map.tabs {
            if x >= start && x < end {
                return Some(TaskCenterClickHit::Tab(tab));
            }
        }
        return Some(TaskCenterClickHit::InsideDrawer);
    }
    for &(row_y, pick_idx) in &hit_map.row_picks {
        if row_y == y {
            return Some(TaskCenterClickHit::Row(pick_idx));
        }
    }
    Some(TaskCenterClickHit::InsideDrawer)
}

/// Jobs 页签历史兜底时的拾取口径：与 `history_jobs_lines` 逐行同长、**全 `None`**。
///
/// 历史作业不可打开详情，故不给任何可选下标；返回 `None` 表示「没有历史作业，走空态单行」。
fn history_jobs_picks(state: &TuiState) -> Option<Vec<Option<usize>>> {
    let jobs = state
        .history_snapshot
        .as_ref()
        .map(|snapshot| snapshot.jobs.len())
        .filter(|count| *count > 0)?;
    // 统计行 + 每条作业 + 空行 + 提示行。
    Some(vec![None; jobs + 3])
}

/// 每个逻辑行对应的可选条目下标（与 `agents_selected_row` / `jobs_selected_row` 口径完全一致）。
fn row_pick_indices(state: &TuiState) -> Vec<Option<usize>> {
    let Some(center) = state.task_center.as_ref() else {
        return Vec::new();
    };
    match center.tab {
        TaskCenterTab::Agents => agents_layout(state)
            .into_iter()
            .map(|(_row, pick)| pick)
            .collect(),
        TaskCenterTab::Jobs => {
            let Some(view) = state.jobs_state.as_ref() else {
                return history_jobs_picks(state).unwrap_or_else(|| vec![None]);
            };
            if view.jobs.is_empty() {
                return history_jobs_picks(state).unwrap_or_else(|| vec![None]);
            }
            let mut out = Vec::with_capacity(view.jobs.len() + 3);
            out.push(None); // 统计行
            for idx in 0..view.jobs.len() {
                out.push(Some(idx));
            }
            out.push(None); // 空行
            out.push(None); // 提示行
            out
        }
        _ => Vec::new(),
    }
}

/// 按宽度折行并返回每条显示行对应的可选条目下标（与 [`build_lines`] 同源折行）。
fn build_lines_with_picks(
    state: &TuiState,
    width: usize,
) -> (Vec<Line<'static>>, Vec<Option<usize>>) {
    let body_width = width.saturating_sub(RAIL).max(1);
    let selected = state
        .task_center
        .as_ref()
        .filter(|center| center.tab.has_selectable_rows())
        .map(|center| center.selected_index);
    let logical_rows = layout_rows(state);
    let picks = row_pick_indices(state);
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut line_picks: Vec<Option<usize>> = Vec::new();
    for (idx, row) in logical_rows.into_iter().enumerate() {
        let pick = picks.get(idx).copied().flatten();
        if row.is_empty() {
            lines.push(blank());
            line_picks.push(None);
            continue;
        }
        let is_selected_row = pick.is_some() && pick == selected;
        for wrapped in wrap_layout_row(row, body_width) {
            let rendered = prefix_rail(wrapped);
            lines.push(if is_selected_row {
                highlight_selected_line(rendered, width)
            } else {
                rendered
            });
            line_picks.push(pick);
        }
    }
    (lines, line_picks)
}

/// 渲染抽屉并返回本帧的鼠标命中表（供渲染层写入 `TuiState::last_drawer_hit_map`）。
pub(crate) fn render_with_hit_map(f: &mut Frame<'_>, rect: Rect, state: &TuiState) -> Option<TaskCenterHitMap> {
    let center = state.task_center.as_ref()?;
    if rect.height == 0 || rect.width == 0 {
        return None;
    }
    f.render_widget(ratatui::widgets::Clear, rect);
    let width = usize::from(rect.width);
    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(hairline(width));
    let (tab_line, tab_spans_x) = tab_bar_with_bounds(state, width, rect.x, rect.x.saturating_add(rect.width));
    lines.push(tab_line);
    for _ in 0..usize::from(TAB_CONTENT_GAP) {
        lines.push(blank());
    }

    let (content, line_picks) = build_lines_with_picks(state, width);
    let visible = usize::from(rect.height.saturating_sub(CHROME_ROWS));
    let max_scroll = content.len().saturating_sub(visible);
    let scroll = center.scroll.min(max_scroll);

    let mut row_picks = Vec::new();
    let content_start_y = rect.y.saturating_add(CHROME_ROWS);
    for (vis_idx, pick_opt) in line_picks.into_iter().skip(scroll).take(visible).enumerate() {
        if let Some(pick_idx) = pick_opt {
            if let Ok(offset_y) = u16::try_from(vis_idx) {
                row_picks.push((content_start_y.saturating_add(offset_y), pick_idx));
            }
        }
    }

    lines.extend(content.into_iter().skip(scroll).take(visible));
    f.render_widget(
        Paragraph::new(lines).style(Style::default().bg(theme::CANVAS)),
        rect,
    );

    Some(TaskCenterHitMap {
        tab: center.tab,
        rect,
        tab_row_y: rect.y.saturating_add(1),
        tabs: tab_spans_x,
        row_picks,
    })
}



/// 滚动步长：一次 3 行（与正文滚轮一致），并夹到内容末尾。
pub fn scroll_by(state: &mut TuiState, delta: isize) {
    if state.task_center.is_none() {
        return;
    }
    let total = build_lines(state, DEFAULT_CONTENT_WIDTH)
        .len()
        .saturating_sub(1);
    let Some(center) = state.task_center.as_mut() else {
        return;
    };
    let next = if delta >= 0 {
        center.scroll.saturating_add(delta.unsigned_abs()).min(total)
    } else {
        center.scroll.saturating_sub(delta.unsigned_abs())
    };
    center.scroll = next;
}

/// Tasks 页签徽标口径（与 [`tasks_rows`] 同源：live 优先，两源全空时回落 `history_snapshot`）。
fn tasks_badge_counts(state: &TuiState) -> Option<(usize, usize)> {
    let todos = state.todos_state.as_deref().unwrap_or(&[]);
    let team = state
        .task_board_state
        .as_ref()
        .map_or(&[][..], |board| board.tasks.as_slice());
    let (todos, team) = if !todos.is_empty() || !team.is_empty() {
        (todos, team)
    } else if let Some(snapshot) = state
        .history_snapshot
        .as_ref()
        .filter(|snapshot| snapshot.has_task_rows())
    {
        (snapshot.todos.as_slice(), snapshot.team_tasks.as_slice())
    } else {
        let done = state.task_glance.todos_done + state.task_glance.team_done;
        let total = state.task_glance.todos_total + state.task_glance.team_total;
        return (total > 0).then_some((done, total));
    };
    let total = todos.len() + team.len();
    if total == 0 {
        return None;
    }
    let done = todos
        .iter()
        .chain(team.iter())
        .filter(|task| task.status == TuiTaskStatus::Completed)
        .count();
    Some((done, total))
}

/// Agents 页签徽标口径（与 [`agents_layout`] 同源）：返回 `(running, listed_total)`。
///
/// - live 态：剔除宿主伪成员 `lead` 与「返回主会话」导航行，统计队友 + 子智能体 + ACP 委派；
/// - 历史态（live 三源全空时回落 `history_snapshot`）：历史进程均已结束，运行中恒为 `0`，
///   总数为历史队友 + 历史子智能体 + 历史 ACP 委派之和。
fn agents_badge_counts(state: &TuiState) -> Option<(usize, usize)> {
    if has_non_main_agent_sections(state) {
        let (teammates_running, teammates_total) = state
            .agent_roster_state
            .as_ref()
            .map_or((0, 0), |roster| {
                status_bar::count_teammate_running_and_total(&roster.entries)
            });
        let subagents_total = state.subagent_runs.len();
        let subagents_running = state
            .subagent_runs
            .iter()
            .filter(|run| run.is_running())
            .count();
        // 不变量：`AcpDelegateRow` 无状态字段，`state.acp_delegates` 由 `pony-acp` RAII 注册表
        // 仅保存当前活跃委派（结束即注销），故 live 态下 `acp_delegates` 全部处于运行中。
        let acp_total = state.acp_delegates.len();
        let total = teammates_total + subagents_total + acp_total;
        let running = teammates_running + subagents_running + acp_total;
        return (total > 0).then_some((running, total));
    }
    if let Some(snapshot) = state
        .history_snapshot
        .as_ref()
        .filter(|snapshot| snapshot.has_agent_rows())
    {
        let total = snapshot.teammates.len() + snapshot.subagents.len() + snapshot.acp.len();
        return (total > 0).then_some((0, total));
    }
    // 兜底：首次打开抽屉尚未拉取 `agent_roster_state` 或仅构造 `task_glance` 的测试路径。
    // 注：生产路径中 `sync_task_glance` 无条件写入 `state.subagent_runs`，故 `WaitingApproval`
    // 不会落入本分支造成重复计数；本分支仍恒满足 `running <= total`，且 `total == 0` 返回 `None`。
    let running = state.task_glance.agents_running
        + state.task_glance.subagents_running
        + state.task_glance.acp_running;
    let total =
        running + state.task_glance.agents_attention + state.task_glance.subagents_attention;
    (total > 0).then_some((running, total))
}

/// Jobs 页签徽标口径（与 [`jobs_panel::styled_lines`] 同源）：live 优先，空时回落 `history_snapshot`。
fn jobs_badge_count(state: &TuiState) -> Option<usize> {
    if let Some(view) = state
        .jobs_state
        .as_ref()
        .filter(|view| !view.jobs.is_empty())
    {
        return Some(view.jobs.len());
    }
    let jobs = state
        .history_snapshot
        .as_ref()
        .map(|snapshot| snapshot.jobs.as_slice())
        .filter(|jobs| !jobs.is_empty())?;
    Some(jobs.len())
}

pub(crate) fn tab_badge(state: &TuiState, tab: TaskCenterTab) -> Option<String> {
    match tab {
        TaskCenterTab::Goal => None,
        TaskCenterTab::Tasks => {
            let (done, total) = tasks_badge_counts(state)?;
            Some(format!("{done}/{total}"))
        }
        TaskCenterTab::Agents => {
            let (running, total) = agents_badge_counts(state)?;
            Some(format!("{running}/{total}"))
        }
        TaskCenterTab::Jobs => jobs_badge_count(state).map(|total| total.to_string()),
    }
}

/// 页签栏：`▸ Goal  Tasks 2/5  Agents 1/3  Jobs 2` + 右侧键位提示，同时返回每个页签的屏幕列区间。
fn tab_bar_with_bounds(
    state: &TuiState,
    width: usize,
    origin_x: u16,
    max_x: u16,
) -> (Line<'static>, Vec<(TaskCenterTab, u16, u16)>) {
    let Some(center) = state.task_center.as_ref() else {
        return (blank(), Vec::new());
    };
    let mut spans: Vec<Span<'static>> = vec![Span::raw(" ".repeat(RAIL))];
    let mut used = RAIL;
    let mut bounds: Vec<(TaskCenterTab, u16, u16)> = Vec::with_capacity(TaskCenterTab::ALL.len());
    for (index, tab) in TaskCenterTab::ALL.iter().enumerate() {
        if index > 0 {
            spans.push(Span::raw("  "));
            used += 2;
        }
        let tab_start_col = used;
        let selected = *tab == center.tab;
        let style = if selected {
            Style::default()
                .fg(theme::ACCENT)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme::MUTED)
        };
        let text = if selected {
            format!("▸ {}", tab.label())
        } else {
            format!("  {}", tab.label())
        };
        used += str_width(&text);
        spans.push(Span::styled(text, style));
        if let Some(badge) = tab_badge(state, *tab) {
            let badge_txt = format!(" {badge}");
            used += str_width(&badge_txt);
            let badge_style = if selected {
                Style::default().fg(theme::ACCENT_DIM)
            } else {
                Style::default().fg(theme::GHOST)
            };
            spans.push(Span::styled(badge_txt, badge_style));
        }
        let x_start = origin_x
            .saturating_add(u16::try_from(tab_start_col).unwrap_or(u16::MAX))
            .min(max_x);
        let x_end = origin_x
            .saturating_add(u16::try_from(used).unwrap_or(u16::MAX))
            .min(max_x);
        if x_end > x_start {
            bounds.push((*tab, x_start, x_end));
        }
    }
    let hint = "Tab 切页签 · ↑↓ 滚动 · Esc 关闭";
    let hint_w = str_width(hint);
    if used + hint_w + 2 <= width {
        spans.push(Span::raw(" ".repeat(width.saturating_sub(used + hint_w))));
        spans.push(Span::styled(hint, Style::default().fg(theme::GHOST)));
    }
    (Line::from(spans), bounds)
}
