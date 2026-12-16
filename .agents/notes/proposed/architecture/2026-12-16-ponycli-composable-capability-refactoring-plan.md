# Agent Note: Pony Agent 组合式能力装配与零阻断 CLI 增量重构（垂直能力包 + 单调求交策略）

Status: proposed

## Problem

`ponycli` 接入 Pony Agent Review（CI 无头只读审核）后，源码核查暴露出“全量预装 + 运行期黑名单减法”的架构债，导致无头 CLI 仍会被中间审批/交互阻断并浪费 Token：

1. **全量注册与全局单例缓存**：`governed_executor.rs:769` 无条件加载全量 `ToolRegistrySnapshot::builtin()`（47 项）并注册全部 Handler；`mcp_config.rs:1215` 的 `surface_tool_definitions()` 依赖进程级全局缓存，未按 Agent 实例能力面生成。
2. **交互能力硬编码与审批漏网**：`runtime/mod.rs:534`（及 `pony-tui/bootstrap.rs:183`）硬编码 `host_control_available: true`，导致无头模式下 `Ask`、`ExitPlanMode`、越界文件读（`path_gate_decision`）、外部 MCP `requires_approval` 及 `ToolRule::Ask` 直接触发 `turn:suspended`（exit 6）中断 Review；`acp_delegate` 在无头下仍走 `DispatcherPermissionHandler` 轮询挂起。
3. **多消费点双轨漂移与子会话提权**：`CapabilityRegistry`（`ToolSearch`/`planner_skills`）、`LocalTurnPlanner` 与 `prompt_contract.rs` 未联动实例装配面；`subagent_runtime.rs:1541`、`orchestration.rs:2838-2860` 与 `execute_workflow` 未单调继承父会话只读/非交互边界。
4. **CLI 入口隐蔽阻塞**：`main.rs:253` 在带 PTY 的自动化/CI 场景下可能卡死于交互式选模型；`main.rs:2505` 在传 `-p` 且 stdin 为未关闭 pipe 时会永久阻塞于 `read_stdin_if_piped()`。

## Proposal

借鉴 DeepSeek Harness（DSH）的“空内核 + 垂直能力包 + 组合根做加法装配”思路，以 Rust 静态组合（`CapabilityModule` + `AgentAssembler` + `ExecutionPolicy`）分 5 个独立可回滚 Wave 增量演进（完整分层设计、接口定义、门禁与双路对抗审核闭环记录见 [`docs/architecture/ponycli-composable-capability-refactoring-plan.md`](../../../docs/architecture/ponycli-composable-capability-refactoring-plan.md)）：

1. **Wave 1（立即止血 + 契约与归约底座）**：在 `pony-protocol` 定义纯值契约 `ExecutionPolicy`（`HostInteraction` / `PermissionProfile` / `ExecutionBudget` / `narrow()`）；移除 `host_control_available: true` 硬编码；`PolicyEngine` 落地 Stage-1 单调求交门禁与 Stage-2 返回前归约（`NonInteractive` 下 `ApprovalRequired`/`WaitingHost` 折叠为可恢复 `Deny`，早于 `child_dispatch.rs:175` preflight）；前移 `ponycli` `CliInvocationMode` 收口修复 PTY 与 `-p`+pipe 阻塞，贯通子会话 `narrow()` 继承。
2. **Wave 2（垂直能力包、`AgentAssembler` 与 `GitReadModule`）**：保持 `pony-protocol` 47 项内建目录为底层纯真源（绝不反向依赖 `pony-tools`）；在 `pony-tools/src/capabilities/` 拆出 `AskUserModule`、`PlanModeModule`、`FsReadModule`、`FsWriteModule`、`GitReadModule`（复用 `TOOL_GIT_DIFF_REMOTE` + 扩展只读命令走 `RecipeExtension`、无 shell 直调并清洗参数/环境变量）、`ShellModule`、`McpOverlay`（支持 `load_mcp_sources` 策略过滤热重载）；在 `pony-agent-core` 拆出 `ReadOnlySubagentModule` 与 `FullTeamOrchestrationModule`。
3. **Wave 3（实例级 Prompt、双轨收口与 KV Cache 对齐）**：先从 `context.rs`（当前 2995 行）拆出 `context_compaction_prefix.rs` 确保净减行；`prompt_contract.rs` 新增带空段兜底的 `render_system_prompt_for`（保留全局 `base_system_prompt()` 冻结语义）；轮初冻结 `TurnToolView` 透传主对话与 Prefix-Fork `CompactionPrefixContext`，并同步收口 `ToolSearch` / `planner_skills` / `LocalTurnPlanner`。
4. **Wave 4a / 4b（`ponycli` 配方切换与 `pr-review.mjs` 分段上线）**：4a 先合入 `ponycli` 配方与 `--non-interactive` / `--allowed-tools` / `--disallowed-tools` / `--max-tool-hops`（100% 兼容旧 `--permission-mode deny`）；待 `pr-review.yml` 的 `trusted-base` 二进制缓存刷新后，4b 再独立升级 `scripts/pr-review.mjs`。
5. **Wave 5（收编旧碎片与清理）**：将 `SessionRolePreset` 迁移至命名 `Recipe`，移除手写 `denied_tools` 黑名单、冗余 `ToolSurfacePolicy` 过滤与散落 `== Some("full_access")` 硬编码。

