# 契约冻结：历史会话的队友 / 子智能体回填（TUI + 桌面端），2026-12-21

> 本文件是 Lead 冻结的**唯一契约真值**。Protocol / Test / Executor 逐条对齐；偏离先提出，不得单方面改口径。

## 问题（用户可感）

加载历史会话（`pony resume`、TUI `/resume`、桌面端切会话）后，原会话派生的**队友（spawn_teammate）与子智能体（subagent）全部消失**。

## 根因（已核实，含机器证据）

1. `crates/pony-tui/src/tui/session_history.rs::from_traces` 的 `match tool_key(activity)` 只有
   `todowrite / teamtaskcreate|teamtaskupdate / subagent / acpdelegate / jobstart`，
   **没有 `spawnteammate`** ⇒ 队友永远不产生历史行。
2. `src-tauri/src/commands/team.rs` 的 `team_get_roster` / `team_get_subagent_runs` / `team_get_tasks`
   全部直读进程内表（`orchestration::TEAM_STATE` 等），**没有历史兜底**。
3. 桌面端 `src/stores/team.ts::fetchTeamOverview` 在会话切换时清空 `members/subagentRuns/tasks`，
   之后每 2s 轮询只会拿到内存表 ⇒ 历史会话下恒空。
4. 实测（`~/.local/share/PonyAgent/sessions.db`，809 个会话）：
   - 仅 `spawn_teammate` 记录：29 个会话；仅 `subagent`：17 个；两者都有：16 个。
   - 落库形状（可直接解析）：`spawn_teammate` → `{ok:true,result:{member:{target,name,role,status,description,model?,started_at_ms?},delivery_state,resolved_model?}}`；
     `subagent` → `{ok:true,result:{subagent_id,status,resolved_model?}}` 或 `{ok:false,error:{message}}`。

## 设计原则

- **单一解析真源**：`spawn_teammate` / `subagent` / `acp_delegate` 的 trace→行重建逻辑只写在
  `crates/pony-agent-core/src/agent/history_agents.rs`，TUI 与桌面端都消费它，禁止各自复制解析。
- **只读**：历史行不参与 live 刷新、不可选中/不可进入、不参与动效、不计入 `selectable_count`。
- **不编造**：没有落库时刻 ⇒ `started_at_ms = 0`；没有真实子会话 id ⇒ `session_id = None`；
  未知状态/字段缺失 ⇒ 跳过该条（fail-soft），绝不 panic、绝不造行。
- **不谎报运行中**：历史进程已结束。`status` 原样保留 wire 值（`running`/`active`/…），
  但渲染层对历史行一律不画转动帧；`is_driving` 视为 `false`。

## 契约 1：core 唯一解析器

新增 `crates/pony-agent-core/src/agent/history_agents.rs`（`pub mod history_agents;` 挂到 `agent/mod.rs`）：

```rust
/// 历史会话里一个「在场智能体」的只读行（队友 / 子智能体 / ACP 外部委派）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryAgentRow {
    pub kind: HistoryAgentKind,
    /// 队友 target / 子智能体子会话 id 兜底 / ACP agent_id（稳定身份，用于 upsert 去重与渲染键）。
    pub name: String,
    /// 队友角色（`member.role`）；子智能体与 ACP 为 `None`。
    pub role: Option<String>,
    /// 展示主文案：队友 description → 子智能体 `arguments.description` → ACP `arguments.description`。
    pub description: String,
    /// wire 原样状态（`running` / `active` / `completed` / `failed` / `inactive` / `interrupted` …）。
    pub status: String,
    pub model: Option<String>,
    pub error: Option<String>,
    /// 真实子会话 id：仅 `subagent` 成功路径有（`result.subagent_id`）。
    /// 队友 / ACP / 失败子代理 ⇒ `None`（历史行不可进入，禁止编造 UUID）。
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryAgentKind { Teammate, Subagent, AcpDelegate }

/// 从已落库 turn trace 重建历史在场智能体（按 trace 顺序，同类同 `name` 后者覆盖）。
pub fn agents_from_turn_traces(traces: &[TurnTraceRecord]) -> Vec<HistoryAgentRow>;
```

