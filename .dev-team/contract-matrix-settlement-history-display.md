# 契约矩阵 — TUI 后台结算/子智能体/队友结算详情不得进入消息流或历史加载

- 任务分级：**B 级**（跨 crate：pony-protocol / pony-storage / pony-agent-core / pony-tui / 桌面消息投影；含事件 schema additive 字段与双投影契约；机械触发：跨 >4 模块 + 命中 blast-keywords `lock`/`thread`/`spawn`/`fs`）
- 基线分支：`fix/tui-settlement-history-display`（基于 main `bbfa0f7d`）
- 构建预算：`max_jobs_per_lane=8`，lane 包装命令 `bash scripts/cargo-lane.sh`；heavy（release/全量）仅 Lead 走 `bash scripts/cargo-lane.sh --heavy`
- 状态：契约已冻结（Lead 诊断 + Protocol Agent P1/P2/P3 校验回写完成；协议 additive 字段与全仓字面量同步已落地并通过四 crate check）

## 1. 问题（用户报告）

TUI 中「后台结算 / 子智能体 / 队友结算」的**详情**不能在消息流中出现，也不能在历史加载（resume / 切会话 / rewind）中出现。用户补充：用 dev-team 诊断修复。

## 2. 诊断事实（Lead 只读侦察，file:line 证据）

| # | 事实 | 证据 |
| --- | --- | --- |
| F1 | TUI 空闲消费结算：`display_label = format_settlement_timeline_label(&notices)`（短摘要）写入实时 System 行；唤醒轮 `turn_input.message = format_subagent_settlement_message(&notices)`（详情：`[子智能体结算通知]` + 输出摘要），`turn_input.display_message = Some(display_label)` | `crates/pony-tui/src/tui/event_loop/mod.rs:1514-1531`、`host_events.rs:876-931` |
| F2 | `format_subagent_settlement_message` 的 header 常量 `SUBAGENT_SETTLEMENT_HEADER = "[子智能体结算通知]"`；详情含 `输出摘要：…` 等模型面内容 | `crates/pony-agent-core/src/agent/orchestration/settlement.rs:287,289` |
| F3 | 流式/同步 `turn:started` 事件的 `payload.text` = `prepared.user_message`（模型面详情），不是 `prepared.display_message`（展示短摘要） | `crates/pony-agent-core/src/agent/runtime/turn_events.rs:28,68`；`turn_stream.rs:1756-1764`；`turn_sync.rs:930-936` |
| F4 | `build_user_message_event` 把 `turn:started` 的 `payload.text` 落成持久化事件 `TurnEvent::UserMessage { text }` | `crates/pony-agent-core/src/agent/turn_flow.rs:1086-1100` |
| F5 | `HistoryProjectionState`（模型面 `history`）与 `UiTimelineProjectionState`（UI 时间线 `display_history` / `ui_timeline()`）都直接用 `TurnEvent::UserMessage.text` 作为 `TurnHistoryMessage.content`，`role` 缺省 `"user"` | `crates/pony-storage/src/projection.rs:286-310`；`crates/pony-storage/src/projection_timeline.rs:74-131` |
| F6 | TUI 历史加载 `hydrate_state_from_session` 遍历 `session_snapshot.ui_timeline()`，`role == "user"` → push `MessageRole::User`（内容 = `hist.content` = 详情）；`message_state` fallback 路径同形 | `crates/pony-tui/src/tui/runtime_bridge/session_ops.rs:1512-1536,1580-1600` |
| F7 | 桌面端共享 `snapshot.ui_timeline()`：`project_message_state` 把 `role == "user"` 映射为 `role: "user"` 的 `MessageStateEntry`（同样会暴露详情） | `crates/pony-agent-core/src/agent/control_plane/message_projection.rs:55-90` |
| F8 | 已验证存在的同类先例：宿主续轮使用 additive 角色 `HOST_HISTORY_ROLE = "host"`，模型面投影为 developer 消息，UI 忽略不占 user 槽 | `crates/pony-storage/src/session/host_resume.rs:1-38`；`crates/pony-agent-core/src/agent/context.rs:1569` |
| F9 | 桌面端已有 `role: "system"` 时间线条目语义（`turn:subagent_settled` 落成 system 条；刷新回放保留 system 条，`buildTurnHistory` 过滤 system） | `src/stores/runtime/subagent-settlement.ts:6,84-93`；`src/stores/runtime/__tests__/subagent-settlement.spec.ts:8` |
| F10 | 直接历史落库路径（`persist_turn_outcome` → `append_turn_with_kind_and_trace`）用的 user 文案是 `display_message`，与事件日志投影（详情）存在口径分歧，需在实现中核对最终 `session.history` / `display_history` 实际来源 | `turn_stream.rs:1273-1280,3037-3046`；`crates/pony-storage/src/session/store.rs:700-715` |

