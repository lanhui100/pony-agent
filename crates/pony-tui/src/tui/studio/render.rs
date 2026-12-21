//! 工坊模式（Studio Mode）双栏渲染器（复用顶部 Header，6×6 像素头像，Markdown 轮次渲染，Footer 统一快捷键与模型别名）。

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::tui::protocol::{TuiTask, TuiTaskStatus};
use crate::tui::render::CHAT_BOTTOM_GAP;
use crate::tui::render::composer::composer_display_text;
use crate::tui::render::messages::{MessageRenderCtx, message_lines_and_meta_with_ctx};
use crate::tui::selection::{LineBreakKind, LineCopyMeta, apply_selection_highlight};
use crate::tui::studio::avatar::{AVATAR_COLS, AVATAR_ROWS, render_avatar_lines};
use crate::tui::studio::avatar_native::{
    NATIVE_AVATAR_COLS, NATIVE_AVATAR_ROWS, NativeAvatarPlacement,
};
use crate::tui::scroll_motion::{
    agent_running_frame, executing_tool_frame, mode_status_icon, spinner_frame,
};
use crate::tui::status_dwell::StatusTone;
use crate::tui::studio::model::{
    AgentLivePhase, StudioAgentCard, StudioTaskProgress, TurnMessageItem, TurnMessageKind,
    extract_lead_turn_messages, extract_turn_only_messages, matching_mention_targets,
    project_goal_tasks, project_lead_card,
    project_right_cards, project_task_progress,
};
use crate::tui::studio::state::StudioFocus;
use crate::tui::{
    ChatMessage, GLYPH_BLOCKED, GLYPH_CHECK, GLYPH_DONE, GLYPH_FAIL, GLYPH_PAUSED, MessageRole,
    RenderedLines, RuntimeMode, TuiState, faint, hairline, ink, layout_input, muted, now_epoch_ms,
    now_ms, push_user_block_with_meta, str_width, theme, truncate_width, wrap_line,
};

/// 单张智能体卡片固定高度：4 行（方案 A：顶部 1 行呼吸留白 + 首行状态 + 最多 2 行工具 description；单行描述时底部自然留 1 行呼吸感）。
const CARD_HEIGHT: u16 = 4;
/// 卡片右侧文字区域固定高度（首行 + 最多 2 行换行 description）。
const CARD_TEXT_ROWS: u16 = 3;
/// 卡片详情最多展示行数（超长时第 2 行末尾加省略号）。
const CARD_DETAIL_MAX_LINES: usize = 2;
/// 右栏双列卡片的最小可用宽度（确保每张卡至少 27 列，中文名与摘要不挤压）。
const RIGHT_TWO_COL_MIN_WIDTH: u16 = 56;
/// 右栏最大网格列数。
const GRID_COLS: usize = 2;
/// 工坊左栏输入框最大可见正文行数。
const STUDIO_COMPOSER_MAX_LINES: u16 = 4;
/// 主管卡片与下方消息流之间的顶部内边距行数（去除细线，保留呼吸留白）。
const STUDIO_CHAT_TOP_PAD: u16 = 1;
/// 工坊左栏消息流右侧内边距列数，避免正文与用户消息底色紧贴中缝。
const STUDIO_CHAT_RIGHT_PAD: u16 = 2;

fn to_u16(n: usize) -> u16 {
    u16::try_from(n).unwrap_or(u16::MAX)
}

fn fill_rect(f: &mut Frame<'_>, rect: Rect, color: Color) {
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    f.render_widget(Paragraph::new("").style(Style::default().bg(color)), rect);
}

/// 计算工坊双栏 6:4 横向布局（左主理 60% / 中间 3 列发丝线留白 / 右子智能体 40%）。
pub(crate) fn studio_column_geometry(origin_x: u16, total_width: u16) -> (u16, u16, u16, u16) {
    let usable_w = total_width.saturating_sub(3);
    let max_left = usable_w.saturating_sub(22);
    let left_w = u16::try_from((u32::from(usable_w) * 60) / 100)
        .unwrap_or(max_left)
        .min(max_left);
    let divider_x = origin_x.saturating_add(left_w).saturating_add(1);
    let right_x = divider_x.saturating_add(2);
    let right_w = origin_x
        .saturating_add(total_width)
        .saturating_sub(right_x);
    (left_w, divider_x, right_x, right_w)
}

/// 渲染工坊模式主体（位于统一 Header + Hairline 之下，包含左栏、垂直分隔线、右栏与统一 Footer）。
pub fn render_studio_body(f: &mut Frame<'_>, content: Rect, state: &mut TuiState) {
    state.studio.last_frame_rendered_studio = true;
    state.last_input_rect = None;
    state.last_scrollbar_rect = None;
    if content.height < 12 || content.width < 40 {
        state.last_chat_rect = None;
        state.rendered_lines_text.clear();
        state.rendered_lines_meta.clear();
        return;
    }

    let epoch_ms = now_epoch_ms();
    let dwell_now = now_ms();
    let lead_card = project_lead_card(state);
    let right_cards = project_right_cards(state, epoch_ms);
    state.studio.clamp_selection(right_cards.len());
    let lead_detail = state
        .studio
        .observe_card_detail(&lead_card.key, dwell_now, lead_card.detail.clone());
    let right_details: Vec<(String, StatusTone)> = right_cards
        .iter()
        .map(|card| {
            state
                .studio
                .observe_card_detail(&card.key, dwell_now, card.detail.clone())
        })
        .collect();
    let mut active_keys: Vec<&str> = Vec::with_capacity(right_cards.len() + 1);
    active_keys.push(lead_card.key.as_str());
    active_keys.extend(right_cards.iter().map(|c| c.key.as_str()));
    state.studio.prune_card_detail_dwells(&active_keys);

    // 底部 1 行统一 Footer，上方为双栏主区域（y = content.y + 3 起，与消息流模式一致留 1 行呼吸）。
    let body_y = content.y.saturating_add(3);
    let footer_y = content.y.saturating_add(content.height).saturating_sub(1);
    if footer_y <= body_y + 4 {
        state.last_chat_rect = None;
        state.rendered_lines_text.clear();
        state.rendered_lines_meta.clear();
        return;
    }
    let body_h = footer_y.saturating_sub(body_y);

    // 左栏 60% / 右栏 40%（6/4 比例，扣减中间 3 列发丝线留白，保证右栏至少 22 列可用）。
    let (left_w, divider_x, right_x, right_w) = studio_column_geometry(content.x, content.width);

    let left_rect = Rect {
        x: content.x,
        y: body_y,
        width: left_w,
        height: body_h,
    };
    let right_rect = Rect {
        x: right_x,
        y: body_y,
        width: right_w,
        height: body_h,
    };

    render_left_column(f, left_rect, state, &lead_card, (&lead_detail.0, lead_detail.1));
    render_vertical_divider(f, divider_x, body_y, body_h);
    render_right_column(f, right_rect, state, &right_cards, &right_details);

    let footer_rect = Rect {
        x: content.x,
        y: footer_y,
        width: content.width,
        height: 1,
    };
    render_studio_footer(f, footer_rect, state);
}

fn render_vertical_divider(f: &mut Frame<'_>, x: u16, y: u16, height: u16) {
    let lines: Vec<Line<'static>> = (0..height)
        .map(|_| Line::from(Span::styled("│", Style::default().fg(theme::HAIRLINE))))
        .collect();
    f.render_widget(
        Paragraph::new(lines),
        Rect {
            x,
            y,
            width: 1,
            height,
        },
    );
}

