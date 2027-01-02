//! 输入框下方**状态条**的唯一渲染真源：`任务摘要 | 提示·队列 | 模型·档位·权限`。
//!
//! 取代原有的两处时分轮播（`goal_banner_phase` 的 Goal/指标 6s/8s 交替、
//! `status_carousel_phase` 的模型/权限 3s/3s 交替）——轮播把「信息不足」伪装成
//! 「信息齐全」：用户看不到目标时会以为没有目标（见 ADR
//! `2026-11-17-tui-task-visibility-bottom-drawer`）。
//!
//! 纪律：
//! - **每类信息全屏恰好一处**：数值指标在 header 右槽，本行只承载任务摘要、提示/队列、模型与权限；
//! - **不做分时**：任何一段要么在场，要么因宽度让位（让位顺序固定，写在 [`status_line`] 里）；
//! - **无 emoji、语义配色**：任务摘要使用极简几何单宽图标（`◎ ◌ ‖ ✘ ◇ ✓ ◆ ◈`）并按当前 TUI
//!   主题色（`ACCENT / WARN / DANGER / MUTED / GHOST`）分层着色；
//! - 纯函数、无 `Frame`：本模块可无 TTY 单测。

use std::collections::HashSet;

use super::{AgentRosterEntry, TuiState, HostControlPlane, effective_host_session_id, team_task_list_for_session, tui_task_status_from_team_status, TuiTaskStatus, projection, agent_roster_state_for_session, InteractionMode, jobs_panel, acp_delegates_from_runtime, subagent_runs_from_runtime, task_center, Span, Style, theme, Modifier, SubSessionContext, str_width, ellipsize_width, faint, GoalPhase, GLYPH_PAUSED, GLYPH_BLOCKED, GLYPH_CHECK, char_width, should_render_status_notice, STATUS_NOTICE_TTL_MS, severity_style, system_message_severity, muted, truncate_width, queue_indicator_line, QUEUE_NOTICE_TTL_MS, RuntimeMode, queued_status_label, PermissionMode, Line, RAIL};

/// 常驻任务摘要的计数快照（由 `sync_task_glance` 刷新）。
///
/// 为什么不直接读 `task_board_state` / `agent_roster_state`：那两个字段是**面板生命周期**
/// 的状态（关闭面板时按既有契约清空），而摘要必须常驻；混用会让「关闭面板 ⇒ 摘要段消失」。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskGlance {
    /// 团队共享看板里未完成的任务数（pending + in_progress + blocked）。
    pub team_open: usize,
    /// 其中被阻塞的任务数（含显式 `blocked/failed` 状态与存在未完成 `blocked_by` 依赖的未完成任务）。
    pub team_blocked: usize,
    /// 团队看板已完成数。
    pub team_done: usize,
    /// 团队看板任务总数（已完成 + 未完成）。
    pub team_total: usize,
    /// 当前会话里未完成的 todo 数（pending + in_progress）。
    pub todos_open: usize,
    /// 当前会话 todo 已完成数。
    pub todos_done: usize,
    /// 当前会话 todo 总数。
    pub todos_total: usize,
    /// 正在跑（`driving` 且非 `failed`，不含宿主 `lead`）的队友数。
    pub agents_running: usize,
    /// 需要人看一眼的队友数（`failed`，不含宿主 `lead`）。
    pub agents_attention: usize,
    /// 正在跑的子智能体数（`subagent_runs` 中 `Running` 的条目）。
    pub subagents_running: usize,
    /// 失败的子智能体数。
    pub subagents_attention: usize,
    /// 正在跑的外部 ACP 委派数。
    pub acp_running: usize,
    /// 当前所在队友子会话对应的 target（用于防止切会话后误读陈旧队友状态快照）。
    pub active_teammate_target: Option<String>,
    /// 当前所在队友子会话的花名册状态（仅 `state.sub_session` 指向队友时由 `sync_task_glance` 刷新）。
    pub active_teammate_status: Option<String>,
    /// 当前所在队友子会话是否处于后台 `driving` 态。
    pub active_teammate_driving: bool,
}

/// 摘要刷新周期（毫秒）。
///
/// 事件循环每轮都调用 [`sync_task_glance`]（空闲 ~120ms / 流式 ~16ms 一次）。其中
/// `jobs::job_list()` **不是纯读**：`owned` 作业走 `child.try_wait()`，`promoted` 作业走
/// `ProcessManager::poll()` 并把增量输出追加进 ring buffer。按 16ms 刷新等于每秒 60 次系统调用
/// 与 60 次缓冲推进，既浪费 CPU 又扰动 `job_output` 的增量语义。故按固定周期节流，
/// `TuiState::last_glance_sync` 是唯一时间戳。
pub(crate) const GLANCE_REFRESH_MS: u64 = 500;


/// 队友在状态条与抽屉页签角标中的统一「运行中」判据（与 `failed`/`interrupted` 严格互斥）。
fn is_teammate_glance_running(entry: &AgentRosterEntry) -> bool {
    !entry.status.eq_ignore_ascii_case("failed")
        && !entry.status.eq_ignore_ascii_case("interrupted")
        && (entry.driving
            || entry.status.eq_ignore_ascii_case("running")
            || entry.status.eq_ignore_ascii_case("provisioning"))
}

