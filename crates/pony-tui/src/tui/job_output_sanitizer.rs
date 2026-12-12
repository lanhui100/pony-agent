//! 后台任务原始输出与元信息文本清洗（防终端转义注入、乱码与 Bidi 欺骗）。
//!
//! 与桌面端 `src/lib/jobOutputSanitizer.ts` 保持同一清洗口径：
//! - 剥离 ANSI CSI (`ESC [`)、OSC (`ESC ]`)、DCS/SOS/PM/APC (`ESC P/X/^/_`)、nF 序列与 2 字节 ESC；
//! - 剥离 8-bit C1 控制序列（`U+009B` CSI、`U+009D` OSC、`U+0090`/`0098`/`009E`/`009F` 等）及孤立 C1；
//! - 剥离 Unicode Bidi 覆盖/隔离控制字符（防止 Trojan Source 视觉欺骗与宽度错位）；
//! - 将 `\t` 展开为 4 空格，去除其余不可见 C0/DEL 控制字符；
//! - 对含裸 `\r` 的进度条/spinner 行，先逐段清洗再取最后一段非空文本（避免 `\r\x1b[K` 清空前置内容）；
//! - 提供白名单 SGR (`ESC [ <digits;> m`) 安全解析器：仅保留基础前景色/背景色与粗体/暗淡/斜体/下划线，
//!   其余所有控制序列一律丢弃。

/// 判断是否为 Unicode Bidi 方向控制字符（非 `Cc` 控制类，需显式剥离）。
fn is_bidi_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{061C}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
    )
}

/// 跳过以 ST (`ESC \` 或 `U+009C`) 或 BEL (`\x07`) 结束的控制字符串负载。
fn skip_string_terminated(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while let Some(next) = chars.next() {
        if next == '\x07' || next == '\u{009C}' {
            break;
        }
        if next == '\x1b' && chars.peek() == Some(&'\\') {
            chars.next();
            break;
        }
    }
}

/// 跳过 CSI 参数与终止字节（0x40..=0x7E）。
fn skip_csi(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    for next in chars.by_ref() {
        if ('@'..='~').contains(&next) {
            break;
        }
    }
}

/// 清洗单行原始终端文本（也可用于 Header 标题、命令与错误文案防转义注入）。
pub(crate) fn strip_ansi_and_controls(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    let mut chars = segment.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            skip_esc_sequence(&mut chars);
            continue;
        }
        if ch == '\u{009B}' {
            skip_csi(&mut chars);
            continue;
        }
        if matches!(
            ch,
            '\u{0090}' | '\u{0098}' | '\u{009D}' | '\u{009E}' | '\u{009F}'
        ) {
            skip_string_terminated(&mut chars);
            continue;
        }
        if ch == '\t' {
            out.push_str("    ");
            continue;
        }
        if ch.is_control() || is_bidi_control(ch) {
            continue;
        }
        out.push(ch);
    }
    out
}

/// 跳过已消费 `\x1b` 之后的任意 ESC 转义序列。
fn skip_esc_sequence(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    match chars.peek().copied() {
        Some('[') => {
            chars.next();
            skip_csi(chars);
        }
        Some(']' | 'P' | 'X' | '^' | '_') => {
            chars.next();
            skip_string_terminated(chars);
        }
        Some(c) if (' '..='/').contains(&c) => {
            chars.next();
            for next in chars.by_ref() {
                if ('0'..='~').contains(&next) || !(' '..='/').contains(&next) {
                    break;
                }
            }
        }
        Some(_) => {
            chars.next();
        }
        None => {}
    }
}

