# Agent Note: 队友侧 use_worktree 接线（P2-5 范围 A）

Status: implemented

## Problem

审计计划 P2-5 记「`role_preset` / `use_worktree` / `peer_write_scopes` 当前恒 `None`/`false`」。逐项核实后
该描述**已过期**，三者状态不同：

- `peer_write_scopes`：**无需改动**。`finalize_subagent_ok` 已在共享工作区分支内调
  `peer_write_scopes_for_session` 自动补齐同期队友写域；调用点传 `None` 是**正确**的——显式传值会
  覆盖自动计算结果。
- `use_worktree`（子智能体侧）：**已接线**。`subagent_in_workspace_with_cancellation` 的后台与同步
  两条路径都传真实变量 `use_worktree`，不是硬编码 `false`。
- `use_worktree`（队友侧）：**真实缺口**。`SpawnTeammateArgs` 无该字段，队友驱动路径
  （`drive_teammate_turn_in` 构造 `SubagentRunRequest`）硬编码 `use_worktree: false`。写型队友因此
  永远在共享工作区里并行编译/测试——正是 worktree 隔离本该解决的场景。
- `role_preset`：实现与单测都在，但无任何入口。本次按用户选择**不做**（范围 A）。

接线前发现一个会让改动**直接引入故障**的约束：`GitWorktreeLease::create` 的路径由 `lease_id`
（即 `session_id`）决定（`.tmp/worktrees/<safe_id>`），而**队友的 session_id 跨轮固定**。
`git worktree add` 对已存在路径返回 `fatal: '<path>' already exists`（已实测确认）。若照原样把
`use_worktree` 接到队友侧，队友**第二轮起每轮都失败**。

## Decision

范围 A：只接队友侧 `use_worktree`，并先补齐跨轮复用能力。

1. **租约支持复用**（`subagent_runtime.rs`）：新增
   `GitWorktreeLease::acquire_or_create(workspace_root, lease_id)`。仅当「目标路径是目录」**且**
   `git worktree list --porcelain` 确认它是本仓库登记的 worktree 时复用，否则回落 `create` 并如实
   报错。复用租约自带 `keep = true`（跨轮改动必须留存）。`create` 语义**一字未改**——子智能体每轮
   新 session_id，本就无冲突。

2. **请求显式区分两种语义**：`SubagentRunRequest` 新增 `worktree_reuse: bool`。队友驱动路径传
   `true`，子智能体两条路径传 `false`（保持既有「每轮新建」行为，零行为变化）。

3. **成员级状态**（`orchestration.rs` + `write_scope.rs`）：`SpawnTeammateArgs` 新增
   `use_worktree: Option<bool>`（`#[serde(default)]`，缺省 = 共享工作区）；`TEAM_STATE` 新增
   `teammate_use_worktree` 表与 `set_teammate_use_worktree` / `teammate_use_worktree` 访问器，
   与既有 `write_scopes` / `allowed_tools` 同构（含 spawn 失败的 TOCTOU 回滚）。

4. **驱动路径消费**：`drive_teammate_turn_in` 改传
   `use_worktree: teammate_use_worktree(target)` + `worktree_reuse: true`。

5. **契约面**：`spawn_teammate` schema 新增 `use_worktree`；桌面端 `team_spawn_teammate` 补该参数
   （上一提交刻意没暴露，现在真生效了才补）。

## Alternatives considered

- **只加 `SpawnTeammateArgs.use_worktree` 并直连 `create`**。落选：队友第二轮起全灭（已实测
  `fatal: already exists`）。这是本次最关键的发现——不先解决复用，接线就是引入故障。

- **改 `create` 让它对已存在路径自动复用**。落选：会静默改变子智能体侧的既有语义（每轮新建），
  且子智能体复用旧 worktree 会把上一轮的残留改动带进新一轮。显式 `worktree_reuse` 开关把两种
  语义分开，谁也不猜谁。

- **让队友每轮用新 session_id 规避冲突**。落选：队友跨轮保留上下文正是靠固定 session_id，
  改 id 等于废掉队友的会话延续。

- **复用时不校验 `git worktree list`**（路径存在即复用）。落选：会把任意残留目录当 worktree 复用，
  队友随后在非工作区目录里编译/写文件。fail-closed 校验成本极低。

- **同时接 `role_preset`**。落选：用户明确选范围 A（收益最大、风险最低）。`role_preset` 涉及
  后台队友工具面收紧，是独立的安全语义变更，留作单独一轮。

## Consequences

- **正向**：写型队友可拿到独立 worktree，并行编译/测试互不干扰，改动留在 worktree 内待审查合入。
  跨轮复用同一目录，队友的会话延续与隔离并存。
- **兼容**：缺省 `use_worktree` = `false`（共享工作区），与改动前完全一致；子智能体侧语义零变化
  （`worktree_reuse: false`）。新增字段均 `#[serde(default)]`。
- **验证**：`test -p pony-agent-core --lib worktree` 3 passed，含真机用例
  `worktree_lease_reuses_existing_path_across_turns`（钉住「第二轮复用成功」**并**对照断言
  「`create` 对已存在路径必失败」）与 `worktree_lease_rejects_non_git_workspace`（fail-closed）。
- **已知遗留**：
  - 复用的 worktree 不自动清理——清理责任在成员移除流程，而该 API 尚不存在（审计 P1-5）。
    长期运行会累积 `.tmp/worktrees/<session_id>`，需随 P1-5 一并收口。
  - 队友在 worktree 内的改动如何合回主干，当前无自动化路径（Lead 需人工 review + merge）。
  - `role_preset` 仍无入口（本次范围外）。
