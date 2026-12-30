//! TUI `@` 提及子系统（Phase 1：`@` 文件引用；Phase 2：Bots/Team `@` 队员消歧）。
//!
//! 职责边界：
//! - 触发检测：判定当前光标是否处于有效的 `@query` 提及区间（排除邮箱与 `\@` 转义）；
//! - 结构化区间：维护 `MentionSpan` 的插入/删除字符偏移（CJK 安全，与 `collapsed_pastes` 同源语义）；
//! - 浮层状态：维护当前候选列表、高亮游标与一次性 Esc 抑制；
//! - 提交转换：在 Phase 1 整理 `<referenced_files>` 规范路径清单与 `\@` 反转义。

pub mod index;
pub mod render;
pub mod resolve;
mod state_ops;

use std::path::Path;

pub use index::{FileEntry, WorkspaceFileIndex, is_safe_workspace_rel_path, normalize_rel_path_str};
pub use resolve::{
    ResolvedSubmission, TeammateCandidateInfo, build_grouped_candidates,
    format_teammate_routed_body, resolve_submission_mentions,
};

/// 浮层单次展示的候选上限。
pub const MENTION_MAX_CANDIDATES: usize = 24;

/// 结构化 `@` 提及类型。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MentionKind {
    /// 工作区文件或目录（统一 `/` 分隔的相对路径，目录末尾带 `/`）。
    File(String),
    /// Agent Team / Bots 队员（归一化后的 target 名称，Phase 2 启用路由）。
    Teammate(String),
}

/// 输入框内已确认的结构化 `@` 引用区间（字符偏移，半开 `[start_char, end_char)`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MentionSpan {
    pub start_char: usize,
    pub end_char: usize,
    pub kind: MentionKind,
    /// 插入到 `input_buffer` 中的字面文本（例如 `@src/main.rs`、`@docs/`、`@./Makefile`）。
    pub literal: String,
}

/// 补全浮层的分组类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MentionGroup {
    Teammate,
    File,
}

/// 补全浮层中的单条候选。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MentionCandidate {
    pub group: MentionGroup,
    pub kind: MentionKind,
    /// 主标签（如文件名或 `@target`）。
    pub title: String,
    /// 次级说明（如相对路径或队友角色/状态）。
    pub subtitle: String,
}

impl MentionCandidate {
    pub fn from_file(entry: &FileEntry) -> Self {
        let subtitle = if entry.rel_path == entry.file_name
            || entry.rel_path.trim_end_matches('/') == entry.file_name
        {
            if entry.is_dir {
                "目录".to_string()
            } else {
                "根目录".to_string()
            }
        } else {
            entry.rel_path.clone()
        };
        Self {
            group: MentionGroup::File,
            kind: MentionKind::File(entry.rel_path.clone()),
            title: if entry.is_dir {
                format!("{}/", entry.file_name)
            } else {
                entry.file_name.clone()
            },
            subtitle,
        }
    }

    /// 生成上屏到 `input_buffer` 的字面文本（遵循同名互斥约定）。
    ///
    /// - 目录：强制尾斜杠 `@docs/`
    /// - 根目录无后缀文件：前缀 `./`（`@./Makefile`），与裸队友名互斥
    /// - 含空格路径：双引号包裹 `@"a b.txt"`
    /// - 队友：裸名 `@target`
    pub fn format_insert_literal(&self) -> String {
        match &self.kind {
            MentionKind::Teammate(target) => format!("@{target}"),
            MentionKind::File(rel) => format_file_mention_literal(rel),
        }
    }
}

/// 格式化文件引用上屏字面量。
pub fn format_file_mention_literal(rel: &str) -> String {
    let normalized = normalize_rel_path_str(rel);
    let needs_dot_slash = !normalized.contains('/') && !normalized.contains('.');
    let body = if needs_dot_slash {
        format!("./{normalized}")
    } else {
        normalized
    };
    if body.chars().any(char::is_whitespace) {
        format!("@\"{body}\"")
    } else {
        format!("@{body}")
    }
}

/// 当前光标命中的 `@` 触发上下文。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MentionTrigger {
    /// `@` 字符在 `input_buffer` 中的字符索引。
    pub at_char: usize,
    /// 当前光标在 `input_buffer` 中的字符索引（`>= at_char + 1`）。
    pub cursor_char: usize,
    /// `@` 后到光标之间的查询子串。
    pub query: String,
}

