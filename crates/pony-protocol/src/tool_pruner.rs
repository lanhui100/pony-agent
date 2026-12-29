use serde_json::Value;
use std::borrow::Cow;

/// 默认修剪阈值（字符数）：与同轮 provider follow-up 共享 12,000 字符口径，避免跨轮回放改写破坏 KV Cache 前缀。
pub const DEFAULT_PRUNE_THRESHOLD_CHARS: usize = 12_000;
/// 默认头部保留字符数：与同轮 provider follow-up 共享 4,500 字符口径。
pub const DEFAULT_PRUNE_HEAD_CHARS: usize = 4_500;
/// 默认尾部保留字符数：与同轮 provider follow-up 共享 2,500 字符口径。
pub const DEFAULT_PRUNE_TAIL_CHARS: usize = 2_500;
/// 修剪连接标记（对齐 DSH 格式）
pub use crate::estimate::PRUNE_MARKER;

/// 持久化 Stage-1 工具结果剪枝默认保护的最近工具输出条数（保证模型正在消费的尾部工具输出不被抹掉）。
pub const DEFAULT_PERSISTENT_PROTECT_TAIL_MESSAGES: usize = 2;

/// 判断 `role: "user"` 文本是否属于运行时尾部注入（`<system-reminder>` 或点名技能手势尾注），
/// 而非真实的用户轮次起点。供 `context_window` / `compression` / `overflow_rescue` 共用。
pub fn is_runtime_injected_user_tail_text(content: &str) -> bool {
    let trimmed = content.trim();
    (trimmed.starts_with("<system-reminder>") && trimmed.ends_with("</system-reminder>"))
        || trimmed.starts_with("以下为技能正文")
}

/// 判断原生 transcript 消息是否为真实用户轮次消息（排除 `<system-reminder>` 与技能手势尾注）。
pub fn is_real_native_user_message(message: &Value) -> bool {
    if message.get("role").and_then(Value::as_str) != Some("user") {
        return false;
    }
    !message
        .get("content")
        .and_then(Value::as_str)
        .is_some_and(is_runtime_injected_user_tail_text)
}

/// 持久化工具结果剪枝的统计结果。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PruneOutcome {
    /// 实际被剪枝的工具结果条目数（OpenAI `tool` 消息数 + Anthropic `tool_result` 块数）。
    pub pruned_count: usize,
    /// 剪枝节省的字符总数（按 Unicode 标量值计数）。
    pub chars_saved: usize,
}

/// 工具结果修剪预算（字符口径）的单一真源。
///
/// 跨轮 native transcript 回放与 provider 同轮 follow-up 是同一语义的两次消费，
/// 阈值与切片原语必须共用本结构，禁止在消费方各自硬编码。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PruneBudget {
    pub threshold_chars: usize,
    pub head_chars: usize,
    pub tail_chars: usize,
}

impl PruneBudget {
    /// 跨轮 native transcript 回放（ADR 0123 / DSH 默认）。
    pub const TRANSCRIPT: Self = Self {
        threshold_chars: DEFAULT_PRUNE_THRESHOLD_CHARS,
        head_chars: DEFAULT_PRUNE_HEAD_CHARS,
        tail_chars: DEFAULT_PRUNE_TAIL_CHARS,
    };

    /// provider 同轮 follow-up 的内联工具结果上限（与 `TRANSCRIPT` 严格一致，消除跨轮前缀断裂）。
    pub const PROVIDER_FOLLOWUP: Self = Self::TRANSCRIPT;
}