**Protocol Agent 校验结论（已回写，P1/P2/P3 冻结）**：

### P1 · resume 历史真源 = 日志 `AppendMessage` fold；详情泄漏仅在事件重建/压缩/崩溃自愈路径

**装载链（运行时）**：
- 全量装载 `SqliteSessionBackend::load_store`（`crates/pony-storage/src/sqlite_session.rs:2705-2745`）：索引视图 → `merge_log_truth_into_sessions`（日志无条件覆盖，`:2728`）→ 索引投影回填（`:2739`）→ `run_budgeted_startup_self_heal`（含事件重建）→ 末尾对 open-turn 调 `merge_open_turn_projections_from_events`（`:2747`）。
- 稀疏定向装载 `load_session_targeted`（`crates/pony-storage/src/sqlite_targeted.rs:180-266`）：同一日志 fold + 索引投影回填 + `rebuild_history_from_turn_events_when_projection_empty_with_deadline`（`:238`）+ open-turn 事件合并（`:252`）。
- 只读句柄路径 `sqlite_session.rs:2721-2726`：索引投影 + 事件重建 + open-turn 事件合并。

**日志写什么**：
- 会话日志命令 `AppendMessage` 只由 `state.history` 生成（`fold.rs:2094-2104` `canonical_commands`）；每轮落库的 `AppendMessage` 取自 `user_entry`：`role = host_resume::user_history_role(&user_content)`、`content = user_content`（`turn_commit.rs:347-365`，命令入批 `turn_commit.rs:231`）。
- 运行时传给 `persist_turn_outcome` 的 `user_content` 是 **`display_message`**（`turn_stream.rs:1273-1280,3037-3046`；`turn_sync.rs:1180-1195`；`turn_persist.rs:121-178`）⇒ 结算唤醒轮日志内容 = 短摘要，role = `"user"`（摘要不命中宿主续轮模板）。
- `display_history` **不落日志**：fold 初始化 `display_history: Vec::new()`（`fold.rs:714`），`finish` 只回填 `state.history`（`fold.rs:1000-1011`）；`ui_timeline()` 空 `display_history` 时回退 `history`（`session_types.rs:566-573`）。

**详情（模型面 `text`）进入历史加载的三条现网路径**（事件来源：`turn:started.payload.text = prepared.user_message`，`runtime/turn_events.rs:28`；经 `turn_flow.rs:1014,1089-1109` `build_user_message_event` 落成 `TurnEvent::UserMessage{text}`；事件流投影 `content=text`、`role=role.unwrap_or("user")`，`projection.rs:286-312`）：
1. **压缩后会话**：`commit_compaction` 写 `display_history`（`store_compaction.rs:42-53`）与 `HistorySquash` 事件（`:92,107`）；但日志 fold 后 `display_history` 恒空且 `history` 含 compaction checkpoint ⇒ 触发 `sqlite_session_commit.rs:636-650` 重建；`replace_gen > 0` 时 `state.display_history = timeline`（`:747`），timeline 由 `display_history_from_turn_events`（`projection_timeline.rs:134-150`）从事件投影 ⇒ **详情以 `role=user` 行出现在 `ui_timeline()`**。
2. **投影空壳会话**：`state.history.is_empty()` ⇒ 事件重建 `history`（`:745`）与 `display_history`（`:747`），内容同为事件 `text`（详情）。
3. **未闭合轮 / 崩溃自愈**：`apply_folded_event_projections` 空历史全量派生、非空时 `merge_open_turn_projections_from_events`（`session/event_projection.rs:407-455,261`）；`load_store` 末尾（`sqlite_session.rs:2747`）与定向装载（`sqlite_targeted.rs:238-252`）均会合并 open-turn 事件 ⇒ 取 `UserMessage.text`（详情）。

