//! `pony update` 更新内容（Release Notes）拉取、清洗与终端摘要渲染。
//!
//! 兼容性与安全不变量：
//! - MinIO 镜像侧通过独立文件 `notes/pony-cli-<X.Y.Z>.md` 分发，**绝不改动** `pony-cli-latest.json`
//!   schema（避免破坏旧版 `scripts/install.sh` 的严格顶层字段白名单）；
//! - 拉取采用 3s 短超时 + 64 KiB 体积硬上限，失败静默降级返回 `None`，绝不阻断更新主流程；
//! - 输出到终端前强制剥离 ANSI 转义序列与控制字符，防止远端文本污染或劫持终端显示。

use std::time::Duration;

use futures_util::StreamExt;

use super::{get_following_redirects, parse_semver_triple, UpdateConfig};

/// MinIO 独立更新说明文件的拉取总预算（短超时，失败静默降级）。
const NOTES_FETCH_TIMEOUT: Duration = Duration::from_secs(3);

/// 更新说明文本硬上限：64 KiB，防止异常大响应耗尽内存或刷屏终端。
const MAX_RELEASE_NOTES_BYTES: usize = 64 * 1024;

/// 终端摘要默认最多展示的条目数。
pub const DEFAULT_MAX_SUMMARY_ITEMS: usize = 8;

/// 剥离 ANSI 转义序列（CSI / OSC / ESC 单字符序列）与除 `\n` / `\t` 外的控制字符。
pub fn strip_ansi_and_control(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut clean = String::with_capacity(raw.len());
    let mut idx = 0;

    while idx < bytes.len() {
        let byte = bytes[idx];
        if byte == 0x1b {
            idx += 1;
            if idx >= bytes.len() {
                break;
            }
            match bytes[idx] {
                // CSI: ESC [ ... <final byte 0x40..=0x7E>
                b'[' => {
                    idx += 1;
                    while idx < bytes.len() {
                        let b = bytes[idx];
                        idx += 1;
                        if (0x40..=0x7e).contains(&b) {
                            break;
                        }
                    }
                }
                // OSC: ESC ] ... (BEL | ESC \)
                b']' => {
                    idx += 1;
                    while idx < bytes.len() {
                        let b = bytes[idx];
                        if b == 0x07 {
                            idx += 1;
                            break;
                        }
                        if b == 0x1b && idx + 1 < bytes.len() && bytes[idx + 1] == b'\\' {
                            idx += 2;
                            break;
                        }
                        idx += 1;
                    }
                }
                // 其他 ESC 序列（ECMA-48 nF 中间字节 0x20..=0x2F + 终结字节 0x30..=0x7E，
                // 或单字节 Fe/Fp/Fs 终结字节 0x30..=0x7E）；仅消费 ASCII 转义字节，
                // 若后跟多字节 UTF-8 或控制字符则仅剥离 ESC 本身，确保 idx 始终位于 UTF-8 字符边界。
                0x20..=0x2f => {
                    while idx < bytes.len() && (0x20..=0x2f).contains(&bytes[idx]) {
                        idx += 1;
                    }
                    if idx < bytes.len() && (0x30..=0x7e).contains(&bytes[idx]) {
                        idx += 1;
                    }
                }
                0x30..=0x7e => {
                    idx += 1;
                }
                _ => {}
            }
            continue;
        }

        if byte == b'\r' {
            if idx + 1 < bytes.len() && bytes[idx + 1] == b'\n' {
                idx += 2;
            } else {
                idx += 1;
            }
            clean.push('\n');
            continue;
        }

        let Some(ch) = raw[idx..].chars().next() else {
            break;
        };
        idx += ch.len_utf8();
        if !ch.is_control() || matches!(ch, '\n' | '\t') {
            clean.push(ch);
        }
    }

    clean.trim().to_string()
}

