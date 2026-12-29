//! provider native transcript 的装载期清洗（自 `session/store.rs` 外移）。
//!
//! 职责：仅负责工具调用往返结构闭合自愈（`repair_and_filter_tool_roundtrips`）。
//! reasoning 模型的 `reasoning_content` 缺失是上游合法输出，由协议发送层
//! （`pony-provider` `wire_format.rs`）统一兜底适配；装载期绝不因缺少思维链
//! 而截断或清空已落盘的真实对话历史（ADR `2026-11-30-stop-truncating-transcript-on-missing-reasoning`）。

use super::types::SessionState;

pub(super) fn sanitize_provider_native_transcript(session: &mut SessionState) -> bool {
    // 若存在未闭合的工具调用或孤儿 tool 结果，在持久化层执行就地自愈与过滤（单一真源状态机），
    // 补齐 synthetic 取消占位并闭合工具往返，丢弃无主孤儿，杜绝 HTTP 400（ADR 0123）。
    let (healed, roundtrip_mutated) = pony_protocol::tool_pruner::repair_and_filter_tool_roundtrips(
        &session.provider_native_transcript,
    );
    if roundtrip_mutated {
        session.provider_native_transcript = healed;
        return true;
    }

    false
}
