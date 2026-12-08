# Agent Note: 修复 Agent Team 并发写域误判、信箱防重熔断与子智能体流式超时

Status: implemented

## Problem

在对 TUI 会话 `pa_01a2553f-0026-74c3-8a4f-f70eb5f8a877` 的实证审计中，Agent Team 与子智能体协作暴露出 3 项直接破坏正确性的 P0 缺陷：

1. **共享工作区并发写域误杀与已执行消息重放**：
   - `crates/pony-agent-core/src/agent/orchestration.rs` 驱动队友时硬编码 `use_worktree: false`，所有队友共用同一工作区；而 `crates/pony-agent-core/src/agent/subagent_runtime.rs` 的 `finalize_subagent_ok` 调用 `detect_git_write_scope_violations` 对比回合前后全仓 `git status` 快照差集。当正交写域的两名队友（`test-agent` 与 `executor`）并发改写各自合法文件时，后结算一方的变更会稳定触发另一方的 `write_scope_violation` 误杀。
   - 同时 `drive_teammate_turn_in` 对引擎返回的任意 `Err` 无差别执行 `requeue_messages`，导致已完成工具执行的回合在后置校验失败后把旧指令重新塞回队首与新指令混合重放。
2. **团队消费/等待工具被同签名熔断器误杀**：
   - `crates/pony-agent-core/src/agent/runtime/limits.rs` 将同一 turn 内同签名调用上限设为 `2`，且 `crates/pony-agent-core/src/agent/runtime/stream_support.rs` 的 `tool_execution_changed_world` 仅在 `ToolKind::Write` 成功时清空其他签名计数。Lead 在多轮编排中不调用文件写工具，而是反复执行 `send_message -> list_agents -> drain_inbox(target="lead")`，第 3 次 `drain_inbox` 必然触发 `build_duplicate_tool_call_error` 并强制收敛中断本轮。
3. **子智能体与队友走同步非流式请求触发 45s 硬超时且丢失工具事件轨迹**：
   - `subagent_runtime.rs` 的 `run_subagent_worker_turn` 调用同步 `runtime.run_turn`，走非流式 provider 路径（`decision` / `followup_sync_batch`），受 `crates/pony-provider/src/config.rs` 的 `UPSTREAM_REQUEST_TIMEOUT_MS_DEFAULT = 45_000` 单请求总耗时硬超时限制，长推理回合反复触发 45s 超时重试直至被 600s 取消；且同步路径不发射 `turn:tool` 事件，`turn_events` 表中队友/子智能体工具记录为 0。

相关既有决策：
- [`.agents/notes/implemented/architecture/2026-12-03-subagent-boundary-controls.md`](../architecture/2026-12-03-subagent-boundary-controls.md)（引入写域硬拦截、Git 快照检查与可选 worktree）
- [`.agents/notes/implemented/bug-fix/2026-12-04-subagent-timeout-and-settlement.md`](2026-12-04-subagent-timeout-and-settlement.md)（子智能体取消令牌、超时结算与异步唤醒）

## Decision

1. **共享工作区写域快照排除并发队友合法写域，并区分不可重放错误**：
   - 在 `crates/pony-agent-core/src/agent/subagent_runtime.rs` 新增 `detect_git_write_scope_violations_excluding_peers`（原 `detect_git_write_scope_violations` 保持向后兼容，传入 `&[]`），并在 `SubagentRunRequest` 增加 `peer_write_scopes`；在非 worktree 模式下，结算时合并静态 `peer_write_scopes` 与 `orchestration::peer_write_scopes_for_session(ctx.session_id, ctx.turn_started_at_ms)`（由 `orchestration/write_scope.rs` 收口）。`execute_spawn_teammate` 走 `spawn_teammate_in_workspace_with_provider_for_host_as` 在启动后台驱动前原子写入 `host_session` 并统一用 `normalize_target` 消除鬼键；`peer_write_scopes_for_session` 采用对称宿主隔离（`teammate_host_session == self_host`，无宿主队友不吸收带宿主队友写域）与本轮活性重叠窗过滤（仅包含仍在驱动/运行或 `last_active_ms >= turn_started_at_ms` 的同宿主队友）。工具级实时 `allowed_write_scopes` 拦截保持严格不放宽；需注意共享工作区下真正并发执行的队友之间通过 `run_command` 跨改彼此白名单路径属于同工作区可见性权衡，严格隔离仍需 `use_worktree: true`。
   - 在 `crates/pony-agent-core/src/agent/orchestration/write_scope.rs` 将 `should_requeue_on_drive_error` 收紧为 fail-closed 白名单：仅对 `subagent_busy`、`subagent_queue_full` 保留 `requeue_messages`，而 `write_scope_violation`、`subagent_recursion_denied`、`prompt_too_large`、`subagent_timeout`、`subagent_cancelled`、`subagent_engine_panicked` 等已执行或确定性失败一律禁止回滚重放。
