//! Ask（`ask_user`）内联问答面板：行口径、选项折行、多选标记与渲染（原 `tui.rs` 内联实现，机械外移）。
//!
//! 一处口径：面板高度（[`inline_ask_height`]）与渲染（[`render_ask_inline`]）共用
//! [`ask_question_lines`] / [`ask_option_rows`] / [`ask_custom_input_rows`] / [`ask_key_hint`]，
//! 行数不会分叉。

use super::{char_width, is_no_line_start, decode_escaped_newlines, AskUserQuestion, AskUserState, Span, Line, theme, Style, wrap_line, line_display_width, Modifier, CARET, TuiState, InteractionMode, RAIL, Frame, Rect, fill, hairline, blank, muted, faint, Paragraph, PlanReviewIntent, paste_to_single_line};

/// Ask 面板的呼吸节奏：2 帧交替（每帧约 450ms），只在问答等待期生效。
pub fn ask_pulse_glyph(tick: usize) -> &'static str {
    if tick.is_multiple_of(2) {
        "◆"
    } else {
        "◇"
    }
}

/// 内联 Ask 面板高度：分隔线 + 标题 + 选项(含自定义输入) + 键位提示；无问答时为 0。
/// Ask 面板问题正文换行：首行 `first_width`、续行 `rest_width`（CJK 宽度感知）。
///
/// 与 `wrap_line` 同一套行首避让规则（标点不落行首）；**绝不**用省略号截断 ——
/// 问题必须完整可读。空问题返回单条空串，保证调用方至少有一行可渲染。
pub fn wrap_ask_question(question: &str, first_width: usize, rest_width: usize) -> Vec<String> {
    let first_limit = first_width.max(1);
    let rest_limit = rest_width.max(1);
    let mut out: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut col = 0usize;
    let mut limit = first_limit;
    for ch in question.chars() {
        let w = char_width(ch);
        if col + w > limit && col > 0 && !is_no_line_start(ch) {
            out.push(std::mem::take(&mut current));
            col = 0;
            limit = rest_limit;
        }
        current.push(ch);
        col += w;
    }
    out.push(current);
    out
}

/// Ask 面板选项行的固定前缀宽度：` 轨标 + 标记 + 空格` = 5 列。
/// 折行后的续行按同一缩进对齐，保证文字始终落在标签列、绝不越过面板右缘。
pub const ASK_OPTION_INDENT: usize = 5;

/// 自定义输入的**占位**文案（空字段时显示，用最弱前景色，绝不冒充真实内容）。
pub const ASK_CUSTOM_INPUT_PLACEHOLDER: &str = "自定义输入…";

