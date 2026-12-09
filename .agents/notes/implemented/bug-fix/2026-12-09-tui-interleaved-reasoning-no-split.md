# Agent Note: 修复 TUI 消息流中同一句话被交错 `✻ .` 思考碎片劈成两段的问题

Status: implemented

## Problem

在 TUI 流式对话中，若上游响应在思考切换正文边界（或正文流输出途中）把残留思考文本（如单个 `.`）紧随或交错带在正文增量旁，可能出现：

1. 同一个 SSE chunk 同时包含 `content` 与 `reasoning_content` 时，`OpenAiSseAccumulator::push_payload` 与 `collect_openai_sse_message` 先发射 `ProviderStreamChunk::Text`、后发射 `ProviderStreamChunk::Reasoning`，与下游 `Reasoning -> Text` 约定相反；
2. 经 `StreamReasoningBatcher` 与 `StreamDeltaCoalescer` 聚合后，正文首段先上屏，尾随思考碎片（如 `.`）在下一增量抵达时才 emit；
3. `TuiState::apply_stream_reasoning` 只判断末尾消息是否为 `Thinking`：当末尾正处于 `Assistant` 流式输出时直接新增一条 `Thinking` 消息，导致后续正文 `append_assistant_chunk` 再开第二条 `Assistant`，渲染层再为 `Thinking` 加空行与 `✻ ` 前缀，把同一句话从中间劈成两段。

## Decision

在 Provider 与 TUI 两层同时做确定性收敛：

1. **Provider 层统一同包顺序**：在 `crates/pony-provider/src/provider/openai_sse.rs` 的 `OpenAiSseAccumulator::push_payload` 与 `collect_openai_sse_message` 中，同一 SSE `delta` 同时存在 `reasoning_content` 与 `content` 时先发出 `ProviderStreamChunk::Reasoning`、再发出 `ProviderStreamChunk::Text`，与 `StreamDeltaCoalescer::into_frames`、`batch_followup_stream.rs` 和 `turn_sink.rs` 的顺序契约对齐。
2. **TUI 状态层兜底防劈裂**：
   - 在 `TuiState` 新增 `active_assistant_index: Option<usize>` 追踪当前跳末尾正在流式输出的正文消息下标，在 `begin_turn_usage`、`add_user_message`、`add_or_update_tool_event`、`rollback_streaming_message`、`apply_stop_terminal`、`reset_session_scope`、`clear_messages` 以及 `StreamCompleted`/`StreamFailed` 等边界清零（避免跨轮或跨工具调用倒插）；
   - `apply_stream_reasoning` 当检测到末尾仍是本跳 `active_assistant_index` 时：
     - 若紧邻该正文之前已有本跳未封口的 `Thinking` 块，则原地归并到该 `Thinking` 块末尾，并置 `render_cache.cache_msg_count = usize::MAX` 触发完整布局重算；
     - 若此前无本跳 `Thinking` 块，则将思考块前置插入到当前正文之前，并同步更新 `active_assistant_index`；
     - 两种情况下均不将已在输出的 `RuntimeMode::Responding` 倒切回 `RuntimeMode::Thinking`。

## Alternatives considered

- **只在 Provider 层调换顺序而不改 TUI**：落选。网关分片或模型在正文输出中途发出交错 thinking chunk 时，同一 chunk 之外的思考分片仍会在正文之后到达；只在同包内调序无法覆盖跨 chunk 场景。
- **在 TUI 层直接丢弃正在输出正文期间到达的思考分片**：落选。会静默丢失推理内容，违背「正文与思考两条通道都不许丢」契约。
- **在 `TuiState` 中将 `Thinking` 与 `Assistant` 合并为单条结构体（类似桌面端）**：落选。`TuiState.messages` 的扁平消息列表、`hide_process` / `thinking_collapsed` 与大量 `tui_suite` 契约测试均按独立 `MessageRole::Thinking` 消息块设计，改动半径过大且无必要。

## Consequences

- **正向**：无论源头同 chunk 并带还是跨 chunk 交错到达的思考碎片（如 `.`），同一回复正文在消息列表和终屏渲染中始终保持单条连续。
- **兼容**：保留原有独立 `MessageRole::Thinking` 消息模型、`begin_turn_usage()` 跨轮思考封口与所有既有 `tui_thinking_bottom_gap` 契约。
- **验证**：`crates/pony-provider/src/provider/openai_sse.rs` 与 `crates/pony-tui/tests/tui_suite/tui_thinking_bottom_gap.rs` 新增单测及回归测试，`pony-provider` / `pony-tui` 测试与 lint 全部通过。