/// 统计队友花名册的 `(running, attention)` 计数（与 `teammate_status_visual` 同口径，剔除宿主 `lead`）。
pub(crate) fn count_teammate_glance(entries: &[AgentRosterEntry]) -> (usize, usize) {
    let mut agents_running = 0usize;
    let mut agents_attention = 0usize;
    for entry in entries.iter().filter(|entry| entry.target != "lead") {
        if entry.status.eq_ignore_ascii_case("failed") {
            agents_attention += 1;
        } else if is_teammate_glance_running(entry) {
            agents_running += 1;
        }
    }
    (agents_running, agents_attention)
}

/// 单遍统计非 `lead` 队友的 `(running, total)`：与 [`count_teammate_glance`] 同源，结构上保证 `running <= total`。
pub(crate) fn count_teammate_running_and_total(entries: &[AgentRosterEntry]) -> (usize, usize) {
    let mut running = 0usize;
    let mut total = 0usize;
    for entry in entries.iter().filter(|entry| entry.target != "lead") {
        total += 1;
        if is_teammate_glance_running(entry) {
            running += 1;
        }
    }
    (running, total)
}

/// 刷新常驻任务摘要与抽屉 live 数据源：全部是**进程内**注册表（无网络、无 LLM、无磁盘）。
///
/// 与 `sync_tasks_from_store` / `sync_jobs_from_registry` 同一投影纪律：失败只写状态文案，
/// 不让既有快照瞬间归零。节流口径见 [`GLANCE_REFRESH_MS`]：作业起止最多延迟一个周期可见。
pub(crate) fn sync_task_glance(state: &mut TuiState, control_plane: &HostControlPlane) -> bool {
    if let Some(last) = state.last_glance_sync {
        if last.elapsed().as_millis() < u128::from(GLANCE_REFRESH_MS) {
            return false;
        }
    }
    state.last_glance_sync = Some(std::time::Instant::now());
    let prev_glance = state.task_glance.clone();
    let drawer_open = state.task_center.is_some();
    let bots_active = state.bots.mode == crate::tui::bots::ViewMode::Bots;
    let track_agents = drawer_open || bots_active;
    let prev_roster = track_agents
        .then(|| state.agent_roster_state.clone())
        .flatten();
    let prev_subagents = track_agents.then(|| state.subagent_runs.clone());
    let prev_acp = drawer_open.then(|| state.acp_delegates.clone());
    let prev_center = state.task_center.clone();

    // 团队视图归属**宿主会话**：进入队友/子代理子会话后仍看主会话的团队，不突然变空。
    let host = effective_host_session_id(state).to_string();

    match state.with_team_registry(|| team_task_list_for_session(&host)) {
        Ok(list) => {
            let resolved_ids: HashSet<&str> = list
                .tasks
                .iter()
                .filter(|task| {
                    tui_task_status_from_team_status(&task.status) == TuiTaskStatus::Completed
                        || projection::is_terminal_dropped_team_status(&task.status)
                })
                .map(|task| task.task_id.as_str())
                .collect();
            let mut open = 0usize;
            let mut blocked = 0usize;
            let mut done = 0usize;
            let mut active_total = 0usize;
            for task in &list.tasks {
                if projection::is_terminal_dropped_team_status(&task.status) {
                    continue;
                }
                active_total += 1;
                match tui_task_status_from_team_status(&task.status) {
                    TuiTaskStatus::Completed => done += 1,
                    TuiTaskStatus::Blocked => {
                        open += 1;
                        blocked += 1;
                    }
                    TuiTaskStatus::Pending | TuiTaskStatus::InProgress => {
                        open += 1;
                        let has_unresolved_dep = task
                            .blocked_by
                            .iter()
                            .any(|dep| !resolved_ids.contains(dep.as_str()));
                        if has_unresolved_dep {
                            blocked += 1;
                        }
                    }
                }
            }
            state.task_glance.team_open = open;
            state.task_glance.team_blocked = blocked;
            state.task_glance.team_done = done;
            state.task_glance.team_total = active_total;
        }
        Err(error) => state.status_text = format!("任务同步失败: {error}"),
    }

    // 抽屉 live 数据源（会话 todo + plan 状态 + 团队任务）：统一只同步一次，避免同周期重复读取。
    projection::sync_drawer_live_sources(state, control_plane);
    // 本会话 todo：与团队任务合并计入「✓ 任务 x/x」。
    // 归属口径与抽屉一致——todo 按**当前会话**取（`sync_todos_from_store` 已按 session 过滤），
    // 团队看板按**宿主会话**取（子会话里仍看主会话的团队，不突然变空）。
    let (todos_open, todos_done) = state.todos_state.as_ref().map_or((0, 0), |todos| {
        let done = todos
            .iter()
            .filter(|task| task.status == TuiTaskStatus::Completed)
            .count();
        (todos.len() - done, done)
    });
    state.task_glance.todos_open = todos_open;
    state.task_glance.todos_done = todos_done;
    state.task_glance.todos_total = state.todos_state.as_ref().map_or(0, Vec::len);

    // 队友名册：剔除宿主 `lead`（与 Agents 页签口径一致），且 `failed` 条目不重复计入 running。
    let roster = state.with_team_registry(|| agent_roster_state_for_session(&host));
    let (agents_running, agents_attention) = count_teammate_glance(&roster.entries);
    state.task_glance.agents_running = agents_running;
    state.task_glance.agents_attention = agents_attention;
    if let Some(sub) = state.sub_session.as_ref() {
        if let Some(entry) = roster.entries.iter().find(|e| e.target == sub.target) {
            state.task_glance.active_teammate_target = Some(entry.target.clone());
            state.task_glance.active_teammate_status = Some(entry.status.clone());
            state.task_glance.active_teammate_driving = entry.driving;
        } else {
            state.task_glance.active_teammate_target = None;
            state.task_glance.active_teammate_status = None;
            state.task_glance.active_teammate_driving = false;
        }
    } else {
        state.task_glance.active_teammate_target = None;
        state.task_glance.active_teammate_status = None;
        state.task_glance.active_teammate_driving = false;
    }
    if (state.task_center.is_some() || state.bots.mode == crate::tui::bots::ViewMode::Bots) && state.mode != InteractionMode::AgentRoster {
        state.agent_roster_state = Some(roster);
    }

    jobs_panel::sync_jobs_from_registry(state);
    let job_detail_dirty = jobs_panel::refresh_job_detail(state);
    // Agents 页签的「ACP 委派」「子智能体」分区：与名册同周期刷新（进程内、无网络）。
    state.acp_delegates = acp_delegates_from_runtime(&host);
    state.subagent_runs = state.with_team_registry(|| subagent_runs_from_runtime(&host));
    state.task_glance.subagents_running =
        state.subagent_runs.iter().filter(|run| run.is_running()).count();
    state.task_glance.subagents_attention = state
        .subagent_runs
        .iter()
        .filter(|run| run.needs_attention())
        .count();
    state.task_glance.acp_running = state.acp_delegates.len();
    if state
        .task_center
        .as_ref()
        .is_some_and(|center| center.tab.has_selectable_rows())
    {
        let count = task_center::selectable_count(state);
        let mut clamped = false;
        if let Some(center) = state.task_center.as_mut() {
            if count == 0 {
                if center.selected_index != 0 {
                    center.selected_index = 0;
                    clamped = true;
                }
                if clamped && center.scroll != 0 {
                    center.scroll = 0;
                }
            } else if center.selected_index >= count {
                center.selected_index = count - 1;
                clamped = true;
            }
        }
        if clamped && count > 0 {
            let width = state.last_chat_rect.map_or(
                task_center::DEFAULT_CONTENT_WIDTH,
                |rect| usize::from(rect.width),
            );
            if let Some(offset) = task_center::selection_line_offset(state, width) {
                let visible = state
                    .last_drawer_height
                    .map_or(0, usize::from)
                    .saturating_sub(3)
                    .max(1);
                if let Some(center) = state.task_center.as_mut() {
                    if offset < center.scroll {
                        center.scroll = offset;
                    } else if offset + 1 > center.scroll + visible {
                        center.scroll = offset + 1 - visible;
                    }
                }
            }
        }
    }

    // goal 的安全刷新：只认 `Ok`（瞬时错误不得清横幅），与「打开抽屉」的全量同步区分开。
    projection::sync_goal_state_lossless(state);
    let glance_changed = state.task_glance != prev_glance;
    let bots_agents_changed = bots_active
        && (state.agent_roster_state != prev_roster
            || prev_subagents.as_ref() != Some(&state.subagent_runs));
    let drawer_changed = drawer_open
        && (state.agent_roster_state != prev_roster
            || prev_subagents.as_ref() != Some(&state.subagent_runs)
            || prev_acp.as_ref() != Some(&state.acp_delegates)
            || state.task_center != prev_center);
    job_detail_dirty || glance_changed || drawer_changed || bots_agents_changed
}

