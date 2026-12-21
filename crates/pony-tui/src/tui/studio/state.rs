//! 工坊模式（Studio Mode）视图状态机与交互焦点（纯数据 + 纯状态转移，零 TTY 依赖）。

use std::collections::HashMap;

use crate::tui::status_dwell::{StatusCandidate, StatusDwell, StatusTone};
use crate::tui::studio::avatar_native::{NativeAvatarPlacement, NativeGraphicsProtocol};

/// 双栏工坊模式的最小终端宽度；低于此宽度自动回退为消息流模式。
pub const STUDIO_MIN_WIDTH: u16 = 100;
/// 双栏工坊模式的最小终端高度；低于此高度自动回退为消息流模式。
pub const STUDIO_MIN_HEIGHT: u16 = 12;

/// 忙碌/待拍板头像微动效节拍（毫秒）：复用主循环帧节拍，全员空闲时 0 重绘。
pub const STUDIO_AVATAR_TICK_MS: u64 = 500;

/// 主界面布局模式。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ViewMode {
    /// 现有单栏消息流模式（默认）。
    #[default]
    Stream,
    /// 多智能体双栏工坊模式（左主理对话 + 右智能体网格）。
    Studio,
}

impl ViewMode {
    #[must_use]
    pub const fn toggled(self) -> Self {
        match self {
            Self::Stream => Self::Studio,
            Self::Studio => Self::Stream,
        }
    }

    /// 底部 Footer 右侧显示的「切换目标模式」标签。
    #[must_use]
    pub const fn toggle_target_label(self) -> &'static str {
        match self {
            Self::Stream => "工坊",
            Self::Studio => "消息流",
        }
    }
}

/// 智能体身份分类（统一角标文案：`主理` / `搭档` / `外援`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AgentRoleKind {
    Lead,
    Teammate,
    Subagent,
}

impl AgentRoleKind {
    #[must_use]
    pub const fn badge_label(self) -> &'static str {
        self.badge_label_for(crate::tui::i18n::Locale::ZhCn)
    }

    #[must_use]
    pub const fn badge_label_for(self, locale: crate::tui::i18n::Locale) -> &'static str {
        let roles = crate::tui::i18n::ui_strings(locale).roles;
        match self {
            Self::Lead => roles.lead,
            Self::Teammate => roles.teammate,
            Self::Subagent => roles.subagent,
        }
    }
}

/// 智能体视觉状态（排序契约：待拍板 > 忙碌 > 异常 > 空闲）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AgentVisualState {
    /// 需要人类介入拍板/审批/回答（最高优先级，琥珀告警色 + 呼吸动效）。
    NeedsYou = 0,
    /// 正在执行任务（翡翠/青苔/暖梅 3 阶彩色 + 微动效）。
    Busy = 1,
    /// 执行异常或失败（降级排在忙碌之后，因主理会自动修复或重派；珊瑚告警色静默）。
    Error = 2,
    /// 常驻搭档空闲待命（灰阶闭眼，零动效）。
    Idle = 3,
}

impl AgentVisualState {
    #[must_use]
    pub const fn sort_rank(self) -> u8 {
        match self {
            Self::NeedsYou => 0,
            Self::Busy => 1,
            Self::Error => 2,
            Self::Idle => 3,
        }
    }

    /// 该状态是否需要定时推进头像动效帧（异常与空闲静默，0 重绘）。
    #[must_use]
    pub const fn animates_avatar(self) -> bool {
        matches!(self, Self::NeedsYou | Self::Busy)
    }

    /// 该状态是否需要把状态摘要文案同步着为告警色。
    #[must_use]
    pub const fn is_alert_text(self) -> bool {
        matches!(self, Self::NeedsYou | Self::Error)
    }
}

/// 右栏焦点态：网格总览 vs 原地轮次消息详情。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum StudioFocus {
    /// 右栏展示智能体卡片网格。
    #[default]
    Grid,
    /// 右栏原地展开选中智能体的纯轮次消息详情（左栏保持锚定）。
    Detail {
        agent_key: String,
        scroll_offset: u16,
        stick_to_bottom: bool,
    },
}

/// 输入框 `@搭档` 插队补全浮层状态（仅列出可对话的常驻搭档）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MentionPickerState {
    pub query: String,
    pub selected: usize,
}

