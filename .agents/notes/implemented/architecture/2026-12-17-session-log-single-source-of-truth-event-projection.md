# Agent Note: 会话日志单轨真源与中断轮次无损恢复架构（对齐 DSH）

Status: implemented
- **日期**：2026-12-17
- **分支**：`refactor/session-log-single-source-of-truth`

## 背景与根因

此前在长轮次多跳工具调用期间发生突然中断（进程崩溃、断电、强制退出）时，恢复会话会丢失当前轮次已完成的全部步骤，退回到上一轮结尾。根因由五层叠加构成：

1. 双轨写入：`session.jsonl` 的 `PersistCommand` 将增量 `FlushEvents` 与轮次结束快照命令混杂；
2. `fold.rs` 忽略 `FlushEvents` 对 `SessionState` 的投影，仅统计 `event_rows`；
3. `rebuild_history_from_turn_events_when_projection_empty*` 仅在 `state.history.is_empty()` 时触发；
4. `HistoryProjectionState::apply` 在未收到 `TurnEnd` 时丢弃 `pending` 缓冲区；
5. `TurnEvent` 缺少完整保真字段（如 `UserMessage.role`、`AssistantMessage.{tool_calls, interrupted, protocol_replay_state}`、`ToolResult.recovery_code`、`HookRecorded`）且落盘过晚。

## Decision

分四阶段落地，每个阶段均经过双路独立对抗审核并全部 `PASS`：

1. **Phase 1 — 完整保真 `TurnEvent` 与有界 write-behind 刷盘**
   - 扩展 `crates/pony-protocol/src/turn_event.rs`：`SerializedToolCall`、`ToolRecoveryCode`、`UserMessage.role`、`AssistantMessage.{tool_calls, interrupted, protocol_replay_state}`、`ToolResult.recovery_code`、`HookRecorded` 及 `requires_checkpoint_flush()`；
   - 新增 `crates/pony-agent-core/src/agent/runtime/step_events.rs`，并在 `event_buffer.rs` 实现 32 事件 / 8 KiB 有界 write-behind + checkpoint 立即刷盘。
2. **Phase 2 — 纯函数虚拟闭合与统一投影派生**
   - 新增 `crates/pony-storage/src/session/repair.rs`（`interrupted_turn_closers_with_seqs`、`with_virtual_closures`、`open_turn_ids_with_seqs`），按 `(step, call_id)` 追踪挂起工具调用、尊重 `HistorySquash.base_seq` 并保留每轮次各自的 `branch_id`；
   - 新增 `crates/pony-storage/src/session/event_projection.rs`（`NativeTranscriptProjectionState`、`derive_session_projections`、`merge_open_turn_projections_from_events`、`apply_folded_event_projections`、`open_turn_session_ids_sql`），支持活动分支血缘过滤、成组 `assistant.tool_calls` + `tool` 幂等去重与 `is_rewound_to_empty_root` 防复活守卫；
   - 接入 `fold.rs`、`fold_targeted.rs`、`sqlite_session.rs`（RO/RW 双路径单条 SQL 预过滤）、`sqlite_targeted.rs`、`sqlite_session_commit.rs`。
3. **Phase 3 — 存量历史合成与 v1 读兼容桥**
   - 新增预留的纯函数迁移 API `crates/pony-storage/src/session/log_migrate_v2.rs`（`needs_history_synthesis`、`synthesize_v2_events_from_history`、`upgrade_legacy_v1_session_state`），遵循唯一权威的 `EVENT_SCHEMA_VERSION`，绝不重写非空旧过程事件流（当前作为已导出且经过往返单测的迁移能力保留，尚未接入启动自动重写路径）；
   - 在 `projection.rs` 透传 `UserMessage.role` 并为 `TurnEnd` 状态更新增加 `turn_id` 匹配守卫；在 `log_migrate_v2` 用 `closed_error_turn` 精确切分同轮次错误续接。
4. **Phase 4 — 残留清理与验证**
   - 统一 `pony_protocol::telemetry::canonical_tool_call_id` 供 `tool_activity_id` 与 `step_events::serialize_tool_calls` 共享，确保 `call_id` 缺失/空白时 `AssistantMessage.tool_calls` 与 `ToolCall`/`ToolResult` 逐项对齐；
   - `with_virtual_closures` 按 `turn_id` 精确回填首个非空 `branch_id`（避免多分支流尾标签污染）；
   - `TurnEvent::HookRecorded` 已作为 additive 协议载体与 `event_projection.rs` 投影分支就绪，当前生产路径仍由 `PersistCommand::AppendHookRecords` 写入（待后续单独切轨）；保留 `interrupted_turn.rs`、`turn_closeout.rs` 及 SQLite `normalized_messages` 索引写路径以满足 `p0_log_first_durability`、`p1_multiprocess_writers` 与现有 UI 契约。

## Alternatives considered

1. **在 `turn_stream` / `turn_sync` 增加更多中途快照补丁**：仅能缓解特定挂起点，无法统一 `fold`、只读装载、定向装载与崩溃恢复的语义，双轨漂移问题持续恶化。
2. **直接删除 `PersistCommand::AppendMessage` 与 `normalized_messages` 写入**：会破坏现有 `p0_log_first_durability`、`p1_multiprocess_writers` 以及存量 grandfather 会话兼容；保留索引作为派生读视图并在投影层统一由 `TurnEvent` 驱动恢复是更稳妥的渐进切换。
3. **新增第二套 `SESSION_EVENT_SCHEMA_V2` 版本号常量**：会与 `pony_protocol::turn_event::EVENT_SCHEMA_VERSION` 冲突并破坏 `crates/pony-storage/src/session/{backend.rs,store.rs,store_sparse.rs}` 中的 `validate_event_schema`；改为保持单一版本号 + `needs_history_synthesis` 判定更简洁一致。

## 验证

- `node scripts/check-file-size.mjs --baseline scripts/file-size-baseline.json`：0 new violation(s)。
- `npm run rust:lint`：clippy 基线棘轮门禁通过（0 new/worsened warnings）。
- `cargo test -p pony-protocol`、`cargo test -p pony-storage --lib` 及 `pony-agent-core` 相关定向测试全绿。
