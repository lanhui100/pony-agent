//! 消息流排版、滚动条几何与选区纯文本提取（Wave B：从 `tui.rs` 外移）。

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use crate::tui::{
    ChatMessage, GLYPH_DONE, GLYPH_CHECK, GLYPH_FAIL, GLYPH_PAUSED, GLYPH_RUNNING, MessageRole, RAIL, RenderedLines,
    SystemMessageSeverity, TuiState, blank_rail, executing_tool_frame, faint, highlight_code_line,
    is_markdown_heading_line, muted, push_code_band_lang_header_with_meta,
    push_code_band_line_with_meta, push_code_band_padding_with_meta, push_markdown_line_with_meta,
    push_prefixed_with_meta, push_user_block_with_meta, severity_style, system_message_severity,
    table, theme, tool_line_spans,
};

#[expect(clippy::struct_excessive_bools, reason = "单条消息渲染上下文状态位组合")]
pub(crate) struct MessageRenderCtx {
    pub(crate) prev_role: Option<MessageRole>,
    pub(crate) prev_trailing_blanks: usize,
    pub(crate) is_last: bool,
    pub(crate) has_preceding_lines: bool,
    pub(crate) spinner_tick: usize,
    pub(crate) hide_process: bool,
    pub(crate) thinking_collapsed: bool,
    pub(crate) relaxed_spacing: bool,
}

/// 统计已渲染消息块末尾连续画布空白行数（排除带背景色的代码块/气泡内衬行），供跨消息间距去重使用。
pub(crate) fn trailing_blank_lines(lines: &[Line<'static>]) -> usize {
    lines
        .iter()
        .rev()
        .take_while(|line| {
            line.style.bg.is_none()
                && line
                    .spans
                    .iter()
                    .all(|span| span.style.bg.is_none() && span.content.trim().is_empty())
        })
        .count()
}

/// 把一条消息渲染成行（内部实现，带跨消息上下文）。
pub(crate) fn message_lines_with_ctx(
    message: &ChatMessage,
    width: usize,
    ctx: &MessageRenderCtx,
) -> Vec<Line<'static>> {
    message_lines_and_meta_with_ctx(message, width, ctx).lines
}