**red-phase 测试复现口径（给 Test Agent）**：
- 仅走 `append_turn`（日志 `AppendMessage` 写 `display_message`）且未触发上述三条重建路径时，resume 的 `history` 取到的是**摘要**（不是详情）——只测这条路径会假绿。当前该路径把摘要渲染为 `role=user` 气泡（缺 C3 的 System 行语义，属独立断言面）。
- 要复现「历史加载出现详情」，必须构造会触发事件重建的会话：
  - (a) 事件流含 `UserMessage{text: 详情, display_text: Some(摘要)}` + `AssistantMessage` + `HistorySquash`（或调 `SessionStore::commit_compaction`），落盘后经 `load_store`/`load_session_targeted` 或 TUI `hydrate_state_from_session` 加载；
  - (b) 或「无 `AppendMessage` 日志、仅 `FlushEvents` 事件」的空历史投影会话，触发 `rebuild_history_from_turn_events_when_projection_empty_with_deadline`。

### P2 · `display_message != user_message` 调用方全景与 goal 续轮裁决

| 调用方 | display != message | 证据 | 当前落库 role | 既有断言 |
| --- | --- | --- | --- | --- |
| 结算唤醒（空闲） | 是：`message`=详情（`SUBAGENT_SETTLEMENT_HEADER`），`display_message`=摘要 | `pony-tui/src/tui/event_loop/mod.rs:1521-1531` → `host_events.rs:928-929` | `user`（摘要不命中宿主续轮模板，`turn_commit.rs:348`） | 无历史 role 断言；仅文案/门控测试 `turn_steer.rs:430-570`、`event_loop/mod.rs:1718-1742` |
| 运行中软注入（非 TurnInput） | N/A：详情拼入工具结果（模型面），`turn:subagent_settled.text` 只发摘要 | `runtime/turn_steer.rs:165-220,238-240` | 不产生 user 行 | 无 |
| goal 续轮（TUI/Core/桌面/命令） | 是：`message`=`<goal_round…>`，`display_message`=`[goal round N] 推进目标：…` | TUI `goal_runner.rs:290-305`；Core `goal_round_loop.rs:185-190`；桌面 `src-tauri/src/goal_resume.rs:131-143`；`goal_command.rs:74-76` | **`host`**（命中 `is_host_continuation_prompt`，`store.rs:4799-4822`；role 决策 `host_resume.rs:35-41`） | `host_resume_tests.rs:70-115`（host 非 user）；`goal_round_prompt_tests.rs:139-158`（不 supersede pending Ask）；`context_window.rs:645-675`（手工 role=user fixture，不测落库） |
| Ask 续轮 | **否**：两者同为 `ASK_RESUME_CONTINUATION_PROMPT`（`store.rs:4794`） | `host_events.rs:579-587` | `host` | 同上 + `host_resume_tests.rs` |
| 审批续轮 | 实际否：`display_message=None`，`turn_prep.rs:327-333` 回落 `user_message`（组合正文） | `host_events.rs:735-742`、`control_requests.rs:720-733` | `host`（`compose_host_continuation` 命中，`host_resume.rs:43-46`） | `approval_resume_context_tests.rs:242-311`、`wave38_tui_workspace_contract.rs:273`、`model_selection_write_path.rs:324`（断言 display_message=None） |
| mailbox 注入 | 是：先 `display_message=原 message`，再把 `[Inbox Messages]` 前缀拼进 `message` | `agent_state_commands.rs:433-445`（调用 `control_plane/mod.rs:1646,1673`） | 由原 display 决定（真人轮 `user` / 续轮 `host`） | `p1_primitives_b.rs:298`（仅上下文包含断言） |
| **`/skill:` 用户手势（Lead 清单外）** | 是：`message`=注入技能正文，`display_message`=原始 `/skill:…` 输入 | `event_loop/slash_dispatch.rs:416-495,557-558` | `user` | 无 role 断言 |
| **桌面带附件普通提交（Lead 清单外）** | 是：`message` 含附件正文块，`displayMessage` 仅附件摘要 | `src/stores/runtime/orchestration.ts:665-668`；`src/lib/runtime/messages.ts:281-315` | `user` | 无 role 断言 |

