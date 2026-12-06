//! 后台任务原始输出与元信息文本清洗（防终端转义注入、乱码与 Bidi 欺骗）。
//!
//! 与桌面端 `src/lib/jobOutputSanitizer.ts` 保持同一清洗口径：
//! - 剥离 ANSI CSI (`ESC [`)、OSC (`ESC ]`)、DCS/SOS/PM/APC (`ESC P/X/^/_`)、nF 序列与 2 字节 ESC；
//! - 剥离 8-bit C1 控制序列（`U+009B` CSI、`U+009D` OSC、`U+0090`/`0098`/`009E`/`009F` 等）及孤立 C1；
//! - 剥离 Unicode Bidi 覆盖/隔离控制字符（防止 Trojan Source 视觉欺骗与宽度错位）；
//! - 将 `\t` 展开为 4 空格，去除其余不可见 C0/DEL 控制字符；
//! - 对含裸 `\r` 的进度条/spinner 行，先逐段清洗再取最后一段非空文本（避免 `\r\x1b[K` 清空前置内容）。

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
            match chars.peek().copied() {
                // CSI: ESC [ ... final_byte
                Some('[') => {
                    chars.next();
                    skip_csi(&mut chars);
                }
                // OSC / DCS / SOS / PM / APC: ESC (] | P | X | ^ | _) ... (BEL | ST)
                Some(']' | 'P' | 'X' | '^' | '_') => {
                    chars.next();
                    skip_string_terminated(&mut chars);
                }
                // nF 序列: ESC [0x20..=0x2F]+ [0x30..=0x7E]（例如 ESC ( B）
                Some(c) if (' '..='/').contains(&c) => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('0'..='~').contains(&next) {
                            break;
                        }
                        if !(' '..='/').contains(&next) {
                            break;
                        }
                    }
                }
                // 其余 2 字节 ESC 序列
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
            continue;
        }
        // 8-bit C1 CSI (0x9B)
        if ch == '\u{009B}' {
            skip_csi(&mut chars);
            continue;
        }
        // 8-bit C1 DCS/SOS/OSC/PM/APC (0x90/0x98/0x9D/0x9E/0x9F)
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