/// 字符安全的首尾切片原语。
///
/// 超预算时返回 `(head, tail, 原始字符数)`；未超预算返回 `None`（调用方零复制短路）。
/// 严格按字符（码点）边界切片，绝不截断多字节汉字与 emoji。
pub fn split_head_tail(content: &str, budget: PruneBudget) -> Option<(String, String, usize)> {
    // 字节快路径：UTF-8 每字符至少 1 字节，字节数不超阈值时字符数必不超。
    if content.len() <= budget.threshold_chars {
        return None;
    }

    let char_count = content.chars().count();
    if char_count <= budget.threshold_chars || budget.head_chars + budget.tail_chars >= char_count {
        return None;
    }

    let head_byte_end = content
        .char_indices()
        .nth(budget.head_chars)
        .map(|(idx, _)| idx)?;
    let tail_char_start = char_count - budget.tail_chars;
    let tail_byte_start = content
        .char_indices()
        .nth(tail_char_start)
        .map(|(idx, _)| idx)?;
    if head_byte_end >= tail_byte_start {
        return None;
    }

    Some((
        content[..head_byte_end].to_string(),
        content[tail_byte_start..].to_string(),
        char_count,
    ))
}

/// 纯函数：按给定预算对工具结果文本进行确定性首尾修剪。
///
/// 契约保证：
/// 1. 字符数 <= 阈值时，直接返回 `Cow::Borrowed`，零分配；
/// 2. 超阈值时安全按 UTF-8 字符切片，精确保留前 `head` 字符与后 `tail` 字符；
/// 3. 绝不会在多字节字符（中文、emoji 等）的内部切断造成 UTF-8 panic。
pub fn prune_tool_result_with_budget(content: &str, budget: PruneBudget) -> Cow<'_, str> {
    let Some((head_str, tail_str, _)) = split_head_tail(content, budget) else {
        return Cow::Borrowed(content);
    };

    let mut pruned = String::with_capacity(head_str.len() + PRUNE_MARKER.len() + tail_str.len());
    pruned.push_str(&head_str);
    pruned.push_str(PRUNE_MARKER);
    pruned.push_str(&tail_str);
    Cow::Owned(pruned)
}

/// 纯函数：对工具结果文本进行确定性首尾修剪（显式阈值入口，保留既有契约）。
pub fn prune_tool_result_content(
    content: &str,
    threshold: usize,
    head: usize,
    tail: usize,
) -> Cow<'_, str> {
    prune_tool_result_with_budget(
        content,
        PruneBudget {
            threshold_chars: threshold,
            head_chars: head,
            tail_chars: tail,
        },
    )
}

/// 使用默认参数修剪工具结果字符串
pub fn prune_tool_result_default(content: &str) -> Cow<'_, str> {
    prune_tool_result_with_budget(content, PruneBudget::TRANSCRIPT)
}

/// 就地修剪原生消息列表中的工具消息：仅超阈值消息发生替换，
/// 未超阈值消息零复制（避免每轮对全量 transcript 重复 clone）。
/// 同时支持 OpenAI `role == "tool"` 与 Anthropic `role == "user"` 内嵌 `tool_result` 块。
pub fn prune_native_messages_in_place(messages: &mut [Value]) {
    let _ = prune_native_messages_with_budget(messages, PruneBudget::TRANSCRIPT);
}

/// 轮内多跳 Soft-Trim：只修剪**早于尾部保护窗口**的历史工具结果，保留最近几条原始输出，
/// 返回实际被修剪的工具结果数量。
pub fn prune_older_tool_results_in_place(
    messages: &mut [Value],
    protect_tail_messages: usize,
    budget: PruneBudget,
) -> usize {
    let prune_end = messages.len().saturating_sub(protect_tail_messages);
    if prune_end == 0 {
        return 0;
    }
    prune_native_messages_with_budget(&mut messages[..prune_end], budget)
}

/// 判断一条原生消息是否携带工具输出（OpenAI `role == "tool"` 或 Anthropic `user` 内嵌 `tool_result` 块）。
fn message_contains_tool_result(message: &Value) -> bool {
    match message.get("role").and_then(Value::as_str) {
        Some("tool") => true,
        Some("user") => message
            .get("content")
            .and_then(Value::as_array)
            .is_some_and(|blocks| {
                blocks
                    .iter()
                    .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
            }),
        _ => false,
    }
}