/// 裁剪并清洗不可信更新说明文本；空白返回 `None`。
pub(super) fn sanitize_release_notes(raw: &str) -> Option<String> {
    let bounded = truncate_utf8_bytes(raw, MAX_RELEASE_NOTES_BYTES);
    let cleaned = strip_ansi_and_control(bounded);
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

fn truncate_utf8_bytes(raw: &str, max_bytes: usize) -> &str {
    if raw.len() <= max_bytes {
        return raw;
    }
    let mut end = max_bytes;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    &raw[..end]
}

/// 从 MinIO 镜像最佳努力拉取 `{mirror_base}/notes/pony-cli-<X.Y.Z>.md`。
/// 任何网络、超时、404 或白名单拒绝均静默返回 `None`，绝不阻断更新主流程。
pub(super) async fn fetch_mirror_release_notes(
    config: &UpdateConfig,
    mirror_base: &str,
    version: &str,
) -> Option<String> {
    let (major, minor, patch) = parse_semver_triple(version)?;
    let url = format!(
        "{}/notes/pony-cli-{major}.{minor}.{patch}.md",
        mirror_base.trim_end_matches('/')
    );
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(config.user_agent.clone())
        .connect_timeout(NOTES_FETCH_TIMEOUT)
        .timeout(NOTES_FETCH_TIMEOUT)
        .build()
        .ok()?;

    let fetch_future = async {
        let response = get_following_redirects(&client, &url, config, Some("text/markdown, text/plain")).await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        let mut buf = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.ok()?;
            let remaining = MAX_RELEASE_NOTES_BYTES.saturating_sub(buf.len());
            if remaining == 0 {
                break;
            }
            let take = chunk.len().min(remaining);
            buf.extend_from_slice(&chunk[..take]);
            if buf.len() >= MAX_RELEASE_NOTES_BYTES {
                break;
            }
        }
        let text = String::from_utf8_lossy(&buf);
        sanitize_release_notes(&text)
    };

    tokio::time::timeout(NOTES_FETCH_TIMEOUT, fetch_future)
        .await
        .ok()
        .flatten()
}

struct ParsedSection {
    label: String,
    priority: bool,
    items: Vec<String>,
}

fn classify_heading(raw_heading: &str) -> (String, bool) {
    let lower = raw_heading.to_ascii_lowercase();
    if lower.contains("feature") || raw_heading.contains("新功能") {
        return ("新功能".to_string(), true);
    }
    if lower.contains("bug fix") || lower.contains("fixes") || raw_heading.contains("修复") {
        return ("修复".to_string(), true);
    }
    if lower.contains("performance") || raw_heading.contains("性能") {
        return ("性能".to_string(), true);
    }
    if lower.contains("doc") || raw_heading.contains("文档") {
        return ("文档".to_string(), false);
    }
    if lower.contains("maintenance") || raw_heading.contains("维护") {
        return ("维护".to_string(), false);
    }
    let clean = raw_heading.trim().to_string();
    (if clean.is_empty() { "变更".to_string() } else { clean }, true)
}

/// 还原 `scripts/release-notes.mjs` 的 markdown 转义（`\#` / `` \` `` / `\\`）并清理末尾短 SHA。
fn clean_bullet_text(raw: &str) -> String {
    let mut unescaped = String::with_capacity(raw.len());
    let mut chars = raw.trim().chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(&next) = chars.peek() {
                if matches!(next, '#' | '`' | '\\') {
                    unescaped.push(next);
                    chars.next();
                    continue;
                }
            }
        }
        unescaped.push(ch);
    }
    strip_trailing_commit_sha(unescaped.trim()).to_string()
}

fn strip_trailing_commit_sha(text: &str) -> &str {
    let Some(stripped_end) = text.strip_suffix("])") else {
        return text;
    };
    let Some(marker) = stripped_end.rfind(" ([") else {
        return text;
    };
    let sha = &stripped_end[marker + 3..];
    if sha.len() >= 7 && sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        stripped_end[..marker].trim_end()
    } else {
        text
    }
}

