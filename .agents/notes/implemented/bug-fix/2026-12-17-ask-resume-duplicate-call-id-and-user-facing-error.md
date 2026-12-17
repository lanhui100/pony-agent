# Agent Note: Ask 恢复注入派生唯一 call_id，并在出线与消息区收敛用户可见错误

Status: implemented

## Problem

会话 `pa_01a2817a-b76e-7060-ac1d-238f2db60fb3` 切到 `gemini-app2api/gemini-neon` 后连续出现 `400 INVALID_TOOL_CALL`（turn-14、turn-15 的流式与同步请求均失败），切回 `deepseek-free` 则正常（turn-13、turn-16）。

逐层取证确认两条独立缺陷：

1. **Ask 恢复注入复用了历史中已存在的 `call_id`。**
   `provider_native_transcript` 里 Ask 挂起前的 pending 调用（`call_00_2ry4gshul2o7c9fxzy670mq1`，带 pending tool 结果）已经落盘；用户作答后，`inject_ask_resume_into_planning_request` 又把 `GraphAskResumeInjection.call_id`（同一 id）拼成 assistant `tool_calls` + 终结 tool 结果的合成 pair 注入请求，落盘后历史里出现两个同 id 的 `Ask` 调用。
   `deepseek-free` 不校验历史 `call_id` 唯一性，所以此前未暴露；`gemini-app2api` 的 `openai-contract.mjs` 在回放 `messages` 时对 `tool_calls[].id` 做全局唯一校验（`seen.has(callId)`），命中即以 `INVALID_TOOL_CALL` 400 拒绝整轮请求。`pony-provider` 的 `normalize_openai_messages` 此前只补 reasoning 占位，不重写重复 id，因此脏历史原样出线。
2. **消息区失败终态丢掉了具体错误文案。**
   `SettledTurnOutcome::Failed` 在 `status_dwell.rs::settled_turn_summary` 固定返回「本轮失败」，`UiEvent::StreamFailed` 算出的 `user_facing_error_summary` 只写入状态字段；用户看到的持久消息只有 `✘ 本轮失败 · 工具 N 次`，看不到错误原因（且 `user_facing_error_summary` 只是散落常量，缺少 `bad_request` / `INVALID_TOOL_CALL` 映射）。

## Decision

> 相关前案：[`2026-12-15-ask-resume-injection-toolname-and-false-resume.md`](2026-12-15-ask-resume-injection-toolname-and-false-resume.md)（Ask 注入工具名归一化与续轮三态）。本条沿用其中「出线缆前的最后归一化是防线，不是唯一防线」的原则，处理同一注入链路上的 `call_id` 冲突与用户错误文案枚举。

1. **源头修复（`crates/pony-agent-core/src/agent/runtime/turn_prep.rs`）**：`inject_ask_resume_into_planning_request` 在物化 `request.native_messages` 后，先收集历史中已用的 `tool_calls[].id` 与 `tool_call_id`；若 `injection.call_id` 已被占用，则由 `unique_ask_resume_call_id` 派生 `{base}_r{n}` 唯一别名（base 截断至 240 字符、跳过已占后缀）。返回的 assistant/tool 消息对与该新 id 同步，历史中原始 pending pair 保持不变。
2. **出线前防御归一化（`crates/pony-provider/src/provider/wire_format.rs`）**：`normalize_openai_messages` 按顺序扫描 assistant `tool_calls`；遇到已出现过的 id 时派生 `{base}_r{n}` 唯一别名，并把该 id 的待改队列登记给后续对应的 `role = "tool"` 消息，同步重写其 `tool_call_id`。首次出现的 id 与无重复历史保持不变，保证已落盘脏会话无需新开会话即可继续请求。
3. **面向用户的错误枚举 + 消息区终态行（`crates/pony-tui/src/tui/errors.rs` / `status_dwell.rs` / `host_events.rs`）**：
   - 新增 `UserFacingError` 枚举：`Auth` / `RateLimited(String)` / `InvalidToolCall` / `BadRequest` / `Transient` / `Generic`，`from_error_at` 是唯一分类入口（顺序：`INVALID_TOOL_CALL` 定向识别 → `auth` → 限流/配额 → transient → `bad_request` → generic），`summary()` 给出受控用户文案；`user_facing_error_summary_at` 委托该枚举。
   - 新增 `ERROR_SUMMARY_PREFIX = "错误："`、`ERROR_SUMMARY_BAD_REQUEST`、`ERROR_SUMMARY_INVALID_TOOL_CALL` 常量；`system_message_severity` 把该前缀识别为 `Error`，消息区渲染层据此补 `✘` 并染 DANGER。
   - `SettledTurnOutcome::Failed(UserFacingError)` 携带枚举；`settled_turn_summary` 输出 `错误：{summary}`（保留 ` · 工具 N 次` 后缀）。`UiEvent::StreamFailed` 用同一 `UserFacingError::from_error(&err)` 同时驱动状态摘要与轮末消息行。

## Alternatives considered

1. **只在发送前做重复 id 归一化，不改 Ask 注入源头。** 否决：脏历史和新注入会持续产生非法 `call_id`，每次都要靠防线擦洗；源头与防线两层同时修才能既止新病又兼容旧会话。
2. **只在 `inject_ask_resume_into_planning_request` 生成唯一 id，不做 `normalize_openai_messages` 防御。** 否决：已落盘的 `provider_native_transcript` 无法靠代码回滚；旧会话切到严格上游仍会 400，必须在出线前兜底。
3. **把历史中的 pending Ask pair 替换成最终答案，而不是派生新 id。** 否决：pending pair 是已发生的真实工具往返，替换会改变既有步骤记录语义并可能触碰 `GraphAskResumeInjection` / 持久化契约；追加新 id 的最小侵入语义是模型看到原本 pending 的 Ask 和后续带答案的 Ask。
4. **保留「本轮失败」并在状态栏另显原因。** 否决：终态后状态行停止渲染，用户看到的持久信息只有无信息量的「本轮失败」；按 2026-12-17 用户裁决改为消息区 `✘ 错误：XXX`。
5. **继续用散落字符串常量做错误映射，不引入枚举。** 否决：映射分支无类型收敛，新增错误类别只能改字符串表，无法让 `SettledTurnOutcome` 结构化携带错误种类；枚举 + `summary()` 是单点真源。

## Consequences

- 旧会话中已落盘的重复 `call_id` 在下次 OpenAI 兼容请求会被重写为唯一别名，`gemini-app2api` 等严格上游不再因重复 id 拒绝整轮；无重复历史的请求行为不变。
- 后续 Ask 恢复注入在历史已含同一 `call_id` 时派生新 id，避免再次落盘重复历史；`SettledTurnOutcome` 不再 `Copy`（改为 `Clone`），`status_dwell` 相关测试已更新。
- 400 类错误（无 `INVALID_TOOL_CALL`）现在映射到 `ERROR_SUMMARY_BAD_REQUEST`，`INVALID_TOOL_CALL` 映射到专用文案；原 auth / 限流 / 瞬态 / 通用文案保持不变。
- 失败轮消息区显示 `错误：XXX`，`system_message_severity` 将其判为 `Error`；状态行/消息区共享同一枚举文案。
- 未覆盖：上游配额 429 的恢复窗口文案、其它 provider 协议（Anthropic）的错误游标归一化未在本条决策范围内。