/// 工坊模式运行时状态（挂载于 `TuiState.studio`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StudioState {
    pub mode: ViewMode,
    pub selected_index: usize,
    pub grid_scroll_row: usize,
    pub focus: StudioFocus,
    pub mention_picker: Option<MentionPickerState>,
    /// 左栏 `Ctrl+O` 目标与任务面板开关（展示目标 + 团队任务 + 会话待办）。
    pub show_goal_tasks: bool,
    /// 左栏目标与任务面板滚动偏移。
    pub goal_tasks_scroll: u16,
    pub last_avatar_tick_ms: u64,
    pub avatar_frame: u8,
    pub last_grid_cols: usize,
    /// 探测到的现代终端原生像素协议（默认 `None` 走通用四分块，生产事件循环入口按环境启用）。
    pub native_graphics: NativeGraphicsProtocol,
    /// 当帧渲染阶段收集的原生 16×16 头像放置列表（由同步帧后置钩子原子提交）。
    pub pending_native_avatars: Vec<NativeAvatarPlacement>,
    /// 上一帧已提交至终端的原生头像放置列表（用于增量对比与切出清理）。
    pub last_native_avatars: Vec<NativeAvatarPlacement>,
    /// 各智能体卡片第二行（工具描述/错误）独立防闪烁状态机：每卡单槽覆盖、零排队积压。
    pub card_detail_dwells: HashMap<String, StatusDwell>,
    /// 最近一帧是否实际按工坊双栏渲染（用于选区命中与自动复制区分工坊/消息流数据源）。
    pub last_frame_rendered_studio: bool,
}

impl StudioState {
    /// 切换 `Stream ↔ Studio`，切回消息流时顺带收起右栏详情、左栏目标任务与 `@` 补全浮层。
    pub fn toggle_mode(&mut self) -> ViewMode {
        self.mode = self.mode.toggled();
        if self.mode == ViewMode::Stream {
            self.focus = StudioFocus::Grid;
            self.mention_picker = None;
            self.show_goal_tasks = false;
            self.goal_tasks_scroll = 0;
            self.card_detail_dwells.clear();
        }
        self.mode
    }

    /// 切换左栏目标与任务视图（`Ctrl+O`），返回切换后的开启状态。
    pub fn toggle_goal_tasks(&mut self) -> bool {
        self.show_goal_tasks = !self.show_goal_tasks;
        self.goal_tasks_scroll = 0;
        self.show_goal_tasks
    }

    /// 关闭左栏目标与任务视图，若原本开启则返回 `true`。
    pub fn close_goal_tasks(&mut self) -> bool {
        if self.show_goal_tasks {
            self.show_goal_tasks = false;
            self.goal_tasks_scroll = 0;
            true
        } else {
            false
        }
    }

    /// 当前终端尺寸下是否实际按工坊双栏渲染（窄终端 `< 100` 列自动回退消息流）。
    #[must_use]
    pub const fn is_active_for_width(&self, terminal_width: u16) -> bool {
        matches!(self.mode, ViewMode::Studio) && terminal_width >= STUDIO_MIN_WIDTH
    }

    /// 当前终端宽高下是否实际按工坊双栏渲染（过窄或过矮自动回退消息流）。
    #[must_use]
    pub const fn is_active_for_size(&self, terminal_width: u16, terminal_height: u16) -> bool {
        self.is_active_for_width(terminal_width) && terminal_height >= STUDIO_MIN_HEIGHT
    }

    /// 最近一次渲染采用的右栏网格列数（未渲染过时回退为 1）。
    #[must_use]
    pub const fn effective_grid_cols(&self) -> usize {
        if self.last_grid_cols == 0 {
            1
        } else {
            self.last_grid_cols
        }
    }

    /// 右栏当前是否处于原地轮次详情视图。
    #[must_use]
    pub const fn is_in_detail(&self) -> bool {
        matches!(self.focus, StudioFocus::Detail { .. })
    }

    /// 钳制选中卡片下标，防止外援退场后越界。
    pub fn clamp_selection(&mut self, card_count: usize) {
        if card_count == 0 {
            self.selected_index = 0;
            self.grid_scroll_row = 0;
        } else if self.selected_index >= card_count {
            self.selected_index = card_count - 1;
        }
    }