type StyledSegment = Vec<Span<'static>>;

fn style_muted() -> Style {
    Style::default().fg(theme::MUTED)
}

fn style_accent() -> Style {
    Style::default().fg(theme::ACCENT)
}

/// 勾选/完成标记（[`GLYPH_CHECK`]，含 VS15 强制文本呈现）专用：恒灰（token 见 `theme::CHECK`）。
fn style_check() -> Style {
    Style::default().fg(theme::CHECK)
}

fn style_accent_dim() -> Style {
    Style::default().fg(theme::ACCENT_DIM)
}

fn style_warn() -> Style {
    Style::default().fg(theme::WARN)
}

fn style_danger() -> Style {
    Style::default().fg(theme::DANGER)
}

fn style_bold(style: Style) -> Style {
    style.add_modifier(Modifier::BOLD)
}

const SUB_PILL_TEXT: &str = " » 子智能体 ";
const SUB_PILL_WIDTH: usize = 12;

fn sub_session_hint_text(hint_tier: u8) -> &'static str {
    match hint_tier {
        0 => "Ctrl+↑ 返回主会话 · Ctrl+←/→ 切换",
        1 => "Ctrl+↑ 主会话 · Ctrl+←/→",
        2 => "Ctrl+↑ 返回",
        _ => "",
    }
}