/// `@` 补全浮层的运行时 UI 状态。
#[derive(Debug, Clone, Default)]
pub struct MentionPopupState {
    pub active_trigger: Option<MentionTrigger>,
    pub candidates: Vec<MentionCandidate>,
    pub selected_index: usize,
    /// 用户按 Esc 显式关闭某次触发时记住其 `at_char`，避免同位置继续弹出。
    pub dismissed_at_char: Option<usize>,
    /// 上次填充候选时对应的工作区索引版本，用于后台索引完成后自动刷新。
    pub last_index_version: u64,
    /// 测试注入的活跃队友覆盖列表（生产环境恒为 `None`，实时读取当前宿主会话名册）。
    pub teammates_override: Option<Vec<TeammateCandidateInfo>>,
}

impl MentionPopupState {
    pub fn is_active(&self) -> bool {
        self.active_trigger.is_some()
    }

    pub fn clear(&mut self) {
        self.active_trigger = None;
        self.candidates.clear();
        self.selected_index = 0;
        self.dismissed_at_char = None;
    }

    pub fn dismiss(&mut self) {
        if let Some(trigger) = self.active_trigger.take() {
            self.dismissed_at_char = Some(trigger.at_char);
        }
        self.candidates.clear();
        self.selected_index = 0;
    }

    pub fn move_up(&mut self) {
        if self.selected_index > 0 {
            self.selected_index -= 1;
        }
    }

    pub fn move_down(&mut self) {
        if self.selected_index + 1 < self.candidates.len() {
            self.selected_index += 1;
        }
    }

    pub fn selected_candidate(&self) -> Option<&MentionCandidate> {
        if self.candidates.is_empty() {
            return None;
        }
        let idx = self.selected_index.min(self.candidates.len() - 1);
        self.candidates.get(idx)
    }
}

/// 检测 `input` 与 `cursor_char` 当前是否处于有效的 `@` 补全触发区间。
///
/// 边界规则：
/// - 处于斜杠命令前缀（输入以 `/` 开头且无空格）时不触发；
/// - `@` 必须在行首或紧跟空白/左括号/标点之后（排除邮箱 `a@b.com`）；
/// - `@` 前紧跟奇数个 `\` 时视为转义 `\@`，不触发；
/// - `@` 到光标之间不得包含空白字符；
/// - 若 `@` 属于已确认的 `MentionSpan` 内部，不重复触发。
pub fn detect_mention_trigger(
    input: &str,
    cursor_char: usize,
    existing_spans: &[MentionSpan],
) -> Option<MentionTrigger> {
    if input.starts_with('/') && !input.contains(char::is_whitespace) {
        return None;
    }
    let chars: Vec<char> = input.chars().collect();
    let cursor = cursor_char.min(chars.len());
    if cursor == 0 {
        return None;
    }

    // 从光标向左扫过连续非空白字符，定位最近的 `@`。
    let mut i = cursor;
    let mut found_at = None;
    while i > 0 {
        i -= 1;
        let ch = chars[i];
        if ch.is_whitespace() {
            break;
        }
        if ch == '@' {
            found_at = Some(i);
            break;
        }
    }

    let at_char = found_at?;

    // 检查前置转义反斜杠数量：奇数个 `\` 表示 `\@` 转义，不触发。
    let mut backslashes = 0usize;
    let mut j = at_char;
    while j > 0 && chars[j - 1] == '\\' {
        backslashes += 1;
        j -= 1;
    }
    if backslashes % 2 == 1 {
        return None;
    }

    // 检查 `@` 左侧边界：行首、空白、常见分隔/开引号标点允许触发；字母数字（如邮箱）不触发。
    if at_char > 0 && !is_valid_mention_prefix(chars[at_char - 1]) {
        return None;
    }

    // 已确认的 MentionSpan 范围内不重复弹浮层。
    if existing_spans
        .iter()
        .any(|span| at_char >= span.start_char && at_char < span.end_char)
    {
        return None;
    }

    let query: String = chars[at_char + 1..cursor].iter().collect();
    Some(MentionTrigger {
        at_char,
        cursor_char: cursor,
        query,
    })
}

pub(super) fn is_valid_mention_prefix(prev: char) -> bool {
    prev.is_whitespace()
        || matches!(
            prev,
            '(' | '['
                | '{'
                | '"'
                | '\''
                | ','
                | ';'
                | ':'
                | '（'
                | '【'
                | '「'
                | '，'
                | '；'
                | '：'
                | '、'
        )
}