/// 左栏四段纵向结构：条件任务进度条 → 固定主理卡 → 主理对话（或 Ctrl+O 目标与任务面板）→ 多行输入框。
fn render_left_column(
    f: &mut Frame<'_>,
    area: Rect,
    state: &mut TuiState,
    lead_card: &StudioAgentCard,
    lead_detail: (&str, StatusTone),
) {
    let mut cursor_y = area.y;
    let bottom_y = area.y.saturating_add(area.height);

    // 1. 条件任务进度条（仅有任务时渲染，无任务时完全收起，不占行）
    if let Some(progress) = project_task_progress(state) {
        if cursor_y + 3 < bottom_y {
            let prog_rect = Rect {
                x: area.x,
                y: cursor_y,
                width: area.width,
                height: 2,
            };
            render_task_progress(f, prog_rect, &progress);
            cursor_y = cursor_y.saturating_add(3);
        }
    }

    // 2. 固定主理卡片（与右侧完全同款，零顶部彩线，零操作按钮）
    if cursor_y + CARD_HEIGHT + 4 < bottom_y {
        let lead_rect = Rect {
            x: area.x,
            y: cursor_y,
            width: area.width,
            height: CARD_HEIGHT,
        };
        let native_out = state
            .studio
            .native_graphics
            .is_enabled()
            .then_some(&mut state.studio.pending_native_avatars);
        render_agent_card(
            f,
            lead_rect,
            lead_card,
            CardSelection::Unselected,
            state.studio.avatar_frame,
            state.spinner_tick,
            lead_detail,
            native_out,
        );
        cursor_y = cursor_y.saturating_add(CARD_HEIGHT).saturating_add(STUDIO_CHAT_TOP_PAD);
    }

    // 3. 动态多行输入框高度（1..=4 行正文 + 上下各 1 行内边距）
    let display = composer_display_text(state);
    let inner_w = usize::from(area.width).saturating_sub(4).max(4);
    let wrapped_lines = layout_input(&display, inner_w);
    let max_composer_h = bottom_y.saturating_sub(cursor_y).max(3);
    let visible_text_lines = to_u16(wrapped_lines.len().max(1))
        .min(STUDIO_COMPOSER_MAX_LINES)
        .min(max_composer_h.saturating_sub(2).max(1));
    let composer_h = visible_text_lines.saturating_add(2).min(max_composer_h);
    let composer_y = bottom_y.saturating_sub(composer_h);

    let mention_candidates = state
        .studio
        .mention_picker
        .as_ref()
        .map_or_else(Vec::new, |p| matching_mention_targets(state, &p.query));
    let avail_above_composer = composer_y.saturating_sub(cursor_y);
    let desired_picker_h: u16 = if mention_candidates.is_empty() {
        0
    } else {
        to_u16(mention_candidates.len().min(4)) + 1
    };
    let picker_h = desired_picker_h.min(avail_above_composer);

    let chat_bottom_limit = composer_y.saturating_sub(picker_h);
    let avail_chat_h = chat_bottom_limit.saturating_sub(cursor_y);
    let bottom_gap = if avail_chat_h > CHAT_BOTTOM_GAP {
        CHAT_BOTTOM_GAP
    } else if avail_chat_h > 1 {
        1
    } else {
        0
    };
    let chat_h = avail_chat_h.saturating_sub(bottom_gap);
    let chat_w = area
        .width
        .saturating_sub(STUDIO_CHAT_RIGHT_PAD)
        .max(area.width.min(12));
    if chat_h > 0 && chat_w > 0 {
        let chat_rect = Rect {
            x: area.x,
            y: cursor_y,
            width: chat_w,
            height: chat_h,
        };
        if state.studio.show_goal_tasks {
            state.last_chat_rect = None;
            state.rendered_lines_text.clear();
            state.rendered_lines_meta.clear();
            let effective = render_goal_tasks_panel(f, chat_rect, state);
            state.studio.goal_tasks_scroll = effective;
        } else {
            state.last_chat_rect = Some(chat_rect);
            let turns = extract_lead_turn_messages(&state.messages);
            render_lead_turn_stream(f, chat_rect, state, &turns, &lead_card.display_name);
        }
    } else {
        state.last_chat_rect = None;
        state.rendered_lines_text.clear();
        state.rendered_lines_meta.clear();
    }

    if picker_h >= 2 {
        let picker_rect = Rect {
            x: area.x,
            y: composer_y.saturating_sub(picker_h),
            width: area.width,
            height: picker_h,
        };
        let sel = state
            .studio
            .mention_picker
            .as_ref()
            .map_or(0, |p| p.selected);
        render_mention_picker(f, picker_rect, state, &mention_candidates, sel);
    }

    let composer_rect = Rect {
        x: area.x,
        y: composer_y,
        width: area.width,
        height: composer_h,
    };
    render_studio_composer(f, composer_rect, &display, &wrapped_lines, state.input_cursor);
}

fn render_task_progress(f: &mut Frame<'_>, area: Rect, progress: &StudioTaskProgress) {
    let w = usize::from(area.width);
    let counter = progress.counter_label();
    let counter_w = str_width(&counter);
    let title_budget = w.saturating_sub(counter_w + 2);
    let title = truncate_width(&progress.title, title_budget);
    let pad = w.saturating_sub(str_width(&title) + counter_w);
    let top_line = Line::from(vec![
        Span::styled(title, ink()),
        Span::raw(" ".repeat(pad)),
        Span::styled(counter, muted()),
    ]);

    let filled = progress.filled_cols(w);
    let empty = w.saturating_sub(filled);
    let bar_line = Line::from(vec![
        Span::styled(
            "━".repeat(filled),
            Style::default().fg(theme::STUDIO_PROG_FILL),
        ),
        Span::styled(
            "─".repeat(empty),
            Style::default().fg(theme::STUDIO_PROG_TRACK),
        ),
    ]);

    f.render_widget(Paragraph::new(vec![top_line, bar_line]), area);
}

/// 卡片摘要是窄栏单行文本：超宽时截断并以省略号收尾，且先清理尾部悬空的 `·` 分隔符。
fn ellipsize_card_summary(text: &str, width: usize) -> String {
    if str_width(text) <= width {
        return text.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let truncated = truncate_width(text, width.saturating_sub(1));
    let cleaned = truncated.trim_end().trim_end_matches('·').trim_end();
    format!("{cleaned}…")
}

fn push_task_section(
    lines: &mut Vec<Line<'static>>,
    title: &str,
    tasks: &[TuiTask],
    width: usize,
) {
    let done = tasks
        .iter()
        .filter(|t| t.status == TuiTaskStatus::Completed)
        .count();
    lines.push(Line::from(vec![
        Span::styled(
            title.to_string(),
            Style::default()
                .fg(theme::INK)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!("  {done}/{}", tasks.len()), muted()),
    ]));
    for task in tasks {
        let (glyph, glyph_style, text_style) = match task.status {
            TuiTaskStatus::Completed => (
                GLYPH_CHECK,
                Style::default().fg(theme::CHECK),
                Style::default().fg(theme::FAINT),
            ),
            TuiTaskStatus::InProgress => (
                "◐",
                Style::default().fg(theme::ACCENT),
                Style::default().fg(theme::INK),
            ),
            TuiTaskStatus::Blocked => (
                GLYPH_BLOCKED,
                Style::default().fg(theme::DANGER),
                Style::default().fg(theme::WARN),
            ),
            TuiTaskStatus::Pending => ("○", faint(), Style::default().fg(theme::INK_SOFT)),
        };
        let mut suffix = String::new();
        if let Some(owner) = task.owner.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            suffix.push_str(" @");
            suffix.push_str(owner);
        }
        if !task.blocked_by.is_empty() && task.status != TuiTaskStatus::Completed {
            suffix.push_str(" [阻塞:");
            suffix.push_str(&task.blocked_by.join(","));
            suffix.push(']');
        }
        let body = format!("{}{}", task.subject.trim(), suffix);
        let row = Line::from(vec![
            Span::styled(format!(" {glyph} "), glyph_style),
            Span::styled(body, text_style),
        ]);
        lines.extend(wrap_line(&row, width));
    }
}

/// 左栏 `Ctrl+O` 目标与任务面板（展示目标、会话任务、团队任务）。
fn render_goal_tasks_panel(f: &mut Frame<'_>, area: Rect, state: &TuiState) -> u16 {
    let w = usize::from(area.width).max(16);
    let view = project_goal_tasks(state);
    let mut lines: Vec<Line<'static>> = Vec::new();

    // 标题行
    let left_title = "目标与任务";
    let right_hint = "Ctrl+O 返回对话";
    let gap = w.saturating_sub(str_width(left_title) + str_width(right_hint));
    lines.push(Line::from(vec![
        Span::styled(
            left_title,
            Style::default()
                .fg(theme::INK)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" ".repeat(gap)),
        Span::styled(right_hint, faint()),
    ]));
    lines.push(Line::from(""));

    // 1. 目标区
    lines.push(Line::from(Span::styled(
        "目标",
        Style::default()
            .fg(theme::INK)
            .add_modifier(Modifier::BOLD),
    )));
    if let Some(goal) = view.goal.as_ref() {
        for raw in goal.objective.lines() {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                lines.extend(wrap_line(
                    &Line::from(Span::styled(
                        format!(" {trimmed}"),
                        Style::default().fg(theme::INK_SOFT),
                    )),
                    w,
                ));
            }
        }
        lines.push(Line::from(Span::styled(
            format!(" 阶段 {} · {}", goal.phase_label, goal.rounds_label),
            muted(),
        )));
        if let Some(reason) = goal.stop_reason.as_deref() {
            lines.extend(wrap_line(
                &Line::from(Span::styled(
                    format!(" {reason}"),
                    Style::default().fg(theme::WARN),
                )),
                w,
            ));
        }
    } else {
        lines.push(Line::from(Span::styled(
            " 当前会话暂无目标（可用 /goal <目标> 创建）",
            faint(),
        )));
    }

    // 2. 会话任务区（位于团队任务上方，与任务抽屉排序一致）
    if !view.session_todos.is_empty() {
        lines.push(Line::from(""));
        push_task_section(&mut lines, "会话任务", &view.session_todos, w);
    }

    // 3. 团队任务区（位于会话任务下方）
    if !view.team_tasks.is_empty() {
        lines.push(Line::from(""));
        push_task_section(&mut lines, "团队任务", &view.team_tasks, w);
    }

    if view.team_tasks.is_empty() && view.session_todos.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(" 暂无进行中或待办任务", faint())));
    }

    let visible = usize::from(area.height);
    let max_scroll = lines.len().saturating_sub(visible);
    let scroll = usize::from(state.studio.goal_tasks_scroll).min(max_scroll);
    let clamped = u16::try_from(scroll).unwrap_or(u16::MAX);
    f.render_widget(
        Paragraph::new(lines)
            .style(Style::default().bg(theme::CANVAS))
            .scroll((clamped, 0)),
        area,
    );
    clamped
}