/// 子会话（子智能体 / 队友）当前运行态视觉：决定左槽 ` » 子智能体 ` 低饱和胶囊配色与可选状态标签。
///
/// 优先级：
/// - 子智能体：`WaitingApproval` > `Running` > 本视口追问流式(`is_streaming || turn_in_flight`) > `Failed` / `Completed`；
/// - 队友：本视口流式 > 花名册实时状态（`agent_roster_state` 优先，抽屉关闭时回退 `task_glance` 快照）。
fn sub_session_status_visual(state: &TuiState) -> (Style, Option<(&'static str, Style)>) {
    use pony_agent_core::agent::orchestration::SubagentRunStatus;
    let pill = |fg: ratatui::style::Color, bg: ratatui::style::Color| {
        style_bold(Style::default().fg(fg).bg(bg))
    };
    if let Some(run) = state
        .subagent_runs
        .iter()
        .find(|row| row.session_id == state.session_id)
    {
        return match (run.status, state.is_streaming || state.turn_in_flight) {
            (SubagentRunStatus::WaitingApproval, _) => (
                pill(theme::WARN, theme::SUB_PILL_WARN_BG),
                Some(("待审批", style_warn())),
            ),
            (SubagentRunStatus::Running, _)
            | (SubagentRunStatus::Failed | SubagentRunStatus::Completed, true) => (
                pill(theme::ACCENT, theme::SUB_PILL_BG),
                Some(("运行中", style_accent())),
            ),
            (SubagentRunStatus::Failed, false) => (
                pill(theme::DANGER, theme::SUB_PILL_DANGER_BG),
                Some(("失败", style_danger())),
            ),
            (SubagentRunStatus::Completed, false) => (
                pill(theme::INK_SOFT, theme::SURFACE_SEL),
                Some(("已完成", style_check())),
            ),
        };
    }
    if state.is_streaming || state.turn_in_flight {
        return (
            pill(theme::ACCENT, theme::SUB_PILL_BG),
            Some(("运行中", style_accent())),
        );
    }
    let teammate_status: Option<(&str, bool)> = state.sub_session.as_ref().and_then(|sub| {
        state
            .agent_roster_state
            .as_ref()
            .and_then(|roster| roster.entries.iter().find(|e| e.target == sub.target))
            .map(|entry| (entry.status.as_str(), entry.driving))
            .or_else(|| {
                (state.task_glance.active_teammate_target.as_deref() == Some(sub.target.as_str()))
                    .then(|| {
                        state
                            .task_glance
                            .active_teammate_status
                            .as_deref()
                            .map(|status| (status, state.task_glance.active_teammate_driving))
                    })
                    .flatten()
            })
    });
    if let Some((status, driving)) = teammate_status {
        if status.eq_ignore_ascii_case("failed") {
            return (
                pill(theme::DANGER, theme::SUB_PILL_DANGER_BG),
                Some(("失败", style_danger())),
            );
        }
        if status.eq_ignore_ascii_case("interrupted") {
            return (
                pill(theme::WARN, theme::SUB_PILL_WARN_BG),
                Some(("已中断", style_warn())),
            );
        }
        if driving
            || status.eq_ignore_ascii_case("running")
            || status.eq_ignore_ascii_case("provisioning")
        {
            return (
                pill(theme::ACCENT, theme::SUB_PILL_BG),
                Some(("运行中", style_accent())),
            );
        }
    }
    (pill(theme::ACCENT, theme::SUB_PILL_BG), None)
}

/// 子会话底栏左槽：替代主会话任务摘要，以低饱和胶囊 ` » 子智能体 ` 起排，
/// 展示当前子智能体/队友身份、实时状态与快捷键提醒。
///
/// 当 `max_left_width` 给定且总宽超限时，优先保留胶囊、实时状态标签与当前档位快捷键，
/// 仅对名称/详情段做 `ellipsize_width` 截断，避免长描述把 `待审批`/`失败` 与 `Ctrl+↑` 挤掉。
fn sub_session_status_spans(
    state: &TuiState,
    context: &SubSessionContext,
    hint_tier: u8,
    max_left_width: Option<usize>,
) -> Vec<Span<'static>> {
    let raw_detail = super::projection::sub_session_detail_text(context);
    let (pill_style, status_tag) = sub_session_status_visual(state);
    let hint = sub_session_hint_text(hint_tier);

    let status_w = status_tag.map_or(0, |(label, _)| 3 + str_width(label));
    let hint_w = if hint.is_empty() { 0 } else { 3 + str_width(hint) };
    let fixed_w = SUB_PILL_WIDTH + status_w + hint_w;

    let detail = if let Some(budget) = max_left_width {
        if budget > fixed_w + 1 {
            ellipsize_width(&raw_detail, budget - fixed_w - 1)
        } else {
            String::new()
        }
    } else {
        raw_detail
    };

    let mut spans = vec![Span::styled(SUB_PILL_TEXT, pill_style)];
    if !detail.is_empty() {
        spans.push(Span::raw(" "));
        spans.push(Span::styled(detail, style_muted()));
    }
    if let Some((label, label_style)) = status_tag {
        spans.push(Span::styled(" · ", style_sep()));
        spans.push(Span::styled(label, label_style));
    }
    if !hint.is_empty() {
        spans.push(Span::styled(" · ", style_sep()));
        spans.push(Span::styled(hint, faint()));
    }
    spans
}

fn style_sep() -> Style {
    Style::default().fg(theme::GHOST)
}

/// Goal 摘要段：`{状态图标} 目标`（无 emoji，图标带语义色）。
///
/// 只报**状态**，不报轮次：轮次属于抽屉 Goal 页签（那里有空间写 `2/5 轮`），
/// 常驻底栏多一个数字只会挤占宽度，且在目标卡住时被读成「进度」。
/// 图标：`◎` 进行中 / `◌` 续轮未在跑 / `‖` 已暂停 / `✘` 已阻塞；完成态隐藏。
fn goal_segment(state: &TuiState) -> Option<StyledSegment> {
    let goal = state.goal_state.as_ref()?;
    let (glyph, glyph_style) = match goal.phase {
        GoalPhase::Completed => return None,
        GoalPhase::Active => {
            if state.goal_rounds_stopped.is_some() {
                ("◌", style_warn())
            } else {
                ("◎", style_accent())
            }
        }
        GoalPhase::Paused => (GLYPH_PAUSED, style_muted()),
        GoalPhase::Blocked => (GLYPH_BLOCKED, style_danger()),
    };
    Some(vec![
        Span::styled(glyph, glyph_style),
        Span::styled(" 目标", style_muted()),
    ])
}

