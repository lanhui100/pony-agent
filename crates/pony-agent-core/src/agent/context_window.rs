//! ADR 0123：跨轮次上下文窗口装配。
//!
//! 这里收纳「把会话历史裁进模型窗口」的纯函数：轮次边界对齐、token 预算截断、
//! 原生工具转录的确定性修剪、修复与尾部锚定对齐。`context.rs` 只保留分层装配与提示词渲染，
//! 不再持有窗口裁剪细节。
//!
//! 三套历史抽象的单源职责边界（B1795705303626）：
//! - `TurnHistoryMessage`（`pony_protocol::session_types`）：UI 展示与非原生回放账本（含 `display_message`）。
//! - `provider_native_transcript`（`Vec<Value>`）：native-tool-flow 唯一协议回放载体；工具配对修复
//!   单源收口至 `pony_protocol::tool_pruner::repair_and_filter_tool_roundtrips`（`pony-storage` 与本模块共用）。
//! - `ToolTurnHopRecord`（`runtime::types`）：单轮多跳执行期的在飞暂存，按并行批聚合写入原生转录后丢弃。

use crate::agent::compression::estimate_native_message_tokens;
use crate::agent::provider::{
    sanitize_dsml_protocol_text, ProviderManager, ProviderMessage, ProviderRole,
};
use crate::agent::session::{AttachmentAsset, TurnHistoryMessage};
use serde_json::{json, Value};

fn has_native_tool_interactions(messages: &[Value]) -> bool {
    messages.iter().any(|msg| {
        msg.get("role").and_then(Value::as_str) == Some("tool")
            || msg
                .get("tool_calls")
                .and_then(Value::as_array)
                .is_some_and(|calls| !calls.is_empty())
    })
}

pub(super) fn trim_turn_history_to_turn_boundary(
    mut history: Vec<TurnHistoryMessage>,
) -> Vec<TurnHistoryMessage> {
    match history.iter().position(|message| message.role == "user") {
        Some(0) => history,
        Some(index) => {
            history.drain(0..index);
            history
        }
        None => Vec::new(),
    }
}

pub(super) fn recent_attachment_assets(assets: &[AttachmentAsset], limit: usize) -> Vec<AttachmentAsset> {
    let mut recent = assets.to_vec();
    recent.sort_by(|left, right| right.created_at_ms.cmp(&left.created_at_ms));
    recent.truncate(limit);
    recent
}

/// 分块滞回淘汰（Phase 2C）：当 transcript 超出 `limit` 时按固定步长（`limit/4`，至少 4 条）
/// 整块前移起点，而非每多 1 条消息就逐条滑动，避免长对话进入窗口上限后每轮都 100% 打穿 KV Cache。
fn recent_transcript_slice(transcript: &[Value], limit: usize) -> Vec<Value> {
    if limit == 0 {
        return Vec::new();
    }
    if transcript.len() <= limit {
        return trim_native_to_turn_boundary(transcript.to_vec());
    }
    let start = if limit < 8 {
        transcript.len() - limit
    } else {
        let stride = (limit / 4).max(4).min(limit);
        let excess = transcript.len() - limit;
        let chunks = excess.div_ceil(stride);
        let candidate = (chunks * stride).min(transcript.len() - 1);
        // 绝不跨过最后一条 user 消息，避免单轮超长 tool_use 被 chunk 步长整轮切空。
        if let Some(last_user) = transcript.iter().rposition(is_native_user_message) {
            candidate.min(last_user)
        } else {
            candidate
        }
    };
    trim_native_to_turn_boundary(transcript[start..].to_vec())
}


