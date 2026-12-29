//! Markdown 行渲染与代码带高亮（原 `tui.rs` 内联实现，机械外移）。

use super::{Span, Style, theme, Modifier, faint, ink_soft, Line, RAIL, blank_rail, pad_line_with_bg, wrap_line, RenderedLines, LineCopyMeta, line_display_width, LineBreakKind, push_prefixed_with_meta, str_width, truncate_width};

pub fn render_markdown_line(line: &str) -> Vec<Span<'static>> {
    let trimmed = line.trim_start();
    let hash_count = trimmed.chars().take_while(|&c| c == '#').count();
    if hash_count > 0 && trimmed[hash_count..].starts_with(' ') {
        // 标题不用符号噪音，只用字重与微小的色阶差异表达层级。
        let clean_text = trimmed[hash_count..].trim_start();
        let style = match hash_count {
            1 => Style::default()
                .fg(theme::INK)
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
            2 => Style::default().fg(theme::INK).add_modifier(Modifier::BOLD),
            3 => Style::default().fg(theme::INK_SOFT).add_modifier(Modifier::BOLD),
            _ => Style::default().fg(theme::MUTED).add_modifier(Modifier::BOLD),
        };
        return vec![Span::styled(clean_text.to_string(), style)];
    }

    // 引用块 `> text`：左侧次级陶土色细竖条 + 柔化斜体正文
    if let Some(rest) = trimmed.strip_prefix("> ").or_else(|| trimmed.strip_prefix('>')) {
        let mut spans = vec![Span::styled("▎ ", Style::default().fg(theme::ACCENT_DIM))];
        spans.extend(parse_inline_formatting_with_base(
            rest.trim_start(),
            Style::default()
                .fg(theme::MUTED)
                .add_modifier(Modifier::ITALIC),
        ));
        return spans;
    }

    if let Some(rest) = trimmed.strip_prefix("- ").or_else(|| trimmed.strip_prefix("* ")) {
        let mut spans = vec![Span::styled("  · ", faint())];
        spans.extend(parse_inline_formatting(rest));
        return spans;
    }

    // 数字有序列表例如 "1. ", "2. "
    if let Some(dot_idx) = trimmed.find(". ") {
        let num_part = &trimmed[..dot_idx];
        if !num_part.is_empty() && num_part.chars().all(|c| c.is_ascii_digit()) {
            let mut spans = vec![Span::styled(format!("  {num_part}. "), faint())];
            spans.extend(parse_inline_formatting(&trimmed[dot_idx + 2..]));
            return spans;
        }
    }

    // 分割线 --- 或 ***：一条安静的发丝线
    if trimmed == "---" || trimmed == "***" || trimmed == "___" {
        return vec![Span::styled(
            "─".repeat(48),
            Style::default().fg(theme::HAIRLINE),
        )];
    }

    // 代码块围栏 ```lang 只显示语言标签；裸围栏保持安静（不占视觉噪音）
    if trimmed.starts_with("```") {
        let lang = trimmed.trim_start_matches('`').trim();
        if lang.is_empty() {
            return vec![Span::raw("")];
        }
        return vec![Span::styled(lang.to_string(), faint())];
    }

    parse_inline_formatting(line)
}

pub(super) fn parse_inline_formatting(text: &str) -> Vec<Span<'static>> {
    parse_inline_formatting_with_base(text, ink_soft())
}

fn find_single_italic_marker(s: &str) -> Option<(usize, usize)> {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'*' {
            let prev_star = i > 0 && bytes[i - 1] == b'*';
            let next_star = i + 1 < bytes.len() && bytes[i + 1] == b'*';
            let next_space = i + 1 < bytes.len() && bytes[i + 1].is_ascii_whitespace();
            if !prev_star && !next_star && !next_space {
                // 查找闭合单 `*`
                let mut j = i + 1;
                while j < bytes.len() {
                    if bytes[j] == b'*' {
                        let p_star = bytes[j - 1] == b'*';
                        let n_star = j + 1 < bytes.len() && bytes[j + 1] == b'*';
                        let p_space = bytes[j - 1].is_ascii_whitespace();
                        if !p_star && !n_star && !p_space && j > i + 1 {
                            return Some((i, j));
                        }
                    }
                    j += 1;
                }
            }
        }
        i += 1;
    }
    None
}

