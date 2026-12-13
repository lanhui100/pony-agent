# Agent Note: Ctrl+T Agents 面板全状态（running/error/done）打开会话详情

Status: implemented

## Problem

在 TUI `Ctrl+T` 底部任务抽屉的 `Agents` 页签中，用户点击单个 agent 时存在两类阻断：

1. **仅已落盘会话可进入，running / error 子智能体无法跳转**：`enter_subagent_session` 与 `enter_teammate_session`（`crates/pony-tui/src/tui/runtime_bridge/session_ops.rs`）此前只查 `sub_session_candidates_from_runtime`，而该函数用 `session_is_loadable` 过滤掉了尚未写入 `SessionStore` 的子会话。当子智能体处于 `Running`（首轮尚未落盘）或 `Failed`（首轮前即报错终止）时，点击直接提示「无法进入」并留在抽屉，导致只有部分完成态可查看。
2. **后台 500ms 刷新竞态吞掉鼠标点击**：`event_loop/mod.rs` 在 `rx.recv_timeout` 之前调用 `status_bar::sync_task_glance` 时，只要刷新返回 `true`（子智能体运行期间计时持续更新），就会提前清空 `last_drawer_hit_map = None`，导致落在同一事件周期内的左键点击被 `handle_drawer_mouse_down` 静默忽略。

## Decision

1. **全状态进入子会话详情（`session_ops.rs`）**：
   - `enter_subagent_session` 与 `enter_teammate_session` 进入前先调用 `control_plane.hydrate_session(session_id)`，确保稀疏存储下已落盘会话可被加载；
   - 若目标会话尚未落盘，只要在当前 `state.subagent_runs` / 运行时子代理表或 `state.agent_roster_state` 中存在记录，仍沿用与主会话一致的子会话切换路径（`enter_sub_session_at`：切 `session_id`、保留 `return_session_id`、写入 `sub_session`、关闭抽屉），并在 `state.messages` 为空时补充结构化状态/错误摘要（覆盖 `Running` / `WaitingApproval` / `Failed` / `Completed` 全状态）；
   - 流式期主会话防串流守卫（`sub_session_switch_blocked`）与历史快照只读契约保持不变；真正既不在存储也不在运行表中的未知 `session_id` 仍返回 `false` 并给出可读提示。
2. **移除 `sync_task_glance` 对 `last_drawer_hit_map` 的提前清空（`event_loop/mod.rs`）**：
   - 保持上一帧渲染产出的命中表有效直到下一帧重绘覆盖，`handle_drawer_mouse_down` 已有 `hit_map.tab == center.tab` 与 `pick_idx < selectable_count` 边界校验，消除 500ms 轮询吞点击竞态。

## Alternatives considered

- **为 running/error 态单独弹出只读弹窗（Overlay）**：与主会话和已完成子会话的交互割裂，用户仍需记两套返回手势；且前期 ADR 已明确子会话统一走切换会话作用域。故采用统一子会话视图 + 未落盘状态摘要兜底。
- **在 `session_is_loadable` 中强制放行所有 `session_id`**：会让 `Ctrl+←/→` 循环切入完全不存在的孤儿会话；因此保留 `session_is_loadable` 口径，只在显式点击/回车 `enter_subagent_session` / `enter_teammate_session` 时针对运行表内已有条目做兜底进入。

## Verification

- `bash /home/spark/pony-agent/scripts/cargo-lane.sh test -p pony-tui --lib`：验证 `Running` / `Failed(error)` / `Completed(done)` 全状态进入子会话详情、流式期守卫及未知目标兜底全绿。
- `npm run adr:check`：通过。