**goal 续轮裁决（写入 C6）**：**显式排除**。goal 续轮已是 `host` 角色（B235 已保证不占 user 槽），不迁移到 system 行、不写 `display_text`；executor 的 `display_text` 写入必须限定在 `role == "user"` 的结算唤醒轮（或显式标志），**不得**用裸 `display_message != user_message` 泛化，否则 `/skill:` 与桌面附件普通轮会被误改为 system 行，破坏 C6 零回归。

### P3 · `TurnHistoryMessage.role = "system"` 消费者影响清单

| 消费者 | 行为 / 影响 | 证据 |
| --- | --- | --- |
| TUI `hydrate_state_from_session`（`ui_timeline`） | 只处理 `"user"`/`"assistant"`，`_ => {}` ⇒ **system 当前被忽略**（不崩溃、不显示）；C3 需加 `"system"`→`MessageRole::System` 分支 | `pony-tui/src/tui/runtime_bridge/session_ops.rs:1512-1556` |
| TUI `message_state` fallback | 只处理 user/assistant/tool，`_ => {}` ⇒ system 被忽略；C3 要求该路径也还原 System 行 | `session_ops.rs:1586-1604` |
| 桌面 `project_message_state` | 仅 checkpoint→system（`:28-45`）、`role=="user"`→user（`:50-82`）、`assistant` 处理；其余在 `:83` `continue` ⇒ **非 checkpoint 的 system 行被静默丢弃**；`logical_turns` 只数 `role=="user"`（`:15-18`），不受影响 | `pony-agent-core/src/agent/control_plane/message_projection.rs:15-22,28-45,50-83` |
| 桌面 `chatMessageFromMessageStateEntry` / `applyMessageStateSnapshot` | 前端**已接受** `"system"` role ⇒ 后端补映射后可直接渲染 | `src/lib/runtime/messages.ts:85-110`；`src/stores/runtime/orchestration.ts:513-514` |
| 桌面 fallback `hydrateMessagesFromHistory` | `:469` 只判 `role === "user"`，其余一律按 assistant 渲染 ⇒ **`snapshot.history` 若出现 system 会被误渲染为 assistant**；须保证 system 只在 `display_history`/`message_state`，或同步补 system 分支 | `src/lib/runtime/messages.ts:400-527`（`:469`） |
| 桌面 `buildTurnHistory` | 只收 user/assistant（`:340`）⇒ system 不回灌后端上下文 | `src/lib/runtime/messages.ts:336-358` |
| 模型面 `to_provider_history_message` | user/assistant/host 之外 `_ => None` ⇒ **system 被丢弃**（不发上游、不会 400）；C2 保真依赖模型面 `history` 仍为 user+详情 | `pony-agent-core/src/agent/context.rs:1552-1573` |
| 模型面 native fallback `history_to_native_messages` | 仅 host→user，其余 role **原样透传** ⇒ system 若进 `session.history` 会产出 `{"role":"system"}` 发往 provider（Anthropic/Gemini 400 风险）；对齐逻辑 `:303,319` 只认 user/assistant | `context_window.rs:178-193,303,319` |
| 存储派生（turn_count/title/continuation/dedupe/checkpoint） | 均只认 `role=="user"`（或 user/assistant）⇒ system 行不污染计数/标题，也不会被误判 compaction checkpoint | `store.rs:3970-3974,4826-4854`；`history.rs:73-87`；`store_history_view.rs:62-70`；`session_types.rs:370-374` |
| TUI 其它 / watchdog / context 检视 | `errors.rs:492-497` 只取 assistant；`tui/state.rs:2706`、`control_plane/mod.rs:1979`、`runtime/session_ops.rs:95` 取最近 user：system 均被忽略，无崩溃 | 同上文件行号 |
| ACP / HTTP / CLI | 全仓无 `TurnHistoryMessage`/`ui_timeline`/`display_history` 消费者；仅出站 `TurnInput.history: Vec::new()`（`pony-cli/src/http_server.rs:972`、`acp_server.rs:658`）；ACP `session/load` 为空桩（`pony-acp/src/session.rs:839`）⇒ **零影响** | 同左 |