/// 提问正文 → 渲染行：先还原字面转义换行，再按真实换行分段、逐段按宽度折行。
///
/// 高度计算与渲染**共用**本函数，两者行数不会分叉。
pub fn ask_question_lines(question: &str, width: usize) -> Vec<String> {
    let decoded = decode_escaped_newlines(question);
    let limit = width.max(1);
    let mut out: Vec<String> = Vec::new();
    for raw in decoded.lines() {
        let line = raw.trim_end();
        if line.is_empty() {
            // 空行是模型有意给出的段落分隔：保留成一行空白，不要被折行吞掉。
            out.push(String::new());
        } else {
            out.extend(wrap_ask_question(line, limit, limit));
        }
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

/// Ask 面板右侧留白：正文不与面板右缘贴边（与左侧 RAIL 一起构成对称呼吸）。
pub const ASK_RIGHT_GUTTER: usize = 1;

/// 面向用户的分组标签：运行时内部 id（`builtin:ask_user`）不得上屏。
pub fn ask_display_header(question: &AskUserQuestion) -> Option<String> {
    question
        .header
        .as_ref()
        .map(|header| header.trim())
        .filter(|header| !header.is_empty())
        .filter(|header| !header.contains(':') && !header.starts_with("builtin"))
        .map(str::to_string)
}

/// 选项标记：多选用勾选框（已勾 `▣` / 未勾 `▢`），单选用圆点（焦点 `●` / 其余 `○`）。
pub fn ask_option_marker(question: &AskUserQuestion, ask: &AskUserState, index: usize) -> &'static str {
    if question.multi_select {
        if ask.multi_selected_indices.contains(&index) {
            "▣"
        } else {
            "▢"
        }
    } else if index == ask.selected_option_index {
        "●"
    } else {
        "○"
    }
}

/// 将多行 Markdown 方案正文按终端显示宽度折行（保留空行，绝不横向截断）。
pub fn wrap_plan_markdown_lines(plan: &str, width: usize) -> Vec<String> {
    let limit = width.max(8);
    let mut wrapped = Vec::new();
    for raw_line in plan.lines() {
        if raw_line.is_empty() {
            wrapped.push(String::new());
        } else {
            wrapped.extend(wrap_ask_question(raw_line, limit, limit));
        }
    }
    if wrapped.is_empty() {
        wrapped.push(String::new());
    }
    wrapped
}

/// Ask 面板的键位提示：按当前状态给最短的一组（esc = 忽略此提问，不是「过期」）。
pub fn ask_key_hint(ask: &AskUserState) -> &'static str {
    if ask.is_plan_review() {
        return if ask.is_custom_input_active {
            "输入修改意见 · ↵ 发送给模型继续规划 · esc 返回决策"
        } else {
            "↑↓/PgUp/PgDn 滚动方案 · 按 A 批准 · 按 R 提修改意见 · 按 Esc 自由对话"
        };
    }
    let has_options = ask
        .current_question()
        .is_some_and(|question| !question.options.is_empty());
    let multi = ask
        .current_question()
        .is_some_and(|question| question.multi_select);
    if !has_options {
        "输入回答 · ↵ 提交 · esc 忽略此提问"
    } else if ask.is_custom_input_active {
        "输入自定义回答 · ↵ 提交 · esc 忽略此提问"
    } else if multi {
        "↑↓ 移动 · space 勾选 · ↵ 提交 · esc 忽略此提问"
    } else {
        "↑↓ 移动 · ↵ 确认 · esc 忽略此提问"
    }
}

/// 选项行的焦点态。
///
/// 为什么不用 `bool`：调用点 `rows(true, …)` 读不出语义，且仓内 lint 表把「bool 形参」
/// 按零容忍登记（`.meta/lints/clippy.toml` 的 `max-fn-params-bools=0`）。公开的
/// [`ask_option_rows`] 保留既有 bool 签名（外部契约不因 lint 而改），内部实现一律走枚举。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AskRowFocus {
    Idle,
    Focused,
}

impl AskRowFocus {
    #[expect(clippy::fn_params_excessive_bools, reason = "保持既有显式布尔开关参数签名以维持调用契约")]
    fn from_bool(focused: bool) -> Self {
        if focused {
            Self::Focused
        } else {
            Self::Idle
        }
    }

    fn is_focused(self) -> bool {
        matches!(self, Self::Focused)
    }
}

/// 把一段**已带样式的**内容折行成选项行：前缀（轨标 + 标记）、续行缩进、右侧铺底。
///
/// 选项行与「自定义输入」行共用本函数——两处若各写一份折行/缩进/铺底，面板宽度一变
/// 就会一条对一条错（高度口径随之漂移）。
fn ask_rows_from_content(
    focus: AskRowFocus,
    marker: &str,
    content: Vec<Span<'static>>,
    width: usize,
) -> Vec<Line<'static>> {
    let focused = focus.is_focused();
    let bg = if focused {
        theme::SURFACE_SEL
    } else {
        theme::CANVAS
    };
    let bar_style = if focused {
        Style::default().fg(theme::ACCENT).bg(bg)
    } else {
        Style::default().bg(bg)
    };
    let marker_style = if focused {
        Style::default().fg(theme::ACCENT).bg(bg)
    } else {
        Style::default().fg(theme::MUTED).bg(bg)
    };

    let width = width.max(ASK_OPTION_INDENT + 4);
    let text_width = width
        .saturating_sub(ASK_OPTION_INDENT + ASK_RIGHT_GUTTER)
        .max(4);

    let mut rows: Vec<Line<'static>> = Vec::new();
    for (index, line) in wrap_line(&Line::from(content), text_width)
        .into_iter()
        .enumerate()
    {
        let mut spans: Vec<Span<'static>> = Vec::with_capacity(line.spans.len() + 4);
        if index == 0 {
            spans.push(Span::raw(" "));
            spans.push(Span::styled(if focused { "▌" } else { " " }, bar_style));
            spans.push(Span::raw(" "));
            spans.push(Span::styled(format!("{marker} "), marker_style));
        } else {
            spans.push(Span::styled(
                " ".repeat(ASK_OPTION_INDENT),
                Style::default().bg(bg),
            ));
        }
        let used = ASK_OPTION_INDENT + line_display_width(&line);
        spans.extend(line.spans);
        let pad = width.saturating_sub(used);
        if pad > 0 {
            spans.push(Span::styled(" ".repeat(pad), Style::default().bg(bg)));
        }
        rows.push(Line::from(spans));
    }
    rows
}