    /// 2 列网格方向移动选卡（左/右/上/下）。
    pub fn move_selection(&mut self, dx: isize, dy: isize, card_count: usize, cols: usize) {
        if card_count == 0 || cols == 0 {
            self.selected_index = 0;
            return;
        }
        self.clamp_selection(card_count);
        let row = self.selected_index / cols;
        let col = self.selected_index % cols;
        let max_row = (card_count - 1) / cols;
        let next_row = row.saturating_add_signed(dy).min(max_row);
        let next_col = col.saturating_add_signed(dx).min(cols - 1);
        let candidate = next_row * cols + next_col;
        self.selected_index = candidate.min(card_count - 1);
    }

    /// 进入右栏原地轮次详情（默认吸附底部展示最新轮次）。
    pub fn enter_detail(&mut self, agent_key: impl Into<String>) {
        self.focus = StudioFocus::Detail {
            agent_key: agent_key.into(),
            scroll_offset: 0,
            stick_to_bottom: true,
        };
    }

    /// 退出右栏详情，回到智能体网格。
    pub fn exit_detail(&mut self) -> bool {
        if self.is_in_detail() {
            self.focus = StudioFocus::Grid;
            true
        } else {
            false
        }
    }

    /// 按 500ms 节拍推进像素头像动效帧；仅在存在需要动效的智能体时推进并返回 `true`。
    #[expect(clippy::fn_params_excessive_bools, reason = "单布尔动画门控参数语义明确")]
    pub fn advance_avatar_frame_if_due(&mut self, now_ms: u64, has_animating_agent: bool) -> bool {
        if !has_animating_agent {
            return false;
        }
        if now_ms < self.last_avatar_tick_ms {
            self.last_avatar_tick_ms = now_ms;
            return false;
        }
        if now_ms.saturating_sub(self.last_avatar_tick_ms) >= STUDIO_AVATAR_TICK_MS {
            self.last_avatar_tick_ms = now_ms;
            self.avatar_frame = self.avatar_frame.wrapping_add(1);
            true
        } else {
            false
        }
    }

    /// 喂入单张卡片第二行的最新候选，返回受 min-dwell 约束的当前可见 `(text, tone)`。
    ///
    /// 复用全局 [`StatusDwell`]：普通工具摘要驻留满 `STATUS_DWELL_MS` 防一闪而过，
    /// 高频新候选覆盖单槽 pending（零排队积压），错误/待拍板走 `Immediate` 立刻抢占。
    pub fn observe_card_detail(
        &mut self,
        agent_key: &str,
        now_ms: u64,
        candidate: StatusCandidate,
    ) -> (String, StatusTone) {
        let dwell = self
            .card_detail_dwells
            .entry(agent_key.to_string())
            .or_default();
        dwell.observe(now_ms, candidate);
        let text = dwell.visible_text().unwrap_or_default().to_string();
        let tone = dwell.visible_tone().unwrap_or(StatusTone::Faint);
        (text, tone)
    }

    /// 清理已退场外援的 dwell 状态，避免长会话内存累积。
    pub fn prune_card_detail_dwells(&mut self, active_keys: &[&str]) {
        self.card_detail_dwells
            .retain(|key, _| active_keys.iter().any(|active| active == key));
    }

