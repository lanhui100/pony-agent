//! `<system-reminder>` 动态运行时上下文的结构化增量去重（对齐 DeepSeek Harness `RuntimeContextProjection`）。
//!
//! 为什么不能只做整串相等去重：
//! 旧实现仅当整条 `<system-reminder>` 与历史最后一条完全逐字相同时才跳过；只要 `Focus file`、
//! `Todos` 或 `Active goal` 中任一字段变化，就会把长达 ~120 token 的 `Environment: ...` 与所有
//! 未变段落整段重发，造成无谓的未命中增量 token 浪费。
//!
//! 本模块采用纯函数回放模型（零全局可变状态）：
//! 1. 按时间正序回放当前仍保留在 `native_transcript` 中的所有 `<system-reminder>`（压缩/squash 后
//!    旧提醒自然退出回放窗口，下一轮自动重发完整快照）；
//! 2. 将状态段落（Environment / FocusFile / ActiveGoal / Todos / PlanMode / RunGoal / PlannerSkills）
//!    与最新有效状态逐段比对：未变则跳过、变化则仅发变更段、由有变无则发简短清除声明；
//! 3. 一次性提示（图片附注 / 截断提示 / semistable delta）当轮原样发出，下一轮不发清除声明；
//! 4. 所有段落间以 `\n\n` 分隔，段落内部转义 `</system-reminder>` 以防外部路径/待办文本越界闭合标签。

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Value};

use crate::agent::context::VolatileNotes;
use crate::agent::turn_prompt_content::{
    is_system_reminder_message, wrap_system_reminder, SYSTEM_REMINDER_CLOSE, SYSTEM_REMINDER_OPEN,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum StatefulSectionKey {
    Environment,
    ClientSurface,
    ActiveModel,
    FocusFile,
    ActiveGoal,
    Todos,
    ActiveJobs,
    PlanMode,
    AutonomyMode,
    RunGoal,
    PlannerSkills,
    ImageCapability,
}

impl StatefulSectionKey {
    const ALL_PREFIXES: &'static [&'static str] = &[
        "Environment:",
        "Client surface:",
        "Active model:",
        "Focus file:",
        "Active goal:",
        "Todos:",
        "Active background jobs:",
        "Plan mode ",
        "Auto mode ",
        "Run goal:",
        "Available executable skills",
        "supportsImageInput=",
        "This model is marked as image-capable.",
        "The user appears to reference image content",
    ];

    fn classify(section: &str) -> Option<Self> {
        let trimmed = section.trim_start();
        if trimmed.starts_with("Environment:") {
            Some(Self::Environment)
        } else if trimmed.starts_with("Client surface:") {
            Some(Self::ClientSurface)
        } else if trimmed.starts_with("Active model:") {
            Some(Self::ActiveModel)
        } else if trimmed.starts_with("Focus file:") {
            Some(Self::FocusFile)
        } else if trimmed.starts_with("Active goal:") {
            Some(Self::ActiveGoal)
        } else if trimmed.starts_with("Todos:") {
            Some(Self::Todos)
        } else if trimmed.starts_with("Active background jobs:") {
            Some(Self::ActiveJobs)
        } else if trimmed.starts_with("Plan mode ") {
            Some(Self::PlanMode)
        } else if trimmed.starts_with("Auto mode ") {
            Some(Self::AutonomyMode)
        } else if trimmed.starts_with("Run goal:") {
            Some(Self::RunGoal)
        } else if trimmed.starts_with("Available executable skills") {
            Some(Self::PlannerSkills)
        } else if trimmed.starts_with("supportsImageInput=")
            || trimmed.starts_with("This model is marked as image-capable.")
            || trimmed.starts_with("The user appears to reference image content")
        {
            Some(Self::ImageCapability)
        } else {
            None
        }
    }

    fn cleared_marker(self) -> &'static str {
        match self {
            Self::Environment => "Environment: none.",
            Self::ClientSurface => "Client surface: none.",
            Self::ActiveModel => "Active model: none.",
            Self::FocusFile => "Focus file: none.",
            Self::ActiveGoal => "Active goal: none.",
            Self::Todos => "Todos: none.",
            Self::ActiveJobs => "Active background jobs: none.",
            Self::PlanMode => "Plan mode is inactive.",
            Self::AutonomyMode => "Auto mode is inactive.",
            Self::RunGoal => "Run goal: none.",
            Self::PlannerSkills => "Available executable skills: none.",
            Self::ImageCapability => "supportsImageInput=true for this model.",
        }
    }

    fn is_cleared_value(self, section: &str) -> bool {
        section.trim() == self.cleared_marker()
    }
}

