//! 工坊模式（Studio Mode）纯数据投影、排序与纯轮次消息过滤（零 TTY 依赖，全量可单测）。

use std::collections::HashMap;

use crate::tui::protocol::{AgentRosterEntry, GoalPhase, SubagentViewRow, TuiTask, TuiTaskStatus};
use crate::tui::session_history::SessionHistorySnapshot;
use crate::tui::i18n::{Locale, localize_agent_name, localize_lead_name, ui_strings};
use crate::tui::render::metrics::{RunningStatusFields, elapsed_label, turn_lifecycle};
use crate::tui::status_dwell::{StatusCandidate, StatusTone, ToolActivity, followup_phase_text};
use crate::tui::studio::avatar::{AvatarSpriteKind, AvatarTone, sprite_for_agent, tone_for_agent};
use crate::tui::studio::state::{AgentRoleKind, AgentVisualState};
use crate::tui::{
    ChatMessage, InteractionMode, MessageRole, RuntimeMode, SessionLiveView, TuiState,
    TurnLifecycle, clean_tool_name_display, format_elapsed_seconds,
};

/// 左栏顶部任务进度条数据：仅当会话存在至少 1 条任务（团队任务或会话待办）时构造，展示 `任务 x/y`（不展示百分比）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StudioTaskProgress {
    pub title: String,
    pub done: usize,
    pub total: usize,
}

impl StudioTaskProgress {
    #[must_use]
    pub fn counter_label(&self) -> String {
        format!("任务 {}/{}", self.done, self.total)
    }

    /// 填充宽度（字符格），按 `done / total` 比例换算，永不除零。
    #[must_use]
    pub fn filled_cols(&self, track_cols: usize) -> usize {
        if self.total == 0 || track_cols == 0 {
            return 0;
        }
        let clamped_done = self.done.min(self.total);
        (clamped_done.saturating_mul(track_cols) + self.total / 2) / self.total
    }
}

/// 左栏 `Ctrl+O` 目标与任务面板投影（目标 + 团队任务 + 会话待办）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StudioGoalSummary {
    pub objective: String,
    pub phase_label: &'static str,
    pub rounds_label: String,
    pub stop_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StudioGoalTasksView {
    pub goal: Option<StudioGoalSummary>,
    pub team_tasks: Vec<TuiTask>,
    pub session_todos: Vec<TuiTask>,
}

/// 智能体卡片首行实时运行阶段（与第二行工具调用/错误详情严格解耦）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AgentLivePhase {
    NeedsYou,
    Thinking,
    WaitingResponse,
    Generating,
    ExecutingTool,
    Preparing,
    Stopping,
    Error,
    Interrupted,
    Idle,
}

impl AgentLivePhase {
    #[must_use]
    pub const fn label(self) -> &'static str {
        self.label_for(Locale::ZhCn)
    }

    #[must_use]
    pub const fn label_for(self, locale: Locale) -> &'static str {
        let s = ui_strings(locale).agent_state;
        match self {
            Self::NeedsYou => s.needs_you,
            Self::Thinking => s.thinking,
            Self::WaitingResponse => s.waiting_response,
            Self::Generating => s.generating,
            Self::ExecutingTool => s.running,
            Self::Preparing => s.preparing,
            Self::Stopping => s.stopping,
            Self::Error => s.error,
            Self::Interrupted => s.interrupted,
            Self::Idle => s.idle,
        }
    }
}

/// 统一的智能体卡片视图模型（主理 / 搭档 / 外援完全同构）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StudioAgentCard {
    /// 稳定唯一键（用于焦点保持、详情匹配与确定性头像分配）。
    pub key: String,
    /// 展示名（卡片第一行左侧主标题）。
    pub display_name: String,
    /// 运行耗时（卡片第一行状态旁，空闲时为 `None`）。
    pub elapsed: Option<String>,
    /// 若为常驻搭档，保存可用于 `@搭档` 插队投递的 target 名；主理与外援为 `None`。
    pub mention_target: Option<String>,
    /// 关联的真实会话 ID（用于 Enter 展开右栏纯轮次消息详情）。
    pub session_id: Option<String>,
    pub role: AgentRoleKind,
    pub state: AgentVisualState,
    /// 卡片首行：实时运行阶段（思考中 / 等待响应 / 生成中 / 执行中 / 异常 / 空闲等）。
    pub phase: AgentLivePhase,
    /// 执行工具时首行展示的映射中文工具名（如「读取」「运行」「编辑」）；非工具态为 `None`。
    pub active_tool_label: Option<String>,
    /// 卡片第二行候选：工具调用 `description` 摘要或错误信息（交由每卡 `StatusDwell` 防闪烁驻留）。
    pub detail: StatusCandidate,
    pub sprite: AvatarSpriteKind,
    pub tone: AvatarTone,
}

impl StudioAgentCard {
    /// 首行极简状态标签：执行工具时优先展示映射中文工具名，其余阶段展示阶段文案。
    #[must_use]
    pub fn phase_display_label(&self) -> std::borrow::Cow<'_, str> {
        if self.phase == AgentLivePhase::ExecutingTool {
            if let Some(tool) = self
                .active_tool_label
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return std::borrow::Cow::Borrowed(tool);
            }
        }
        std::borrow::Cow::Borrowed(self.phase.label())
    }
}

/// 纯轮次消息条（彻底剔除工具调用与思考过程）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnMessageKind {
    User,
    Agent,
    /// 子智能体/搭档完成、失败或待确认后向主理汇报的系统提示条目。
    SubagentReport,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnMessageItem {
    pub kind: TurnMessageKind,
    pub content: String,
}

fn goal_phase_label(phase: GoalPhase) -> &'static str {
    match phase {
        GoalPhase::Active => "进行中",
        GoalPhase::Completed => "已完成",
        GoalPhase::Blocked => "已阻塞",
        GoalPhase::Paused => "已暂停",
    }
}

/// 投影左栏 `Ctrl+O` 目标与任务视图（同时汇聚目标、团队任务与会话待办）。
#[must_use]
pub fn project_goal_tasks(state: &TuiState) -> StudioGoalTasksView {
    let goal = state.goal_state.as_ref().map(|g| {
        let objective = g.objective.trim();
        let objective_str = if objective.is_empty() {
            "（目标描述为空）".to_string()
        } else {
            objective.to_string()
        };
        let rounds_label = match g.max_rounds {
            Some(max) => format!("轮次 {} / {}", g.round_count, max),
            None => format!("轮次 {}（无上限）", g.round_count),
        };
        let stop_reason = if matches!(g.phase, GoalPhase::Active | GoalPhase::Blocked) {
            state
                .goal_rounds_stopped
                .as_ref()
                .map(pony_agent_core::agent::goal::GoalRoundStopReason::visible_line)
        } else {
            None
        };
        StudioGoalSummary {
            objective: objective_str,
            phase_label: goal_phase_label(g.phase),
            rounds_label,
            stop_reason,
        }
    });

    let team_tasks = state
        .task_board_state
        .as_ref()
        .map_or_else(Vec::new, |b| b.tasks.clone());
    let session_todos = state.todos_state.clone().unwrap_or_default();

    StudioGoalTasksView {
        goal,
        team_tasks,
        session_todos,
    }
}

