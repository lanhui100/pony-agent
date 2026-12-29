//! 鼠标文本选择与复制（原 `tui.rs` 内联实现，机械外移）。
//! 坐标换算、跨行提取、OSC52 复制——全部纯函数，无渲染副作用。

use super::{TuiState, INPUT_LINE_BASE, char_width, Line, Style, Modifier, Span, snap_col_to_glyph_start, chat_line_plain_text};

/// 视觉行与上一行的逻辑衔接方式：硬换行（独立逻辑行）或软折行（同一逻辑行的续行）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineBreakKind {
    HardBreak,
    SoftWrap,
}

/// 单条渲染视觉行的复制元数据：区分逻辑正文区间、软折行续行与纯装饰行。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineCopyMeta {
    /// 可复制正文的起始显示列（跳过 RAIL / CODE_BAND_PAD / 悬挂缩进等布局装饰列）
    pub content_start_col: usize,
    /// 可复制正文的结束显示列（半开区间，排除 `pad_line_with_bg` 填充尾随空格）
    pub content_end_col: usize,
    /// `true` 表示本行由上一视觉行软折行而来，跨行提取时无缝拼接，不插入 `'\n'`。
    pub soft_wrapped_from_prev: bool,
    /// `false` 表示纯装饰留白或合成标签行（如用户块上下内衬、代码块内衬、语言标签行），
    /// 跨行选区经过时自动跳过，避免粘贴出多余空行或伪注释。
    pub copyable: bool,
}

impl LineCopyMeta {
    pub fn content(start_col: usize, end_col: usize, break_kind: LineBreakKind) -> Self {
        Self {
            content_start_col: start_col,
            content_end_col: end_col.max(start_col),
            soft_wrapped_from_prev: break_kind == LineBreakKind::SoftWrap,
            copyable: true,
        }
    }

    pub fn blank() -> Self {
        Self {
            content_start_col: 0,
            content_end_col: 0,
            soft_wrapped_from_prev: false,
            copyable: true,
        }
    }

    pub fn decorative() -> Self {
        Self {
            content_start_col: 0,
            content_end_col: 0,
            soft_wrapped_from_prev: false,
            copyable: false,
        }
    }
}

/// 文本字符坐标（行、字符索引）
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct TextCoord {
    pub line: usize,
    pub col: usize,
}

/// 鼠标拖拽选择状态机
#[derive(Debug, Clone, Default)]
pub struct MouseSelectionState {
    pub active: bool,
    pub anchor: Option<TextCoord>,
    pub head: Option<TextCoord>,
    pub debounce_until: Option<std::time::Instant>,
    pub copied_range: Option<(TextCoord, TextCoord)>,
}

/// 鼠标命中 → 选区坐标（`None` = 不在任何可选择区域内）。
///
/// 坐标空间统一：正文用 0 起始的绝对渲染行号；输入框用 `INPUT_LINE_BASE + 逻辑行号`。
#[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
pub fn selection_point_at(state: &TuiState, x: u16, y: u16) -> Option<TextCoord> {
    if let Some(rect) = state.last_input_rect {
        if x >= rect.x
            && x < rect.x.saturating_add(rect.width)
            && y >= rect.y
            && y < rect.y.saturating_add(rect.height)
        {
            let line = INPUT_LINE_BASE + state.last_input_view_start + (y - rect.y) as usize;
            return Some(TextCoord {
                line,
                col: snap_hit_col(state, line, (x - rect.x) as usize),
            });
        }
    }
    let chat_rect = state.last_chat_rect?;
    if x >= chat_rect.x
        && x < chat_rect.x.saturating_add(chat_rect.width)
        && y >= chat_rect.y
        && y < chat_rect.y.saturating_add(chat_rect.height)
    {
        let line = (y - chat_rect.y) as usize + state.effective_scroll_offset as usize;
        return Some(TextCoord {
            line,
            col: snap_hit_col(state, line, (x - chat_rect.x) as usize),
        });
    }
    None
}