/// 将原始后台作业输出清洗为可读行列表（流式逐行扫描，无整串 `.replace` 额外拷贝）。
pub(crate) fn sanitize_job_output_lines(raw: &str) -> Vec<String> {
    if raw.is_empty() {
        return Vec::new();
    }
    let mut result = Vec::new();
    for raw_line in raw.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.contains('\r') {
            // 先逐段剥离 ANSI，再取最后一段非空文本，防止 `\r\x1b[K` 清行序列把前置文本吞空。
            let effective = line
                .split('\r')
                .rev()
                .map(strip_ansi_and_controls)
                .find(|part| !part.is_empty())
                .unwrap_or_default();
            result.push(effective);
        } else {
            result.push(strip_ansi_and_controls(line));
        }
    }
    if raw.ends_with('\n') && result.last().is_some_and(String::is_empty) {
        result.pop();
    }
    result
}

// ---------------------------------------------------------------------------
// 白名单安全 SGR 样式解析（仅允许 ESC [ <digits;> m，严格剥离其余控制序列）
// ---------------------------------------------------------------------------

pub(crate) const SGR_BOLD: u8 = 0b0001;
pub(crate) const SGR_DIM: u8 = 0b0010;
pub(crate) const SGR_ITALIC: u8 = 0b0100;
pub(crate) const SGR_UNDERLINE: u8 = 0b1000;

/// 白名单标准/高亮 16 色枚举（映射至 ratatui 安全颜色）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SgrColor {
    Black,
    Red,
    Green,
    Yellow,
    Blue,
    Magenta,
    Cyan,
    White,
    BrightBlack,
    BrightRed,
    BrightGreen,
    BrightYellow,
    BrightBlue,
    BrightMagenta,
    BrightCyan,
    BrightWhite,
}

/// 安全 SGR 文本样式状态（使用位掩码修饰位避免 `struct_excessive_bools`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct SgrStyle {
    pub fg: Option<SgrColor>,
    pub bg: Option<SgrColor>,
    pub modifiers: u8,
}

/// 带安全样式的清洗后文本片段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StyledSegment {
    pub text: String,
    pub style: SgrStyle,
}

fn sgr_color_from_code(code: u16) -> Option<SgrColor> {
    match code {
        30 | 40 => Some(SgrColor::Black),
        31 | 41 => Some(SgrColor::Red),
        32 | 42 => Some(SgrColor::Green),
        33 | 43 => Some(SgrColor::Yellow),
        34 | 44 => Some(SgrColor::Blue),
        35 | 45 => Some(SgrColor::Magenta),
        36 | 46 => Some(SgrColor::Cyan),
        37 | 47 => Some(SgrColor::White),
        90 | 100 => Some(SgrColor::BrightBlack),
        91 | 101 => Some(SgrColor::BrightRed),
        92 | 102 => Some(SgrColor::BrightGreen),
        93 | 103 => Some(SgrColor::BrightYellow),
        94 | 104 => Some(SgrColor::BrightBlue),
        95 | 105 => Some(SgrColor::BrightMagenta),
        96 | 106 => Some(SgrColor::BrightCyan),
        97 | 107 => Some(SgrColor::BrightWhite),
        _ => None,
    }
}

