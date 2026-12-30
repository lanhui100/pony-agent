//! Phase 2：Bots / Team 模式下 `@队员` 与 `@文件` 的分组补全、四层消歧与路由拆分。
//!
//! 四层确定性消歧优先级：
//! 1. 显式前缀：`@bot:<name>` 强制队友、`@file:<path>` 强制文件；
//! 2. 结构化 `MentionSpan`：浮层选中时即锁定 `MentionKind::Teammate` / `MentionKind::File`，提交时零歧义；
//! 3. 路径形态与位置校验：含 `/`、`\`、`.` 或双引号包裹判为文件；位于消息开头的连续裸 `@<name>` 且命中当前宿主活跃队友名册判为路由目标；
//! 4. 同名硬冲突互斥：目录补全强制尾斜杠 `@docs/`、根目录无后缀文件补 `./`（`@./Makefile`），队友始终为裸名 `@docs`。

use std::collections::BTreeSet;
use std::path::Path;

use pony_agent_core::agent::orchestration::normalize_target;

use super::{
    MENTION_MAX_CANDIDATES, MentionCandidate, MentionGroup, MentionKind, MentionSpan,
    WorkspaceFileIndex, is_safe_workspace_rel_path, unescape_at_mentions,
};

/// 补全浮层展示用的队友摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeammateCandidateInfo {
    pub target: String,
    pub role: String,
    pub status: String,
}

/// 提交解析后的结构化路由与上下文结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSubmission {
    /// 定向投递的队友 target 列表（按出现顺序去重）。非空时走队友消息路由。
    pub route_targets: Vec<String>,
    /// 工作区相对路径列表（按出现顺序去重，均经 fail-closed 路径安全校验）。
    pub file_refs: Vec<String>,
    /// 最终提示词正文（已反转义 `\@`，有文件引用时附 `<referenced_files>`）。
    pub prompt: String,
    /// 持久化展示文本（仅当 `prompt` 附加了 `<referenced_files>` 时为 `Some(cleaned)`）。
    pub display_message: Option<String>,
    /// 实时聊天泡展示文本（已反转义 `\@`）。
    pub bubble_text: String,
    /// 原始未反转义提交文本（供路由正文剥离在反转义前判定转义 `\@`）。
    pub raw_input: String,
}

/// 为 `@` 补全浮层构建分组候选列表（有活跃队友时 `Team / Bots` 置顶，`Files` 在下）。
pub fn build_grouped_candidates(
    raw_query: &str,
    teammates: &[TeammateCandidateInfo],
    file_index: &WorkspaceFileIndex,
) -> Vec<MentionCandidate> {
    let query = raw_query.trim();

    // 显式 `@bot:` 仅搜队友
    if let Some(bot_q) = query.strip_prefix("bot:") {
        return filter_teammates(teammates, bot_q)
            .into_iter()
            .take(MENTION_MAX_CANDIDATES)
            .collect();
    }

    // 显式 `@file:` 或路径形态（含 `/` 或 `.`）立即收敛为纯文件
    if let Some(file_q) = query.strip_prefix("file:") {
        return file_index
            .search(file_q, MENTION_MAX_CANDIDATES)
            .iter()
            .map(MentionCandidate::from_file)
            .collect();
    }
    if query.contains('/') || query.contains('\\') || query.contains('.') {
        return file_index
            .search(query, MENTION_MAX_CANDIDATES)
            .iter()
            .map(MentionCandidate::from_file)
            .collect();
    }

    // 默认混合视图：存在活跃队友时 Team / Bots 置顶，余量给 Files
    let mut out = filter_teammates(teammates, query);
    let file_budget = MENTION_MAX_CANDIDATES.saturating_sub(out.len());
    if file_budget > 0 {
        out.extend(
            file_index
                .search(query, file_budget)
                .iter()
                .map(MentionCandidate::from_file),
        );
    }
    out
}

fn filter_teammates(teammates: &[TeammateCandidateInfo], query: &str) -> Vec<MentionCandidate> {
    let q_lower = query.trim().to_lowercase();
    let mut scored: Vec<(i32, &TeammateCandidateInfo)> = teammates
        .iter()
        .filter(|tm| !tm.target.is_empty() && !tm.target.eq_ignore_ascii_case("lead"))
        .filter_map(|tm| {
            let t_lower = tm.target.to_lowercase();
            let r_lower = tm.role.to_lowercase();
            let score = if q_lower.is_empty() {
                100
            } else if t_lower == q_lower {
                1000
            } else if t_lower.starts_with(&q_lower) {
                800
            } else if t_lower.contains(&q_lower) {
                600
            } else if r_lower.contains(&q_lower) {
                400
            } else {
                return None;
            };
            Some((score, tm))
        })
        .collect();

    scored.sort_by(|(sa, a), (sb, b)| sb.cmp(sa).then_with(|| a.target.cmp(&b.target)));
    scored
        .into_iter()
        .map(|(_, tm)| MentionCandidate {
            group: MentionGroup::Teammate,
            kind: MentionKind::Teammate(tm.target.clone()),
            title: format!("@{}", tm.target),
            subtitle: if tm.role.is_empty() || tm.role.eq_ignore_ascii_case("teammate") {
                tm.status.clone()
            } else if tm.status.is_empty() {
                tm.role.clone()
            } else {
                format!("{} · {}", tm.role, tm.status)
            },
        })
        .collect()
}

