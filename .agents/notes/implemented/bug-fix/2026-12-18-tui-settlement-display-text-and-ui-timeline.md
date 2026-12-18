# Agent Note: 后台结算通知详情泄漏到 TUI 消息流与历史加载 —— 展示文案与模型面分离

Status: implemented

## Problem

TUI 空闲消费后台结算（子智能体/队友/后台作业）通知时，向主会话发起一轮「结算唤醒」：模型面输入是
`format_subagent_settlement_message` 生成的详情（含 `[子智能体结算通知]` 头、输出摘要、子任务 ID），
展示文案是 `format_settlement_timeline_label` 生成的短摘要（`crates/pony-tui/src/tui/event_loop/mod.rs`
`consume_subagent_settlements` + `host_events.rs::dispatch_subagent_settlement_wakeup`，写
`TurnInput.display_message = Some(摘要)`）。实时消息流只落一行 `MessageRole::System` 摘要，但**详情**
仍会经持久化链路泄漏进历史加载：

1. `turn:started` 事件的 `payload.text` 取的是模型面 `prepared.user_message`（详情），
   `crates/pony-agent-core/src/agent/turn_flow.rs::build_user_message_event` 把它落成
   `TurnEvent::UserMessage { text: 详情 }`；`display_message`（摘要）在事件里没有任何承载字段。
2. 双投影（模型面 `HistoryProjectionState` / UI 时间线 `UiTimelineProjectionState`，见
   `implemented/architecture/2026-12-17-session-log-single-source-of-truth-event-projection.md`）都用
   `TurnEvent::UserMessage.text` 作 `TurnHistoryMessage.content`，缺省 `role = "user"`；日志
   `AppendMessage` 一侧又取 `display_message`，两源口径分歧。
3. 压缩后重建、投影空壳重建、open-turn/崩溃合并三条路径把事件投影出的详情行写进
   `display_history` / `history`；TUI `hydrate_state_from_session`（`runtime_bridge/session_ops.rs`）
   对 `role == "user"` 一律渲染成 `MessageRole::User` 气泡，桌面 `project_message_state`
   （`control_plane/message_projection.rs`）同样输出 `role: "user"` 条目 —— 用户 resume / 切会话 /
   rewind 后在消息流里看到整段结算详情（`[子智能体结算通知]` + `输出摘要：…`），与实时时间线不一致。

## Decision

1. **协议 additive 字段**：`TurnEvent::UserMessage` 增 `display_text: Option<String>`，
   `TurnStreamEvent` 增 `display_text: Option<String>`（wire `displayText`），均
   `#[serde(default, skip_serializing_if = "Option::is_none")]`；TS 镜像
   （`src/types/runtime.ts` 的 `TurnStreamEvent.displayText?: string`）与
   `docs/contracts/ts-contract.snapshot.json` 同步（夹具填 `Some` 值，否则 `skip_serializing_if` 会让
   `contract:check` 漏键）。
2. **只认结算唤醒轮，且判据对信箱注入鲁棒**：`crates/pony-storage/src/projection_timeline.rs` 提供单一
   判据真源 `is_settlement_notification_text`（结构签名：整行等于 `SUBAGENT_SETTLEMENT_HEADER`
   且其正文块含主题行特征 `请根据结果继续处理或汇总：`）与 `strip_mailbox_prefix`（剥离 `[Inbox Messages]`
   块，不依赖消息内容里的空行）；core `turn_events.rs::settlement_display_text` 复用同一判据
   （`display_message` 非空白且 ≠ 模型面文本 + 结算结构签名），把摘要写入 `turn:started.display_text` →
   `build_user_message_event` 落 `TurnEvent::UserMessage.display_text`。不用裸
   `display_message != user_message` 泛化，避免误伤 `/skill:` 手势、桌面附件普通轮、goal/Ask/审批续轮
   （goal 续轮已是 `host` 角色）；结构签名避免真实用户消息以 header 开头被误改写。
3. **模型面保真**：模型面 `session.history` 的结算轮 user 行保留详情原文（`TurnEvent::UserMessage.text`，
   含 mailbox 前缀原样不改写），`role = "system"` 绝不写进模型面 `history`
   （`history_to_native_messages` 会原样透传 system 给 provider）。