/// 两阶段持久化工具结果剪枝（覆盖全表面，包括保留尾部内早期的超大工具输出）：
/// - 逆序识别最近 `protect_tail_tool_messages` 条**实际含工具输出的消息**予以保护（不被后续纯文本
///   user/assistant 消息干扰保护窗口）；
/// - 其余全部更早的超大工具结果就地按 `budget` 裁剪（已含 `PRUNE_MARKER` 的条目幂等跳过）；
/// - 返回精确的 `PruneOutcome { pruned_count, chars_saved }`。
pub fn prune_native_messages_persistent(
    messages: &mut [Value],
    protect_tail_tool_messages: usize,
    budget: PruneBudget,
) -> PruneOutcome {
    if messages.is_empty() {
        return PruneOutcome::default();
    }
    let cap = protect_tail_tool_messages.min(messages.len());
    let mut protected_indices = std::collections::HashSet::with_capacity(cap);
    if protect_tail_tool_messages > 0 {
        for (idx, msg) in messages.iter().enumerate().rev() {
            if message_contains_tool_result(msg) {
                protected_indices.insert(idx);
                if protected_indices.len() >= protect_tail_tool_messages {
                    break;
                }
            }
        }
    }
    let mut outcome = PruneOutcome::default();
    for (idx, message) in messages.iter_mut().enumerate() {
        if protected_indices.contains(&idx) {
            continue;
        }
        let delta = prune_single_native_message(message, budget);
        outcome.pruned_count += delta.pruned_count;
        outcome.chars_saved += delta.chars_saved;
    }
    outcome
}

fn prune_text_if_smaller(text: &str, budget: PruneBudget) -> Option<(String, usize)> {
    let before_chars = text.chars().count();
    let Cow::Owned(pruned) = prune_tool_result_with_budget(text, budget) else {
        return None;
    };
    let after_chars = pruned.chars().count();
    if after_chars >= before_chars {
        return None;
    }
    Some((pruned, before_chars - after_chars))
}

fn prune_text_blocks_array_in_place(items: &mut [Value], budget: PruneBudget) -> PruneOutcome {
    let mut changed = false;
    let mut chars_saved = 0usize;
    for item in items {
        if item.get("type").and_then(Value::as_str) != Some("text") {
            continue;
        }
        let pruned = item
            .get("text")
            .and_then(Value::as_str)
            .and_then(|text| prune_text_if_smaller(text, budget));
        if let Some((new_text, saved)) = pruned {
            item["text"] = Value::String(new_text);
            chars_saved += saved;
            changed = true;
        }
    }
    if changed {
        PruneOutcome {
            pruned_count: 1,
            chars_saved,
        }
    } else {
        PruneOutcome::default()
    }
}

fn prune_single_native_message(message: &mut Value, budget: PruneBudget) -> PruneOutcome {
    match message.get("role").and_then(Value::as_str) {
        Some("tool") => match message.get_mut("content") {
            Some(Value::String(content_str)) => {
                if let Some((pruned, saved)) = prune_text_if_smaller(content_str, budget) {
                    *content_str = pruned;
                    return PruneOutcome {
                        pruned_count: 1,
                        chars_saved: saved,
                    };
                }
                PruneOutcome::default()
            }
            Some(Value::Array(items)) => prune_text_blocks_array_in_place(items, budget),
            _ => PruneOutcome::default(),
        },
        Some("user") => prune_anthropic_user_tool_results_with_stats(message, budget),
        _ => PruneOutcome::default(),
    }
}

fn prune_native_messages_with_budget(messages: &mut [Value], budget: PruneBudget) -> usize {
    let mut pruned_count = 0usize;
    for message in messages {
        pruned_count += prune_single_native_message(message, budget).pruned_count;
    }
    pruned_count
}