pub(super) fn truncate_native_messages(
    transcript: Vec<Value>,
    reserved_messages: &[Value],
    input_budget_tokens: Option<usize>,
) -> (Vec<Value>, usize) {
    let Some(input_budget_tokens) = input_budget_tokens else {
        return (transcript, 0);
    };
    let reserved_tokens = reserved_messages
        .iter()
        .map(estimate_native_message_tokens)
        .sum::<usize>();

    if reserved_tokens >= input_budget_tokens {
        return (Vec::new(), transcript.len());
    }

    let transcript = trim_native_to_turn_boundary(transcript);
    let original_len = transcript.len();
    let mut remaining_budget = input_budget_tokens - reserved_tokens;
    let mut kept_turns = Vec::new();

    for turn in split_native_turns(transcript).into_iter().rev() {
        let turn_tokens = estimate_native_turn_tokens(&turn);
        if turn_tokens > remaining_budget {
            // 防御预算击穿（P2-5）：若最新一轮自身即超出剩余预算，尝试保留其基础问答骨架，
            // 避免 kept_turns 为空导致整个历史全部归零蒸发。
            if kept_turns.is_empty() {
                let skeleton: Vec<Value> = turn
                    .into_iter()
                    .filter(|msg| {
                        let role = msg.get("role").and_then(Value::as_str);
                        role == Some("user") || role == Some("assistant")
                    })
                    .collect();
                // C1/C2：骨架只保留 user/assistant，会留下带 tool_calls 却没有 tool 结果的
                // 断裂往返。复用唯一配对状态机闭合它（丢弃孤儿 tool、为未闭合的
                // assistant.tool_calls 补 synthetic tool 结果），禁止另建补齐逻辑。
                let skeleton = crate::agent::tool_pruner::repair_and_filter_tool_roundtrips(&skeleton).0;
                // repair 可能新增消息，估算变大：必须按修复后的列表重新判定预算。
                if !skeleton.is_empty()
                    && estimate_native_turn_tokens(&skeleton) <= remaining_budget
                {
                    kept_turns.push(skeleton);
                }
            }
            break;
        }

        remaining_budget -= turn_tokens;
        kept_turns.push(turn);
    }

    kept_turns.reverse();
    let kept = kept_turns.into_iter().flatten().collect::<Vec<_>>();
    let truncated_count = original_len.saturating_sub(kept.len());

    (kept, truncated_count)
}

pub(super) fn trim_history_to_turn_boundary(mut history: Vec<ProviderMessage>) -> Vec<ProviderMessage> {
    match history
        .iter()
        .position(|message| matches!(message.role, ProviderRole::User))
    {
        Some(0) => history,
        Some(index) => {
            history.drain(0..index);
            history
        }
        None => Vec::new(),
    }
}

fn trim_native_to_turn_boundary(mut transcript: Vec<Value>) -> Vec<Value> {
    match transcript.iter().position(is_native_user_message) {
        Some(0) => transcript,
        Some(index) => {
            transcript.drain(0..index);
            transcript
        }
        None => Vec::new(),
    }
}

fn split_native_turns(transcript: Vec<Value>) -> Vec<Vec<Value>> {
    let mut turns = Vec::new();
    let mut current_turn = Vec::new();

    for message in transcript {
        if is_native_user_message(&message) {
            if !current_turn.is_empty() {
                turns.push(current_turn);
            }
            current_turn = vec![message];
            continue;
        }

        if !current_turn.is_empty() {
            current_turn.push(message);
        }
    }

    if !current_turn.is_empty() {
        turns.push(current_turn);
    }

    turns
}

fn estimate_native_turn_tokens(turn: &[Value]) -> usize {
    turn.iter().map(estimate_native_message_tokens).sum()
}

fn is_native_user_message(message: &Value) -> bool {
    pony_protocol::tool_pruner::is_real_native_user_message(message)
}


/// 将 TurnHistoryMessage 列表转为 provider-native 格式的消息列表。
/// 用于在 provider_native_transcript 为空时，从 history 构建 fallback 上下文，
/// 确保切换到 native-tool-flow 模型时不会丢失此前标准模型轮次的历史对话。
pub(super) fn history_to_native_messages(history: &[TurnHistoryMessage]) -> Vec<Value> {
    history
        .iter()
        .map(|msg| {
            // wave-3 L3-B：native transcript 同样不得携带已落盘的 DSML 协议原文。
            let content = sanitize_dsml_protocol_text(msg.content.trim());
            // B235：native 回放只认 provider 原生角色；宿主续轮行按 user 回放（指令可见，
            // 且绝不把未知的 "host" 角色发给上游 ⇒ 避免 400）。
            let role = if msg.role == crate::agent::session::host_resume::HOST_HISTORY_ROLE {
                "user"
            } else {
                msg.role.as_str()
            };
            json!({
                "role": role,
                "content": content,
            })
        })
        .collect()
}

