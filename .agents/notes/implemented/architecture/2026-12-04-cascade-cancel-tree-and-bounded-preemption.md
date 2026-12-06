# Agent Note: 全链路结构化级联取消树、后台子进程组级联回收与桌面端 1s 有界抢占

Status: implemented

## Context

`B1796122744477`（`[P0-2]`）要求解除桌面端回合执行对不可抢占 `spawn_blocking` 的长期阻塞风险，并确保父任务取消后 1 秒内整棵子代理与后台子进程树干净终止、不留孤儿任务。

在既有代码中：
1. `HostControlPlane::cancel_session_tree` 仅触发 `CancellationTree` 令牌并将 `agent_state_tracker` 标为 `Interrupted`，未联动停止 `ExecutionControlRegistry` 中属于父/子会话的活跃 turn，也未回收 `pony_tools::jobs::JobRegistryHandle` 中归属这些会话的后台作业与子进程组；
2. `subagent_runtime::HostTurnEngine` 在 100ms 轮询循环中检测 `child_token.is_cancelled()` 才翻动 `turn_cancel`，存在最坏 100ms 的取消传递延迟；
3. `src-tauri/src/tauri_adapter.rs::run_stream_task` 收到 `cancel_token.cancelled()` 后仅打印日志并无限等待 `blocking_handle` 退出，一旦阻塞线程卡死会永久占用 `TurnTaskRegistry` 的 3 路并发槽位。

## Decision

1. **后台作业按会话级联回收（`crates/pony-tools/src/jobs.rs`）**：新增 `kill_jobs_for_session(session_id, reason) -> usize`，先持锁收集 `job.owner == Some(session_id)` 的 `Arc<JobSession>`，释放全局注册表锁后再调用 `kill_internal`（POSIX `killpg(pgid, SIGKILL)` / Windows Job Object / `ProcessManager::cancel`），避免持锁等待进程回收引起死锁或阻塞其他会话。
2. **控制面活跃 turn 联动停止（`crates/pony-tools/src/execution_control.rs` + `crates/pony-agent-core/src/agent/control_plane/agent_state_commands.rs`）**：新增 `ExecutionControlRegistry::active_turn_ids_for_session(session_id)`；`HostControlPlane::cancel_session_tree(session_id)` 对根会话与所有被级联取消的后代会话统一执行：`cancel_tree` 级联 → `agent_state_tracker.mark_interrupted` → `execution_control.request_stop` → `jobs::kill_jobs_for_session`。
3. **子代理取消令牌零延迟桥接（`crates/pony-agent-core/src/agent/subagent_runtime.rs`）**：在 `HostTurnEngine::run_turn_with_request` 中通过 `child_token.on_cancel(move || turn_cancel.cancel())` 将级联取消同步桥接到子代理 `CancellationToken`，立即中断在途 HTTP 请求、重试退避与 `ProcessManager::cancel`。
4. **桌面端 1s 有界抢占与后台 sink reaper（`src-tauri/src/tauri_adapter.rs`）**：收到 `cancel_token.cancelled()` 后立即幂等调用 `HostControlPlane::stop_turn`，并启动 `CANCEL_PREEMPTION_GRACE = Duration::from_secs(1)` 定时器；若阻塞线程在 1s 内未退出，立即释放 `TurnTaskRegistry` 并发槽位，并将 `unregister_turn_event_sink` 移交轻量后台 reaper 等待线程退出后清理，保证 `stop_escalation`（C5）在宽限期内仍持有有效 emitter。

## Consequences

- **正向**：父任务或控制面调用 `cancel_session_tree` 后，子代理 `turn_cancel` 同步置位、全部父/子活跃 turn 的 `ExecutionControlRegistry` 令牌置位、全部父/子后台作业及其 POSIX 进程组在 `< 1s` 内干净终止，且无关会话完全隔离；桌面端即使遇到极端卡死的阻塞调用也不会永久锁死并发配额。
- **边界**：`std::thread` / `tokio::task::spawn_blocking` 在操作系统层无法安全强杀单个线程；在 1s 有界抢占后，后台线程仍由 `turn_cancel` + HTTP 取消作用域 + `ProcessManager::cancel` 协作收口并由后台 reaper 延迟回收 sink。

## Alternatives considered

1. **将整条 `AgentRuntime::run_turn` 全量重写为 `async fn`（替代 `spawn_blocking`）**：改动面跨越 40+ 个同步 trait（`ToolProvider`、`SessionStore`、`Provider`、thread-local HTTP/retry 作用域），风险极高且不在单波次可控范围内。采用“取消链路全同步/协作中断 + 1s 有界抢占释放并发槽位 + 后台 reaper”在零回归风险下达成同样可观测目标。
2. **1s 超时时直接一并注销 `turn_event_sink`**：会提前移除 `stop_escalation` 的 C5 监督者 emitter（宽限期 2000ms），导致 `turn:cancelled` 终态事件丢失。分离 `TurnTaskRegistry` 槽位释放与 `unregister_turn_event_sink`（移交后台 reaper）彻底规避该竞态。

## Reintroduction conditions

若未来将 `AgentRuntime::run_turn` 与全部 `ToolProvider` / `SessionStore` 底层全面改造为原生 `async fn`，可移除 `tauri_adapter.rs` 中的 `spawn_blocking` 与后台 reaper 适配层，直接以 `tokio::select!` 取消 Future；`cancel_session_tree` 对 `execution_control` 与 `jobs::kill_jobs_for_session` 的级联回收语义仍应保留。

## Verification

- `cargo test -p pony-tools --lib kill_jobs_for_session`（1/1 PASS，实测进程组回收耗时 ~20ms）
- `cargo test -p pony-tools --lib active_turn_ids_for_session`（1/1 PASS）
- `cargo test -p pony-agent-core --lib cancel_tree`（3/3 PASS）
- `cargo test -p pony-agent-core --test p0_infra_foundation`（8/8 PASS，含 `p0_2_cancel_session_tree_cascades_execution_control_and_background_jobs_under_1s`）
- `cargo check -p pony-tui --all-targets`、`size:check`、`adr:check`、`rust:lint`、`backlog lint/doctor/verify-archive` 全绿。