fn prune_anthropic_user_tool_results_with_stats(
    message: &mut Value,
    budget: PruneBudget,
) -> PruneOutcome {
    let Some(blocks) = message.get_mut("content").and_then(Value::as_array_mut) else {
        return PruneOutcome::default();
    };
    let mut outcome = PruneOutcome::default();
    for block in blocks {
        if block.get("type").and_then(Value::as_str) != Some("tool_result") {
            continue;
        }
        let delta = prune_anthropic_tool_result_block_with_stats(block, budget);
        outcome.pruned_count += delta.pruned_count;
        outcome.chars_saved += delta.chars_saved;
    }
    outcome
}

fn prune_anthropic_tool_result_block_with_stats(
    block: &mut Value,
    budget: PruneBudget,
) -> PruneOutcome {
    match block.get_mut("content") {
        Some(Value::String(text)) => {
            if let Some((pruned, saved)) = prune_text_if_smaller(text, budget) {
                *text = pruned;
                return PruneOutcome {
                    pruned_count: 1,
                    chars_saved: saved,
                };
            }
            PruneOutcome::default()
        }
        Some(Value::Array(items)) => prune_text_blocks_array_in_place(items, budget),
        _ => PruneOutcome::default(),
    }
}



#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_prune_persistent_protects_last_tool_messages_across_trailing_text_and_is_idempotent() {
        let big = "a".repeat(13_000);
        let mut messages = vec![
            json!({ "role": "tool", "tool_call_id": "c1", "content": big }),
            json!({
                "role": "user",
                "content": [{ "type": "tool_result", "tool_use_id": "tu1", "content": big }]
            }),
            json!({ "role": "tool", "tool_call_id": "c2", "content": big }),
            json!({ "role": "assistant", "content": "final answer" }),
            json!({ "role": "user", "content": "follow up" }),
        ];
        // 保护最近 1 条实际工具输出（c2），即便后面跟着 assistant/user 纯文本消息也不受影响
        let first = prune_native_messages_persistent(&mut messages, 1, PruneBudget::TRANSCRIPT);
        assert_eq!(first.pruned_count, 2);
        assert!(first.chars_saved > 10_000);
        assert!(messages[0]["content"].as_str().unwrap().contains(PRUNE_MARKER));
        assert!(messages[1]["content"][0]["content"]
            .as_str()
            .unwrap()
            .contains(PRUNE_MARKER));
        assert_eq!(messages[2]["content"].as_str().unwrap().len(), 13_000);

        // 幂等性：再次执行应零修改
        let second = prune_native_messages_persistent(&mut messages, 1, PruneBudget::TRANSCRIPT);
        assert_eq!(second, PruneOutcome::default());
    }

    #[test]
    fn test_prune_older_tool_results_protects_tail_and_supports_anthropic() {
        let big = "x".repeat(13_000);
        let mut messages = vec![
            json!({ "role": "tool", "tool_call_id": "c1", "content": big }),
            json!({
                "role": "user",
                "content": [{ "type": "tool_result", "tool_use_id": "tu1", "content": big }]
            }),
            json!({ "role": "tool", "tool_call_id": "c2", "content": big }),
        ];
        let pruned = prune_older_tool_results_in_place(&mut messages, 1, PruneBudget::TRANSCRIPT);
        assert_eq!(pruned, 2);
        assert!(messages[0]["content"].as_str().unwrap().contains(PRUNE_MARKER));
        assert!(messages[1]["content"][0]["content"]
            .as_str()
            .unwrap()
            .contains(PRUNE_MARKER));
        // 受保护的最新一条工具输出不得被修剪
        assert_eq!(messages[2]["content"].as_str().unwrap().len(), 13_000);
    }

    #[test]
    fn test_prune_below_threshold_returns_borrowed() {
        let short_text = "short output from tool";
        let result = prune_tool_result_content(short_text, 100, 10, 10);
        assert!(matches!(result, Cow::Borrowed(_)));
        assert_eq!(result, short_text);
    }

    #[test]
    fn test_prune_above_threshold_retains_head_and_tail() {
        let text = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ"; // 36 字符
                                                           // 阈值 20，前 5，后 5
        let result = prune_tool_result_content(text, 20, 5, 5);
        assert!(matches!(result, Cow::Owned(_)));
        let expected = format!("01234{PRUNE_MARKER}VWXYZ");
        assert_eq!(result.as_ref(), expected);
    }

    #[test]
    fn test_prune_utf8_multibyte_chinese_and_emoji_safe() {
        // 测试中文字符与 emoji 不会被截半字节
        let prefix = "这是一段中文测试开头，包含各种符号：🚀🔥💡。"; // 23 字符
        let middle = "中".repeat(100);
        let suffix = "这是中文结尾部分，包含尾部标记：🎉✨。"; // 19 字符
        let full = format!("{prefix}{middle}{suffix}");

        let result = prune_tool_result_content(&full, 50, 10, 10);
        assert!(matches!(result, Cow::Owned(_)));
        assert!(result.contains(PRUNE_MARKER));
        assert!(result.starts_with(&full.chars().take(10).collect::<String>()));
        assert!(result.ends_with(
            &full
                .chars()
                .skip(full.chars().count() - 10)
                .collect::<String>()
        ));
    }

    #[test]
    fn test_prune_native_messages_in_place_only_touches_oversized_tool_messages() {
        let large_output = "a".repeat(13_000);
        let mut messages = vec![
            json!({
                "role": "tool",
                "tool_call_id": "call_123",
                "content": large_output
            }),
            json!({
                "role": "user",
                "content": large_output
            }),
        ];

        prune_native_messages_in_place(&mut messages);

        let content = messages[0].get("content").unwrap().as_str().unwrap();
        assert!(content.contains(PRUNE_MARKER));
        assert_eq!(messages[0].get("role").unwrap().as_str().unwrap(), "tool");
        assert_eq!(
            messages[0].get("tool_call_id").unwrap().as_str().unwrap(),
            "call_123"
        );

        // 非 tool 消息不受影响
        assert_eq!(
            messages[1].get("content").unwrap().as_str().unwrap().len(),
            13_000
        );
    }

    #[test]
    fn test_repair_drops_orphan_tool_messages() {
        let transcript = vec![
            json!({ "role": "user", "content": "hello" }),
            json!({ "role": "tool", "tool_call_id": "ghost_call_001", "content": "orphan result" }),
            json!({ "role": "assistant", "content": "world" }),
        ];

        let (repaired, mutated) = repair_and_filter_tool_roundtrips(&transcript);
        assert!(mutated, "孤儿 tool 必须被识别并修改");
        assert_eq!(repaired.len(), 2);
        assert!(!repaired
            .iter()
            .any(|m| m.get("role").and_then(Value::as_str) == Some("tool")));
    }

    #[test]
    fn test_repair_enforces_strict_adjacency_for_consecutive_assistants() {
        let transcript = vec![
            json!({ "role": "user", "content": "start" }),
            json!({
                "role": "assistant",
                "content": "",
                "tool_calls": [{ "id": "call_A", "type": "function", "function": { "name": "f", "arguments": "{}" } }]
            }),
            json!({ "role": "assistant", "content": "second assistant directly without tool" }),
        ];

        let (repaired, mutated) = repair_and_filter_tool_roundtrips(&transcript);
        assert!(mutated);
        assert_eq!(repaired.len(), 4);
        assert_eq!(
            repaired[1].get("role").and_then(Value::as_str),
            Some("assistant")
        );
        assert_eq!(
            repaired[2].get("role").and_then(Value::as_str),
            Some("tool")
        );
        assert_eq!(
            repaired[2].get("tool_call_id").and_then(Value::as_str),
            Some("call_A")
        );
        assert_eq!(
            repaired[3].get("role").and_then(Value::as_str),
            Some("assistant")
        );
    }

    #[test]
    fn test_legal_transcript_takes_zero_repair_fast_path() {
        let transcript = vec![
            json!({ "role": "user", "content": "start" }),
            json!({
                "role": "assistant",
                "content": "",
                "tool_calls": [{ "id": "call_A", "type": "function", "function": { "name": "f", "arguments": "{}" } }]
            }),
            json!({ "role": "tool", "tool_call_id": "call_A", "content": "ok" }),
            json!({ "role": "assistant", "content": "done" }),
        ];

        assert!(!needs_tool_roundtrip_repair(&transcript));
        let (repaired, mutated) = repair_and_filter_tool_roundtrips(&transcript);
        assert!(!mutated);
        assert_eq!(repaired, transcript);
    }

    #[test]
    fn test_repair_closes_pending_roundtrip_before_system_boundary() {
        let transcript = vec![
            json!({ "role": "user", "content": "start" }),
            json!({
                "role": "assistant",
                "content": "",
                "tool_calls": [{ "id": "call_S", "type": "function", "function": { "name": "f", "arguments": "{}" } }]
            }),
            json!({ "role": "system", "content": "mid-conversation system note" }),
        ];

        assert!(needs_tool_roundtrip_repair(&transcript));
        let (repaired, mutated) = repair_and_filter_tool_roundtrips(&transcript);
        assert!(mutated);
        let roles: Vec<&str> = repaired
            .iter()
            .filter_map(|msg| msg.get("role").and_then(Value::as_str))
            .collect();
        assert_eq!(
            roles,
            vec!["user", "assistant", "tool", "assistant", "system"]
        );
        assert_eq!(
            repaired[2].get("tool_call_id").and_then(Value::as_str),
            Some("call_S")
        );
        assert!(repaired[3]
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .contains("[中断轮次检查点"));
    }

    #[test]
    fn test_split_head_tail_shared_budget_keeps_exact_chars() {
        assert!(split_head_tail("short", PruneBudget::TRANSCRIPT).is_none());

        let content = "中".repeat(12_001);
        let (head, tail, char_count) =
            split_head_tail(&content, PruneBudget::PROVIDER_FOLLOWUP).expect("必须超预算");
        assert_eq!(char_count, 12_001);
        assert_eq!(head.chars().count(), 4_500);
        assert_eq!(tail.chars().count(), 2_500);
        assert_eq!(head.chars().next(), Some('中'));
        assert_eq!(tail.chars().next(), Some('中'));
    }

    #[test]
    fn test_prune_persistent_edge_cases_empty_zero_and_oversized_protect_tail() {
        let mut empty: Vec<Value> = Vec::new();
        assert_eq!(
            prune_native_messages_persistent(&mut empty, usize::MAX, PruneBudget::TRANSCRIPT),
            PruneOutcome::default()
        );

        let big = "x".repeat(13_000);
        let mut msgs = vec![json!({ "role": "tool", "tool_call_id": "t1", "content": big })];
        // protect_tail_tool_messages >= total_tool_messages (including usize::MAX) must not panic or prune.
        let kept = prune_native_messages_persistent(&mut msgs, usize::MAX, PruneBudget::TRANSCRIPT);
        assert_eq!(kept, PruneOutcome::default());
        assert_eq!(msgs[0]["content"].as_str().unwrap().len(), 13_000);

        // protect_tail_tool_messages == 0 prunes every oversized tool message.
        let pruned = prune_native_messages_persistent(&mut msgs, 0, PruneBudget::TRANSCRIPT);
        assert_eq!(pruned.pruned_count, 1);
        assert!(pruned.chars_saved > 5_000);
    }

    #[test]
    fn test_prune_persistent_handles_anthropic_and_openai_array_content_and_utf8() {
        // Multi-byte CJK + emoji content exceeding TRANSCRIPT threshold.
        let cjk_big = "中🚀".repeat(7_000);
        let mut msgs = vec![
            json!({
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "u1",
                    "content": [
                        { "type": "text", "text": cjk_big },
                        { "type": "image", "source": { "type": "base64", "data": "AAAA" } }
                    ]
                }]
            }),
            json!({
                "role": "tool",
                "tool_call_id": "o1",
                "content": [
                    { "type": "text", "text": "y".repeat(13_000) }
                ]
            }),
            json!({
                "role": "tool",
                "tool_call_id": "tail",
                "content": "z".repeat(13_000)
            }),
        ];

        let outcome = prune_native_messages_persistent(&mut msgs, 1, PruneBudget::TRANSCRIPT);
        assert_eq!(outcome.pruned_count, 2);
        assert!(outcome.chars_saved > 8_000);
        // Image block must remain intact.
        assert_eq!(
            msgs[0]["content"][0]["content"][1]["source"]["data"],
            "AAAA"
        );
        // Anthropic text block pruned safely on UTF-8 char boundary.
        let anth_text = msgs[0]["content"][0]["content"][0]["text"].as_str().unwrap();
        assert!(anth_text.contains(PRUNE_MARKER));
        // OpenAI array tool content pruned.
        let oai_text = msgs[1]["content"][0]["text"].as_str().unwrap();
        assert!(oai_text.contains(PRUNE_MARKER));
        // Protected tail untouched.
        assert_eq!(msgs[2]["content"].as_str().unwrap().len(), 13_000);
    }

    #[test]
    fn test_prune_persistent_prunes_large_log_quoting_prune_marker_and_remains_idempotent() {
        let quoted_log = format!("prefix {} {}", PRUNE_MARKER, "a".repeat(12_000));
        let mut msgs = vec![json!({ "role": "tool", "tool_call_id": "q1", "content": quoted_log })];
        let first = prune_native_messages_persistent(&mut msgs, 0, PruneBudget::TRANSCRIPT);
        assert_eq!(first.pruned_count, 1);
        assert!(first.chars_saved > 5_000);

        let second = prune_native_messages_persistent(&mut msgs, 0, PruneBudget::TRANSCRIPT);
        assert_eq!(second, PruneOutcome::default(), "second pass must be strictly idempotent");
    }
}