/// 扫描文本中未转义且位于合法边界后的 `@token`（携带字符范围与是否位于消息开头路由区）。
#[derive(Debug, Clone)]
struct ScannedAtToken {
    start_char: usize,
    end_char: usize,
    raw_token: String,
    is_quoted: bool,
    in_leading_zone: bool,
}

fn scan_at_tokens(input: &str) -> Vec<ScannedAtToken> {
    let chars: Vec<char> = input.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    let mut still_leading = true;

    while i < chars.len() {
        if chars[i].is_whitespace() {
            i += 1;
            continue;
        }
        if still_leading && !tokens.is_empty() && is_leading_mention_sep(chars[i]) {
            i += 1;
            continue;
        }
        if chars[i] == '@' {
            let mut backslashes = 0usize;
            let mut j = i;
            while j > 0 && chars[j - 1] == '\\' {
                backslashes += 1;
                j -= 1;
            }
            let valid_boundary = i == 0 || super::is_valid_mention_prefix(chars[i - 1]);
            if backslashes.is_multiple_of(2) && valid_boundary {
                let start = i + 1;
                if start < chars.len() && chars[start] == '"' {
                    let mut end = start + 1;
                    while end < chars.len() && chars[end] != '"' {
                        end += 1;
                    }
                    if end < chars.len() && end > start + 1 {
                        let raw_token: String = chars[start + 1..end].iter().collect();
                        tokens.push(ScannedAtToken {
                            start_char: i,
                            end_char: end + 1,
                            raw_token,
                            is_quoted: true,
                            in_leading_zone: still_leading,
                        });
                        // 引号包裹路径不是队友路由，终止行首连续路由区
                        still_leading = false;
                        i = end + 1;
                        continue;
                    }
                } else {
                    let mut end = start;
                    while end < chars.len() && !super::is_token_terminator(chars[end]) {
                        end += 1;
                    }
                    while end > start && chars[end - 1] == ':' {
                        end -= 1;
                    }
                    if end > start {
                        let raw_token: String = chars[start..end].iter().collect();
                        let looks_like_path = !raw_token.starts_with("bot:")
                            && (raw_token.contains('/')
                                || raw_token.contains('\\')
                                || raw_token.contains('.')
                                || raw_token.starts_with("file:"));
                        let in_leading_zone = still_leading && !looks_like_path;
                        if looks_like_path {
                            still_leading = false;
                        }
                        tokens.push(ScannedAtToken {
                            start_char: i,
                            end_char: end,
                            raw_token,
                            is_quoted: false,
                            in_leading_zone,
                        });
                        i = end;
                        continue;
                    }
                }
            }
        }
        // 遇到非 `@` 正文即离开行首路由区
        still_leading = false;
        i += 1;
    }

    tokens
}