**契约落地约束（交 executor）**：`SessionState::ui_timeline()` 在 `display_history.is_empty()` 时回退 `history`（`session_types.rs:566-573`），而未压缩会话 `display_history` 恒空（`append_turn_to_display_history` 仅非空时追加，`:575-590`）。要让未压缩会话的 `ui_timeline()` 给出 `role=system` + 摘要，必须激活/写入 `display_history`（或调整 `ui_timeline` 判定），**不得**把 `role=system` 写进模型面 `history`（会同时触发 `history_to_native_messages` 透传 system 与 C2 模型面失真）。

### 协议层已落地（additive，Protocol Agent）
- `crates/pony-protocol/src/turn_event.rs:165-169`：`TurnEvent::UserMessage.display_text: Option<String>`（`#[serde(default, skip_serializing_if = "Option::is_none")]`）；既有 legacy 单测 `phase1_extended_fields_round_trip_and_legacy_compat` 通过（124+8+4 全过）。
- `crates/pony-protocol/src/turn_stream_types.rs:85-89`：`TurnStreamEvent.display_text: Option<String>`（wire camelCase `displayText`，`#[serde(default, skip_serializing_if = "Option::is_none")]`）。
- 全仓结构字面量已补 `display_text: None`（72 处 `TurnEvent::UserMessage` 构造 + 15 处 `TurnStreamEvent` 构造，含测试）。
- 编译衍生越界项（**非业务逻辑**，需 Lead/executor 知悉）：`crates/pony-storage/src/projection.rs:286-292` 的 `TurnEvent::UserMessage { text, attachments, turn_id, role, .. }` 匹配补 `..` 以忽略新字段（保持模型面 `content=text` 既有行为；C5 的 UI 投影改造由 executor 在此/`projection_timeline.rs` 实现）。

## 3. 契约条目（冻结目标）

- **C1 实时流零详情**：结算消费（空闲唤醒/运行中软注入）实时消息流只出现面向用户的摘要 System 行（`format_settlement_timeline_label` 文案）；不得把 `format_subagent_settlement_message` 详情作为用户/助手/系统气泡进入 `TuiState.messages`。
- **C2 模型面保真**：持久化事件 `TurnEvent::UserMessage.text` 保持模型面详情（`prepared.user_message`），模型上下文投影（`history` → `to_provider_history_message`）下一轮仍完整可见结算详情（含输出摘要与子任务 ID）。**禁止**为 UI 而删改模型面文本。
- **C3 历史加载还原为系统行**：TUI 历史加载（`hydrate_state_from_session`，`ui_timeline` 与 `message_state` fallback 两条路径）对结算唤醒轮渲染 `MessageRole::System` 一行，内容 = 持久化的展示摘要 `display_message`，**详情文本不得出现**在任何消息正文里；与实时时间线视觉一致。
- **C4 展示文案耐久化（additive schema）**：`TurnEvent::UserMessage` 增加 `#[serde(default, skip_serializing_if = "Option::is_none")] display_text: Option<String>`（承载人与 UI 可见文案）；事件 schema 只增不改，旧日志缺字段 ⇒ 行为回退既有形态（fail-soft，不崩溃）。`TurnStreamEvent` 同理 additive 承载 `turn:started` 的展示文案（或等价的兼容通道，由 Protocol Agent 冻结）。
- **C5 双投影分离**：
  - 模型面投影（`HistoryProjectionState` / `session.history`）：`content = text`（详情），`role` 保持既有口径（`user`）。
  - UI 时间线投影（`UiTimelineProjectionState` / `display_history` / `ui_timeline()`）：当 `display_text` 存在时 `content = display_text`（摘要），`role = "system"`（非 user 槽）；压缩后 `display_history` 仍保持该语义，检查点不变。
  - 桌面 `project_message_state`：`ui_timeline` 中 `role == "system"` 的结算行映射为 `MessageStateEntry { role: "system", content: display_text }`（与既有 `subagent-settlement.ts` 的 system 条目一致），不生成 `user` 条目。
