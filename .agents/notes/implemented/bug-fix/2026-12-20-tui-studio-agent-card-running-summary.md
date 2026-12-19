# Agent Note: 工坊模式智能体卡片投影运行态摘要与工具 description

Status: implemented

## Problem

工坊模式（Studio Mode）的智能体卡片摘要是用户判断「这个子 agent 正在做什么」的唯一实时信号，
但旧实现读错了状态源：主理卡片直接读 `status_text`，该字段在开轮时被写成 `Thinking...` 后整轮不再
更新，于是长时间停在「Thinking...」；搭档卡片仅显示 `role · 耗时` 或 `description · 耗时`，且
状态判定用子串匹配把 `inactive` 误判成 `active`（空闲搭档永远显示运行中）、把 `interrupted` 误判成
异常，导致卡片长期显示忙碌与动画；外援/搭档卡片也未读取 `session_live_views` 中各自会话的实时
运行态。用户要求：卡片按生命周期展示「思考中 / 生成中 / 工具调用摘要」，其中生成期只显示「生成中」
不追加工具计数，工具执行期若工具调用带 `description`（面向用户的动作摘要）则只显示该摘要。

## Decision

1. **状态词真源共享**：在 `crates/pony-tui/src/tui/render/metrics.rs` 抽出 `RunningStatusFields`
   （`TuiState` 与后台 `SessionLiveView` 共用）与 `running_agent_summary`；`turn_lifecycle` 与
   `status_word_base` 同源委托，避免工坊卡片另起一套状态词口径。等待首字节纳入运行生命周期判据。
2. **卡片摘要口径**：思考期「思考中」、生成期只「生成中」、覆盖态（停止/重试/阶段/等首字节）
   取状态词；工具执行期取 `ToolActivity::running_description()`（工具调用 `description`），
   无 description、占位兜底句或截断后仍为占位句时回落「运行中 · 工具名」；工具收口后立即回生成期，
   不保留旧描述。
3. **协议占位句过滤**：`crates/pony-tui/src/tui/status_dwell.rs` 提供
   `is_placeholder_tool_description`（`Tool call in progress.` / `Tool call finished with status…` /
   `当前待执行 … 个子调用`）；`runtime_bridge/turn_sink.rs` 在三处工具事件截断前过滤并回落到参数
   摘要/标题，`state.rs::history_tool_detail` 复用同一判定。
4. **生命周期对齐**：主视口 `TurnStarted` 与后台 `SessionLiveView::begin_turn` 同入 `Connecting`；
   `TurnSuspended` 主/后台均落 `WaitingApproval` 并清 `provider_retry/provider_phase/upstream_idle`，
   挂起态搭档/外援卡片显示 NeedsYou「待拍板」；`StreamToolCall` 清理重试/阶段覆盖位；
   `ModelCallStarted` 拒绝 `Settled` 后迟到事件。工坊网格/详情下后台会话事件触发合并重绘。
5. **窄卡展示**：`studio/render.rs` 以 `ellipsize_card_summary` 对超宽摘要加省略号并清理尾部悬空 `·`；
   主理卡片不再读取 `Instant::now()` 拼接耗时，保持纯投影。

## Related

- 卡片投影：`crates/pony-tui/src/tui/studio/model.rs`
- 卡片渲染：`crates/pony-tui/src/tui/studio/render.rs`
- 后台实时视图：`crates/pony-tui/src/tui/session_live_view.rs`

## Alternatives considered

- **把卡片摘要继续建立在 `status_text` 上，只让事件层同步刷新 `status_text`**：会在多处事件点复制
  文案合成，且与主消息流状态词真源分叉；工具 description 仍无法进入摘要，故不选。
- **生成期继续追加「N 个工具 · 最近 X」**：用户明确只要「生成中」，且窄卡片 16–18 列会被计数挤掉
  真正重要的动作摘要，故不选。
- **工具期直接显示 `工具标题 · 描述` 或 `工具标题 · 参数`**：标题与占位句冗余，面向用户的信息是
  description；无 description 的工具才回落工具名，故不选。
- **在卡片模型层做全局宽度适配**：模型不感知终端布局且被多调用点复用；在渲染层统一省略收尾成本更低，
  并能保留既有 `now_ms` 注入耗时口径，故不选。

## Consequences

- 工坊卡片与主消息流状态行共用状态词真源，后续状态词调整不再双处漂移；历史工具摘要同步过滤占位句。
- 后台会话轮次起点补齐 `Connecting`，`TurnSuspended` 复位覆盖位，消除了挂起/续轮窗口的陈旧运行摘要。
- 摘要宽度收窄为右栏窄卡预留省略号，剩余风险是并行工具批次仍由 `ToolActivity` 单 running 槽
  只展示最后一个调用描述；协议侧新增占位句形态时需同步扩充 `is_placeholder_tool_description`。
