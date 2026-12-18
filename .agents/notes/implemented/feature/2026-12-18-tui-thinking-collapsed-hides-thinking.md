# Agent Note: TUI「折叠思考」改为完全不显示思考块

Status: implemented

## Problem

用户反馈：在 TUI 里把思考收起后，对话流里仍会留下一行 `✻ 思考 · N 行 · 已折叠` 占位摘要。
TUI 没有针对该摘要行的点击 / 按键展开交互，想读思考只能回到 `/settings` 关闭开关整体展开；
这行摘要既不能展开、也读不到内容，只是持续占用消息区一行并混进正文排版。

旧设计（`.agents/notes/archived/feature/2026-11-07-tui-process-fold-scroll-settings.md`，原 ADR 0079 契约 C4）
把「折叠思考」定义为单行摘要，出发点是提示「思考仍在、可恢复」。但同一套偏好里已经有独立的
`hide_process`（隐藏全部过程）与「隐藏思考」组合，摘要行的存在意义仅剩可发现性，而实际没有任何
就地展开入口，体验上就是噪点。

## Decision

1. `thinking_collapsed == true` 时，`MessageRole::Thinking` 在渲染层直接返回空块（0 行），
   不再渲染任何摘要行；数据仍保留在 `messages` 与会话历史里（与 `hide_process` 同一条「渲染层过滤、
   数据不删」路径，`crates/pony-tui/src/tui/render/messages.rs` 的 `message_lines_and_meta_with_ctx` 顶部早退）。
2. 删除摘要文案函数 `thinking_fold_label` 及其导出面（检索收据：`grep -rn "thinking_fold_label" crates/`
   除定义与验收测试外无生产消费者，测试已同步改）。
3. 「折叠思考」正名为「隐藏思考」：`/settings` 面板标签、说明（「思考块不显示（原文仍保留在会话历史）」）、
   切换提示文案同步更名；持久化字段 `thinking_collapsed` / `thinkingCollapsed` 键名保持不变（兼容既有
   `tui-preferences.json`）。
4. 两个开关语义明确分工（互不替代）：`thinking_collapsed` 只隐藏思考块、工具调用照常显示；
   `hide_process`（`Ctrl+O` /「隐藏 Agent 过程」）仍隐藏思考 + 工具调用 + 工具结果。
5. 启动页 `Ctrl+O` 快捷键说明从「展开/折叠思考过程」修正为「显示/隐藏 Agent 过程」，与
   `crates/pony-tui/src/tui/shortcuts.rs` 及实际行为（切换 `hide_process`）一致。
6. 验收测试 `crates/pony-tui/tests/tui_suite/tui_process_fold_acceptance.rs` 的 A4/A11/A14 断言同步更新为
   「隐藏思考 = 0 行 / 不出现正文与旧摘要文案 / 不连带隐藏工具」。

本决策取代旧 ADR 0079 契约 C4 的「单行摘要」形态，其余条款（滚动条、`/settings` 面板、`hide_process`、
偏好落盘）保持不变。

## Alternatives considered

1. **保留 `✻ 思考 · N 行 · 已折叠` 摘要行**：沿用旧契约但用户明确反馈是噪点；既然没有就地展开入口，
   提示「可恢复」的价值落空，且每轮思考多占一行。
2. **把「折叠思考」并入 `hide_process`，删掉独立开关**：破坏 `tui-preferences.json` 既有键兼容，
   并抹掉「只隐藏思考、保留工具调用」这一合法组合。
3. **缩短为更小占位（如 `✻ 思考`）**：仍然占一行且不能展开，只减少字数没有解决根本噪声。

## Consequences

- 消息区更干净：默认（产品默认 `hide_process = true` 且 `thinking_collapsed = true`）下看到的行为不变；
  用户手动关闭「隐藏 Agent 过程」时，思考块也不再留占位行，只显示工具调用与正文。
- 可恢复性：偏好字段名未变；旧版本 TUI 读新写入的偏好仍能理解 `thinkingCollapsed`。
- 删除面：`thinking_fold_label` 不再导出；后续若要恢复摘要行，需同时恢复该函数与旧 C4 断言。
