# 交接说明：会话日志单轨真源与中断轮次无损恢复（PR #311）

> **⚠️ 阅后即焚**：本文是一次性交接快照，**不是事实真源，也不是决策记录**。
> 决策真源见 `.agents/notes/implemented/architecture/2026-12-17-session-log-single-source-of-truth-event-projection.md`。
> 新会话完成审核后，请在合入前直接删除本文件（`git rm docs/handoff/2026-12-17-session-log-single-source-of-truth-event-projection-handoff.md`），不要将其作为长期文档维护。

**写于** 2026-12-17 ／ **分支** `refactor/session-log-single-source-of-truth` ／ **对应 PR** #311

---

## 1. 一句话现状

已完成对齐 DeepSeek Harness（`dsh`）的 4 阶段 Session Log 单轨真源重构，修复多跳工具调用期间突然中断丢失当前轮次已执行步骤的问题；4 个阶段均已通过双路独立对抗审核（全部 `PASS`），已开 PR #311，等待新会话独立复核与 CI 终验。

---

## 2. 本次任务与四阶段改动速览

| 阶段 | 核心提交 | 关键改动与文件 |
|---|---|---|
| Phase 1 | `fe243620`, `8c913139` | 扩展 `TurnEvent` 完整保真字段（`SerializedToolCall`、`ToolRecoveryCode`、`UserMessage.role`、`AssistantMessage.{tool_calls, interrupted, protocol_replay_state}`、`ToolResult.recovery_code`、`HookRecorded`、`requires_checkpoint_flush()`）；新增 `crates/pony-agent-core/src/agent/runtime/step_events.rs`；升级 `event_buffer.rs` 为 32 事件 / 8 KiB 有界 write-behind + checkpoint 立即刷盘与在途尾部交接。 |
| Phase 2 | `a13b9bd0`, `3782bf20`, `5f5cfde4` | 新增 `crates/pony-storage/src/session/repair.rs`（按 `(step, call_id)` 追踪挂起工具调用、尊重 `HistorySquash.base_seq`）与 `crates/pony-storage/src/session/event_projection.rs`（`NativeTranscriptProjectionState`、`derive_session_projections`、`merge_open_turn_projections_from_events`、`apply_folded_event_projections`、`open_turn_session_ids_sql`）；接入 `fold.rs`、`fold_targeted.rs`、`sqlite_session.rs`（RO/RW 双路径单条 SQL 预过滤）、`sqlite_targeted.rs`、`sqlite_session_commit.rs`。 |
| Phase 3 | `f0c32231`, `96e36449`, `71662d4c` | 新增 `crates/pony-storage/src/session/log_migrate_v2.rs`（`needs_history_synthesis`、`synthesize_v2_events_from_history`、`upgrade_legacy_v1_session_state`），沿用唯一权威 `EVENT_SCHEMA_VERSION`，绝不重写非空旧事件流；`projection.rs` 透传 `UserMessage.role` 并为 `TurnEnd` 增加同 `turn_id` 守卫。 |
| Phase 4 | `185412b1`, `4ae91dd9` | 收窄无 `turn_id` 存量/压缩保留窗口去重为尾部连续后缀严格匹配且不跳过 `provider_native_transcript` 合并；`with_virtual_closures` 按 `turn_id` 保留各自首个非空 `branch_id`；补齐合规 ADR。 |

---

## 3. 新会话审核重点与已知边界

1. **崩溃恢复与防复活**：重点抽查 `repair.rs` 与 `event_projection.rs` 中的 `HistorySquash` 边界、`TurnRewound` / `is_rewound_to_empty_root` 防复活、活动分支血缘过滤及 `assistant.tool_calls` + `tool` 成组幂等去重。
2. **存量兼容与未删除模块**：`interrupted_turn.rs`、`turn_closeout.rs` 与 SQLite `normalized_messages` 索引写路径因仍承载现有 UI 契约及 `p0_log_first_durability` / `p1_multiprocess_writers` 测试而保留，未做破坏性删除。
3. **两个已知非阻塞边界（已在 Phase 4 审核中确认）**：
   - `fold_read_view.rs` 经 `SqliteSessionBackend::load_store` 时会被末尾 `open_turn_session_ids_sql` 兜底覆盖；若未来有纯日志调用方直接调 `merge_log_truth_into_sessions`，需像 `fold_targeted.rs` 一样在 `apply_index_projection` 后补跑投影。
   - 若存量无 `turn_id` 快照尾部恰好与新崩溃轮次消息完全同角色同内容，尾部连续后缀匹配会视其已存在（无 `turn_id` 存量快照的固有信息缺失）。

---

## 4. 本地验证与复核命令

```bash
# 查看相对 main 的完整提交与改动范围
git log --oneline main..HEAD
git diff --stat main..HEAD

# 文件大小与敏感信息门禁
node scripts/check-file-size.mjs --baseline scripts/file-size-baseline.json
node scripts/check-secrets.mjs

# 单元测试（本地已全部通过）
cargo test -p pony-protocol
cargo test -p pony-storage --lib
cargo test -p pony-agent-core --lib -- event_buffer tests_flush_dedup history_and_session
```

审核完成确认无误后，请删除本交接文档再合入 PR #311：

```bash
git rm docs/handoff/2026-12-17-session-log-single-source-of-truth-event-projection-handoff.md
```