/// 一条选项渲染成**若干行**：长标签 / 长说明按显示宽度折行，绝不省略、绝不越过面板右缘。
///
/// 行结构 ` 轨标 标记 标签  说明`；续行按 [`ASK_OPTION_INDENT`] 缩进对齐标签列，焦点行整块
/// `SURFACE_SEL` 铺底（含续行），让「当前焦点」在折行后仍是一个完整色块而不是半行。
#[expect(clippy::fn_params_excessive_bools, reason = "保持既有显式布尔开关参数签名以维持调用契约")]
pub fn ask_option_rows(
    focused: bool,
    marker: &str,
    label: &str,
    description: &str,
    width: usize,
) -> Vec<Line<'static>> {
    let bg = if focused {
        theme::SURFACE_SEL
    } else {
        theme::CANVAS
    };
    let label_style = if focused {
        Style::default()
            .fg(theme::INK)
            .bg(bg)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(theme::INK_SOFT).bg(bg)
    };
    let desc_style = if focused {
        Style::default().fg(theme::INK_SOFT).bg(bg)
    } else {
        Style::default().fg(theme::MUTED).bg(bg)
    };

    let mut content: Vec<Span<'static>> = vec![Span::styled(label.to_string(), label_style)];
    if !description.trim().is_empty() {
        content.push(Span::styled("  ", Style::default().bg(bg)));
        content.push(Span::styled(description.trim().to_string(), desc_style));
    }
    ask_rows_from_content(AskRowFocus::from_bool(focused), marker, content, width)
}

/// 「自定义输入」行：空态是**占位**（最弱前景、非粗体，明确"这不是已输入内容"），
/// 有内容时才是正文色。
///
/// 光标恒定占 **1 列**：旧实现只在呼吸的偶数帧插入 `▏`，行宽每 450ms 变一次，
/// 折行行数与面板高度随之抖动。现在亮/暗两帧写的是同一个 1 列单元，宽度恒等。
pub fn ask_custom_input_rows(
    ask: &AskUserState,
    focus: AskRowFocus,
    tick: usize,
    width: usize,
) -> Vec<Line<'static>> {
    let focused = focus.is_focused();
    let bg = if focused {
        theme::SURFACE_SEL
    } else {
        theme::CANVAS
    };
    let mut content: Vec<Span<'static>> = Vec::new();
    let typing = !ask.custom_input.is_empty();
    if typing {
        content.push(Span::styled(
            ask.custom_input.clone(),
            Style::default().fg(theme::INK).bg(bg),
        ));
    } else {
        content.push(Span::styled(
            ASK_CUSTOM_INPUT_PLACEHOLDER,
            Style::default().fg(theme::GHOST).bg(bg),
        ));
    }
    if focused {
        // 亮帧画 `▏`，暗帧画等宽空格：字形变、宽度不变 ⇒ 不抖。
        let caret = if tick.is_multiple_of(2) { CARET } else { " " };
        content.push(Span::styled(
            caret,
            Style::default().fg(theme::ACCENT).bg(bg),
        ));
    }
    ask_rows_from_content(focus, "›", content, width)
}

