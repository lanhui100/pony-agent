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
- **Lead 裁决（2026-12-18，压缩后模型面断言修正）**：`dual_projection_after_compaction_keeps_settlement_system_invariants` 中「被压缩掉的旧结算详情不得在模型面复活」的判定**不得**用共享夹具关键字 `SETTLEMENT_OUTPUT_MARKER`（新结算轮 `turn-settle-2` 的详情同样含该关键字，与新轮「模型面保详情」断言自相矛盾）。正确口径：**被压缩掉的旧轮（`turn-settle`）不得在模型面出现**（按 `turn_id != Some("turn-settle")` 判定，或断言模型面 detail 行仅 1 条且属于 `turn-settle-2`），同时保留「压缩后模型面 `turn-settle-2` 详情原文」断言。该修正由 Test Agent 在原验收文件内完成（红相锚定后的用例缺陷修正，不改变契约语义）。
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

## 7. 对抗审查整改（2026-12-18，Lead 裁决，第二轮绿相）

审查产物：`.dev-team/review-settlement-display-B.json`（FAIL，1×P0 + 4×P2）、`review-settlement-display-A.json`、`review-settlement-display-L3P.json`。

- **R1（P0，必须修）mailbox 前缀使判定失效**：`inject_mailbox_into_turn_input` 把 `[Inbox Messages]\n- (sender): …\n\n` 拼在模型面 `input.message` 前（`display_message` 仍为展示摘要），结算唤醒轮若该会话有积压信箱消息，`model_text.starts_with(SUBAGENT_SETTLEMENT_HEADER)` 失效 ⇒ `display_text` 丢失 ⇒ 各层 legacy 兜底同时失效 ⇒ 详情以 user 气泡泄漏。**裁决**：结算判定必须对 mailbox 前缀结构鲁棒——先剥离固定格式的 `[Inbox Messages]` 块（首行 `[Inbox Messages]` + 行项，空行 `\n\n` 后为原消息）再判 `starts_with(SUBAGENT_SETTLEMENT_HEADER)`；core `settlement_display_text` 与 storage `ui_system_display_for_user_row` 必须同口径（storage 不依赖 core，注释互相指向）。验收测试必须新增「mailbox 前缀包裹的结算唤醒轮」用例。
- **R2（P2，修）system 结算行按轮去重失效**：`dedupe_user_messages_by_turn`（`session/history.rs`）只去重 `role == "user"`；UI 时间线的结算行已是 `role = "system"`，同轮重复 `UserMessage` 事件会产生重复 system 摘要行 / 重复 `system-{turn_id}`。**裁决**：去重口径覆盖 system 结算展示行（按 turn_id），保持模型面与 UI 时间线 1:1。
- **R3（P2，修）TUI 旧日志行静默丢弃**：TUI `hydrate_state_from_session` 对旧日志结算 user 行直接 `continue`，与 storage/桌面的 system 占位通告不一致（重建预算跳过/open-turn 合并回退时该轮消失）。**裁决**：TUI 同样渲染 `MessageRole::System` + `LEGACY_SETTLEMENT_NOTICE_TEXT` 占位通告（常量单一真源，勿复制字面量）。
- **R4（P2，修）标题/元数据派生读模型面详情**：`build_title`（`session/store.rs`）对 `role == "user"` 取首行，结算轮若成为首个非宿主 user 行会让会话标题变成 `[子智能体结算通知]`。**裁决**：标题派生跳过结算通知行（同 R1 鲁棒判据）；`turn_count` 不变（结算唤醒轮是真实一轮）。
- **R5（P2，修）验收测试假绿风险**：补测 ① 生产 resume 的日志 fold 重载路径（`AppendMessage` 非空 history + `display_history` 空 → 加载后 `ui_timeline` system 摘要 + `history` 详情）；② mailbox 前缀包裹组合；③ `turn:started` wire `displayText` 断言；④ 同轮重复 UserMessage 去重。由 Test Agent 追加用例（可新增测试函数，不改既有断言）。
- **R6（残余风险，评估后最小修）**：`sqlite_session_commit.rs` 对「日志 fold 得非空 history」的会话直接 `state.display_history = timeline` 可能缩短 UI 时间线（事件流子集时）；open-turn 合并只写 `history` 不写 `display_history`，活跃 `display_history` 会话看不到新合并轮次。**裁决**：不得缩短已有 UI 时间线；open-turn 合并路径在 `display_history` 非空时同步投影（或按同一 display 覆盖口径重算）。
- **R7（P1，来自审查 A）`timeline_overrides_display` 复活已 rewind 轮次 + 时间线无界**：用「事件全量重建 timeline」覆盖 `display_history` 不识别同分支 `TurnRewound`（已撤回轮次在 UI 复活，而 `history` 已截断 ⇒ 双投影分叉），且重建 timeline 未按 `DISPLAY_HISTORY_EMERGENCY_LIMIT` 截断（长会话每次装载读放大）。**裁决**：优先改用**基于有界 `state.history` 的行级展示映射**（按 turn_id 从事件取 `display_text` / legacy 签名 → 把对应用户行改写为 system 摘要行），而不是用事件全量 timeline 覆盖；这样天然 bounded、rewind-safe、与 `history` 行数 1:1。若保留事件投影路径，必须按可见节点/血缘裁剪并截断到上限。
- **R8（P2，来自审查 A）`materialize_turn_display_text` first-wins 与正文 last-wins 不一致**：改为与 `materialize_turn_messages` 同口径（取同 turn 最后一条非空 display_text）。
- **R9（P2，来自审查 A）前缀启发式误伤真实用户消息**：旧日志/兜底判定收紧为结算详情结构签名（剥 mailbox 后首行 == `SUBAGENT_SETTLEMENT_HEADER` 且含 `请根据结果继续处理或汇总：` 主题行；或等价更严判据），避免真实用户消息恰以 `[子智能体结算通知]` 开头时被静默改写/丢弃；core 与 storage 判据保持同口径。
- **R10（P2，来自审查 A）`append_failed_turn` 同步失败路径绕过物化**：同步入口失败收口（`session/store.rs::append_failed_turn` ← `turn_persist.rs::persist_failed_sync_turn_trace_with_hooks`，调用方传 `display_message`）在结算唤醒轮会写摘要进 `history`（破坏 C2）且 `display_history` 落成 user 摘要行。**裁决**：该路径同样按事件物化详情（或至少复用同一 display/system 映射与模型面详情取值），保持 C2/C5。