fn find_markdown_link(s: &str) -> Option<(usize, usize, usize)> {
    let open = s.find('[')?;
    let close_bracket = s[open + 1..].find("](")? + open + 1;
    let close_paren = s[close_bracket + 2..].find(')')? + close_bracket + 2;
    if close_bracket > open + 1 && close_paren > close_bracket + 2 {
        Some((open, close_bracket, close_paren))
    } else {
        None
    }
}

#[derive(Clone, Copy)]
enum InlineTokenKind {
    Bold,
    Code,
    Strike,
    Italic(usize),
    Link(usize, usize),
}

pub(super) fn parse_inline_formatting_with_base(text: &str, base: Style) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut rest = text;
    let plain = |s: &str| Span::styled(s.to_string(), base);

    while !rest.is_empty() {
        let mut earliest: Option<(usize, InlineTokenKind)> = None;
        let mut consider = |pos: usize, kind: InlineTokenKind| {
            if earliest.is_none_or(|(best, _)| pos < best) {
                earliest = Some((pos, kind));
            }
        };

        if let Some(b) = rest.find("**") {
            if rest[b + 2..].find("**").is_some_and(|off| off > 0) {
                consider(b, InlineTokenKind::Bold);
            }
        }
        if let Some(c) = rest.find('`') {
            if rest[c + 1..].find('`').is_some_and(|off| off > 0) {
                consider(c, InlineTokenKind::Code);
            }
        }
        if let Some(st) = rest.find("~~") {
            if rest[st + 2..].find("~~").is_some_and(|off| off > 0) {
                consider(st, InlineTokenKind::Strike);
            }
        }
        if let Some((it_start, it_end)) = find_single_italic_marker(rest) {
            consider(it_start, InlineTokenKind::Italic(it_end));
        }
        if let Some((l_open, l_mid, l_close)) = find_markdown_link(rest) {
            consider(l_open, InlineTokenKind::Link(l_mid, l_close));
        }

        let Some((pos, kind)) = earliest else {
            spans.push(plain(rest));
            break;
        };
        if pos > 0 {
            spans.push(plain(&rest[..pos]));
        }
        match kind {
            InlineTokenKind::Bold => {
                if let Some(off) = rest[pos + 2..].find("**") {
                    spans.push(Span::styled(
                        rest[pos + 2..pos + 2 + off].to_string(),
                        Style::default()
                            .fg(theme::EMPHASIS)
                            .add_modifier(Modifier::BOLD),
                    ));
                    rest = &rest[pos + 2 + off + 2..];
                    continue;
                }
            }
            InlineTokenKind::Code => {
                if let Some(off) = rest[pos + 1..].find('`') {
                    spans.push(Span::styled(
                        rest[pos + 1..pos + 1 + off].to_string(),
                        Style::default().fg(theme::VSCODE_STRING).bg(theme::CODE_FILL),
                    ));
                    rest = &rest[pos + 1 + off + 1..];
                    continue;
                }
            }
            InlineTokenKind::Strike => {
                if let Some(off) = rest[pos + 2..].find("~~") {
                    spans.push(Span::styled(
                        rest[pos + 2..pos + 2 + off].to_string(),
                        Style::default()
                            .fg(theme::FAINT)
                            .add_modifier(Modifier::CROSSED_OUT),
                    ));
                    rest = &rest[pos + 2 + off + 2..];
                    continue;
                }
            }
            InlineTokenKind::Italic(end) => {
                spans.push(Span::styled(
                    rest[pos + 1..end].to_string(),
                    base.add_modifier(Modifier::ITALIC),
                ));
                rest = &rest[end + 1..];
                continue;
            }
            InlineTokenKind::Link(mid, close) => {
                let label = &rest[pos + 1..mid];
                let url = &rest[mid + 2..close];
                spans.push(Span::styled(
                    label.to_string(),
                    Style::default()
                        .fg(theme::ACCENT)
                        .add_modifier(Modifier::UNDERLINED),
                ));
                spans.push(Span::styled(
                    format!(" ({url})"),
                    Style::default().fg(theme::FAINT),
                ));
                rest = &rest[close + 1..];
                continue;
            }
        }
        spans.push(plain(rest));
        break;
    }
    spans
}

/// 代码块色带的右端内缩量：色块不贴内容列右缘，留出呼吸。
pub const CODE_BAND_INSET: usize = 2;

/// 色带内部左右内边距：代码文字与色块边缘之间留 3 列内边距，提升视觉质感。
pub const CODE_BAND_PAD: usize = 3;