    /// 所有工坊卡片中最早需要唤醒重绘的 dwell 到点时刻（全员无 pending 时返回 `None`，0 唤醒）。
    #[must_use]
    pub fn next_detail_dwell_wake_ms(&self) -> Option<u64> {
        self.card_detail_dwells
            .values()
            .filter_map(StatusDwell::next_wake_ms)
            .min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visual_state_sort_order_demotes_error_below_busy() {
        let mut states = [
            AgentVisualState::Idle,
            AgentVisualState::Error,
            AgentVisualState::Busy,
            AgentVisualState::NeedsYou,
        ];
        states.sort_by_key(|s| s.sort_rank());
        assert_eq!(
            states,
            [
                AgentVisualState::NeedsYou,
                AgentVisualState::Busy,
                AgentVisualState::Error,
                AgentVisualState::Idle,
            ]
        );
    }

    #[test]
    fn role_badges_match_studio_naming_contract() {
        assert_eq!(AgentRoleKind::Lead.badge_label(), "主管");
        assert_eq!(AgentRoleKind::Teammate.badge_label(), "搭档");
        assert_eq!(AgentRoleKind::Subagent.badge_label(), "外援");
    }

    #[test]
    fn narrow_terminal_falls_back_to_stream_mode() {
        let mut s = StudioState::default();
        assert!(!s.is_active_for_width(140));
        assert_eq!(s.toggle_mode(), ViewMode::Studio);
        assert!(!s.is_active_for_width(STUDIO_MIN_WIDTH - 1));
        assert!(s.is_active_for_width(STUDIO_MIN_WIDTH));
    }

    #[test]
    fn goal_tasks_toggle_resets_when_leaving_studio() {
        let mut s = StudioState::default();
        s.toggle_mode();
        assert!(s.toggle_goal_tasks());
        s.goal_tasks_scroll = 5;
        assert_eq!(s.toggle_mode(), ViewMode::Stream);
        assert!(!s.show_goal_tasks);
        assert_eq!(s.goal_tasks_scroll, 0);
    }

    #[test]
    fn avatar_tick_is_idle_zero_redraw_and_paces_at_500ms() {
        let mut s = StudioState::default();
        assert!(!s.advance_avatar_frame_if_due(1000, false));
        assert_eq!(s.avatar_frame, 0);

        assert!(s.advance_avatar_frame_if_due(1000, true));
        assert_eq!(s.avatar_frame, 1);
        assert!(!s.advance_avatar_frame_if_due(1300, true));
        assert_eq!(s.avatar_frame, 1);
        assert!(s.advance_avatar_frame_if_due(1500, true));
        assert_eq!(s.avatar_frame, 2);
    }

    #[test]
    fn grid_selection_navigation_clamps_cleanly() {
        let mut s = StudioState::default();
        s.move_selection(1, 0, 5, 2);
        assert_eq!(s.selected_index, 1);
        s.move_selection(0, 2, 5, 2);
        assert_eq!(s.selected_index, 4);
        s.clamp_selection(3);
        assert_eq!(s.selected_index, 2);
    }

    #[test]
    fn card_detail_dwell_prevents_flash_drops_backlog_and_preempts_errors() {
        use crate::tui::status_dwell::STATUS_DWELL_MS;

        let mut s = StudioState::default();
        let (t0, tone0) = s.observe_card_detail(
            "lead",
            100,
            StatusCandidate::normal("读取路由配置", StatusTone::Muted),
        );
        assert_eq!(t0, "读取路由配置");
        assert_eq!(tone0, StatusTone::Muted);
        assert_eq!(s.next_detail_dwell_wake_ms(), None);

        // 高频工具连续到达：被 min-dwell 保护不闪过，且单槽覆盖不积压。
        let (t1, _) = s.observe_card_detail(
            "lead",
            150,
            StatusCandidate::normal("检索单测用例", StatusTone::Muted),
        );
        assert_eq!(t1, "读取路由配置");
        let (t2, _) = s.observe_card_detail(
            "lead",
            200,
            StatusCandidate::normal("运行 cargo test", StatusTone::Muted),
        );
        assert_eq!(t2, "读取路由配置");
        assert_eq!(s.next_detail_dwell_wake_ms(), Some(100 + STATUS_DWELL_MS));

        // 满 min-dwell 直接同步到最新候选，不为中间被覆盖的“检索单测用例”补帧。
        let (t3, _) = s.observe_card_detail(
            "lead",
            100 + STATUS_DWELL_MS,
            StatusCandidate::normal("运行 cargo test", StatusTone::Muted),
        );
        assert_eq!(t3, "运行 cargo test");
        assert_eq!(s.next_detail_dwell_wake_ms(), None);

        // 错误走 Immediate 立即抢占。
        let (t4, tone4) = s.observe_card_detail(
            "lead",
            100 + STATUS_DWELL_MS + 30,
            StatusCandidate::immediate("上游连接超时", StatusTone::Danger),
        );
        assert_eq!(t4, "上游连接超时");
        assert_eq!(tone4, StatusTone::Danger);

        // 退场清理不漏键。
        s.observe_card_detail(
            "subagent:s1",
            2000,
            StatusCandidate::normal("检查日志", StatusTone::Muted),
        );
        s.prune_card_detail_dwells(&["lead"]);
        assert!(s.card_detail_dwells.contains_key("lead"));
        assert!(!s.card_detail_dwells.contains_key("subagent:s1"));
    }
}
