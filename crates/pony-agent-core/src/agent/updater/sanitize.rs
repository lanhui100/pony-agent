//! `pony update` 诊断日志缓冲与输出脱敏工具。
//!
//! 职责边界：
//! - 将阶段日志默认缓冲在内存中（仅在 `--verbose` 实时输出，或在失败时一次性输出到 `stderr` 辅助排查）；
//! - 对日志与错误文案中的 URL 剥离 `userinfo`（账密）、`query`（如预签名参数）与 `fragment`；
//! - 对错误链中的代理/镜像凭据做兜底打码；
//! - 对本机路径缩写用户主目录为 `~`，降低粘贴诊断日志时暴露系统用户名的风险。

use std::path::Path;

/// 阶段日志输出模式：默认静默缓冲，显式 `--verbose` 实时输出。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum PhaseLogMode {
    #[default]
    Buffered,
    Verbose,
}

/// 阶段日志缓冲器：默认静默收集，仅 `--verbose` 实时打印或出错时统一吐出到 `stderr`。
#[derive(Debug, Default)]
pub(super) struct PhaseLogBuffer {
    mode: PhaseLogMode,
    entries: Vec<String>,
}

impl PhaseLogBuffer {
    pub(super) fn new(mode: PhaseLogMode) -> Self {
        Self {
            mode,
            entries: Vec::new(),
        }
    }

    pub(super) fn record(&mut self, phase: &str, status: &str, detail: &str) {
        let safe_detail = super::notes::strip_ansi_and_control(detail).replace(['\n', '\r', '\t'], " ");
        let line = format!("[pony-update] phase={phase} status={status} {safe_detail}");
        if self.mode == PhaseLogMode::Verbose {
            eprintln!("{line}");
        } else {
            self.entries.push(line);
        }
    }

    pub(super) fn flush_on_error(&mut self) {
        if self.mode == PhaseLogMode::Verbose || self.entries.is_empty() {
            return;
        }
        eprintln!("诊断日志（debug）：");
        for line in self.entries.drain(..) {
            eprintln!("  {line}");
        }
    }

    #[cfg(test)]
    pub(super) fn entries(&self) -> &[String] {
        &self.entries
    }
}

/// 面向日志与报错的 URL 脱敏：仅保留 `scheme://host[:port]/path`，剥离 `userinfo`、`query` 与 `fragment`。
pub fn sanitize_url_for_log(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Ok(url) = reqwest::Url::parse(trimmed) {
        let mut out = format!("{}://", url.scheme());
        if let Some(host) = url.host_str() {
            out.push_str(host);
        }
        if let Some(port) = url.port() {
            out.push(':');
            out.push_str(&port.to_string());
        }
        out.push_str(url.path());
        return out;
    }
    sanitize_error_text(trimmed)
}

fn is_url_delimiter(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '"' | '\'' | '<' | '>' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | '（' | '）' | '，' | '；' | '：'
        )
}

/// 扫描 URL 主体结束位置：允许 authority 段的 IPv6 方括号 `[...]`（如 `http://[::1]:8080/a?k=v`），
/// 避免把 IPv6 字面量提前截断导致 query/fragment 凭据泄露。
fn find_url_end(tail: &str) -> usize {
    let mut in_authority = true;
    let mut in_ipv6_bracket = false;

    for (idx, ch) in tail.char_indices() {
        if in_authority {
            if !in_ipv6_bracket && ch == '[' {
                in_ipv6_bracket = true;
                continue;
            }
            if in_ipv6_bracket {
                if ch == ']' {
                    in_ipv6_bracket = false;
                    continue;
                }
                if ch.is_ascii_hexdigit() || matches!(ch, ':' | '.' | '%' | 'a'..='z' | 'A'..='Z') {
                    continue;
                }
                // 非法字符：退出方括号并按常规分隔符判定
                in_ipv6_bracket = false;
            }
            if matches!(ch, '/' | '?' | '#') {
                in_authority = false;
                continue;
            }
        }
        if is_url_delimiter(ch) {
            return idx;
        }
    }

    tail.len()
}

/// 对任意错误/诊断文本做凭据与 URL 查询串脱敏：
/// 1) `scheme://user:pass@host` → `scheme://***@host`；
/// 2) `http(s)://host/path?sig=...#frag` → `http(s)://host/path`。
pub fn sanitize_error_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut cursor = 0;

    while let Some(rel) = raw[cursor..].find("://") {
        let scheme_end = cursor + rel;
        let scheme_start = raw[cursor..scheme_end]
            .char_indices()
            .rev()
            .find(|(_, ch)| !(ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.')))
            .map_or(cursor, |(idx, ch)| cursor + idx + ch.len_utf8());
        let scheme = &raw[scheme_start..scheme_end];

        if scheme.is_empty() || !scheme.as_bytes()[0].is_ascii_alphabetic() {
            let next_pos = scheme_end + 3;
            out.push_str(&raw[cursor..next_pos]);
            cursor = next_pos;
            continue;
        }

        // 先抄入 URL 之前的普通文本以及 `scheme://`
        let after_sep = scheme_end + 3;
        out.push_str(&raw[cursor..after_sep]);

        // 扫描整段 URL（直到空白或标点分隔符，保留 authority 内的 IPv6 `[...]`）
        let url_tail = &raw[after_sep..];
        let url_len = find_url_end(url_tail);
        let url_body = &url_tail[..url_len];

        // 拆分 authority 与 path/query/fragment
        let authority_end = url_body
            .find(['/', '?', '#'])
            .unwrap_or(url_body.len());
        let authority = &url_body[..authority_end];
        let remainder = &url_body[authority_end..];

        // 脱敏 authority 中的 userinfo（保留最后一个 `@` 之后的 host[:port]）
        if let Some(at_pos) = authority.rfind('@') {
            out.push_str("***@");
            out.push_str(&authority[at_pos + 1..]);
        } else {
            out.push_str(authority);
        }

        // 剥离 remainder 中的 `?query` 与 `#fragment`，保留纯 path
        let path_end = remainder.find(['?', '#']).unwrap_or(remainder.len());
        out.push_str(&remainder[..path_end]);

        cursor = after_sep + url_len;
    }

    out.push_str(&raw[cursor..]);
    out
}

/// 将位于当前用户主目录下的路径缩写为 `~`，降低粘贴诊断日志时暴露系统用户名的风险。
pub fn sanitize_path_for_display(path: &Path) -> String {
    let home = std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|value| !value.is_empty()));

    if let Some(home_dir) = home {
        let home_path = Path::new(&home_dir);
        if let Ok(stripped) = path.strip_prefix(home_path) {
            if stripped.as_os_str().is_empty() {
                return "~".to_string();
            }
            return format!("~{}{}", std::path::MAIN_SEPARATOR, stripped.display());
        }
    }

    path.display().to_string()
}