pub(crate) fn message_lines_and_meta_with_ctx(
    message: &ChatMessage,
    width: usize,
    ctx: &MessageRenderCtx,
) -> RenderedLines {
    let mut out = RenderedLines::new();
    let rail_blank = || blank_rail(Style::default());
    // 契约 C9：过程隐藏只作用于**渲染层**（`messages` 与持久化历史保持完整），
    // 因此这里直接返回空块：布局缓存仍与消息一一对齐，窗口切片/选区映射不受影响。
    if should_hide_message(&message.role, ctx.hide_process) {
        return out;
    }
    let prev_is_tool = matches!(
        ctx.prev_role,
        Some(MessageRole::ToolCall | MessageRole::ToolResult)
    );
    match message.role {
        MessageRole::User => {
            if ctx.has_preceding_lines {
                out.push_blank_line();
            }
            push_user_block_with_meta(&mut out, &message.content, width);
            out.push_blank_line();
        }
        MessageRole::Assistant => {
            render_assistant_message(&mut out, message, width, ctx);
        }
        MessageRole::ToolCall | MessageRole::ToolResult => {
            if !prev_is_tool && !matches!(ctx.prev_role, Some(MessageRole::Assistant)) {
                out.push_gap(2);
            }
            let is_call = message.role == MessageRole::ToolCall;
            let running = is_call && ctx.is_last;
            let is_error = message.content.contains("失败")
                || message.content.contains("Error")
                || message.content.contains("error");
            let (glyph, glyph_style) = if is_call {
                if running {
                    (
                        executing_tool_frame(ctx.spinner_tick).to_string(),
                        Style::default().fg(theme::ACCENT),
                    )
                } else {
                    (GLYPH_RUNNING.to_string(), faint())
                }
            } else if is_error {
                (GLYPH_FAIL.to_string(), Style::default().fg(theme::DANGER))
            } else {
                // 完成勾选恒灰（`theme::CHECK`）：过程态不抢正文的视觉权重。
                (GLYPH_DONE.to_string(), Style::default().fg(theme::CHECK))
            };
            let head_style = if is_error {
                Style::default().fg(theme::DANGER)
            } else if is_call {
                muted()
            } else {
                faint()
            };
            let (prefix, body) =
                tool_line_spans(&glyph, glyph_style, head_style, &message.content);
            let cont_rail = if prev_is_tool {
                vec![Span::styled("│ ", Style::default().fg(theme::HAIRLINE))]
            } else {
                rail_blank()
            };
            push_prefixed_with_meta(
                &mut out,
                &prefix,
                &cont_rail,
                &Line::from(body),
                width.saturating_sub(RAIL),
            );
        }
        MessageRole::Thinking => {
            if ctx.thinking_collapsed {
                if ctx.prev_role.is_some()
                    && !matches!(
                        ctx.prev_role,
                        Some(MessageRole::Thinking | MessageRole::User)
                    )
                {
                    out.push_blank_line();
                }
                let label = thinking_fold_label(&message.content);
                let body = label.strip_prefix("✻ ").unwrap_or(&label).to_string();
                let head_span = [Span::styled("✻ ", Style::default().fg(theme::ACCENT_DIM))];
                let rail = rail_blank();
                push_prefixed_with_meta(
                    &mut out,
                    &head_span,
                    &rail,
                    &Line::from(Span::styled(body, faint())),
                    width.saturating_sub(RAIL),
                );
                out.push_blank_line();
                return out;
            }
            if ctx.prev_role.is_some()
                && !matches!(
                    ctx.prev_role,
                    Some(MessageRole::Thinking | MessageRole::User)
                )
            {
                out.push_blank_line();
            }
            let head = vec![Span::styled("✻ ", Style::default().fg(theme::ACCENT_DIM))];
            let body_style = Style::default()
                .fg(theme::FAINT)
                .add_modifier(Modifier::ITALIC);
            let body_w = width.saturating_sub(RAIL);
            for (i, raw) in message.content.lines().enumerate() {
                let (first, cont) = if i == 0 {
                    (head.clone(), rail_blank())
                } else {
                    (rail_blank(), rail_blank())
                };
                push_prefixed_with_meta(
                    &mut out,
                    &first,
                    &cont,
                    &Line::from(Span::styled(raw.to_string(), body_style)),
                    body_w,
                );
            }
            if message.content.is_empty() {
                let rail = rail_blank();
                push_prefixed_with_meta(&mut out, &head, &rail, &Line::from(""), body_w);
            }
            out.push_blank_line();
        }
        MessageRole::System => {
            let (glyph, glyph_style, text_style, body_text) =
                split_leading_system_status_glyph(&message.content).unwrap_or_else(|| {
                    let severity = system_message_severity(&message.content);
                    let ts = severity_style(severity, muted());
                    let (g, gs) = match severity {
                        SystemMessageSeverity::Error => (GLYPH_FAIL, ts),
                        SystemMessageSeverity::Warning => ("!", ts),
                        SystemMessageSeverity::Info => ("·", faint()),
                    };
                    (g, gs, ts, message.content.as_str())
                });
            if ctx.has_preceding_lines && !prev_is_tool && ctx.prev_trailing_blanks == 0 {
                out.push_blank_line();
            }
            let prefix = vec![Span::styled(format!("{glyph} "), glyph_style)];
            for (i, raw) in body_text.lines().enumerate() {
                let (first, cont) = if i == 0 {
                    (prefix.clone(), rail_blank())
                } else {
                    (rail_blank(), rail_blank())
                };
                push_prefixed_with_meta(
                    &mut out,
                    &first,
                    &cont,
                    &Line::from(Span::styled(raw.to_string(), text_style)),
                    width.saturating_sub(RAIL),
                );
            }
            if body_text.is_empty() {
                let rail = rail_blank();
                push_prefixed_with_meta(
                    &mut out,
                    &prefix,
                    &rail,
                    &Line::from(""),
                    width.saturating_sub(RAIL),
                );
            }
        }
    }
    out
}


