# Agent Note: 后台作业结束（含非 0 退出）即时向主 Agent 投递结算通知

Status: implemented

## Problem

后台作业（`job_start` / `jobs.rs` Owned 与 Promoted 路径）在进程结束或非 0 退出时，此前仅在调用方主动发起 `job_output` / `job_list` 时才通过 `update_status()` 惰性探测 `try_wait()`，没有任何终态推送钩子接入主会话的 orchestration settlement 总线。结果导致：

- 当主 Agent 仍在处理其他工具调用或处于空闲等待态时，若后台作业在 0.2s 内非 0 退出，主 Agent 无法第一时间获知失败与 `exit_code` / `stderr` 摘要，往往被迫等到 `job_output(timeout_ms)` 超时兜底或用户手动催促。

## Decision

1. **`pony-tools/src/jobs.rs` 终态事件与轻量 watcher**：
   - 新增 `JobSettlementEvent`、`JobSettlementHook` 与 `set_job_settlement_hook(...)`，并在 `JobSession` 上增加独立 `stderr_buffer`（4 KiB 环形缓冲）与一次性幂等闸门 `settlement_notified: AtomicBool`。
   - 为带 `owner` 的 Owned 作业启动 15ms tick 的 `spawn_completion_watcher`；为带 `owner` 的 Promoted 作业在 `spawn_cancel_watcher` 中同步推进 `update_status()`；在 `update_status()`（自然退出/非 0 退出/超时）和 `kill_internal()`（手动终止/取消）进入终态时调用 `emit_settlement_if_needed`，保证同一作业终态仅投递一次。
2. **`pony-agent-core` 接入既有 settlement 总线**：
   - 在 `crates/pony-agent-core/src/agent/orchestration/settlement.rs` 扩展 `SettlementActorKind::Job`（展示标签 `"后台作业"`），新增幂等注册函数 `ensure_job_settlement_bridge_installed()`，将 `JobSettlementEvent` 映射为 `SubagentSettlementNotice`（`subagent_id = "job:<id>"`，失败时 `error` 携带 `exit_code=<n>: <stderr_preview>`，取消时 `stop_reason = "cancelled"`）并调用 `record_subagent_settlement(...)` 写入父会话唤醒队列、Lead 收件箱并触发团队活动边沿。
   - 复用既有运行中 `turn_steer` 尾部拼装与空闲态自动唤醒机制，无需新增第二套通知通道。
   - 在 `crates/pony-agent-core/src/agent/mod.rs` 的 `job_start_scoped` 中调用 `ensure_job_settlement_bridge_installed()`。

## Alternatives considered

- **仅在 `job_output(wait=true)` 内部缩短轮询间隔**：无法覆盖主 Agent 未调用 `job_output`（例如并行干其他事或空闲等结果）的场景，非 0 退出仍会被延迟发现，因此未采用。
- **为后台作业新建独立 TUI/Agent 唤醒通道**：会与子智能体/队友共用的 `subagent_settlements` + `turn_steer` + `settlement_notices_need_lead_wakeup` 出现双轨分叉，增加状态一致性风险，因此选择直接复用既有 settlement 总线并扩展 `SettlementActorKind::Job`。

## Verification

- `CARGO_INCREMENTAL=0 cargo test -p pony-agent-core --lib -- job_nonzero_exit_notifies_main_agent_immediately_without_waiting_for_timeout --nocapture`：启动 0.2s `exit 1` + `stderr` 输出 `boom-stderr-42`、`timeout_ms = 15_000` 的作业，实测 0.25s 内即向主会话投递唯一结算通知（`stop_reason = "failed"`、`actor_kind = Some(SettlementActorKind::Job)`、`error` 含 `exit_code=1` 与 `boom-stderr-42`、触发 `settlement_notices_need_lead_wakeup`、二次 drain 为空）。
- `CARGO_INCREMENTAL=0 cargo test -p pony-tools --lib -- jobs`：6/6 通过（含 `promoted_job_cancel_token_terminates_process_group` 与条目回收回归）。
- `CARGO_INCREMENTAL=0 cargo test -p pony-agent-core --lib -- orchestration::tests::adversarial_lifecycle_regression_tests`：5/5 通过。