fn phase_icon_and_color(phase: AgentLivePhase, spinner_tick: usize) -> (&'static str, Color) {
    match phase {
        AgentLivePhase::NeedsYou => (GLYPH_PAUSED, theme::WARN),
        AgentLivePhase::Thinking => (
            mode_status_icon(&RuntimeMode::Thinking, spinner_tick),
            theme::MUTED,
        ),
        AgentLivePhase::WaitingResponse | AgentLivePhase::Preparing => {
            (spinner_frame(spinner_tick), theme::MUTED)
        }
        AgentLivePhase::Generating | AgentLivePhase::ExecutingTool => {
            (agent_running_frame(spinner_tick), theme::ACCENT)
        }
        AgentLivePhase::Stopping => (spinner_frame(spinner_tick), theme::WARN),
        AgentLivePhase::Error => (GLYPH_FAIL, theme::DANGER),
        AgentLivePhase::Interrupted => (GLYPH_PAUSED, theme::MUTED),
        AgentLivePhase::Idle => ("·", theme::FAINT),
    }
}

/// 智能体卡片高亮选中态（避免布尔参数）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CardSelection {
    Unselected,
    Selected,
}

fn build_card_header_line(
    card: &StudioAgentCard,
    selection: CardSelection,
    spinner_tick: usize,
    text_w: usize,
    bg: Color,
) -> Line<'static> {
    let name_style = if selection == CardSelection::Selected {
        Style::default()
            .fg(theme::INK)
            .bg(bg)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(theme::INK).bg(bg)
    };
    let (phase_icon, phase_color) = phase_icon_and_color(card.phase, spinner_tick);
    let phase_icon_style = Style::default().fg(phase_color).bg(bg);
    let phase_text_color = match card.phase {
        AgentLivePhase::NeedsYou => theme::WARN,
        AgentLivePhase::Error => theme::DANGER,
        AgentLivePhase::Idle => theme::FAINT,
        _ => theme::MUTED,
    };
    let phase_text_style = Style::default().fg(phase_text_color).bg(bg);
    let elapsed_style = Style::default().fg(theme::FAINT).bg(bg);

    let phase_label = card.phase_display_label();
    let phase_full = format!(" {phase_icon} {phase_label}");
    let phase_full_w = str_width(&phase_full);
    let phase_icon_only = format!(" {phase_icon}");
    let phase_icon_only_w = str_width(&phase_icon_only);

    let elapsed_str = card
        .elapsed
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let elapsed_w = elapsed_str.map_or(0, str_width);
    let show_elapsed = elapsed_str.is_some() && text_w >= elapsed_w + phase_icon_only_w + 4;
    let left_budget = if show_elapsed {
        text_w.saturating_sub(elapsed_w + 1)
    } else {
        text_w
    };

    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut left_used = 0usize;

    if left_budget >= phase_full_w + 4 {
        let name_budget = left_budget.saturating_sub(phase_full_w);
        let name = truncate_width(&card.display_name, name_budget);
        left_used += str_width(&name) + phase_full_w;
        spans.push(Span::styled(name, name_style));
        spans.push(Span::styled(format!(" {phase_icon} "), phase_icon_style));
        spans.push(Span::styled(phase_label.into_owned(), phase_text_style));
    } else if left_budget >= phase_icon_only_w + 3 {
        let name = truncate_width(&card.display_name, left_budget - phase_icon_only_w);
        left_used += str_width(&name) + phase_icon_only_w;
        spans.push(Span::styled(name, name_style));
        spans.push(Span::styled(phase_icon_only, phase_icon_style));
    } else {
        let name = truncate_width(&card.display_name, left_budget);
        left_used += str_width(&name);
        spans.push(Span::styled(name, name_style));
    }

    if show_elapsed {
        if let Some(el) = elapsed_str {
            let gap = text_w.saturating_sub(left_used + elapsed_w);
            if gap > 0 {
                spans.push(Span::styled(" ".repeat(gap), Style::default().bg(bg)));
            }
            spans.push(Span::styled(el.to_string(), elapsed_style));
        }
    }
    Line::from(spans)
}

/// 构造卡片详情行（工具调用 `description` 或错误信息），单行显示不完时自动换行，最多展示 2 行。
fn build_card_detail_lines(
    phase: AgentLivePhase,
    detail_text: &str,
    tone: StatusTone,
    spinner_tick: usize,
    text_w: usize,
    bg: Color,
) -> Vec<Line<'static>> {
    let trimmed = detail_text.trim();
    if trimmed.is_empty() || text_w == 0 {
        return Vec::new();
    }
    let (icon, icon_color, text_color) = match tone {
        StatusTone::Muted => (
            executing_tool_frame(spinner_tick),
            theme::ACCENT,
            theme::MUTED,
        ),
        StatusTone::Success => (GLYPH_DONE, theme::CHECK, theme::FAINT),
        StatusTone::Warn => {
            let warn_icon = if phase == AgentLivePhase::WaitingResponse {
                spinner_frame(spinner_tick)
            } else {
                GLYPH_PAUSED
            };
            (warn_icon, theme::WARN, theme::WARN)
        }
        StatusTone::Danger => (GLYPH_FAIL, theme::DANGER, theme::DANGER),
        StatusTone::Faint => ("·", theme::FAINT, theme::FAINT),
    };
    let prefix = format!("{icon} ");
    let prefix_w = str_width(&prefix);
    let body_budget = text_w.saturating_sub(prefix_w);
    if body_budget == 0 {
        return Vec::new();
    }

    let text_style = Style::default().fg(text_color).bg(bg);
    if str_width(trimmed) <= body_budget {
        return vec![Line::from(vec![
            Span::styled(prefix, Style::default().fg(icon_color).bg(bg)),
            Span::styled(trimmed.to_string(), text_style),
        ])];
    }

    let wrapped: Vec<String> = wrap_line(&Line::from(trimmed.to_string()), body_budget)
        .into_iter()
        .map(|l| l.to_string())
        .collect();
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(CARD_DETAIL_MAX_LINES);
    if let Some(first) = wrapped.first() {
        lines.push(Line::from(vec![
            Span::styled(prefix, Style::default().fg(icon_color).bg(bg)),
            Span::styled(first.clone(), text_style),
        ]));
    }
    if wrapped.len() >= 2 {
        let second_text = if wrapped.len() == 2 {
            wrapped[1].clone()
        } else {
            let remainder = wrapped[1..].join("");
            ellipsize_card_summary(&remainder, body_budget)
        };
        lines.push(Line::from(vec![
            Span::styled(" ".repeat(prefix_w), Style::default().bg(bg)),
            Span::styled(second_text, text_style),
        ]));
    }
    lines
}

/// 统一的克制智能体卡片（方案 A：4 行呼吸卡）：中性哑光底色、4×2 高密像素头像；
/// 第一行「名字 + 极简状态（工具显示映射中文名）+ 耗时（右对齐）」（零身份角标），
/// 第二行起「工具调用状态图标 + description 摘要 / 错误信息」（最多 2 行自动换行，经 `StatusDwell` 防闪烁驻留）。
#[expect(clippy::too_many_arguments, reason = "卡片绘制需帧、区域、模型、选中态、双动效节拍、驻留详情与原生放置输出")]
pub fn render_agent_card(
    f: &mut Frame<'_>,
    area: Rect,
    card: &StudioAgentCard,
    selection: CardSelection,
    avatar_frame: u8,
    spinner_tick: usize,
    resolved_detail: (&str, StatusTone),
    native_out: Option<&mut Vec<NativeAvatarPlacement>>,
) {
    if area.width < 16 || area.height < CARD_HEIGHT {
        return;
    }
    let bg = if selection == CardSelection::Selected {
        theme::SURFACE_SEL
    } else {
        theme::SURFACE
    };
    fill_rect(f, area, bg);

    // 左侧 4×2 紧凑像素头像（居中于 4 行卡片 y+1..=y+2）：
    // 现代终端登记 24×24 原生放置，通用终端渲染 8×4 四分块大头贴，槽位完全统一。
    if let Some(placements) = native_out {
        let native_rect = Rect {
            x: area.x.saturating_add(1),
            y: area.y.saturating_add(1),
            width: NATIVE_AVATAR_COLS,
            height: NATIVE_AVATAR_ROWS,
        };
        placements.push(NativeAvatarPlacement {
            rect: native_rect,
            sprite: card.sprite,
            tone: card.tone,
            state: card.state,
            frame: avatar_frame,
        });
    } else {
        let avatar_rect = Rect {
            x: area.x.saturating_add(1),
            y: area.y.saturating_add(1),
            width: to_u16(AVATAR_COLS),
            height: to_u16(AVATAR_ROWS),
        };
        let avatar_lines = render_avatar_lines(card.sprite, card.tone, card.state, avatar_frame, bg);
        f.render_widget(Paragraph::new(avatar_lines.to_vec()), avatar_rect);
    }

    let text_x = area.x.saturating_add(to_u16(AVATAR_COLS) + 3);
    let text_w = usize::from(
        area.x
            .saturating_add(area.width)
            .saturating_sub(text_x)
            .saturating_sub(1),
    );
    if text_w < 4 {
        return;
    }

    let header_line = build_card_header_line(card, selection, spinner_tick, text_w, bg);
    let mut lines = Vec::with_capacity(usize::from(CARD_TEXT_ROWS));
    lines.push(header_line);
    lines.extend(build_card_detail_lines(
        card.phase,
        resolved_detail.0,
        resolved_detail.1,
        spinner_tick,
        text_w,
        bg,
    ));

    let text_rect = Rect {
        x: text_x,
        y: area.y.saturating_add(1),
        width: to_u16(text_w),
        height: CARD_TEXT_ROWS,
    };
    f.render_widget(Paragraph::new(lines).style(Style::default().bg(bg)), text_rect);
}

