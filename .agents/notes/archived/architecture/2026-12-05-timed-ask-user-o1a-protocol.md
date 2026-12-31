# Agent Note: O1-A `ask_user` Timed 形态协议与有界前台等待（B1795745933149）

Status: implemented

## Context

按 `docs/analysis/goal-ask-blocking-audit-2026-11-26.md` §4 O1-A，此前 `ask_user` 只有单一的 `WaitingHost` 硬挂起形态：任何一次 `ask_user` 调用都会立即将整轮 turn 置为 `suspended` 并中断自动续轮，且不存在超时返回机制。当模型只需要向用户确认一个非阻塞问题、同时仍有可推进的独立工作时，无法在超时后继续推进当前 turn。

## Decision

1. **协议层（`crates/pony-protocol`）**：
   - 在 `TOOL_ASK_USER`（`crates/pony-protocol/src/tool_contract/schema.rs`）入参中新增可选整型字段 `timeoutSeconds`（默认 120 秒、有效范围 `0..=3600`、传 `-1` 表示硬等并挂起本轮）；同步更新 `tool_surface_singularity.rs` 的 `builtin:ask_user` 契约金标（`0x62d2e1507fbb41a4`）。
   - 在 `crates/pony-protocol/src/control_types.rs` 定义 `DEFAULT_ASK_TIMEOUT_SECONDS = 120`、`ASK_HARD_WAIT_TIMEOUT_SECONDS = -1`、`MAX_ASK_TIMEOUT_SECONDS = 3600`、`AskWaitMode::{HardWait, Timed { timeout_secs }}` 及 fail-closed 解析器 `parse_ask_wait_mode`（非法整数或非整数直接拒绝）。
   - 在 `DispatchBudgetConfig` 新增 `default_ask_timeout_seconds: Option<i64>`（`Default` 为 `None`，保持既有同步单测的 `WaitingHost` 契约零破坏；显式传入 `timeoutSeconds >= 0` 或宿主配置 `Some(120)` 即启用 timed 形态）。
2. **调度层（`crates/pony-tools/src/timed_ask.rs` + `dispatcher.rs`）**：
   - 新增独立模块 `timed_ask.rs`（`TimedAskSignal`，基于独立 `Mutex + Condvar`，与 `pending_requests` 锁严格分离，遵守单锁纪律）。
   - `persist_pending_request` 在 `WaitingHost` 分支先校验 `parse_ask_wait_mode`（非法参数直接 fail-closed 返回 `invalid_arguments` 且不落盘），再照常持久化 `PendingControlRequest`（`PendingControlRequestKind::Interaction`、`state = Pending`）至 `ask_store` 与 `pending_requests`。
   - `AskWaitMode::HardWait` 保持原样返回 `ToolOutcome::pending(WaitingHost)`；`AskWaitMode::Timed { timeout_secs }` 在 `TimedAskSignal` 上以 50ms 切片有界等待（响应 `CancellationToken` 与 `turn_cancelled`）：
     - 超时前被 `answer_ask` 消费：`consume_control_request` 释放 `pending_requests` 锁后唤醒等待方，直接返回 `{ pending: false, answered: true, callId, requestId, answer }`，同 turn 内联续跑；
     - 超时前被 `cancel_ask` 消费：返回 `{ pending: false, cancelled: true, callId, requestId, message }`；
     - 超时仍未回答：**保留 `PendingControlRequest` 为 `Pending`（不作废、后续仍可通过 `answer_ask` 作答）**，返回 `{ pending: true, callId, requestId, timeoutSeconds, message }` 供模型继续推进独立工作。
3. **双端待答态 UI（Desktop + TUI）**：
   - 桌面端 `src/components/ask/AskUserToolCallCard.vue` 支持 `result`/`output` 字段解析：当 `matchingPending` 存在且处于 timed 模式时展示「待答 · 已保留可随时作答」徽章；当工具结果含 `pending === true` 且 `matchingPending` 尚未同步时，即使 `tool.status === "done"` 也强制保持 `waiting` 态，绝不误显「已回答 / 已完成」。
   - TUI `crates/pony-tui/src/tui/protocol.rs`（`AskUserState::timed_pending_timeout_seconds` / `with_timed_timeout`）与 `ask_panel.rs`（`render_ask_inline` 标题栏集成 `ask_timed_pending_hint` 并配单测）完成 TUI 待答态渲染；生产宿主通过 `HostControlPlaneBuilder::with_default_timed_ask()` 在 `crates/pony-tui/src/tui/runtime_bridge/bootstrap.rs` 与 `src-tauri/src/lib.rs` 默认启用 120s timed 语义。

## Alternatives considered

- **把 `DispatchBudgetConfig::default()` 的 `default_ask_timeout_seconds` 直接设为 `Some(120)`**：落选——所有未传 `timeoutSeconds` 的既有单线程同步测试调用 `dispatch("builtin:ask_user")` 时会阻塞等待 120 秒并破坏既有 `WaitingHost` 断言。改为 `Default::default()` 保持 `None`、同时任何显式 `timeoutSeconds >= 0` 立即走 timed、生产宿主可显式注入 `Some(120)`，兼顾协议默认语义与零回归。
- **超时后自动将 `PendingControlRequest` 置为 `Expired`**：落选——违背 ADR 0074（墙钟不回收用户待答问题）与 O1-A「问题保留可答」的核心要求。

## Consequences

- 正向：模型可通过 `timeoutSeconds` 在同 turn 内接收及时回答，或在超时后拿到 `{ pending: true, callId, requestId, message }` 继续推进不依赖该回答的独立工作，同时问题持久保留在待答列表中；`-1` 仍提供精确硬等语义。
- 约束：`builtin:ask_user` schema 变更后若再修改，须同步评审并更新 `tool_surface_singularity.rs` 金标。