解析口径（工具名归一化与既有 TUI 一致：`canonical_tool_name` 优先、回落 `name`，去 `_ - .` 空格后小写）：

| 工具键 | 取值 | 产出 |
|---|---|---|
| `spawnteammate` | `result.result.member`：`target`(必需)、`name`、`role`、`status`(必需)、`description`；`result.result.resolved_model`；失败 `{ok:false}` ⇒ 跳过（无身份） | `Teammate`，`name = target`，`description` 取 `member.description`，空则回退 `name` |
| `subagent` | 成功：`result.subagent_id`(必需) + `result.status`(必需) + `result.resolved_model`；失败：`error.message` 必需，`name = activity.id`，`status = "failed"` | `Subagent` |
| `acpdelegate` | 成功：`result.sessionId` 或 `result.session_id` + `agent`（缺失回落 `arguments.agent`）；失败跳过 | `AcpDelegate`，`name = agent_id`，`description` 取 `arguments.description`，`status = "completed"` |

纪律：
- `activity.status == "planned"`（大小写无关）⇒ 跳过；
- JSON 解析失败 / 类型不符 / 必需字段缺失 ⇒ 跳过该条；
- 去重键 = `(kind, name)`，后写覆盖（同一队友多轮 `spawn_teammate` 只留最后一次快照）；
- 不读任何进程内注册表（`TEAM_STATE`、`active_delegates_for_session` 等）。

## 契约 2：TUI 接线

- `SessionHistorySnapshot` 新增 `pub teammates: Vec<HistoryTeammateRow>`；`is_empty()` 与
  `has_agent_rows()` 必须纳入它。`HistoryTeammateRow` 字段：`target/name/role/description/status/model/error`。
- `session_history::from_traces` 的 `subagents` / `acp` / `teammates` 三集合**必须**来自
  `history_agents::agents_from_turn_traces`（一次调用后按 kind 分组映射），不得保留第二份解析。
- `task_center::agents_rows` 历史兜底分区新增 `队友（历史）`（顺序：队友 → 子智能体 → ACP），
  历史行仍不可选中（`pick_index` 不递增）。
- `agents_badge_counts` 历史态总数 = `teammates + subagents + acp`，running 恒 `0`。
- 工坊右栏 `studio::model::project_right_cards`：live 三源全空且 `history_snapshot` 有 agent 行时，
  追加历史卡片（`state = Idle`、`phase = Idle`、`session_id = None`、无动效），保证工坊模式不空白。
- `hydrate_state_from_session` 只写一处（现状不变）；`reset_session_scope` 清空（现状不变）。

## 契约 3：桌面端接线

- 新增 Tauri 命令 `team_get_history_agents(session_id: String) -> Result<Vec<HistoryAgentRow>, String>`：
  经 `HostControlPlane::load_session_runtime_view`（`session_id` 有值、其余 `None`）取 `session.turn_trace_history`，
  调用 `pony_agent_core::agent::history_agents::agents_from_turn_traces`，`serde_json::to_value` 返回。
  `session_id` 空白 ⇒ 返回空数组（fail-closed，不暴露他人会话）。必须在 `lib.rs` 的 `generate_handler!` 注册。
- `src/types/team.ts` 新增 `HistoryAgentKind` / `HistoryAgentRow`（camelCase 由后端 `HistoryAgentRow` 的 serde 决定：
  **契约要求后端该结构体加 `#[serde(rename_all = "camelCase")]`**，前端字段为
  `kind` / `name` / `role` / `description` / `status` / `model` / `error` / `sessionId`）。
- `src/stores/team.ts` 新增 `historyAgents: HistoryAgentRow[]` 与 `historyAgentsSessionId: string | null`；
  新增 action `ensureHistoryAgents(sessionId)`：**幂等**（同一 sessionId 只拉一次），仅在
  `members` 过滤 `lead` 后为空 **且** `subagentRuns` 为空时调用；会话切换时清空。
  调用点：`fetchTeamOverview` 成功分支末尾（不阻塞主流程，失败静默）。