/// 系统消息正文已自带行首状态图标（如子智能体/队友结算条目）时，直接提取该图标作为轨道前缀
/// 并以图标语义权威决定正文颜色（避免全文关键词猜测把「排查失败原因」的完成条目误染红、或把超时条目降成灰）；
/// 兼容旧格式 `"⏳ "` 并归一化为单宽纯文本 `GLYPH_PAUSED`（`‖`），保证严格契合 2 列轨道对齐。
fn split_leading_system_status_glyph(content: &str) -> Option<(&'static str, Style, Style, &str)> {
    if let Some(rest) = content
        .strip_prefix("✓\u{fe0e} ")
        .or_else(|| content.strip_prefix("✓ "))
    {
        return Some((GLYPH_CHECK, Style::default().fg(theme::CHECK), muted(), rest));
    }
    // 三种历史叉号一律归一化为 [`GLYPH_FAIL`]（`✘`）：`✕`(U+2715) 是旧阻塞/终止前缀、
    // `✗`(U+2717) 是旧禁用位前缀，存量会话日志里都还带着它们，渲染侧必须照收不误。
    if let Some(rest) = content
        .strip_prefix("✕ ")
        .or_else(|| content.strip_prefix("✗ "))
        .or_else(|| content.strip_prefix("✘ "))
    {
        let danger = Style::default().fg(theme::DANGER);
        return Some((GLYPH_FAIL, danger, danger, rest));
    }
    if let Some(rest) = content
        .strip_prefix("‖ ")
        .or_else(|| content.strip_prefix("⏳ "))
    {
        let warn = Style::default().fg(theme::WARN);
        return Some((GLYPH_PAUSED, warn, warn, rest));
    }
    if let Some(rest) = content.strip_prefix("○ ") {
        return Some(("○", faint(), muted(), rest));
    }
    None
}

fn render_assistant_message(
    out: &mut RenderedLines,
    message: &ChatMessage,
    width: usize,
    ctx: &MessageRenderCtx,
) {
    if message.content.trim().is_empty() {
        return;
    }
    let rail_blank = || blank_rail(Style::default());
    if ctx.hide_process
        && matches!(ctx.prev_role, Some(MessageRole::Assistant | MessageRole::System))
    {
        // Ctrl+O 隐藏中间过程（Thinking / ToolCall / ToolResult）后，
        // 同一 turn 内连续可见的 Agent 正文块（含中间穿插 System 提示）之间保留阅读呼吸：
        // 紧凑态 1 行空白、宽松态 2 行空白，并扣除前块尾部已有画布空行避免叠空行。
        let target_gap = if ctx.relaxed_spacing { 2 } else { 1 };
        for _ in ctx.prev_trailing_blanks..target_gap {
            out.push_blank_line();
        }
    } else if matches!(ctx.prev_role, Some(MessageRole::System)) && ctx.prev_trailing_blanks == 0 {
        out.push_blank_line();
    }
    let body_w = width.saturating_sub(RAIL);
    let mut in_code = false;
    let mut emitted_body = false;
    let src: Vec<&str> = message.content.lines().collect();
    let mut idx = 0usize;
    while idx < src.len() {
        let raw = src[idx];
        idx += 1;
        let trimmed = raw.trim_start();
        if trimmed.starts_with("```") {
            in_code = !in_code;
            if in_code {
                out.push_blank_dedup();
                push_code_band_padding_with_meta(out, width);

                let lang = trimmed.trim_start_matches('`').trim();
                if !lang.is_empty() {
                    push_code_band_lang_header_with_meta(out, lang, width);
                }
            } else {
                push_code_band_padding_with_meta(out, width);
                out.push_blank_line();
            }
            emitted_body = true;
            continue;
        }
        if in_code {
            push_code_band_line_with_meta(out, &Line::from(highlight_code_line(raw)), width);
            emitted_body = true;
            continue;
        }
        if trimmed.is_empty() {
            // 尚未输出本条消息正文前忽略前导空行，避免在宽松态下与跨消息间距叠加成 3 行空白。
            if !emitted_body {
                continue;
            }
            if ctx.relaxed_spacing {
                out.push_gap(2);
            } else {
                out.push_blank_dedup();
            }
            continue;
        }
        if let Some((table_lines, used)) = table::render_markdown_table(&src[idx - 1..], body_w) {
            out.push_blank_dedup();
            for line in table_lines {
                let rail = rail_blank();
                push_prefixed_with_meta(out, &rail, &rail, &line, body_w);
            }
            out.push_blank_dedup();
            emitted_body = true;
            idx += used.saturating_sub(1);
            continue;
        }
        let heading_breath = ctx.relaxed_spacing && is_markdown_heading_line(raw);
        if heading_breath {
            out.push_blank_dedup();
        }
        push_markdown_line_with_meta(out, raw, width);
        emitted_body = true;
        if heading_breath && src.get(idx).is_some_and(|line| !line.trim().is_empty()) {
            out.push_blank_dedup();
        }
    }
}

