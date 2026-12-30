//! `@` 提及补全浮层渲染（复用现有斜杠命令面板视觉语言与窄终端夹紧契约）。

use ratatui::{
    Frame,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, Paragraph},
};

use super::{MentionCandidate, MentionGroup, MentionPopupState};
use crate::tui::{
    render::panel_window,
    text::{pad_display, str_width, truncate_width},
    theme,
};

/// 工作区文件索引加载状态（替代裸 bool 参数以符合 lint 契约）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IndexLoadState {
    Loading,
    Ready,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowSelection {
    Selected,
    Normal,
}

/// 渲染 `@` 补全浮层（浮于输入色带上方，与斜杠菜单同几何口径）。
pub(crate) fn render_mention_popup(
    f: &mut Frame<'_>,
    band: Rect,
    chat_rect: Rect,
    content: Rect,
    popup: &MentionPopupState,
    load_state: IndexLoadState,
) {
    let Some(trigger) = &popup.active_trigger else {
        return;
    };
    if content.width == 0 {
        return;
    }

    let available_rows = usize::from(band.y.saturating_sub(chat_rect.y.saturating_add(4)));
    let max_rows = available_rows.clamp(1, 10);

    let mut lines: Vec<Line<'static>> = Vec::new();
    let max_w = content.width.clamp(1, 72);
    let min_w = 32.min(max_w);

    if popup.candidates.is_empty() {
        let empty_msg = if trigger.query.trim().starts_with("bot:") {
            format!(" 无匹配队友：@{}", trigger.query)
        } else if load_state == IndexLoadState::Loading {
            " 正在索引工作区文件…".to_string()
        } else if trigger.query.is_empty() {
            " 工作区暂无可引用文件".to_string()
        } else {
            format!(" 无匹配项：@{}", trigger.query)
        };
        let need_w = u16::try_from(str_width(&empty_msg) + 4).unwrap_or(u16::MAX);
        let menu_w = need_w.clamp(min_w, max_w);
        let menu_h: u16 = 3; // 1 行正文 + 上下发丝线
        let menu_y = band.y.saturating_sub(menu_h.saturating_add(1));
        let menu_rect = Rect {
            x: content.x,
            y: menu_y,
            width: menu_w,
            height: menu_h,
        };
        if menu_rect.y <= chat_rect.y {
            return;
        }
        f.render_widget(Clear, menu_rect);
        let block = popup_block();
        let inner = block.inner(menu_rect);
        f.render_widget(block, menu_rect);
        let text = truncate_width(&empty_msg, usize::from(inner.width));
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                text,
                Style::default().fg(theme::GHOST).bg(theme::SURFACE),
            )))
            .style(Style::default().bg(theme::SURFACE)),
            inner,
        );
        return;
    }

    let selected = popup
        .selected_index
        .min(popup.candidates.len().saturating_sub(1));
    let has_teammates = popup
        .candidates
        .iter()
        .any(|c| c.group == MentionGroup::Teammate);
    let has_files = popup
        .candidates
        .iter()
        .any(|c| c.group == MentionGroup::File);
    let show_group_headers = has_teammates && has_files;

    // 预留分组标题行预算
    let header_budget = if show_group_headers { 2 } else { 0 };
    let item_rows = max_rows.saturating_sub(header_budget).max(1);
    let (window_start, window_end) = panel_window(popup.candidates.len(), selected, item_rows);

    let title_w = popup.candidates[window_start..window_end]
        .iter()
        .map(|c| str_width(&c.title))
        .max()
        .unwrap_or(10)
        .clamp(10, 26);
    let sub_w = popup.candidates[window_start..window_end]
        .iter()
        .map(|c| str_width(&c.subtitle))
        .max()
        .unwrap_or(0);
    let need_w = u16::try_from(4 + title_w + 2 + sub_w + 2).unwrap_or(u16::MAX);
    let menu_w = need_w.clamp(min_w, max_w);

    let mut last_group: Option<MentionGroup> = None;
    for (idx, item) in popup
        .candidates
        .iter()
        .enumerate()
        .take(window_end)
        .skip(window_start)
    {
        if show_group_headers && last_group != Some(item.group) {
            last_group = Some(item.group);
            let label = match item.group {
                MentionGroup::Teammate => " Team / Bots",
                MentionGroup::File => " Files",
            };
            lines.push(Line::from(Span::styled(
                truncate_width(label, usize::from(menu_w)),
                Style::default()
                    .fg(theme::GHOST)
                    .bg(theme::SURFACE)
                    .add_modifier(Modifier::BOLD),
            )));
        }
        let selection = if idx == selected {
            RowSelection::Selected
        } else {
            RowSelection::Normal
        };
        lines.push(render_candidate_line(
            item,
            selection,
            title_w,
            usize::from(menu_w),
        ));
    }

    let rows = u16::try_from(lines.len()).unwrap_or(u16::MAX);
    let menu_h = rows.saturating_add(2);
    let menu_y = band.y.saturating_sub(menu_h.saturating_add(1));
    let menu_rect = Rect {
        x: content.x,
        y: menu_y,
        width: menu_w,
        height: menu_h,
    };
    if menu_rect.y <= chat_rect.y {
        return;
    }

    f.render_widget(Clear, menu_rect);
    let block = popup_block();
    let inner = block.inner(menu_rect);
    f.render_widget(block, menu_rect);
    f.render_widget(
        Paragraph::new(lines).style(Style::default().bg(theme::SURFACE)),
        inner,
    );
}

fn popup_block() -> Block<'static> {
    Block::default()
        .borders(Borders::TOP | Borders::BOTTOM)
        .border_type(BorderType::Plain)
        .border_style(Style::default().fg(theme::HAIRLINE))
        .style(Style::default().bg(theme::SURFACE))
}

fn render_candidate_line(
    item: &MentionCandidate,
    selection: RowSelection,
    title_w: usize,
    inner_w: usize,
) -> Line<'static> {
    let is_sel = selection == RowSelection::Selected;
    let bg = if is_sel {
        theme::SURFACE_SEL
    } else {
        theme::SURFACE
    };
    let title_col = pad_display(&truncate_width(&item.title, title_w), title_w);
    let bar = if is_sel { "▏" } else { " " };
    let bar_style = if is_sel {
        Style::default().fg(theme::ACCENT).bg(bg)
    } else {
        Style::default().bg(bg)
    };
    let title_style = match (item.group, is_sel) {
        (MentionGroup::Teammate, true) => Style::default()
            .fg(theme::ACCENT)
            .bg(bg)
            .add_modifier(Modifier::BOLD),
        (MentionGroup::Teammate, false) => Style::default().fg(theme::ACCENT).bg(bg),
        (MentionGroup::File, true) => Style::default()
            .fg(theme::INK)
            .bg(bg)
            .add_modifier(Modifier::BOLD),
        (MentionGroup::File, false) => Style::default().fg(theme::INK).bg(bg),
    };
    let prefix_w = 2 + str_width(&title_col) + 2;
    let rem_w = inner_w.saturating_sub(prefix_w);
    let sub_text = truncate_width(&item.subtitle, rem_w);
    let used = prefix_w + str_width(&sub_text);
    let pad = inner_w.saturating_sub(used);

    let mut spans = vec![
        Span::styled(bar, bar_style),
        Span::styled(format!(" {title_col}  "), title_style),
        Span::styled(sub_text, Style::default().fg(theme::GHOST).bg(bg)),
    ];
    if pad > 0 {
        spans.push(Span::styled(" ".repeat(pad), Style::default().bg(bg)));
    }
    Line::from(spans)
}
