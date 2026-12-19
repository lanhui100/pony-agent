//! 工坊模式（Studio Mode）纯数据投影、排序与纯轮次消息过滤（零 TTY 依赖，全量可单测）。

use crate::tui::protocol::{AgentRosterEntry, SubagentViewRow, TuiTask, TuiTaskStatus};
use crate::tui::studio::avatar::{AvatarSpriteKind, AvatarTone, sprite_for_agent, tone_for_agent};
use crate::tui::studio::state::{AgentRoleKind, AgentVisualState};
use crate::tui::{ChatMessage, InteractionMode, MessageRole, TuiState};

/// 左栏顶部任务进度条数据：仅当会话存在至少 1 条任务时构造，展示 `任务 x/y`（不展示百分比）。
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

/// 统一的智能体卡片视图模型（主理 / 搭档 / 外援完全同构）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StudioAgentCard {
    /// 稳定唯一键（用于焦点保持、详情匹配与确定性头像分配）。
    pub key: String,
    /// 展示名（卡片主标题）。
    pub display_name: String,
    /// 若为常驻搭档，保存可用于 `@搭档` 插队投递的 target 名；主理与外援为 `None`。
    pub mention_target: Option<String>,
    /// 关联的真实会话 ID（用于 Enter 展开右栏纯轮次消息详情）。
    pub session_id: Option<String>,
    pub role: AgentRoleKind,
    pub state: AgentVisualState,
    /// 克制的一句话状态摘要（禁止放操作按钮/快捷键提示）。
    pub summary: String,
    pub sprite: AvatarSpriteKind,
    pub tone: AvatarTone,
}

/// 纯轮次消息条（彻底剔除工具调用与思考过程）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnMessageKind {
    User,
    Agent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnMessageItem {
    pub kind: TurnMessageKind,
    pub content: String,
}

/// 从 `TuiState` 投影任务进度条：仅存在任务时返回 `Some`，无任务时返回 `None`（界面隐藏进度条）。
#[must_use]
pub fn project_task_progress(state: &TuiState) -> Option<StudioTaskProgress> {
    let tasks: &[TuiTask] = if let Some(board) = state.task_board_state.as_ref() {
        &board.tasks
    } else if let Some(todos) = state.todos_state.as_ref() {
        todos
    } else {
        return None;
    };

    if tasks.is_empty() {
        return None;
    }

    let total = tasks.len();
    let done = tasks
        .iter()
        .filter(|t| t.status == TuiTaskStatus::Completed)
        .count();
    let title = state
        .goal_state
        .as_ref()
        .map(|g| g.objective.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            tasks
                .iter()
                .find(|t| t.status == TuiTaskStatus::InProgress)
                .or_else(|| tasks.first())
                .map(|t| t.subject.clone())
        })
        .unwrap_or_else(|| "当前任务".to_string());

    Some(StudioTaskProgress { title, done, total })
}

/// 投影左栏固定锚定的主理（Lead）卡片。
#[must_use]
pub fn project_lead_card(state: &TuiState) -> StudioAgentCard {
    let needs_you = state.pending_request.is_some()
        || matches!(
            state.mode,
            InteractionMode::AskUserQuestion | InteractionMode::PermissionApproval
        );
    let busy = state.is_streaming || state.stopping_turn_id.is_some();

    let (visual_state, summary) = if needs_you {
        (AgentVisualState::NeedsYou, "待拍板 · 等待你的确认".to_string())
    } else if state.stopping_turn_id.is_some() {
        (AgentVisualState::Busy, "正在收口本轮…".to_string())
    } else if busy {
        let s = state.status_text.trim();
        let text = if s.is_empty() {
            "编排中…".to_string()
        } else {
            s.to_string()
        };
        (AgentVisualState::Busy, text)
    } else {
        (AgentVisualState::Idle, "空闲".to_string())
    };

    StudioAgentCard {
        key: "lead".to_string(),
        display_name: "Lead".to_string(),
        mention_target: None,
        session_id: Some(state.session_id.clone()),
        role: AgentRoleKind::Lead,
        state: visual_state,
        summary,
        sprite: sprite_for_agent(AgentRoleKind::Lead, "lead"),
        tone: tone_for_agent(AgentRoleKind::Lead, "lead"),
    }
}

fn format_elapsed_compact(started_at_ms: u64, now_ms: u64) -> String {
    if started_at_ms == 0 || now_ms <= started_at_ms {
        return String::new();
    }
    let secs = (now_ms - started_at_ms) / 1000;
    if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m{}s", secs / 60, secs % 60)
    }
}

fn project_teammate_card(entry: &AgentRosterEntry, now_ms: u64) -> StudioAgentCard {
    let status_lower = entry.status.to_ascii_lowercase();
    let needs_you = status_lower.contains("approval")
        || status_lower.contains("waiting_user")
        || status_lower.contains("needs_you");
    let is_busy = !needs_you
        && (entry.driving
            || status_lower.contains("run")
            || status_lower.contains("busy")
            || status_lower.contains("active"));
    let is_error = !needs_you
        && !is_busy
        && (entry.last_error.is_some()
            || status_lower.contains("err")
            || status_lower.contains("fail"));

    let (visual_state, summary) = if needs_you {
        (AgentVisualState::NeedsYou, format!("{} · 待拍板", entry.role))
    } else if is_busy {
        let elapsed = entry
            .started_at_ms
            .map(|s| format_elapsed_compact(s, now_ms))
            .filter(|t| !t.is_empty());
        let label = match elapsed {
            Some(t) => format!("{} · {t}", entry.role),
            None => format!("{} · 运行中", entry.role),
        };
        (AgentVisualState::Busy, label)
    } else if is_error {
        let err = entry
            .last_error
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("执行异常 · 待重派");
        (AgentVisualState::Error, err.to_string())
    } else {
        (AgentVisualState::Idle, "空闲".to_string())
    };

    let key = format!("teammate:{}", entry.target);
    let display_name = if entry.name.trim().is_empty() {
        entry.target.clone()
    } else {
        entry.name.clone()
    };

    StudioAgentCard {
        sprite: sprite_for_agent(AgentRoleKind::Teammate, &key),
        tone: tone_for_agent(AgentRoleKind::Teammate, &key),
        key,
        display_name,
        mention_target: Some(entry.target.clone()),
        session_id: entry.session_id.clone(),
        role: AgentRoleKind::Teammate,
        state: visual_state,
        summary,
    }
}