/// 契约 P-12（修订11 步骤1）：单条消息 → 渲染行（纯函数，可单测）。
///
/// 与 `ui()` 的逐帧渲染共用**同一份**实现；差异仅在于没有跨消息上下文（无前序角色、
/// 不是最后一条、spinner 帧取 0），因此同一消息在会话中首次出现与单独渲染的行内容一致。
pub fn message_lines_for(message: &ChatMessage, width: usize) -> Vec<Line<'static>> {
    // 既有公开入口保持旧行为（过程可见 + 思考展开），供虚拟化测试做参考路径。
    message_lines_for_with_flags(message, width, false, false)
}

/// 契约 C4/C9：带可见性开关的渲染入口（测试与渲染缓存共用同一实现）。
#[expect(clippy::fn_params_excessive_bools, reason = "公共消息渲染入口保持布尔参数契约")]
pub fn message_lines_for_with_flags(
    message: &ChatMessage,
    width: usize,
    hide_process: bool,
    thinking_collapsed: bool,
) -> Vec<Line<'static>> {
    message_lines_with_ctx(
        message,
        width,
        &MessageRenderCtx {
            prev_role: None,
            prev_trailing_blanks: 0,
            is_last: false,
            has_preceding_lines: false,
            spinner_tick: 0,
            hide_process,
            thinking_collapsed,
            // 纯函数入口保持紧凑基线（宽松行距由 `/settings` 显式开启，见 `TuiPreferences`）。
            relaxed_spacing: false,
        },
    )
}

/// 契约 C9：过程隐藏的唯一判据（纯函数）。
#[expect(clippy::fn_params_excessive_bools, reason = "公共过滤函数保持布尔参数契约")]
pub fn should_hide_message(role: &MessageRole, hide_process: bool) -> bool {
    hide_process
        && matches!(
            role,
            MessageRole::Thinking | MessageRole::ToolCall | MessageRole::ToolResult
        )
}

/// 契约 C4：折叠态摘要文案（含 `✻ ` 前缀字形；渲染层拆出 `${RAIL}` 缩进与样式）。
pub fn thinking_fold_label(content: &str) -> String {
    format!("✻ 思考 · {} 行 · 已折叠", content.lines().count())
}

/// 契约 C1：滚动条几何（相对消息视口行号）。`None` ⇒ 内容未溢出，不绘制滚动条。
///
/// 口径：滑块长度按可见比例取整且至少 1 行；起点按 `offset / max_offset` 线性映射到
/// 剩余轨道（`visible - thumb_len`），末帧恰好落底（不出现「永远差一行」）。
pub fn scrollbar_thumb(total: usize, visible: usize, offset: usize) -> Option<(u16, u16)> {
    if visible == 0 || total <= visible {
        return None;
    }
    let thumb_len = ((visible * visible + total / 2) / total).clamp(1, visible);
    let track = visible - thumb_len;
    let denom = total - visible;
    let start = if denom == 0 {
        0
    } else {
        ((offset.min(denom) * track + denom / 2) / denom).min(track)
    };
    Some((
        u16::try_from(start).unwrap_or(u16::MAX),
        u16::try_from(thumb_len).unwrap_or(u16::MAX),
    ))
}

/// 契约 C1 的反解（拖拽滑块 / 点击轨道共用）：`(total, visible, row, grab)` ⇒ 目标滚动偏移。
///
/// - `row`：指针在轨道内的行号（`chat_rect.y` 起算，0 起）；**故意不截断**——
///   指针拖到轨道外（更下方）时仍需继续朝末端饱和，否则「抓住滑块中部往下拖」会差
///   `grab` 行贴不到底；
/// - `grab`：按下点相对滑块**顶部**的行偏移（保留它才是「拖起来跟手」，否则滑块会瞬跳）；
///   点轨道空白处时传 `thumb_len / 2`，语义即「让滑块中心吸附到指针」。
///
/// `None` ⇒ 内容未溢出（没有轨道），调用方不得改动偏移。
/// 反向映射与 `scrollbar_thumb` 同一取整口径：`start = round(offset * track / denom)`
/// 的逆运算 `offset = round(start * denom / track)`，因此拖动到两端的落点与绘制严格一致。
pub fn scrollbar_offset_for_row(total: usize, visible: usize, row: u16, grab: u16) -> Option<u32> {
    let (_, thumb_len) = scrollbar_thumb(total, visible, 0)?;
    let track = visible.saturating_sub(usize::from(thumb_len));
    let denom = total - visible;
    if track == 0 {
        return Some(0);
    }
    let start = (usize::from(row)).saturating_sub(usize::from(grab)).min(track);
    let offset = (start * denom + track / 2) / track;
    Some(u32::try_from(offset.min(denom)).unwrap_or(u32::MAX))
}