/// VS Code 风格的高亮代码行着色器（无重依赖的极速词法识别）
pub fn highlight_code_line(raw: &str) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let trimmed = raw.trim_start();
    let leading_spaces = raw.len() - trimmed.len();
    if leading_spaces > 0 {
        spans.push(Span::raw(" ".repeat(leading_spaces)));
    }

    // 单行注释
    if trimmed.starts_with("//") || trimmed.starts_with('#') {
        spans.push(Span::styled(
            trimmed.to_string(),
            Style::default().fg(theme::VSCODE_COMMENT).add_modifier(Modifier::ITALIC),
        ));
        return spans;
    }

    // 属性宏例如 #[derive(...)]
    if trimmed.starts_with("#[") || trimmed.starts_with('@') {
        spans.push(Span::styled(
            trimmed.to_string(),
            Style::default().fg(theme::VSCODE_ATTR),
        ));
        return spans;
    }

    let mut rest = trimmed;
    while !rest.is_empty() {
        // 查找字符串 "..." 或 '...'
        if let Some(quote_idx) = rest.find('"') {
            if let Some(next_quote) = rest[quote_idx + 1..].find('"') {
                let before = &rest[..quote_idx];
                if !before.is_empty() {
                    spans.extend(tokenize_code_segment(before));
                }
                let str_content = &rest[quote_idx..=quote_idx + 1 + next_quote];
                spans.push(Span::styled(
                    str_content.to_string(),
                    Style::default().fg(theme::VSCODE_STRING),
                ));
                rest = &rest[quote_idx + 2 + next_quote..];
                continue;
            }
        }
        spans.extend(tokenize_code_segment(rest));
        break;
    }
    spans
}

pub fn tokenize_code_segment(segment: &str) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut word = String::new();

    let flush_word = |spans: &mut Vec<Span<'static>>, w: &mut String| {
        if w.is_empty() {
            return;
        }
        let token = w.clone();
        w.clear();

        // 关键字
        let is_keyword = matches!(
            token.as_str(),
            "fn" | "let" | "mut" | "pub" | "struct" | "enum" | "impl" | "use" | "mod"
                | "const" | "static" | "type" | "trait" | "async" | "await" | "return"
                | "if" | "else" | "match" | "for" | "in" | "while" | "loop" | "break"
                | "continue" | "def" | "class" | "import" | "from" | "as" | "function"
                | "var" | "val" | "export" | "default"
        );
        if is_keyword {
            spans.push(Span::styled(
                token,
                Style::default().fg(theme::VSCODE_KEYWORD).add_modifier(Modifier::BOLD),
            ));
            return;
        }

        // 控流特殊词
        if matches!(token.as_str(), "mut" | "ref") {
            spans.push(Span::styled(
                token,
                Style::default().fg(theme::VSCODE_CONTROL),
            ));
            return;
        }

        // 布尔与空值
        if matches!(token.as_str(), "true" | "false" | "None" | "Some" | "Ok" | "Err" | "null" | "nil" | "self" | "Self") {
            spans.push(Span::styled(
                token,
                Style::default().fg(theme::VSCODE_VARIABLE).add_modifier(Modifier::ITALIC),
            ));
            return;
        }

        // 类型 (首字母大写)
        if token.chars().next().is_some_and(char::is_uppercase) {
            spans.push(Span::styled(
                token,
                Style::default().fg(theme::VSCODE_TYPE),
            ));
            return;
        }

        // 数字
        if token.chars().all(|c| c.is_ascii_digit() || c == '.' || c == '_') {
            spans.push(Span::styled(
                token,
                Style::default().fg(theme::VSCODE_NUMBER),
            ));
            return;
        }

        // 常规函数名 / 标识符：如果后面紧跟着括号，或者作为常用命名
        spans.push(Span::styled(token, Style::default().fg(theme::VSCODE_VARIABLE)));
    };

    for c in segment.chars() {
        if c.is_alphanumeric() || c == '_' {
            word.push(c);
        } else {
            flush_word(&mut spans, &mut word);
            let symbol_style = match c {
                '(' | ')' | '{' | '}' | '[' | ']' => Style::default().fg(theme::VSCODE_ATTR),
                ':' | ';' | ',' | '.' => Style::default().fg(theme::FAINT),
                '=' | '+' | '-' | '*' | '/' | '%' | '&' | '|' | '!' | '<' | '>' | '^' => {
                    Style::default().fg(theme::VSCODE_CONTROL)
                }
                _ => Style::default().fg(theme::INK_SOFT),
            };
            spans.push(Span::styled(c.to_string(), symbol_style));
        }
    }
    flush_word(&mut spans, &mut word);
    spans
}