fn render_right_column(
    f: &mut Frame<'_>,
    area: Rect,
    state: &mut TuiState,
    cards: &[StudioAgentCard],
    details: &[(String, StatusTone)],
) {
    if area.width < 18 || area.height < CARD_HEIGHT {
        return;
    }

    let cols = if area.width >= RIGHT_TWO_COL_MIN_WIDTH {
        GRID_COLS
    } else {
        1
    };
    state.studio.last_grid_cols = cols;

    if let StudioFocus::Detail {
        ref agent_key,
        scroll_offset,
        stick_to_bottom,
    } = state.studio.focus
    {
        if let Some((idx, card)) = cards.iter().enumerate().find(|(_, c)| c.key == *agent_key) {
            let detail = details
                .get(idx)
                .map_or(("", StatusTone::Faint), |(t, tone)| (t.as_str(), *tone));
            let (max_scroll, effective) = render_agent_detail(
                f,
                area,
                state,
                card,
                detail,
                u32::from(scroll_offset),
                stick_to_bottom,
            );
            if let StudioFocus::Detail {
                scroll_offset: ref mut off,
                stick_to_bottom: ref mut stick,
                ..
            } = state.studio.focus
            {
                *off = u16::try_from(effective).unwrap_or(u16::MAX);
                if effective >= max_scroll {
                    *stick = true;
                }
            }
            return;
        }
        // 目标外援已退场时自动回到网格
        state.studio.focus = StudioFocus::Grid;
    }

    if cards.is_empty() {
        let empty = vec![
            Line::from(""),
            Line::from(Span::styled("当前为单人模式", muted())),
            Line::from(Span::styled("派发搭档或外援后将在此实时呈现", faint())),
        ];
        f.render_widget(Paragraph::new(empty), area);
        return;
    }

    let h_gap: u16 = 2;
    let card_w = if cols == 2 {
        area.width.saturating_sub(h_gap) / 2
    } else {
        area.width
    };
    let row_stride = CARD_HEIGHT + 1;
    let visible_rows = usize::from((area.height + 1) / row_stride).max(1);
    let total_rows = cards.len().div_ceil(cols);
    let selected_row = state.studio.selected_index / cols;

    if selected_row < state.studio.grid_scroll_row {
        state.studio.grid_scroll_row = selected_row;
    } else if selected_row >= state.studio.grid_scroll_row + visible_rows {
        state.studio.grid_scroll_row = selected_row + 1 - visible_rows;
    }
    let max_scroll = total_rows.saturating_sub(visible_rows);
    if state.studio.grid_scroll_row > max_scroll {
        state.studio.grid_scroll_row = max_scroll;
    }

    let start_row = state.studio.grid_scroll_row;
    for vis_r in 0..visible_rows {
        let r = start_row + vis_r;
        let y = area
            .y
            .saturating_add(to_u16(vis_r).saturating_mul(row_stride));
        if y + CARD_HEIGHT > area.y.saturating_add(area.height) {
            break;
        }
        for c in 0..cols {
            let idx = r * cols + c;
            let Some(card) = cards.get(idx) else {
                break;
            };
            let x = area
                .x
                .saturating_add(to_u16(c).saturating_mul(card_w.saturating_add(h_gap)));
            let rect = Rect {
                x,
                y,
                width: card_w,
                height: CARD_HEIGHT,
            };
            let native_out = state
                .studio
                .native_graphics
                .is_enabled()
                .then_some(&mut state.studio.pending_native_avatars);
            let detail = details
                .get(idx)
                .map_or(("", StatusTone::Faint), |(t, tone)| (t.as_str(), *tone));
            render_agent_card(
                f,
                rect,
                card,
                if idx == state.studio.selected_index { CardSelection::Selected } else { CardSelection::Unselected },
                state.studio.avatar_frame,
                state.spinner_tick,
                detail,
                native_out,
            );
        }
    }
}

/// 右栏原地轮次消息详情：仅展示任务起点与轮次回复（支持 Markdown），彻底隐藏工具调用与思考详情。
#[expect(clippy::fn_params_excessive_bools, reason = "stick_to_bottom 单布尔滚动锚定开关")]
fn render_agent_detail(
    f: &mut Frame<'_>,
    area: Rect,
    state: &mut TuiState,
    card: &StudioAgentCard,
    resolved_detail: (&str, StatusTone),
    scroll_offset: u32,
    stick_to_bottom: bool,
) -> (u32, u32) {
    let header_rect = Rect {
        x: area.x,
        y: area.y,
        width: area.width,
        height: CARD_HEIGHT,
    };
    let native_out = state
        .studio
        .native_graphics
        .is_enabled()
        .then_some(&mut state.studio.pending_native_avatars);
    render_agent_card(
        f,
        header_rect,
        card,
        CardSelection::Selected,
        state.studio.avatar_frame,
        state.spinner_tick,
        resolved_detail,
        native_out,
    );

    let sep_y = area.y.saturating_add(CARD_HEIGHT);
    if sep_y + 2 >= area.y.saturating_add(area.height) {
        return (0, 0);
    }
    f.render_widget(
        Paragraph::new(hairline(usize::from(area.width))),
        Rect {
            x: area.x,
            y: sep_y,
            width: area.width,
            height: 1,
        },
    );

    let body_rect = Rect {
        x: area.x,
        y: sep_y + 1,
        width: area.width,
        height: area
            .y
            .saturating_add(area.height)
            .saturating_sub(sep_y + 1),
    };
    let turns = card
        .session_id
        .as_deref()
        .and_then(|sid| state.session_live_views.get(sid))
        .map_or_else(Vec::new, |view| extract_turn_only_messages(&view.messages));

    if turns.is_empty() {
        let placeholder = vec![
            Line::from(""),
            Line::from(Span::styled("暂无轮次消息", muted())),
        ];
        f.render_widget(Paragraph::new(placeholder), body_rect);
        (0, 0)
    } else {
        render_turn_stream(
            f,
            body_rect,
            &turns,
            &card.display_name,
            scroll_offset,
            stick_to_bottom,
        )
    }
}

fn is_blank_canvas_line(line: &Line<'_>) -> bool {
    line.style.bg.is_none()
        && line
            .spans
            .iter()
            .all(|s| s.style.bg.is_none() && s.content.trim().is_empty())
}

fn trim_rendered_blank_edges(rendered: &mut RenderedLines) {
    while rendered.lines.first().is_some_and(is_blank_canvas_line) {
        rendered.lines.remove(0);
        if !rendered.metas.is_empty() {
            rendered.metas.remove(0);
        }
    }
    while rendered.lines.last().is_some_and(is_blank_canvas_line) {
        rendered.lines.pop();
        rendered.metas.pop();
    }
}

fn build_turn_stream_rendered(
    turns: &[TurnMessageItem],
    agent_label: &str,
    width: usize,
) -> RenderedLines {
    let w = width.max(12);
    let msg_ctx = MessageRenderCtx {
        prev_role: None,
        prev_trailing_blanks: 0,
        is_last: false,
        has_preceding_lines: false,
        spinner_tick: 0,
        hide_process: false,
        thinking_collapsed: false,
        relaxed_spacing: false,
    };
    let mut out = RenderedLines::new();
    for (idx, item) in turns.iter().enumerate() {
        if idx > 0 {
            out.push_blank_line();
        }
        match item.kind {
            TurnMessageKind::User => {
                push_user_block_with_meta(&mut out, &item.content, w);
            }
            TurnMessageKind::Agent => {
                out.push(
                    Line::from(vec![
                        Span::styled("● ", Style::default().fg(theme::ACCENT)),
                        Span::styled(
                            agent_label.to_string(),
                            Style::default()
                                .fg(theme::INK)
                                .add_modifier(Modifier::BOLD),
                        ),
                    ]),
                    LineCopyMeta::content(2, 2 + str_width(agent_label), LineBreakKind::HardBreak),
                );
                let msg = ChatMessage {
                    role: MessageRole::Assistant,
                    content: item.content.clone(),
                    timestamp_ms: 0,
                };
                let mut rendered = message_lines_and_meta_with_ctx(&msg, w, &msg_ctx);
                trim_rendered_blank_edges(&mut rendered);
                out.lines.extend(rendered.lines);
                out.metas.extend(rendered.metas);
            }
            TurnMessageKind::SubagentReport => {
                let msg = ChatMessage {
                    role: MessageRole::System,
                    content: item.content.clone(),
                    timestamp_ms: 0,
                };
                let mut rendered = message_lines_and_meta_with_ctx(&msg, w, &msg_ctx);
                trim_rendered_blank_edges(&mut rendered);
                out.lines.extend(rendered.lines);
                out.metas.extend(rendered.metas);
            }
        }
    }
    out
}