/// 将白名单 SGR 参数串（仅含数字与 `;`）应用到当前样式状态。
fn apply_sgr_params(params: &str, style: &mut SgrStyle) {
    if params.is_empty() {
        *style = SgrStyle::default();
        return;
    }
    let codes: Vec<u16> = params
        .split(';')
        .map(|part| if part.is_empty() { 0 } else { part.parse::<u16>().unwrap_or(u16::MAX) })
        .collect();
    let mut i = 0;
    while i < codes.len() {
        let code = codes[i];
        match code {
            0 => *style = SgrStyle::default(),
            1 => style.modifiers |= SGR_BOLD,
            2 => style.modifiers |= SGR_DIM,
            3 => style.modifiers |= SGR_ITALIC,
            4 => style.modifiers |= SGR_UNDERLINE,
            22 => style.modifiers &= !(SGR_BOLD | SGR_DIM),
            23 => style.modifiers &= !SGR_ITALIC,
            24 => style.modifiers &= !SGR_UNDERLINE,
            30..=37 | 90..=97 => style.fg = sgr_color_from_code(code),
            39 => style.fg = None,
            40..=47 | 100..=107 => style.bg = sgr_color_from_code(code),
            49 => style.bg = None,
            // 正确跳过 256 色 (`38;5;n`/`48;5;n`) 与真彩色 (`38;2;r;g;b`/`48;2;r;g;b`) 后续参数
            38 | 48 => {
                if let Some(&mode) = codes.get(i + 1) {
                    if mode == 5 {
                        i += 2;
                    } else if mode == 2 {
                        i += 4;
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
}

/// 解析单个 CSI 序列：仅当为合法 SGR (`ESC [ <digits;> m`) 时更新样式，其余全部安全丢弃。
fn consume_csi_or_sgr(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    style: &mut SgrStyle,
) {
    const MAX_SGR_PARAM_LEN: usize = 64;
    let mut params = String::new();
    let mut valid_sgr_chars = true;
    for next in chars.by_ref() {
        if ('@'..='~').contains(&next) {
            if next == 'm' && valid_sgr_chars {
                apply_sgr_params(&params, style);
            }
            return;
        }
        if valid_sgr_chars && params.len() < MAX_SGR_PARAM_LEN && (next.is_ascii_digit() || next == ';') {
            params.push(next);
        } else {
            valid_sgr_chars = false;
        }
    }
}

fn push_styled_buf(out: &mut Vec<StyledSegment>, buf: &mut String, style: SgrStyle) {
    if buf.is_empty() {
        return;
    }
    if let Some(last) = out.last_mut() {
        if last.style == style {
            last.text.push_str(buf);
            buf.clear();
            return;
        }
    }
    out.push(StyledSegment {
        text: std::mem::take(buf),
        style,
    });
}

/// 清洗并解析单段文本，保留白名单 SGR 色彩与修饰，丢弃其余全部控制序列。
fn parse_styled_segment(segment: &str, style: &mut SgrStyle) -> Vec<StyledSegment> {
    let mut out = Vec::new();
    let mut buf = String::new();
    let mut chars = segment.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            if chars.peek() == Some(&'[') {
                push_styled_buf(&mut out, &mut buf, *style);
                chars.next();
                consume_csi_or_sgr(&mut chars, style);
            } else {
                skip_esc_sequence(&mut chars);
            }
            continue;
        }
        if ch == '\u{009B}' {
            skip_csi(&mut chars);
            continue;
        }
        if matches!(
            ch,
            '\u{0090}' | '\u{0098}' | '\u{009D}' | '\u{009E}' | '\u{009F}'
        ) {
            skip_string_terminated(&mut chars);
            continue;
        }
        if ch == '\t' {
            buf.push_str("    ");
            continue;
        }
        if ch.is_control() || is_bidi_control(ch) {
            continue;
        }
        buf.push(ch);
    }
    push_styled_buf(&mut out, &mut buf, *style);
    out
}

/// 将原始后台作业输出清洗为带安全 SGR 样式的行列表（与 `sanitize_job_output_lines` 行数与文本完全对齐）。
pub(crate) fn sanitize_job_output_styled_lines(raw: &str) -> Vec<Vec<StyledSegment>> {
    if raw.is_empty() {
        return Vec::new();
    }
    let mut result: Vec<Vec<StyledSegment>> = Vec::new();
    let mut active_style = SgrStyle::default();
    for raw_line in raw.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.contains('\r') {
            // 顺序扫描各段保持 SGR 状态连贯，最终保留最后一个可见文本非空的覆写段。
            let mut chosen: Vec<StyledSegment> = Vec::new();
            for part in line.split('\r') {
                let segs = parse_styled_segment(part, &mut active_style);
                if segs.iter().any(|s| !s.text.is_empty()) {
                    chosen = segs;
                }
            }
            result.push(chosen);
        } else {
            result.push(parse_styled_segment(line, &mut active_style));
        }
    }
    if raw.ends_with('\n') && result.last().is_some_and(Vec::is_empty) {
        result.pop();
    }
    result
}