/// 内联 Ask 面板高度（渲染与几何计算的**唯一**口径）。
///
/// 结构自上而下：发丝线 1 + 上内边距 1 + 标题 1 + 问题正文(≥1) + 问答间距 1 +
/// 选项行(可折行) + 键位提示 1 + 下内边距 1。上限只防极端长文本吞掉整屏：`ui()` 仍会按
/// 消息区几何二次收缩（不得越过 header / composer）。
#[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
#[expect(clippy::cast_possible_truncation, reason = "领域数值范围受限（时间戳/长度/终端坐标），截断转换在契约边界内安全")]
pub fn inline_ask_height(state: &TuiState, width: usize) -> u16 {
    if state.mode != InteractionMode::AskUserQuestion {
        return 0;
    }
    let Some(ask) = &state.ask_user_state else {
        return 0;
    };
    let width = width.max(1);
    if let Some(review) = ask.plan_review() {
        let content_width = width.saturating_sub(RAIL + ASK_RIGHT_GUTTER).max(8);
        let plan_rows = wrap_plan_markdown_lines(&review.plan, content_width)
            .len()
            .clamp(3, 14);
        let action_rows = if ask.is_custom_input_active { 2 } else { 1 };
        let needed = 6 + plan_rows + action_rows;
        let cap = if width >= 60 { 26 } else { 20 };
        return u16::try_from(needed).unwrap_or(cap).clamp(8, cap);
    }
    let prompt = ask
        .current_question()
        .map(|q| q.question.trim())
        .unwrap_or_default();
    let question_width = width.saturating_sub(RAIL + ASK_RIGHT_GUTTER).max(8);
    let question_rows = ask_question_lines(prompt, question_width).len().max(1);
    let option_rows = ask
        .current_question()
        .map_or(0, |question| {
            let mut rows = 0usize;
            for (index, option) in question.options.iter().enumerate() {
                let focused = index == ask.selected_option_index;
                rows += ask_option_rows(
                    focused,
                    ask_option_marker(question, ask, index),
                    &option.label,
                    option.description.as_deref().unwrap_or(""),
                    width,
                )
                .len();
            }
            let focused = ask.selected_option_index == question.options.len();
            rows + ask_custom_input_rows(
                ask,
                AskRowFocus::from_bool(focused),
                state.spinner_tick,
                width,
            )
            .len()
        });
    let needed = 6 + question_rows + option_rows;
    let cap = if width >= 60 { 40 } else { 24 };
    (needed as u16).min(cap).max(4)
}

