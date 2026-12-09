# Agent Note: 桌面端团队写面、模型任务动作白名单与写域边界收口

Status: implemented

## Problem

在审查 PR #217（`fix/agent-team-p0-p1-hardening`）的实现与收据时，识别出以下几类安全与契约缺口：

1. **宿主归属 fail-closed 不彻底**：
   - `interrupt_agent_as_for_host` 在 `caller_host=None` 时直接跳过归属校验，`subagent-*` 与 teammate 路径在缺宿主上下文时仍可能放行，且命中后台 subagent 时误走 `teammate_host_sessions`；
   - `tools_orchestration.rs` 的 `execute_list_agents` 与 `execute_team_task_list` 缺 `caller.require_resolved()`，且空/缺失 `session_id` 会退化为全量放行；
   - `execute_team_task_update` 调用无宿主上下文的 `team_task_update_as`、`reassign` 未核对新 owner 的宿主归属，任务重叠告警函数 `task_write_scope_overlap_warnings` 也会把其他会话的任务标题泄露给当前模型。
2. **模型可见 `team_task_update` 动作面与 schema 漂移**：schema 只声明 `claim/complete/release/delete/reopen/reassign` 6 个动作，但执行器仍接受 `edit`/`set_dependencies`，且 `tools_orchestration.rs` 未拒绝超 schema 动作。
3. **写域校验分叉与严格只读 shell 逃逸**：
   - `orchestration.rs` 的 `normalize_write_scopes` 未复用 `pony_tools::write_scope_match::validate_write_scopes`，导致派生阶段放行不支持的通配符并在运行时才失败；`.` / `./` 在两处判据不一致；
   - `write_scopes == Some([])`（严格只读）时，文件写入被拒，但 `Run` / `job_start` 仍可在共享工作区执行（仅事后告警）；
   - `worktree_paths_match` 未做 `canonicalize`，在符号链接（如 `/var` → `/private/var`）或 Windows 长短路径下可能误判。
4. **桌面端写面与前后端契约不自洽**：
   - `src-tauri/src/commands/team.rs` 的 `update_task_for_session` 未做宿主会话归属校验且存在 `claim` 后的所有权劫持风险；
   - `team_spawn_teammate` 调无工作区根/无宿主绑定的 `spawn_teammate`，且仅覆盖无单测；
   - `src/stores/team.ts` 的 `claimTask`/`completeTask` 未透传 `sessionId` 且按 `{ item }` 拆包，而后端返回 `{ task }`。

## Decision

分 4 阶段收口并固化契约：

1. **全链路宿主归属 fail-closed**：
   - `orchestration.rs` 引入 `interrupt_agent_as_for_host`、`ensure_task_in_caller_host`、`team_task_update_as_for_host` 与 `task_write_scope_overlap_warnings_for_session`（`HostEnforcement` / `OverlapScope` 枚举替代布尔参数）；`subagent-*` 校验 `parent_session_id == caller_host`，`reassign` 校验目标成员属于同一宿主会话；
   - `tools_orchestration.rs` 为 `execute_list_agents`、`execute_team_task_list`、`execute_team_task_update` 统一加上 `caller.require_resolved()` 与空宿主拒绝。
2. **模型可见 `team_task_update` 收窄为 6 动作白名单（方案 1A）**：
   - `execute_team_task_update` 与 schema 严格对齐，仅允许 `claim`/`complete`/`release`/`delete`/`reopen`/`reassign`，显式拒绝 `edit` 与 `set_dependencies`（库层 API 保留给内部编排测试）。
3. **写域边界统一与严格只读命令拦截（方案 2A）**：
   - `normalize_write_scopes` 收口到 `pony_tools::write_scope_match::{validate_write_scopes, normalize_write_scope}`，统一拒绝 `.` / `./` 与不支持的通配符；
   - 当 `allowed_write_scopes == Some([])` 时，`ToolRouter::deny_if_strict_readonly_write_scope` 在 `Run`（`run.rs`）与 `job_start`（`misc.rs`）入口直接返回 `write_scope_denied`；共享工作区下非空 `write_scopes` 维持后置 git 告警并在 `schema.rs` 中明示此边界；
   - `worktree_paths_match` 先尝试 `std::fs::canonicalize`，再回退分隔符/verbatim 前缀归一化对比。
4. **桌面端与前端 store 对齐、拆分与门禁回归修复**：
   - `src-tauri/src/commands/team.rs` 让 `update_task_for_session` 走 `team_task_update_as_for_host`（移除事后篡改）、让 `team_spawn_teammate` 注入 `HostControlPlane` 走 `spawn_teammate_for_session`、统一 `team_drain_settlements` 返回结构为 `{"notices": [...], "message": "..."}`，并补齐 3 条行为单测；
   - `src/stores/team.ts` 强制传入并校验非空 `sessionId`，按 `{ task }` 解包，并同步修复 `team-subsession.spec.ts`；
   - 同步更新 `tools_stop_suite` 基线计数与 FNV-1a schema 哈希；拆分 `builtin_tools()`、`run_command()`、`setup_desktop_app()` 与 `orchestration/tasks.rs` 满足 `size:check` 与 `rust:lint` 棘轮；修复 `subagent_boundary_controls_test` 中 SSE 取消测试的非阻塞 `accept()` 防卡死，并补充 `cargo-lane.spec.sh` P34。

## Alternatives considered

- **允许模型继续在 `team_task_update` 触发 `edit` / `set_dependencies` 并扩充 schema**。落选：模型在声明白名单外可隐式改任务标题/描述/依赖会破坏既定工具契约与测试基线，按方案 1A 收紧到声明的 6 动作最小面更稳妥。
- **在共享工作区下禁止所有非空 `write_scopes` 成员执行 `Run`/`job_start`**。落选：共享工作区需要保留只读命令验证（如 `cargo test`、`git diff`）的能力；仅在严格只读 `Some([])` 时硬拒 `Run`/`job_start` 并在 schema 明示 `use_worktree` 才是强隔离边界（方案 2A）。

## Consequences

- **正向**：模型工具面、核心编排、桌面端 Tauri 命令与前端 store 四层对「宿主会话隔离」「任务动作白名单」「严格只读禁 shell」「worktree 路径规范化」实现语义对齐；`size:check`、clippy 棘轮、并发测试与 `cargo-lane` 规格全部绿灯。
- **兼容**：前端 `claimTask` / `completeTask` 与桌面后端命令签名在同批更新中对齐；库层保留 `team_task_update_as` 的全部动作变体，不影响既有库层消费者。
- **验证**：`npm run adr:check`、`npm run size:check`、全量 `rust:lint*`、`cargo-lane` 测试矩阵（core / tools / tui / tauri）及前端 `team-subsession.spec.ts` 验证闭环。