/// Plan 模式标识段：**只在模式激活时**出现，且不带任何数字（`◇ Plan 模式`）。
fn plan_segment(state: &TuiState) -> Option<StyledSegment> {
    let marker = state.plan_state.as_ref()?.marker()?;
    if let Some(rest) = marker.strip_prefix("◇") {
        Some(vec![
            Span::styled("◇", style_warn()),
            Span::styled(rest.to_string(), style_muted()),
        ])
    } else {
        Some(vec![Span::styled(marker.to_string(), style_warn())])
    }
}

/// 任务摘要段：`✓ 任务 {done}/{total}`（有阻塞补 ` (!N)`），全部完成时隐藏。
///
/// 合并本会话 todo 与团队任务的**已完成/总数**：两者是不同数据源，相加不重复计数。
/// 语法与抽屉 Tasks 页签的 `done/total` 一致。
fn tasks_segment(glance: &TaskGlance) -> Option<StyledSegment> {
    let done = glance.todos_done + glance.team_done;
    let total = glance.todos_total + glance.team_total;
    if total == 0 || done >= total {
        return None;
    }
    let mut spans = vec![
        Span::styled(GLYPH_CHECK, style_check()),
        Span::styled(format!(" 任务 {done}/{total}"), style_muted()),
    ];
    if glance.team_blocked > 0 {
        spans.push(Span::styled(
            format!(" (!{})", glance.team_blocked),
            style_danger(),
        ));
    }
    Some(spans)
}

/// 智能体摘要段：`◆ 智能体 {running}` / `◆ 智能体 !{attention}` / `◆ 智能体 {running} (!{attention})`。
///
/// 合并三类运行态：Teammate driving（非 failed、非 lead）+ 运行中子代理 + 活跃 ACP 委派；
/// 需关注数取 failed Teammate + failed 子代理。
fn agents_segment(glance: &TaskGlance) -> Option<StyledSegment> {
    let running = glance.agents_running + glance.subagents_running + glance.acp_running;
    let attention = glance.agents_attention + glance.subagents_attention;
    match (running, attention) {
        (0, 0) => None,
        (running, 0) => Some(vec![
            Span::styled("◆", style_accent()),
            Span::styled(format!(" 智能体 {running}"), style_muted()),
        ]),
        (0, attention) => Some(vec![
            Span::styled("◆", style_danger()),
            Span::styled(" 智能体 ", style_muted()),
            Span::styled(format!("!{attention}"), style_danger()),
        ]),
        (running, attention) => Some(vec![
            Span::styled("◆", style_accent()),
            Span::styled(format!(" 智能体 {running}"), style_muted()),
            Span::styled(format!(" (!{attention})"), style_danger()),
        ]),
    }
}

/// 是否存在运行中的后台作业（供事件循环时钟驱动门复用，空闲期也能推进低频微动效）。
pub(crate) fn has_running_background_jobs(state: &TuiState) -> bool {
    state
        .jobs_state
        .as_ref()
        .is_some_and(|view| view.counts().0 > 0)
}

/// 后台运行中图标的同族几何轻呼吸：`◈`（ACCENT）↔ `◇`（ACCENT_DIM）。
///
/// 流式期 `spinner_tick` 为 160ms 档，这里做 3 倍分频（~480ms/拍），与空闲期 450ms 呼吸节拍对齐，
/// 避免主对话流式输出时底栏后台图标突然加速闪烁。
fn jobs_running_glyph(state: &TuiState) -> (&'static str, Style) {
    let phase = if state.is_streaming {
        (state.spinner_tick / 3) % 2
    } else {
        state.spinner_tick % 2
    };
    if phase == 0 {
        ("◈", style_accent())
    } else {
        ("◇", style_accent_dim())
    }
}

/// 后台任务摘要段：`◈ 后台 {running}` / `◈ 后台 !{attention}` / `◈ 后台 {running} (!{attention})`。
///
/// 运行中图标使用低频几何呼吸（`◈` ↔ `◇`）；纯异常态保持静态红 `◈`。
/// 与智能体、任务段保持统一计数语法（不再使用与段分隔符冲突的 `1·✘1` 或易误读为乘号的 `✕N`）。
/// 只统计当前会话归属的作业（契约 B012，`jobs_state` 已按 `state.session_id` 过滤）。
fn jobs_segment(state: &TuiState) -> Option<StyledSegment> {
    let view = state.jobs_state.as_ref()?;
    let (running, attention) = view.counts();
    match (running, attention) {
        (0, 0) => None,
        (running, 0) => {
            let (glyph, glyph_style) = jobs_running_glyph(state);
            Some(vec![
                Span::styled(glyph, glyph_style),
                Span::styled(format!(" 后台 {running}"), style_muted()),
            ])
        }
        (0, attention) => Some(vec![
            Span::styled("◈", style_danger()),
            Span::styled(" 后台 ", style_muted()),
            Span::styled(format!("!{attention}"), style_danger()),
        ]),
        (running, attention) => {
            let (glyph, glyph_style) = jobs_running_glyph(state);
            Some(vec![
                Span::styled(glyph, glyph_style),
                Span::styled(format!(" 后台 {running}"), style_muted()),
                Span::styled(format!(" (!{attention})"), style_danger()),
            ])
        }
    }
}