## 8. 整改复审 A2 裁决（2026-12-18，第三轮绿相）

审查产物：`.dev-team/review-settlement-display-A2.json`（FAIL：2×P1 + 3×P2，R1–R11 主路径已闭环）。

- **R13（P1）日志 fold 占位行阻断事件摘要重建**：`session/fold.rs` 在生产 `AppendMessage` 日志 fold 时用 `display_history_materialized_from_stored_history` 先填占位通告，`display_history` 非空 ⇒ `session_needs_history_rebuild` 返回 false ⇒ 启动自愈的 `turn_events` 重建被跳过，新结算会话每次重启固定退化成「旧日志未保存摘要」占位而非 `display_text` 摘要（C3/R5#1 生产语义未闭环）。**裁决**：`session_needs_history_rebuild` / fold 物化必须让「display_history 仅由占位行组成（或 history 含结算行且事件可读）」的会话进入事件重建并允许用 `display_texts_by_turn_from_events` 覆盖为真实摘要；无事件（真旧日志）时占位通告保留。验收测试 `resume_log_fold_reload_keeps_model_detail_and_ui_system_notice` 夹具须补 `turn_events`（带 `display_text`）以断言真实摘要（由 test-agent 更新）。
- **R14（P1）`strip_mailbox_prefix` 依赖首个 `\n\n` 切分**：信箱消息正文含空行（多段消息）时剥离错位 ⇒ `is_settlement_notification_text` false ⇒ `display_text` 丢失 + legacy 兜底失配 ⇒ 详情以 user 气泡泄漏（B/L3P 的 P0 形态在 mailbox 多行下复活）。**裁决**：改为不依赖内容内空行的鲁棒结构判定（如逐行扫描「整行 == `SUBAGENT_SETTLEMENT_HEADER` 且其后正文块含 `SUBAGENT_SETTLEMENT_BODY_SIGNATURE`」的签名块；core/storage/投影/TUI/桌面/标题共用同一 helper），禁止用不可靠分隔符切分自由文本。验收测试补「信箱消息含空行 + 结算唤醒」用例（test-agent）。
- **R15（P2，三处，修）**：① `event_projection.rs::sync_display_history_with_open_turns` 未套 `with_virtual_closures`，崩溃残留轮次 history 有合成 assistant 检查点而 display_history 只有 user 行 ⇒ 双投影不 1:1（改为与 `derive_session_projections` 同输入）；② 事件派生 UI 时间线对同轮重复 `UserMessage` 保留首条摘要（`dedupe_user_messages_by_turn`），与 R8 写路径/有界映射的 last-wins 口径分裂（统一 last-wins，1:1 不变）；③ `display_history_materialized_from_stored_history` 未按 `DISPLAY_HISTORY_EMERGENCY_LIMIT` 截断（补截断尾部）。
