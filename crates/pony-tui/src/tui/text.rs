//! 纯文本度量工具（原 `tui.rs` 内联实现，机械外移）。
//! 东亚宽字符宽度、截断/省略、对齐补齐、粘贴规范化——全部无 IO、无状态。

use super::Line;

/// 完成态勾选标记：`✓` + VS15（U+FE0E）强制文本呈现。
///
/// 为什么必须带 VS15：`✓`(U+2713) 是 Emoji 候选码位（`Emoji=Yes`，默认 text
/// presentation）。一旦终端把该码位交给彩色 emoji 字体（Windows Terminal 的
/// Segoe UI Emoji、macOS 的 Apple Color Emoji），就会**无视 ANSI 前景色**画出彩色/紫色
/// 字形，「勾选恒灰」的视觉契约当场失效。追加 VS15 是 Unicode 里唯一可机械表达的
/// 「按文本呈现」请求，故渲染层只认这一个常量，禁止再出现裸 `"✓"`。
pub const GLYPH_CHECK: &str = "✓\u{fe0e}";
/// 暂停标记：`‖`（U+2016，纯文本单宽）。
///
/// 替代 `⏸`(U+23F8)：该码位 `Emoji_Presentation=Yes`，**必然**走彩色 emoji 字形，
/// 加 VS15 也不保证降级；`‖` 是普通标点，任何终端都只按前景色画。
pub const GLYPH_PAUSED: &str = "‖";
/// 统一叉号：`✘`（U+2718 HEAVY BALLOT X，纯文本单宽）。
///
/// **全 TUI 唯一的「否定」字形真源**：阻塞任务、失败队友、被杀作业、失败工具行、
/// 禁用开关位一律走这一个常量。此前同一语义并存三种码位（`✕` U+2715 阻塞/终止、
/// `✘` U+2718 失败、`✗` U+2717 禁用），用户在底栏与抽屉里会看到「两种叉」。
///
/// 为什么这个码位不会变彩色：`✘` **不在** UCD `emoji-data.txt` 的 `Emoji` 属性内
/// （同族只有在册的 `✔`(U+2714) 与 `✖`(U+2716)），因此无需 VS15 也不会被终端回落到
/// 彩色 emoji 字体，只按 ANSI 前景色绘制。
pub const GLYPH_CROSS: &str = "✘";
/// 未解阻塞计数前缀：与 [`GLYPH_CROSS`] 同源，仅保留语义名让调用点读起来是「阻塞」。
///
/// 历史：曾用 `✕`(U+2715)，替代更早的 `⛔`(U+26D4)（`Emoji_Presentation=Yes`，必然彩色）。
pub const GLYPH_BLOCKED: &str = GLYPH_CROSS;

/// 耗时的人类可读文本（中文单位，状态行与轮末摘要共用的唯一口径）。
///
/// 分段：`<1分钟` 只给秒；`<1小时` 给分+秒；`>=1小时` 补小时段——分钟数不再无界
/// 增长成「93分钟」这种要用户自己换算的写法（B253）。
pub fn format_elapsed_seconds(ms: u64) -> String {
    let secs = ms / 1000;
    if secs < 60 {
        return format!("{secs}秒");
    }
    let mins = secs / 60;
    let rem_secs = secs % 60;
    if mins < 60 {
        return if rem_secs > 0 {
            format!("{mins}分{rem_secs}秒")
        } else {
            format!("{mins}分钟")
        };
    }
    let hours = mins / 60;
    let rem_mins = mins % 60;
    match (rem_mins > 0, rem_secs > 0) {
        (true, true) => format!("{hours}小时{rem_mins}分{rem_secs}秒"),
        (true, false) => format!("{hours}小时{rem_mins}分钟"),
        (false, true) => format!("{hours}小时{rem_secs}秒"),
        (false, false) => format!("{hours}小时"),
    }
}