/// 从 `TuiState` 投影任务进度条：合并团队任务与会话待办，仅存在任务时返回 `Some`。
#[must_use]
pub fn project_task_progress(state: &TuiState) -> Option<StudioTaskProgress> {
    let team_tasks: &[TuiTask] = state
        .task_board_state
        .as_ref()
        .map_or(&[], |board| board.tasks.as_slice());
    let todos: &[TuiTask] = state.todos_state.as_deref().unwrap_or(&[]);

    let total = team_tasks.len() + todos.len();
    if total == 0 {
        return None;
    }

    let done = team_tasks
        .iter()
        .chain(todos.iter())
        .filter(|t| t.status == TuiTaskStatus::Completed)
        .count();
    let title = state
        .goal_state
        .as_ref()
        .map(|g| g.objective.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            team_tasks
                .iter()
                .chain(todos.iter())
                .find(|t| t.status == TuiTaskStatus::InProgress)
                .or_else(|| team_tasks.first().or_else(|| todos.first()))
                .map(|t| t.subject.clone())
        })
        .unwrap_or_else(|| "当前任务".to_string());

    Some(StudioTaskProgress { title, done, total })
}

fn empty_detail() -> StatusCandidate {
    StatusCandidate::normal("", StatusTone::Faint)
}

/// 终态（空闲 / 已中断 / 常规收口）立刻清空第二行，避免残留上一轮工具旋转图标。
fn clear_detail_immediately() -> StatusCandidate {
    StatusCandidate::immediate("", StatusTone::Faint)
}