2. **基于真实进展语义调整同签名防重统计与推进判定**：
   - 在 `crates/pony-agent-core/src/agent/runtime/stream_support.rs` 将成功的团队状态变更工具（`spawn_teammate`、`send_message`、`interrupt_agent`、`team_task_create`、`team_task_update`，且经 `team_mutation_result_changed_world` 排除 `ok: false`、去重命中与无状态变化的 `interrupt_agent`）纳入 `tool_execution_changed_world`（不放宽 `Execute` 工具），并在 `SameSignatureTracker` 增加 `clear_signature`。
   - 新增统一记账入口 `record_tool_execution_for_same_signature`（供 `turn_stream.rs` 与 `turn_sync.rs` 对称调用）：`drain_inbox` 返回非空 `messages` 或 `list_agents` 带 `wait_ms` 真实等到了团队边沿进展（`timed_out == false && no_progress.is_none()`）时清除该观测签名计数且推进观察状态，仅在空信箱/无进展/超时盲刷时累计同签名次数。
3. **子智能体与队友统一切换流式执行路径并兼容非流式 JSON 响应**：
   - 在 `crates/pony-provider/src/provider/openai_sse.rs` 为 `collect_openai_sse_message_from_response` 增加 `application/json` / `+json` 响应兜底解析，统一检查 `ProviderStreamGuard` 取消与死线、`error` 上游错误透传（保留 context overflow 与重试分类信号）以及空文本/空 tool_calls 拒绝。注：`supports_true_streaming_decision` 仅覆盖 OpenAI 家族，Anthropic 首跳决策仍走同步路径、tool followup 走流式。
   - 在 `crates/pony-tools/src/execution_control.rs` 为 `ExecutionControlRegistry` 新增 `register_turn_with_cancellation`，并在 `is_stop_requested`、`active_turn_ids_for_session`、`inject_steer` 与预取消初始化路径中一致感知绑定的 `CancellationToken`。
   - 在 `crates/pony-agent-core/src/agent/subagent_runtime.rs` 的 `run_subagent_worker_turn` 改用 `runtime.start_turn_stream_with_control` 配合 fail-closed `SubagentStreamCollectorSink` 收集流式结果，并在超时/父取消路径上通过共享 `ExecutionControlRegistry` 写入 `StopReason::Watchdog` / `StopReason::Parent`；同时补齐 `turn_stream.rs` 首跳与无 tool followup 尾跳的 `token_budget_exceeded` 检查，确保 `max_tokens` 与同步路径严格一致。

## Alternatives considered

- **方案 A：强制所有写入型队友开启独立 Git Worktree**。落选：违反「团队共享同一工作区、编辑立即可见」的现有契约，且引入额外 worktree 创建、合并与冲突解决开销。
- **方案 B：全局放宽 `DEFAULT_MAX_SAME_SIGNATURE_OCCURRENCES_PER_TURN` 或完全豁免 `drain_inbox`/`list_agents`**。落选：模型面对空信箱或无活跃成员时仍可能死循环空刷工具，必须区分「有真实消费/边沿进展」与「空轮询」。
- **方案 C：仅调高 `UPSTREAM_REQUEST_TIMEOUT_MS_DEFAULT` 或保留同步路径并放宽单次超时**。落选：总请求死线仍会误杀长输出模型调用，且无法补齐 `turn_events` 的实时 `tool/call`、`tool/result` 可观测性。

## Consequences

- **正向**：正交写域队友在共享工作区并发工作不再互相触发 `write_scope_violation` 且不重放已执行的指令；Lead 在单轮编排中只要消息与团队有真实推进即可无限轮次协调而不撞防重闸，同时保留空轮询死循环防护；子智能体与队友享受流式长连接容错、毫秒级取消与完整的 `turn:tool` 事件落盘。
- **验证**：以 `subagent_boundary_controls_test`、`wave61_team_activation`、`orchestration::tests`、`subagent_runtime::tests`、`runtime::tests::{core_and_regression,context_and_compaction,cancel_and_recovery}`、`pony-provider` `tests_streaming_wire`、`pony-tools` `execution_control` 与 `npm run adr:check` / `npm run cargo:check:shared` / `npm run rust:lint` 验证通过。
