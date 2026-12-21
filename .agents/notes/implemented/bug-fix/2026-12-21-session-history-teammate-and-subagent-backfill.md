# Agent Note: 历史会话的队友与子智能体回填（TUI + 桌面端共用一个解析器）

Status: implemented

## Problem

加载历史会话（TUI `/resume`、`pony resume`、桌面端切换会话）后，原会话里派生过的**队友**（`spawn_teammate`）与
**子智能体**（`subagent`）在界面上全部消失：

- TUI Ctrl+T 抽屉 Agents 页签：`crates/pony-tui/src/tui/session_history.rs::from_traces` 的 `match tool_key(activity)`
  只覆盖 `todowrite / teamtaskcreate|teamtaskupdate / subagent / acpdelegate / jobstart`，
  **没有 `spawnteammate` 分支** ⇒ 队友历史行永远为空；工坊右栏 `studio::model::project_right_cards`
  也只读 live 内存表，历史态右栏一片空白。
- 桌面端：`src-tauri/src/commands/team.rs` 的 `team_get_roster` / `team_get_subagent_runs` / `team_get_tasks`
  全部直读进程内注册表（`orchestration::TEAM_STATE` 等）；`src/stores/team.ts::fetchTeamOverview`
  切会话即清空 `members/subagentRuns`，之后每 2s 轮询只能拿到空表 ⇒ 历史会话下团队面板恒空。
- 实测 `~/.local/share/PonyAgent/sessions.db`（809 个会话）：
  仅 `spawn_teammate` 记录 29 个、仅 `subagent` 17 个、两者都有 16 个 —— 即 45 个会话的队友历史必然丢失。

根因与 `2026-12-12-tui-drawer-emoji-glyph-and-session-history-backfill` 同源：这些状态全是进程内内存表，
进程重启/恢复后必然为空；区别在于上一轮只回填了 TUI 的 todo / team_task / subagent / acp / job 五类，
**漏了队友，且桌面端完全没有历史回填路径**。

## Decision

1. **单一解析真源下沉到 core**：新增 `crates/pony-agent-core/src/agent/history_agents.rs`，
   暴露 `HistoryAgentRow` / `HistoryAgentKind` / `agents_from_turn_traces(&[TurnTraceRecord]) -> Vec<HistoryAgentRow>`
   （`#[serde(rename_all = "camelCase")]`），一次调用重建队友 / 子智能体 / ACP 三集合。
   口径：工具名经 `canonical_tool_name` 优先回落 `name`、去分隔符后小写归一；`status == "planned"` 跳过；
   `spawnteammate` 取 `result.member.{target,status}`（必需）与 `role/description/model`（可选），失败跳过；
   `subagent` 成功取 `subagent_id + status`（`session_id = Some(subagent_id)`），失败用 `activity.id` 作身份、
   `status = "failed"`、`error.message`；`acpdelegate` 取 `sessionId|session_id` + `agent`，`status = "completed"`；
   去重键 `(kind, name)` 后写覆盖；坏 JSON / 缺字段 fail-soft 跳过，绝不 panic、绝不读内存表。
2. **TUI 接线**：`SessionHistorySnapshot` 增 `teammates: Vec<HistoryTeammateRow>`，`from_traces` 改为
   消费 core 解析器（不再保留第二份 JSON 解析）；Agents 页签历史兜底增「队友（历史）」分区（顺序
   队友→子智能体→ACP，历史行不可选中、不画转动帧、不含 `[当前]`）；`agents_badge_counts` 历史态总数计入队友、
   running 恒 0；工坊 `project_right_cards` 在 live 全空时补历史卡片（`Idle`、`session_id=None`、无动效）。
3. **桌面端接线**：`src-tauri/src/commands/team.rs` 新增 `team_get_history_agents(session_id)`，
   经 `HostControlPlane::load_session_runtime_view` 取 `session.turn_trace_history` 并调用同一 core 解析器
   （空白 `session_id` fail-closed 返回空数组），注册到 `generate_handler!`；
   `src/stores/team.ts` 新增 `historyAgents` / `historyAgentsSessionId` 与**幂等** action `ensureHistoryAgents`
   （同会话只拉一次、仅 live 全空才拉、切会话清空、不进 2s 轮询）；
   `TeamRosterPanel.vue` 在 live 全空且历史行非空时渲染只读分区（不可点击），`HomeSidebar.hasSubagents` 纳入历史行。
4. **验收**：core / TUI / 前端三套红相验收测试（`crates/pony-agent-core/src/agent/history_agents_tests.rs`、
   `crates/pony-tui/src/tui/tests/history_agents_backfill_tests.rs`、
   `src/stores/__tests__/team-history-agents.spec.ts`），既有 16 条 `drawer_history_and_glyph_tests` 与
   `src-tauri/tests/tauri_command_surface.rs` 命令面清单保持全绿。

## Alternatives considered

- **只在 TUI 的 `session_history.rs` 补一个 `spawnteammate` 分支**：改动最小，但桌面端仍然空白，
  且 `subagent` / `acp_delegate` 解析会在 TUI 与桌面端各存一份，口径必然漂移；契约要求两端同源，否决。
- **让桌面端在前端 TypeScript 里解析 `turn_trace_history`**：会把 wire 语义复制到渲染层，违反
  「Rust 核心与前端渲染职责分离」的架构不变量，且前端拿不到完整的 `TurnTraceRecord`，否决。
- **为历史队友生成占位 `session_id`（如 `teammate-<target>`）以便点击进入**：历史子会话未必可加载，
  造 UUID/假 id 会让「能否进入」的判定误判，也违背既有「历史行不可进入」契约（`2026-12-12` 同款纪律），否决。
- **把 `history_snapshot` 也纳入 2s 常驻刷新**：live 表在历史会话里恒空，常驻刷新会把回填刷回空；
  既有 `b7_live_resync_does_not_wipe_history_snapshot` 已锁定该纪律，否决。
- **在 `TeamRosterPanel` 里每 2s 轮询 `team_get_history_agents`**：会反复读盘与 hydrate 会话，
  且历史数据在一次会话内不变；改为幂等拉一次，否决。

## Consequences

- 历史会话下 TUI 抽屉 Agents 页签、工坊右栏、桌面端团队面板均能看到原会话的队友 / 子智能体 / ACP 委派
  （只读、不可进入）。
- 历史回填的数据源仍只有 `turn_trace_history[].tool_activities[]`，不新增磁盘 schema；
  `DEFAULT_HISTORY_LIMIT = 24` 意味着更早的派生记录不在历史窗口内，这是既有上限，不在本条范围。
- 新增一条 Tauri 命令（`team_get_history_agents`），命令面冻结测试自动扫描声明与注册表，两侧已在册。
- 相关旧条：`2026-12-12-tui-drawer-emoji-glyph-and-session-history-backfill`（TUI 五类回填先例，本条为其补洞与跨端扩展）。
