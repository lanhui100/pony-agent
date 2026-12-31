# Agent Note: 三态协作模式（审批 / 自动 / 规划）与持久 HITL `ask_user`

Status: implemented

## Problem

1. **限时 `ask_user` 造成两头不讨好的交互割裂**：按旧协议 `.agents/notes/archived/architecture/2026-12-05-timed-ask-user-o1a-protocol.md`，生产宿主（TUI 与 Desktop）在 Goal 模式下或模型显式传 `timeoutSeconds` 时会对 `ask_user` 启用 120 秒前台等待，超时后返回 `{ pending: true, ... }` 并自动降级收起提问面板。结果在用户需要拍板的场景下，超时后模型往往按推荐假设自行推进导致返工；在用户希望 Agent 自主跑完目标的场景下，又白等 120 秒并遗留悬空待答卡片。
2. **交互端缺少明确的自主推进模式，且权限与自治维度耦合**：此前 TUI（`Ctrl+P`）与桌面端（`WorkspaceComposer.vue`）直接向交互用户暴露底层 `PermissionProfile` 三档（工作区查看 / 工作区修改 / 完全权限），导致“只读查看”与 `Plan` 模式语义重叠，且缺少一个“授权 Agent 自主推进、禁用 `ask_user` 与常规审批中断”的清晰模式。
3. **会话内切换模式不能破坏 Prompt KV-Cache**：若在交互会话中途切换模式时动态从请求 `tools` 数组中删除 `ask_user`，会直接击穿位于请求最顶端的 `tools + system` 前缀缓存，造成整条对话历史 Cache Miss。

## Decision

建立**“内核双轴正交、交互层按场景降维”**的协作与权限模型，并彻底回归纯粹的持久 HITL `ask_user`（取代 `.agents/notes/archived/architecture/2026-12-05-timed-ask-user-o1a-protocol.md`）：

1. **移除 `timed_ask` 限时放行，非自动模式统一严格持久 HITL**：
   - 协议层（`crates/pony-protocol`）：从 `TOOL_ASK_USER` schema 移除 `timeoutSeconds` 参数（同步更新 `tool_surface_singularity.rs` 金标），移除 `DEFAULT_ASK_TIMEOUT_SECONDS` / `ASK_HARD_WAIT_TIMEOUT_SECONDS` / `MAX_ASK_TIMEOUT_SECONDS` / `AskWaitMode` / `parse_ask_wait_mode` 及 `DispatchBudgetConfig.default_ask_timeout_seconds`。
   - 调度与控制面（`crates/pony-tools`、`crates/pony-agent-core`）：移除 `timed_ask.rs`、`TimedAskSignal` 及 `HostControlPlaneBuilder::with_default_timed_ask()`；所有 `ask_user` 在允许调用时一律走 `WaitingHost` → `Suspended` + `ask_persistence` 持久落盘，永不因超时自动放行，重启或加载历史会话时仍保持 HITL 待答状态直至用户明确作答或取消。
   - 宿主端（`crates/pony-tui`、`src-tauri`、`src/`）：移除 TUI 的 timed ask 降级逻辑（`maybe_degrade_timed_ask_on_turn_progress`、`ask_timed_pending_hint`）与桌面端 `AskUserToolCallCard.vue` 的 timed pending 特判，生产宿主不再启用默认超时。

2. **内核双轴正交：`PermissionProfile` × `AutonomyMode`（零破坏 CLI Headless 颗粒度）**：
   - 保留 `PermissionProfile`（`ReadOnly` / `WorkspaceWrite` / `FullAccess`）与 CLI Headless `--permission-mode` 自由组合能力；CLI Headless 默认 `Autonomous` 且继续通过 `headless_*` recipe 从工具集中不含 `ask_user`。
   - 新增会话级 `AutonomyMode`（`Interactive` / `Autonomous`）与交互三态协作模式 `CollaborationMode`（`Standard` 审批 / `Auto` 自动 / `Plan` 规划）：
     - **`Standard`（审批，交互端默认）** → `PermissionProfile::WorkspaceWrite` + `AutonomyMode::Interactive`（退出 `PlanMode`）：工作区内常规推进，越界/高危弹审批，`ask_user` 严格持久 HITL。
     - **`Auto`（自动）** → `PermissionProfile::FullAccess` + `AutonomyMode::Autonomous`（退出 `PlanMode`）：授权按目标自主推进，禁用 `ask_user`，不因常规审批中断（仅保留全局安全红线 Denylist）。
     - **`Plan`（规划）** → `PermissionProfile::ReadOnly` + `PlanMode` 激活 + `AutonomyMode::Interactive`：只读调研、写/执行硬锁定、经 `ExitPlanMode` 交审。
   - 历史配置与快照中的 `read_only` / `workspace_write` / `full_access` 分别平滑映射到 `Plan` / `Standard` / `Auto`。

