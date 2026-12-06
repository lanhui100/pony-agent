# Agent Note: 持久化心跳租约重启恢复与子代理 WaitingApproval 收口（B1796122744543）

Status: implemented

## Problem

基础设施蓝图 P0-3（`B1796122744543`）的 7 态快照类型 `AgentRuntimeStateSnapshot` 与内存追踪器 `AgentStateTracker` 已在前序批次落地，但生产路径仍存在两处关键缺口：

1. **进程崩溃/重启后租约丢失**：`AgentStateTracker` 仅存内存 `HashMap`，进程异常退出后重启时原 `Working` 会话会退化为 `Idle`，无法自动转为 `Interrupted` 供用户恢复。
2. **子代理 `WaitingApproval` 缺失与长跑假过期**：`subagent_runtime.rs` 的 `finalize_subagent_ok` 将 `SUSPENDED_TURN_PHASE` 误判为 `Completed`（落回 `Idle`），且 `run_turn_with_request` 轮询期间未续期心跳，超过 30 秒默认租约会出现假过期。

## Decision

1. **原子持久化租约文件与启动自动恢复（`crates/pony-agent-core/src/agent/agent_state_tracker.rs`）**：
   - 新增 `AgentStateTracker::with_persistence(default_lease_ttl_ms, path, now_ms)`，在每次状态跃迁、心跳续期与租约回收时以 `tmp + rename` 原子写入 `PersistedLeaseState { owner_pid, entries }`。
   - 进程启动装载时，凡属前序进程（`owner_pid != current_pid`）的 `Working` 租约一律立即恢复为 `AgentRuntimeStateKind::Interrupted`（`blocking_reason = "process_restarted"`）；同进程已过期的 `Working` / `Cooldown` 按 `effective_at(now_ms)` 自动收口并写回磁盘。
   - `HostControlPlaneBuilder` 新增 `.lease_store_path(path)` 与 `.with_default_lease_persistence()`（按单源 `default_sqlite_path().with_file_name("agent-leases.json")` 落盘，尊崇 `PONY_AGENT_DATA_DIR`），并在桌面端（`src-tauri/src/lib.rs`）与 TUI（`crates/pony-tui/src/tui/runtime_bridge/bootstrap.rs`）生产入口显式启用；测试路径默认保持纯内存隔离。
2. **子代理 `WaitingApproval` 表达与 5 秒心跳续期（`crates/pony-agent-core/src/agent/subagent_runtime.rs`）**：
   - `SubagentTrackingOutcome` 新增 `WaitingApproval(&str)`，`finalize_subagent_ok` 识别 `SUSPENDED_TURN_PHASE` 后调用 `tracker.mark_waiting_approval(...)`，使 `get_agent_state(subagent_session_id)` 准确呈现等待审批态。
   - `run_turn_with_request` 轮询回路每 5 秒向 `AgentStateTracker` 发送一次心跳续期，防止长耗时子代理误触发 30 秒租约过期。

## Alternatives considered

- **将心跳租约写入 SQLite `sessions.db`**：每次 5 秒心跳都要争用 SQLite 单写锁，与主会话消息/trace 落盘形成写锁竞争；独立小型 JSON 文件（`agent-leases.json`）原子写回开销极低且零锁竞争，更适合高频心跳。
- **仅依赖 `GraphRunStore` 回查 `Running → Interrupted`**：非图运行路径（普通流式对话、同步子代理回合）不经 `GraphRunStore`，仅靠 `GraphRunStore` 会漏掉普通会话与子代理崩溃恢复。

## Consequences

- 桌面端与 TUI 重启后，前序崩溃遗留的活跃会话不再误显示为 `Idle`，而是统一由 `get_agent_state(session_id)` 报告 `Interrupted` 并开放恢复操作。
- 子代理进入 Ask 审批挂起时，状态追踪器准确呈现 `WaitingApproval`，且长耗时子代理在正常执行期间维持心跳活跃。