/// 单遍严格双向配对扫描：只判定是否需要修复，不构造新列表（零 clone 快路径）。
#[derive(Default)]
struct RoundtripScan {
    pending_tool_call_ids: Vec<String>,
    needs_repair: bool,
}

impl RoundtripScan {
    fn observe(&mut self, message: &Value) {
        match message.get("role").and_then(Value::as_str) {
            Some("assistant") => {
                // 出现新 assistant 时仍有挂起调用 → 前一轮未闭合。
                if !self.pending_tool_call_ids.is_empty() {
                    self.needs_repair = true;
                    self.pending_tool_call_ids.clear();
                }
                if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
                    self.pending_tool_call_ids
                        .extend(calls.iter().filter_map(|call| {
                            call.get("id").and_then(Value::as_str).map(str::to_string)
                        }));
                }
            }
            Some("tool") => {
                let Some(tool_call_id) = message.get("tool_call_id").and_then(Value::as_str) else {
                    self.needs_repair = true;
                    return;
                };
                if self
                    .pending_tool_call_ids
                    .iter()
                    .any(|pending| pending == tool_call_id)
                {
                    self.pending_tool_call_ids
                        .retain(|existing| existing != tool_call_id);
                } else {
                    self.needs_repair = true;
                }
            }
            // user / system / developer 都是对话边界：跨边界不允许悬挂工具调用。
            Some("user" | "system" | "developer") => {
                if !self.pending_tool_call_ids.is_empty() {
                    self.needs_repair = true;
                    self.pending_tool_call_ids.clear();
                }
            }
            _ => {}
        }
    }

    fn finish(mut self) -> bool {
        if !self.pending_tool_call_ids.is_empty() {
            self.needs_repair = true;
        }
        self.needs_repair
    }
}

