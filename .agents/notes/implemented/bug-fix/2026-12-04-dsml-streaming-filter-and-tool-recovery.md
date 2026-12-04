# Agent Note: 有状态流式 DSML 协议隔离与工具调用还原

Status: implemented

## Problem

真实 TUI 会话 `pa_01a23e6e-a59f-7f51-85a5-b73f7dbd2f26`（`ponyllm / deepseek-free`）在第 30 跳调用工具时，上游未走结构化 `delta.tool_calls`，而是将 DeepSeek V3.2 单竖线 DSML 工具调用文本（`<｜DSML｜function_calls>` / `<｜DSML｜invoke name="Run">` / `<｜DSML｜parameter ...>`）直接输出进 `delta.content`。

现有清洗链路存在三处结构性缺口：

1. **SSE 解析层无状态逐分片替换**：`crates/pony-provider/src/provider/openai_sse.rs` 在 `push_payload` 中对每个孤立 SSE 分片直接调用 `sanitize_dsml_protocol_text(&delta_text)`。跨分片切开的标签中，含 `|DSML|` 的半截被替换成占位符 `［工具调用］`，不含 `|DSML|` 的 `<`、属性及参数正文（如 ` string="true">gh pr checks...`、` invoke>`）被原样放行并拼接，直接流出并写入历史库。
2. **协议覆盖与多行参数不足**：`crates/pony-protocol/src/dsml.rs` 与 `crates/pony-tui/src/tui/errors.rs` 的尾部前缀表仅列了双竖线 `<｜｜DSML｜｜ calls>` 等形态，未覆盖单竖线 `<｜DSML｜function_calls>` 及其闭标签、也缺少多行参数体与跨分片状态机。
3. **无工具还原且假完成**：因为 `delta.tool_calls` 为空而 `output_text` 被拼出非空碎片，运行时将该轮当成最终自然语言答复以 `completed` 提前结束，工具调用未执行，且上游污染的碎片被持久化进 `normalized_messages` 与 `provider_native_transcript_json`。

## Decision

承接 [`2026-11-12-interrupted-turn-content-preservation.md`](2026-11-12-interrupted-turn-content-preservation.md) 的「折叠不写回、展示与载体分层」原则，将 DSML 处理升级为**有状态流式协议隔离 + 完整块工具调用还原**：

1. **有状态流式扫描器与解析器（`crates/pony-protocol/src/dsml.rs`）**：
   - 新增 `DsmlStreamFilter`（`push` / `finish`）、`DsmlStreamFinish` 与 `ParsedDsmlToolCall`。在非 fenced 代码块上下文中缓冲潜在 `<` 标签前缀；一旦识别单/双竖线 `|dsml|`（大小写/全半角混合不敏感），整体拦截整个协议块（支持 `function_calls` / `calls` / `invoke` / `parameter` 及多行参数体与内嵌尖括号/管道符），绝不向可见流发射 `［工具调用］` 碎片。
   - 在 `finish()` 时解析完整闭合的 `<invoke>` 为 `ParsedDsmlToolCall`（按 `string="false"` 尝试解析 JSON 字面量，否则按原样字符串保留），同时容忍 stop-token 截掉外层 `</...function_calls>` 但内层 `<invoke>` 完整闭合的场景；若块残缺/未闭合，标记 `had_malformed_block = true` 且不产出残缺调用。
   - `strip_dsml_protocol_text` 与 `sanitize_dsml_protocol_text` 统一复用 `DsmlStreamFilter`，保持既有单次调用折叠语义与全部冻结验收测试（`tui_session_resilience*`、`interrupted_turn_*`、`tui_thinking_bottom_gap`）兼容；并扩展 `is_dsml_fragment_line` 只读兼容清理历史脏行（如 `［工具调用］ invoke name=...`、`［工具调用］ string="true">...`）。
2. **SSE 与同步 OpenAI 路径接入（`crates/pony-provider/src/provider/openai_sse.rs`、`crates/pony-provider/src/provider/mod.rs`）**：
   - `OpenAiSseAccumulator` 持有 `DsmlStreamFilter`，在 `push_payload` 流式过滤并推迟可疑前缀到 `finish` 收口。
   - `finish` 仅在原生 `tool_calls` 为空且 `dsml_finish` 无畸形块时，将还原的 `ParsedDsmlToolCall` 转为带 `call_dsml_<uuid>` 标识的标准 `ToolCall` 继续执行（经现有 `normalize_tool_directive` 与审批链）；若只收到未闭合/畸形 DSML 且无正文，fail-closed 返回错误走既有重试/fallback，绝不假完成。
   - 非流式同步路径（`send_openai_tool_followup_batch_request`、`send_openai_tool_followup_request`、`send_openai_tool_decision_request`）通过 `resolve_openai_sync_dsml` 同步剥离并还原，并重建不含原始 DSML 的 `assistant_message`。
3. **TUI 半截识别同步（`crates/pony-tui/src/tui/errors.rs`）**：
   - 扩展 `dsml_partial_tail_len` 统一归一化单/双竖线与 `function_calls` 变体，保持普通 `<` / `</` 逐字保真。

## Alternatives considered

- **方案 B（仅流式彻底清洗，不还原工具调用，整段 DSML 按空响应报错重试）**：否决。虽然可消除乱码和假完成，但长轮次（如 30 跳发版流程）遇到上游偶发文本漏协议时会浪费进度或直接终止；在完整且格式合法的 DSML 块场景下还原为标准 `ToolCall` 并复用既有工具校验与审批链，收益明显更高且对畸形块仍坚持 fail-closed。
- **继续修补无状态正则/逐 chunk `sanitize_dsml_protocol_text`**：否决。无状态函数无法知道前一个 SSE chunk 末尾的 `<` 或 `<｜` 是否属于跨片 DSML 标签，也无法拦截跨越多行的参数值碎片，根因无法闭合。

## Consequences

- 上游偶发将单/双竖线 DSML 漏入 `content` 时，流式正文与持久化消息不再出现 `［工具调用］` + 标签/参数碎片；完整工具调用可被自动恢复并进入现有工具执行与审批流程。
- 畸形或被截断的 DSML 文本块不再以残片假完成，而是明确失败并交给既有重试/回退链路处理。
- 历史数据库（`sessions.db`）不做破坏性迁移，旧脏行在展示与回灌读取时通过 `is_dsml_fragment_line` 兼容清理。
- 本决策不新增 crate 级外部依赖，仅在 `pony-protocol`、`pony-provider`、`pony-tui` 既有边界内收敛实现。