pub fn clean_tool_name_display(name: &str) -> String {
    let base = name.split('·').next().unwrap_or(name).trim();
    // 逐字剥离「状态前缀 + 其后的 VS15」直到不再变化。
    //
    // 为什么必须是循环而不是一条 `trim_start_matches` 链：链式调用的每个 `trim_start_matches`
    // 只剥一轮且顺序写死，`✔✓\u{fe0e}Run` 这种「两个不同标记相连」的串会在剥掉 `✔` 后
    // 停在 `✓\u{fe0e}Run`（`✓` 的 trim 已经执行过了），零宽 VS15 也随之残留。循环把
    // 「剥一个标记（含其 VS15）」做成幂等单元，任意标记组合与任意重复次数都能收敛到空。
    let mut rest = base;
    loop {
        let stripped = rest
            .strip_prefix('●')
            .or_else(|| rest.strip_prefix('✓'))
            .or_else(|| rest.strip_prefix('✔'))
            .or_else(|| rest.strip_prefix('\u{fe0e}'));
        match stripped {
            Some(next) => rest = next,
            None => break,
        }
    }
    rest.trim().to_string()
}

/// 契约 F-C：粘贴文本归一化——CRLF / CR 统一为 LF，其余字符原样保留。
///
/// 终端 pasting 会把换行按平台习惯送上（Windows CRLF / 老终端 CR）；直接在缓冲里插入
/// `\r` 会让后续按行渲染与提交判定出现幽灵空行，故在入口一次性归一。
pub fn normalize_paste(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// 把提问正文里的**字面转义**还原成真实换行（`\n` / `\r\n` / `\r` / `\t`）。
///
/// 为什么需要：`ask_user` 的 `question` 来自模型实参。模型常把换行写成 JSON 的
/// `"\\n"`（双层转义），到 TUI 手里就是两个字符 `\` + `n`；不还原就会把
/// 「第一行\n第二行」原样画给用户看（看到的是反斜杠 n，而不是换行）。
///
/// 取舍：`\n` **一律**视为换行——字面 `\n` 无法区分「模型写的换行」与「Windows 路径里的
/// `\new`」。提问正文以自然语言为主，把「换行没生效」判为更严重的错误。制表符还原成
/// 单个空格而不是 `\t`：终端里 `\t` 的跳格宽度不可控，会让折行与右对齐算错。其余反斜杠
/// 序列（如 `\d`、`\\`）原样保留。
pub fn decode_escaped_newlines(text: &str) -> String {
    if !text.contains('\\') {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if ch != '\\' || i + 1 >= chars.len() {
            out.push(ch);
            i += 1;
            continue;
        }
        match chars[i + 1] {
            'n' => {
                out.push('\n');
                i += 2;
            }
            'r' => {
                // 字面 `\r\n`（4 个合法字符）整体还原成单个 LF，避免多出一个空行。
                let four_chars = chars.get(i + 2) == Some(&'\\') && chars.get(i + 3) == Some(&'n');
                out.push('\n');
                i += if four_chars { 4 } else { 2 };
            }
            't' => {
                out.push(' ');
                i += 2;
            }
            _ => {
                out.push('\\');
                i += 1;
            }
        }
    }
    out
}

/// 粘贴文本 → **单行**自由输入：先归一换行，再把换行折叠成空格。
///
/// 提问面板的自定义输入是单行字段（键盘只有末尾追加与退格）；多行粘贴原样塞进去
/// 会在渲染时折成一团，提交后模型收到的也是一条带 `\n` 的「单行」答案。
pub fn paste_to_single_line(text: &str) -> String {
    normalize_paste(text)
        .split('\n')
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// 东亚宽字符按 2 列计宽，保证中文/emoji 折行与滚动偏移精确。
///
/// 变体选择符（U+FE00..=U+FE0F）与零宽连接符（ZWJ，U+200D）必须返回 0：它们只改变
/// 前一码位的呈现方式，本身不占列。ratatui 0.29 内部走 unicode-width 0.2（已判 0 宽），
/// 本函数若判 1 就会与 ratatui 差 1 列，折行与右对齐逐行错位。
#[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
pub fn char_width(c: char) -> usize {
    let cp = c as u32;
    if matches!(cp, 0xFE00..=0xFE0F | 0x200D) {
        return 0;
    }
    let wide = matches!(cp,
        0x1100..=0x115F
            | 0x2E80..=0x303E
            | 0x3041..=0x33FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xA000..=0xA4CF
            | 0xA960..=0xA97F
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1F64F
            | 0x1F900..=0x1F9FF
            | 0x20000..=0x3FFFD);
    if wide {
        2
    } else {
        1
    }
}

pub fn str_width(text: &str) -> usize {
    text.chars().map(char_width).sum()
}

/// 行首禁则：这些标点不允许出现在行首（悬挂到上一行末尾）。
pub fn is_no_line_start(c: char) -> bool {
    matches!(
        c,
        '，' | '。'
            | '、'
            | '；'
            | '：'
            | '？'
            | '！'
            | '）'
            | '】'
            | '》'
            | '」'
            | '』'
            | '…'
            | ','
            | '.'
            | ';'
            | ':'
            | '?'
            | '!'
            | ')'
            | ']'
            | '%'
    )
}

pub fn line_display_width(line: &Line<'static>) -> usize {
    line.spans.iter().map(|s| str_width(&s.content)).sum()
}

pub fn truncate_width(text: &str, width: usize) -> String {
    let mut out = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let w = char_width(ch);
        if used + w > width {
            break;
        }
        out.push(ch);
        used += w;
    }
    out
}

/// 按显示宽度截断，并以省略号收尾（头部元信息/面板右列专用）。
pub fn ellipsize_width(text: &str, width: usize) -> String {
    if str_width(text) <= width {
        return text.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let mut out = truncate_width(text, width.saturating_sub(1));
    out.push('…');
    out
}

/// wave-39 R7：token 数字缩写 —— `<1000` 原样；`<1e6` 一位小数 `k`（`.0` 省略）；
/// 否则一位小数 `M`（`.0` 省略）。
#[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
#[expect(clippy::cast_precision_loss, reason = "指标/费用/进度浮点近似计算可接受 u64/usize 转 f64 精度损失")]
pub fn fmt_token_count(n: u64) -> String {
    fn one_decimal(value: f64) -> String {
        let rounded = (value * 10.0).round() / 10.0;
        let text = format!("{rounded:.1}");
        text.strip_suffix(".0").unwrap_or(&text).to_string()
    }
    if n < 1_000 {
        return n.to_string();
    }
    if n < 1_000_000 {
        let k = n as f64 / 1_000.0;
        // 999_999 四舍五入后会变成 1000k：改以 M 表达，避免「1000k」这种破格写法。
        if (k * 10.0).round() >= 10_000.0 {
            return format!("{}M", one_decimal(k / 1_000.0));
        }
        return format!("{}k", one_decimal(k));
    }
    format!("{}M", one_decimal(n as f64 / 1_000_000.0))
}

/// 按「字符」截断（绝不按字节切分，避免 CJK 边界 panic），超长时补省略号。
pub fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut out: String = text.chars().take(max_chars).collect();
    if text.chars().count() > max_chars {
        out.push('…');
    }
    out
}

pub fn pad_display(text: &str, width: usize) -> String {
    let used = str_width(text);
    if used >= width {
        text.to_string()
    } else {
        format!("{}{}", text, " ".repeat(width - used))
    }
}

/// 把「鼠标命中的显示列」吸附到所在字形的起始列。
///
/// 宽字符（CJK / emoji）占 2 个显示列，点在右半格时命中的列落在字形中间：
/// 若直接用该列做选区端点，`起 < 字形起点`、`止 > 字形起点`，高亮与复制的边界
/// 就会各说各话（复制会带上半个字的判定、续选会从字中间开始）。吸附后：
/// 同一个字形内的任意列都归约到该字起点，行尾之后归约到行宽（允许延伸选到行尾）。
pub fn snap_col_to_glyph_start(text: &str, col: usize) -> usize {
    let mut display = 0usize;
    for ch in text.chars() {
        let width = char_width(ch);
        // 零宽字形（变体选择符 / ZWJ）不占列，也不该成为吸附目标：跳过它继续找真正占列的
        // 字形起点，否则带 VS15 的完成标记（`text::GLYPH_CHECK`）会让命中列整体右偏一列。
        if width == 0 {
            continue;
        }
        if col < display + width {
            return display;
        }
        display += width;
    }
    display
}