/// 判定 transcript 是否需要工具往返修复（与构造器共用同一配对语义）。
pub fn needs_tool_roundtrip_repair(transcript: &[Value]) -> bool {
    let mut scan = RoundtripScan::default();
    for message in transcript {
        scan.observe(message);
    }
    scan.finish()
}

fn interrupted_tool_result(tool_call_id: &str) -> Value {
    serde_json::json!({
        "role": "tool",
        "tool_call_id": tool_call_id,
        "content": "{\"status\":\"interrupted\",\"message\":\"Tool execution was interrupted before returning a result.\"}"
    })
}

fn interrupted_turn_checkpoint() -> Value {
    serde_json::json!({
        "role": "assistant",
        "content": "[中断轮次检查点: 前序工具调用在返回前被中断]",
        "reasoning_content": "（本轮在工具调用完成前被中断，无有效推理链）"
    })
}

#[expect(clippy::fn_params_excessive_bools, reason = "保持既有显式布尔开关参数签名以维持调用契约")]
fn flush_pending_tool_calls(
    result: &mut Vec<Value>,
    pending: &mut Vec<String>,
    with_checkpoint: bool,
) {
    if pending.is_empty() {
        return;
    }
    for id in pending.drain(..) {
        result.push(interrupted_tool_result(&id));
    }
    if with_checkpoint {
        result.push(interrupted_turn_checkpoint());
    }
}