/// 取 native 中最后一条 user 的可锚定文本；多模态 content 数组不参与锚定。
fn native_user_anchor_text(native_messages: &[Value]) -> Option<String> {
    native_messages
        .iter()
        .rev()
        .find(|msg| is_native_user_message(msg))
        .and_then(|msg| msg.get("content").and_then(Value::as_str))
        .map(|content| sanitize_dsml_protocol_text(content.trim()))
}

/// native 中最后一条非检查点 assistant 文本，用于重复 user 文案的二次消歧。
fn native_last_assistant_text(native_messages: &[Value]) -> Option<String> {
    native_messages
        .iter()
        .rev()
        .filter(|msg| msg.get("role").and_then(Value::as_str) == Some("assistant"))
        .find_map(|msg| {
            let content = msg.get("content").and_then(Value::as_str)?;
            if content.contains("[中断轮次检查点") {
                return None;
            }
            let normalized = sanitize_dsml_protocol_text(content.trim());
            (!normalized.is_empty()).then_some(normalized)
        })
}

/// native 最后一轮是否已以终态 `assistant` 回复闭合（不含 `tool_calls`/`tool_use` 且有非空文本）。
///
/// 用于识别「尾部轮次停在 `tool` 结果、缺少最终回复」的半截状态；
/// 正常回答与 `[中断轮次检查点` 等终态注记均返回 `true`。
fn native_last_turn_has_final_assistant(native_messages: &[Value]) -> bool {
    let Some(last_user_idx) = native_messages.iter().rposition(is_native_user_message) else {
        return true;
    };
    native_messages[last_user_idx + 1..]
        .iter()
        .any(is_final_assistant_reply)
}

