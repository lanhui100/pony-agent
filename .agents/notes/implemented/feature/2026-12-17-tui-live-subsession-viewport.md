# Agent Note: TUI 实时子智能体/队友会话视口（DSH 风格）

Status: implemented

## Problem

在 `pony-tui` 中，用户打开 `Ctrl+T` 任务抽屉的 `Agents` 面板并选择运行中的子智能体或队友时，存在两类体验与架构断层：

1. **流式期不可切入且无实时视图**：主会话在飞流式期间，进入子会话被流式门禁直接拦截；即便切入，也只能靠轮询已落盘的历史消息看到「已提交」的旧片段，无法像主会话一样实时观看子智能体正在生成的思考过程、工具调用、流式输出与实时指标。
2. **全局单例流式槽位导致跨会话串台风险**：`TuiState` 原本假设同一时刻只有一个活跃流式会话，`current_turn_id` 为单槽 `Option<String>`，且 `QueuedAutoSubmit` 依赖无标签的二次 `InputKey(Enter)` 回灌。一旦允许主会话与子智能体/队友并发流式并无损切换视口，旧设计会引发跨会话 `Esc`/`Ctrl+C` 误取消、跨会话队列误发、以及切换回主会话后流式态丢失。

## Decision

采用三阶段演进方案，在 `pony-agent-core` 与 `pony-tui` 之间建立按 `session_id` 分区的非破坏性实时视口架构：

1. **Phase 1 — 会话作用域实时缓冲与子智能体流式观察器**：
   - 在 `pony-agent-core::agent::tools::subagent_runtime` 中引入进程级全局观察器槽位（`set_subagent_event_observer` / `SubagentEventObserver`），在 `SubagentCollectorSink::emit` 中先透传实时 `HostEvent` 再写入本地采集器。
   - 在 `pony-tui` 新增 `session_live_view.rs`，定义 `SessionLiveView`、`LiveViewOrigin`（`BackgroundOnly` vs `CapturedFromViewport`）、`BackgroundTurnLifecycle` 与 `SubagentObserverSink` / `SubagentEventObserverGuard`（RAII 安装与卸载），并通过 `UiEvent::SessionStream { session_id, event }` 信封将主会话、子智能体、队友的流式事件按 `session_id` 路由到当前视口或后台 `session_live_views` 缓冲。
2. **Phase 2 — 无损视口切换与跨会话隔离**：
   - 将 `current_turn_id` 升级为按 `session_id` 分区的 `CurrentTurnIdRegistry`（`Arc<Mutex<HashMap<String, String>>>`），配合 `CurrentTurnIdGuard` RAII 守卫在每轮正常结束、挂起、中止或 panic 时仅在 `turn_id` 匹配时清理，杜绝 goal 续轮残留与跨会话误停。
   - 新增 `switch_viewport_session_non_destructive`：切出时保留原会话在飞流式状态与排队消息，切入时无损还原目标实时缓冲并与持久化历史正确拼接（前置持久化 Turn 1 并偏移 `active_assistant_index`）。
   - 流式期放行 `Ctrl+T` 抽屉选人进入、`/main`、`/back`、`Ctrl+↑`/`Ctrl+←`/`Ctrl+→` 导航；在后台运行中的子智能体视口下，拦截 `Esc`/`Ctrl+C`/普通提交/插队 steer，给出非破坏性提示并保留主会话在飞流。
   - 将 `queue_dispatch_payload` 与 `UiEvent::QueuedAutoSubmit { session_id }` 作用域化，原地提交（消除二次无标签 `InputKey(Enter)` 竞态）并在跨会话切换时自动回队原会话并清理残留输入。
3. **Phase 3 — 实时只读交互体验与边界收口**：
   - 在 `render/composer.rs` 为运行中子智能体实时视口提供清晰占位文案（`子智能体后台运行中（实时视图）`），已完成子智能体、队友与主会话保持默认提示。
   - 补齐 `CurrentTurnIdGuard`、`requeue_for_session`、`TurnSuspended` 清理 `stopping_turn_id` 及窄终端/多状态渲染回归单测。

## Alternatives considered

1. **方案 A：仅靠定时轮询持久化存储（SQLite/JSONL）刷新子会话详情页**
   - 优点：无需改动 `pony-agent-core` 的 `SubagentCollectorSink`，不引入内存态 `SessionLiveView`。
   - 缺点：工具执行中、思考增量与逐字流式输出在落盘前完全不可见，且无法解决「主会话流式期间无损切换再返回主会话」的状态保存问题，无法达到 DSH 实时视口体验。
2. **方案 B：在 TUI 中为每个子智能体起独立 `TuiState` 实例**
   - 优点：字段隔离最直观。
   - 缺点：`TuiState` 持有终端尺寸、模态面板、抽屉状态、主题与偏好配置等全局 UI 壳层，多份 `TuiState` 会导致状态同步碎片化并大幅增加内存与维护成本；相比之下，仅将「会话流式正文/指标/队列/生命周期」抽离为 `SessionLiveView` 并在切换时换入换出更加轻量且边界清晰。
3. **方案 C：保留二次 `UiEvent::InputKey(Enter)` 回灌并在 `handle_normal_enter` 事后拦截跨会话提交**
   - 优点：改动略小。
   - 缺点：仍存在 `QueuedAutoSubmit` 与合成 `Enter` 之间的事件队列交错窗口，用户在此期间切入空闲队友或主会话时可能把原会话排队消息误发到目标会话；直接原地调用 `handle_normal_enter` 彻底消除该窗口。

## Verification

- `cargo test -p pony-tui --lib`：全量单测通过（覆盖会话级实时缓冲、无损视口切换、`CurrentTurnIdGuard` 隔离与清理、运行中子智能体只读占位提示等）。
- `cargo test -p pony-agent-core --test subagent_event_observer`：4/4 通过。
- `cargo clippy --no-deps -p pony-tui --lib`：改动文件 0 警告。
- `node scripts/check-file-size.mjs --baseline scripts/file-size-baseline.json`：0 new violation。
- `node scripts/backlog.mjs lint`：通过。
