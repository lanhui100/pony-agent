# 契约矩阵 · 子智能体 / 队友会话详情主视图（C 级）

任务：点击 subagent / teammate 时，无论运行中还是已完成，都能像主会话一样展示完整会话详情。
参考实现：`/home/dm/deepseek-harness`（一等会话 + `SubagentAddress` + 单一 follow 快照/增量通道 + 复用主对话区渲染）。

## 0. 根因（侦察收据，path:line）

| # | 断层 | 证据 |
|---|---|---|
| R1 | 前端不复用主会话渲染：点击只开拍平抽屉 + 2s 轮询 | `src/components/team/SubSessionDrawer.vue:93-176`；挂载点 `src/components/HomeSidebar.vue:238-241`；入口 `src/components/team/TeamRosterPanel.vue:76-103` |
| R2 | 运行中无实时流：子代理 sink 只收集不外发 | `crates/pony-agent-core/src/agent/subagent_runtime.rs:1311-1421`（`SubagentStreamCollectorSink` 无转发出口）；宿主事件表只按主会话 turn_id 注册 `crates/pony-agent-core/src/agent/control_plane/mod.rs:1685-1795` |
| R3 | 已完成/重进读取缺口：查询前未 hydrate，稀疏模式返回缺省快照 | `src-tauri/src/commands/history.rs:39-56` → `crates/pony-agent-core/src/agent/control_plane/history_commands.rs:348-405`；稀疏拒绝点 `crates/pony-storage/src/session/store_sparse.rs:16-17,420`；TUI 已正确先 hydrate：`crates/pony-tui/src/tui/runtime_bridge/session_ops.rs:817,975` |

## 1. 契约条目（冻结，实现须逐条满足）

### C1 · 后端按需装载（R3）
- `load_session_runtime_view` 在 `session_id` 非空时，先 `hydrate_session(session_id)` 再读快照。
- 不改返回结构与既有语义；`session_id` 为空时行为不变。
- 验收：对「已落盘但未装载」的子会话（`subagent-*` / `team-*`），调用后 `message_state.messages` 或 `session.history` 非空。

### C2 · 子代理实时事件镜像（R2）
- 新增进程级观察者注册点：`set_subagent_event_observer(Arc<dyn TurnEventSink>)` / `clear_subagent_event_observer()`。
- `SubagentStreamCollectorSink::emit` 在自身收集之后，若观察者存在则**原样转发** `(name, payload)`。
- 转发不得改变收集语义（终态判定/`into_turn_result` 结果逐字不变）；观察者缺失时零开销。
- 验收：注入 recording observer 跑一次子代理 turn ⇒ 收到 `turn:delta` 与终态事件，且 `payload.sessionId == 子会话 id`。

### C3 · 前端子会话视图状态（R1）
- `useRuntimeStore` 新增 state `subSessionTarget: { sessionId, parentSessionId, title, kind, status } | null`；getter `isInSubSession`。
- action `openSubSessionView(target)`：写入 target 后 `await this.switchSession(target.sessionId)`。
- action `closeSubSessionView()`：取 `parentSessionId` 后清 target 并 `switchSession(parentSessionId)`。
- 验收：open 后 `sessionId === 子会话 id` 且 `subSessionTarget` 有值；close 后回父会话且 target 为 null。

### C4 · 子会话实时渲染复用（R2）
- 当 `sessionId` 为子会话 id 时，携带同 `sessionId` 的 `turn:*` 事件走主渲染路径（`isEventForCurrentSession` 已满足，不得新增过滤阻断）。
- 验收：子会话为当前会话时，`turn:delta` 写入 `messages`/流式缓冲，`turn:completed` 收口 `isSubmitting=false`。

### C5 · UI 血缘条与输入框分流（R1）
- `HomeWorkspace` 顶部在子会话下渲染血缘条：返回主会话按钮 + 标题 + 状态徽标 + 类型标签。
- 底部输入框：`kind === "subagent"` 只读（保留停止按钮，禁止发送）；`kind === "teammate"` 可发送（经 `team_send_message`）。
- 验收：子会话下渲染 `data-testid="subsession-lineage-bar"`；subagent 下 composer 发送被禁用；teammate 下可提交。

### C6 · 点击入口切换（R1）
- `TeamRosterPanel` 成员/子代理点击 → 调用 `openSubSessionView`（进入主视图），不再只依赖抽屉。
- 验收：点击后 `subSessionTarget` 有值且 `sessionId` 为目标子会话。

### C7 · 新增 Tauri 命令 `team_send_message`（C5 依赖）
- 参数 `session_id`（宿主会话）、`target`、`message`；调用 core `send_message_in_workspace_for_host`（宿主归属校验 fail-closed）。
- 验收：无宿主会话 id 时拒绝；正常路径返回 `delivery_state`。

## 2. 非目标（Non-Goals）
- 不重写 TUI 子会话导航（TUI 已具备进入 + hydrate + 占位补全，本轮仅保证 core 契约不回归）。
- 不引入会话持久化 schema 变更（不新增表/列）。
- 不做子会话分页/懒加载优化（沿用现有全量视图）。

## 3. NFR（B/C 级轻量档）
- 外部调用超时：无新增外部 IO；观察者转发为进程内调用，不得阻塞 turn（仅内存写）。
- 结构化日志：新增观察者注册/转发失败走 `eprintln!` 既有风格，不新增裸 panic。
- 并发：观察者槽用 `Mutex<Option<...>>`，转发在锁外执行避免持锁回调。
- 资源释放：观察者随 Tauri 启动注册一次，进程级生命周期；不引入每轮泄漏。
