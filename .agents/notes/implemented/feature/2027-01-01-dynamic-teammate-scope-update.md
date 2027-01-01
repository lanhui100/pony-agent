# Agent Note: Lead 动态更新已派生队友的写域与工具白名单（`update_teammate_scope`）及 Backlog `annotate --write-scopes`

Status: implemented

## Problem

在多智能体 Team 协作中，Lead 通过 `spawn_teammate` 派生队友时即在 `TeamRegistry` 中登记该队友的 `write_scopes`（写域白名单）与 `allowed_tools`（工具白名单），并由 `enforce_allowed_write_scopes` 在工具执行层硬拦截越界写入（参见 `ADR 2026-12-03-subagent-boundary-controls`）。

然而，随着长会话协作推进，Lead 经常需要在**保留同一队友上下文与 `session_id`** 的前提下调整分工——例如：
1. 队友完成模块 A 后交接接手模块 B，需要切换或扩展 `write_scopes`；
2. 队友从实现阶段切入只读审查阶段，需要将 `write_scopes` 收紧为严格只读（`Some([])`）；
3. 规划阶段发现 `backlog` 条目已有批注或遗漏 `write_scopes`，需要通过 CLI 覆写或清空。

此前 `write_scopes` / `allowed_tools` 只能在 `spawn_teammate` 时静态指定，且 `list_agents()` 也不回显队友当前生效的 `write_scopes`，迫使 Lead 要么 `interrupt_agent` 重派新队友（丢失全部上下文并增加 token 成本），要么一开始就放宽写域（破坏最小权限原则）。

## Decision

1. **新增 Lead 专用模型可见工具 `update_teammate_scope`（`TOOL_UPDATE_TEAMMATE_SCOPE`）**
   - 在 `crates/pony-protocol/src/tool_contract/{tool_ids,names,schema}.rs` 完成注册，并在 `FullTeamOrchestrationModule`（12 项内建 primitive）中挂载；同时将其加入 `DEFAULT_SUBAGENT_DENIED_TOOLS`，且不挂载到 `TeammateCollaborationModule`，从工具面与执行层双保险确保仅 Team Lead 可见与可调用。
   - **鉴权与宿主隔离**：`update_teammate_scope_as_for_host` 复用 `TeamCaller::require_resolved()` + Lead 身份硬校验；拒绝修改 `lead` 自身或不存在的队友；跨会话归属门在调用方或目标任一方绑定宿主会话时执行 fail-closed 校验（仅双方均无宿主登记的单会话/单测场景豁免）。
   - **契约与 fail-fast 无半更新**：`UpdateTeammateScopeArgs` 启用 `#[serde(deny_unknown_fields)]`，拒绝 `write_scopes` 与 `allowed_tools` 同时省略的空补丁；在写入 `TeamRegistry` 前先对 `write_scopes` 调用 `tasks::normalize_write_scopes` 全量校验，任一模式非法立即返回错误，确保 `write_scopes` 与 `allowed_tools` 均保持原值不被半更新污染。
   - **显式区分两字段空数组 `[]` 语义**：
     - `write_scopes: None`（省略）保持原值；`write_scopes: Some([])` 写入空列表，与 `enforce_allowed_write_scopes` 既有的 `Some([]) => 严格只读（禁止任何文件写）` 语义完全对齐；
     - `allowed_tools: None`（省略）保持原值；`allowed_tools: Some([])`（或全空白经 `normalize_optional_allowed_tools` 过滤后为空）在 `update_teammate_scope_as_for_host` 中显式映射为 `set_teammate_allowed_tools(&target, None)`（删除注册表白名单条目），使下一轮驱动下发 `allowed_tools = None` 以恢复队友默认可用工具集（避免透传为 `governed_executor` 中 `SessionToolPolicy.allowed_tools = Some([])` 的全禁语义），并在工具 `schema.rs` 描述中显式说明以防 Lead 误判。
   - **即时生效与可观测性**：更新直接落入 `active_team_registry()`（`crates/pony-agent-core/src/agent/orchestration/write_scope.rs`），下一次 `run_drive_turn` 重构回合请求时自动读取最新写域与工具白名单，沿用原 `session_id` 不重建会话；`list_agents()` 在 `TeammateMember.write_scopes` 中回显读时快照（同步镜像至 `src/types/team.ts`），并在变更时记录 `tracing::info!` 审计日志。

2. **配套补齐 `backlog annotate --write-scopes` CLI 契约**
   - `scripts/backlog.mjs` 支持 `backlog annotate <id> --write-scopes <p1,p2>` 覆写及 `--write-scopes ""` 清空；对 `done` 态任务拒绝修改，并校验 `Array.isArray` 与 `validateWriteScopes`，同步更新 `backlog/README.md` 与 `tests/backlog-cli.spec.ts`。

## Alternatives considered

- **不新增工具，要求 Lead 先 `interrupt_agent` 再重新 `spawn_teammate`**：实现零改动，但会丢弃队友已积累的会话上下文与 KV-cache，导致长任务交接成本过高，且诱使 Lead 在初始 spawn 时授予过宽写域，违背最小权限原则。
- **重建队友 `session_id` 来应用新写域**：虽然隔离了旧会话历史，但同样破坏上下文连续性；当前 `run_drive_turn` 本就在每轮驱动边界按注册表重新构建 `SubagentRunRequest`，因此直接更新注册表即可在下一轮自然生效且不破坏进行中的单轮不变式。
- **允许队友自举调用 `update_teammate_scope` 申请扩权**：直接打破安全边界（队友可自行突破 Lead 划定的 `write_scopes`），必须严格禁止，保持 Lead 单点授权。
- **把 `allowed_tools: []` 透传为 `SessionToolPolicy.allowed_tools = Some([])`（禁止全部工具）**：会导致队友连 `Read`/`send_message` 都无法调用而彻底瘫痪，且本工具将没有任何途径将队友白名单清回 `None`；因此在 `update_teammate_scope_as_for_host` 中显式将空数组映射为删除白名单条目（`None`），并在 schema 描述中明示两个空数组的真实语义差异，兼顾安全与可用性。

## Consequences

- **收益**：Lead 可在长会话中按阶段动态收缩或切换队友写域，兼顾上下文复用与最小权限隔离；`list_agents()` 提供实时写域可见性；变更通过结构化日志可审计。
- **门禁与测试**：内建工具总数由 47 项增至 48 项（模型可见面由 40 项增至 41 项），已同步更新 `pony-provider` 与 `pony-agent-core` 的工具面冻结黄金清单，并新增 `teammate_scope_update_test` 验收测试（使用独立 `TeamRegistry` 隔离避免触及单进程 16 人上限）。
- **模块拆分**：`update_teammate_scope` 实现收口于 `crates/pony-agent-core/src/agent/orchestration/write_scope.rs` 并由 `orchestration.rs` 重导出，保证 `orchestration.rs` 满足仓库 `size:check` 行数门禁。
