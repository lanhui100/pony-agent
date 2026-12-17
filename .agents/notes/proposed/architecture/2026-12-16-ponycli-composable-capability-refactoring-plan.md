# Agent Note: Pony Agent 组合式能力装配与零阻断 CLI 增量重构（垂直能力包 + 单调求交策略）

Status: proposed

## Problem

`ponycli` 接入 Pony Agent Review（CI 无头只读审核）后，源码核查暴露出“全量预装 + 运行期黑名单减法”的架构债，导致无头 CLI 仍会被中间审批/交互阻断并浪费 Token：

1. **全量注册与全局单例缓存**：`governed_executor.rs:769` 无条件加载全量 `ToolRegistrySnapshot::builtin()`（47 项）并注册全部 Handler；`mcp_config.rs:1215` 的 `surface_tool_definitions()` 依赖进程级全局缓存，未按 Agent 实例能力面生成。
2. **交互能力硬编码与审批漏网（Review 阻塞主因）**：`runtime/mod.rs:534`（及 `pony-tui/bootstrap.rs:183`）硬编码 `host_control_available: true`，导致无头模式下 `ask_user`、`plan_control`（`ExitPlanMode`）、越界文件读（`path_gate_decision`）、外部 MCP `requires_approval` 及 `ToolRule::Ask` 触发 `turn:suspended`（exit 6）中断 Review；`acp_delegate` 在无头下仍走 `DispatcherPermissionHandler` 轮询挂起。
3. **多消费点双轨漂移与子会话未单调收紧（Review 阻塞与提权成因）**：`CapabilityRegistry`（`ToolSearch`/`planner_skills`）、`LocalTurnPlanner` 与 `prompt_contract.rs` 未联动实例装配面；`subagent_runtime.rs:1541`、`orchestration.rs:2838-2860` 与 `execute_workflow` 未继承父会话只读/非交互边界；`execute_acp_delegate`（`tools_orchestration.rs:213-228`）的 `capabilities_hint` 来自启动期静态 spec，未与父 `ExecutionPolicy` 求交收紧。
4. **CLI 入口健壮性缺陷（面向通用 PTY/管道脚本与本地 REPL，非当前 `pr-review.mjs` 阻塞成因）**：`main.rs:253` 在 `text`+TTY 且未传 `--timeout-secs` 时可能卡死于交互选模型；`main.rs:2505` 在传 `-p` 且 stdin 为未关闭 pipe 时阻塞于 `read_stdin_if_piped()`；本地 REPL 无审批续轮 UI。

## Proposal

借鉴 DeepSeek Harness（DSH）的“空内核 + 垂直能力包 + 组合根做加法装配”思路，以 Rust 静态组合（`CapabilityModule` + `AssemblyContext` + `AgentAssembler` + `Recipe` + `ExecutionPolicy`）分阶段增量演进（完整分层设计、5 配方×15 模块矩阵、门禁与三轮审阅闭环见 [`docs/architecture/ponycli-composable-capability-refactoring-plan.md`](../../../../docs/architecture/ponycli-composable-capability-refactoring-plan.md)）：

1. **Wave 1a / 1b（Review 止血 + CLI 入口解耦）**：1a 在 `pony-protocol` 定义纯值契约 `ExecutionPolicy`（既有 `headless::PermissionMode` 设为 `PermissionProfile` 类型别名；`ExecutionBudget` 保留独立的 `max_tool_hops` 与 `max_tool_followups`），移除 `host_control_available: true` 硬编码，`PolicyEngine` 落地 Stage-1 单调求交 + Stage-2 返回前归约（早于 `child_dispatch.rs:175` preflight）；1b 在 `pony-cli` 引入 `CliInvocationMode` 收口启动期交互并接入 `NonInteractive`（`serve`/`acp_server` 保持 `Interactive`）。
2. **Wave 2（垂直能力包、`AgentAssembler`、`Recipe` 与子会话继承）**：先从全量 47 项 `ToolRegistrySnapshot::builtin()` 定好 winner / exposure / 槽位序，装配期校验跨模块 primitive 唯一性，再按挂载集合裁剪并经 `from_descriptors(format!("recipe:{}@v1", recipe.id), ...)` 构造实例快照（根治 `from_builtin_definitions(subset)` 重算胜者导致的 `Run -> time_now` 静默漂移），复合工具权限集按 `active_primitives ∩ READ_ONLY_PRIMITIVES` 动态派生；垂直拆出 `Goal`/`Todo` 分离模块、独立 `GitReadExtensionsModule`（无 shell 直调且遵守 `Dynamic` 身份与 `product_visible_tool_name` 遥测规范）、投影期过滤的 `McpOverlayModule`（保留全局通道）及 `ReadOnlySubagentModule`/`FullTeamOrchestrationModule`/`AcpDelegateModule`；穿透 `trusted_skill_roots_with_policy` 的 `allow_global_skill_symlink_escape` 参数并贯通子会话与 `acp_delegate` hint 的 `narrow()` 继承。
3. **Wave 3（实例级 Prompt、模型工具面切换与 KV Cache 对齐）**：先从 `context.rs`（当前 2995 行）拆出 `context_compaction_prefix.rs` 确保净减行；`prompt_contract.rs` 新增带空段兜底且不 panic 的 `render_system_prompt_for`（保留全局 `base_system_prompt()` 冻结语义）；`turn_prep.rs:319` 改由轮初冻结的 `TurnCapabilitySnapshot`（不动既有 `pony_protocol::tool_contract::TurnToolView` 授权面）提供模型工具面并透传主对话与 Prefix-Fork `CompactionPrefixContext`，同步收口 `ToolSearch` / `planner_skills` / `LocalTurnPlanner`。
4. **Wave 4a / 4b（`ponycli` 配方切换与 `pr-review.mjs` 分段上线）**：4a 合入 `ponycli` 5 配方与三档 `--permission-mode` 映射（`read-only`/`deny` ⇒ `headless_readonly`，`workspace-write` ⇒ `headless_workspace_write`，`full-access` ⇒ `headless_workspace_write` + `FullAccess` 放开 `allows_external_read()`）及 `--non-interactive` / `--allowed-tools` / `--disallowed-tools` / `--max-tool-hops`；待 `pr-review.yml` 的 `trusted-base` 二进制缓存刷新后，4b 再独立升级 `scripts/pr-review.mjs`。
5. **Wave 5（收编旧碎片与清理）**：将 `SessionRolePreset` 迁移至命名 `Recipe`，移除手写 `denied_tools` 黑名单、冗余 `ToolSurfacePolicy` 过滤与散落 `== Some("full_access")` 硬编码。