/// 向代码块色带追加一行整行背景留白，形成顶部或底部的代码块内边距（内边距仍带有 CODE_FILL 底色）。
pub fn push_code_band_padding(lines: &mut Vec<Line<'static>>, width: usize) {
    let band_w = width
        .saturating_sub(RAIL + CODE_BAND_INSET)
        .max(CODE_BAND_PAD * 2 + 1);
    let mut spans = blank_rail(Style::default());
    spans.push(Span::styled(" ", Style::default().bg(theme::CODE_FILL)));
    lines.push(pad_line_with_bg(
        Line::from(spans),
        RAIL + band_w,
        theme::CODE_FILL,
    ));
}

/// 代码块材质：语言标签行与代码行共用同一条 `CODE_FILL` 陶土暗底色带，无竖线、无边框。
/// 色带从轨道后起排，右端内缩 `CODE_BAND_INSET` 列；超出宽度的代码按显示宽度折行，
/// 内部增加 CODE_BAND_PAD 列内边距，提升呼吸感与专业代码编辑器质感。
#[expect(clippy::needless_pass_by_value, reason = "保持既有参数值传递签名以维持跨模块与调用点兼容")]
pub fn push_code_band_line(lines: &mut Vec<Line<'static>>, body: Line<'static>, width: usize) {
    let band_w = width
        .saturating_sub(RAIL + CODE_BAND_INSET)
        .max(CODE_BAND_PAD * 2 + 1);
    let body_w = band_w.saturating_sub(CODE_BAND_PAD * 2).max(1);
    let bg = Style::default().bg(theme::CODE_FILL);
    for wrapped in wrap_line(&body, body_w) {
        let mut spans = blank_rail(Style::default());
        spans.push(Span::styled(" ".repeat(CODE_BAND_PAD), bg));
        spans.extend(
            wrapped
                .spans
                .into_iter()
                .map(|span| Span::styled(span.content, span.style.bg(theme::CODE_FILL))),
        );
        lines.push(pad_line_with_bg(
            Line::from(spans),
            RAIL + band_w,
            theme::CODE_FILL,
        ));
    }
}

/// 带复制元数据的代码块上下留白行：标记为非复制装饰行，跨行复制不带出多余空行。
pub(crate) fn push_code_band_padding_with_meta(out: &mut RenderedLines, width: usize) {
    let mut tmp = Vec::new();
    push_code_band_padding(&mut tmp, width);
    for line in tmp {
        out.push(line, LineCopyMeta::decorative());
    }
}

/// 带复制元数据的代码块正文行：跳过 `RAIL + CODE_BAND_PAD` 左侧内边距与右侧底色填充，软折行无缝拼接。
pub(crate) fn push_code_band_line_with_meta(
    out: &mut RenderedLines,
    body: &Line<'static>,
    width: usize,
) {
    let band_w = width
        .saturating_sub(RAIL + CODE_BAND_INSET)
        .max(CODE_BAND_PAD * 2 + 1);
    let body_w = band_w.saturating_sub(CODE_BAND_PAD * 2).max(1);
    let bg = Style::default().bg(theme::CODE_FILL);
    let start_col = RAIL + CODE_BAND_PAD;
    for (i, wrapped) in wrap_line(body, body_w).into_iter().enumerate() {
        let text_w = line_display_width(&wrapped);
        let mut spans = blank_rail(Style::default());
        spans.push(Span::styled(" ".repeat(CODE_BAND_PAD), bg));
        spans.extend(
            wrapped
                .spans
                .into_iter()
                .map(|span| Span::styled(span.content, span.style.bg(theme::CODE_FILL))),
        );
        let break_kind = if i == 0 {
            LineBreakKind::HardBreak
        } else {
            LineBreakKind::SoftWrap
        };
        out.push(
            pad_line_with_bg(Line::from(spans), RAIL + band_w, theme::CODE_FILL),
            LineCopyMeta::content(start_col, start_col + text_w, break_kind),
        );
    }
}



