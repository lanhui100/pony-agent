# Agent Note: Ctrl+T Agents 页签改为直接进子会话 + 勾选标记统一灰

Status: implemented

## Problem

两处用户可见的体验问题，都在 `Ctrl+T` 任务抽屉这条链路上：

1. **进入子智能体退化成一个覆盖层面板**。`crates/pony-tui/src/tui/runtime_bridge/session_ops.rs`
   的 `enter_selected_agent_session` 在「主会话流式中（或在飞轮次未结算）」时，把 Enter/点击
   改道到 `agent_preview::open_agent_preview`，弹出一个只读预览模态（`InteractionMode::AgentPreview`）。
   用户看到的是「一个面板」，而不是与主会话一致的消息时间线 + 输入框界面；同一个抽屉里
   `Ctrl+←/→` 却走会话切换。两条路径语义分裂。
2. **勾选标记带强调色**。`✓` / `✔` 在多个面板里各自上色：状态条任务摘要用 `ACCENT`，
   任务看板/目标/子智能体完成态用 `SUCCESS`，模型面板的开关行选中时用 `ACCENT`。
   在整套陶土暖灰的暗色界面里，这些彩色勾选成为突兀的视觉噪点。

## Decision

### 1. Agents 页签统一走会话切换

删除流式期的「只读预览」改道：`enter_selected_agent_session` 现在无论主会话是否流式，
都走 `enter_teammate_session` / `enter_subagent_session` / `return_to_main_session`，
即**与 `Ctrl+←/→` 同一条路径**。本轮在飞时由 `sub_session_switch_blocked` 拦下并给出
「本轮进行中：先停止或等待结束后再切换会话」的可读提示，抽屉保持打开。

拦截不是保守选择而是正确性要求：TUI 的运行时事件（`UiEvent::StreamDelta` / `StreamToolCall`
等）**不携带会话身份**，流式中切走会把在飞轮次的增量继续写进新会话，造成串流。

### 2. 勾选标记统一灰色 token

`crates/pony-tui/src/tui/theme.rs` 新增语义 token：

```rust
pub const CHECK: Color = MUTED;
```

所有 `✓` / `✔` 一律使用它，禁止再按语义/强调色上色：

- `status_bar.rs` 任务摘要的 `✓`（原 `ACCENT`）；
- `task_center.rs` 目标完成态、任务完成态、子智能体完成态（原 `SUCCESS`）；
- `jobs_panel.rs` 作业完成图标（原 `SUCCESS`）；
- `job_detail.rs` 顶栏徽标：图标拆成独立 span，**完成态 `✔` 用 `CHECK`**，
  运行/失败/被杀仍走 `status_style`（语义色），文案保留语义色；
- `render/panels.rs` 任务看板的行首 `✔`：新增 `list_row_marked` 把标记拆成独立 span 用 `CHECK`；
- `model_window_editor.rs` 开关行：`✓` / `✗` 拆成独立 span（启用 `CHECK`，禁用与同行同档 `faint()`），
  焦点仍由 `▸` 与文字色表达；
- `render/messages.rs` 工具完成 `GLYPH_DONE`（原 `SUCCESS`）。

## Removed surface

- `crates/pony-tui/src/tui/agent_preview.rs`（整文件，`AgentPreviewState` / `AgentPreviewEntry` /
  `open_agent_preview` / `refresh_agent_preview` / `scroll_*` / `render_agent_preview` / `close_agent_preview`）；
- `InteractionMode::AgentPreview` 变体、`TuiState::agent_preview` 字段与两处 `reset` 分支；
- `queue.rs` 的模态清单项、`status_bar.rs` 的名册刷新条件与 `refresh_agent_preview` 调用、
  `event_loop/mod.rs` 的滚轮分支、`keys_modal.rs` 的模态按键块、`render/mod.rs` 的渲染分支、
  `tui.rs` 的模块声明与 `pub use`；
- `tests/task_center_acp_and_jobs_tests.rs` 的两个预览专项用例（替换为拦截行为用例
  `streaming_enter_subagent_is_blocked_with_notice_and_keeps_drawer_open` 与
  `streaming_return_to_main_is_blocked_with_notice_and_keeps_sub_session`）。

检索收据（确认无残留消费者）：

```text
$ rg --fixed-strings 'agent_preview' crates/pony-tui/src crates/pony-tui/tests
NO_MATCH(exit=1)
```

## Reintroduction conditions

若将来要恢复「主会话流式中查看子智能体进展」，必须**先**满足以下任一条件再动手，
否则串流回归：

1. 运行时事件带上会话身份（`UiEvent` 流式变体携带 `session_id`，事件循环按当前会话过滤），
   使流式中切换会话不会把旧轮次增量写进新会话；或
2. 实现真正的后台轮次隔离（切走的轮次继续在自己的缓冲区里推进，切回时合并），
   而不是依赖「不切会话」这一约束。

满足其一后，重新引入的应是**完整会话视图**（复用主消息时间线 + 输入框），而不是只读面板。

## Alternatives considered

- **保留预览面板、只把它放大成全屏**：仍然是覆盖层，进不去输入框与真实会话作用域，
  没有解决「与主会话一致的界面」这一诉求，只是把问题做大。
- **流式中直接允许切换会话**：实现最省事，但 `UiEvent` 流式事件不带会话身份，
  切走后主会话的增量会写进子会话（串流），属于正确性缺陷，不可接受。
- **流式中先自动停止主会话本轮再切换**：会打断用户正在进行的轮次，且停止主会话可能连带
  终止其 spawn 的子智能体，把「查看进展」变成「杀掉进展」。
- **保留 `✓` / `✔` 的语义色，只把 `ACCENT` 换成 `SUCCESS`**：治标不治本——用户诉求是
  「统一灰」，彩色勾选在任何强调色下都是噪点。

## Consequences

- Agents 页签与 `Ctrl+←/→` 的行为完全一致：空闲时进主界面，本轮在飞时给统一提示。
- 流式期不再有「偷看子智能体进展」的入口；需要该能力时按 `## Reintroduction conditions` 重新立项。
- 勾选标记从语义色中剥离后，`SUCCESS` 仍用于其它成功语义（如作业状态文案），语义不被稀释；
  后续新增 `✓` / `✔` 一律走 `theme::CHECK`。
