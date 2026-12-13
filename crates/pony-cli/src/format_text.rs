//! `ponycli` 人类可读 `text` 模式的终端排版与降噪格式化器。
//!
//! 职责边界：
//! - 仅服务 `OutputFormat::Text`，绝不影响 `jsonl` / `sse` 机读流契约；
//! - 自动识别 TTY 与 `NO_COLOR` / `TERM=dumb`，非交互终端下剥离全部 ANSI 转义码；
//! - 对不可信工具参数与结果统一过 `ponysentry::sanitize` / `sanitize_json` 脱敏，并剥离外部 ANSI 控制符；
//! - 工具结果采用成功白名单判定，按真实换行与 `│ ` 缩进惰性预览（`-v` 完整展开）。

use pony_agent_core::agent::ponysentry;
use std::fmt::Write as _;
use std::io::IsTerminal;
use std::path::Path;
use std::time::Duration;

const DEFAULT_PREVIEW_LINES: usize = 4;
const DEFAULT_MAX_LINE_CHARS: usize = 120;
const DEFAULT_MAX_ARG_CHARS: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorMode {
    Plain,
    Ansi,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verbosity {
    Normal,
    Verbose,
}

impl Verbosity {
    #[must_use]
    pub const fn is_verbose(self) -> bool {
        matches!(self, Self::Verbose)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderStyle {
    pub color: ColorMode,
    pub verbosity: Verbosity,
    pub max_preview_lines: usize,
    pub max_line_chars: usize,
}

impl RenderStyle {
    #[must_use]
    pub fn detect(verbosity: Verbosity) -> Self {
        let is_tty = std::io::stdout().is_terminal();
        let no_color = std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
        let dumb_term = std::env::var("TERM")
            .ok()
            .is_some_and(|t| t.eq_ignore_ascii_case("dumb"));
        let color = if is_tty && !no_color && !dumb_term {
            ColorMode::Ansi
        } else {
            ColorMode::Plain
        };
        Self::new(color, verbosity)
    }

    #[must_use]
    pub const fn new(color: ColorMode, verbosity: Verbosity) -> Self {
        Self {
            color,
            verbosity,
            max_preview_lines: DEFAULT_PREVIEW_LINES,
            max_line_chars: DEFAULT_MAX_LINE_CHARS,
        }
    }

    fn paint(&self, code: &str, text: &str) -> String {
        match self.color {
            ColorMode::Ansi => format!("\x1b[{code}m{text}\x1b[0m"),
            ColorMode::Plain => text.to_string(),
        }
    }
}

/// 紧凑单行启动头：`Pony CLI · <model> (<provider>) · <workspace>`
#[must_use]
pub fn format_banner(model: &str, provider: &str, workspace: &Path, style: RenderStyle) -> String {
    let title = style.paint("1;36", "Pony CLI");
    let sep = style.paint("2", "·");
    let model_str = style.paint("1", model);
    let prov_str = style.paint("2", &format!("({provider})"));
    let ws_str = style.paint("2", &workspace.display().to_string());
    format!("{title} {sep} {model_str} {prov_str} {sep} {ws_str}")
}

/// 紧凑会话行：`Session  · <full-session-id> (<status>)`（保持完整 ID 便于复制 `--resume`）
#[must_use]
pub fn format_session_line(session_id: &str, status: &str, style: RenderStyle) -> String {
    let label = style.paint("2", "Session ");
    let sep = style.paint("2", "·");
    let status_str = style.paint("2", &format!("({status})"));
    format!("{label} {sep} {session_id} {status_str}")
}

/// 格式化工具调用行：`  ⚡ Read  file_path="Cargo.toml"`（嵌套子工具增加缩进层级）
#[must_use]
pub fn format_tool_call(
    name: &str,
    arguments_text: Option<&str>,
    indent_level: usize,
    style: RenderStyle,
) -> String {
    let pad = "  ".repeat(indent_level.saturating_add(1));
    let safe_name = normalize_tool_name(name);
    let icon = style.paint("33", "⚡");
    let tool_name = style.paint("1;33", &safe_name);
    let summary = summarize_tool_args(arguments_text, style.verbosity);
    if summary.is_empty() {
        format!("{pad}{icon} {tool_name}")
    } else {
        let arg_str = style.paint("2", &summary);
        format!("{pad}{icon} {tool_name}  {arg_str}")
    }
}

/// 格式化工具返回块：成功白名单渲染 `✔ ok`，其余状态按异常渲染 `✘ <status>`。
#[must_use]
pub fn format_tool_result(
    name: &str,
    status: &str,
    result_text: Option<&str>,
    duration_seconds: Option<f64>,
    indent_level: usize,
    style: RenderStyle,
) -> String {
    let pad = "  ".repeat(indent_level.saturating_add(1));
    let safe_name = normalize_tool_name(name);
    let is_ok = matches!(status, "ok" | "done" | "completed" | "success");
    let (icon, status_label) = if is_ok {
        (style.paint("32", "✔"), style.paint("32", "ok"))
    } else {
        let cleaned_status = strip_terminal_escapes(status.trim());
        let safe_status = if cleaned_status.is_empty() {
            "unknown"
        } else {
            cleaned_status.as_str()
        };
        (style.paint("31", "✘"), style.paint("31", safe_status))
    };
    let tool_name = style.paint("1", &safe_name);
    let dur_suffix = duration_seconds
        .filter(|d| d.is_finite() && *d >= 0.0)
        .and_then(|d| Duration::try_from_secs_f64(d).ok())
        .map(|d| style.paint("2", &format!(" ({})", format_duration_ms(duration_to_ms(d)))))
        .unwrap_or_default();

    let mut out = format!("{pad}{icon} {tool_name}  {status_label}{dur_suffix}");

    if let Some(raw) = result_text.map(str::trim_end).filter(|s| !s.is_empty()) {
        let bar = style.paint("2", "│");
        let sanitized = strip_terminal_escapes(&ponysentry::sanitize(raw));
        let mut iter = sanitized.lines();
        let limit = if style.verbosity.is_verbose() {
            usize::MAX
        } else {
            style.max_preview_lines
        };
        for line in iter.by_ref().take(limit) {
            let shown = if style.verbosity.is_verbose() {
                line.to_string()
            } else {
                truncate_chars(line, style.max_line_chars)
            };
            let _ = write!(out, "\n{pad}  {bar} {shown}");
        }
        if !style.verbosity.is_verbose() {
            let remaining = iter.count();
            if remaining > 0 {
                let hint = style.paint(
                    "2",
                    &format!("… (+{remaining} lines, pass -v to expand)"),
                );
                let _ = write!(out, "\n{pad}  {bar} {hint}");
            }
        }
    }

    out
}

/// 轮次完成收口摘要行：`✔ Done · 2.4s · 2 tools · 1,240 in / 380 out`
#[must_use]
pub fn format_turn_footer(
    duration_ms: u64,
    tool_count: usize,
    input_tokens: u64,
    output_tokens: u64,
    style: RenderStyle,
) -> String {
    let ok = style.paint("1;32", "✔ Done");
    let mut meta_parts = vec![format_duration_ms(duration_ms)];
    if tool_count == 1 {
        meta_parts.push("1 tool".to_string());
    } else if tool_count > 1 {
        meta_parts.push(format!("{tool_count} tools"));
    }
    if input_tokens > 0 || output_tokens > 0 {
        meta_parts.push(format!(
            "{} in / {} out",
            format_with_commas(input_tokens),
            format_with_commas(output_tokens)
        ));
    }
    let meta = style.paint("2", &format!(" · {}", meta_parts.join(" · ")));
    format!("{ok}{meta}")
}

/// 轮次失败提示行：`✘ Failed: <reason>`
#[must_use]
pub fn format_turn_failed(error: Option<&str>, style: RenderStyle) -> String {
    let prefix = style.paint("1;31", "✘ Failed:");
    let msg = error
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(
            || "unknown error".to_string(),
            |raw| strip_terminal_escapes(&ponysentry::sanitize(raw)),
        );
    format!("{prefix} {msg}")
}

fn normalize_tool_name(name: &str) -> String {
    let cleaned = strip_terminal_escapes(name.trim());
    if cleaned.is_empty() {
        "(unknown)".to_string()
    } else {
        cleaned
    }
}

const TOOL_ARG_PRIORITY_KEYS: &[&str] = &[
    "file_path",
    "filePath",
    "path",
    "command",
    "pattern",
    "query",
    "url",
    "target",
    "prompt",
    "name",
];

fn summarize_tool_args(arguments_text: Option<&str>, verbosity: Verbosity) -> String {
    let Some(raw) = arguments_text.map(str::trim).filter(|s| !s.is_empty()) else {
        return String::new();
    };
    if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(raw) {
        let sanitized_val = ponysentry::sanitize_json(&parsed);
        if let serde_json::Value::Object(map) = sanitized_val {
            if verbosity.is_verbose() {
                return strip_terminal_escapes(&serde_json::Value::Object(map).to_string());
            }
            for key in TOOL_ARG_PRIORITY_KEYS {
                if let Some(val) = map.get(*key) {
                    let formatted = match val {
                        serde_json::Value::String(s) => {
                            let clean = strip_terminal_escapes(&collapse_whitespace(s));
                            let shown = truncate_chars(&clean, DEFAULT_MAX_ARG_CHARS);
                            format!("{key}=\"{shown}\"")
                        }
                        other => {
                            let clean = strip_terminal_escapes(&other.to_string());
                            let shown = truncate_chars(&clean, DEFAULT_MAX_ARG_CHARS);
                            format!("{key}={shown}")
                        }
                    };
                    if map.len() > 1 {
                        return format!("{formatted} (+{})", map.len() - 1);
                    }
                    return formatted;
                }
            }
            let compact = strip_terminal_escapes(&serde_json::Value::Object(map).to_string());
            return truncate_chars(&compact, DEFAULT_MAX_ARG_CHARS);
        }
    }
    let clean = strip_terminal_escapes(&collapse_whitespace(&ponysentry::sanitize(raw)));
    if verbosity.is_verbose() {
        clean
    } else {
        truncate_chars(&clean, DEFAULT_MAX_ARG_CHARS)
    }
}

/// 剥离不可信文本中的 ANSI CSI/OSC 转义序列与裸 `\r`，防止终端控制符注入。
fn strip_terminal_escapes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    let _ = chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    let _ = chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            let _ = chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    let _ = chars.next();
                }
                None => {}
            }
            continue;
        }
        if ch == '\r' {
            continue;
        }
        if ch.is_control() && ch != '\n' && ch != '\t' {
            continue;
        }
        out.push(ch);
    }
    out
}

