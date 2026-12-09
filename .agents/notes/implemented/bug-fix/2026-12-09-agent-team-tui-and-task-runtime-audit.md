# Agent Note: Agent Team 端到端审计发现的 TUI 显示交互与任务编排边界修复

Status: implemented

## Problem

在 120×36 真实终端环境下运行 3 队友（`architect` / `coder` / `reviewer`）Agent Team 端到端协作并审计 `pony-tui` 与 `pony-agent-core` 后，发现 4 处用户可见与运行时边界缺陷：

1. **已完成/已解锁任务仍误显 `⛔` 阻塞标记**：TUI 抽屉 Tasks 页签（`crates/pony-tui/src/tui/render/panels.rs`）与 TaskBoard 面板（`crates/pony-tui/src/tui/render/overlays.rs`）仅判断 `!task.blocked_by.is_empty()`，导致依赖已全部完成甚至任务自身已 `completed` 后仍展示 `⛔`。
2. **流式期间切换子会话被静默吞掉且抽屉提示失步**：`crates/pony-tui/src/tui/event_loop/session_switch.rs` 在 `turn_in_flight` 拦截子会话切换时未给用户提示；同时 `queue_notice` 与 `status_notice` 双通道 TTL 混用，且 `AppState.turn_in_flight` 与抽屉底栏提示未在流式起止与会话重置时保持同步。
3. **底栏中槽硬编码 34 列且窄边界存在溢出**：`crates/pony-tui/src/tui/status_bar.rs` 将 `middle_segment` 预算写死为 34 列，在 120 列宽屏下仍将队友子会话切换提示与流式排队提示截断；同时让位循环漏算右槽间隔 `right_gap`（1 列）且未在极窄宽度下压缩模型名。
4. **任务编排运行时允许软删除/跨宿主依赖与空白认领人**：`crates/pony-agent-core/src/agent/orchestration/tasks.rs` 的 `validate_dependencies` 仅检查 `map.contains_key(dep)`（依赖已删除任务会造出永久不可认领的僵尸任务），`team_task_create` 与 `SetDependencies` 未校验依赖的同宿主会话归属，且 `apply_task_claim` 未归一化并拒绝空白 `requested_owner`。

## Decision

1. **TUI 未决阻塞单一谓词**：Tasks 抽屉与 TaskBoard 统一只对非 `completed` 且存在未完成依赖的任务展示 `⛔`（`unresolved_blockers` / `has_unresolved_blockers`），并在 `w3b_sub_session_tests.rs` 补双面回归单测。
2. **流式拦截单通道提示与生命周期收口**：流式/在途期间统一写入 `queue_notice`（并清空对向通道防止双 TTL 复活），在 `finish_streaming_turn` / `apply_stop_terminal` / `apply_goal_rounds_stopped` / `TurnSuspended` / `GoalAutoStartAborted` 与事件循环 `turn_in_flight` 降落沿精准清理 `SUB_SESSION_SWITCH_BLOCKED_NOTICE`，并在绘帧前与会话重置时同步 `AppState.turn_in_flight` 与抽屉提示。
3. **动态中槽预算与精确宽度防溢出**：提取 `MIDDLE_MIN_BUDGET = 34`，宽屏下按剩余列宽 `width.saturating_sub(middle_overhead).max(MIDDLE_MIN_BUDGET)` 分配中槽；让位循环纳入 `right_gap` 保持与渲染拼接口径一致，并在 `width` 极窄时按 `content` 截断模型名，确保任意 `width >= 1` 恒有 `str_width(&out) <= width` 且先让位权限徽章。
4. **任务依赖与认领运行时加固**：
   - `validate_dependencies` 改用 `map.get(dep).is_none_or(|task| task.status == "deleted")`，统一按 `dependency \`{dep}\` does not exist` 拒绝已删除依赖。
   - 新增 `ensure_dependencies_in_caller_host` 与 `team_task_create_as_for_host`，在取 `tasks` 锁前先取并释放 `team_task_host_sessions` 锁完成同宿主依赖校验（fail-closed，与缺失/已删除依赖同报错文本，防存在性泄露），并在 `execute_team_task_create` 与 `team_task_update_inner(SetDependencies)` 接入。
   - `apply_task_claim` 对 `requested_owner` 执行 `trim()` 并拒绝空白值（`claim owner must not be empty`）。

## Alternatives considered

- **在 TUI 侧对已完成任务硬删 `blocked_by` 字段**：会破坏任务依赖溯源信息（且需要改写后端状态）；在渲染层按未完成依赖过滤即可零侵入且与核心 `task_ready` 语义同源。
- **流式切换拦截复用普通 `status_notice` 而不区分通道**：流式进行中 `middle_segment` 优先消费 `queue_indicator_line`（依赖 `queue_notice`），写入 `status_notice` 会被遮挡或在 4s/5s 双 TTL 边界复活旧提示；单通道互斥路由更确定。
- **直接将 `middle_segment` 硬编码值从 34 调大为固定值（如 64）**：在 80 列终端下会挤占左右槽并迫使更早丢弃中槽；按左右槽实际宽度动态计算预算才能兼顾宽屏完整性与窄屏降级顺序。
- **将 `team_task_create_as` 直接改为强制要求 `caller_host`**：会破坏既有库层/测试调用方签名；新增 `team_task_create_as_for_host` 并在模型工具入口 `execute_team_task_create` 强制走该入口，与 `team_task_update_as` / `team_task_update_as_for_host` 保持对称。

## Consequences

- Agent Team 在 TUI 中的任务进度、子会话切换反馈、流式排队提示与各终端宽度下的状态栏渲染均更清晰且无边界溢出。
- 编排运行时彻底杜绝「依赖已删除任务造成僵尸任务」、「跨宿主依赖探测存在性」及「空白认领人污染 owner」三类边界缺陷，同时维持严格的锁序（无嵌套锁）与公开 API 向后兼容。