/// 信息流底部的内联问答面板（无边框、无遮罩，与正文同一 CANVAS 底色）。
///
/// 版式（每块之间都有呼吸行，不再把所有东西挤成一段）：
///
/// ```text
/// ▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁
///
///   ◆ 提问  验收分支  1/2
///   请选择本次交付的执行架构…
///
///   ▌ ▣ 分支 A  先做冒烟
///     ▢ 分支 B  直接全量（长文本会折行，续行与标签列对齐）
///   ▌ > 自定义输入…
///   ↑↓ 移动 · space 勾选 · ↵ 提交 · esc 忽略此提问
///
/// ```
#[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
pub fn render_ask_inline(f: &mut Frame<'_>, area: Rect, state: &TuiState) {
    let Some(ask) = &state.ask_user_state else {
        return;
    };
    if let Some(review) = ask.plan_review() {
        render_plan_review_inline(f, area, state, ask, review);
        return;
    }
    fill(f, area, theme::CANVAS);
    let width = area.width as usize;
    let budget = area.height as usize;
    let question_style = Style::default().fg(theme::INK);

    // ── head：发丝线 + 上内边距 + 标题 + 问题正文 + 问答间距 ──────────────────
    let mut head: Vec<Line<'static>> = Vec::new();
    if budget >= 2 {
        head.push(hairline(width));
    }
    head.push(blank());

    let pulse = ask_pulse_glyph(state.spinner_tick);
    let mut title_spans: Vec<Span<'static>> = vec![
        Span::raw(" ".repeat(RAIL)),
        Span::styled(
            pulse,
            Style::default()
                .fg(theme::TERRACOTTA_BRIGHT)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(
            "提问",
            Style::default()
                .fg(theme::TERRACOTTA_BRIGHT)
                .add_modifier(Modifier::BOLD),
        ),
    ];
    if let Some(header) = ask.current_question().and_then(ask_display_header) {
        title_spans.push(Span::raw("  "));
        title_spans.push(Span::styled(header, muted()));
    }
    let total = ask.questions.len();
    if ask.current_question().is_some() && total > 1 {
        title_spans.push(Span::raw("  "));
        title_spans.push(Span::styled(
            format!("{}/{}", ask.current_question_index + 1, total),
            faint(),
        ));
    }
    if let Some(hint) = ask_timed_pending_hint(ask.timed_pending_timeout_seconds) {
        title_spans.push(Span::raw("  "));
        title_spans.push(Span::styled(hint, faint()));
    }
    head.push(Line::from(title_spans));

    // 问题正文**独占整块**：与「提问」chip 分行的原因是长问题折行后仍要能按段落阅读，
    // 挤在标题行里会让每一行都变成「chip + 半句问题」的碎读。
    //
    // 字重：正文用常规字重（不加粗）。层次靠「chip 用强调色加粗 / 正文用正文色常规」拉开，
    // 若正文也加粗，整块都在喊，反而看不出哪一行是标题。
    let question = ask
        .current_question()
        .map(|q| q.question.trim())
        .unwrap_or_default();
    let question_indent = " ".repeat(RAIL);
    let question_width = width.saturating_sub(RAIL + ASK_RIGHT_GUTTER).max(8);
    if question.is_empty() {
        head.push(Line::from(vec![
            Span::raw(question_indent),
            Span::styled("无等待确认的问题", faint()),
        ]));
    } else {
        for segment in ask_question_lines(question, question_width) {
            head.push(Line::from(vec![
                Span::raw(question_indent.clone()),
                Span::styled(segment, question_style),
            ]));
        }
    }
    // 问题与选项之间的呼吸行：提问与可点选项不再贴在一起。
    head.push(blank());

    // ── body：选项 + 自定义输入（长文本折行，焦点行整块高亮）──────────────────
    let mut body: Vec<Line<'static>> = Vec::new();
    if let Some(question) = ask.current_question() {
        for (index, option) in question.options.iter().enumerate() {
            let focused = index == ask.selected_option_index;
            body.extend(ask_option_rows(
                focused,
                ask_option_marker(question, ask, index),
                &option.label,
                option.description.as_deref().unwrap_or(""),
                width,
            ));
        }
        let focused = ask.selected_option_index == question.options.len();
        body.extend(ask_custom_input_rows(
            ask,
            AskRowFocus::from_bool(focused),
            state.spinner_tick,
            width,
        ));
    }

    // ── tail：键位提示 + 下内边距 ────────────────────────────────────────────
    let mut tail: Vec<Line<'static>> = vec![
        Line::from(vec![
            Span::raw(" ".repeat(RAIL + 1)),
            Span::styled(ask_key_hint(ask), faint()),
        ]),
        blank(),
    ];

    // 空间不足时**先丢选项尾部**：问题与键位提示（含 esc 出口）优先保留。
    let mut lines = head;
    let fixed = lines.len() + tail.len();
    if budget > fixed {
        lines.extend(body.into_iter().take(budget - fixed));
    }
    lines.append(&mut tail);
    if lines.len() > budget {
        lines.truncate(budget);
    }

    f.render_widget(
        Paragraph::new(lines).style(Style::default().bg(theme::CANVAS)),
        area,
    );
}

/// O1-A（B1795745933149）：timed ask 模式下展示给用户的待答态提示（`timeoutSeconds >= 0` 时启用）。
pub fn ask_timed_pending_hint(timeout_seconds: Option<i64>) -> Option<String> {
    match timeout_seconds {
        Some(secs) if secs >= 0 => Some(format!("待答（{secs}s 超时后保留可随时作答）")),
        _ => None,
    }
}