/// 滚动条命中：`Some((row, grab))` ⇒ 指针落在**当前帧已绘制**的滚动条列内。
///
/// 命中判定只认 `last_scrollbar_rect`（渲染回写的真实列几何）与 `max_scroll_offset`：
/// 没有轨道时恒 `None`，正文列永不吞鼠标事件。
/// `grab` 语义：指针在滑块内 ⇒ 指针相对滑块顶部的行偏移；落在轨道空白 ⇒ 滑块中心
/// （`thumb_len / 2`），配合 `scrollbar_offset_for_row` 即「点哪跳哪」。
pub fn scrollbar_hit(state: &TuiState, x: u16, y: u16) -> Option<(u16, u16)> {
    let rect = state.last_scrollbar_rect?;
    if rect.width == 0 || rect.height == 0 {
        return None;
    }
    if x < rect.x || x >= rect.x.saturating_add(rect.width) {
        return None;
    }
    if y < rect.y || y >= rect.y.saturating_add(rect.height) {
        return None;
    }
    let visible = usize::from(rect.height);
    let total = usize::try_from(state.max_scroll_offset).unwrap_or(0) + visible;
    let (thumb_start, thumb_len) =
        scrollbar_thumb(total, visible, usize::try_from(state.effective_scroll_offset).unwrap_or(0))?;
    let row = y - rect.y;
    let grab = if row >= thumb_start && row < thumb_start.saturating_add(thumb_len) {
        row - thumb_start
    } else {
        thumb_len / 2
    };
    Some((row, grab))
}

/// 把指针行号折算成滚动偏移并落到状态（滑块拖拽与轨道点击的唯一写入口）。
///
/// 越界行号（拖到轨道之外）由 `scrollbar_offset_for_row` 饱和到首/末行；落到底部时
/// 恢复 `auto_scroll` 贴底跟随，非底部则解除跟随（与滚轮/方向键同一判据）。
pub fn apply_scrollbar_row(state: &mut TuiState, row: u16, grab: u16) {
    let Some(rect) = state.last_scrollbar_rect else {
        return;
    };
    let visible = usize::from(rect.height);
    let total = usize::try_from(state.max_scroll_offset).unwrap_or(0) + visible;
    let Some(offset) = scrollbar_offset_for_row(total, visible, row, grab) else {
        return;
    };
    state.scroll_offset = offset;
    state.auto_scroll = offset >= state.max_scroll_offset;
}

/// 鼠标事件投影到滚动条（Down / Drag / Up 三态的唯一实现，事件循环与测试共用）。
///
/// 返回 `true` ⇒ 本事件已被滚动条消费，调用方**不得**再走文本选区分支：两种鼠标手势互斥，
/// 同时活跃会出现「拖滚动条时半屏高亮」的错乱。几何只认本帧已绘制的
/// `last_scrollbar_rect`，所以没有轨道的模式（面板态 / 空态 / 不溢出）恒返回 `false`，
/// 正文点击与拖选行为完全不变。
pub fn scrollbar_mouse_event(
    state: &mut TuiState,
    kind: crossterm::event::MouseEventKind,
    x: u16,
    y: u16,
) -> bool {
    use crossterm::event::{MouseButton, MouseEventKind};
    match kind {
        MouseEventKind::Down(MouseButton::Left) => {
            let Some((row, grab)) = scrollbar_hit(state, x, y) else {
                return false;
            };
            state.scrollbar_drag = Some(grab);
            apply_scrollbar_row(state, row, grab);
            if state.mouse_selection.active || state.mouse_selection.anchor.is_some() {
                state.mouse_selection.clear();
            }
            true
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            let Some(grab) = state.scrollbar_drag else {
                return false;
            };
            let Some(rect) = state.last_scrollbar_rect else {
                // 轨道消失（面板打开 / 内容缩到不溢出）⇒ 结束会话，
                // 否则它会一直吞掉后续的正文拖选。
                state.scrollbar_drag = None;
                return false;
            };
            // 越出轨道由 `apply_scrollbar_row` 的行号饱和兜住：指针跑到窗口外仍能滚到首/末。
            apply_scrollbar_row(state, y.saturating_sub(rect.y), grab);
            true
        }
        MouseEventKind::Up(MouseButton::Left) => state.scrollbar_drag.take().is_some(),
        _ => false,
    }
}

