# Agent Note: 为 GovernedToolExecutor 补齐编排桥与队友 git 身份显式 DI 注入

Status: implemented

## Problem

在真实 TUI 会话 `pa_01a25427-36d2-7eb3-87ef-758308cfaf5d` 中，主智能体已按系统提示词发起 `subagent`、`list_agents`、`team_task_create` 与 `acp_delegate`，但全部在 0ms 内被工具层拦截并返回 `capability_unavailable`（「工具所属的子代理/团队运行时尚未接线」）。

根因在于提交 `230e49ed`（见 [2026-12-05-protocol-remove-oncelock-service-locators-and-di.md](../architecture/2026-12-05-protocol-remove-oncelock-service-locators-and-di.md)）移除了全局 `ORCHESTRATION_BRIDGE` 与 `host_hooks` 后，只在 `crates/pony-agent-core/src/agent/tools/mod.rs` 的 `ToolRouter` 包装器中补齐了显式 DI 注入，却遗漏了宿主生产路径实际使用的默认执行器：

1. `AgentRuntimeBuilder::build()`（`crates/pony-agent-core/src/agent/runtime/builder.rs`）构造默认工具执行器时调用 `crate::agent::governed_executor::build_governed_executor_with_session_policies(...)`，该模块原先直接 `pub use pony_tools::governed_executor`。
2. `crates/pony-tools/src/governed_executor.rs` 内部创建的 `pony_tools::tools::ToolRouter` 未注入 `orchestration_bridge` 与 `git_identity_provider`（均为 `None`）。
3. 这导致 TUI / Desktop / CLI 默认执行器下 11 个编排/委派工具（`subagent`、`workflow`、`spawn_teammate`、`list_agents`、`send_message`、`interrupt_agent`、`drain_inbox`、`team_task_create`、`team_task_update`、`team_task_list`、`acp_delegate`）全部退化为未接线错误，同时队友在 `Run` / `JobStart` 子进程中也丢失角色 git 身份环境变量。

## Decision

保持 L3 `pony-tools` 不反向依赖 L4 `pony-agent-core` 的单向分层边界，通过显式构造函数钩子 + 核心门面默认回填彻底封堵该路径：

1. **L3 `pony-tools` 暴露显式钩子注入契约**：
   - `crates/pony-tools/src/tools/mod.rs` 公开 `GitIdentityProviderFn` 与 `ToolRouter::with_git_identity_provider_arc`。
   - `crates/pony-tools/src/governed_executor.rs` 新增 `GovernedRouterHooks`（含手动 `Debug` 实现）与 `build_governed_executor_with_hooks`，将钩子注入内部 `ToolRouter`；原 `build_governed_executor_with_session_policies` 委托调用它并传入默认空钩子。
2. **L4 `pony-agent-core` 用门面模块统一装配默认钩子且不穿透裸构造器**：
   - `crates/pony-agent-core/src/agent/mod.rs` 移除 `pub use pony_tools::governed_executor;`，替换为 `pub mod governed_executor`。
   - 仅显式重导出公开类型（`GovernedPolicyEvaluator`、`GovernedRouterHooks`、`LegacyCompatiblePolicyEvaluator`、`SessionPolicyRegistry`、`SessionRolePreset`、`SessionToolPolicy`），避免通配重导出漏出未接线的底层函数。
   - 覆盖暴露 `build_governed_executor`、`build_governed_executor_with_sandbox_backend`、`build_governed_executor_full`、`build_governed_executor_with_session_policies` 与 `build_governed_executor_with_hooks`；在 `build_governed_executor_with_hooks` 中对 `None` 的 `orchestration_bridge` / `git_identity_provider` 槽位自动回填 `CoreOrchestrationBridge` 与 `git_identity_env_for_session`。
3. **以 `AgentRuntime::governed_dispatcher()` 端到端测试锁死生产路径**：
   - `crates/pony-agent-core/tests/runtime_suite/wave61_team_activation.rs` 与 `teammate_git_identity_test.rs` 直接通过 `AgentRuntimeBuilder::build()` 持有的 `runtime.governed_dispatcher()` 派发 `subagent`、`list_agents`、`team_task_create`、`acp_delegate` 及队友 `workspace_run_command`，并校验门面 `build_governed_executor_with_hooks` 的默认回填语义。

## Alternatives considered

- **在 `pony-tools` 重新引入全局 `OnceLock` 服务定位器（如恢复 `ORCHESTRATION_BRIDGE`）**：落选——会推翻 `2026-12-05` 净化全局状态的决定，重新带来测试顺序耦合与多控制面串话风险。
- **允许 `pony-tools` 直接依赖 `pony-agent-core` 获取 `CoreOrchestrationBridge`**：落选——违背单向分层架构（L3 不能依赖 L4）且会被 `layering:check` 门禁拦截。
- **在 `agent::governed_executor` 继续 `pub use pony_tools::governed_executor::*;` 且不覆盖 `build_governed_executor_with_hooks`**：落选——外部 crate 经门面调到 `build_governed_executor_with_hooks` 时会直接穿透到底层且无法构造 `pub(crate)` 的 `CoreOrchestrationBridge`，再次静默丢失桥接。

## Consequences

- TUI / Desktop / CLI 经 `AgentRuntimeBuilder::build()` 与 `agent::governed_executor::*` 构造的默认执行器自动具备完整编排能力与队友 git 身份注入。
- 约束：`pony-agent-core` 及其下游（`pony-tui`、`pony-cli`、`src-tauri`）构造默认生产执行器时必须经由 `pony_agent_core::agent::governed_executor`，不得绕过门面直调 `pony_tools::governed_executor::build_governed_executor*`（后者仅保留给无编排上下文的 `pony-tools` 自身单测）。
- 验证：`bash scripts/cargo-lane.sh test -p pony-tools governed_executor`、`bash scripts/cargo-lane.sh test -p pony-agent-core --test runtime_suite wave61_team_activation`、`teammate_git_identity_test`、`orchestration_acceptance_test`、`wave25_capability_honesty_test`、`npm run cargo:check:shared`、`npm run cargo:check:release`、`npm run rust:lint`、`npm run rust:lint:tools`、`npm run adr:check`、`npm run backlog:gate`。