/// P1：专用方案审阅决策面板（`intent: plan_review`）。
///
/// 在任意终端宽高下优先保证操作行/输入框与退出出口可见（预算紧张时先压缩空行与正文行数），
/// 并向 `ask.plan_max_scroll` 回写当前视口最大滚动偏移，保证上下滚动不卡死。
fn render_plan_review_inline(
    f: &mut Frame<'_>,
    area: Rect,
    state: &TuiState,
    ask: &AskUserState,
    review: &PlanReviewIntent,
) {
    fill(f, area, theme::CANVAS);
    let width = usize::from(area.width);
    let budget = usize::from(area.height);
    let compact_width = width < 48;
    let indent = if compact_width {
        " ".to_string()
    } else {
        " ".repeat(RAIL)
    };
    let content_width = width.saturating_sub(indent.len() + ASK_RIGHT_GUTTER).max(4);
    let wrapped = wrap_plan_markdown_lines(&review.plan, content_width);
    let total_lines = wrapped.len();

    let mut head: Vec<Line<'static>> = Vec::new();
    if budget >= 7 {
        head.push(hairline(width));
        head.push(blank());
    }

    let mut tail: Vec<Line<'static>> = Vec::new();
    if budget >= 6 {
        tail.push(blank());
    }
    if ask.is_custom_input_active {
        // 占位用最弱前景色（明确「这不是已输入内容」）；光标恒占 1 列（亮帧 `▏` / 暗帧空格），
        // 折行行数不随呼吸变化 —— 旧实现增删字符会让输入行每 450ms 抖一次。
        let caret = if state.spinner_tick.is_multiple_of(2) {
            CARET
        } else {
            " "
        };
        let typing = !ask.custom_input.is_empty();
        let text = if typing {
            ask.custom_input.as_str()
        } else {
            "输入修改意见后回车提交"
        };
        let text_style = if typing {
            Style::default().fg(theme::INK)
        } else {
            Style::default().fg(theme::GHOST)
        };
        let mut spans = vec![
            Span::raw(indent.clone()),
            Span::styled("修改意见› ", Style::default().fg(theme::MUTED)),
            Span::styled(text.to_string(), text_style),
        ];
        spans.push(Span::styled(caret, Style::default().fg(theme::ACCENT)));
        for seg in wrap_line(&Line::from(spans), content_width + indent.len()) {
            tail.push(seg);
        }
    } else if compact_width {
        tail.push(Line::from(vec![
            Span::raw(indent.clone()),
            Span::styled(
                "[A]批",
                Style::default()
                    .fg(theme::ACCENT)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" "),
            Span::styled(
                "[R]改",
                Style::default()
                    .fg(theme::WARN)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" "),
            Span::styled("[Esc]退", muted()),
        ]));
    } else {
        tail.push(Line::from(vec![
            Span::raw(indent.clone()),
            Span::styled(
                format!("[A] {}", review.approve_label),
                Style::default()
                    .fg(theme::ACCENT)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled("   ", faint()),
            Span::styled(
                format!("[R] 要求修改（{}）", review.keep_planning_label),
                Style::default()
                    .fg(theme::WARN)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled("   ", faint()),
            Span::styled("[Esc] 暂不审批·自由对话", muted()),
        ]));
    }
    if budget >= 4 {
        let hint = if compact_width {
            "↑↓滚 · A批 · R改 · Esc退"
        } else {
            ask_key_hint(ask)
        };
        tail.push(Line::from(vec![
            Span::raw(indent.clone()),
            Span::styled(hint, faint()),
        ]));
    }
    if budget >= 8 {
        tail.push(blank());
    }

    let header_rows = head.len() + 1;
    let available_body = budget.saturating_sub(header_rows + tail.len());
    let max_scroll = total_lines.saturating_sub(available_body.max(1));
    ask.set_plan_max_scroll(max_scroll);
    let scroll = ask.plan_scroll.min(max_scroll);
    let end_line = if available_body == 0 {
        scroll
    } else {
        (scroll + available_body).min(total_lines)
    };

    let pulse = ask_pulse_glyph(state.spinner_tick);
    let mut title_spans = vec![
        Span::raw(indent.clone()),
        Span::styled(
            pulse,
            Style::default()
                .fg(theme::WARN)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(
            "方案审阅",
            Style::default()
                .fg(theme::WARN)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(
            format!("{}-{}/{}", scroll + 1, end_line.max(1), total_lines),
            faint(),
        ),
    ];
    if !compact_width && total_lines > available_body && available_body > 0 {
        title_spans.push(Span::styled(" (可滚动)", faint()));
    }
    head.push(Line::from(title_spans));

    let mut lines = head;
    for raw in wrapped.into_iter().skip(scroll).take(available_body) {
        let style = if raw.trim_start().starts_with('#') {
            Style::default()
                .fg(theme::INK)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme::INK_SOFT)
        };
        lines.push(Line::from(vec![
            Span::raw(indent.clone()),
            Span::styled(raw, style),
        ]));
    }
    lines.append(&mut tail);
    if lines.len() > budget {
        let drop = lines.len() - budget;
        lines.drain(0..drop);
    }

    f.render_widget(
        Paragraph::new(lines).style(Style::default().bg(theme::CANVAS)),
        area,
    );
}

// ── 输入路由：Ask 面板的自由输入与 Composer 的粘贴归属 ────────────────────────
//
// 为什么挂在 `ask_panel` 而不是 `state.rs`：判据、渲染与键位处理是同一件事的三面
// （`ask.is_custom_input_active` 决定字符键去哪、也决定粘贴去哪），放在一处才不会分叉；
// 另外 `state.rs` 已贴 3000 行规模门。

impl TuiState {
    /// Ask 面板的自由输入当前是否正在接收键入（含「方案审阅」的修改意见输入）。
    ///
    /// 与键位处理同一判据：`ask.is_custom_input_active` 为真时字符键写进
    /// `ask.custom_input`，粘贴必须走同一条路。
    pub fn ask_custom_input_focused(&self) -> bool {
        self.mode == InteractionMode::AskUserQuestion
            && self
                .ask_user_state
                .as_ref()
                .is_some_and(|ask| ask.is_custom_input_active)
    }

    /// 契约 F-C 延伸：bracketed paste 落到**当前真正接收键入**的字段。
    ///
    /// 旧实现无条件写 `input_buffer`：Ask 面板自由输入聚焦时粘贴既没进输入框（用户看到
    /// 「字打进去了、粘贴却没出现」），文本还悄悄留在被面板遮挡的 Composer 里，下一次
    /// 提交可能把它当消息发出去。返回 `true` 表示本次粘贴已被 Ask 面板消费。
    ///
    /// 自定义输入是**单行**字段（键盘只有末尾追加与退格），故按 [`paste_to_single_line`]
    /// 折叠换行，与键入路径保持同一形状。
    pub fn insert_paste_routed(&mut self, text: &str) -> bool {
        if self.ask_custom_input_focused() {
            let single_line = paste_to_single_line(text);
            if let Some(ask) = self.ask_user_state.as_mut() {
                if !single_line.is_empty() {
                    ask.custom_input.push_str(&single_line);
                }
            }
            return true;
        }
        self.insert_paste(text);
        false
    }
}

#[cfg(test)]
mod timed_pending_hint_tests {
    use super::*;
    use crate::tui::protocol::{AskUserQuestion, AskUserState};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    #[test]
    fn render_ask_inline_displays_timed_pending_hint_only_when_non_negative() {
        assert_eq!(
            ask_timed_pending_hint(Some(120)).as_deref(),
            Some("待答（120s 超时后保留可随时作答）")
        );
        assert_eq!(ask_timed_pending_hint(Some(-1)), None);
        assert_eq!(ask_timed_pending_hint(None), None);

        let mut state = TuiState::default();
        let q = AskUserQuestion {
            id: "q1".to_string(),
            header: Some("确认".to_string()),
            question: "是否继续？".to_string(),
            options: vec![],
            multi_select: false,
            plan_review: None,
        };
        state.ask_user_state = Some(AskUserState::new("req-1".to_string(), vec![q]).with_timed_timeout(Some(120)));
        let backend = TestBackend::new(80, 12);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        terminal
            .draw(|f| render_ask_inline(f, Rect::new(0, 0, 80, 12), &state))
            .expect("draw ask inline");
        let rendered: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect();
        assert!(rendered.contains("120s"), "TUI 渲染应包含 timed 待答提示: {rendered}");
    }
}
