# Agent Note: Ask 会话注入使用模型可见工具名，且仅在真实 resume 时才续轮

Status: implemented

## Problem

TUI 会话 `pa_01a2780b-9587-7af2-a6eb-a822bc0b6e15` 中，用户作答 Ask 后连续出现两次 400 `INVALID_TOOL_CALL`，并伴随一次多余轮次。逐层取证后确认是两个彼此独立、可分别触发的缺陷。

**缺陷一：注入把描述符 id 当线缆工具名发出。**

Ask 作答在有 graph ask-wait 绑定时由 `graph_resume_ask` 落点，无绑定时退化为**会话级一次性注入**（`GraphAskResumeInjection`，见 `crates/pony-agent-core/src/agent/control_plane/ask_plan_commands.rs::build_session_injection`）。下一轮由 `crates/pony-agent-core/src/agent/runtime/turn_prep.rs::inject_ask_resume_into_planning_request` 把注入拼成一对原生消息：一条 assistant `tool_calls` + 一条 `role = "tool"` 的终结结果，插在当前 user 消息之前，让模型看到"工具被作答"而不是新起一轮。

该注入的 `tool_name` 取自 `AskResumeTool::as_str()`，返回的是**描述符 id**：`builtin:ask_user` / `builtin:plan_control`。而线缆上的模型可见工具名是 `Ask` / `ExitPlanMode`（真源 `crates/pony-protocol/src/tool_contract/names.rs`）。`openai_safe_tool_name` 只做 `.` → `__dot__` 的字符替换，不做语义映射，于是上游收到的 `function.name` 是 `builtin:ask_user`。上游网关以 `INVALID_TOOL_CALL` 拒绝。

判据：同一时刻原轮的真实工具调用（`Run` / `Read` 等）全部正常，只有注入这一对合成消息被拒 ⇒ 失败面精确落在注入的工具名上，与上下文长度、tool 数量、模型能力无关。

**缺陷二：`graph_resume_ask` 的三种 `Ok` 语义被压成一种，导致误起并发续轮。**

`graph_resume_ask` 有三条成功返回路径：

1. 真实 resume（有 ask-wait 绑定且 CAS 通过）⇒ 需要续轮；
2. 无 ask-wait 绑定但答案已由会话注入落点 ⇒ 返回 `{"resumed": false, "landed": "session_injection"}`，**原轮仍在跑并会自己消费注入**，不需要新起一轮；
3. 幂等重放 ⇒ 返回 `{"resumed": false, "landed": "already_landed"}`，同样不需要续轮。

但 `crates/pony-tui/src/tui/runtime_bridge/control_requests.rs::submit_ask_answer_json` 只写了 `Ok(_) => resume_target = Some(run_id)`，把三者一律当成"需要续轮"。于是第 2 种情形下宿主新起一轮去抢同一个 graph run，撞上 `Graph run ... already has an active turn`，`continue_ask_resume_turn_stream_checked` 回落到通用入口再发一次请求 —— 这一次请求同样带着缺陷一造出的非法工具名，形成第二条 400。用户侧看到的就是"刚答完 Ask 就断了"。

## Decision

**一、注入的工具名必须是模型可见名，且归一化收在两个点。**

- `build_session_injection` 不再用 `AskResumeTool::as_str()`（描述符 id）填充 `tool_name` 与 `terminal_result["toolName"]`，改为填充模型可见名（`Ask` / `ExitPlanMode`），映射走 `crates/pony-protocol/src/tool_contract/names.rs` 的既有单点真源，不新增第二份映射表。
- `inject_ask_resume_into_planning_request` 在构造 `ToolCall` 时对 `injection.tool_name` 再做一次 `product_visible_tool_name` 归一化。这是**防线而非唯一防线**：已落盘的注入（跨版本、崩溃恢复、sweep 重建）可能带着旧名，必须在出线缆前的最后一跳收敛。

**二、续轮决策必须读 `resumed`，不读 `Ok`。**

- `graph_resume_ask` 真实 resume 的成功返回补显式 `"resumed": true`，与既有两处 `"resumed": false` 对称；`landed` 的既有取值（`resume` / `session_injection` / `already_landed`）保持不变，因为已有冻结验收测试按字面量断言它们。
- `submit_ask_answer_json` 改为只在 `resumed == true` 时返回 `Some(run_id)`；`resumed == false` 返回 `None` 并落一条结构化日志说明"答案已由会话注入落点、不新起续轮"。缺失该键的返回按**不续轮**处理：少起一轮的代价是用户多发一条消息，多起一轮的代价是撞并发 turn 再叠加一次上游失败。

## Alternatives considered

1. **只在 `inject_ask_resume_into_planning_request` 做归一化，不动 `build_session_injection`。** 否决：注入对象本身会落盘（`GraphRunStore` 的 ask 注入队列、`session_turn_traces`），脏名字会长期驻留并在每次读盘时重复暴露；只在消费端擦洗等于把修复成本摊到每个未来消费者身上。
2. **只改 `build_session_injection`，不做出线缆前的归一化。** 否决：无法覆盖历史已落盘注入与 `sweep_unlanded_answer_landings` 重建路径，故障会在升级后继续复现一段时间，且难以判断"修没修好"。
3. **把 `builtin:ask_user` 直接加进 `openai_safe_tool_name` 的映射表。** 否决：`openai_safe_tool_name` 的职责是"字符合法化"（`.` → `__dot__`），不是"语义命名"；把语义映射塞进去会让它同时承担两件事，且映射真源与 `tool_contract/names.rs` 分裂成两份。
4. **让 TUI 按 `landed` 字符串判定续轮（`landed == "resume"`）。** 否决：`landed` 描述的是"答案落点"，不是"要不要续轮"；两者当前恰好一一对应，但语义不同源，未来加落点形态就会静默错判。用显式布尔 `resumed` 让契约自解释。
5. **在 `graph_resume_ask` 里对"无绑定"直接返回 `Err`，让 TUI 走失败分支。** 否决：无绑定 + 会话注入落点是**合法的成功路径**（ADR 0074 明确答案不得静默丢弃），报错会把它降级成失败并弹出误导性错误文案。

## Consequences

- 作答 Ask 后，只有在 graph run 真的被恢复时才新起续轮；会话注入落点与幂等重放不再制造并发轮次，`already has an active turn` 这条回落路径不再被正常流程触发。
- Ask 注入的合成工具调用与真实工具调用在线缆上同形（都用模型可见名），上游不再因工具名非法而拒绝整轮请求。
- 已落盘的旧注入在消费端被归一化，升级后无需清库。
- `graph_resume_ask` 的返回体新增 `resumed: true` 键属于 additive 线缆变更：不读该键的既有消费方行为不变。
- 未覆盖面：本决策不解决上游配额耗尽（`NATIVE_QUOTA_INSUFFICIENT` / 429）与模型切换漂移，那是 provider 冷却与 failover 的独立议题。