/// 拖拽时的命中：越出正文矩形后吸附到可视区首/末行与左右边界，保证连续扩选不中断。
#[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
pub fn selection_drag_point(state: &TuiState, x: u16, y: u16) -> Option<TextCoord> {
    if let Some(coord) = selection_point_at(state, x, y) {
        return Some(coord);
    }
    let chat_rect = state.last_chat_rect?;
    if chat_rect.width == 0 || chat_rect.height == 0 {
        return None;
    }
    let x_clamped = x
        .max(chat_rect.x)
        .min(chat_rect.x.saturating_add(chat_rect.width).saturating_sub(1));
    let last_row = chat_rect.height.saturating_sub(1) as usize;
    let row = (y as usize)
        .saturating_sub(chat_rect.y as usize)
        .min(last_row);
    let line = row + state.effective_scroll_offset as usize;
    Some(TextCoord {
        line,
        col: snap_hit_col(state, line, (x_clamped - chat_rect.x) as usize),
    })
}

/// 跨区域（正文 ↔ 输入框）选区提取：按坐标行号拆分两段，避免构造百万级空行占位。
pub fn extract_selection_across(
    chat_lines: &[String],
    input_lines: &[String],
    anchor: TextCoord,
    head: TextCoord,
) -> String {
    let (start, end) = if anchor <= head {
        (anchor, head)
    } else {
        (head, anchor)
    };
    if start.line >= INPUT_LINE_BASE {
        let from = TextCoord {
            line: start.line - INPUT_LINE_BASE,
            col: start.col,
        };
        let to = TextCoord {
            line: end.line - INPUT_LINE_BASE,
            col: end.col,
        };
        return extract_selected_by_display_cols(input_lines, from, to);
    }
    if end.line < INPUT_LINE_BASE {
        return extract_selected_by_display_cols(chat_lines, start, end);
    }
    let chat_tail = extract_selected_by_display_cols(
        chat_lines,
        start,
        TextCoord {
            line: chat_lines.len().saturating_sub(1),
            col: usize::MAX,
        },
    );
    let input_part = extract_selected_by_display_cols(
        input_lines,
        TextCoord { line: 0, col: 0 },
        TextCoord {
            line: end.line - INPUT_LINE_BASE,
            col: end.col,
        },
    );
    match (chat_tail.is_empty(), input_part.is_empty()) {
        (true, _) => input_part,
        (false, true) => chat_tail,
        (false, false) => format!("{chat_tail}\n{input_part}"),
    }
}

/// 带逻辑行元数据的跨区域（正文 ↔ 输入框）无损选区提取。
///
/// 相比 `extract_selection_across`：
/// - 软折行续行无缝拼接（不插硬换行 `'\n'`）；
/// - 跳过续行左轨 `RAIL` / 代码块 `CODE_BAND_PAD` / 悬挂缩进等布局装饰列；
/// - 跳过 `copyable == false` 的装饰留白与语言标签行；
/// - 排除 `pad_line_with_bg` 尾随填充空格，同时保留英文软折行处的真实词间空格。
pub fn extract_selection_across_with_meta(
    chat_lines: &[String],
    chat_metas: &[LineCopyMeta],
    input_lines: &[String],
    input_metas: &[LineCopyMeta],
    anchor: TextCoord,
    head: TextCoord,
) -> String {
    let (start, end) = if anchor <= head {
        (anchor, head)
    } else {
        (head, anchor)
    };
    if start.line >= INPUT_LINE_BASE {
        let from = TextCoord {
            line: start.line - INPUT_LINE_BASE,
            col: start.col,
        };
        let to = TextCoord {
            line: end.line - INPUT_LINE_BASE,
            col: end.col,
        };
        return extract_selected_by_display_cols_with_meta(input_lines, input_metas, from, to);
    }
    if end.line < INPUT_LINE_BASE {
        return extract_selected_by_display_cols_with_meta(chat_lines, chat_metas, start, end);
    }
    let chat_tail = extract_selected_by_display_cols_with_meta(
        chat_lines,
        chat_metas,
        start,
        TextCoord {
            line: chat_lines.len().saturating_sub(1),
            col: usize::MAX,
        },
    );
    let input_part = extract_selected_by_display_cols_with_meta(
        input_lines,
        input_metas,
        TextCoord { line: 0, col: 0 },
        TextCoord {
            line: end.line - INPUT_LINE_BASE,
            col: end.col,
        },
    );
    match (chat_tail.is_empty(), input_part.is_empty()) {
        (true, _) => input_part,
        (false, true) => chat_tail,
        (false, false) => format!("{chat_tail}\n{input_part}"),
    }
}