fn collapse_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut iter = s.chars();
    let prefix: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

fn duration_to_ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

fn format_duration_ms(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else {
        let tenths = (ms.saturating_add(50)) / 100;
        let secs = tenths / 10;
        let frac = tenths % 10;
        format!("{secs}.{frac}s")
    }
}

fn format_with_commas(n: u64) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 && (bytes.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(char::from(b));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_color_mode_contains_zero_ansi_escapes() {
        let style = RenderStyle::new(ColorMode::Plain, Verbosity::Normal);
        let banner = format_banner("gemini-3.8-flash", "ponyllm", Path::new("/tmp/ws"), style);
        let call = format_tool_call("Read", Some(r#"{"file_path":"Cargo.toml"}"#), 0, style);
        let res = format_tool_result(
            "Read",
            "completed",
            Some("a\nb\nc\nd\ne\nf"),
            Some(0.018),
            0,
            style,
        );
        let footer = format_turn_footer(2400, 2, 1240, 380, style);
        for block in [&banner, &call, &res, &footer] {
            assert!(!block.contains("\x1b["), "unexpected ANSI escape in: {block}");
        }
        assert!(banner.contains("Pony CLI · gemini-3.8-flash (ponyllm) · /tmp/ws"));
        assert!(call.contains("⚡ Read  file_path=\"Cargo.toml\""));
        assert!(res.contains("✔ Read  ok (18ms)"));
        assert!(res.contains("│ a"));
        assert!(res.contains("(+2 lines, pass -v to expand)"));
        assert!(footer.contains("✔ Done · 2.4s · 2 tools · 1,240 in / 380 out"));
    }

    #[test]
    fn verbose_mode_expands_all_tool_result_lines_and_all_args() {
        let style = RenderStyle::new(ColorMode::Plain, Verbosity::Verbose);
        let call = format_tool_call(
            "Write",
            Some(r#"{"file_path":"a.txt","content":"hello"}"#),
            0,
            style,
        );
        assert!(call.contains("content") && call.contains("file_path"));
        let res = format_tool_result(
            "Read",
            "completed",
            Some("l1\nl2\nl3\nl4\nl5\nl6"),
            None,
            0,
            style,
        );
        assert!(res.contains("│ l6"));
        assert!(!res.contains("pass -v to expand"));
    }

    #[test]
    fn non_ok_statuses_fail_closed_and_infinity_duration_is_ignored() {
        let style = RenderStyle::new(ColorMode::Plain, Verbosity::Normal);
        for status in ["denied", "error", "aborted", "cancelled", "timeout"] {
            let res = format_tool_result("Bash", status, Some("stopped"), Some(f64::INFINITY), 0, style);
            assert!(res.contains(&format!("✘ Bash  {status}")), "status {status} rendered as: {res}");
            assert!(!res.contains("inf"), "infinity leaked into: {res}");
        }
    }

    #[test]
    fn external_ansi_and_secrets_are_sanitized() {
        let style = RenderStyle::new(ColorMode::Plain, Verbosity::Normal);
        let call = format_tool_call(
            "Http",
            Some(r#"{"api_key":"sk-ant-api03-fakesecretvalue1234567890"}"#),
            0,
            style,
        );
        assert!(!call.contains("sk-ant-api03-fakesecretvalue1234567890"), "secret leaked: {call}");
        let res = format_tool_result(
            "Bash",
            "completed",
            Some("\x1b[31mred\x1b[0m \x1b]52;c;YQ==\x07ok"),
            None,
            0,
            style,
        );
        assert!(!res.contains("\x1b"), "ANSI injection leaked: {res}");
        assert!(res.contains("red ok"));
    }

    #[test]
    fn ansi_footer_does_not_nest_reset_sequences() {
        let style = RenderStyle::new(ColorMode::Ansi, Verbosity::Normal);
        let footer = format_turn_footer(2400, 2, 1240, 380, style);
        assert_eq!(footer.matches("\x1b[0m").count(), 2, "unexpected nested resets: {footer:?}");
    }

    #[test]
    fn session_line_preserves_full_session_id_and_empty_tool_name_falls_back() {
        let style = RenderStyle::new(ColorMode::Plain, Verbosity::Normal);
        let full_id = "pa_019a1234-5678-7abc-8def-0123456789ab";
        assert!(format_session_line(full_id, "new", style).contains(full_id));
        assert!(format_tool_call("", None, 0, style).contains("(unknown)"));
    }
}