/// 拼装任务摘要的全部带样式分段（纯文本投影 [`task_summary`] 与渲染 [`status_line`] 共用唯一真源）。
fn task_summary_spans(state: &TuiState) -> Vec<Span<'static>> {
    let mut segments: Vec<StyledSegment> = Vec::new();
    if let Some(segment) = goal_segment(state) {
        segments.push(segment);
    }
    if let Some(segment) = plan_segment(state) {
        segments.push(segment);
    }
    if let Some(segment) = tasks_segment(&state.task_glance) {
        segments.push(segment);
    }
    if let Some(segment) = agents_segment(&state.task_glance) {
        segments.push(segment);
    }
    if let Some(segment) = jobs_segment(state) {
        segments.push(segment);
    }
    let mut out: Vec<Span<'static>> = Vec::new();
    for (index, segment) in segments.into_iter().enumerate() {
        if index > 0 {
            out.push(Span::styled(" · ", style_sep()));
        }
        out.extend(segment);
    }
    out
}

/// 任务摘要段（左槽纯文本投影）：按固定顺序拼装，任何一段为空即整段省略。
pub fn task_summary(state: &TuiState) -> Option<String> {
    let spans = task_summary_spans(state);
    if spans.is_empty() {
        None
    } else {
        Some(
            spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>(),
        )
    }
}

fn spans_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(|span| str_width(&span.content)).sum()
}