/// 按四层消歧规则解析整条提交消息，分离 `route_targets` 与 `file_refs`。
pub fn resolve_submission_mentions(
    raw_input: &str,
    spans: &[MentionSpan],
    active_teammates: &[String],
    workspace_root: &Path,
) -> ResolvedSubmission {
    let roster_set: BTreeSet<String> = active_teammates
        .iter()
        .map(|t| normalize_target(t))
        .filter(|t| !t.is_empty() && t != "lead")
        .collect();

    let mut seen_targets = BTreeSet::new();
    let mut route_targets = Vec::new();
    let mut seen_files = BTreeSet::new();
    let mut file_refs = Vec::new();

    // 第 2 层：优先消费结构化 MentionSpan（补全选中的，零歧义）
    for span in spans {
        match &span.kind {
            MentionKind::Teammate(target) => {
                let norm = normalize_target(target);
                if roster_set.contains(&norm) && seen_targets.insert(norm.clone()) {
                    route_targets.push(norm);
                }
            }
            MentionKind::File(rel) => {
                if let Some(safe) = is_safe_workspace_rel_path(workspace_root, rel) {
                    if seen_files.insert(safe.clone()) {
                        file_refs.push(safe);
                    }
                }
            }
        }
    }

    // 第 1 / 3 / 4 层：手打/粘贴的未覆盖 `@token` 兜底解析
    for tok in scan_at_tokens(raw_input) {
        let covered_by_span = spans
            .iter()
            .any(|s| tok.start_char >= s.start_char && tok.end_char <= s.end_char);
        if covered_by_span {
            continue;
        }

        // 1) 显式前缀优先
        if let Some(bot_name) = tok.raw_token.strip_prefix("bot:") {
            let norm = normalize_target(bot_name);
            if roster_set.contains(&norm) && seen_targets.insert(norm.clone()) {
                route_targets.push(norm);
            }
            continue;
        }
        if let Some(file_path) = tok.raw_token.strip_prefix("file:") {
            if let Some(safe) = is_safe_workspace_rel_path(workspace_root, file_path) {
                if seen_files.insert(safe.clone()) {
                    file_refs.push(safe);
                }
            }
            continue;
        }

        // 2) 引号包裹或路径形态（含 `/` / `\` / `.`）一律判为文件
        if tok.is_quoted
            || tok.raw_token.contains('/')
            || tok.raw_token.contains('\\')
            || tok.raw_token.contains('.')
        {
            if let Some(safe) = is_safe_workspace_rel_path(workspace_root, &tok.raw_token) {
                if seen_files.insert(safe.clone()) {
                    file_refs.push(safe);
                }
            }
            continue;
        }

        // 3) 行首连续区的裸名且精确命中活跃队友名册 → 路由给队友
        let norm = normalize_target(&tok.raw_token);
        if tok.in_leading_zone && roster_set.contains(&norm) {
            if seen_targets.insert(norm.clone()) {
                route_targets.push(norm);
            }
            continue;
        }

        // 4) 其余裸名尝试匹配工作区文件（如无后缀根目录文件）
        if let Some(safe) = is_safe_workspace_rel_path(workspace_root, &tok.raw_token) {
            if seen_files.insert(safe.clone()) {
                file_refs.push(safe);
            }
        }
    }

    let bubble_text = unescape_at_mentions(raw_input);
    let (prompt, display_message) = if file_refs.is_empty() {
        (bubble_text.clone(), None)
    } else {
        (
            append_referenced_files_block(&bubble_text, &file_refs),
            Some(bubble_text.clone()),
        )
    };

    ResolvedSubmission {
        route_targets,
        file_refs,
        prompt,
        display_message,
        bubble_text,
        raw_input: raw_input.to_string(),
    }
}

fn is_leading_mention_sep(ch: char) -> bool {
    matches!(ch, ',' | '，' | '、' | ';' | '；')
}

fn append_referenced_files_block(body: &str, file_refs: &[String]) -> String {
    let safe_refs: Vec<&String> = file_refs
        .iter()
        .filter(|file| !file.chars().any(|ch| ch.is_control() || matches!(ch, '<' | '>')))
        .collect();
    if safe_refs.is_empty() {
        return body.to_string();
    }
    let mut out = String::with_capacity(body.len() + 40 + safe_refs.len() * 24);
    out.push_str(body);
    out.push_str("\n\n<referenced_files>\n");
    for file in safe_refs {
        out.push_str("- ");
        out.push_str(file);
        out.push('\n');
    }
    out.push_str("</referenced_files>");
    out
}

/// 生成投递给队友的纯净消息正文：在未反转义的 `raw_input` 上剥离行首路由 `@target` / `@bot:target`
/// 及分隔标点（绝不误剥转义的 `\@target`），再反转义并附 `<referenced_files>`。
pub fn format_teammate_routed_body(resolved: &ResolvedSubmission) -> String {
    let target_set: BTreeSet<&str> = resolved.route_targets.iter().map(String::as_str).collect();
    let mut rest = resolved.raw_input.trim_start();
    loop {
        let Some(after_at) = rest.strip_prefix('@') else {
            break;
        };
        let after_prefix = after_at.strip_prefix("bot:").unwrap_or(after_at);
        let end = after_prefix
            .find(|c: char| super::is_token_terminator(c) || matches!(c, ':' | '：'))
            .unwrap_or(after_prefix.len());
        let bare = &after_prefix[..end];
        if target_set.contains(normalize_target(bare).as_str()) {
            rest = after_prefix[end..].trim_start_matches(|c: char| {
                c.is_whitespace() || is_leading_mention_sep(c) || matches!(c, ':' | '：')
            });
        } else {
            break;
        }
    }
    let unescaped_rest = unescape_at_mentions(rest);
    let body = if unescaped_rest.trim().is_empty() {
        resolved.bubble_text.trim().to_string()
    } else {
        unescaped_rest
    };
    append_referenced_files_block(&body, &resolved.file_refs)
}
