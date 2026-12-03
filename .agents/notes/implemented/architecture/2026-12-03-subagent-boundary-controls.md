# Agent Note: 子智能体与 Agent Team 运行时边界控制

Status: implemented

## Problem

在 `pony-agent` 的 `subagent` 与 Agent Team（`spawn_teammate` + 共享任务看板）落地后，子智能体与队友运行时仍缺少细粒度权限收窄与资源生命周期守门，存在五类明确风险：

1. **无写域硬拦截**：`SubagentArgs`、`SpawnTeammateArgs` 与 `SubagentRunRequest` 无写域白名单参数，子智能体直接继承父工作区全部写权限；共享任务看板 `TeamTaskItem.write_scopes` 仅作协调元数据，不阻断代码 Agent 改测试或测试 Agent 改代码，也未阻断悬空符号链接或借宿主 `AuthorizedExternal` 外部写授权绕过。
2. **工具面未裁剪且可嵌套派生**：`HostTurnEngine` 默认装配完整工具面，未对模型暴露列表、执行入口、Skill 组合动作与 `workspace_batch` 子调用实施双重守门，也无递归派生深度上限。
3. **超时/取消与预算缺口**：子智能体超时后无回合内 `CancellationToken` 真中止，易留孤儿线程产生幽灵写；缺少单 turn 的 `max_tool_followups` 与 `max_tokens` 预算上限；`run_command` 与 `JobStart` 可绕过文件写域。
4. **子进程凭据泄漏与并行写冲突**：非隔离模式子进程及 `JobStart` 继承宿主敏感环境变量（API Key / PAT / 云凭据）；并行写型子智能体共享主工作区易发生文件踩踏。

## Decision

采用**「默认继承父工作区权限（向后兼容），显式声明即硬性收窄（权限单调递减，fail-closed）」**策略，分三阶段在 `pony-protocol`、`pony-tools`、`pony-agent-core` 全链路落地边界控制：

1. **写域硬拦截与全链路透传**：
   - 将 `allowed_write_scopes: Option<Vec<String>>` 沿 `DispatchContext` → `PrimitiveToolHandlerRequest::from_dispatch_context` → `RouterPrimitiveHandler::execute` → `ToolExecutionContext` 单点透传。
   - 在 `ToolRouter::classify_workspace_path` 写路径新增 `enforce_allowed_write_scopes`：`None` 继承父工作区全写；`Some([])` 严格只读（返回 `write_scope_denied`）；`Some([...])` 仅放行组件级前缀匹配文件与受控 `.tmp`（显式阻断 `.tmp/worktrees` 与 `AuthorizedExternal` 绕过）。`path_permission.rs` 同步用 `symlink_metadata` 拦截悬空符号链接写入；`normalize_write_scopes` 拒绝 `.`、`..` 与盘符前缀。
2. **双重工具面守门与防嵌套派生**：
   - 在 `pony-protocol` 为 `TOOL_SUBAGENT` 与 `TOOL_SPAWN_TEAMMATE` 新增可选参数 `write_scopes`、`allowed_tools`（及 `TOOL_SUBAGENT` 的 `use_worktree`），并同步 `tool_surface_singularity` 冻结哈希与 `TEAM_POLICY_TEMPLATE`。
   - 新增 `ToolSurfacePolicy`（`denied_tools` 优先于 `allowed_tools`，兼容规范名、模型名与大小写），在 `turn_prep.rs` 过滤暴露工具与 Skill，在 `tool_exec.rs` 对普通工具、Skill 组合动作与 `workspace_batch` 子调用执行 fail-closed 拦截（`tool_not_allowed`）。
   - 新增 `ACTIVE_SUBAGENT_DEPTH`（`SUBAGENT_RECURSION_DEPTH_LIMIT = 1`），跨后台 `subagent` 与队友驱动线程透传深度，在 `subagent` / `spawn_teammate` / `workflow` / `HostTurnEngine` 统一兜底返回 `subagent_recursion_denied`；默认禁用 `[subagent, workflow, spawn_teammate, interrupt_agent, acp_delegate]`，写域约束下禁用 `job_start`，严格只读模式下额外自动禁用 `workspace_write_file`、`workspace_edit_file`、`workspace_run_command`。`TeamState` 先于公开成员持久化队友写域与工具白名单（防 TOCTOU）并在 `drive_teammate_turn_in` 跨轮透传。
3. **超时真中止、步数/Token 预算与 Git 越界闭环**：
   - 将 `turn_cancellation` 穿透注入 `AgentRuntime`（覆盖 `turn_sync` 首跳与循环、`turn_stream` 与子进程工具）及 `tools_orchestration::execute_subagent`；`HostTurnEngine` 在超时/取消时主动触发 `turn_cancel.cancel()` 并回收 worker。
   - 新增 `max_tool_followups` 与 `max_tokens` 并在同步/流式路径对称执行；对带 `write_scopes` 的子智能体在回合前后采集 `git status --porcelain=v1 -z -uall` + `HEAD` OID 快照，拦截经 `run_command` 产生的越界修改、删除、`git mv` 跨界重命名与 `git commit` 隐藏（`write_scope_violation`）。
4. **子进程环境变量清洗与可选 Git Worktree 隔离**：
   - 在 `pony-tools/src/process.rs` 新增 `is_sensitive_env_key` 与 `apply_sensitive_env_sanitization`，覆盖 `run_command` 与 `JobStart`，由 `HostTurnEngine` 默认开启 `sanitize_env = true`。
   - 在 `subagent_runtime.rs` 新增带 `Drop` 自动清理兜底的 `GitWorktreeLease`（支持 `use_worktree: true`），无改动自动清理，有改动显式保留并输出路径与变更列表供 Lead 审查合入。

## Alternatives considered

- **方案 A：仅靠 System Prompt 约定角色分工与写域**。落选：模型在长上下文或复杂工具调用中极易越界改写测试/源码，无法提供确定性安全保证。
- **方案 B：默认将所有子智能体强制降级为只读 + 强制 Worktree**。落选：破坏既有依赖子智能体直接写父工作区的调用方与测试契约，且对纯检索/轻量修改场景带来不必要的 worktree I/O 开销。
- **方案 C：显式声明即硬性收窄 + 默认向后兼容 + 可选 Worktree（本决策）**。零破坏兼容既有调用方，同时在显式声明写域/工具白名单或触发嵌套/超时/凭据敏感路径时提供多层 fail-closed 防护。

## Consequences

- **正向**：补齐子智能体与 Agent Team 的文件系统写域、工具面、嵌套深度、超时真中止、步数/Token 预算、凭据清洗与并行 Worktree 隔离七重边界；工具层细粒度错误码（`write_scope_denied`、`tool_not_allowed`、`subagent_recursion_denied`、`write_scope_violation`、`subagent_timeout`、`subagent_cancelled`）可供上层精确观测与策略响应。
- **验证**：已通过 2 路独立对抗审核（安全旁路审计 + 运行时契约审计）并全部修复阻塞与高优问题；`pony-protocol` / `pony-tools` / `pony-agent-core` / `pony-cli` / `pony-tui` 全目标 `cargo check` 0 error 0 warning；`write_scope_tests`（7 passed）、`sensitive_env_sanitization_tests`（2 passed）、`tool_surface_policy_tests`（4 passed）、`reset_fields_clears_every_team_state_field`（1 passed）、`subagent_boundary_controls_test`（9 passed）、`t1_builtin_surface_identity_is_frozen`（1 passed）、`prompt_tool_consistency`（6 passed）、`wave61_team_activation`（16 passed）、`system_prompt_structure`（3 passed）共 49 项定向与冻结契约测试全绿。