fn clean_raw_tool_label(raw: &str) -> Option<String> {
    if let Some((title, detail)) = raw.split_once(" · ") {
        let detail = detail.trim();
        if detail.is_empty() || crate::tui::status_dwell::is_placeholder_tool_description(detail) {
            let title = title.trim();
            return (!title.is_empty()).then(|| title.to_string());
        }
        return Some(detail.to_string());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || crate::tui::status_dwell::is_placeholder_tool_description(trimmed) {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// 将原始工具名（英文产品名/primitive/已中文名）映射为卡片首行极简中文工具名。
#[must_use]
pub fn localize_tool_phase_label(raw: &str) -> Option<String> {
    let cleaned = clean_tool_name_display(raw);
    if cleaned.is_empty() {
        return None;
    }
    // 已是本地化中文名（含非 ASCII 字符）时原样保留，避免落入协议层默认 `"Run"` 回退导致失真。
    if !cleaned.is_ascii() {
        return Some(cleaned);
    }
    let mapped = match cleaned.to_ascii_lowercase().as_str() {
        "bash" | "shell" | "sh" | "exec" | "execute_bash" | "run_command" | "terminal" => {
            Some("运行")
        }
        "read" | "read_file" | "view_file" | "cat" => Some("读取"),
        "write" | "write_file" | "write_to_file" => Some("写入"),
        "edit" | "edit_file" | "apply_patch" | "replace_file" => Some("编辑"),
        "grep" | "grep_search" | "ripgrep" | "rg" | "search" => Some("搜索"),
        "glob" | "find_files" | "find" => Some("找文件"),
        "list" | "list_dir" | "list_files" | "ls" => Some("列表"),
        "web_search" | "websearch" => Some("外搜"),
        "web_fetch" | "webfetch" | "fetch_url" => Some("抓取"),
        "ask_user" | "ask" => Some("提问"),
        "subagent" | "delegate" => Some("子代理"),
        _ => None,
    };
    if let Some(zh) = mapped {
        return Some(zh.to_string());
    }
    if pony_agent_core::agent::tools::model_visible_tool_name_opt(&cleaned).is_some() {
        if let Some(zh) =
            pony_agent_core::agent::tools::tool_display_metadata_for_name(&cleaned).display_name_zh
        {
            return Some(zh);
        }
    }
    Some(cleaned)
}

fn running_tool_detail(tool_activity: &ToolActivity, fallback_tool_name: &str) -> String {
    if let Some(desc) = tool_activity.running_description() {
        return desc.to_string();
    }
    if let Some(clean) = tool_activity.running().and_then(clean_raw_tool_label) {
        return clean;
    }
    let clean = clean_tool_name_display(fallback_tool_name);
    if clean.is_empty() {
        "工具调用".to_string()
    } else {
        clean
    }
}

fn last_tool_detail(tool_activity: &ToolActivity) -> Option<String> {
    if let Some(desc) = tool_activity.last_description() {
        return Some(desc.to_string());
    }
    tool_activity.last().and_then(clean_raw_tool_label)
}

/// 将运行时字段与工具活动拆分为：首行实时阶段 `AgentLivePhase` + 映射中文工具名 + 第二行候选 `StatusCandidate`。
fn project_running_phase_and_detail(
    fields: &RunningStatusFields<'_>,
    tool_activity: &ToolActivity,
) -> (AgentLivePhase, Option<String>, StatusCandidate) {
    if fields.stopping_turn_id.is_some() {
        let trimmed = fields.status_text.trim();
        let detail = if trimmed.contains("等待安全收口") {
            StatusCandidate::immediate(trimmed, StatusTone::Warn)
        } else {
            clear_detail_immediately()
        };
        return (AgentLivePhase::Stopping, None, detail);
    }
    if let Some((attempt, max_attempts)) = fields.provider_retry {
        return (
            AgentLivePhase::WaitingResponse,
            None,
            StatusCandidate::normal(
                format!("正在重试（{attempt}/{max_attempts}）…"),
                StatusTone::Warn,
            ),
        );
    }
    if let Some(phase) = fields.provider_phase {
        return (
            AgentLivePhase::WaitingResponse,
            None,
            StatusCandidate::normal(followup_phase_text(phase), StatusTone::Warn),
        );
    }
    if fields.upstream_idle.awaiting_first_byte() {
        let detail = last_tool_detail(tool_activity)
            .map_or_else(empty_detail, |d| StatusCandidate::normal(d, StatusTone::Success));
        return (AgentLivePhase::WaitingResponse, None, detail);
    }
    match fields.runtime_mode {
        RuntimeMode::ExecutingTool(name) => {
            let tool_label = localize_tool_phase_label(name.as_str())
                .or_else(|| tool_activity.running().and_then(localize_tool_phase_label));
            (
                AgentLivePhase::ExecutingTool,
                tool_label,
                StatusCandidate::normal(
                    running_tool_detail(tool_activity, name.as_str()),
                    StatusTone::Muted,
                ),
            )
        }
        RuntimeMode::Thinking => {
            let detail = last_tool_detail(tool_activity)
                .map_or_else(empty_detail, |d| StatusCandidate::normal(d, StatusTone::Success));
            (AgentLivePhase::Thinking, None, detail)
        }
        RuntimeMode::Responding => {
            let detail = last_tool_detail(tool_activity)
                .map_or_else(empty_detail, |d| StatusCandidate::normal(d, StatusTone::Success));
            (AgentLivePhase::Generating, None, detail)
        }
        RuntimeMode::Connecting => (AgentLivePhase::WaitingResponse, None, empty_detail()),
        RuntimeMode::WaitingApproval => (
            AgentLivePhase::NeedsYou,
            None,
            StatusCandidate::immediate("等待确认", StatusTone::Warn),
        ),
        RuntimeMode::Failed(msg) => {
            let err = if msg.trim().is_empty() {
                "执行异常"
            } else {
                msg.trim()
            };
            (
                AgentLivePhase::Error,
                None,
                StatusCandidate::immediate(err, StatusTone::Danger),
            )
        }
        RuntimeMode::Ready | RuntimeMode::Completed => {
            if let Some(desc) = tool_activity.running_description() {
                let tool_label = tool_activity.running().and_then(localize_tool_phase_label);
                (
                    AgentLivePhase::ExecutingTool,
                    tool_label,
                    StatusCandidate::normal(desc, StatusTone::Muted),
                )
            } else if let Some(last) = last_tool_detail(tool_activity) {
                (
                    AgentLivePhase::WaitingResponse,
                    None,
                    StatusCandidate::normal(last, StatusTone::Success),
                )
            } else {
                (AgentLivePhase::WaitingResponse, None, empty_detail())
            }
        }
    }
}

/// 投影左栏固定锚定的主理（Lead）卡片（状态与消息流唯一生命周期真源对齐）。
#[must_use]
pub fn project_lead_card(state: &TuiState) -> StudioAgentCard {
    let needs_you = state.pending_request.is_some()
        || matches!(
            state.mode,
            InteractionMode::AskUserQuestion | InteractionMode::PermissionApproval
        )
        || matches!(state.runtime_mode, RuntimeMode::WaitingApproval);
    let busy = !needs_you
        && (turn_lifecycle(state) == TurnLifecycle::Running
            || state.is_streaming
            || state.turn_in_flight);
    let failed_msg = match &state.runtime_mode {
        RuntimeMode::Failed(msg) => Some(msg.trim()),
        _ => None,
    };
    let is_error = !needs_you && !busy && failed_msg.is_some();

    let (visual_state, phase, active_tool_label, detail) = if needs_you {
        (
            AgentVisualState::NeedsYou,
            AgentLivePhase::NeedsYou,
            None,
            StatusCandidate::immediate("等待你的确认", StatusTone::Warn),
        )
    } else if busy || state.stopping_turn_id.is_some() {
        let fields = RunningStatusFields::from_state(state);
        let (phase, tool_label, detail) =
            project_running_phase_and_detail(&fields, &state.tool_activity);
        (AgentVisualState::Busy, phase, tool_label, detail)
    } else if is_error {
        let err = failed_msg
            .filter(|s| !s.is_empty())
            .unwrap_or("执行异常");
        (
            AgentVisualState::Error,
            AgentLivePhase::Error,
            None,
            StatusCandidate::immediate(err, StatusTone::Danger),
        )
    } else {
        (
            AgentVisualState::Idle,
            AgentLivePhase::Idle,
            None,
            clear_detail_immediately(),
        )
    };

    let elapsed = if matches!(
        visual_state,
        AgentVisualState::Busy | AgentVisualState::NeedsYou
    ) {
        let label = elapsed_label(state);
        (!label.is_empty()).then_some(label)
    } else {
        None
    };

    StudioAgentCard {
        key: "lead".to_string(),
        display_name: localize_lead_name(Locale::default()),
        elapsed,
        mention_target: None,
        session_id: Some(state.session_id.clone()),
        role: AgentRoleKind::Lead,
        state: visual_state,
        phase,
        active_tool_label,
        detail,
        sprite: sprite_for_agent(AgentRoleKind::Lead, "lead"),
        tone: tone_for_agent(AgentRoleKind::Lead, "lead"),
    }
}

fn format_elapsed_compact(started_at_ms: u64, now_ms: u64) -> Option<String> {
    if started_at_ms == 0 || now_ms <= started_at_ms {
        return None;
    }
    Some(format_elapsed_seconds(now_ms.saturating_sub(started_at_ms)))
}

fn live_view_elapsed(live: &SessionLiveView) -> Option<String> {
    live.turn_started_at.map(|t| {
        format_elapsed_seconds(u64::try_from(t.elapsed().as_millis()).unwrap_or(u64::MAX))
    })
}

fn waiting_approval_detail(description: &str) -> StatusCandidate {
    let description = description.trim();
    let text = if description.is_empty() {
        "等待确认"
    } else {
        description
    };
    StatusCandidate::immediate(text, StatusTone::Warn)
}

/// 从对应会话的后台实时视图取运行阶段与工具详情；
/// 轮次已收口、无缓存或处于失败终态 ⇒ `None`，防止陈旧摘要污染卡片。
fn live_running_phase_and_detail(
    live_views: &HashMap<String, SessionLiveView>,
    session_id: Option<&str>,
) -> Option<(AgentLivePhase, Option<String>, StatusCandidate)> {
    let view = session_id.and_then(|sid| live_views.get(sid))?;
    if view.lifecycle == crate::tui::BackgroundTurnLifecycle::Settled {
        return None;
    }
    if matches!(view.runtime_mode, RuntimeMode::Failed(_)) {
        return None;
    }
    let fields = RunningStatusFields::from_live_view(view);
    if !fields.is_running() {
        return None;
    }
    Some(project_running_phase_and_detail(&fields, &view.tool_activity))
}

fn live_view_waiting_approval(
    live_views: &HashMap<String, SessionLiveView>,
    session_id: Option<&str>,
) -> bool {
    session_id
        .and_then(|sid| live_views.get(sid))
        .is_some_and(|view| view.runtime_mode == RuntimeMode::WaitingApproval)
}

fn project_teammate_card(
    entry: &AgentRosterEntry,
    live_views: &HashMap<String, SessionLiveView>,
    now_ms: u64,
) -> StudioAgentCard {
    let live = entry
        .session_id
        .as_deref()
        .and_then(|sid| live_views.get(sid));
    let status = entry.status.trim();
    let status_lower = status.to_ascii_lowercase();
    let roster_failed = status.eq_ignore_ascii_case("failed");
    let roster_interrupted = status.eq_ignore_ascii_case("interrupted");
    let roster_completed =
        status.eq_ignore_ascii_case("completed") || status.eq_ignore_ascii_case("done");
    let roster_terminal = roster_failed || roster_interrupted || roster_completed;

    let live_waiting =
        !roster_terminal && live_view_waiting_approval(live_views, entry.session_id.as_deref());
    let needs_you = live_waiting
        || matches!(
            status_lower.as_str(),
            "waiting_user" | "needs_you" | "waiting_approval" | "approval"
        );
    let live_running = if roster_terminal {
        None
    } else {
        live_running_phase_and_detail(live_views, entry.session_id.as_deref())
    };
    let live_failed = if roster_completed {
        None
    } else {
        live.and_then(|v| match &v.runtime_mode {
            RuntimeMode::Failed(err) => Some(err.trim()),
            _ => None,
        })
    };
    let is_busy = !needs_you
        && !roster_terminal
        && (entry.driving
            || status.eq_ignore_ascii_case("running")
            || status.eq_ignore_ascii_case("provisioning")
            || live_running.is_some());
    let is_error = !needs_you
        && !is_busy
        && !roster_completed
        && !roster_interrupted
        && (live_failed.is_some() || roster_failed || entry.last_error.is_some());

    let (visual_state, phase, active_tool_label, detail) = if needs_you {
        (
            AgentVisualState::NeedsYou,
            AgentLivePhase::NeedsYou,
            None,
            StatusCandidate::immediate("等待确认", StatusTone::Warn),
        )
    } else if is_busy {
        let (phase, tool_label, detail) = live_running.unwrap_or_else(|| {
            if status.eq_ignore_ascii_case("provisioning") {
                (AgentLivePhase::Preparing, None, empty_detail())
            } else {
                (AgentLivePhase::ExecutingTool, None, empty_detail())
            }
        });
        (AgentVisualState::Busy, phase, tool_label, detail)
    } else if is_error {
        let err = live_failed
            .filter(|s| !s.is_empty())
            .or_else(|| {
                entry
                    .last_error
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("执行异常 · 待重派");
        (
            AgentVisualState::Error,
            AgentLivePhase::Error,
            None,
            StatusCandidate::immediate(err, StatusTone::Danger),
        )
    } else if roster_interrupted {
        (
            AgentVisualState::Idle,
            AgentLivePhase::Interrupted,
            None,
            clear_detail_immediately(),
        )
    } else {
        (
            AgentVisualState::Idle,
            AgentLivePhase::Idle,
            None,
            clear_detail_immediately(),
        )
    };

    let elapsed = if matches!(
        visual_state,
        AgentVisualState::Busy | AgentVisualState::NeedsYou
    ) {
        entry
            .started_at_ms
            .and_then(|s| format_elapsed_compact(s, now_ms))
            .or_else(|| live.and_then(live_view_elapsed))
    } else {
        None
    };

    let key = format!("teammate:{}", entry.target);
    let display_name = localized_teammate_display_name(entry);

    StudioAgentCard {
        sprite: sprite_for_agent(AgentRoleKind::Teammate, &key),
        tone: tone_for_agent(AgentRoleKind::Teammate, &key),
        key,
        display_name,
        elapsed,
        mention_target: Some(entry.target.clone()),
        session_id: entry.session_id.clone(),
        role: AgentRoleKind::Teammate,
        state: visual_state,
        phase,
        active_tool_label,
        detail,
    }
}

fn project_subagent_card(
    row: &SubagentViewRow,
    live_views: &HashMap<String, SessionLiveView>,
    now_ms: u64,
) -> Option<StudioAgentCard> {
    use pony_agent_core::agent::orchestration::SubagentRunStatus;
    // 已完成的外援自动退场。
    let (visual_state, phase, active_tool_label, detail) = match row.status {
        SubagentRunStatus::WaitingApproval => (
            AgentVisualState::NeedsYou,
            AgentLivePhase::NeedsYou,
            None,
            waiting_approval_detail(&row.description),
        ),
        SubagentRunStatus::Running => {
            let desc = row.description.trim();
            if live_view_waiting_approval(live_views, Some(row.session_id.as_str())) {
                (
                    AgentVisualState::NeedsYou,
                    AgentLivePhase::NeedsYou,
                    None,
                    waiting_approval_detail(&row.description),
                )
            } else if let Some((live_phase, tool_label, live_detail)) =
                live_running_phase_and_detail(live_views, Some(row.session_id.as_str()))
            {
                let detail = if live_detail.text.is_empty() && !desc.is_empty() {
                    StatusCandidate::normal(desc, StatusTone::Muted)
                } else {
                    live_detail
                };
                (AgentVisualState::Busy, live_phase, tool_label, detail)
            } else {
                let detail = if desc.is_empty() {
                    empty_detail()
                } else {
                    StatusCandidate::normal(desc, StatusTone::Muted)
                };
                (
                    AgentVisualState::Busy,
                    AgentLivePhase::ExecutingTool,
                    None,
                    detail,
                )
            }
        }
        SubagentRunStatus::Failed => {
            let err = row
                .error
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("执行异常 · 待重派");
            (
                AgentVisualState::Error,
                AgentLivePhase::Error,
                None,
                StatusCandidate::immediate(err, StatusTone::Danger),
            )
        }
        SubagentRunStatus::Completed => return None,
    };

    let elapsed = if matches!(
        visual_state,
        AgentVisualState::Busy | AgentVisualState::NeedsYou
    ) {
        format_elapsed_compact(row.started_at_ms, now_ms)
            .or_else(|| live_views.get(&row.session_id).and_then(live_view_elapsed))
    } else {
        None
    };

    let key = format!("subagent:{}", row.session_id);
    let raw_name = row
        .description
        .split_whitespace()
        .next()
        .filter(|s| !s.is_empty())
        .map_or_else(
            || {
                let tail: String = row.session_id.chars().rev().take(6).collect();
                tail.chars().rev().collect()
            },
            str::to_string,
        );
    let display_name = localize_agent_name(
        Locale::default(),
        &raw_name,
        ui_strings(Locale::default()).roles.subagent,
    );

    Some(StudioAgentCard {
        sprite: sprite_for_agent(AgentRoleKind::Subagent, &key),
        tone: tone_for_agent(AgentRoleKind::Subagent, &key),
        key,
        display_name,
        elapsed,
        mention_target: None,
        session_id: Some(row.session_id.clone()),
        role: AgentRoleKind::Subagent,
        state: visual_state,
        phase,
        active_tool_label,
        detail,
    })
}

/// 投影右栏全部在场智能体卡片（搭档 + 活跃/异常外援），按 `待拍板 > 忙碌 > 异常 > 空闲` 排序。
#[must_use]
pub fn project_right_cards(state: &TuiState, now_ms: u64) -> Vec<StudioAgentCard> {
    let mut cards = Vec::new();
    let live_views = &state.session_live_views;

    if let Some(roster) = state.agent_roster_state.as_ref() {
        for entry in &roster.entries {
            if entry.target.eq_ignore_ascii_case("lead") {
                continue;
            }
            cards.push(project_teammate_card(entry, live_views, now_ms));
        }
    }

    for row in &state.subagent_runs {
        if let Some(card) = project_subagent_card(row, live_views, now_ms) {

            cards.push(card);
        }
    }

    cards.sort_by(|a, b| {
        a.state
            .sort_rank()
            .cmp(&b.state.sort_rank())
            .then_with(|| {
                (a.role != AgentRoleKind::Teammate).cmp(&(b.role != AgentRoleKind::Teammate))
            })
            .then_with(|| a.display_name.cmp(&b.display_name))
    });

    // 历史兜底：live 三源（非 lead 名册 / 子智能体运行表 / ACP 活跃注册表）全空时才补历史卡片，
    // 保证历史会话切到工坊不整栏空白；追加在 live 卡片之后，不参与 live 排序语义。
    if live_agent_sources_are_empty(state) {
        if let Some(snapshot) = state
            .history_snapshot
            .as_ref()
            .filter(|snapshot| snapshot.has_agent_rows())
        {
            cards.extend(project_history_agent_cards(snapshot));
        }
    }

    cards
}

/// live 三源是否全空（与 [`project_right_cards`] 的 live 遍历判据同源：名册排除 `lead` 伪成员）。
fn live_agent_sources_are_empty(state: &TuiState) -> bool {
    let has_live_teammates = state.agent_roster_state.as_ref().is_some_and(|roster| {
        roster
            .entries
            .iter()
            .any(|entry| !entry.target.eq_ignore_ascii_case("lead"))
    });
    !has_live_teammates && state.subagent_runs.is_empty() && state.acp_delegates.is_empty()
}

/// 历史智能体的只读卡片：一律 `Idle`、无动效、无 `session_id`、无 `mention_target`（历史进程已结束）。
fn project_history_agent_cards(snapshot: &SessionHistorySnapshot) -> Vec<StudioAgentCard> {
    let mut cards = Vec::new();
    for teammate in &snapshot.teammates {
        cards.push(history_agent_card(
            "history-teammate",
            &teammate.name,
            &teammate.description,
            AgentRoleKind::Teammate,
        ));
    }
    for run in &snapshot.subagents {
        cards.push(history_agent_card(
            "history-subagent",
            &run.session_id,
            &run.description,
            AgentRoleKind::Subagent,
        ));
    }
    for delegate in &snapshot.acp {
        let description = delegate.description.as_deref().unwrap_or_default();
        cards.push(history_agent_card(
            "history-acp",
            &delegate.agent_id,
            description,
            AgentRoleKind::Subagent,
        ));
    }
    cards
}

fn history_agent_card(
    key_prefix: &str,
    name: &str,
    description: &str,
    role: AgentRoleKind,
) -> StudioAgentCard {
    let key = format!("{key_prefix}:{name}");
    let description = description.trim();
    let display_name = if description.is_empty() {
        name.to_string()
    } else {
        description.to_string()
    };
    StudioAgentCard {
        sprite: sprite_for_agent(role, &key),
        tone: tone_for_agent(role, &key),
        key,
        display_name,
        elapsed: None,
        mention_target: None,
        session_id: None,
        role,
        state: AgentVisualState::Idle,
        phase: AgentLivePhase::Idle,
        active_tool_label: None,
        detail: clear_detail_immediately(),
    }
}

/// 判定一条 `MessageRole::System` 是否为子智能体/搭档汇报提示条目（复用消息流统一图标契约）。
#[must_use]
pub fn is_subagent_report_notice(content: &str) -> bool {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return false;
    }
    crate::tui::render::messages::split_leading_system_status_glyph(trimmed).is_some()
        || pony_agent_core::agent::orchestration::is_settlement_notification_text(trimmed)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TurnFilterMode {
    TurnOnly,
    LeadWithReports,
}

/// 提取纯轮次消息（仅保留用户任务起点与智能体轮次回复，彻底过滤工具调用、思考过程与系统消息）。
#[must_use]
pub fn extract_turn_only_messages(messages: &[ChatMessage]) -> Vec<TurnMessageItem> {
    extract_messages_with_mode(messages, TurnFilterMode::TurnOnly)
}

/// 提取主理左栏对话消息（保留用户、主理回复与子智能体/搭档汇报提示，过滤工具调用、思考与普通系统提示）。
#[must_use]
pub fn extract_lead_turn_messages(messages: &[ChatMessage]) -> Vec<TurnMessageItem> {
    extract_messages_with_mode(messages, TurnFilterMode::LeadWithReports)
}

fn extract_messages_with_mode(
    messages: &[ChatMessage],
    mode: TurnFilterMode,
) -> Vec<TurnMessageItem> {
    messages
        .iter()
        .filter_map(|m| {
            let trimmed = m.content.trim();
            if trimmed.is_empty() {
                return None;
            }
            match m.role {
                MessageRole::User => Some(TurnMessageItem {
                    kind: TurnMessageKind::User,
                    content: trimmed.to_string(),
                }),
                MessageRole::Assistant => Some(TurnMessageItem {
                    kind: TurnMessageKind::Agent,
                    content: trimmed.to_string(),
                }),
                MessageRole::System if mode == TurnFilterMode::LeadWithReports && is_subagent_report_notice(trimmed) => {
                    Some(TurnMessageItem {
                        kind: TurnMessageKind::SubagentReport,
                        content: trimmed.to_string(),
                    })
                }
                MessageRole::ToolCall
                | MessageRole::ToolResult
                | MessageRole::Thinking
                | MessageRole::System => None,
            }
        })
        .collect()
}

/// 计算常驻搭档的本地化展示名（保留内部 `target` 不变，仅用于卡片展示与 `@` 匹配）。
#[must_use]
pub fn localized_teammate_display_name(entry: &AgentRosterEntry) -> String {
    let raw_name = if entry.name.trim().is_empty() {
        entry.target.as_str()
    } else {
        entry.name.as_str()
    };
    localize_agent_name(
        Locale::default(),
        raw_name,
        ui_strings(Locale::default()).roles.teammate,
    )
}

/// 收集可 `@搭档` 插队补全的常驻搭档 target 列表（同时支持 target、原名与本地化中文名前缀匹配）。
#[must_use]
pub fn matching_mention_targets(state: &TuiState, query: &str) -> Vec<String> {
    let q = query.trim().to_ascii_lowercase();
    let Some(roster) = state.agent_roster_state.as_ref() else {
        return Vec::new();
    };
    roster
        .entries
        .iter()
        .filter(|e| !e.target.eq_ignore_ascii_case("lead"))
        .filter(|e| {
            q.is_empty()
                || e.target.to_ascii_lowercase().starts_with(&q)
                || e.name.to_ascii_lowercase().starts_with(&q)
                || localized_teammate_display_name(e)
                    .to_ascii_lowercase()
                    .starts_with(&q)
        })
        .map(|e| e.target.clone())
        .collect()
}

/// 当前工坊视图内是否存在需要推进像素动效的智能体（全员空闲/异常时返回 `false` ⇒ 0 重绘）。
#[must_use]
pub fn has_any_animating_agent(lead: &StudioAgentCard, right: &[StudioAgentCard]) -> bool {
    lead.state.animates_avatar() || right.iter().any(|c| c.state.animates_avatar())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::protocol::{AgentRosterState, TaskBoardState};
    use crate::tui::{RuntimeMode, UiEvent};
    use pony_agent_core::agent::orchestration::SubagentRunStatus;

    #[test]
    fn task_progress_merges_team_board_and_session_todos() {
        let mut state = TuiState::default();
        assert!(project_task_progress(&state).is_none());

        // 空团队看板不应屏蔽会话待办
        state.task_board_state = Some(TaskBoardState::new(vec![]));
        state.todos_state = Some(vec![
            TuiTask {
                id: "1".into(),
                subject: "完成头像引擎".into(),
                status: TuiTaskStatus::Completed,
                owner: None,
                blocked_by: vec![],
                write_scopes: vec![],
            },
            TuiTask {
                id: "2".into(),
                subject: "接入双栏渲染".into(),
                status: TuiTaskStatus::InProgress,
                owner: None,
                blocked_by: vec![],
                write_scopes: vec![],
            },
        ]);
        let prog = project_task_progress(&state).expect("有任务时应显示进度条");
        assert_eq!(prog.counter_label(), "任务 1/2");
        assert!(!prog.counter_label().contains('%'));
        assert_eq!(prog.filled_cols(20), 10);
    }

    #[test]
    fn lead_card_tracks_runtime_mode_thinking_generating_tool_and_error() {
        let mut state = TuiState {
            runtime_mode: RuntimeMode::Thinking,
            ..Default::default()
        };
        let card = project_lead_card(&state);
        assert_eq!(card.state, AgentVisualState::Busy);
        assert_eq!(card.phase, AgentLivePhase::Thinking);
        assert_eq!(card.phase.label(), "思考中");

        state.runtime_mode = RuntimeMode::Responding;
        let card = project_lead_card(&state);
        assert_eq!(card.state, AgentVisualState::Busy);
        assert_eq!(card.phase, AgentLivePhase::Generating);
        assert_eq!(card.phase.label(), "生成中");

        state.runtime_mode = RuntimeMode::ExecutingTool("Read".into());
        state.tool_activity.record_call("Read · 读取头像代码");
        let card = project_lead_card(&state);
        assert_eq!(card.state, AgentVisualState::Busy);
        assert_eq!(card.phase, AgentLivePhase::ExecutingTool);
        assert!(card.detail.text.contains("读取头像代码"));

        state.runtime_mode = RuntimeMode::Failed("上游超时".into());
        let card = project_lead_card(&state);
        assert_eq!(card.state, AgentVisualState::Error);
        assert_eq!(card.phase, AgentLivePhase::Error);
        assert_eq!(card.detail.text, "上游超时");
        assert_eq!(card.detail.tone, StatusTone::Danger);
    }

    #[test]
    fn inactive_or_idle_active_teammate_is_not_misclassified_as_busy() {
        let state = TuiState {
            agent_roster_state: Some(AgentRosterState::new(vec![
            AgentRosterEntry {
                target: "docs".into(),
                name: "docs".into(),
                role: "writer".into(),
                status: "active".into(),
                pending_inbox: 0,
                driving: false,
                session_id: Some("s-docs".into()),
                model: None,
                started_at_ms: None,
                finished_at_ms: None,
                last_error: None,
            },
            AgentRosterEntry {
                target: "arch".into(),
                name: "arch".into(),
                role: "architect".into(),
                status: "inactive".into(),
                pending_inbox: 0,
                driving: false,
                session_id: Some("s-arch".into()),
                model: None,
                started_at_ms: None,
                finished_at_ms: None,
                last_error: None,
            },
        ])),
            ..Default::default()
        };
        let cards = project_right_cards(&state, 10_000);
        assert_eq!(cards.len(), 2);
        assert!(cards.iter().all(|c| c.state == AgentVisualState::Idle));
        assert!(cards.iter().all(|c| c.phase == AgentLivePhase::Idle && c.detail.text.is_empty()));
        assert!(cards.iter().all(|c| c.elapsed.is_none()));
    }

    #[test]
    fn teammate_card_fuses_live_view_status_and_puts_elapsed_on_header() {
        let mut state = TuiState {
            agent_roster_state: Some(AgentRosterState::new(vec![AgentRosterEntry {
            target: "frontend".into(),
            name: "frontend".into(),
            role: "ui".into(),
            status: "running".into(),
            pending_inbox: 0,
            driving: true,
            session_id: Some("s-fe".into()),
            model: None,
            started_at_ms: Some(1_000),
            finished_at_ms: None,
            last_error: None,
        }])),
            ..Default::default()
        };
        let mut live = SessionLiveView {
            is_streaming: true,
            runtime_mode: RuntimeMode::ExecutingTool("Bash".into()),
            ..Default::default()
        };
        live.tool_activity.record_call("Bash · 运行前端单测");
        state.session_live_views.insert("s-fe".into(), live);

        let cards = project_right_cards(&state, 13_000);
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].state, AgentVisualState::Busy);
        assert_eq!(cards[0].elapsed.as_deref(), Some("12秒"));
        assert_eq!(cards[0].phase, AgentLivePhase::ExecutingTool);
        assert!(cards[0].detail.text.contains("运行前端单测"));
    }

    #[test]
    fn right_cards_sort_busy_above_error_above_idle_and_hide_completed_subagents() {
        let state = TuiState {
            agent_roster_state: Some(AgentRosterState::new(vec![
            AgentRosterEntry {
                target: "lead".into(),
                name: "Lead".into(),
                role: "lead".into(),
                status: "active".into(),
                pending_inbox: 0,
                driving: true,
                session_id: Some("s-lead".into()),
                model: None,
                started_at_ms: Some(1_000),
                finished_at_ms: None,
                last_error: None,
            },
            AgentRosterEntry {
                target: "docs".into(),
                name: "docs".into(),
                role: "writer".into(),
                status: "idle".into(),
                pending_inbox: 0,
                driving: false,
                session_id: Some("s-docs".into()),
                model: None,
                started_at_ms: None,
                finished_at_ms: None,
                last_error: None,
            },
            AgentRosterEntry {
                target: "reviewer".into(),
                name: "reviewer".into(),
                role: "review".into(),
                status: "failed".into(),
                pending_inbox: 0,
                driving: false,
                session_id: Some("s-rev".into()),
                model: None,
                started_at_ms: None,
                finished_at_ms: None,
                last_error: Some("clippy 1 处告警".into()),
            },
            AgentRosterEntry {
                target: "tester".into(),
                name: "tester".into(),
                role: "qa".into(),
                status: "running".into(),
                pending_inbox: 0,
                driving: true,
                session_id: Some("s-test".into()),
                model: None,
                started_at_ms: Some(1_000),
                finished_at_ms: None,
                last_error: None,
            },
        ])),
            subagent_runs: vec![
            SubagentViewRow {
                session_id: "sub-done".into(),
                description: "已完成任务".into(),
                status: SubagentRunStatus::Completed,
                started_at_ms: 1_000,
                finished_at_ms: Some(2_000),
                error: None,
                model: None,
            },
            SubagentViewRow {
                session_id: "sub-run".into(),
                description: "cargo-test".into(),
                status: SubagentRunStatus::Running,
                started_at_ms: 1_000,
                finished_at_ms: None,
                error: None,
                model: None,
            },
        ],
            ..Default::default()
        };

        let cards = project_right_cards(&state, 13_000);
        let names: Vec<&str> = cards.iter().map(|c| c.display_name.as_str()).collect();
        assert_eq!(names, vec!["测试", "cargo-test", "审查员", "文档"]);
        assert_eq!(cards[0].state, AgentVisualState::Busy);
        assert_eq!(cards[1].state, AgentVisualState::Busy);
        assert_eq!(cards[2].state, AgentVisualState::Error);
        assert_eq!(cards[3].state, AgentVisualState::Idle);
    }

    #[test]
    fn subagent_waiting_approval_maps_to_needs_you_and_sorts_first() {
        let state = TuiState {
            subagent_runs: vec![
            SubagentViewRow {
                session_id: "sub-busy".into(),
                description: "cargo-test".into(),
                status: SubagentRunStatus::Running,
                started_at_ms: 1_000,
                finished_at_ms: None,
                error: None,
                model: None,
            },
            SubagentViewRow {
                session_id: "sub-wait".into(),
                description: "rm-tmp".into(),
                status: SubagentRunStatus::WaitingApproval,
                started_at_ms: 1_000,
                finished_at_ms: None,
                error: None,
                model: None,
            },
        ],
            ..Default::default()
        };
        let cards = project_right_cards(&state, 5_000);
        assert_eq!(cards.len(), 2);
        assert_eq!(cards[0].display_name, "rm-tmp");
        assert_eq!(cards[0].state, AgentVisualState::NeedsYou);
        assert_eq!(cards[1].state, AgentVisualState::Busy);
    }

    #[test]
    fn turn_only_filter_strips_tools_thinking_and_system() {
        let msgs = vec![
            ChatMessage {
                role: MessageRole::User,
                content: "开始重构".into(),
                timestamp_ms: 1,
            },
            ChatMessage {
                role: MessageRole::Thinking,
                content: "思考中...".into(),
                timestamp_ms: 2,
            },
            ChatMessage {
                role: MessageRole::ToolCall,
                content: "run cargo test".into(),
                timestamp_ms: 3,
            },
            ChatMessage {
                role: MessageRole::ToolResult,
                content: "ok".into(),
                timestamp_ms: 4,
            },
            ChatMessage {
                role: MessageRole::System,
                content: "notice".into(),
                timestamp_ms: 5,
            },
            ChatMessage {
                role: MessageRole::Assistant,
                content: "已完成 Phase 1。".into(),
                timestamp_ms: 6,
            },
        ];
        let turns = extract_turn_only_messages(&msgs);
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].kind, TurnMessageKind::User);
        assert_eq!(turns[1].kind, TurnMessageKind::Agent);

        let with_reports = vec![
            ChatMessage {
                role: MessageRole::User,
                content: "并行检查前后端".into(),
                timestamp_ms: 1,
            },
            ChatMessage {
                role: MessageRole::System,
                content: "✓ 「前端」已完成，结果已交给主会话".into(),
                timestamp_ms: 2,
            },
            ChatMessage {
                role: MessageRole::System,
                content: "✘ 「测试」执行失败：用例超时".into(),
                timestamp_ms: 3,
            },
            ChatMessage {
                role: MessageRole::System,
                content: "普通系统提示".into(),
                timestamp_ms: 4,
            },
            ChatMessage {
                role: MessageRole::Assistant,
                content: "已汇总各方结果。".into(),
                timestamp_ms: 5,
            },
        ];
        let lead_turns = extract_lead_turn_messages(&with_reports);
        assert_eq!(lead_turns.len(), 4);
        assert_eq!(lead_turns[0].kind, TurnMessageKind::User);
        assert_eq!(lead_turns[1].kind, TurnMessageKind::SubagentReport);
        assert_eq!(lead_turns[2].kind, TurnMessageKind::SubagentReport);
        assert_eq!(lead_turns[3].kind, TurnMessageKind::Agent);
    }

    fn roster_entry(target: &str, status: &str) -> AgentRosterEntry {
        AgentRosterEntry {
            target: target.into(),
            name: target.into(),
            role: "worker".into(),
            status: status.into(),
            pending_inbox: 0,
            driving: false,
            session_id: Some(format!("sess-{target}")),
            model: None,
            started_at_ms: Some(1_000),
            finished_at_ms: None,
            last_error: None,
        }
    }

    #[test]
    fn lead_card_projects_live_running_summary_instead_of_stale_status_text() {
        let mut state = TuiState {
            is_streaming: true,
            status_text: "Thinking...".to_string(),
            ..Default::default()
        };
        state.transition_runtime_mode(RuntimeMode::Thinking);
        let card = project_lead_card(&state);
        assert_eq!(card.state, AgentVisualState::Busy);
        assert_eq!(card.phase, AgentLivePhase::Thinking);
        assert_eq!(card.phase.label(), "思考中");

        state.transition_runtime_mode(RuntimeMode::ExecutingTool("运行".into()));
        state
            .tool_activity
            .record_call("运行 · 跑一遍单元测试");
        let card = project_lead_card(&state);
        assert_eq!(card.phase, AgentLivePhase::ExecutingTool);
        assert_eq!(card.detail.text, "跑一遍单元测试", "工具期第二行应展示面向用户的 description");
        assert!(!card.detail.text.contains("Thinking"), "实际 = {:?}", card.detail.text);

        // 无 description 的兜底（含协议占位句）回落工具名状态词。
        state.transition_runtime_mode(RuntimeMode::ExecutingTool("外部工具".into()));
        state.tool_activity.record_call("外部工具 · Tool call in progress.");
        let card = project_lead_card(&state);
        assert_eq!(card.phase, AgentLivePhase::ExecutingTool);
        assert_eq!(card.detail.text, "外部工具");

        state.tool_activity.record_call("运行 · 跑一遍单元测试");
        state.transition_runtime_mode(RuntimeMode::Responding);
        state.tool_activity.complete("运行 · 跑一遍单元测试");
        let card = project_lead_card(&state);
        assert_eq!(card.phase, AgentLivePhase::Generating, "工具收口后首行应切回生成中");
    }

    #[test]
    fn teammate_status_matching_is_whole_token_not_substring() {
        let state = TuiState {
            agent_roster_state: Some(AgentRosterState::new(vec![
            roster_entry("inactive_one", "inactive"),
            roster_entry("active_one", "active"),
            roster_entry("interrupted_one", "interrupted"),
        ])),
            ..Default::default()
        };
        let cards = project_right_cards(&state, 60_000);
        let find = |name: &str| {
            cards
                .iter()
                .find(|card| card.display_name == name)
                .unwrap_or_else(|| panic!("missing card {name}"))
        };
        assert_eq!(find("inactive_one").state, AgentVisualState::Idle);
        assert_eq!(find("inactive_one").phase, AgentLivePhase::Idle);
        assert_eq!(find("active_one").state, AgentVisualState::Idle);
        assert_eq!(find("interrupted_one").state, AgentVisualState::Idle);
        assert_eq!(find("interrupted_one").phase, AgentLivePhase::Interrupted);
    }

    #[test]
    fn right_cards_show_session_live_running_summary() {
        let mut state = TuiState::default();
        let mut running = roster_entry("frontend", "running");
        running.role = "ui".into();
        running.driving = true;
        state.agent_roster_state = Some(AgentRosterState::new(vec![running]));
        state.subagent_runs = vec![SubagentViewRow {
            session_id: "sess-sub".into(),
            description: "修复卡片摘要".into(),
            status: SubagentRunStatus::Running,
            started_at_ms: 1_000,
            finished_at_ms: None,
            error: None,
            model: None,
        }];

        let mut teammate_view = SessionLiveView::default();
        assert!(teammate_view.apply_background_event(&UiEvent::TurnStarted));
        assert!(
            teammate_view
                .apply_background_event(&UiEvent::StreamToolCall("读取 · 查看卡片渲染".into()))
        );
        state
            .session_live_views
            .insert("sess-frontend".into(), teammate_view);

        let mut subagent_view = SessionLiveView::default();
        assert!(subagent_view.apply_background_event(&UiEvent::TurnStarted));
        assert!(subagent_view.apply_background_event(&UiEvent::StreamReasoning("分析任务".into())));
        state.session_live_views.insert("sess-sub".into(), subagent_view);

        let cards = project_right_cards(&state, 13_000);
        let frontend = cards
            .iter()
            .find(|card| card.display_name == "前端")
            .expect("frontend card");
        assert_eq!(frontend.state, AgentVisualState::Busy);
        assert_eq!(frontend.phase, AgentLivePhase::ExecutingTool);
        assert_eq!(frontend.detail.text, "查看卡片渲染");
        assert_eq!(frontend.elapsed.as_deref(), Some("12秒"));

        let subagent = cards
            .iter()
            .find(|card| card.display_name == "修复卡片摘要")
            .expect("subagent card");
        assert_eq!(subagent.state, AgentVisualState::Busy);
        assert_eq!(subagent.phase, AgentLivePhase::Thinking);
        assert_eq!(subagent.elapsed.as_deref(), Some("12秒"));
    }

    #[test]
    fn card_summary_tracks_background_turn_lifecycle_and_drops_stale_description() {
        let mut state = TuiState {
            agent_roster_state: Some(AgentRosterState::new(vec![{
            let mut entry = roster_entry("frontend", "running");
            entry.driving = true;
            entry
        }])),
            ..Default::default()
        };
        let mut view = SessionLiveView::default();
        assert!(view.apply_background_event(&UiEvent::TurnStarted));
        state.session_live_views.insert("sess-frontend".into(), view);

        let summary = |state: &TuiState| {
            project_right_cards(state, 2_000)
                .into_iter()
                .find(|card| card.display_name == "前端")
                .map(|card| (card.phase, card.detail.text))
                .expect("frontend card")
        };

        assert_eq!(summary(&state), (AgentLivePhase::WaitingResponse, String::new()));

        let view = state.session_live_views.get_mut("sess-frontend").unwrap();
        assert!(view.apply_background_event(&UiEvent::ModelCallStarted));
        assert_eq!(summary(&state), (AgentLivePhase::WaitingResponse, String::new()));

        let view = state.session_live_views.get_mut("sess-frontend").unwrap();
        assert!(view.apply_background_event(&UiEvent::StreamReasoning("分析卡片".into())));
        assert_eq!(summary(&state), (AgentLivePhase::Thinking, String::new()));

        let view = state.session_live_views.get_mut("sess-frontend").unwrap();
        assert!(
            view.apply_background_event(&UiEvent::StreamToolCall("读取 · 查看卡片渲染".into()))
        );
        assert_eq!(
            summary(&state),
            (AgentLivePhase::ExecutingTool, "查看卡片渲染".to_string())
        );

        // 工具结果回来 → 首行切回「生成中」，二行携带刚完成的工具描述以待 dwell 自然衔接。
        let view = state.session_live_views.get_mut("sess-frontend").unwrap();
        assert!(
            view.apply_background_event(&UiEvent::StreamToolResult("读取 · 查看卡片渲染".into()))
        );
        assert_eq!(
            summary(&state),
            (AgentLivePhase::Generating, "查看卡片渲染".to_string())
        );

        // 再次进入工具执行后挂起（等待用户作答/审批）：不得残留工具描述或运行态。
        let view = state.session_live_views.get_mut("sess-frontend").unwrap();
        assert!(
            view.apply_background_event(&UiEvent::StreamToolCall("运行 · 整理待办清单".into()))
        );
        assert_eq!(
            summary(&state),
            (AgentLivePhase::ExecutingTool, "整理待办清单".to_string())
        );
        let view = state.session_live_views.get_mut("sess-frontend").unwrap();
        assert!(view.apply_background_event(&UiEvent::TurnSuspended {
            run_id: Some("req-1".into()),
        }));
        assert_eq!(
            summary(&state),
            (AgentLivePhase::NeedsYou, "等待确认".to_string()),
            "挂起后不得残留运行态或旧描述"
        );
        let suspended = project_right_cards(&state, 2_000)
            .into_iter()
            .find(|card| card.display_name == "前端")
            .expect("frontend card");
        assert_eq!(suspended.state, AgentVisualState::NeedsYou);

        // 续轮开启后恢复等待响应态。
        let view = state.session_live_views.get_mut("sess-frontend").unwrap();
        assert!(view.apply_background_event(&UiEvent::TurnStarted));
        assert_eq!(summary(&state), (AgentLivePhase::WaitingResponse, String::new()));

        // 轮次收口 → 不再输出运行摘要（回落搭档静态摘要口径）。
        let view = state.session_live_views.get_mut("sess-frontend").unwrap();
        assert!(view.apply_background_event(&UiEvent::StreamCompleted));
        let card = project_right_cards(&state, 2_000)
            .into_iter()
            .find(|card| card.display_name == "前端")
            .expect("frontend card");
        assert!(!card.detail.text.contains("查看卡片渲染"));
    }

    #[test]
    fn stale_live_view_cannot_override_roster_terminal_state_or_leak_old_error_into_busy() {
        let mut state = TuiState {
            agent_roster_state: Some(AgentRosterState::new(vec![
            AgentRosterEntry {
                target: "done-tm".into(),
                name: "done-tm".into(),
                role: "qa".into(),
                status: "completed".into(),
                pending_inbox: 0,
                driving: false,
                session_id: Some("s-done".into()),
                model: None,
                started_at_ms: Some(1_000),
                finished_at_ms: Some(5_000),
                last_error: Some("陈旧错误".into()),
            },
            AgentRosterEntry {
                target: "rerun-tm".into(),
                name: "rerun-tm".into(),
                role: "dev".into(),
                status: "running".into(),
                pending_inbox: 0,
                driving: true,
                session_id: Some("s-rerun".into()),
                model: None,
                started_at_ms: Some(1_000),
                finished_at_ms: None,
                last_error: None,
            },
        ])),
            ..Default::default()
        };
        let stale_busy = SessionLiveView {
            is_streaming: true,
            runtime_mode: RuntimeMode::Thinking,
            ..Default::default()
        };
        state.session_live_views.insert("s-done".into(), stale_busy);

        let stale_err = SessionLiveView {
            runtime_mode: RuntimeMode::Failed("上一轮超时".into()),
            ..Default::default()
        };
        state.session_live_views.insert("s-rerun".into(), stale_err);

        let cards = project_right_cards(&state, 10_000);
        let done_card = cards.iter().find(|c| c.display_name == "done-tm").unwrap();
        assert_eq!(done_card.state, AgentVisualState::Idle);

        let rerun_card = cards.iter().find(|c| c.display_name == "rerun-tm").unwrap();
        assert_eq!(rerun_card.state, AgentVisualState::Busy);
        assert_eq!(rerun_card.phase, AgentLivePhase::ExecutingTool);
    }
}