## Alternatives considered

1. **备选 A：仅在 `ponycli` 或 `GovernedPolicyEvaluator` 增加 `if is_cli` 补丁式拦截**。
   - **落选原因**：属于“全量预装 + 事后减法”，`Ask`/`PlanMode` 等无关 Schema 与 Prompt 仍每轮消耗 Token 并诱导模型误调，且每次新增交互组件或 Agent 形态都需多处同步维护黑名单，持续放大 Surface-Policy 漂移。
2. **备选 B：在 `read_only` 模式下为 `ShellModule` 增加 `Run(git diff*)` 字符串前缀白名单**。
   - **落选原因**：`tools/run.rs` 经 `sh -lc` / `cmd /C` 执行，前缀匹配可被 `&&`/`$(...)`/`>`/`\r\n` 及 `git diff --output` / `-c core.pager=...` 轻易绕过；改用无 shell 直调且清洗参数与环境变量的 `GitReadModule` 才是根治方案。
3. **备选 C：让 `ToolRegistrySnapshot::builtin()` 直接委托 `pony-tools` 的 `AgentAssembler`**。
   - **落选原因**：`ToolRegistrySnapshot` 位于最底层 `pony-protocol`，反向调用 `pony-tools` 会形成 Cargo 循环依赖并触发 `scripts/check-crate-layering.mjs` 阻断；应保持 `pony-protocol` 为纯目录真源，由上层按需投影装配。

## Acceptance criteria

1. **零阻断不变量**：`NonInteractive` 下遍历全工具、越界读、`ToolRule::Ask`、`ExitPlanMode` 与 `BatchExecute` 混合越界读，`turn:suspended` 与 `PendingControlRequest` 持久化次数恒为 0；`Recipe::headless_readonly` 产物中 `Ask`/`PlanMode`/`FsWrite`/`Shell`/`acp_delegate` 物理不存在。
2. **既有契约零破坏**：47 项内建双射（`contract_view_tests.rs`）、TS1–TS3 与 `tool_surface_singularity.rs` Golden Hash、`tests/prompt_tool_consistency.rs`（PT1–PT6）、`context.rs:2829`（4309 字节断言）、`headless_contract.rs`、`p2_a_http_sse_server` / `p2_b_acp_server`、`scripts/check-crate-layering.mjs` 与 `size:check` 全绿。
3. **可无损回滚**：全程不修改 `crates/pony-storage` 表结构与 `PendingControlRequest` / `cli-sessions.json` 落盘格式，任意 Wave 可独立 `git revert`。

## Risks

1. **CI 红线路径触碰**：Wave 1/2/5 触碰 `**/governed_executor*`（及可能的 `**/path_permission*`），Wave 4b 触碰 `scripts/pr-review*`，均会命中 `.github/redline-paths.txt` 阻断 auto-merge，需按规范走人工确认合入。
2. **`trusted-base` 发布窗口错配**：若单 PR 同时修改 `ponycli` 新参数与 `scripts/pr-review.mjs` 调用参数，缓存旧二进制将报 `ExitCode::Usage(2)`；必须严格按 Wave 4a → 缓存刷新 → Wave 4b 分段合入。
3. **热点文件合并冲突与行数红线**：`context.rs`（2995 行）与 `governed_executor.rs` 为高冲突热点，实施时必须遵循“先拆独立模块、存量文件净减行”纪律。
