# 子智能体 / 队友会话详情复用主会话视图

Status: implemented

Backlog: B1797377863212
契约: `.dev-team/contract-matrix-subagent-session-view.md`

## Problem

桌面上点击侧栏「团队」面板里的子智能体（subagent）或队友（teammate），过去只弹出一个
拍平渲染的抽屉（`src/components/team/SubSessionDrawer.vue`），靠 2 秒轮询刷新。它既不
复用主会话的完整消息流（Markdown / 思考过程 / 工具卡片 / 流式动效），也拿不到运行中的
实时增量，且重进历史时常拿到空内容。结果是「点进去看不到东西」——用户无法像看主会话一样
看子会话。

参考实现 `/home/dm/deepseek-harness` 的做法是：**子会话不是特殊实体，而是一等会话**，
通过 `SubagentAddress{parentSessionId, childSessionId, mode}` 挂在父会话下；点击即
`openSession(address)` 切入主对话区复用同一套渲染组件；历史与实时共用同一条
`session.follow`（首帧快照 + 后续增量）通道。因此「已完成」与「进行中」不是两条代码路径。

## Decision

采用与参考实现同构的最小改造，三条主线：

1. **读取面补齐（C1）**：`HostControlPlane::load_session_runtime_view` 在 `session_id`
   非空时先 `hydrate_session(id)` 再读快照。稀疏会话存储下未装载的会话会被
   `snapshot_at_readonly` 拒绝并返回缺省快照（`store_sparse.rs` 的
   `session_read_unloaded_denied`），这是「历史空白」的直接成因。TUI 早已在
   `session_ops.rs` 里先 hydrate，桌面端漏了这一步——本次把调用顺序契约补齐在 core 层，
   让两个宿主共用同一正确行为。

2. **实时面补齐（C2）**：`SubagentStreamCollectorSink` 过去只把增量攒在自己肚子里等整轮
   结束，没有任何外发出口。新增进程级观察者槽
   `set_subagent_event_observer(Arc<dyn TurnEventSink>)`，sink 在完成自身收集后
   **原样转发** `(name, payload)` 给观察者；转发在锁外执行（先 clone Arc 再释放锁），
   避免持锁回调。观察者缺失时零开销，收集语义（终态判定 / `into_turn_result`）逐字不变。
   桌面端在启动时注册一个 `TauriTurnEventSink` 形态的观察者，于是子会话的
   `turn:delta` / `turn:tool` / 终态事件与主会话走同一套 Tauri 事件通道。

3. **展示面复用（C3-C6）**：前端新增 `runtimeStore.subSessionTarget` 与
   `openSubSessionView` / `closeSubSessionView`，点击团队面板条目即切入主对话区
   （复用 `HomeWorkspace` + `WorkspaceTurnItem` 全套渲染）；顶部渲染血缘条
   （返回主会话 / 标题 / 状态 / 类型），底部输入框按类型分流：subagent 只读（保留停止），
   teammate 可发送（经新增的 `team_send_message`，走宿主归属校验 fail-closed）。

## Alternatives considered

- **继续增强抽屉（保留独立渲染栈）**：成本最低，但要重写一套消息流 / 思考 / 工具卡片 /
  流式动效渲染，与主会话长期双维护、必然漂移；且用户诉求本身就是「像主会话一样」。
  放弃。
- **把子会话提升为左侧会话栏的一等条目**：会污染会话列表语义（子会话生命周期随父会话），
  且 `isMainSessionId` 已明确把 `subagent-*` / `team-*` 排除在侧栏之外。放弃。
- **轮询间隔调小到 200ms 换取「准实时」**：仍是轮询，丢帧与抖动不可避免，且对 SQLite
  造成持续压力。放弃。
- **在 sink 内直接持有 Tauri AppHandle**：会把桌面依赖塞进 core（违反 Rust 核心与前端
  职责分离的架构不变量）。改为「core 定义观察者 trait 槽 + 宿主注册实现」。采纳后者。

## Consequences

- 新增公开 API（additive）：`set_subagent_event_observer` / `clear_subagent_event_observer`；
  Tauri 命令 `team_send_message`；前端 store 键与 action。
- 无持久化 schema 变更，无既有签名/序列化字段变更。
- TUI 侧行为不变（其进入子会话路径本就先 hydrate），但 C1 让 core 层契约对两个宿主统一。

## Verification

见 `.dev-team/contract-matrix-subagent-session-view.md` 的 C1-C7 逐条验收，以及
`.dev-team/red-receipt-subsession-view.md`（红相）与合并后全量门禁收据。
