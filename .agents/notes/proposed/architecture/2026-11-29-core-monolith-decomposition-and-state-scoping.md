# Agent Note: 核心巨型热点模块分域拆解与工具/可观测性全局态实例收口

Status: proposed

> **人工已批准（2026-11-28）**：按**方案 A（微调执行顺序）**推进：
> ① 优先清理 `docs/observability.yaml` 17 次重复注记与拆解零 API 风险的 `runtime/tests.rs`（13,811L）；
> ② 再拆 `control_plane/mod.rs`（10,740L）与前端 3 个 >2,200L 热点（`backlog:B1795916673404` / `B1795916674376`）；
> ③ 最后在 `B1795831358054`（L0 `OnceLock` 改显式 DI）落地后，统一收口 `pony-tools`（27 处）与 `pony-observability`（31 处）全局静态态（`backlog:B1795916673642`）。
> 本文件**仍留在 `proposed/`**直到核心波次落地——批准 ≠ 实现，提前迁 `implemented/` 即假闭环。

## Problem

尽管 `tui.rs`（`B1795856895831`）与 L0 `pony-protocol`（[2026-12-05-protocol-remove-oncelock-service-locators-and-di.md](../../implemented/architecture/2026-12-05-protocol-remove-oncelock-service-locators-and-di.md)）已进入治理队列，本次审计发现仓库内仍存在一批未被活跃 Backlog 覆盖的巨型单文件热点与进程级全局可变状态，严重阻碍多 Agent 并行开发与单进程并发单元测试：

1. **未登记的后端巨型冲突热点**：
   - `crates/pony-agent-core/src/agent/control_plane/mod.rs`：**10,740 行**（近 150 提交触碰 8 次，含全局 `CONTROL_PLANE_LOCK`）；
   - `crates/pony-agent-core/src/agent/runtime/tests.rs`：**13,811 行**（近 150 提交触碰 9 次，全部 runtime 测试塞在同一文件尾部高频冲突）；
   - `crates/pony-provider/src/provider/mod.rs`：**6,699 行**（触碰 6 次，多协议适配、客户端构建与冷却注册混居）；
   - `crates/pony-observability/src/otel/mod.rs`：**4,410 行**；`crates/pony-tools/src/dispatcher.rs`：**4,241 行**；`crates/pony-tools/src/workspace_hotloader.rs`：**3,920 行**。
2. **未登记的前端巨型热点**：
   - `src/components/ProviderConfigPage.vue`（2,480L）、`src/components/HomeWorkspace.vue`（2,387L）、`src/stores/runtime/orchestration.ts`（2,222L）、`src/components/HomeTracePanel.vue`（1,864L）、`src/stores/runtime/turn-events.ts`（1,782L）。
3. **非 L0 域的 58 处进程级全局可变状态**：
   - `crates/pony-observability` 持有 **31 处**进程级全局静态量（`STATE`, `ACTIVE_TURNS`, `TURN_EXPORTED_TRACE_IDS`, `GLOBAL_CLIENT`, `SPOOL`, `LOG_FILE` 等）；
   - `crates/pony-tools` 持有 **27 处**进程级全局静态量（`jobs::REGISTRY`, `mcp_config::{POLICY,SLOT,CACHE,INTERNED}`, `plan_mode::{STORE,LOADED}`, `HOOK_AUDIT_BUFFER` 等）；
   - 叠加 `docs/observability.yaml` 单文件 2,164 行（近 150 提交触碰 **21 次**，顶部注记重复粘贴 17 次），成为全仓第二高合并冲突点。

## Proposal

建议人工拍板批准以下分波次拆解与状态收口路线（与现有 `tui.rs` / `L0 protocol` 拆解互不冲突，按 surface 独立推进）：

1. **波次 1（控制面与测试热点优先解堵）**：
   - 将 `control_plane/mod.rs`（10,740L）按命令域拆出 `session_commands.rs`、`graph_commands.rs`、`inspection_commands.rs`、`capability_commands.rs`，`mod.rs` 收敛为薄路由与类型聚合；
   - 将 `runtime/tests.rs`（13,811L）按主题拆分为 `runtime/tests/{mod.rs, streaming.rs, tools.rs, cancel.rs, recovery.rs, compaction.rs}`，消除尾部追加冲突。
2. **波次 2（Provider / Tools / Observability 拆解与全局态实例收口）**：
   - 将 `provider/mod.rs`（6,699L）按协议族拆出子模块；将 `dispatcher.rs`（4,241L）按工具类别拆出执行路由；
   - 将 `pony-tools` 的 `JobRegistry`、`McpToolChannel`、`PlanModeState` 与 `pony-observability` 的 `OtelState` 逐步改为可构造的显式实例句柄（经 `AgentRuntime` 持有，仅在进程入口保留薄默认实例），解除单进程并行单测互染。
3. **波次 3（前端 3 个 >2,200L 热点与 `observability.yaml` 止血）**：
   - 将 `ProviderConfigPage.vue`、`HomeWorkspace.vue`、`orchestration.ts` 按子域组件/composable 拆解；
   - 清理 `docs/observability.yaml` 17 次重复注记，并评估将其按 crate/域拆分为 `docs/observability/*.yaml` + 生成聚合校验，消除 21 次/150 提交的高频合并冲突。

## Alternatives considered

- **方案 A：按「高冲突热点优先、3 波次渐进拆解 + 实例句柄收口」（推荐）**。每次拆解仅触及单一 surface，可复用现有 `file-size-baseline.json` 棘轮下降与等价测试套件验收，风险可控且立即释放多 Agent 并行产能。
- **方案 B：仅拆分文件行数、不处理 `pony-tools`/`pony-observability` 全局静态态**。改动更快，但落选：文件虽变小，单进程并行测试互染与多会话状态串扰的根因仍在，测试仍被迫依赖进程级隔离或串行锁。
- **方案 C：推倒重写为全新单文件/宏生成框架**。落选：爆炸半径覆盖 40 万行核心逻辑，无渐进验收边界。

## Acceptance criteria

1. `control_plane/mod.rs`、`runtime/tests.rs`、`provider/mod.rs`、`dispatcher.rs` 拆分后，`scripts/file-size-baseline.json` 豁免条目净下降且 `npm run size:check` 通过。
2. `pony-tools` 核心状态（`jobs`/`mcp_config`/`plan_mode`）支持按实例构造并在单进程 `cargo test` 下并行无锁通过。
3. `docs/observability.yaml` 消除重复注记，且高频冲突面显著下降。

## Risks

- `control_plane/mod.rs` 与 `runtime/tests.rs` 拆分期间若与其他功能 PR 并发修改同一文件，会产生一次性 rebase 成本，需选在低并发窗口按单主题 PR 快速合入。
- 将 `pony-tools` 全局态转为实例句柄时，需保持 `pony-agent-core` 对外公开 API 签名兼容或提供过渡默认构造器，避免大面积测试夹具同步断链。