fn is_multi_version_jump(previous_version: &str, latest_version: &str) -> bool {
    let Some((prev_maj, prev_min, prev_patch)) = parse_semver_triple(previous_version) else {
        return false;
    };
    let Some((lat_maj, lat_min, lat_patch)) = parse_semver_triple(latest_version) else {
        return false;
    };
    if (lat_maj, lat_min, lat_patch) <= (prev_maj, prev_min, prev_patch) {
        return false;
    }
    lat_maj != prev_maj || lat_min != prev_min || lat_patch.saturating_sub(prev_patch) > 1
}

/// 将 Markdown 更新说明渲染为精简、安全的终端摘要（优先展示新功能/修复/性能，避免刷屏）。
pub fn format_release_notes_summary(
    raw_notes: &str,
    previous_version: &str,
    latest_version: &str,
    repo: &str,
    max_items: usize,
) -> Option<String> {
    let cleaned = sanitize_release_notes(raw_notes)?;
    if max_items == 0 {
        return None;
    }

    let mut sections: Vec<ParsedSection> = Vec::new();
    let mut fallback_lines: Vec<String> = Vec::new();
    let mut current_idx: Option<usize> = None;

    for raw_line in cleaned.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(heading) = line.strip_prefix("## ") {
            let (label, priority) = classify_heading(heading);
            sections.push(ParsedSection {
                label,
                priority,
                items: Vec::new(),
            });
            current_idx = Some(sections.len() - 1);
            continue;
        }
        if line.starts_with("# ") {
            continue;
        }
        let bullet = line.strip_prefix("- ").or_else(|| line.strip_prefix("* "));
        if let Some(item_raw) = bullet {
            let item = clean_bullet_text(item_raw);
            if item.is_empty() {
                continue;
            }
            let idx = if let Some(idx) = current_idx {
                idx
            } else {
                sections.push(ParsedSection {
                    label: "主要变更".to_string(),
                    priority: true,
                    items: Vec::new(),
                });
                let created = sections.len() - 1;
                current_idx = Some(created);
                created
            };
            sections[idx].items.push(item);
        } else {
            let plain = clean_bullet_text(line);
            if !plain.is_empty() {
                fallback_lines.push(plain);
            }
        }
    }

    let total_bullets: usize = sections.iter().map(|s| s.items.len()).sum();
    let multi_jump = is_multi_version_jump(previous_version, latest_version);
    let header = if multi_jump {
        format!("更新内容（最新一版 v{latest_version} 主要变更）：")
    } else {
        format!("更新内容（v{latest_version}）：")
    };

    let mut out_lines = vec![header];
    let mut shown = 0usize;

    if total_bullets > 0 {
        let has_priority = sections.iter().any(|s| s.priority && !s.items.is_empty());
        for section in &sections {
            if section.items.is_empty() {
                continue;
            }
            if has_priority && !section.priority {
                continue;
            }
            if shown >= max_items {
                break;
            }
            let budget = max_items - shown;
            let take = section.items.len().min(budget);
            out_lines.push(format!("  [{}]", section.label));
            for item in section.items.iter().take(take) {
                out_lines.push(format!("  - {item}"));
            }
            shown += take;
        }
        let remaining = total_bullets.saturating_sub(shown);
        if remaining > 0 {
            out_lines.push(format!(
                "  … 其余 {remaining} 项变更见 https://github.com/{repo}/releases"
            ));
        } else if multi_jump {
            out_lines.push(format!(
                "  完整历史变更见 https://github.com/{repo}/releases"
            ));
        }
    } else if !fallback_lines.is_empty() {
        let take = fallback_lines.len().min(max_items);
        for item in fallback_lines.iter().take(take) {
            out_lines.push(format!("  - {item}"));
        }
        let remaining = fallback_lines.len().saturating_sub(take);
        if remaining > 0 {
            out_lines.push(format!(
                "  … 其余 {remaining} 行内容见 https://github.com/{repo}/releases"
            ));
        } else if multi_jump {
            out_lines.push(format!(
                "  完整历史变更见 https://github.com/{repo}/releases"
            ));
        }
    } else {
        return None;
    }

    Some(out_lines.join("\n"))
}