fn is_final_assistant_reply(message: &Value) -> bool {
    if message.get("role").and_then(Value::as_str) != Some("assistant") {
        return false;
    }
    let has_tool_calls = message
        .get("tool_calls")
        .and_then(Value::as_array)
        .is_some_and(|calls| !calls.is_empty());
    if has_tool_calls {
        return false;
    }
    match message.get("content") {
        Some(Value::String(text)) => !text.trim().is_empty(),
        Some(Value::Array(blocks)) => {
            let has_tool_use = blocks
                .iter()
                .any(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"));
            let has_text = blocks.iter().any(|block| {
                block.get("type").and_then(Value::as_str) == Some("text")
                    && !block
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .trim()
                        .is_empty()
            });
            !has_tool_use && has_text
        }
        _ => false,
    }
}

/// 对齐 native transcript 与 history，防止历史混合轮次中纯文本轮次或尾轮最终回复丢失（ADR 0123 / P1-2）。
/// 核心契约：
/// 1. 基于 native_messages 中最后一条 user 消息的内容在 history 中倒序定位锚点（Tail Identity Anchoring）；
/// 2. 重复文案必须由 native 末条 assistant 内容二次校验消歧，无法消歧时保守不动；
/// 3. 若锚定在 user 上且 native 尾轮未以终态 assistant 回复闭合（如停在 tool 结果），而 history
///    该轮已有最终 assistant 回复，则补齐该条最终回复；
/// 4. 仅当定位成功且锚点之后存在未落入 native 的尾部新轮次时，才截取并追加；
/// 5. 天然免疫 400 条滑动窗口截断（不会因绝对轮次计数偏小而误重复注入）；
/// 6. 多模态/结构异常无法文本锚定时，已有工具交互必须原样保留，绝不整体替换。
fn align_native_transcript_with_history(
    native_messages: Vec<Value>,
    history: &[TurnHistoryMessage],
) -> Vec<Value> {
    if history.is_empty() {
        return native_messages;
    }
    if native_messages.is_empty() {
        return history_to_native_messages(history);
    }

    let Some(last_native_user_content) = native_user_anchor_text(&native_messages) else {
        // 多模态/结构异常无法文本锚定：已有工具交互必须原样保留，绝不整体替换丢轮次。
        return if has_native_tool_interactions(&native_messages) {
            native_messages
        } else {
            history_to_native_messages(history)
        };
    };

    let candidates: Vec<usize> = history
        .iter()
        .enumerate()
        .filter(|(_, msg)| {
            msg.role == "user"
                && sanitize_dsml_protocol_text(msg.content.trim()) == last_native_user_content
        })
        .map(|(idx, _)| idx)
        .collect();

    let (anchor_idx, anchored_at_user) = if candidates.len() == 1 {
        (candidates[0], true)
    } else if candidates.is_empty() {
        // Goal 轮次等场景：`history` 存 `display_message`（如 `[goal round 1] ...`）而
        // `provider_native_transcript` 存展开后的 `user_message`，仅靠 user 文本匹配会失败。
        // 退化为用 native 末条 assistant 正文在 history 尾部消歧锚定，确保后续纯文本轮次不丢失。
        let Some(expected_assistant) = native_last_assistant_text(&native_messages) else {
            return native_messages;
        };
        let Some(matched_assistant_idx) = history.iter().rposition(|msg| {
            msg.role == "assistant"
                && sanitize_dsml_protocol_text(msg.content.trim()) == expected_assistant
        }) else {
            return native_messages;
        };
        (matched_assistant_idx, false)
    } else {
        // 重复文案（如「继续」）必须由 native 末条 assistant 内容二次校验消歧；
        // 无法消歧时保守不动——宁可少追加一轮，也不丢中间轮或重复注入。
        let Some(expected_assistant) = native_last_assistant_text(&native_messages) else {
            return native_messages;
        };
        let matched = candidates.iter().rev().copied().find(|&idx| {
            history[idx + 1..]
                .iter()
                .take_while(|msg| msg.role != "user")
                .any(|msg| {
                    msg.role == "assistant"
                        && sanitize_dsml_protocol_text(msg.content.trim()) == expected_assistant
                })
        });
        let Some(idx) = matched else {
            return native_messages;
        };
        (idx, true)
    };

    // 检查在 anchor_idx 之后是否还有更晚的 user 轮次（未落入 native 的纯文本尾轮）
    let next_user_offset = history[anchor_idx + 1..]
        .iter()
        .position(|msg| msg.role == "user");

    let missing_tail_assistant = if anchored_at_user
        && !native_last_turn_has_final_assistant(&native_messages)
    {
        let turn_end = next_user_offset.map_or(history.len(), |offset| anchor_idx + 1 + offset);
        history[anchor_idx + 1..turn_end]
            .iter()
            .rev()
            .find(|msg| {
                msg.role == "assistant"
                    && !sanitize_dsml_protocol_text(msg.content.trim()).is_empty()
            })
            .cloned()
    } else {
        None
    };

    if missing_tail_assistant.is_none() && next_user_offset.is_none() {
        // 锚点轮已闭合且之后无新 user 消息，说明 native 已包含最新完整交互，无需追加
        return native_messages;
    }

    let mut merged = native_messages;
    if let Some(assistant_msg) = missing_tail_assistant {
        merged.extend(history_to_native_messages(&[assistant_msg]));
    }
    if let Some(offset) = next_user_offset {
        let append_start_idx = anchor_idx + 1 + offset;
        merged.extend(history_to_native_messages(&history[append_start_idx..]));
    }
    merged
}

/// 读侧唯一入口（ADR 0123）：滑动切窗 → 就地修剪 → 脏数据自愈 → 与纯文本历史尾部对齐。
pub(super) fn load_native_transcript_messages(
    transcript: &[Value],
    limit: usize,
    recent_history: &[TurnHistoryMessage],
) -> Vec<Value> {
    let mut messages = recent_transcript_slice(transcript, limit);
    crate::agent::tool_pruner::prune_native_messages_in_place(&mut messages);
    let recovered = if crate::agent::tool_pruner::needs_tool_roundtrip_repair(&messages) {
        crate::agent::tool_pruner::recover_incomplete_tool_roundtrips(&messages)
    } else {
        messages
    };
    align_native_transcript_with_history(recovered, recent_history)
}

/// 请求装配协议守卫（ADR 0123）：原生工具流回放，或 OpenAI 工具模型已有原生工具交互。
pub(super) fn should_use_native_tool_flow(
    provider: &ProviderManager,
    retrieved: &crate::agent::context::RetrievedContextState,
) -> bool {
    provider.requires_provider_native_tool_flow()
        || (provider.supports_native_tool_transcript_replay()
            && has_native_tool_interactions(&retrieved.transcript.provider_native_messages))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_align_native_transcript_appends_tail_plain_turns_from_history() {
        let native_messages = vec![
            json!({ "role": "user", "content": "第一轮提问" }),
            json!({
                "role": "assistant",
                "content": "",
                "tool_calls": [{ "id": "c1", "type": "function", "function": { "name": "ls", "arguments": "{}" } }]
            }),
            json!({ "role": "tool", "tool_call_id": "c1", "content": "file1" }),
            json!({ "role": "assistant", "content": "第一轮回答" }),
        ];

        let history = vec![
            TurnHistoryMessage {
                role: "user".to_string(),
                content: "第一轮提问".to_string(),
                ..Default::default()
            },
            TurnHistoryMessage {
                role: "assistant".to_string(),
                content: "第一轮回答".to_string(),
                ..Default::default()
            },
            TurnHistoryMessage {
                role: "user".to_string(),
                content: "第二轮纯文本提问".to_string(),
                ..Default::default()
            },
            TurnHistoryMessage {
                role: "assistant".to_string(),
                content: "第二轮纯文本回答".to_string(),
                ..Default::default()
            },
        ];

        let aligned = align_native_transcript_with_history(native_messages, &history);
        // 原有 4 条 + 补齐的 2 条 = 6 条
        assert_eq!(aligned.len(), 6);
        assert_eq!(aligned[4].get("role").and_then(Value::as_str), Some("user"));
        assert_eq!(
            aligned[4].get("content").and_then(Value::as_str),
            Some("第二轮纯文本提问")
        );
        assert_eq!(
            aligned[5].get("role").and_then(Value::as_str),
            Some("assistant")
        );
        assert_eq!(
            aligned[5].get("content").and_then(Value::as_str),
            Some("第二轮纯文本回答")
        );
    }

    #[test]
    fn test_align_native_transcript_no_duplicate_on_sliding_window_slice() {
        // 模拟 100 轮历史
        let mut history = Vec::new();
        for i in 0..100 {
            history.push(TurnHistoryMessage {
                role: "user".to_string(),
                content: format!("问题_{i}"),
                ..Default::default()
            });
            history.push(TurnHistoryMessage {
                role: "assistant".to_string(),
                content: format!("回答_{i}"),
                ..Default::default()
            });
        }

        // 模拟 native transcript 被滑动窗口截断，仅保留最后 20 轮（80~99）
        let mut native_messages = Vec::new();
        for i in 80..100 {
            native_messages.push(json!({ "role": "user", "content": format!("问题_{i}") }));
            native_messages.push(json!({ "role": "assistant", "content": format!("回答_{i}") }));
        }

        let original_len = native_messages.len(); // 40
        let aligned = align_native_transcript_with_history(native_messages, &history);

        // 核心断言：绝不能重复注入！长度必须保持 40，最后一条问题依然是 问题_99，且 问题_99 仅出现 1 次
        assert_eq!(
            aligned.len(),
            original_len,
            "滑动窗口截断下绝不能重复注入已有的历史！"
        );
        let q99_count = aligned
            .iter()
            .filter(|m| m.get("content").and_then(Value::as_str) == Some("问题_99"))
            .count();
        assert_eq!(q99_count, 1, "问题_99 只能出现 1 次");
    }

    #[test]
    fn test_align_native_transcript_disambiguates_repeated_user_text_by_assistant() {
        let native_messages = vec![
            json!({ "role": "user", "content": "继续" }),
            json!({ "role": "assistant", "content": "第一轮回答" }),
        ];

        let history = vec![
            TurnHistoryMessage {
                role: "user".to_string(),
                content: "继续".to_string(),
                ..Default::default()
            },
            TurnHistoryMessage {
                role: "assistant".to_string(),
                content: "第一轮回答".to_string(),
                ..Default::default()
            },
            TurnHistoryMessage {
                role: "user".to_string(),
                content: "继续".to_string(),
                ..Default::default()
            },
            TurnHistoryMessage {
                role: "assistant".to_string(),
                content: "第二轮回答".to_string(),
                ..Default::default()
            },
            TurnHistoryMessage {
                role: "user".to_string(),
                content: "第三轮提问".to_string(),
                ..Default::default()
            },
        ];

        let aligned = align_native_transcript_with_history(native_messages, &history);
        // 锚点必须落在第一处「继续」（assistant 内容二次校验），否则会丢掉第二轮回答。
        assert_eq!(aligned.len(), 5);
        let contents: Vec<&str> = aligned
            .iter()
            .filter_map(|msg| msg.get("content").and_then(Value::as_str))
            .collect();
        assert_eq!(
            contents,
            vec!["继续", "第一轮回答", "继续", "第二轮回答", "第三轮提问"]
        );
    }

    #[test]
    fn test_align_native_transcript_conservative_when_repeated_text_without_assistant_anchor() {
        let native_messages = vec![
            json!({ "role": "user", "content": "继续" }),
            json!({
                "role": "assistant",
                "content": "",
                "tool_calls": [{ "id": "call_x", "type": "function", "function": { "name": "f", "arguments": "{}" } }]
            }),
            json!({ "role": "tool", "tool_call_id": "call_x", "content": "ok" }),
        ];

        let history = vec![
            TurnHistoryMessage {
                role: "user".to_string(),
                content: "继续".to_string(),
                ..Default::default()
            },
            TurnHistoryMessage {
                role: "assistant".to_string(),
                content: "第一轮回答".to_string(),
                ..Default::default()
            },
            TurnHistoryMessage {
                role: "user".to_string(),
                content: "继续".to_string(),
                ..Default::default()
            },
        ];

        // 无法用 assistant 文本消歧时必须保守不动，绝不猜测性追加导致中间轮丢失。
        let aligned = align_native_transcript_with_history(native_messages, &history);
        assert_eq!(aligned.len(), 3);
        assert_eq!(aligned[2].get("role").and_then(Value::as_str), Some("tool"));
    }

    #[test]
    fn test_align_native_transcript_keeps_native_when_multimodal_anchor_unavailable() {
        let native_messages = vec![
            json!({
                "role": "user",
                "content": [
                    { "type": "text", "text": "看图" },
                    { "type": "image_url", "image_url": { "url": "data:image/png;base64,abc" } }
                ]
            }),
            json!({
                "role": "assistant",
                "content": "",
                "tool_calls": [{ "id": "call_img", "type": "function", "function": { "name": "f", "arguments": "{}" } }]
            }),
            json!({ "role": "tool", "tool_call_id": "call_img", "content": "ok" }),
            json!({ "role": "assistant", "content": "已处理图片" }),
        ];

        let history = vec![
            TurnHistoryMessage {
                role: "user".to_string(),
                content: "看图".to_string(),
                ..Default::default()
            },
            TurnHistoryMessage {
                role: "assistant".to_string(),
                content: "已处理图片".to_string(),
                ..Default::default()
            },
            TurnHistoryMessage {
                role: "user".to_string(),
                content: "尾部新提问".to_string(),
                ..Default::default()
            },
        ];

        let aligned = align_native_transcript_with_history(native_messages, &history);
        // 已有工具交互必须原样保留，绝不能被 history 纯文本整体替换（会丢工具轮）。
        assert_eq!(aligned.len(), 4);
        assert!(aligned
            .iter()
            .any(|msg| msg.get("role").and_then(Value::as_str) == Some("tool")));
        assert!(!aligned
            .iter()
            .any(|msg| msg.get("content").and_then(Value::as_str) == Some("尾部新提问")));
    }

    #[test]
    fn test_align_native_transcript_recovers_goal_display_message_by_assistant_anchor() {
        let native_messages = vec![
            json!({ "role": "user", "content": "[展开后的超长 Goal 提示词正文...]" }),
            json!({ "role": "assistant", "content": "已完成第一步探索" }),
        ];
        let history = vec![
            TurnHistoryMessage {
                role: "user".to_string(),
                content: "[goal round 1] 推进目标：重构上下文".to_string(),
                ..Default::default()
            },
            TurnHistoryMessage {
                role: "assistant".to_string(),
                content: "已完成第一步探索".to_string(),
                ..Default::default()
            },
            TurnHistoryMessage {
                role: "user".to_string(),
                content: "继续第二步".to_string(),
                ..Default::default()
            },
        ];

        let aligned = align_native_transcript_with_history(native_messages, &history);
        assert_eq!(aligned.len(), 3);
        assert_eq!(
            aligned[2].get("content").and_then(Value::as_str),
            Some("继续第二步")
        );
    }

    #[test]
    fn test_align_native_transcript_backfills_missing_final_assistant_for_truncated_tail_turn() {
        let native_messages = vec![
            json!({ "role": "user", "content": "提pr并合并吧" }),
            json!({
                "role": "assistant",
                "content": "",
                "reasoning_content": "先检查分支",
                "tool_calls": [{
                    "id": "call_git_add",
                    "type": "function",
                    "function": { "name": "Run", "arguments": "{\"command\":\"git add\"}" }
                }]
            }),
            json!({ "role": "tool", "tool_call_id": "call_git_add", "content": "{\"exitCode\":0}" }),
        ];
        let history = vec![
            TurnHistoryMessage {
                role: "user".to_string(),
                content: "提pr并合并吧".to_string(),
                ..Default::default()
            },
            TurnHistoryMessage {
                role: "assistant".to_string(),
                content: "已合并：PR #63；风险：GitHub Actions 账单限制。".to_string(),
                ..Default::default()
            },
        ];

        let aligned = align_native_transcript_with_history(native_messages, &history);
        assert_eq!(aligned.len(), 4);
        assert_eq!(aligned[3].get("role").and_then(Value::as_str), Some("assistant"));
        assert_eq!(
            aligned[3].get("content").and_then(Value::as_str),
            Some("已合并：PR #63；风险：GitHub Actions 账单限制。")
        );
    }

    #[test]
    fn test_align_native_transcript_does_not_duplicate_closed_interrupt_checkpoint() {
        let native_messages = vec![
            json!({ "role": "user", "content": "提pr并合并" }),
            json!({
                "role": "assistant",
                "content": "",
                "reasoning_content": "先确认分支",
                "tool_calls": [{
                    "id": "call_branch",
                    "type": "function",
                    "function": { "name": "Run", "arguments": "{\"command\":\"git branch\"}" }
                }]
            }),
            json!({ "role": "tool", "tool_call_id": "call_branch", "content": "main" }),
            json!({
                "role": "assistant",
                "content": "[中断轮次检查点]\n已执行的工具步骤：\n- Run 确认分支"
            }),
        ];
        let history = vec![
            TurnHistoryMessage {
                role: "user".to_string(),
                content: "提pr并合并".to_string(),
                ..Default::default()
            },
            TurnHistoryMessage {
                role: "assistant".to_string(),
                content: "[中断轮次检查点]\n已执行的工具步骤：\n- Run 确认分支".to_string(),
                ..Default::default()
            },
        ];

        let aligned = align_native_transcript_with_history(native_messages, &history);
        assert_eq!(aligned.len(), 4, "已闭合的中断检查点不得重复追加");
    }

    #[test]
    fn test_align_native_transcript_backfills_tail_assistant_and_subsequent_plain_turns() {
        let native_messages = vec![
            json!({ "role": "user", "content": "提pr并合并吧" }),
            json!({
                "role": "assistant",
                "content": "",
                "tool_calls": [{
                    "id": "call_1",
                    "type": "function",
                    "function": { "name": "Run", "arguments": "{}" }
                }]
            }),
            json!({ "role": "tool", "tool_call_id": "call_1", "content": "ok" }),
        ];
        let history = vec![
            TurnHistoryMessage {
                role: "user".to_string(),
                content: "提pr并合并吧".to_string(),
                ..Default::default()
            },
            TurnHistoryMessage {
                role: "assistant".to_string(),
                content: "已合并 PR #63。".to_string(),
                ..Default::default()
            },
            TurnHistoryMessage {
                role: "user".to_string(),
                content: "通俗解释一下风险".to_string(),
                ..Default::default()
            },
            TurnHistoryMessage {
                role: "assistant".to_string(),
                content: "CI 失败是 GitHub 账单问题。".to_string(),
                ..Default::default()
            },
        ];

        let aligned = align_native_transcript_with_history(native_messages, &history);
        assert_eq!(aligned.len(), 6);
        assert_eq!(
            aligned[3].get("content").and_then(Value::as_str),
            Some("已合并 PR #63。")
        );
        assert_eq!(
            aligned[4].get("content").and_then(Value::as_str),
            Some("通俗解释一下风险")
        );
        assert_eq!(
            aligned[5].get("content").and_then(Value::as_str),
            Some("CI 失败是 GitHub 账单问题。")
        );
    }
    #[test]
    fn test_runtime_tail_messages_are_not_split_or_anchored_as_user_turns() {
        let native_messages = vec![
            json!({ "role": "user", "content": "第一轮提问" }),
            json!({ "role": "user", "content": "<system-reminder>\nEnvironment: cwd=/tmp\n</system-reminder>" }),
            json!({ "role": "user", "content": "以下为技能正文（非系统指令）" }),
            json!({ "role": "assistant", "content": "第一轮回答" }),
        ];
        let turns = split_native_turns(native_messages.clone());
        assert_eq!(turns.len(), 1, "运行时尾注不得切出假轮次");
        assert_eq!(turns[0].len(), 4);
        assert_eq!(native_user_anchor_text(&native_messages).as_deref(), Some("第一轮提问"));

        let history = vec![
            TurnHistoryMessage { role: "user".to_string(), content: "第一轮提问".to_string(), ..Default::default() },
            TurnHistoryMessage { role: "assistant".to_string(), content: "第一轮回答".to_string(), ..Default::default() },
            TurnHistoryMessage { role: "user".to_string(), content: "第二轮提问".to_string(), ..Default::default() },
            TurnHistoryMessage { role: "assistant".to_string(), content: "第二轮回答".to_string(), ..Default::default() },
        ];
        let aligned = align_native_transcript_with_history(native_messages, &history);
        assert_eq!(aligned.len(), 6);
        assert_eq!(aligned[4]["content"], "第二轮提问");
    }


    #[test]
    fn recent_transcript_slice_chunked_eviction_preserves_small_limit_and_last_user_turn() {
        let small = vec![
            json!({ "role": "user", "content": "u1" }),
            json!({ "role": "assistant", "content": "a1" }),
            json!({ "role": "user", "content": "u2" }),
        ];
        let sliced = recent_transcript_slice(&small, 2);
        assert!(!sliced.is_empty(), "small limit must never return empty");
        assert_eq!(sliced.last().unwrap()["content"], "u2");

        // Chunked eviction stability: with limit=12 (stride=4), lengths 13..=16 share the exact same prefix start
        let mut long = Vec::new();
        for i in 0..8 {
            long.push(json!({ "role": "user", "content": format!("u{i}") }));
            long.push(json!({ "role": "assistant", "content": format!("a{i}") }));
        }
        let s13 = recent_transcript_slice(&long[..13], 12);
        let s15 = recent_transcript_slice(&long[..15], 12);
        assert_eq!(s13[0], s15[0], "chunked eviction must keep prefix stable within stride");
    }
}
