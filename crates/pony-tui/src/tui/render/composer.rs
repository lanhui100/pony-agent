//! 输入区（Composer）布局、光标映射与子会话徽标渲染（Wave B：从 `tui.rs` 外移）。

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::tui::{
    CollapsedPasteSpan, ComposerVerticalDirection, LineCopyMeta, PlanModeState, TuiState,
    apply_selection_highlight_with_col_offset, char_width, faint, ink, layout_input,
    layout_input_with_breaks, str_width, theme, truncate_width,
};

pub const MAX_COMPOSER_ROWS: u16 = 8;

/// 长文本粘贴折叠阈值：达到任一条件即在输入框内折叠为「开头预览 + 截断摘要」展示（不改原文）。
pub const PASTE_COLLAPSE_MIN_LINES: usize = 4;
pub const PASTE_COLLAPSE_MIN_CHARS: usize = 160;
/// 折叠预览前缀的最大显示列宽（CJK 按 2 列计）。
pub const PASTE_PREVIEW_MAX_COLS: usize = 28;

/// 为超长粘贴文本生成「开头预览 + 截断摘要」纯展示标签；未达阈值返回 `None`（原样展示）。
pub(crate) fn format_collapsed_paste_label(normalized: &str) -> Option<String> {
    // 剥离编辑器/终端整行复制自带的末尾单个换行，避免 3 行带尾随 `\n` 误判成 4 行。
    let trimmed_trailing_nl = normalized.strip_suffix('\n').unwrap_or(normalized);
    let line_count = trimmed_trailing_nl.split('\n').count();
    let char_count = trimmed_trailing_nl.chars().count();
    if line_count < PASTE_COLLAPSE_MIN_LINES && char_count < PASTE_COLLAPSE_MIN_CHARS {
        return None;
    }
    let first_non_empty = trimmed_trailing_nl
        .lines()
        .map(|line| {
            let cleaned: String = line
                .chars()
                .filter(|c| !c.is_control() || *c == '\t')
                .collect();
            cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
        })
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    let preview = truncate_width(&first_non_empty, PASTE_PREVIEW_MAX_COLS);
    let summary = if line_count > 1 {
        format!("共 {line_count} 行")
    } else {
        format!("共 {char_count} 字")
    };
    if preview.is_empty() {
        Some(format!("[粘贴文本… · {summary}]"))
    } else {
        Some(format!("[{preview}… · {summary}]"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DisplaySegment {
    buf_start: usize,
    buf_end: usize,
    disp_start: usize,
    disp_end: usize,
    is_chip: bool,
}

/// 输入框展示投影：把 `input_buffer` 中的折叠粘贴区间替换为预览标签，并维护双向光标映射。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ComposerDisplayProjection {
    pub display_text: String,
    pub display_cursor: usize,
    pub chip_ranges: Vec<(usize, usize)>,
    segments: Vec<DisplaySegment>,
    buffer_char_len: usize,
}

impl ComposerDisplayProjection {
    /// 将展示文本中的 char 光标位置映射回 `input_buffer` 中的 char 索引（落入折叠块内时吸附到边界）。
    pub(crate) fn display_to_buffer_cursor(&self, display_idx: usize) -> usize {
        self.display_to_buffer_cursor_with_bias(display_idx, None)
    }

    /// 带方向偏置的展示光标 → 原文光标映射：
    /// 垂直移动（`↑`/`↓`）落入软折行的折叠胶囊内部时，按移动方向直接吸附到目标侧边界
    /// （向下取 `buf_end`，向上取 `buf_start`），防止在极窄屏多行胶囊内原地卡死。
    pub(crate) fn display_to_buffer_cursor_with_bias(
        &self,
        display_idx: usize,
        direction: Option<ComposerVerticalDirection>,
    ) -> usize {
        if self.segments.is_empty() {
            return display_idx.min(self.buffer_char_len);
        }
        for seg in &self.segments {
            if display_idx <= seg.disp_start {
                return seg.buf_start;
            }
            if display_idx < seg.disp_end {
                if seg.is_chip {
                    return match direction {
                        Some(ComposerVerticalDirection::Down) => seg.buf_end,
                        Some(ComposerVerticalDirection::Up) => seg.buf_start,
                        None => {
                            let mid = seg.disp_start + (seg.disp_end - seg.disp_start) / 2;
                            if display_idx <= mid {
                                seg.buf_start
                            } else {
                                seg.buf_end
                            }
                        }
                    };
                }
                return seg.buf_start + (display_idx - seg.disp_start);
            }
        }
        self.buffer_char_len
    }
}

/// 纯函数：将原始 `input_buffer`、光标与折叠粘贴列表投影为展示文本与展示光标。
pub(crate) fn project_composer_display(
    buffer: &str,
    cursor: usize,
    spans: &[CollapsedPasteSpan],
) -> ComposerDisplayProjection {
    let chars: Vec<char> = buffer.chars().collect();
    let total = chars.len();
    let clamped_cursor = cursor.min(total);
    if spans.is_empty() {
        return ComposerDisplayProjection {
            display_text: buffer.to_string(),
            display_cursor: clamped_cursor,
            chip_ranges: Vec::new(),
            segments: Vec::new(),
            buffer_char_len: total,
        };
    }

    let mut display_text = String::with_capacity(buffer.len().min(512));
    let mut chip_ranges = Vec::new();
    let mut segments = Vec::new();
    let mut buf_pos = 0usize;
    let mut disp_pos = 0usize;
    let mut display_cursor: Option<usize> = None;

    for span in spans {
        if span.start_char >= span.end_char
            || span.start_char < buf_pos
            || span.end_char > total
            || span.display_label.is_empty()
        {
            continue;
        }
        if span.start_char > buf_pos {
            let plain_len = span.start_char - buf_pos;
            if display_cursor.is_none()
                && clamped_cursor >= buf_pos
                && clamped_cursor <= span.start_char
            {
                display_cursor = Some(disp_pos + (clamped_cursor - buf_pos));
            }
            display_text.extend(&chars[buf_pos..span.start_char]);
            segments.push(DisplaySegment {
                buf_start: buf_pos,
                buf_end: span.start_char,
                disp_start: disp_pos,
                disp_end: disp_pos + plain_len,
                is_chip: false,
            });
            disp_pos += plain_len;
        }
        let chip_len = span.display_label.chars().count();
        if display_cursor.is_none()
            && clamped_cursor >= span.start_char
            && clamped_cursor <= span.end_char
        {
            display_cursor = Some(if clamped_cursor == span.start_char {
                disp_pos
            } else {
                disp_pos + chip_len
            });
        }
        display_text.push_str(&span.display_label);
        chip_ranges.push((disp_pos, disp_pos + chip_len));
        segments.push(DisplaySegment {
            buf_start: span.start_char,
            buf_end: span.end_char,
            disp_start: disp_pos,
            disp_end: disp_pos + chip_len,
            is_chip: true,
        });
        disp_pos += chip_len;
        buf_pos = span.end_char;
    }

    if buf_pos < total {
        let plain_len = total - buf_pos;
        if display_cursor.is_none() && clamped_cursor >= buf_pos {
            display_cursor = Some(disp_pos + (clamped_cursor - buf_pos));
        }
        display_text.extend(&chars[buf_pos..total]);
        segments.push(DisplaySegment {
            buf_start: buf_pos,
            buf_end: total,
            disp_start: disp_pos,
            disp_end: disp_pos + plain_len,
            is_chip: false,
        });
        disp_pos += plain_len;
    }

    ComposerDisplayProjection {
        display_text,
        display_cursor: display_cursor.unwrap_or(disp_pos),
        chip_ranges,
        segments,
        buffer_char_len: total,
    }
}

/// 返回输入框当前用于高度测算的展示文本（有折叠粘贴时返回折叠后文本）。
pub(crate) fn composer_display_text(state: &TuiState) -> String {
    project_composer_display(&state.input_buffer, state.input_cursor, &state.collapsed_pastes)
        .display_text
}

#[derive(Clone, Copy)]
enum ComposerHighlightKind {
    PasteChip,
    FileMention,
    TeammateMention,
}

fn project_composer_highlights(
    proj: &ComposerDisplayProjection,
    mentions: &[crate::tui::mention::MentionSpan],
) -> Vec<(usize, usize, ComposerHighlightKind)> {
    let mut out: Vec<(usize, usize, ComposerHighlightKind)> = proj
        .chip_ranges
        .iter()
        .map(|&(s, e)| (s, e, ComposerHighlightKind::PasteChip))
        .collect();
    for m in mentions {
        let kind = match m.kind {
            crate::tui::mention::MentionKind::Teammate(_) => ComposerHighlightKind::TeammateMention,
            crate::tui::mention::MentionKind::File(_) => ComposerHighlightKind::FileMention,
        };
        if proj.segments.is_empty() {
            out.push((m.start_char, m.end_char, kind));
        } else if let Some(seg) = proj.segments.iter().find(|s| !s.is_chip && m.start_char >= s.buf_start && m.end_char <= s.buf_end) {
            let ds = seg.disp_start + (m.start_char - seg.buf_start);
            let de = seg.disp_start + (m.end_char - seg.buf_start);
            out.push((ds, de, kind));
        }
    }
    out.sort_by_key(|&(s, e, _)| (s, e));
    out
}

fn push_styled_composer_slice(
    spans: &mut Vec<Span<'static>>,
    chars: &[char],
    start: usize,
    end: usize,
    chip_ranges: &[(usize, usize, ComposerHighlightKind)],
) {
    if start >= end {
        return;
    }
    let mut pos = start;
    for &(cs, ce, kind) in chip_ranges {
        if ce <= pos {
            continue;
        }
        if cs >= end {
            break;
        }
        if cs > pos {
            let plain: String = chars[pos..cs].iter().collect();
            spans.push(Span::styled(plain, ink()));
            pos = cs;
        }
        let chip_start = pos.max(cs);
        let chip_end = end.min(ce);
        if chip_start < chip_end {
            let style = match kind {
                ComposerHighlightKind::PasteChip => Style::default().fg(theme::INK_SOFT).bg(theme::SURFACE_SEL),
                ComposerHighlightKind::FileMention => Style::default().fg(theme::INK).bg(theme::SURFACE_SEL).add_modifier(Modifier::UNDERLINED),
                ComposerHighlightKind::TeammateMention => Style::default().fg(theme::ACCENT).bg(theme::SURFACE_SEL).add_modifier(Modifier::BOLD),
            };
            let chip: String = chars[chip_start..chip_end].iter().collect();
            spans.push(Span::styled(chip, style));
            pos = chip_end;
        }
    }
    if pos < end {
        let tail: String = chars[pos..end].iter().collect();
        spans.push(Span::styled(tail, ink()));
    }
}

/// 输入区高度（行）：可视行数 + 1 行呼吸，夹在 `[2, MAX_COMPOSER_ROWS]`。
///
/// 纯函数，便于在无 TTY 环境断言 8 行上限（见
/// `tui/tests/composer_multiline_nav_tests.rs`）。
pub fn composer_input_height(visual_lines: usize) -> u16 {
    let lines = u16::try_from(visual_lines).unwrap_or(u16::MAX);
    lines.saturating_add(1).clamp(2, MAX_COMPOSER_ROWS)
}

/// 光标所在可视行的显示列（字符宽度口径，CJK 算 2 列）。
fn visual_cursor_col(chars: &[char], range: (usize, usize), cursor: usize) -> usize {
    let end = cursor.clamp(range.0, range.1);
    chars[range.0..end].iter().map(|c| char_width(*c)).sum()
}

/// 可视行内「显示列 → char 索引」：列越过行尾时落到行尾（宽字符不落中间）。
fn visual_char_at_col(chars: &[char], range: (usize, usize), col: usize) -> usize {
    let mut used = 0usize;
    for (offset, ch) in chars[range.0..range.1].iter().enumerate() {
        let w = char_width(*ch);
        if used + w > col {
            return range.0 + offset;
        }
        used += w;
    }
    range.1
}

/// ↑/↓ 在输入框内的跨行移动目标：返回 `(新光标 char 索引, 期望显示列)`。
///
/// 语义（与快捷键帮助里的 ↑/↓ 条目一一对应）：
/// - 中间行：移到相邻可视行**同一显示列**；该行更短则落到行尾（不横向漂移，
///   `desired_col` 由调用方跨连续移动保存）；
/// - **首行再按 ↑** ⇒ 文字头部（索引 0）；
/// - **尾行再按 ↓** ⇒ 文字末尾（字符数）；
/// - `width` 必须与渲染同口径（提示符 2 列 + 右侧 1 列留白之外），否则列映射会错位。
///
/// 纯函数，便于在无 TTY 环境断言（见 `tui/tests/composer_multiline_nav_tests.rs`）。
pub fn vertical_cursor_target(
    text: &str,
    cursor: usize,
    width: usize,
    direction: ComposerVerticalDirection,
    desired_col: Option<usize>,
) -> (usize, Option<usize>) {
    let chars: Vec<char> = text.chars().collect();
    let cursor = cursor.min(chars.len());
    let ranges = layout_input(text, width.max(1));
    // 与 `render_input` 的 active_line 同一判据（多行边界取靠前那一行），
    // 否则「光标画在上一行行尾、↑ 却跳到下一行」的错位会立刻被用户看到。
    let active = ranges
        .iter()
        .position(|(s, e)| cursor >= *s && cursor <= *e)
        .unwrap_or(ranges.len().saturating_sub(1));
    let target_col = desired_col.unwrap_or_else(|| visual_cursor_col(&chars, ranges[active], cursor));

    match direction {
        ComposerVerticalDirection::Down if active + 1 >= ranges.len() => (chars.len(), Some(target_col)),
        ComposerVerticalDirection::Down => (
            visual_char_at_col(&chars, ranges[active + 1], target_col),
            Some(target_col),
        ),
        ComposerVerticalDirection::Up if active == 0 => (0, Some(target_col)),
        ComposerVerticalDirection::Up => (
            visual_char_at_col(&chars, ranges[active - 1], target_col),
            Some(target_col),
        ),
    }
}

pub const INPUT_LINE_BASE: usize = 1_000_000;

/// 渲染带光标的多行输入区（⌘ 提示符 + 软折行 + 细竖线光标 + 长粘贴折叠预览）。
pub(crate) fn render_input(f: &mut Frame<'_>, area: Rect, state: &mut TuiState) {
    let proj = project_composer_display(
        &state.input_buffer,
        state.input_cursor,
        &state.collapsed_pastes,
    );
    let highlights = project_composer_highlights(&proj, &state.mention_spans);
    let chars: Vec<char> = proj.display_text.chars().collect();
    let cursor = proj.display_cursor.min(chars.len());
    // 提示符 2 列 + 右侧 1 列呼吸留白：正文永不贴边。
    let text_width = usize::from(area.width.saturating_sub(3).max(1));
    let ranges_with_breaks = layout_input_with_breaks(&proj.display_text, text_width);
    let ranges: Vec<(usize, usize)> = ranges_with_breaks
        .iter()
        .map(|(s, e, _)| (*s, *e))
        .collect();
    let active_line = ranges
        .iter()
        .position(|(s, e)| cursor >= *s && cursor <= *e)
        .unwrap_or(ranges.len().saturating_sub(1));

    // 输入超过可视高度时，窗口跟随光标，保证正在编辑的行始终可见。
    let visible = usize::from(area.height);
    let start_line = if ranges.len() > visible {
        active_line
            .saturating_sub(visible.saturating_sub(1))
            .min(ranges.len() - visible)
    } else {
        0
    };

    // 鼠标选区快照：文本区矩形（提示符 2 列 + 右侧 1 列留白之外）、可视首行、全部逻辑行文本。
    state.last_input_rect = Some(Rect {
        x: area.x.saturating_add(2),
        y: area.y,
        width: area.width.saturating_sub(3).max(1),
        height: u16::try_from(visible.min(ranges.len()).max(1)).unwrap_or(u16::MAX),
    });
    state.last_input_view_start = start_line;
    state.last_input_lines = ranges_with_breaks
        .iter()
        .map(|(s, e, _)| chars[*s..*e].iter().collect::<String>())
        .collect();
    state.last_input_meta = ranges_with_breaks
        .iter()
        .zip(state.last_input_lines.iter())
        .map(|((_, _, break_kind), text)| {
            LineCopyMeta::content(0, str_width(text), *break_kind)
        })
        .collect();
    let end_line = (start_line + visible).min(ranges.len());

    let mut lines: Vec<Line<'static>> = Vec::new();
    for (idx, (s, e)) in ranges
        .iter()
        .enumerate()
        .take(end_line)
        .skip(start_line)
    {
        let prompt = if idx == 0 {
            let prompt_fg = if state
                .plan_state
                .as_ref()
                .and_then(PlanModeState::marker)
                .is_some()
            {
                theme::WARN
            } else if state.is_streaming {
                theme::ACCENT_DIM
            } else {
                theme::ACCENT
            };
            Span::styled(
                "› ",
                Style::default()
                    .fg(prompt_fg)
                    .add_modifier(Modifier::BOLD),
            )
        } else if idx == start_line && start_line > 0 {
            Span::styled("↑ ", faint())
        } else if idx + 1 == end_line && end_line < ranges.len() {
            Span::styled("↓ ", faint())
        } else {
            Span::raw("  ")
        };
        let mut spans: Vec<Span<'static>> = vec![prompt];

        let text: String = chars[*s..*e].iter().collect();
        if idx == active_line {
            if state.input_buffer.is_empty() {
                // 块光标压在占位符首字上：光标与正文同列，一敲键不左跳。
                let placeholder_raw = if crate::tui::runtime_bridge::active_sub_session_is_background_running(state) {
                    "子智能体后台运行中（实时视图）"
                } else {
                    "写下任务，或输入 / 查看命令"
                };
                let placeholder = truncate_width(placeholder_raw, text_width);
                let mut ph = placeholder.chars();
                if let Some(first) = ph.next() {
                    spans.push(Span::styled(
                        first.to_string(),
                        Style::default().fg(theme::CANVAS).bg(theme::ACCENT),
                    ));
                    let rest: String = ph.collect();
                    if !rest.is_empty() {
                        spans.push(Span::styled(rest, Style::default().fg(theme::MUTED)));
                    }

                }
            } else {
                push_styled_composer_slice(
                    &mut spans,
                    &chars,
                    *s,
                    cursor.min(*e),
                    &highlights,
                );
                let on_char = cursor < *e;
                let cursor_text = if on_char {
                    chars[cursor].to_string()
                } else {
                    " ".to_string()
                };
                spans.push(Span::styled(
                    cursor_text,
                    Style::default().fg(theme::CANVAS).bg(theme::ACCENT),
                ));
                let after_start = if on_char { cursor + 1 } else { cursor };
                push_styled_composer_slice(
                    &mut spans,
                    &chars,
                    after_start.min(*e),
                    *e,
                    &highlights,
                );
            }
        } else if !text.is_empty() {
            push_styled_composer_slice(&mut spans, &chars, *s, *e, &highlights);
        }

        lines.push(Line::from(spans));
    }

    // 输入框文本同样支持鼠标选区高亮：行号映射到 `INPUT_LINE_BASE + 逻辑行号`，
    // 列号需向右偏移 2 列以跳过行首提示符（`› ` / `  `），保证高亮与复制字符严格对齐。
    let selection_range = state.mouse_selection.normalized_range();
    let input_first_line = INPUT_LINE_BASE + start_line;
    apply_selection_highlight_with_col_offset(&mut lines, input_first_line, selection_range, 2);

    let widget = Paragraph::new(lines).style(Style::default().bg(theme::SURFACE));
    f.render_widget(widget, area);
}