/// 契约（修订11 步骤3）：从按消息分块的布局缓存里取出 `[start, end)` 行。
///
/// 复杂度是「跨块定位」而非「拼接全部行」：只 clone 落在窗口内的行。
pub(crate) fn collect_window_lines(
    blocks: &[Vec<Line<'static>>],
    start: usize,
    end: usize,
) -> Vec<Line<'static>> {
    let mut out: Vec<Line<'static>> = Vec::with_capacity(end.saturating_sub(start));
    if start >= end {
        return out;
    }
    let mut cursor = 0usize;
    for block in blocks {
        let block_start = cursor;
        let block_end = cursor + block.len();
        cursor = block_end;
        if block_end <= start {
            continue;
        }
        if block_start >= end {
            break;
        }
        let local_start = start.saturating_sub(block_start);
        let local_end = (end - block_start).min(block.len());
        out.extend(block[local_start..local_end].iter().cloned());
    }
    out
}



/// 正文绝对渲染行的纯文本（与 `rendered_lines_text` 同源，但按需只拼一行，
/// 避免为一次点击重建全量文本）。缓存未就绪时返回 `None`，调用方回退到原始列。
pub(crate) fn chat_line_plain_text(state: &TuiState, abs_line: usize) -> Option<String> {
    let mut offset = 0usize;
    for block in &state.render_cache.cache_lines {
        if abs_line < offset + block.len() {
            let line = block.get(abs_line - offset)?;
            return Some(
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>(),
            );
        }
        offset += block.len();
    }
    None
}


/// 契约 C2/C3：右侧滚动条。
///
/// 位置固定在**终端最右列**（不侵占正文列：内容列在超宽终端里居中，左右恒有 `GUTTER` 留白），
/// 纵向只覆盖消息区 `chat_rect`。内容未溢出（`max_scroll_offset == 0`）或空态时不绘制，
/// 该列保持画布背景 —— 与「无滚动条时视觉零变化」的诉求一致。
pub(crate) fn render_scrollbar(f: &mut Frame<'_>, chat_rect: Rect, state: &mut TuiState) {
    if state.messages.is_empty() || state.max_scroll_offset == 0 {
        return;
    }
    let visible = usize::from(chat_rect.height);
    let total = usize::try_from(state.max_scroll_offset).unwrap_or(0) + visible;
    let Some((thumb_start, thumb_len)) =
        scrollbar_thumb(total, visible, usize::try_from(state.effective_scroll_offset).unwrap_or(0))
    else {
        return;
    };
    let screen = f.area();
    let x = screen.x.saturating_add(screen.width).saturating_sub(1);
    // 回写命中几何（宽度恒 1：滚动条只占最右列）。鼠标拖拽/点击轨道据此判定，
    // 写在这一处是为了让「画了什么」与「能点到什么」永远同源，不做第二份几何推导。
    state.last_scrollbar_rect = Some(Rect {
        x,
        y: chat_rect.y,
        width: 1,
        height: chat_rect.height,
    });
    let thumb_start = usize::from(thumb_start);
    let thumb_end = thumb_start + usize::from(thumb_len);
    let buffer = f.buffer_mut();
    for row in 0..chat_rect.height {
        let y = chat_rect.y.saturating_add(row);
        if y >= screen.y.saturating_add(screen.height) || x >= screen.x.saturating_add(screen.width)
        {
            continue;
        }
        let cell = &mut buffer[(x, y)];
        if (usize::from(row)) >= thumb_start && (usize::from(row)) < thumb_end {
            cell.set_symbol("█").set_fg(theme::ACCENT_DIM);
        } else {
            cell.set_symbol("│").set_fg(theme::GHOST);
        }
    }
}