/// 按显示宽度截断带样式的 Span 列表，超出时在末尾追加 `…`（保留各段原有配色）。
fn ellipsize_spans(spans: &[Span<'static>], max_width: usize) -> Vec<Span<'static>> {
    if spans_width(spans) <= max_width {
        return spans.to_vec();
    }
    if max_width == 0 {
        return Vec::new();
    }
    if max_width == 1 {
        return vec![Span::styled("…", style_muted())];
    }
    let limit = max_width - 1;
    let mut used = 0usize;
    let mut out: Vec<Span<'static>> = Vec::new();
    let mut ellipsis_style = style_muted();
    'outer: for span in spans {
        let mut buf = String::new();
        for ch in span.content.chars() {
            let w = char_width(ch);
            if used + w > limit {
                if !buf.is_empty() {
                    out.push(Span::styled(buf, span.style));
                }
                if span.style.bg.is_some() {
                    ellipsis_style = span.style;
                }
                break 'outer;
            }
            buf.push(ch);
            used += w;
        }
        if !buf.is_empty() {
            out.push(Span::styled(buf, span.style));
        }
    }
    out.push(Span::styled("…", ellipsis_style));
    out
}

/// 中槽：一次性提示（TTL 内、非流式）优先，其次排队反馈。
///
/// `max_width` 由 `status_line` 根据当前终端宽度与左右槽占位动态计算（下限 34 列），
/// 使宽屏（如 120 列）可完整显示子会话切换/拦截等提示，窄屏仍按既定优先级让位。
const MIDDLE_MIN_BUDGET: usize = 34;

/// Layer 3：已降级为后台待答态的提问在状态栏中槽持续展示非阻塞徽标（流式期与空闲期均可见）；
/// 若同时存在排队消息，合并展示排队条数，避免排队状态被隐藏。
pub(crate) fn minimized_pending_ask_badge(state: &TuiState) -> Option<String> {
    let has_minimized_ask = state.mode != InteractionMode::AskUserQuestion
        && state
            .pending_request
            .as_ref()
            .is_some_and(|handle| !handle.is_approval)
        && state
            .ask_user_state
            .as_ref()
            .is_some_and(crate::tui::AskUserState::is_minimized);
    if !has_minimized_ask {
        return None;
    }
    let queued = state.queued_count();
    if queued > 0 {
        Some(format!("待答提问 · 排队 {queued} 条 · Alt+A 唤回"))
    } else {
        Some("待答提问 · Alt+A 唤回".to_string())
    }
}

#[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
#[expect(clippy::cast_possible_truncation, reason = "领域数值范围受限（时间戳/长度/终端坐标），截断转换在契约边界内安全")]
fn middle_segment(state: &TuiState, max_width: usize) -> Option<(String, Style)> {
    let notice = state
        .status_notice
        .as_ref()
        .filter(|(_, at)| {
            should_render_status_notice(
                state.is_streaming,
                at.elapsed().as_millis() as u64,
                STATUS_NOTICE_TTL_MS,
            )
        })
        .and_then(|(notice, _)| {
            let style = severity_style(system_message_severity(notice), muted());
            let trimmed = truncate_width(notice, max_width);
            (!trimmed.is_empty()).then_some((trimmed, style))
        });
    if notice.is_some() {
        return notice;
    }
    if let Some(badge) = minimized_pending_ask_badge(state) {
        let trimmed = truncate_width(&badge, max_width);
        if !trimmed.is_empty() {
            return Some((trimmed, Style::default().fg(theme::WARN)));
        }
    }
    let queued = state.queued_count();
    queue_indicator_line(
        queued,
        state
            .queue_notice
            .as_ref()
            .filter(|(_, at)| at.elapsed().as_millis() as u64 <= QUEUE_NOTICE_TTL_MS)
            .map(|(text, _)| text.as_str()),
        state.is_streaming,
        matches!(state.runtime_mode, RuntimeMode::ExecutingTool(_)),
    )
    .and_then(|indicator| truncate_queue_indicator(&indicator, queued, max_width))
    .map(|indicator| (indicator, Style::default().fg(theme::GHOST)))
}

/// 中槽队列段裁剪：复用 `queue_indicator_line` 的唯一拼接产出；当 `notice · 排队 N 条`
/// 超宽时优先裁剪前缀 notice、保留尾部排队计数，且永不返回空串。
fn truncate_queue_indicator(indicator: &str, queued: usize, max_width: usize) -> Option<String> {
    if str_width(indicator) <= max_width {
        return (!indicator.is_empty()).then(|| indicator.to_string());
    }
    if let Some(count_label) = queued_status_label(queued) {
        let suffix = format!(" · {count_label}");
        if let Some(notice_prefix) = indicator.strip_suffix(&suffix) {
            let suffix_w = str_width(&suffix);
            let out = if max_width > suffix_w + 4 {
                format!("{}{suffix}", truncate_width(notice_prefix, max_width - suffix_w))
            } else {
                truncate_width(&count_label, max_width)
            };
            return (!out.is_empty()).then_some(out);
        }
    }
    let out = truncate_width(indicator, max_width);
    (!out.is_empty()).then_some(out)
}

/// 右槽候选段（顺序 = 保留优先级）：模型 · 档位 → 权限 · 级别。
///
/// 与旧实现不同：两者**同时**在场，不再 3s/3s 交替；宽度不足时先丢权限。
fn identity_segments(state: &TuiState) -> Vec<(String, Style)> {
    let model_label = state.resolve_model_display_label(&state.model);
    let model = match state.reasoning_effort {
        Some(_) => format!("{} · {}", model_label, state.reasoning_effort_label()),
        None => model_label,
    };
    let (perm_text, perm_style) = match state.permission_mode {
        PermissionMode::ReadOnly => ("模式 · 规划".to_string(), Style::default().fg(theme::WARN)),
        PermissionMode::WorkspaceWrite => {
            ("模式 · 审批".to_string(), Style::default().fg(theme::MUTED))
        }
        PermissionMode::FullAccess => (
            "模式 · 自动".to_string(),
            Style::default().fg(theme::ACCENT),
        ),
    };
    vec![
        (model, Style::default().fg(theme::GHOST)),
        (perm_text, perm_style),
    ]
}

/// 状态条整行：左 = 主会话任务摘要（处于子智能体/队友会话时替换为子会话胶囊、实时状态与快捷键提醒），
/// 中 = 提示/队列，右 = 模型·档位 + 权限。
///
/// 让位顺序（宽度从紧到宽）：
/// - 主会话：**右槽权限 → 中槽 → 左槽摘要 → 压缩模型**；
/// - 子会话：**右槽权限 → 渐进压缩静态快捷键提醒（保留中槽瞬时提示/队列）→ 按剩余宽度仅截断名称保留状态与 `Ctrl+↑` → 丢弃中槽并重算快捷键 → 极窄屏优先保留完整胶囊让位模型**。
#[expect(clippy::needless_continue, reason = "显式 continue 标注循环跳过分支以增强控制流可读性")]
pub fn status_line(state: &TuiState, width: usize) -> Line<'static> {
    if width == 0 {
        return Line::default();
    }
    let rail = RAIL.min(width);
    let content = width.saturating_sub(rail);
    let sep = " · ";
    let sep_w = str_width(sep);

    let sub_session_ctx = state.sub_session.as_ref();
    let mut sub_hint_tier: u8 = 0;
    let mut sub_detail_capped = false;
    let mut summary = if let Some(ctx) = sub_session_ctx {
        Some(sub_session_status_spans(state, ctx, sub_hint_tier, None))
    } else {
        let summary_spans = task_summary_spans(state);
        (!summary_spans.is_empty()).then_some(summary_spans)
    };
    let mut identity = identity_segments(state);

    let identity_width = |segments: &[(String, Style)]| -> usize {
        segments.iter().map(|(text, _)| str_width(text)).sum::<usize>()
            + sep_w * segments.len().saturating_sub(1)
    };

    // 动态中槽预算：宽屏下用足左右槽之间的真实剩余空间（避免 34 列过早半词截断）；
    // 子会话以精简核心宽度（不含冗长静态快捷键）估算，确保 120 列下操作提示与排队计数可读。
    let initial_left_w = if let Some(ctx) = sub_session_ctx {
        spans_width(&sub_session_status_spans(state, ctx, 3, None))
    } else {
        summary.as_ref().map_or(0, |spans| spans_width(spans))
    };
    let initial_right_w = identity_width(&identity);
    let middle_overhead = rail
        + initial_left_w
        + if initial_left_w > 0 { sep_w } else { 0 }
        + initial_right_w
        + usize::from(initial_right_w > 0);
    let middle_budget = width
        .saturating_sub(middle_overhead)
        .max(MIDDLE_MIN_BUDGET);
    let mut middle = middle_segment(state, middle_budget);

    // 让位循环：`right_gap` 与下方渲染的右槽留白保持同口径，杜绝精确边界溢出。
    loop {
        let left_w = summary.as_ref().map_or(0, |spans| spans_width(spans));
        let mid_w = middle.as_ref().map_or(0, |(text, _)| str_width(text));
        let right_w = identity_width(&identity);
        let gaps = if left_w > 0 && mid_w > 0 { sep_w } else { 0 };
        let right_gap = usize::from((left_w > 0 || mid_w > 0) && right_w > 0);
        if rail + left_w + mid_w + right_w + gaps + right_gap <= width {
            break;
        }
        if identity.len() > 1 {
            identity.pop();
        } else if let Some(ctx) = sub_session_ctx {
            let available_for_left = width.saturating_sub(
                rail + mid_w + right_w + sep_w * usize::from(mid_w > 0) + usize::from(right_w > 0),
            );
            // 1) 优先压缩静态快捷键，尽量让活跃中槽提示/排队计数与子会话身份共存；
            //    到 tier=2（`Ctrl+↑ 返回`）且名称超长时，先尝试仅截断名称段保留状态标签与返回键。
            if sub_hint_tier < 2 {
                sub_hint_tier += 1;
                sub_detail_capped = false;
                summary = Some(sub_session_status_spans(state, ctx, sub_hint_tier, None));
                continue;
            }
            if sub_hint_tier == 2 && !sub_detail_capped {
                let (_, status_tag) = sub_session_status_visual(state);
                let status_w = status_tag.map_or(0, |(label, _)| 3 + str_width(label));
                let hint_w = 3 + str_width(sub_session_hint_text(2));
                let min_tier2 = SUB_PILL_WIDTH + status_w + hint_w + 1 + 8;
                if available_for_left >= min_tier2 {
                    sub_detail_capped = true;
                    summary = Some(sub_session_status_spans(
                        state,
                        ctx,
                        2,
                        Some(available_for_left),
                    ));
                    continue;
                }
            }
            if sub_hint_tier < 3 {
                sub_hint_tier = 3;
                sub_detail_capped = false;
                summary = Some(sub_session_status_spans(state, ctx, 3, None));
                continue;
            }
            if sub_hint_tier == 3 && !sub_detail_capped {
                let (_, status_tag) = sub_session_status_visual(state);
                let status_w = status_tag.map_or(0, |(label, _)| 3 + str_width(label));
                let min_tier3 = SUB_PILL_WIDTH + status_w + 1 + 6;
                if available_for_left >= min_tier3 {
                    sub_detail_capped = true;
                    summary = Some(sub_session_status_spans(
                        state,
                        ctx,
                        3,
                        Some(available_for_left),
                    ));
                    continue;
                }
            }
            // 2) 中槽在最精简子会话核心下仍放不下时才丢弃中槽，并重置快捷键档位重新自适应。
            if middle.take().is_some() {
                sub_hint_tier = 0;
                sub_detail_capped = false;
                summary = Some(sub_session_status_spans(state, ctx, 0, None));
                continue;
            }
            // 3) 无中槽的窄屏：若剩余宽度不足完整胶囊+身份（14 列），先让位右槽模型，避免劈裂胶囊。
            if summary.is_some() {
                if available_for_left >= SUB_PILL_WIDTH + 2 {
                    break;
                }
                if !identity.is_empty() && content >= SUB_PILL_WIDTH + 2 {
                    identity.clear();
                    sub_detail_capped = false;
                    summary = Some(sub_session_status_spans(state, ctx, 3, Some(content)));
                    continue;
                }
                summary = None;
                continue;
            }
            if let Some((model_text, _)) = identity.first_mut() {
                *model_text = truncate_width(model_text, content);
                if model_text.is_empty() {
                    identity.clear();
                }
            }
            break;
        } else if middle.take().is_some() || summary.take().is_some() {
            continue;
        } else {
            // 最后一步：极窄终端下按可用内容宽度压缩模型身份，确保总宽永不超限。
            if let Some((model_text, _)) = identity.first_mut() {
                *model_text = truncate_width(model_text, content);
                if model_text.is_empty() {
                    identity.clear();
                }
            }
            break;
        }
    }

    let mut spans: Vec<Span<'static>> = vec![Span::raw(" ".repeat(rail))];
    let mut used = rail;

    let mid_w = middle.as_ref().map_or(0, |(text, _)| str_width(text));
    let right_w = identity_width(&identity);
    // 左槽预算：给中槽与右槽留位（右槽右对齐，其左侧至少留 1 列空格）。
    let left_budget = content.saturating_sub(
        mid_w + right_w + sep_w * usize::from(mid_w > 0) + usize::from(right_w > 0),
    );
    if let Some(summary_spans) = summary.as_ref() {
        let trimmed = ellipsize_spans(summary_spans, left_budget);
        let trimmed_w = spans_width(&trimmed);
        if trimmed_w >= 4 {
            used += trimmed_w;
            spans.extend(trimmed);
        }
    }

    if let Some((text, style)) = middle.as_ref() {
        if used > rail {
            spans.push(Span::styled(sep, style_sep()));
            used += sep_w;
        }
        used += str_width(text);
        spans.push(Span::styled(text.clone(), *style));
    }

    if right_w > 0 {
        let pad = width.saturating_sub(used + right_w);
        if pad == 0 && used > rail {
            spans.push(Span::styled(sep, style_sep()));
        } else {
            spans.push(Span::raw(" ".repeat(pad)));
        }
        for (index, (text, style)) in identity.iter().enumerate() {
            if index > 0 {
                spans.push(Span::styled(sep, style_sep()));
            }
            spans.push(Span::styled(text.clone(), *style));
        }
    }

    Line::from(spans)
}