/// 现代 Markdown 行渲染（支持悬挂缩进列表、引用块竖条与无损跨行复制元数据）。
pub(crate) fn push_markdown_line_with_meta(out: &mut RenderedLines, raw: &str, width: usize) {
    let body_w = width.saturating_sub(RAIL).max(1);
    let trimmed = raw.trim_start();
    let leading_spaces = raw.len().saturating_sub(trimmed.len()).min(8);
    let indent_str = " ".repeat(leading_spaces);

    // 1. 引用块 `> text`：每行前置次级陶土色竖条 `▎ `，但复制元数据跳过装饰竖条
    if let Some(rest) = trimmed.strip_prefix("> ").or_else(|| trimmed.strip_prefix('>')) {
        let prefix = vec![
            Span::raw(" ".repeat(RAIL)),
            Span::styled("▎ ", Style::default().fg(theme::ACCENT_DIM)),
        ];
        let quote_body = Line::from(parse_inline_formatting_with_base(
            rest.trim_start(),
            Style::default()
                .fg(theme::MUTED)
                .add_modifier(Modifier::ITALIC),
        ));
        let quote_w = body_w.saturating_sub(2).max(1);
        let skip_col = RAIL + 2;
        for (i, wrapped) in wrap_line(&quote_body, quote_w).into_iter().enumerate() {
            let text_w = line_display_width(&wrapped);
            let mut spans = prefix.clone();
            spans.extend(wrapped.spans);
            let break_kind = if i == 0 {
                LineBreakKind::HardBreak
            } else {
                LineBreakKind::SoftWrap
            };
            out.push(
                Line::from(spans),
                LineCopyMeta::content(skip_col, skip_col + text_w, break_kind),
            );
        }
        return;
    }

    // 2. 无序列表（支持嵌套缩进 + 悬挂缩进续行对齐）
    if let Some(rest) = trimmed.strip_prefix("- ").or_else(|| trimmed.strip_prefix("* ")) {
        let first = vec![
            Span::raw(" ".repeat(RAIL)),
            Span::styled(format!("{indent_str}  · "), faint()),
        ];
        let cont_w = RAIL + leading_spaces + 4;
        let cont = vec![Span::raw(" ".repeat(cont_w))];
        let list_w = width.saturating_sub(cont_w).max(1);
        let body = Line::from(parse_inline_formatting(rest));
        push_prefixed_with_meta(out, &first, &cont, &body, list_w);
        return;
    }

    // 3. 有序列表（支持嵌套缩进 + 悬挂缩进续行对齐）
    if let Some(dot_idx) = trimmed.find(". ") {
        let num_part = &trimmed[..dot_idx];
        if !num_part.is_empty() && num_part.chars().all(|c| c.is_ascii_digit()) {
            let marker = format!("{indent_str}  {num_part}. ");
            let cont_w = RAIL + str_width(&marker);
            let first = vec![Span::raw(" ".repeat(RAIL)), Span::styled(marker, faint())];
            let cont = vec![Span::raw(" ".repeat(cont_w))];
            let list_w = width.saturating_sub(cont_w).max(1);
            let body = Line::from(parse_inline_formatting(&trimmed[dot_idx + 2..]));
            push_prefixed_with_meta(out, &first, &cont, &body, list_w);
            return;
        }
    }

    // 4. 其余行（标题 / 分割线 / 普通段落）走既有 `render_markdown_line`
    let body = Line::from(render_markdown_line(raw));
    let rail = blank_rail(Style::default());
    push_prefixed_with_meta(out, &rail, &rail, &body, body_w);
}

/// 代码块顶部轻量语言标签行（右对齐纯语言名，不再伪造 `// lang` 注释），且标记为不可复制装饰行。
pub(crate) fn push_code_band_lang_header_with_meta(
    out: &mut RenderedLines,
    lang: &str,
    width: usize,
) {
    let band_w = width
        .saturating_sub(RAIL + CODE_BAND_INSET)
        .max(CODE_BAND_PAD * 2 + 1);
    let inner_w = band_w.saturating_sub(CODE_BAND_PAD * 2).max(1);
    let label = truncate_width(lang.trim(), inner_w);
    let label_w = str_width(&label);
    let left_pad = inner_w.saturating_sub(label_w);
    let bg = Style::default().bg(theme::CODE_FILL);
    let mut spans = blank_rail(Style::default());
    spans.push(Span::styled(" ".repeat(CODE_BAND_PAD + left_pad), bg));
    spans.push(Span::styled(
        label,
        Style::default().fg(theme::FAINT).bg(theme::CODE_FILL),
    ));
    out.push(
        pad_line_with_bg(Line::from(spans), RAIL + band_w, theme::CODE_FILL),
        LineCopyMeta::decorative(),
    );
}