/// 将文本编码为 OSC 52 终端剪贴板序列
pub fn encode_osc52_copy(text: &str) -> String {
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
    format!("\x1b]52;c;{b64}\x07")
}

/// 判断给定坐标是否落在由 anchor 和 head 围成的选区内
pub fn is_coord_selected(coord: TextCoord, anchor: TextCoord, head: TextCoord) -> bool {
    let (start, end) = if anchor <= head {
        (anchor, head)
    } else {
        (head, anchor)
    };
    if coord.line < start.line || coord.line > end.line {
        return false;
    }
    if start.line == end.line {
        coord.col >= start.col && coord.col <= end.col
    } else if coord.line == start.line {
        coord.col >= start.col
    } else if coord.line == end.line {
        coord.col <= end.col
    } else {
        true
    }
}

/// 从多行纯文本切片中截取选区内的文本内容
pub fn extract_selected_text(lines: &[String], anchor: TextCoord, head: TextCoord) -> String {
    let (start, end) = if anchor <= head {
        (anchor, head)
    } else {
        (head, anchor)
    };
    if lines.is_empty() || start.line >= lines.len() {
        return String::new();
    }
    let end_line = end.line.min(lines.len() - 1);
    if start.line == end_line {
        let line = &lines[start.line];
        let chars: Vec<char> = line.chars().collect();
        if chars.is_empty() || start.col >= chars.len() {
            return String::new();
        }
        let end_col = end.col.min(chars.len().saturating_sub(1));
        if start.col > end_col {
            return String::new();
        }
        chars[start.col..=end_col].iter().collect()
    } else {
        let mut result = Vec::new();
        for (line_idx, line) in lines.iter().enumerate().take(end_line + 1).skip(start.line) {
            let chars: Vec<char> = line.chars().collect();
            if line_idx == start.line {
                if !chars.is_empty() && start.col < chars.len() {
                    result.push(chars[start.col..].iter().collect::<String>());
                } else {
                    result.push(String::new());
                }
            } else if line_idx == end_line {
                if chars.is_empty() {
                    result.push(String::new());
                } else {
                    let end_col = end.col.min(chars.len().saturating_sub(1));
                    result.push(chars[..=end_col].iter().collect::<String>());
                }
            } else {
                result.push(line.clone());
            }
        }
        result.join("\n")
    }
}

/// 单个字形占据的显示列区间 `[start, end]`（闭区间，供选区判定用）。
///
/// 零宽字形（变体选择符 / ZWJ，`char_width == 0`）按「附着在前一个占列字形上」处理：
/// 区间收缩为前一列（`display_col.saturating_sub(1)`），既不出现 `width - 1` 在
/// `width == 0` 时的下溢 panic，也只在覆盖兜底字形那一列时才被选中（不吞相邻可见字符）。
fn glyph_col_span(display_col: usize, width: usize) -> (usize, usize) {
    if width == 0 {
        let attached = display_col.saturating_sub(1);
        (attached, attached)
    } else {
        (display_col, display_col + width - 1)
    }
}

/// 显示列语义的精确选区提取（鼠标选区的真实路径）。
///
/// - `anchor` / `head` 的 `col` 是**终端显示列**（宽字符占 2 列），不是 char 索引；
/// - 端点语义为「包含该列所在的字符」，拖到宽字符右半格也整字选中；
/// - 每行右侧的底色填充空格是渲染产物，复制时裁掉，避免粘贴出尾随空白。
pub fn extract_selected_by_display_cols(
    lines: &[String],
    anchor: TextCoord,
    head: TextCoord,
) -> String {
    let (start, end) = if anchor <= head {
        (anchor, head)
    } else {
        (head, anchor)
    };
    if lines.is_empty() || start.line >= lines.len() {
        return String::new();
    }
    let end_line = end.line.min(lines.len() - 1);
    let mut out: Vec<String> = Vec::new();
    for (line_idx, line) in lines.iter().enumerate().take(end_line + 1).skip(start.line) {
        let col_from = if line_idx == start.line { start.col } else { 0 };
        let col_to = if line_idx == end.line {
            end.col
        } else {
            usize::MAX
        };
        let mut buf = String::new();
        let mut display_col = 0usize;
        for ch in line.chars() {
            let width = char_width(ch);
            let (ch_start, ch_end) = glyph_col_span(display_col, width);
            display_col += width;
            if ch_end >= col_from && ch_start <= col_to {
                buf.push(ch);
            } else if !buf.is_empty() {
                break;
            }
        }
        out.push(buf.trim_end().to_string());
    }
    out.join("\n")
}