/// 在字符位置 `at_char` 插入 `delta` 个字符后同步更新 `MentionSpan` 偏移。
/// 若插入点落在某 span 内部，则该 span 失效移除（用户正在改写已确认的引用）。
pub fn shift_spans_on_insert(spans: &mut Vec<MentionSpan>, at_char: usize, delta: usize) {
    if delta == 0 {
        return;
    }
    spans.retain(|span| !(at_char > span.start_char && at_char < span.end_char));
    for span in spans.iter_mut() {
        if span.start_char >= at_char {
            span.start_char += delta;
            span.end_char += delta;
        }
    }
}

/// 删除半开区间 `[del_start, del_end)` 后同步更新 `MentionSpan` 偏移。
/// 与删除区间重叠的 span 失效移除，右侧 span 左移。
pub fn shift_spans_on_delete(spans: &mut Vec<MentionSpan>, del_start: usize, del_end: usize) {
    if del_start >= del_end {
        return;
    }
    let delta = del_end - del_start;
    spans.retain(|span| span.end_char <= del_start || span.start_char >= del_end);
    for span in spans.iter_mut() {
        if span.start_char >= del_end {
            span.start_char -= delta;
            span.end_char -= delta;
        }
    }
}

/// 按连续反斜杠奇偶性反转义 `\@` 为字面量 `@`（奇数个 `\` 后接 `@` 剥离一个转义反斜杠；偶数个 `\` 保持原样）。
pub fn unescape_at_mentions(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\' {
            let start = i;
            while i < chars.len() && chars[i] == '\\' {
                i += 1;
            }
            let count = i - start;
            if i < chars.len() && chars[i] == '@' && count % 2 == 1 {
                for _ in 0..count - 1 {
                    out.push('\\');
                }
                out.push('@');
                i += 1;
            } else {
                for _ in 0..count {
                    out.push('\\');
                }
            }
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

/// 从已确认的 `MentionSpan` 与手打文本中提取去重且有序的工作区相对路径清单。
pub fn collect_referenced_files(
    input: &str,
    spans: &[MentionSpan],
    workspace_root: &Path,
) -> Vec<String> {
    resolve_submission_mentions(input, spans, &[], workspace_root).file_refs
}

/// 提取文本中所有未转义且位于合法前缀边界后的 `@token`（不含前导 `@`）。
pub fn extract_hand_typed_at_tokens(input: &str) -> Vec<String> {
    let chars: Vec<char> = input.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '@' {
            let mut backslashes = 0usize;
            let mut j = i;
            while j > 0 && chars[j - 1] == '\\' {
                backslashes += 1;
                j -= 1;
            }
            let valid_boundary = i == 0 || is_valid_mention_prefix(chars[i - 1]);
            if backslashes.is_multiple_of(2) && valid_boundary {
                let start = i + 1;
                if start < chars.len() && chars[start] == '"' {
                    // 引号包裹路径：@"path with space.txt"
                    let mut end = start + 1;
                    while end < chars.len() && chars[end] != '"' {
                        end += 1;
                    }
                    if end < chars.len() && end > start + 1 {
                        let tok: String = chars[start + 1..end].iter().collect();
                        tokens.push(tok);
                        i = end + 1;
                        continue;
                    }
                } else {
                    let mut end = start;
                    while end < chars.len() && !is_token_terminator(chars[end]) {
                        end += 1;
                    }
                    if end > start {
                        let tok: String = chars[start..end].iter().collect();
                        tokens.push(tok);
                        i = end;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    tokens
}

pub(super) fn is_token_terminator(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            ')' | ']' | '}' | ',' | ';' | '）' | '】' | '」' | '，' | '、' | '；' | '：' | '。' | '？' | '！'
        )
}

/// Phase 1 提交入口：将 `@` 文件引用整理为 `<referenced_files>` 元数据块附于模型提示词末尾，
/// 同时把干净的反转义原文作为 `display_message`；若无引用且无转义则返回原串与 `None`（字节等价）。
pub fn apply_file_mentions_to_prompt(
    input: &str,
    spans: &[MentionSpan],
    workspace_root: &Path,
) -> (String, Option<String>) {
    let resolved = resolve_submission_mentions(input, spans, &[], workspace_root);
    (resolved.prompt, resolved.display_message)
}