- **C6 普通轮零回归**：用户真实发言轮（`display_message == user_message` 或 None 回落）`display_text` 不写入事件 / UI 时间线仍 `role = "user"`；审批续轮（`display_message = None`）、Ask 续轮（display == message）逐字不变；**goal 续轮裁决（Protocol Agent 已核对）：显式排除**——goal 续轮在落库侧已为 `host` 角色（B235，`turn_commit.rs:348` + `host_resume.rs:35-41`），不迁移 system 行、不写 `display_text`；`/skill:` 手势与桌面带附件普通轮的 `display_message != message` 亦保持现状，`display_text` 写入仅限结算唤醒（`role == "user"`）显式标记。
- **C7 旧会话 fail-soft**：无 `display_text` 的旧日志回放不崩溃；若历史行正文以 `SUBAGENT_SETTLEMENT_HEADER`（`"[子智能体结算通知]"`）开头，TUI/桌面展示层给出兼容处理（至少不得把详情当用户气泡呈现，具体形态由 Protocol Agent 固化并测试覆盖）。

## 4. 验收测试红线（Test Agent 编写，Lead 冻结）

- L2-T 功能契约：
  1. 事件层：结算唤醒轮（message=详情, display_message=摘要）产生 `TurnEvent::UserMessage { text: 详情, display_text: Some(摘要) }`；普通用户轮 `display_text: None`。
  2. 投影层：同批事件 → `history`（模型面）= 详情且 role=user；`ui_timeline()`/`display_history` = 摘要且 role=system；压缩后再投影不变量保持。
  3. TUI 历史加载：构造/落盘含结算唤醒轮的会话 → `hydrate_state_from_session` 后：无任何消息正文包含详情关键字（如 `"[子智能体结算通知]"` 或 `"输出摘要"`）；存在一条 `MessageRole::System` 且内容等于摘要。
  4. 实时路径：`consume_subagent_settlements` 的 `TuiState.messages` 只含 System 摘要行，无详情、无用户气泡（既有行为回归护栏）。
  5. 模型面保真：模型上下文投影包含完整详情（含输出摘要）。
  6. 桌面投影：`project_message_state` 对 system 行输出 `role: "system"` 且 content=摘要，不产出 user 条目。
  7. 旧日志兼容：无 `display_text` 的会话记录加载不崩溃且不把结算详情呈给用户。
- L2-AT 对抗用例（至少 1 类）：
  - 超长/畸形：`display_text` 为空串/超长/含换行/仅空白时行为确定（不产生空白 system 行，回落 user 或保留详情按契约 fail-soft）。
  - 压缩/多轮/分支重放：含压缩检查点 + 结算唤醒轮 + 旧日志混合事件流 fold 后双投影各自正确、不串位。
- 红相：上述测试在未实现前必须**编译通过且断言失败**（先跑出红相退出码收据，由 Lead 锚定提交）。

## 5. 写域（正交）

- `protocol-agent`：`crates/pony-protocol/src/turn_event.rs`、`crates/pony-protocol/src/turn_stream_types.rs`（及必要常量）；编译衍生字面量同步可授权。
- `test-agent`：`crates/pony-agent-core/tests/settlement_display_leak_acceptance.rs`、`crates/pony-tui/tests/tui_suite/settlement_history_display.rs`（新增验收测试文件，旧测试不改）。
- `executor`：`crates/pony-agent-core/src/agent/**`、`crates/pony-storage/src/**`、`crates/pony-tui/src/**`、`src/stores/runtime/**`（如需桌面端）。
- `lead`：`.dev-team/**`、ADR（`.agents/notes/**`）、`backlog/log/**`、git 提交/分支。

## 6. 门禁命令

- 类型/快检：`bash scripts/cargo-lane.sh cargo check -p pony-protocol -p pony-storage -p pony-agent-core -p pony-tui`
- 目标测试（收口由 Lead 跑全量相关）：`bash scripts/cargo-lane.sh cargo test -p <crate> <filter>`
- Rust lint：`npm run rust:lint`（或分册 `npm run rust:lint:tui` 等）
- 前端（如动桌面端）：`npx vitest run src/stores/runtime/__tests__/subagent-settlement.spec.ts`
- 收口：`npm run verify`（或按改动面等价门禁）