/// 显示列语义 + 逻辑行元数据驱动的无损选区提取。
pub fn extract_selected_by_display_cols_with_meta(
    lines: &[String],
    metas: &[LineCopyMeta],
    anchor: TextCoord,
    head: TextCoord,
) -> String {
    let (start, end) = if anchor <= head {
        (anchor, head)
    } else {
        (head, anchor)
    };
    if lines.is_empty() || start.line >= lines.len() {
        return String::new();
    }
    let end_line = end.line.min(lines.len() - 1);
    let mut result = String::new();
    let mut has_emitted = false;

    for (line_idx, line) in lines.iter().enumerate().take(end_line + 1).skip(start.line) {
        let meta = metas.get(line_idx).copied();
        if let Some(m) = meta {
            if !m.copyable {
                continue;
            }
        }
        let raw_from = if line_idx == start.line { start.col } else { 0 };
        let raw_to = if line_idx == end.line {
            end.col
        } else {
            usize::MAX
        };

        let buf = if let Some(m) = meta {
            if m.content_end_col <= m.content_start_col {
                String::new()
            } else {
                let col_from = raw_from.max(m.content_start_col);
                let col_to = raw_to.min(m.content_end_col.saturating_sub(1));
                if col_from > col_to {
                    String::new()
                } else {
                    slice_line_by_display_cols(line, col_from, col_to)
                }
            }
        } else {
            slice_line_by_display_cols(line, raw_from, raw_to)
                .trim_end()
                .to_string()
        };

        // 单行空选中（例如只在左轨空白里划过）不产出空内容。
        if start.line == end_line && buf.is_empty() {
            continue;
        }

        if !has_emitted {
            result.push_str(&buf);
            has_emitted = true;
        } else if meta.is_some_and(|m| m.soft_wrapped_from_prev) {
            result.push_str(&buf);
        } else {
            result.push('\n');
            result.push_str(&buf);
        }
    }
    result
}

fn slice_line_by_display_cols(line: &str, col_from: usize, col_to: usize) -> String {
    let mut buf = String::new();
    let mut display_col = 0usize;
    for ch in line.chars() {
        let width = char_width(ch);
        let (ch_start, ch_end) = glyph_col_span(display_col, width);
        display_col += width;
        if ch_end >= col_from && ch_start <= col_to {
            buf.push(ch);
        } else if !buf.is_empty() {
            break;
        }
    }
    buf
}