## Alternatives considered

1. **备选 A：仅在 `ponycli` 或 `GovernedPolicyEvaluator` 增加 `if is_cli` 补丁式拦截**。
   - **落选原因**：属于“全量预装 + 事后减法”，多余 Schema 与 Prompt 仍每轮消耗 Token 并诱导模型误调，且持续放大 Surface-Policy 漂移。
2. **备选 B：在 `read_only` 模式下为 `ShellModule` 增加 `Run(git diff*)` 字符串前缀白名单**。
   - **落选原因**：`tools/run.rs` 经 `sh -lc` / `cmd /C` 执行，前缀匹配可被 `&&`/`$(...)`/`>`/`\r\n` 及 `git diff --output` / `-c core.pager=...` 轻易绕过；改用无 shell 直调且清洗参数与环境变量的 `GitReadExtensionsModule` 才是根治方案。
3. **备选 C：直接向 `ToolRegistrySnapshot::from_builtin_definitions` 传入子集或让 `pony-protocol` 反向委托 `pony-tools`**。
   - **落选原因**：前者会按子集重算多对一产品名胜者导致 `Run -> time_now` 等静默漂移（`contract.rs:271-311`），后者会造成 Cargo 循环依赖阻断 `scripts/check-crate-layering.mjs`；必须保持 `pony-protocol` 为全量真源，先定胜者后裁剪。

## Acceptance criteria

1. **零阻断、防漂移与分阶段物理裁剪**：`NonInteractive` 下遍历全工具、越界读、`ToolRule::Ask`、`ExitPlanMode` 与 `workspace_batch` 混合越界读，`turn:suspended` 与 `PendingControlRequest` 持久化次数恒为 0；全部 5 个 `Recipe` 无跨模块重复 primitive，存活产品名 winner 与全量 47 项一致；Wave 2 实现 Dispatcher 快照物理不含禁用工具，Wave 3 实现 `TurnCapabilitySnapshot.model_tools` 模型面物理不含禁用工具定义；Wave 4a 验证三档 `--permission-mode` 配方落点并显式记录 REPL 移除 `AskUser`/`PlanMode`/`AcpDelegate` 的工具面收口。
2. **双序全量锚定、既有契约与可观测性全绿**：装配器全量配方产出的模型工具面 `Vec<ToolDefinition>`（定义序）== TS1 `FROZEN_BUILTIN_SURFACE_ORDER` 47 项（逐项含序），且 `ToolRegistrySnapshot.descriptors`（产品槽位序）== `BUILTIN_GOLDEN` 47 项（逐项含序并匹配 Golden Hash）；`crates/pony-agent-core/tests/tools_stop_suite/prompt_tool_consistency.rs`（PT1–PT6）、`context.rs:2829`（4309 字节）、`wave25_capability_honesty_test.rs`、`headless_contract.rs`、`crates/pony-cli/tests/cli_suite/{cli_acceptance.rs, ponycli_e2e_regression_test.rs}`、`p2_a_http_sse_server` / `p2_b_acp_server`、`npm run contract:check`、`GATE_BASE=origin/main node scripts/observability/gate.mjs`（修改 `docs/observability.yaml` 的提交须带 `[decl-change-approved]`）、`scripts/check-crate-layering.mjs` 与 `size:check` 全绿。
3. **可无损回滚与留痕**：全程不修改 `crates/pony-storage` 表结构与 `PendingControlRequest` / `cli-sessions.json` 落盘格式，`DispatchContext` 新增字段全加 `#[serde(default, skip_serializing_if = "Option::is_none")]`，任意 Wave 可独立 `git revert`；Wave 1a 开工时登记 `backlog/log/<批次>.jsonl`。

## Risks

1. **CI 红线路径触碰**：Wave 1a/2/5 触碰 `**/governed_executor*` 与 `**/path_permission*`，Wave 4b 触碰 `scripts/pr-review*`，均命中 `.github/redline-paths.txt` 阻断 auto-merge，需走人工确认合入。
2. **`trusted-base` 发布窗口错配**：若单 PR 同时改 `ponycli` 新参数与 `scripts/pr-review.mjs`，缓存旧二进制将报 `ExitCode::Usage(2)`；必须严格按 Wave 4a → 缓存刷新 → Wave 4b 分段合入。
3. **Wave 2 → Wave 3 中间过渡态**：Wave 2 合入后至 Wave 3 合入前，Dispatcher 快照已物理裁剪禁用工具，但 `turn_prep.rs:319` 尚未切换至 `TurnCapabilitySnapshot`，模型输入面短期仍沿用旧全量列表；Wave 3 合入后彻底消除。
4. **热点文件冲突与行数红线**：`context.rs`（2995 行）与 `governed_executor.rs` 为高冲突热点，实施时必须遵循“先拆独立模块、存量文件净减行”纪律。