fn project_subagent_card(row: &SubagentViewRow, now_ms: u64) -> Option<StudioAgentCard> {
    use pony_agent_core::agent::orchestration::SubagentRunStatus;
    // 已完成的外援自动退场（不保留底部「已收口」行，历史记录由 Ctrl+T 抽屉兜底）。
    let (visual_state, summary) = match row.status {
        SubagentRunStatus::WaitingApproval => {
            let desc = row.description.trim();
            let text = if desc.is_empty() {
                "待拍板 · 等待确认".to_string()
            } else {
                format!("待拍板 · {desc}")
            };
            (AgentVisualState::NeedsYou, text)
        }
        SubagentRunStatus::Running => {
            let elapsed = format_elapsed_compact(row.started_at_ms, now_ms);
            let desc = row.description.trim();
            let text = match (desc.is_empty(), elapsed.is_empty()) {
                (false, false) => format!("{desc} · {elapsed}"),
                (false, true) => desc.to_string(),
                (true, false) => format!("运行中 · {elapsed}"),
                (true, true) => "运行中".to_string(),
            };
            (AgentVisualState::Busy, text)
        }
        SubagentRunStatus::Failed => {
            let err = row
                .error
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("执行异常 · 待重派");
            (AgentVisualState::Error, err.to_string())
        }
        SubagentRunStatus::Completed => return None,
    };

    let key = format!("subagent:{}", row.session_id);
    let display_name = row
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

    Some(StudioAgentCard {
        sprite: sprite_for_agent(AgentRoleKind::Subagent, &key),
        tone: tone_for_agent(AgentRoleKind::Subagent, &key),
        key,
        display_name,
        mention_target: None,
        session_id: Some(row.session_id.clone()),
        role: AgentRoleKind::Subagent,
        state: visual_state,
        summary,
    })
}

/// 投影右栏全部在场智能体卡片（搭档 + 活跃/异常外援），按 `待拍板 > 忙碌 > 异常 > 空闲` 排序。
#[must_use]
pub fn project_right_cards(state: &TuiState, now_ms: u64) -> Vec<StudioAgentCard> {
    let mut cards = Vec::new();

    if let Some(roster) = state.agent_roster_state.as_ref() {
        for entry in &roster.entries {
            if entry.target.eq_ignore_ascii_case("lead") {
                continue;
            }
            cards.push(project_teammate_card(entry, now_ms));
        }
    }

    for row in &state.subagent_runs {
        if let Some(card) = project_subagent_card(row, now_ms) {
            cards.push(card);
        }
    }

    cards.sort_by(|a, b| {
        a.state
            .sort_rank()
            .cmp(&b.state.sort_rank())
            .then_with(|| (a.role != AgentRoleKind::Teammate).cmp(&(b.role != AgentRoleKind::Teammate)))
            .then_with(|| a.display_name.cmp(&b.display_name))
    });

    cards
}

/// 提取纯轮次消息（仅保留用户任务起点与智能体轮次回复，彻底过滤工具调用与思考过程）。
#[must_use]
pub fn extract_turn_only_messages(messages: &[ChatMessage]) -> Vec<TurnMessageItem> {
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
                MessageRole::ToolCall
                | MessageRole::ToolResult
                | MessageRole::Thinking
                | MessageRole::System => None,
            }
        })
        .collect()
}

/// 收集可 `@搭档` 插队补全的常驻搭档 target 列表（按输入前缀过滤）。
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
    use crate::tui::protocol::AgentRosterState;
    use pony_agent_core::agent::orchestration::SubagentRunStatus;

    #[test]
    fn task_progress_is_none_without_tasks_and_uses_xy_without_percent() {
        let mut state = TuiState::default();
        assert!(project_task_progress(&state).is_none());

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
    fn right_cards_sort_busy_above_error_above_idle_and_hide_completed_subagents() {
        let mut state = TuiState::default();
        state.agent_roster_state = Some(AgentRosterState::new(vec![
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
        ]));
        state.subagent_runs = vec![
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
        ];

        let cards = project_right_cards(&state, 13_000);
        let names: Vec<&str> = cards.iter().map(|c| c.display_name.as_str()).collect();
        assert_eq!(names, vec!["tester", "cargo-test", "reviewer", "docs"]);
        assert_eq!(cards[0].state, AgentVisualState::Busy);
        assert_eq!(cards[1].state, AgentVisualState::Busy);
        assert_eq!(cards[2].state, AgentVisualState::Error);
        assert_eq!(cards[3].state, AgentVisualState::Idle);
    }

    #[test]
    fn subagent_waiting_approval_maps_to_needs_you_and_sorts_first() {
        let mut state = TuiState::default();
        state.subagent_runs = vec![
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
        ];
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
    }
}