4. **UI 时间线收敛为 system 摘要行**：`ui_system_display_for_user_row` 单一判定：`display_text` 非空白 ⇒
   `role = "system"` + 摘要；旧日志（无 `display_text`）命中结算结构签名 ⇒ `role = "system"` + 固定占位
   通告 `LEGACY_SETTLEMENT_NOTICE_TEXT`（不含详情）；空/纯空白 `display_text` fail-soft 回落 `role = "user"`。
   `UiTimelineProjectionState` 投影时同步改写新行；`SessionStore::append_turn_*` 首次出现结算展示行时激活
   `display_history`（以 `history` 为底做旧行收敛并截断到 `DISPLAY_HISTORY_EMERGENCY_LIMIT`）；
   `sqlite_session_commit` 的重建改走**基于有界 `state.history` 的行级展示映射**
   （`bounded_display_history_from_history` + `display_texts_by_turn_from_events`，按 turn_id 取最后一条非空
   `display_text`），压缩路径保留事件 timeline 但剔除 `TurnRewound` 轮次并截断；日志 fold 先落占位通告时，
   `session_needs_history_rebuild` 识别「display_history 仅占位行且 history 含结算行」会进入事件重建，用真实
   摘要覆盖占位（无 `turn_events` 的真旧日志保留占位）；open-turn 合并同步投影并套 `with_virtual_closures`。
   同轮重复 `UserMessage` 去重扩展 user|system 槽、摘要与正文统一 last-wins，保持双投影 1:1。
5. **消费端渲染与派生**：TUI `hydrate_state_from_session` 的 `ui_timeline`/`message_state` fallback 统一走
   `push_history_timeline_row`：`system` 行渲染 `MessageRole::System`；旧日志结算 user 行渲染
   `MessageRole::System` + 占位通告（不静默丢弃）；桌面 `project_message_state` 输出
   `MessageStateEntry { role: "system", content }` 不产出 user 条目，`logical_turns` 计入 system 结算行；
   静态标题 `build_title`、AI 标题 `title_ops::format_title_context` 与 `needs_ai_title` 均跳过结算通知行
   （`turn_count` 不变，结算唤醒轮是真实一轮）。`docs/observability.yaml` 追加归属登记块（四维归属不变）。

## Alternatives considered

- **把 `turn:started.text` 直接改成 `display_message`**：最省事，但模型面 `history` 由事件投影得出，
  下一轮模型将看不到结算详情（输出摘要、子任务 ID），属于以 UI 正确换模型失忆，否决。
- **TUI 历史加载按文本前缀嗅探跳过详情行**：零协议改动，但只能处理 TUI 单侧、无法还原「一行 System 摘要」，
  桌面/压缩重建/fold 路径仍泄漏，且把 durable 文本格式当结构判据，否决。
- **把结算行在持久层写成 `role = "system"`**：会让模型面 `history` 携带 system 行（
  `history_to_native_messages` 原样透传给 provider），且破坏既有 `logical_turns` / 派生语义，否决。
- **复用 `HOST_HISTORY_ROLE = "host"` 承载结算行**：模型面会投影成 developer 消息、UI 完全隐藏，
  丢掉「面向用户的一行结算摘要」语义，也与 goal/Ask 续轮角色混淆，否决。
- **给 mailbox 注入换一个唯一分隔符以支持字符串切分**：仍属在自由文本里找边界（任意内容都可碰撞），
  改为按行结构签名判定，否决。

## Consequences

- 新增两条契约：`TurnEvent::UserMessage.display_text` / `TurnStreamEvent.display_text`（additive，旧日志/旧
  读者 fail-soft）；UI 时间线 `role = "system"` 成为结算唤醒行的稳定结构标记。
- 未压缩会话在首次结算唤醒后会激活并持久化 `display_history`（此前仅压缩后才存在），`ui_timeline()`
  不再总是回退 `history`；`sqlite_session_commit` 的启动自愈重建条件扩展到「history 含结算 user 行」，
  并有界映射到 `history` 行数（不因事件全量放大）。
- 旧会话（已落盘的详情 user 行）加载时显示为不含详情的固定占位 system 通告，详情不再出现；模型面历史不变。
- 验收证据：`crates/pony-agent-core/tests/settlement_display_leak_acceptance.rs`（17 条，含 mailbox 单行/多行、
  日志 fold 重载（有/无 turn_events）、同轮重复 last-wins、压缩混合、畸形 display_text、桌面投影、
  常量一致）、`crates/pony-tui/src/tui/tests/settlement_history_display.rs`（6 条）、
  `crates/pony-tui/tests/tui_suite/settlement_history_display.rs`（3 条护栏）；红相收据见
  `.dev-team/red-phase-settlement-history-display.log`，红相锚定提交 `92712b75`；三轮对抗审查与闭环记录见
  `.dev-team/review-settlement-display-*.json`。