fn render_lead_turn_stream(
    f: &mut Frame<'_>,
    area: Rect,
    state: &mut TuiState,
    turns: &[TurnMessageItem],
    agent_label: &str,
) {
    let rendered = build_turn_stream_rendered(turns, agent_label, usize::from(area.width));
    state.rendered_lines_text = rendered
        .lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect();
    state.rendered_lines_meta = rendered.metas;

    let visible = usize::from(area.height);
    let max_scroll = rendered.lines.len().saturating_sub(visible);
    let scroll = if state.auto_scroll {
        max_scroll
    } else {
        usize::try_from(state.scroll_offset)
            .unwrap_or(max_scroll)
            .min(max_scroll)
    };
    let window_end = (scroll + visible).min(rendered.lines.len());
    let mut window: Vec<Line<'static>> = rendered.lines[scroll..window_end].to_vec();
    let selection_range = state.mouse_selection.normalized_range();
    apply_selection_highlight(&mut window, scroll, selection_range);

    f.render_widget(
        Paragraph::new(window).style(Style::default().bg(theme::CANVAS)),
        area,
    );
    let effective = u32::try_from(scroll).unwrap_or(u32::MAX);
    state.max_scroll_offset = u32::try_from(max_scroll).unwrap_or(u32::MAX);
    state.scroll_offset = effective;
    state.effective_scroll_offset = effective;
}

#[expect(clippy::fn_params_excessive_bools, reason = "stick_to_bottom 单布尔滚动锚定开关")]
fn render_turn_stream(
    f: &mut Frame<'_>,
    area: Rect,
    turns: &[TurnMessageItem],
    agent_label: &str,
    scroll_offset: u32,
    stick_to_bottom: bool,
) -> (u32, u32) {
    let rendered = build_turn_stream_rendered(turns, agent_label, usize::from(area.width));
    let visible = usize::from(area.height);
    let max_scroll = rendered.lines.len().saturating_sub(visible);
    let scroll = if stick_to_bottom {
        max_scroll
    } else {
        usize::try_from(scroll_offset)
            .unwrap_or(max_scroll)
            .min(max_scroll)
    };
    let clamped_u16 = u16::try_from(scroll).unwrap_or(u16::MAX);
    f.render_widget(
        Paragraph::new(rendered.lines)
            .style(Style::default().bg(theme::CANVAS))
            .scroll((clamped_u16, 0)),
        area,
    );
    (
        u32::try_from(max_scroll).unwrap_or(u32::MAX),
        u32::try_from(scroll).unwrap_or(u32::MAX),
    )
}

fn render_mention_picker(
    f: &mut Frame<'_>,
    area: Rect,
    state: &TuiState,
    targets: &[String],
    selected: usize,
) {
    fill_rect(f, area, theme::SURFACE);
    let max_items = usize::from(area.height.saturating_sub(1)).min(4);
    let w = usize::from(area.width).saturating_sub(2).max(4);
    let mut lines = vec![Line::from(Span::styled(
        truncate_width(" @ 搭档插队", w),
        faint(),
    ))];
    for (i, target) in targets.iter().take(max_items).enumerate() {
        let is_sel = i == selected.min(targets.len().saturating_sub(1));
        let style = if is_sel {
            Style::default()
                .fg(theme::INK)
                .bg(theme::SURFACE_SEL)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme::MUTED).bg(theme::SURFACE)
        };
        let label = state
            .agent_roster_state
            .as_ref()
            .and_then(|r| r.entries.iter().find(|e| e.target == *target))
            .map(crate::tui::studio::model::localized_teammate_display_name)
            .filter(|loc| !loc.eq_ignore_ascii_case(target))
            .map_or_else(
                || format!(" @{target}"),
                |loc| format!(" @{target} · {loc}"),
            );
        lines.push(Line::from(Span::styled(truncate_width(&label, w), style)));
    }
    f.render_widget(Paragraph::new(lines), area);
}

/// 将单行输入拆分为普通正文与 `@搭档` 粗体高亮片段（零蓝色）。
fn style_composer_line_with_mentions(text: &str) -> Vec<Span<'static>> {
    let base = Style::default().fg(theme::INK).bg(theme::SURFACE);
    let mention_style = Style::default()
        .fg(theme::INK)
        .bg(theme::STUDIO_BADGE_BG)
        .add_modifier(Modifier::BOLD);
    let mut spans = Vec::new();
    let mut rest = text;
    while let Some(at_pos) = rest.find('@') {
        let before = &rest[..at_pos];
        let valid_boundary = before.is_empty() || before.ends_with(char::is_whitespace);
        if !before.is_empty() {
            spans.push(Span::styled(before.to_string(), base));
        }
        let after_at = &rest[at_pos + 1..];
        let token_len = after_at
            .find(|c: char| c.is_whitespace())
            .unwrap_or(after_at.len());
        if valid_boundary && token_len > 0 {
            let token = &rest[at_pos..at_pos + 1 + token_len];
            spans.push(Span::styled(token.to_string(), mention_style));
            rest = &rest[at_pos + 1 + token_len..];
        } else {
            spans.push(Span::styled("@".to_string(), base));
            rest = after_at;
        }
    }
    if !rest.is_empty() {
        spans.push(Span::styled(rest.to_string(), base));
    }
    spans
}

fn render_studio_composer(
    f: &mut Frame<'_>,
    area: Rect,
    display: &str,
    wrapped_ranges: &[(usize, usize)],
    cursor_char: usize,
) {
    fill_rect(f, area, theme::SURFACE);
    let inner_h = usize::from(area.height.saturating_sub(2)).max(1);
    let inner_w = usize::from(area.width).saturating_sub(4).max(4);
    let inner_rect = Rect {
        x: area.x,
        y: area.y.saturating_add(1),
        width: area.width,
        height: to_u16(inner_h),
    };

    if display.is_empty() {
        let line = Line::from(vec![
            Span::styled(" › ", Style::default().fg(theme::MUTED).bg(theme::SURFACE)),
            Span::styled(
                truncate_width("发给主管，或 @搭档 插队…", inner_w),
                Style::default().fg(theme::FAINT).bg(theme::SURFACE),
            ),
        ]);
        f.render_widget(
            Paragraph::new(line).style(Style::default().bg(theme::SURFACE)),
            inner_rect,
        );
        f.set_cursor_position((area.x.saturating_add(3), area.y.saturating_add(1)));
        return;
    }

    let chars: Vec<char> = display.chars().collect();
    let cursor_row = wrapped_ranges
        .iter()
        .enumerate()
        .find_map(|(idx, &(b_start, b_end))| {
            (cursor_char >= b_start && cursor_char <= b_end).then_some(idx)
        })
        .unwrap_or_else(|| wrapped_ranges.len().saturating_sub(1));
    let max_start = wrapped_ranges.len().saturating_sub(inner_h);
    let start = if cursor_row >= inner_h {
        (cursor_row + 1 - inner_h).min(max_start)
    } else {
        0
    };
    let end = (start + inner_h).min(wrapped_ranges.len());
    let visible = &wrapped_ranges[start..end];
    let lines: Vec<Line<'static>> = visible
        .iter()
        .enumerate()
        .map(|(idx, &(b_start, b_end))| {
            let line_text: String = chars
                .get(b_start..b_end)
                .map(|slice| slice.iter().collect())
                .unwrap_or_default();
            let prefix = if start + idx == 0 { " › " } else { "   " };
            let mut spans = vec![Span::styled(
                prefix,
                Style::default().fg(theme::INK).bg(theme::SURFACE),
            )];
            spans.extend(style_composer_line_with_mentions(&line_text));
            Line::from(spans)
        })
        .collect();
    f.render_widget(
        Paragraph::new(lines).style(Style::default().bg(theme::SURFACE)),
        inner_rect,
    );

    let rel_row = cursor_row
        .saturating_sub(start)
        .min(visible.len().saturating_sub(1));
    let col_w = visible
        .get(rel_row)
        .and_then(|&(a, b)| chars.get(a..cursor_char.clamp(a, b)))
        .map_or(0, |slice| str_width(&slice.iter().collect::<String>()));
    let cx = area
        .x
        .saturating_add(3)
        .saturating_add(to_u16(col_w.min(inner_w)))
        .min(area.x.saturating_add(area.width).saturating_sub(1));
    let cy = area.y.saturating_add(1).saturating_add(to_u16(rel_row));
    f.set_cursor_position((cx, cy));
}