fn escape_xml_tag_prefix(text: &str, needle_lowercase_without_gt: &str, skip_len: usize) -> String {
    let lower = text.to_ascii_lowercase();
    if !lower.contains(needle_lowercase_without_gt) {
        return text.to_string();
    }
    let bytes = text.as_bytes();
    let lower_bytes = lower.as_bytes();
    let needle_bytes = needle_lowercase_without_gt.as_bytes();
    let mut out = String::with_capacity(text.len() + 4);
    let mut i = 0;
    while i < bytes.len() {
        if lower_bytes[i..].starts_with(needle_bytes) {
            let after_needle = i + needle_bytes.len();
            // 要求标签名后紧跟 `>`、`/` 或 ASCII 空白，避免误伤 `<system-reminder-foo>` 等其他标签名。
            if after_needle < bytes.len()
                && (bytes[after_needle] == b'>'
                    || bytes[after_needle] == b'/'
                    || bytes[after_needle].is_ascii_whitespace())
            {
                let mut j = after_needle;
                while j < bytes.len() && bytes[j] != b'>' && bytes[j] != b'<' {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'>' {
                    out.push_str("<\\");
                    out.push_str(&text[i + skip_len..=j]);
                    i = j + 1;
                    continue;
                }
            }
        }
        let ch = text[i..].chars().next().expect("valid utf-8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// 大小写无关且容忍属性/空白地转义闭合 XML 标签（如 `</system-reminder>`、`</active_runtime_state>`），
/// 防止不可信路径/命令/待办/目标正文提前闭合外层包装标签。
pub(crate) fn escape_closing_tag(text: &str, needle_lowercase_without_gt: &str) -> String {
    escape_xml_tag_prefix(text, needle_lowercase_without_gt, 2)
}

/// 大小写无关地转义正文中的 `</system-reminder...>` 与 `<system-reminder...>`，防止标签伪造或提前闭合。
pub(crate) fn escape_closing_reminder_tag(text: &str) -> String {
    let closed_escaped = escape_xml_tag_prefix(text, "</system-reminder", 2);
    escape_xml_tag_prefix(&closed_escaped, "<system-reminder", 1)
}

/// 规范化单个段落文本：统一换行、折叠空行（保证 `\n\n` 是无歧义段落边界）并转义闭合标签。
pub(crate) fn normalize_section_text(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let normalized = trimmed.replace("\r\n", "\n").replace('\r', "\n");
    let mut collapsed = String::with_capacity(normalized.len());
    let mut newline_run = 0usize;
    for ch in normalized.chars() {
        if ch == '\n' {
            newline_run += 1;
            if newline_run <= 1 {
                collapsed.push('\n');
            }
        } else {
            newline_run = 0;
            collapsed.push(ch);
        }
    }
    escape_closing_reminder_tag(&collapsed)
}

/// 判断该单段文本是否像历史版本用空格拼接的多段文本：
/// 仅在整条提醒不含 `\n\n` 且以 `Environment:` 开头并夹带其他已知段前缀时触发，
/// 避免现代结构化提醒或用户自由文本（Active goal / Todos / Run goal）内引用前缀名被误伤。
fn looks_like_legacy_space_joined_single_chunk(inner: &str, chunk: &str) -> bool {
    if inner.contains("\n\n") || !chunk.starts_with("Environment:") {
        return false;
    }
    StatefulSectionKey::ALL_PREFIXES
        .iter()
        .skip(1)
        .any(|prefix| chunk.contains(&format!(" {prefix}")))
}

/// 从 `<system-reminder>...</system-reminder>` 中剥离外层标签，返回正文。
fn unwrap_system_reminder(content: &str) -> Option<&str> {
    let trimmed = content.trim();
    if !is_system_reminder_message(trimmed) || !trimmed.ends_with(SYSTEM_REMINDER_CLOSE) {
        return None;
    }
    let after_open = trimmed.strip_prefix(SYSTEM_REMINDER_OPEN)?;
    let inner = after_open.strip_suffix(SYSTEM_REMINDER_CLOSE)?;
    Some(inner.trim())
}

/// 按时间正序回放当前 `native_transcript` 中所有已落盘 `<system-reminder>` 的最新状态段落。
fn replay_prior_stateful_sections(
    native_transcript: &[Value],
) -> BTreeMap<StatefulSectionKey, String> {
    let mut prior_state = BTreeMap::new();

    for msg in native_transcript {
        if msg.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let Some(text) = msg.get("content").and_then(Value::as_str) else {
            continue;
        };
        let Some(inner) = unwrap_system_reminder(text) else {
            continue;
        };
        for raw_chunk in inner.split("\n\n") {
            let chunk = raw_chunk.trim();
            if chunk.is_empty() || looks_like_legacy_space_joined_single_chunk(inner, chunk) {
                continue;
            }
            if let Some(key) = StatefulSectionKey::classify(chunk) {
                if key.is_cleared_value(chunk) {
                    prior_state.remove(&key);
                } else {
                    prior_state.insert(key, chunk.to_string());
                }
            }
        }
    }

    prior_state
}

/// 为 native 通道生成经过结构化增量去重的 `<system-reminder>` 消息列表（0 或 1 条）。
///
/// - 若所有状态段与历史最新状态一致、无清除段、且无本轮一次性提示，返回空 `Vec`（零额外 token）；
/// - 若仅部分状态段变化（例如 `Focus file` 或 `Todos` 变更），仅发出变化段与必要的清除声明；
/// - 若此前尚无已落盘提醒（首轮或压缩/squash 之后），发出完整当前快照。
pub(crate) fn diff_native_volatile_reminder(
    volatile: &VolatileNotes,
    truncation_note: Option<&str>,
    native_transcript: &[Value],
) -> Vec<Value> {
    let prior_state = replay_prior_stateful_sections(native_transcript);

    // 收集本轮规范化后的状态段与一次性段。
    let mut current_stateful: Vec<(StatefulSectionKey, String)> = Vec::new();
    let mut current_stateful_keys: BTreeSet<StatefulSectionKey> = BTreeSet::new();
    let mut current_ephemeral: Vec<String> = Vec::new();

    for raw in volatile.body_sections() {
        let normalized = normalize_section_text(raw);
        if normalized.is_empty() {
            continue;
        }
        if let Some(key) = StatefulSectionKey::classify(&normalized) {
            current_stateful_keys.insert(key);
            current_stateful.push((key, normalized));
        } else {
            current_ephemeral.push(normalized);
        }
    }
    if prior_state.is_empty() {
        if let Some(anchor) = volatile.initial_time_anchor() {
            let normalized = normalize_section_text(anchor);
            if !normalized.is_empty() {
                current_ephemeral.push(normalized);
            }
        }
    }
    if let Some(note) = truncation_note {
        let normalized = normalize_section_text(note);
        if !normalized.is_empty() {
            current_ephemeral.push(normalized);
        }
    }
    if let Some(delta) = volatile.delta_section() {
        let normalized = normalize_section_text(delta);
        if !normalized.is_empty() {
            current_ephemeral.push(normalized);
        }
    }

    let mut emitted: Vec<String> = Vec::new();

    // 1) 新增或变更的状态段
    for (key, text) in current_stateful {
        if prior_state.get(&key).map(String::as_str) != Some(text.as_str()) {
            emitted.push(text);
        }
    }

    // 2) 由有变无的状态段发出明确清除声明，避免模型沿用过期的旧目标/待办/Plan 模式
    for key in prior_state.keys() {
        if !current_stateful_keys.contains(key) {
            emitted.push(key.cleared_marker().to_string());
        }
    }

    // 3) 一次性提示（图片附注 / 截断提示 / semistable delta / 未分类提示）原样发出
    emitted.extend(current_ephemeral);

    if emitted.is_empty() {
        return Vec::new();
    }

    let reminder = wrap_system_reminder(&emitted.join("\n\n"));
    if reminder.is_empty() {
        return Vec::new();
    }
    vec![json!({
        "role": "user",
        "content": reminder,
    })]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reminder_msg(body: &str) -> Value {
        json!({
            "role": "user",
            "content": wrap_system_reminder(body),
        })
    }

    #[test]
    fn skips_entire_reminder_when_all_stateful_sections_unchanged() {
        let notes = VolatileNotes::from_parts(
            vec![
                "Environment: cwd=/repo, platform=linux, shell=bash, date=2026-12-21, tz=UTC, git branch=main.".to_string(),
                "Focus file: src/a.rs.".to_string(),
                "Todos: 1/2 completed; in_progress: task2.".to_string(),
            ],
            None,
        );
        let turn1 = diff_native_volatile_reminder(&notes, None, &[]);
        assert_eq!(turn1.len(), 1);
        let turn1_text = turn1[0]["content"].as_str().unwrap();
        assert!(turn1_text.contains("Environment: cwd=/repo"));
        assert!(turn1_text.contains("Focus file: src/a.rs."));
        assert!(turn1_text.contains("Todos: 1/2 completed"));

        // Turn 2 with identical sections -> completely skipped (0 messages)
        let turn2 = diff_native_volatile_reminder(&notes, None, &turn1);
        assert!(
            turn2.is_empty(),
            "unchanged runtime context must be skipped; got {turn2:?}"
        );
    }

    #[test]
    fn emits_only_changed_section_and_handles_a_b_a_oscillation() {
        let env = "Environment: cwd=/repo, platform=linux, shell=bash, date=2026-12-21, tz=UTC, git branch=main.";
        let todos = "Todos: 1/2 completed; in_progress: task2.";

        let notes_t1 = VolatileNotes::from_parts(
            vec![
                env.to_string(),
                "Focus file: src/a.rs.".to_string(),
                todos.to_string(),
            ],
            None,
        );
        let mut transcript = diff_native_volatile_reminder(&notes_t1, None, &[]);

        // Turn 2: only Focus file changes -> Environment and Todos MUST NOT be re-emitted
        let notes_t2 = VolatileNotes::from_parts(
            vec![
                env.to_string(),
                "Focus file: src/b.rs.".to_string(),
                todos.to_string(),
            ],
            None,
        );
        let turn2 = diff_native_volatile_reminder(&notes_t2, None, &transcript);
        assert_eq!(turn2.len(), 1);
        let t2_text = turn2[0]["content"].as_str().unwrap();
        assert!(t2_text.contains("Focus file: src/b.rs."));
        assert!(
            !t2_text.contains("Environment:"),
            "unchanged Environment must not be re-emitted: {t2_text}"
        );
        assert!(
            !t2_text.contains("Todos:"),
            "unchanged Todos must not be re-emitted: {t2_text}"
        );
        transcript.extend(turn2);

        // Turn 3: Focus file oscillates back to src/a.rs -> MUST emit src/a.rs (chronological replay!)
        let turn3 = diff_native_volatile_reminder(&notes_t1, None, &transcript);
        assert_eq!(turn3.len(), 1);
        let t3_text = turn3[0]["content"].as_str().unwrap();
        assert!(
            t3_text.contains("Focus file: src/a.rs."),
            "A->B->A oscillation must re-emit Focus file: src/a.rs.; got {t3_text}"
        );
        assert!(!t3_text.contains("Environment:"));
        assert!(!t3_text.contains("Todos:"));
    }

    #[test]
    fn emits_cleared_marker_once_when_stateful_section_disappears() {
        let env = "Environment: cwd=/repo, platform=linux.";
        let notes_t1 = VolatileNotes::from_parts(
            vec![
                env.to_string(),
                "Active goal: ship cache fixes (phase=working, round=1/5).".to_string(),
                "Plan mode is active: research and produce a written plan only.".to_string(),
            ],
            None,
        );
        let mut transcript = diff_native_volatile_reminder(&notes_t1, None, &[]);

        // Turn 2: Active goal & Plan mode cleared -> emit explicit cleared markers once
        let notes_t2 = VolatileNotes::from_parts(vec![env.to_string()], None);
        let turn2 = diff_native_volatile_reminder(&notes_t2, None, &transcript);
        assert_eq!(turn2.len(), 1);
        let t2_text = turn2[0]["content"].as_str().unwrap();
        assert!(t2_text.contains("Active goal: none."));
        assert!(t2_text.contains("Plan mode is inactive."));
        assert!(!t2_text.contains("Environment:"));
        transcript.extend(turn2);

        // Turn 3: still absent -> emit NOTHING (no repeated none. spam)
        let turn3 = diff_native_volatile_reminder(&notes_t2, None, &transcript);
        assert!(
            turn3.is_empty(),
            "already-cleared sections must not re-emit cleared markers: {turn3:?}"
        );
    }

    #[test]
    fn post_compaction_empty_transcript_reemits_full_snapshot() {
        let notes = VolatileNotes::from_parts(
            vec![
                "Environment: cwd=/repo, platform=linux.".to_string(),
                "Focus file: src/main.rs.".to_string(),
            ],
            None,
        );
        // Compaction replaced old messages with a summary (no prior <system-reminder> retained)
        let compacted_transcript = vec![json!({
            "role": "user",
            "content": "Conversation summary: earlier work on src/main.rs."
        })];
        let after_compaction = diff_native_volatile_reminder(&notes, None, &compacted_transcript);
        assert_eq!(after_compaction.len(), 1);
        let text = after_compaction[0]["content"].as_str().unwrap();
        assert!(text.contains("Environment: cwd=/repo"));
        assert!(text.contains("Focus file: src/main.rs."));
    }

    #[test]
    fn ephemeral_sections_emit_without_spurious_clearing_next_turn() {
        let env = "Environment: cwd=/repo, platform=linux.";
        let notes_t1 = VolatileNotes::from_parts(
            vec![env.to_string(), "Attached 1 image for this turn.".to_string()],
            Some("+ [skill] new-skill".to_string()),
        );
        let mut transcript =
            diff_native_volatile_reminder(&notes_t1, Some("Truncated 2 older messages."), &[]);
        assert_eq!(transcript.len(), 1);
        let t1_text = transcript[0]["content"].as_str().unwrap();
        assert!(t1_text.contains("Attached 1 image"));
        assert!(t1_text.contains("Truncated 2 older messages."));
        assert!(t1_text.contains("+ [skill] new-skill"));

        // Turn 2: ephemeral notices gone, Environment unchanged -> emit NOTHING
        let notes_t2 = VolatileNotes::from_parts(vec![env.to_string()], None);
        let turn2 = diff_native_volatile_reminder(&notes_t2, None, &transcript);
        assert!(
            turn2.is_empty(),
            "ephemeral notices must not emit cleared markers next turn: {turn2:?}"
        );
        transcript.extend(turn2);
    }

    #[test]
    fn escapes_closing_reminder_tag_case_insensitively_and_handles_legacy_space_joined() {
        assert_eq!(
            escape_closing_reminder_tag("path/</system-reminder> and </SYSTEM-REMINDER >"),
            "path/<\\system-reminder> and <\\SYSTEM-REMINDER >"
        );

        let notes = VolatileNotes::from_parts(
            vec![
                "Environment: cwd=/repo.".to_string(),
                "Focus file: weird/</system-reminder>/a.rs.".to_string(),
            ],
            None,
        );
        let turn1 = diff_native_volatile_reminder(&notes, None, &[]);
        let t1_text = turn1[0]["content"].as_str().unwrap();
        assert_eq!(
            t1_text.matches("</system-reminder>").count(),
            1,
            "only outer closing tag may remain unescaped: {t1_text}"
        );
        // Turn 2 with identical escaped content must still deduplicate cleanly!
        let turn2 = diff_native_volatile_reminder(&notes, None, &turn1);
        assert!(turn2.is_empty());

        // Legacy space-joined single-line reminder must not corrupt Environment state
        let legacy_transcript = vec![reminder_msg(
            "Environment: cwd=/repo. Focus file: old.rs.",
        )];
        let next = diff_native_volatile_reminder(&notes, None, &legacy_transcript);
        assert_eq!(next.len(), 1);
        let next_text = next[0]["content"].as_str().unwrap();
        assert!(next_text.contains("Environment: cwd=/repo."));
        assert!(next_text.contains("Focus file: weird/<\\system-reminder>/a.rs."));
    }

    #[test]
    fn consecutive_turns_with_ephemeral_notes_preserve_ephemeral_while_deduping_stateful() {
        let env = "Environment: cwd=/repo, platform=linux.";
        let notes = VolatileNotes::from_parts(
            vec![env.to_string(), "Attached 1 image for this turn.".to_string()],
            None,
        );
        let trunc = Some("Truncated 2 older messages.");
        let turn1 = diff_native_volatile_reminder(&notes, trunc, &[]);
        assert_eq!(turn1.len(), 1);
        let t1_text = turn1[0]["content"].as_str().unwrap();
        assert!(t1_text.contains("Environment: cwd=/repo"));
        assert!(t1_text.contains("Attached 1 image for this turn."));
        assert!(t1_text.contains("Truncated 2 older messages."));

        // Turn 2 with identical Environment + fresh image_note + truncation_note:
        // Environment MUST be skipped, while ephemeral notes MUST still be emitted!
        let turn2 = diff_native_volatile_reminder(&notes, trunc, &turn1);
        assert_eq!(turn2.len(), 1);
        let t2_text = turn2[0]["content"].as_str().unwrap();
        assert!(
            !t2_text.contains("Environment:"),
            "unchanged Environment must be skipped on Turn 2: {t2_text}"
        );
        assert!(
            t2_text.contains("Attached 1 image for this turn."),
            "ephemeral image_note must NOT be suppressed on consecutive turn: {t2_text}"
        );
        assert!(
            t2_text.contains("Truncated 2 older messages."),
            "ephemeral truncation_note must NOT be suppressed on consecutive turn: {t2_text}"
        );
    }

    #[test]
    fn goal_or_todo_quoting_other_section_prefixes_still_dedups_and_clears() {
        let env = "Environment: cwd=/repo, platform=linux.";
        let goal = "Active goal: fix Environment: parser and Todos: none. edge case (phase=working, round=1/5).";
        let notes_t1 = VolatileNotes::from_parts(vec![env.to_string(), goal.to_string()], None);
        let mut transcript = diff_native_volatile_reminder(&notes_t1, None, &[]);
        assert_eq!(transcript.len(), 1);

        // Turn 2: identical goal quoting other prefixes -> MUST deduplicate to empty
        let turn2 = diff_native_volatile_reminder(&notes_t1, None, &transcript);
        assert!(
            turn2.is_empty(),
            "modern section quoting other prefixes must not be rejected as legacy: {turn2:?}"
        );

        // Turn 3: goal removed -> MUST emit Active goal: none.
        let notes_t3 = VolatileNotes::from_parts(vec![env.to_string()], None);
        let turn3 = diff_native_volatile_reminder(&notes_t3, None, &transcript);
        assert_eq!(turn3.len(), 1);
        let t3_text = turn3[0]["content"].as_str().unwrap();
        assert!(
            t3_text.contains("Active goal: none."),
            "removed goal must emit cleared marker: {t3_text}"
        );
        transcript.extend(turn3);
    }

    #[test]
    fn partial_truncation_reemits_dropped_stateful_section_while_skipping_retained() {
        let env = "Environment: cwd=/repo, platform=linux.";
        let focus = "Focus file: src/b.rs.";
        // Simulate truncation dropping Turn 1 (Environment + Focus a.rs) while keeping Turn 2 (only Focus b.rs)
        let truncated_transcript = vec![reminder_msg(focus)];
        let notes = VolatileNotes::from_parts(vec![env.to_string(), focus.to_string()], None);
        let next = diff_native_volatile_reminder(&notes, None, &truncated_transcript);
        assert_eq!(next.len(), 1);
        let text = next[0]["content"].as_str().unwrap();
        assert!(
            text.contains("Environment: cwd=/repo"),
            "dropped Environment must be re-emitted: {text}"
        );
        assert!(
            !text.contains("Focus file: src/b.rs."),
            "still-retained Focus file must be skipped: {text}"
        );
    }

    #[test]
    fn escape_closing_tag_handles_multibyte_utf8_and_unclosed_tag() {
        let input = "中文路径/</system-reminder\t>🚀 以及未闭合 </system-reminder 文本";
        let escaped = escape_closing_reminder_tag(input);
        assert_eq!(
            escaped,
            "中文路径/<\\system-reminder\t>🚀 以及未闭合 </system-reminder 文本"
        );
    }

    #[test]
    fn audit_issue3_active_jobs_section_diffs_and_clears_cleanly() {
        let jobs_line = "Active background jobs: (authoritative runtime snapshot)\n- job_id=job_1 status=running kind=owned pid=42 cmd=`k6 run`".to_string();
        let first = diff_native_volatile_reminder(
            &VolatileNotes::from_parts(vec![jobs_line.clone()], None),
            None,
            &[],
        );
        assert_eq!(first.len(), 1, "initial active jobs should emit");
        assert!(first[0]["content"].as_str().unwrap().contains("job_id=job_1"));

        // Same active jobs on next turn → omitted (zero KV-cache churn)
        let unchanged = diff_native_volatile_reminder(
            &VolatileNotes::from_parts(vec![jobs_line], None),
            None,
            &first,
        );
        assert!(unchanged.is_empty(), "unchanged active jobs must not re-emit");

        // Job completes → emits explicit cleared marker
        let cleared = diff_native_volatile_reminder(
            &VolatileNotes::from_parts(vec![], None),
            None,
            &first,
        );
        assert_eq!(cleared.len(), 1, "clearing active jobs should emit cleared marker");
        assert!(cleared[0]["content"]
            .as_str()
            .unwrap()
            .contains("Active background jobs: none."));
    }
    #[test]
    fn image_capability_deduplicates_visual_model_and_avoids_double_emit_on_switch() {
        let visual_note = "This model is marked as image-capable. Only claim visual inspection when actual image content is present in the request; do not pretend to inspect screenshots or images that were not attached.";
        let non_visual_note = "supportsImageInput=false for this model. If image inspection becomes necessary, ask for OCR or textual details instead of claiming visual inspection.";
        let user_ref_note = "The user appears to reference image content, and this model supports image input, but no image attachment is present in the current request. Ask the user to attach or re-send the image instead of claiming visual inspection.";

        // 1. Visual model normal note is stateful and deduplicated on turn 2
        let t1 = diff_native_volatile_reminder(
            &VolatileNotes::from_parts(vec![visual_note.to_string()], None),
            None,
            &[],
        );
        assert_eq!(t1.len(), 1, "turn 1 emits visual note");
        assert!(t1[0]["content"].as_str().unwrap().contains(visual_note));
        let t2 = diff_native_volatile_reminder(
            &VolatileNotes::from_parts(vec![visual_note.to_string()], None),
            None,
            &t1,
        );
        assert!(t2.is_empty(), "unchanged visual note must not resend on turn 2");

        // 2. Switching from non-visual to visual replaces cleanly without cleared_marker duplication
        let non_vis_t1 = diff_native_volatile_reminder(
            &VolatileNotes::from_parts(vec![non_visual_note.to_string()], None),
            None,
            &[],
        );
        assert_eq!(non_vis_t1.len(), 1, "non-visual turn 1 emits");
        let switched = diff_native_volatile_reminder(
            &VolatileNotes::from_parts(vec![visual_note.to_string()], None),
            None,
            &non_vis_t1,
        );
        assert_eq!(switched.len(), 1, "model switch emits new visual note");
        let switched_text = switched[0]["content"].as_str().unwrap();
        assert!(switched_text.contains(visual_note));
        assert!(
            !switched_text.contains("supportsImageInput=true for this model."),
            "must not emit redundant cleared marker alongside new visual note: {switched_text}"
        );

        // 3. User-referenced-image branch is also classified as ImageCapability and deduplicated
        let ref_t1 = diff_native_volatile_reminder(
            &VolatileNotes::from_parts(vec![user_ref_note.to_string()], None),
            None,
            &[],
        );
        assert_eq!(ref_t1.len(), 1);
        let ref_t2 = diff_native_volatile_reminder(
            &VolatileNotes::from_parts(vec![user_ref_note.to_string()], None),
            None,
            &ref_t1,
        );
        assert!(ref_t2.is_empty(), "unchanged user-ref image note must deduplicate");
    }

    #[test]
    fn escape_closing_reminder_tag_hardens_opening_and_attributed_closing_variants() {
        let input = "a <system-reminder> b <SYSTEM-REMINDER attr=\"1\"> c </system-reminder foo=bar> d <system-reminder-extra> e </system-reminder unclosed";
        let escaped = escape_closing_reminder_tag(input);
        assert_eq!(
            escaped,
            "a <\\system-reminder> b <\\SYSTEM-REMINDER attr=\"1\"> c <\\system-reminder foo=bar> d <system-reminder-extra> e </system-reminder unclosed"
        );
    }


    #[test]
    fn autonomy_mode_section_diffs_and_clears_cleanly() {
        let auto_note = pony_tools::autonomy_mode::AUTONOMY_AUTO_POLICY.to_string();
        let first = diff_native_volatile_reminder(
            &VolatileNotes::from_parts(vec![auto_note.clone()], None),
            None,
            &[],
        );
        assert_eq!(first.len(), 1, "entering Auto mode should emit autonomy reminder");
        assert!(first[0]["content"]
            .as_str()
            .unwrap()
            .contains("Auto mode is active:"));

        // Staying in Auto mode on next turn -> omitted (KV-Cache prefix + reminder stability)
        let unchanged = diff_native_volatile_reminder(
            &VolatileNotes::from_parts(vec![auto_note], None),
            None,
            &first,
        );
        assert!(unchanged.is_empty(), "unchanged Auto mode must not re-emit");

        // Returning to Standard/Plan mode -> emits cleared marker once
        let cleared = diff_native_volatile_reminder(
            &VolatileNotes::from_parts(vec![], None),
            None,
            &first,
        );
        assert_eq!(cleared.len(), 1, "leaving Auto mode should emit cleared marker");
        assert!(cleared[0]["content"]
            .as_str()
            .unwrap()
            .contains("Auto mode is inactive."));

        // Staying in interactive mode on subsequent turn -> omitted
        let mut history = first;
        history.extend(cleared);
        let steady = diff_native_volatile_reminder(
            &VolatileNotes::from_parts(vec![], None),
            None,
            &history,
        );
        assert!(steady.is_empty(), "steady interactive mode must not re-emit");
    }
}