/// 单遍严格双向配对状态机（借鉴 DSH ToolCallRecovery 与 OpenAI Chat 协议契约）：
/// 1. 过滤并丢弃孤儿 tool 消息（无对应的先行 assistant tool_calls）；
/// 2. 连续 assistant 时，若前一个 assistant 仍有未闭合的 tool_calls，立即在其之前就地补齐 synthetic tool 占位，恢复严格紧邻性；
/// 3. user / system / developer 边界或序列末尾时，补齐未闭合的 synthetic tool 结果与 `[中断轮次检查点]` assistant 消息；
/// 4. 返回修补后的消息列表以及是否发生过修改的布尔标志。
pub fn repair_and_filter_tool_roundtrips(transcript: &[Value]) -> (Vec<Value>, bool) {
    if !needs_tool_roundtrip_repair(transcript) {
        return (transcript.to_vec(), false);
    }

    let mut result = Vec::with_capacity(transcript.len() + 4);
    let mut pending_tool_call_ids: Vec<String> = Vec::new();

    for msg in transcript {
        match msg.get("role").and_then(Value::as_str) {
            Some("assistant") => {
                // 新 assistant 之前必须闭合前一轮工具往返（只补 tool 结果，assistant 紧随其后）。
                flush_pending_tool_calls(&mut result, &mut pending_tool_call_ids, false);
                if let Some(calls) = msg.get("tool_calls").and_then(Value::as_array) {
                    for call in calls {
                        if let Some(id) = call.get("id").and_then(Value::as_str) {
                            pending_tool_call_ids.push(id.to_string());
                        }
                    }
                }
                result.push(msg.clone());
            }
            Some("tool") => {
                let tool_call_id = msg.get("tool_call_id").and_then(Value::as_str);
                match tool_call_id {
                    Some(id) if pending_tool_call_ids.iter().any(|pending| pending == id) => {
                        pending_tool_call_ids.retain(|existing| existing != id);
                        result.push(msg.clone());
                    }
                    // 孤儿 tool 消息：丢弃，绝不透传给模型以防 400。
                    _ => {}
                }
            }
            Some("user" | "system" | "developer") => {
                flush_pending_tool_calls(&mut result, &mut pending_tool_call_ids, true);
                result.push(msg.clone());
            }
            _ => {
                // 未知角色不构成对话边界，也不得跨越悬挂调用插入（保持原序）。
                result.push(msg.clone());
            }
        }
    }

    flush_pending_tool_calls(&mut result, &mut pending_tool_call_ids, true);
    (result, true)
}

/// 自动补齐未闭合工具往返（对外统一包装）
pub fn recover_incomplete_tool_roundtrips(transcript: &[Value]) -> Vec<Value> {
    repair_and_filter_tool_roundtrips(transcript).0
}