fn render_studio_footer(f: &mut Frame<'_>, area: Rect, state: &TuiState) {
    let active_notice = state
        .status_notice
        .as_ref()
        .filter(|(_, at)| at.elapsed().as_millis() < u128::from(crate::tui::STATUS_NOTICE_TTL_MS))
        .map(|(text, _)| text.as_str())
        .filter(|s| !s.trim().is_empty());
    let (left_text, left_style) = if let Some(notice) = active_notice {
        (notice, Style::default().fg(theme::INK_SOFT))
    } else {
        let hints = match (state.studio.is_in_detail(), state.studio.show_goal_tasks) {
            (true, true) => "Ctrl+↑↓ 滚动   Esc 返回网格   Ctrl+O 返回对话   @ 搭档插队",
            (true, false) => "Ctrl+↑↓ 滚动   Esc 返回网格   Ctrl+O 目标任务   @ 搭档插队",
            (false, true) => "Ctrl+↑↓←→ 选卡   Ctrl+O 返回对话   PgUp/Dn 滚动   @ 搭档插队",
            (false, false) => "Ctrl+↑↓←→ 选卡   Enter 详情   Ctrl+O 目标任务   @ 搭档插队",
        };
        (hints, faint())
    };

    // 右下角：当前模型（优先显示别名） + Ctrl+L 切换提示
    let model_label = state.resolve_model_display_label(&state.model);
    let toggle_label = format!("Ctrl+L {}", state.studio.mode.toggle_target_label());
    let w = usize::from(area.width);

    let mut right_spans: Vec<Span<'static>> = Vec::new();
    let right_w = if model_label.is_empty() {
        let tw = str_width(&toggle_label);
        right_spans.push(Span::styled(toggle_label, faint()));
        tw
    } else {
        let sep = " · ";
        let toggle_w = str_width(&toggle_label);
        let sep_w = str_width(sep);
        let model_budget = w.saturating_sub(toggle_w + sep_w + 10);
        if model_budget >= 6 {
            let shown_model = truncate_width(&model_label, model_budget);
            let total_w = str_width(&shown_model) + sep_w + toggle_w;
            right_spans.push(Span::styled(shown_model, muted()));
            right_spans.push(Span::styled(sep, faint()));
            right_spans.push(Span::styled(toggle_label, faint()));
            total_w
        } else {
            right_spans.push(Span::styled(toggle_label, faint()));
            toggle_w
        }
    };

    let left_budget = w.saturating_sub(right_w + 2);
    let left_clipped = truncate_width(left_text, left_budget);
    let gap = w.saturating_sub(str_width(&left_clipped) + right_w);
    let mut spans = vec![
        Span::styled(left_clipped, left_style),
        Span::raw(" ".repeat(gap)),
    ];
    spans.extend(right_spans);
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

#[cfg(test)]
mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::ellipsize_card_summary;
    use crate::tui::protocol::{
        AgentRosterEntry, AgentRosterState, GoalActivation, GoalPhase, TuiGoal, SubagentViewRow, TaskBoardState,
        TuiTask, TuiTaskStatus,
    };
    use crate::tui::studio::state::{StudioFocus, ViewMode};
    use crate::tui::{ChatMessage, MessageRole, RuntimeMode, SessionLiveView, TuiState, render};
    use pony_agent_core::agent::orchestration::SubagentRunStatus;

    fn render_to_string(state: &mut TuiState, width: u16, height: u16) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        terminal
            .draw(|f| render::ui(f, state))
            .expect("draw studio ui");
        let buf = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..height {
            let mut x = 0u16;
            while x < width {
                let sym = buf[(x, y)].symbol();
                out.push_str(sym);
                let adv = crate::tui::str_width(sym).max(1) as u16;
                x = x.saturating_add(adv);
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn studio_renders_dual_columns_markdown_alias_and_ctrl_arrow_hints() {
        let mut state = TuiState::default();
        state.studio.mode = ViewMode::Studio;
        state.model = "anthropic/claude-opus-4".into();
        state
            .model_aliases
            .insert("anthropic/claude-opus-4".into(), Some("Opus 4".into()));
        state.runtime_mode = RuntimeMode::Thinking;
        state.todos_state = Some(vec![
            TuiTask {
                id: "1".into(),
                subject: "完成工坊布局".into(),
                status: TuiTaskStatus::Completed,
                owner: None,
                blocked_by: vec![],
                write_scopes: vec![],
            },
            TuiTask {
                id: "2".into(),
                subject: "端到端验证".into(),
                status: TuiTaskStatus::InProgress,
                owner: None,
                blocked_by: vec![],
                write_scopes: vec![],
            },
        ]);
        state.messages.push(ChatMessage {
            role: MessageRole::User,
            content: "开始实施工坊模式".into(),
            timestamp_ms: 1,
        });
        state.messages.push(ChatMessage {
            role: MessageRole::Thinking,
            content: "SECRET_THINKING_MUST_HIDE".into(),
            timestamp_ms: 2,
        });
        state.messages.push(ChatMessage {
            role: MessageRole::ToolCall,
            content: "SECRET_TOOL_CALL_MUST_HIDE".into(),
            timestamp_ms: 3,
        });
        state.messages.push(ChatMessage {
            role: MessageRole::Assistant,
            content: "## 进展\n\n已分工 **推进**。".into(),
            timestamp_ms: 4,
        });
        state.agent_roster_state = Some(AgentRosterState::new(vec![AgentRosterEntry {
            target: "frontend".into(),
            name: "frontend".into(),
            role: "ui".into(),
            status: "running".into(),
            pending_inbox: 0,
            driving: true,
            session_id: Some("sess-fe".into()),
            model: None,
            started_at_ms: Some(1_000),
            finished_at_ms: None,
            last_error: None,
        }]));
        state.subagent_runs = vec![SubagentViewRow {
            session_id: "sess-sub".into(),
            description: "cargo-test".into(),
            status: SubagentRunStatus::Running,
            started_at_ms: 1_000,
            finished_at_ms: None,
            error: None,
            model: None,
        }];

        let screen = render_to_string(&mut state, 120, 32);
        assert!(screen.contains("PONY"), "应复用消息流顶部 Header");
        assert!(screen.contains("任务 1/2"), "有任务时应展示 任务 x/y");
        assert!(!screen.contains("50%"), "任务进度条禁止显示百分比");
        assert!(screen.contains("主管"), "左栏应固定主管卡");
        assert!(screen.contains("思考中"), "主管卡第二行应显示运行态状态");
        assert!(screen.contains("前端"), "右栏应显示搭档名称");
        assert!(screen.contains("cargo-test"), "右栏应显示外援名称");
        assert!(screen.contains("Opus 4"), "右下角应优先显示模型别名");
        assert!(screen.contains("Ctrl+L 消息流"), "Footer 应展示切换回消息流");
        assert!(screen.contains("Ctrl+↑↓←→ 选卡"), "Footer 应提示 Ctrl+方向键选卡");
        assert!(screen.contains("开始实施工坊模式"), "左栏应保留用户轮次消息");
        assert!(
            !screen.lines().any(|line| line.contains("┃ 你")),
            "用户消息上方不应再显示“你”标签:\n{screen}"
        );
        assert!(screen.contains("进展"), "Markdown 标题应被渲染");
        assert!(screen.contains("推进"), "Markdown 粗体文本应被渲染");
        assert!(!screen.contains("**推进**"), "Markdown 星号标记不应裸露");
        assert!(!screen.contains("SECRET_THINKING_MUST_HIDE"), "左栏不得显示思考");
        assert!(!screen.contains("SECRET_TOOL_CALL_MUST_HIDE"), "左栏不得显示工具调用");
    }

    #[test]
    fn studio_ctrl_o_renders_goal_and_team_tasks_in_lead_column() {
        let mut state = TuiState::default();
        state.studio.mode = ViewMode::Studio;
        state.studio.show_goal_tasks = true;
        state.goal_state = Some(TuiGoal {
            id: "goal-1".into(),
            objective: "完成工坊模式体验打磨".into(),
            phase: GoalPhase::Active,
            activation: GoalActivation::Armed,
            round_count: 2,
            max_rounds: Some(5),
            revision: 1,
        });
        state.task_board_state = Some(TaskBoardState::new(vec![TuiTask {
            id: "t1".into(),
            subject: "修复像素头像尺寸".into(),
            status: TuiTaskStatus::InProgress,
            owner: Some("frontend".into()),
            blocked_by: vec![],
            write_scopes: vec![],
        }]));
        state.todos_state = Some(vec![TuiTask {
            id: "s1".into(),
            subject: "核对底部模型别名".into(),
            status: TuiTaskStatus::Completed,
            owner: None,
            blocked_by: vec![],
            write_scopes: vec![],
        }]);

        let screen = render_to_string(&mut state, 120, 32);
        assert!(screen.contains("目标与任务"));
        assert!(screen.contains("完成工坊模式体验打磨"));
        assert!(screen.contains("会话任务"));
        assert!(screen.contains("团队任务"));
        let session_pos = screen.find("会话任务").expect("session tasks section");
        let team_pos = screen.find("团队任务").expect("team tasks section");
        assert!(
            session_pos < team_pos,
            "Ctrl+O 面板中团队任务必须位于会话任务下方:\n{screen}"
        );
        assert!(screen.contains("修复像素头像尺寸"));
        assert!(screen.contains("@frontend"));
        assert!(screen.contains("核对底部模型别名"));
        assert!(screen.contains("Ctrl+O 返回对话"));
    }

    #[test]
    fn studio_detail_replaces_only_right_column_with_turn_only_messages() {
        let mut state = TuiState::default();
        state.studio.mode = ViewMode::Studio;
        state.agent_roster_state = Some(AgentRosterState::new(vec![AgentRosterEntry {
            target: "frontend".into(),
            name: "frontend".into(),
            role: "ui".into(),
            status: "idle".into(),
            pending_inbox: 0,
            driving: false,
            session_id: Some("sess-fe".into()),
            model: None,
            started_at_ms: None,
            finished_at_ms: None,
            last_error: None,
        }]));
        let mut live = SessionLiveView::default();
        live.messages.push(ChatMessage {
            role: MessageRole::User,
            content: "更新卡片布局".into(),
            timestamp_ms: 1,
        });
        live.messages.push(ChatMessage {
            role: MessageRole::ToolCall,
            content: "HIDDEN_SUB_TOOL".into(),
            timestamp_ms: 2,
        });
        live.messages.push(ChatMessage {
            role: MessageRole::Assistant,
            content: "已完成 **卡片布局** 更新。".into(),
            timestamp_ms: 3,
        });
        state.session_live_views.insert("sess-fe".into(), live);
        state.studio.focus = StudioFocus::Detail {
            agent_key: "teammate:frontend".into(),
            scroll_offset: 0,
            stick_to_bottom: true,
        };

        let screen = render_to_string(&mut state, 120, 32);
        assert!(screen.contains("更新卡片布局"));
        assert!(screen.contains("卡片布局"));
        assert!(!screen.contains("**卡片布局**"));
        assert!(!screen.contains("HIDDEN_SUB_TOOL"));
        assert!(screen.contains("Esc 返回网格"));
    }

    #[test]
    fn studio_falls_back_cleanly_on_short_terminal_without_blank_screen() {
        let mut state = TuiState::default();
        state.studio.mode = ViewMode::Studio;
        let screen = render_to_string(&mut state, 120, 11);
        assert!(screen.contains("PONY"));
        assert!(!screen.contains("Ctrl+L 消息流"), "过矮终端应回退消息流模式");
    }

    #[test]
    fn studio_cards_show_running_tool_description_instead_of_raw_thinking_text() {
        let mut state = TuiState::default();
        state.studio.mode = ViewMode::Studio;
        state.is_streaming = true;
        state.status_text = "Thinking...".to_string();
        state.runtime_mode = crate::tui::RuntimeMode::ExecutingTool("运行".into());
        state.tool_activity.record_call("运行 · 跑一遍单元测试");
        state.agent_roster_state = Some(AgentRosterState::new(vec![AgentRosterEntry {
            target: "frontend".into(),
            name: "frontend".into(),
            role: "ui".into(),
            status: "running".into(),
            pending_inbox: 0,
            driving: true,
            session_id: Some("sess-fe".into()),
            model: None,
            started_at_ms: None,
            finished_at_ms: None,
            last_error: None,
        }]));
        let mut live = SessionLiveView::default();
        assert!(live.apply_background_event(&crate::tui::UiEvent::TurnStarted));
        assert!(
            live.apply_background_event(&crate::tui::UiEvent::StreamToolCall(
                "读取 · 查看卡片".into()
            ))
        );
        state.session_live_views.insert("sess-fe".into(), live);

        let screen = render_to_string(&mut state, 160, 32);
        assert!(!screen.contains("Thinking..."), "卡片不得滞留原始 Thinking 文案");
        assert!(
            screen.contains("跑一遍单元测试"),
            "主管卡应展示工具 description，实际屏幕:\n{screen}"
        );
        assert!(
            screen.contains("查看卡片"),
            "搭档卡应展示工具 description，实际屏幕:\n{screen}"
        );
        assert!(
            !screen.contains("读取 · 查看卡片"),
            "卡片应只展示 description，不重复工具标题"
        );
    }

    #[test]
    fn card_summary_ellipsizes_without_dangling_separator() {
        assert_eq!(ellipsize_card_summary("查看卡片 · 4s", 18), "查看卡片 · 4s");
        assert_eq!(
            ellipsize_card_summary("查看卡片摘要实现 · 12s", 18),
            "查看卡片摘要实现…"
        );
        assert_eq!(ellipsize_card_summary("查看卡片 · 12s", 11), "查看卡片…");
    }

    #[test]
    fn studio_narrow_card_ellipsizes_long_running_description() {
        let mut state = TuiState::default();
        state.studio.mode = ViewMode::Studio;
        state.agent_roster_state = Some(AgentRosterState::new(vec![AgentRosterEntry {
            target: "frontend".into(),
            name: "frontend".into(),
            role: "ui".into(),
            status: "running".into(),
            pending_inbox: 0,
            driving: true,
            session_id: Some("sess-fe".into()),
            model: None,
            started_at_ms: Some(crate::tui::now_epoch_ms().saturating_sub(4_000)),
            finished_at_ms: None,
            last_error: None,
        }]));
        let mut live = SessionLiveView::default();
        assert!(live.apply_background_event(&crate::tui::UiEvent::TurnStarted));
        assert!(
            live.apply_background_event(&crate::tui::UiEvent::StreamToolCall(
                "读取 · 检查工具路由配置与卡片摘要投影实现以及超宽边界截断回归校验".into()
            ))
        );
        state.session_live_views.insert("sess-fe".into(), live);

        let screen = render_to_string(&mut state, 120, 32);
        assert!(
            screen.contains("检查工具路由") && screen.contains("投影实现"),
            "窄卡长描述应自动换行展示第 2 行，实际屏幕:\n{screen}"
        );
        // 超出 2 行的超长描述在第 2 行末尾省略号截断
        let mut state_long = TuiState::default();
        state_long.studio.mode = ViewMode::Studio;
        state_long.agent_roster_state = state.agent_roster_state.clone();
        let mut live_long = SessionLiveView::default();
        assert!(live_long.apply_background_event(&crate::tui::UiEvent::TurnStarted));
        assert!(
            live_long.apply_background_event(&crate::tui::UiEvent::StreamToolCall(
                "读取 · 检查工具路由配置与卡片摘要投影实现以及超宽边界截断回归校验还有更多超出两行上限的冗余尾段内容确保截断生效".into()
            ))
        );
        state_long.session_live_views.insert("sess-fe".into(), live_long);
        let screen_long = render_to_string(&mut state_long, 120, 32);
        assert!(
            screen_long.contains("检查工具路由") && screen_long.contains('…'),
            "超过 2 行的超长描述应在第 2 行以省略号收尾，实际屏幕:\n{screen_long}"
        );
        assert!(
            !screen_long.contains("确保截断生效"),
            "超出 2 行的尾段内容必须被截断，实际屏幕:\n{screen_long}"
        );
    }

    #[test]
    fn native_graphics_records_placements_in_studio_and_clears_in_stream() {
        let mut state = TuiState::default();
        state.studio.mode = ViewMode::Studio;
        state.studio.native_graphics = crate::tui::studio::NativeGraphicsProtocol::Kitty;
        let _ = render_to_string(&mut state, 120, 32);
        assert!(
            !state.studio.pending_native_avatars.is_empty(),
            "启用 Kitty 协议时应收集主管原生头像放置"
        );
        assert_eq!(state.studio.pending_native_avatars[0].rect.width, 4);
        assert_eq!(state.studio.pending_native_avatars[0].rect.height, 2);

        // 切回消息流模式后必须清空 pending 队列，触发后置钩子清理屏幕残留
        state.studio.toggle_mode();
        let _ = render_to_string(&mut state, 120, 32);
        assert!(
            state.studio.pending_native_avatars.is_empty(),
            "切出工坊模式后待提交原生头像队列必须为空"
        );
    }

    #[test]
    fn agent_card_separates_header_live_phase_from_second_line_tool_and_error() {
        let mut state = TuiState::default();
        state.studio.mode = ViewMode::Studio;
        state.is_streaming = true;
        state.transition_runtime_mode(RuntimeMode::ExecutingTool("读取".into()));
        state.tool_activity.record_call("读取 · 检查状态驻留逻辑");
        state.agent_roster_state = Some(AgentRosterState::new(vec![AgentRosterEntry {
            target: "tester".into(),
            name: "tester".into(),
            role: "qa".into(),
            status: "failed".into(),
            pending_inbox: 0,
            driving: false,
            session_id: Some("s-tester".into()),
            model: None,
            started_at_ms: Some(1_000),
            finished_at_ms: Some(2_000),
            last_error: Some("上游连接中断".into()),
        }]));

        let rendered = render_to_string(&mut state, 130, 28);
        let rows: Vec<&str> = rendered.lines().collect();
        let lead_header = rows.iter().find(|r| r.contains("主管") && r.contains("读取"));
        assert!(lead_header.is_some(), "主管卡片首行执行工具时应展示映射中文工具名“读取”:\n{rendered}");
        let lead_detail = rows.iter().find(|r| r.contains("检查状态驻留逻辑"));
        assert!(lead_detail.is_some(), "主管卡片第二行应展示工具调用 description:\n{rendered}");
        assert_ne!(
            lead_header, lead_detail,
            "首行状态与二行工具摘要必须分行展示"
        );
        let err_header = rows.iter().find(|r| r.contains("测试") && r.contains("异常"));
        assert!(err_header.is_some(), "异常卡片首行应展示“异常”状态:\n{rendered}");
        let err_detail = rows
            .iter()
            .find(|r| r.contains(crate::tui::GLYPH_FAIL) && r.contains("上游连接中断"));
        assert!(err_detail.is_some(), "异常卡片第二行应以错误图标展示错误信息:\n{rendered}");
    }

    #[test]
    fn studio_uses_six_to_four_split_and_renders_subagent_report_notices_in_lead_stream() {
        let (left_w, _, _, right_w) = super::studio_column_geometry(0, 140);
        assert_eq!(left_w, 82, "140 列下左栏应占约 60% (usable 137 * 60% = 82)");
        assert_eq!(right_w, 55, "140 列下右栏应占约 40% (137 - 82 = 55)");
        assert!(left_w > right_w, "主管左栏宽度必须大于子智能体右栏");

        let mut state = TuiState::default();
        state.studio.mode = ViewMode::Studio;
        state.messages = vec![
            ChatMessage {
                role: MessageRole::User,
                content: "请安排前后端并行联调".into(),
                timestamp_ms: 1,
            },
            ChatMessage {
                role: MessageRole::System,
                content: "✓ 「前端」已完成页面重构，结果已汇报主管".into(),
                timestamp_ms: 2,
            },
            ChatMessage {
                role: MessageRole::Assistant,
                content: "已收到前端汇报，继续收尾。".into(),
                timestamp_ms: 3,
            },
        ];

        let rendered = render_to_string(&mut state, 160, 28);
        assert_eq!(
            state.studio.last_grid_cols, 2,
            "160 列宽终端下工坊放宽至 168 列上限后右栏应恢复双列网格"
        );
        assert!(
            rendered.contains("「前端」已完成页面重构"),
            "主管消息流中应展示子智能体汇报提示:\n{rendered}"
        );
        assert!(
            rendered.contains("请安排前后端并行联调") && rendered.contains("● 主管"),
            "主管消息流应采用清晰的对话层级标识:\n{rendered}"
        );
    }

    #[test]
    fn card_header_right_aligns_elapsed_maps_tool_zh_and_omits_role_badge() {
        let card = super::StudioAgentCard {
            key: "teammate:frontend".into(),
            display_name: "前端".into(),
            elapsed: Some("12s".into()),
            mention_target: Some("frontend".into()),
            session_id: Some("sess-fe".into()),
            role: crate::tui::studio::state::AgentRoleKind::Teammate,
            state: crate::tui::studio::state::AgentVisualState::Busy,
            phase: super::AgentLivePhase::ExecutingTool,
            active_tool_label: crate::tui::studio::model::localize_tool_phase_label("Read"),
            detail: crate::tui::status_dwell::StatusCandidate::normal("查看布局", super::StatusTone::Muted),
            sprite: crate::tui::studio::AvatarSpriteKind::Antenna,
            tone: crate::tui::studio::AvatarTone::Moss,
        };
        let line = super::build_card_header_line(&card, super::CardSelection::Unselected, 0, 30, super::theme::SURFACE);
        let text = line.to_string();
        assert!(text.contains("前端") && text.contains("读取"), "首行应包含名字与映射中文工具名: {text:?}");
        assert!(!text.contains("搭档"), "卡片首行不得包含身份角标: {text:?}");
        assert!(text.ends_with("12s"), "耗时必须严格右对齐在行尾: {text:?}");
        assert_eq!(super::str_width(&text), 30, "右对齐填充后总宽度应等于 text_w: {text:?}");
    }

    #[test]
    fn studio_lead_stream_padding_no_top_hairline_user_surface_bg_and_selection_copy() {
        let mut state = TuiState::default();
        state.studio.mode = ViewMode::Studio;
        state.messages = vec![
            ChatMessage {
                role: MessageRole::User,
                content: "请检查首页性能瓶颈".into(),
                timestamp_ms: 1,
            },
            ChatMessage {
                role: MessageRole::Assistant,
                content: "已完成初步排查，主要耗时在首屏图片加载。".into(),
                timestamp_ms: 2,
            },
        ];

        let backend = TestBackend::new(140, 30);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        terminal
            .draw(|f| render::ui(f, &mut state))
            .expect("draw studio ui");

        assert!(
            state.studio.last_frame_rendered_studio,
            "工坊双栏渲染后应标记 last_frame_rendered_studio"
        );
        let chat_rect = state.last_chat_rect.expect("必须记录左栏消息流 chat_rect");
        let (left_w, _, _, _) = super::studio_column_geometry(0, 140 - 6); // GUTTER * 2 = 6
        assert_eq!(
            chat_rect.width,
            left_w - super::STUDIO_CHAT_RIGHT_PAD,
            "左栏消息流应保留右侧内边距"
        );

        let buf = terminal.backend().buffer();
        // 1. 主管卡片下方（chat_rect.y - 1）不应再绘制水平细线
        let gap_above_y = chat_rect.y.saturating_sub(1);
        let gap_above_row: String = (chat_rect.x..chat_rect.x + chat_rect.width)
            .map(|x| buf[(x, gap_above_y)].symbol())
            .collect();
        assert!(
            !gap_above_row.contains('─'),
            "主管卡片与消息流之间不应绘制水平细线，实际行: {gap_above_row:?}"
        );

        // 2. 消息流与输入框之间应保留 CHAT_BOTTOM_GAP（2 行）空白间距
        for dy in 0..crate::tui::render::CHAT_BOTTOM_GAP {
            let y = chat_rect.y + chat_rect.height + dy;
            let cell = &buf[(chat_rect.x, y)];
            assert_eq!(
                cell.bg,
                super::theme::CANVAS,
                "消息流下方第 {dy} 间距行应为画布底色而非紧贴输入框"
            );
        }

        // 3. 用户消息应带 SURFACE 背景色
        let user_line_idx = state
            .rendered_lines_text
            .iter()
            .position(|l| l.contains("请检查首页性能瓶颈"))
            .expect("rendered_lines_text 应包含用户消息");
        let user_y = chat_rect.y + u16::try_from(user_line_idx).expect("u16");
        assert_eq!(
            buf[(chat_rect.x + 2, user_y)].bg,
            super::theme::SURFACE,
            "工坊模式用户消息应带有与消息流一致的 SURFACE 背景色"
        );

        // 4. 鼠标选区命中 + 高亮 + 无损提取
        let agent_line_idx = state
            .rendered_lines_text
            .iter()
            .position(|l| l.contains("已完成初步排查"))
            .expect("rendered_lines_text 应包含主管回复");
        let agent_y = chat_rect.y + u16::try_from(agent_line_idx).expect("u16");
        let anchor = crate::tui::selection_point_at(&state, chat_rect.x + 2, agent_y)
            .expect("主管回复行应可鼠标命中");
        let head = crate::tui::selection_point_at(&state, chat_rect.x + 15, agent_y)
            .expect("主管回复行尾端应可鼠标命中");
        let copied = crate::tui::extract_selection_across_with_meta(
            &state.rendered_lines_text,
            &state.rendered_lines_meta,
            &state.last_input_lines,
            &state.last_input_meta,
            anchor,
            head,
        );
        assert_eq!(copied, "已完成初步排查", "选区提取应准确还原中文正文");

        // 带选区重绘后应应用选区高亮背景
        state.mouse_selection.anchor = Some(anchor);
        state.mouse_selection.head = Some(head);
        terminal
            .draw(|f| render::ui(f, &mut state))
            .expect("redraw with selection");
        let highlighted_mod = terminal.backend().buffer()[(chat_rect.x + 2, agent_y)].modifier;
        assert!(
            highlighted_mod.contains(ratatui::style::Modifier::REVERSED),
            "选中的消息流单元格应呈现反色选区高亮（Modifier::REVERSED）"
        );
    }

    #[test]
    fn studio_scrolled_selection_syncs_scroll_offset_and_ctrl_o_clears_chat_hit_rect() {
        let mut state = TuiState::default();
        state.studio.mode = ViewMode::Studio;
        state.auto_scroll = true;
        for i in 0..14 {
            state.messages.push(ChatMessage {
                role: MessageRole::User,
                content: format!("第 {i} 轮用户提问内容"),
                timestamp_ms: i as u64 * 2 + 1,
            });
            state.messages.push(ChatMessage {
                role: MessageRole::Assistant,
                content: format!("第 {i} 轮主管回复正文"),
                timestamp_ms: i as u64 * 2 + 2,
            });
        }

        let backend = TestBackend::new(120, 24);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        terminal
            .draw(|f| render::ui(f, &mut state))
            .expect("draw scrolled studio");

        assert!(state.max_scroll_offset > 3, "长对话应产生溢出滚动");
        assert_eq!(
            state.scroll_offset, state.effective_scroll_offset,
            "auto_scroll 贴底时必须同步回写 scroll_offset，避免首次上滚跳顶"
        );
        let bottom = state.scroll_offset;
        state.scroll_up(3);
        assert_eq!(state.scroll_offset, bottom - 3);

        terminal
            .draw(|f| render::ui(f, &mut state))
            .expect("redraw after scroll_up");
        let chat_rect = state.last_chat_rect.expect("scrolled chat_rect");
        let target_abs = usize::try_from(state.effective_scroll_offset).expect("usize") + 1;
        let expected_line = state.rendered_lines_text[target_abs].trim().to_string();
        let anchor = crate::tui::selection_point_at(&state, chat_rect.x, chat_rect.y + 1)
            .expect("滚动后的可视行应可命中");
        let head = crate::tui::selection_point_at(
            &state,
            chat_rect.x + chat_rect.width.saturating_sub(1),
            chat_rect.y + 1,
        )
        .expect("滚动后的可视行尾应可命中");
        assert_eq!(anchor.line, target_abs, "命中行号应包含 effective_scroll_offset");
        let copied = crate::tui::extract_selection_across_with_meta(
            &state.rendered_lines_text,
            &state.rendered_lines_meta,
            &state.last_input_lines,
            &state.last_input_meta,
            anchor,
            head,
        );
        if !expected_line.is_empty() && !expected_line.starts_with('●') {
            assert!(
                expected_line.contains(&copied) && !copied.is_empty(),
                "滚动后选区提取应匹配可视行: expected={expected_line:?}, copied={copied:?}"
            );
        }

        // Ctrl+O 切换至目标任务面板后，必须清空 last_chat_rect，防止误命中旧消息流
        state.studio.toggle_goal_tasks();
        terminal
            .draw(|f| render::ui(f, &mut state))
            .expect("draw goal tasks panel");
        assert!(
            state.last_chat_rect.is_none(),
            "目标任务面板激活时 last_chat_rect 应为 None"
        );
        assert!(state.rendered_lines_text.is_empty());
    }
}