3. **保 KV-Cache 的会话内 `Auto` 模式门控（复用 `PlanMode` 范式）**：
   - 交互会话内切换 `Auto` 模式时**保持 `tools` 数组与 frozen system prefix 完全不变**，确保 100% 维持 KV-Cache 命中。
   - 新增独立模块 `crates/pony-tools/src/autonomy_mode.rs`（会话级持久化 sidecar，对标 `plan_mode.rs`）：
     - 在尾部 `<system-reminder>`（接入 `volatile_reminder_diff.rs` 的独立 `StatefulSectionKey`）中增量注入/撤除 `Auto` 模式策略提示，明确告知模型已获授权自主决策、禁止调用 `Ask`、遇到歧义按最佳实践推进并在结果中说明假设。
     - 在 `governed_executor.rs` 增加 `autonomy_mode_gate` 硬门控：若模型在 `Autonomous` 模式下仍调用 `ask_user`，直接返回结构化拒绝结果（不落盘、不弹窗、不挂起），指引模型立即自主继续。
   - **Pending Ask 切换边界**：当会话存在未决 `Pending` Ask 时切换至 `Auto` 模式，控制面自动以“用户已切换至自动模式，请自行按最佳方案继续”消费当前未决 Ask，避免会话卡死在 `Suspended` 态。

4. **TUI 与桌面端统一交互三态与快捷键**：
   - 桌面端 `WorkspaceComposer.vue` 将原先 3 档权限下拉菜单替换为 `审批` / `自动` / `规划`，`自动` 模式以琥珀色醒目高亮并在切入时提示授权边界。
   - TUI 将原先底栏权限标签、`/settings` 默认模式与轮转快捷键统一替换为 `审批` / `自动` / `规划`；双端统一支持 `Shift+Tab` 轮转切换，TUI 保留 `Ctrl+P` 兼容与 `/plan`、`/mode` 命令兼容。

## Alternatives considered

1. **会话内切换 `Auto` 模式时动态从 `tools` 数组中删除 `ask_user`**：否决。`tools` 位于 Anthropic / OpenAI / DeepSeek Prefix Cache 最顶端，中途增删工具会立刻导致整条会话从 token 0 开始全量 Cache Miss；改为“CLI 启动时静态不含 + 交互会话内固定 `tools` + 尾部 `<system-reminder>` 增量 + `governed_executor` 硬门控”，在保证模型绝不触发 HITL 阻塞的同时 100% 保住前缀缓存。
2. **保留 `timed_ask` 并仅调大超时时间或增加“超时自动选推荐项”开关**：否决。只要存在墙钟超时放行，就无法区分“用户暂时离开但必须由人拍板”与“用户授权自主推进”，状态机复杂且用户心智混乱。
3. **在 TUI / 桌面端把 `PermissionProfile`（3 档）与 `AutonomyMode`（2 档）做成两个独立开关**：否决。会产生 6 种组合（含“只读 + 自动”等无意义组合），显著抬高交互心智负担；前端降维为 `审批 / 自动 / 规划` 三态预设、CLI Headless 保留完整底层颗粒度，兼顾易用性与自动化灵活性。

## Consequences

- 正面：非自动模式下 `ask_user` 回归单一、可预期的持久 HITL 语义，不再超时跑偏；`Auto` 模式提供清晰的自主推进体验且零破坏 KV-Cache；TUI 与桌面端交互心智与快捷键完全对齐，同时 CLI Headless 细粒度权限零损失。
- 代价：移除 `timeoutSeconds` 后，`builtin:ask_user` schema 金标（`tool_surface_singularity.rs`）与 O1-A 相关测试需同步更新或退役；旧会话快照中的 `read_only` / `workspace_write` / `full_access` 需通过兼容映射层透明承接。
- 机械门禁覆盖：`npm run adr:check`、`npm run cargo:check:shared -- --all-targets`、`npm run cargo:check:release`、`npm run rust:lint`、`npm test`、`npm run verify`。