- `TeamRosterPanel.vue`：`members` / `subagentRuns` 皆空且 `historyAgents` 非空时渲染只读分区
  `队友（历史）` / `子智能体（历史）` / `ACP 委派（历史）`；历史行**不可点击**（不绑定点击 handler，
  不出现「尚无独立会话」提示），行尾不显示「运行中」动效。
- `HomeSidebar.vue` 的 `hasSubagents` 纳入 `historyAgents.length > 0`，使历史会话也能展开团队面板。
- 性能红线：历史命令**不得**进入 2s 轮询；只由 `ensureHistoryAgents` 幂等拉一次。

## 契约 4：验收测试（Test Agent 红相锚定，Executor 不得改）

1. core 单测（`crates/pony-agent-core/src/agent/history_agents_tests.rs`，`#[cfg(test)]` 挂载）：
   - 真实形状夹具：队友成功 2 条（同名二次派生只留后者）+ 子代理成功 + 子代理失败 + ACP 成功；
   - 断言：kind/name/status/description/session_id 逐字段正确；`session_id` 仅子代理成功路径有值；
   - 断言：`planned` 跳过、未知工具跳过、坏 JSON 跳过且不 panic、`ok:false` 的队友不产行；
   - 断言：**不读进程内注册表**（函数签名只吃 `&[TurnTraceRecord]`，天然满足；用例不预置 `TEAM_STATE`）。
2. TUI 测试（`crates/pony-tui/src/tui/tests/history_agents_backfill_tests.rs`）：
   - `from_traces` 产出 teammates 且 `has_agent_rows()` 为真；
   - live 三源全空时 Agents 页签出现「队友（历史）」且正文可见，`selectable_count == 0`；
   - `agents_badge_counts` 历史态为 `0/total`（total 含队友）；
   - 工坊 `project_right_cards` 历史态补出卡片且 `session_id` 为 `None`、`state == Idle`。
3. 桌面端前端 spec（`src/stores/__tests__/team-history-agents.spec.ts`）：
   - live 全空 ⇒ 调一次 `team_get_history_agents` 并写入 `historyAgents`；
   - 二次 `fetchTeamOverview` 不重复调用（幂等）；
   - 切会话清空并允许重新拉取；
   - live 非空 ⇒ 不调用历史命令。
4. 回归红线：既有 16 条 `drawer_history_and_glyph_tests` 全绿；`src-tauri/tests/tauri_command_surface.rs` 命令面清单测试全绿。

## 写域（正交，禁止越界）

| 角色 | 允许写 |
|---|---|
| Protocol Agent | `crates/pony-agent-core/src/agent/history_agents.rs`(空桩+类型)、`crates/pony-agent-core/src/agent/mod.rs`、`crates/pony-tui/src/tui/session_history.rs`(仅字段与签名)、`src-tauri/src/commands/team.rs`(命令签名 stub)、`src-tauri/src/lib.rs`、`src/types/team.ts`、`src/stores/team.ts`(字段与 action stub) |
| Test Agent | `crates/pony-agent-core/src/agent/history_agents_tests.rs`、`crates/pony-tui/src/tui/tests/history_agents_backfill_tests.rs`、`crates/pony-tui/src/tui.rs`(仅 `#[path] mod` 注册)、`src/stores/__tests__/team-history-agents.spec.ts` |
| Executor-Rust | `crates/pony-agent-core/src/agent/history_agents.rs`、`crates/pony-tui/src/tui/session_history.rs`、`crates/pony-tui/src/tui/task_center.rs`、`crates/pony-tui/src/tui/studio/model.rs` |
| Executor-Desktop | `src-tauri/src/commands/team.rs`、`src/stores/team.ts`、`src/components/team/TeamRosterPanel.vue`、`src/components/HomeSidebar.vue` |

## 构建口径（强制）

- 一律 `bash scripts/cargo-lane.sh <cargo 参数>`（8 job + 全局 flock）；禁止裸 `cargo`。
- 前端：`npx vitest run <spec>` 定点，收口再 `npm test`。
- 重活（全量 `cargo:check:shared` / `npm run verify`）只由 Lead 独跑。
