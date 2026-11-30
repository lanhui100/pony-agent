# Agent Note: 停止因 reasoning_content 缺失在装载期截断 native transcript

Status: implemented

## Problem

真实 TUI 会话 `pa_01a22b4e-c75e-7fe3-921e-284e171b05e7`（使用 `ponyllm / deepseek-free`）暴露出严重的跨轮次失忆与历史倒退缺陷：

1. **上游合法产出无 `reasoning_content` 的消息**：在该会话中，Turn 1 末步回复（`reason_tok=0`）、Turn 3 第 29 步 `git commit` 工具调用（`reason_tok=1` 空白被 trim 为 `null`）、第 31 步 `gh pr create` 工具调用（`reason_tok=None`）以及 Turn 3 末步回复（`reason_tok=1`）均合法落盘为 `reasoning_content: null`。
2. **装载期误杀截断**：`.agents/notes/archived/bug-fix/2026-11-13-reasoning-gap-truncate-before-first-gap.md`（取代前身，已归档）确立的 `sanitize_provider_native_transcript` / `first_legacy_reasoning_gap`（`crates/pony-storage/src/session/transcript_sanitize.rs`）假设「一旦会话出现过一次非空 `reasoning_content`，后续所有带 `tool_calls` 或紧跟 `tool` 结果的 `assistant` 消息若缺失 `reasoning_content` 必致上游 HTTP 400」，因此在 `SessionStore::snapshot_at` 装载时直接执行 `truncate(gap_index)`。
   - 在 Turn 4 开局时，该逻辑命中 Turn 3 的 `git commit` 步骤，直接砍掉 Turn 3 后半程 22 条消息（包含 `commit`、`push`、PR #63 创建与合入、CI 账单失败排查及最终回答），使发给模型的上下文停留在 `git add` 暂存阶段，导致模型回答风险时完全遗忘已合并 PR 与账单风险，甚至在下一轮继续要求提 PR。
   - 若冷重启恢复该会话，首条缺口在 Turn 1 末步（下标 12），将一次性砍掉 Turn 1 末句至 Turn 6 共 80 条记录。
3. **判据前提已不成立且与发包层重复**：同一轮 Turn 3 在出现 `reasoning_content: null` 的 `tool_calls` 步骤后仍连续成功发出 10 次上游请求、零 400，因为协议发送出口 `crates/pony-provider/src/provider/wire_format.rs` 的 `normalize_openai_assistant_message` 已为带 `tool_calls` 但缺失 `reasoning_content` 的消息自动补齐占位文本；而无 `tool_calls` 的最终 `assistant` 回复跨轮次并不需要 `reasoning_content`。
4. **尾部对齐盲区放大截断后果**：`crates/pony-agent-core/src/agent/context_window.rs` 的 `align_native_transcript_with_history` 在锚定最后一条 `user` 后，仅检查其后是否有更晚的 `user`（`next_user_offset`），无法察觉「尾轮被截断、停在 `tool` 结果而缺少最终 `assistant` 回复」的情况，放任半截上下文直达模型。

相关历史设计基线：`.agents/notes/implemented/architecture/2026-11-11-multi-turn-tool-context-pruning-dsh.md`。

## Decision

全面取代 `.agents/notes/archived/bug-fix/2026-11-13-reasoning-gap-truncate-before-first-gap.md` 的「装载期截断」策略，将协议兼容收口至发送层并加固读侧尾轮对齐：

1. **移除装载期 reasoning-gap 破坏性截断**：
   - 在 `crates/pony-storage/src/session/transcript_sanitize.rs` 中移除 `first_legacy_reasoning_gap` 判据与 `truncate(gap_index)` 分支。
   - `sanitize_provider_native_transcript` 仅保留 `pony_protocol::tool_pruner::repair_and_filter_tool_roundtrips` 的工具调用配对与孤儿结果自愈职责，绝不因 `reasoning_content` 缺失而丢弃已落盘的真实对话历史。
2. **协议适配单点收口至发送出口（`wire_format.rs`）**：
   - 在 `crates/pony-provider/src/provider/wire_format.rs` 的 `normalize_openai_assistant_message` 中统一处理缺失 `reasoning_content`：
     - 带非空 `tool_calls` 且 `reasoning_content` 缺失/为空/为 `null` 时，继续填充 `TOOL_CALL_REASONING_PLACEHOLDER`；
     - 非空字符串或结构化（数组/对象）`reasoning_content` 原样保留；
     - **不带** `tool_calls` 且 `reasoning_content` 缺失/为空/为 `null` 时，省略 `reasoning_content` 键（不发送 `"reasoning_content": null`），既避免严格 OpenAI 兼容上游拒收 `null` 字段，也不污染原始持久化记录。
3. **加固读侧尾轮完整性补齐（`context_window.rs`）**：
   - 在 `crates/pony-agent-core/src/agent/context_window.rs` 的 `align_native_transcript_with_history` 中新增 `native_last_turn_has_final_assistant` 校验：当锚定在 `user` 上且 `native_messages` 尾轮未以终态 `assistant` 回复闭合（包括未带中断检查点而停在 `tool` 或 `tool_calls`），而 `history` 中该轮次范围内已记录最终 `assistant` 回复时，自动从 `history` 补齐该条最终回复，再按原逻辑追加后续纯文本轮次；已闭合的中断检查点与无法消歧的重复 `user` 文案保持保守不动。

## Alternatives considered

- **A. 仅豁免无 `tool_calls` 的末条回复，保留带 `tool_calls` 的 reasoning-gap 截断**：落选。实证 `pa_01a22b4e` Turn 3 第 29 步 `git commit` 与第 31 步 `gh pr create` 均为带 `tool_calls` 但 `reasoning_content: null`，该方案仍会在 Turn 4 开局于第 29 步处腰斩 Turn 3 后 22 条记录。
- **B. 在写入侧持久化时把缺失 `reasoning_content` 强制改写为占位文本**：落选。这会把协议层兜底字符串写死进原始会话真相源，且无法修复 `sessions.db` 中已存在的历史记录（如 `pa_01a22b4e`）。
- **C. 维持 2026-11-13 截断策略并仅依赖人工提示或重跑**：落选。任何多步工具任务中只要上游偶发省略一次思考链，后续所有轮次与冷重启就会不可逆地失忆，破坏基本多轮对话可靠性。

## Consequences

- 正常及历史会话（包括 `pa_01a22b4e` 等已落盘会话）在跨轮对话与重启恢复时不再因 `reasoning_content` 为 `null` / 缺失而被截断或清空。
- 存储层（`pony-storage`）与协议适配层（`pony-provider`）职责彻底正交：存储只保证结构配对合法与原样保真，发送出口负责各家上游协议的 `reasoning_content` 形态适配。
- `crates/pony-storage/src/session/tests/native_context.rs` 中原锁定旧截断行为的 3 个测试迁移为「保留缺失 `reasoning_content` 的消息」契约测试，并新增 `pa_01a22b4e` 全形态回归测试与 `context_window.rs` 尾轮补齐测试。