/// 鼠标选区高亮：选区用**绝对行号 + 显示列**表达，窗口可能只是全量行的一段，故需要 `first_line` 偏移。
pub fn apply_selection_highlight(
    lines: &mut [Line<'static>],
    first_line: usize,
    range: Option<(TextCoord, TextCoord)>,
) {
    apply_selection_highlight_with_col_offset(lines, first_line, range, 0);
}

/// 带水平列偏移的选区高亮（输入框行首含 2 列提示符 `› `，而 `TextCoord.col` 从正文第 0 列起算）。
#[expect(clippy::similar_names, reason = "局部变量名直接映射领域术语与既有上下文命名")]
pub fn apply_selection_highlight_with_col_offset(
    lines: &mut [Line<'static>],
    first_line: usize,
    range: Option<(TextCoord, TextCoord)>,
    col_offset: usize,
) {
    let Some((start, end)) = range else {
        return;
    };
    let highlight_style = Style::default().add_modifier(Modifier::REVERSED);
    let last_line = first_line + lines.len().saturating_sub(1);
    for line_idx in start.line..=end.line.min(last_line) {
        let Some(local_idx) = line_idx.checked_sub(first_line) else {
            continue;
        };
        let Some(old_line) = lines.get(local_idx) else {
            continue;
        };
        // 本行参与的显示列窗口（起行取 start.col + col_offset，续行从 col_offset 起以避开提示符）。
        let col_from = if line_idx == start.line {
            start.col.saturating_add(col_offset)
        } else {
            col_offset
        };
        let col_to = if line_idx == end.line {
            end.col.saturating_add(col_offset)
        } else {
            usize::MAX
        };
        let mut new_spans: Vec<Span<'static>> = Vec::new();
        let mut display_col = 0usize;
        for span in &old_line.spans {
            let base_style = span.style;
            let mut segment = String::new();
            let mut in_sel = false;
            for ch in span.content.chars() {
                // 宽字符占 2 列：旧实现每 char 只 +1 列，导致中文/emoji 行选区整体左漂。
                let width = char_width(ch);
                let (ch_start, ch_end) = glyph_col_span(display_col, width);
                display_col += width;
                let is_sel = ch_end >= col_from && ch_start <= col_to;
                if segment.is_empty() {
                    in_sel = is_sel;
                    segment.push(ch);
                } else if in_sel == is_sel {
                    segment.push(ch);
                } else {
                    let style = if in_sel {
                        base_style.patch(highlight_style)
                    } else {
                        base_style
                    };
                    new_spans.push(Span::styled(std::mem::take(&mut segment), style));
                    in_sel = is_sel;
                    segment.push(ch);
                }
            }
            if !segment.is_empty() {
                let style = if in_sel {
                    base_style.patch(highlight_style)
                } else {
                    base_style
                };
                new_spans.push(Span::styled(segment, style));
            }
        }
        lines[local_idx] = Line::from(new_spans);
    }
}

/// 命中列 → 选区列：正文行与输入框行都按「字形起点」归约（宽字符整字语义）。
pub fn snap_hit_col(state: &TuiState, line: usize, raw_col: usize) -> usize {
    if line >= INPUT_LINE_BASE {
        state
            .last_input_lines
            .get(line - INPUT_LINE_BASE)
            .map_or(raw_col, |text| snap_col_to_glyph_start(text, raw_col))
    } else {
        chat_line_plain_text(state, line)
            .map_or(raw_col, |text| snap_col_to_glyph_start(&text, raw_col))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glyph_col_span_shrinks_zero_width_to_previous_col() {
        assert_eq!(glyph_col_span(0, 0), (0, 0));
        assert_eq!(glyph_col_span(5, 0), (4, 4));
        assert_eq!(glyph_col_span(0, 1), (0, 0));
        assert_eq!(glyph_col_span(3, 2), (3, 4));
    }

    #[test]
    fn extract_selected_by_display_cols_handles_zero_width_glyph() {
        let line = format!("{} 任务 1/2", crate::tui::text::GLYPH_CHECK);
        let lines = vec![line.clone()];
        let first_col = extract_selected_by_display_cols(
            &lines,
            TextCoord { line: 0, col: 0 },
            TextCoord { line: 0, col: 0 },
        );
        assert_eq!(first_col, crate::tui::text::GLYPH_CHECK);
        assert!(first_col.contains('\u{fe0e}'));

        let whole_line = extract_selected_by_display_cols(
            &lines,
            TextCoord { line: 0, col: 0 },
            TextCoord {
                line: 0,
                col: usize::MAX,
            },
        );
        assert!(whole_line.contains('\u{fe0e}'));
    }

    #[test]
    fn apply_selection_highlight_handles_zero_width_glyph() {
        let text = format!("{} 任务 1/2", crate::tui::text::GLYPH_CHECK);
        let mut lines: Vec<Line<'static>> = vec![Line::from(text.clone())];
        apply_selection_highlight(
            &mut lines,
            0,
            Some((TextCoord { line: 0, col: 0 }, TextCoord { line: 0, col: 0 })),
        );
        let joined: String = lines[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(joined, text);
        assert!(joined.contains('\u{fe0e}'));
    }
}
