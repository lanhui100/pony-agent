# Agent Note: 移除 4 张零读写 `normalized_*` 死表与 `PersistCommand::UpsertTurn`（B1797239431882）

Status: implemented

## Problem

在 ADR 0099（`session.jsonl` 写路径与读路径真源）、ADR 0102（日志事件载体补齐）以及 `slim_index_mode`（见 `.agents/notes/implemented/architecture/2026-12-05-storage-ssot-slim-index-zstd-checkpoint-and-bco-retention.md`）落地后，SQLite 会话库已收敛为轻量索引层。但 `crates/pony-storage/src/sqlite_session.rs` 的 schema 初始化仍持续创建 4 张历史遗留规范化表及 2 个附属索引，且 `sqlite_session_commit.rs::rebuild_folded_session_index` 每次重建索引仍逐表执行 `DELETE`：

- `normalized_turns`
- `normalized_trace_steps`
- `normalized_trace_timeline`（含索引 `idx_normalized_timeline_seq`）
- `normalized_tool_activities`（含索引 `idx_normalized_tool_activities_turn`）

全工作区消费者审计确认：上述 4 张表在 `crates/` 中**零生产 `INSERT`、零 `SELECT` 读者**；唯一写入分支 `PersistCommand::UpsertTurn`（`sqlite_session.rs`）在 `crates/` 中零生产调用方，仅 `crates/pony-storage/src/session/fold.rs` 有一处单测覆盖，而 `FoldedSession.turns` 与 `TurnStateRecord` 也无任何生产消费者。继续保留只会增加 schema 噪音、索引重建开销与维护者的认知负担。

## Decision

一次性下线 4 张死表及其死亡写路径，同时保留历史日志解码安全与存量库自动清理：

1. **Schema 与幂等迁移**（`crates/pony-storage/src/sqlite_session.rs`）：从 `ensure_normalized_schema` 移除 4 张死表及 2 个索引的 `CREATE TABLE` / `CREATE INDEX` DDL；在同一初始化入口追加幂等 `DROP TABLE IF EXISTS normalized_tool_activities; DROP TABLE IF EXISTS normalized_trace_timeline; DROP TABLE IF EXISTS normalized_trace_steps; DROP TABLE IF EXISTS normalized_turns;`，确保旧库打开时自动清理死表与附属索引。
2. **索引重建清理**（`crates/pony-storage/src/sqlite_session_commit.rs`）：从 `rebuild_folded_session_index` 的清表列表中移除这 4 张死表。
3. **移除死亡命令与投影类型**（`crates/pony-storage/src/session/backend.rs`、`mod.rs`、`log_command.rs`、`log_sink.rs`、`sqlite_session.rs`、`fold.rs`）：删除 `PersistCommand::UpsertTurn`、`TurnStateRecord`、`FoldedSession.turns`、`turn_state_to_value`、`decode_turn` 以及 `apply_persist_command_tx` / `command_creation_hint` 中的死分支。
4. **历史日志向后兼容**（`crates/pony-storage/src/session/fold.rs`）：在 `FoldCommand` 中保留 `"upsert_turn"` 解码分支为 `FoldCommand::LegacyUpsertTurn` 并在 `Folder::apply` 中按 no-op 跳过（若带 `sessionId` 仍参与会话归属校验），避免历史上万一存在 `"upsert_turn"` 的 `session.jsonl` 在打开时触发 `FoldError`。
5. **回归测试**：在 `sqlite_session.rs` 新增 `opening_legacy_db_drops_dead_normalized_turn_tables_idempotently` 单测验证旧库打开时幂等清理 4 张死表与 2 个索引；在 `fold.rs` 保留对历史 `"upsert_turn"` 原始日志事件的 no-op 解码验证。

关联记录：`.agents/notes/implemented/architecture/2026-11-08-session-fold-and-index-rebuild.md`、`.agents/notes/implemented/architecture/2026-12-05-storage-ssot-slim-index-zstd-checkpoint-and-bco-retention.md`。

## Removed surface

- SQLite 表与索引：`normalized_turns`、`normalized_trace_steps`、`normalized_trace_timeline`、`normalized_tool_activities`、`idx_normalized_timeline_seq`、`idx_normalized_tool_activities_turn`
- Rust 符号：`PersistCommand::UpsertTurn`、`TurnStateRecord`、`FoldedSession.turns`、`log_command::turn_state_to_value`、`fold::decode_turn`
- 全树消费者检索收据（`crates/` 内零残留生产引用；仅剩 `sqlite_session.rs` 幂等 `DROP TABLE IF EXISTS` 迁移、对应单测与 `fold.rs` 历史 `"upsert_turn"` no-op 兼容分支；仓库根目录 `scripts/migrate-sessions-schema.mjs` 与 `scripts/verify-normalized-shadow.mjs` 为独立历史迁移脚本，不在 Rust 构建与运行时链路内）：

```bash
grep -rnE "normalized_turns|normalized_trace_steps|normalized_trace_timeline|normalized_tool_activities|UpsertTurn|TurnStateRecord" crates/
```

## Alternatives considered

- **保留空表与 `PersistCommand::UpsertTurn` 仅加 `#[allow(dead_code)]` 注释**：落选——无法消除每次打开建表与每次 `rebuild_folded_session_index` 执行 4 条无效 `DELETE` 的负担，也违背 `slim_index_mode` 将 SQLite 收敛为轻量索引的方向。
- **连同 `fold.rs` 中的 `"upsert_turn"` 解码分支一并删除**：落选——`fold_session` 对未知 `cmd.type` 遵循 fail-loud 契约，删除兼容分支会导致任何历史测试或旧版 `session.jsonl` 中的 `"upsert_turn"` 行直接阻断会话加载；保留轻量的 `LegacyUpsertTurn` no-op 分支几乎零维护成本且消除兼容风险。
- **仅移除 `CREATE TABLE` 但不做 `DROP TABLE IF EXISTS` 迁移**：落选——已存在的用户 `sessions.db` 会永久残留 4 张空壳死表和 2 个无用索引，导致新旧库 schema 长期分叉。

## Consequences

- 正向：移除 ~130 行死 DDL 与写路径样板，降低 `sqlite_session.rs`、`ensure_normalized_schema` 与 `apply_persist_command_tx` 行数（均低于 `scripts/file-size-baseline.json` 基线），旧库打开时自动收敛 schema。
- 约束：历史 `session.jsonl` 中的 `"upsert_turn"` 行仍可安全折叠但不产出状态；独立历史脚本 `scripts/migrate-sessions-schema.mjs` 与 `scripts/verify-normalized-shadow.mjs` 若未来重新启用，需同步移除对这 4 张表的引用。

## Reintroduction conditions

仅当同时满足以下条件时才可重新引入细粒度 turn / step / timeline / tool activity 规范化索引表：

1. 存在明确的高频跨会话 SQL 查询或检索需求，且实测证明基于 `session.jsonl` 折叠或现有 `normalized_turn_traces` / `turn_events` 表无法满足延迟预算；
2. 新表配套完整的生产写路径（对齐 `slim_index_mode` 策略）、至少一个生产 `SELECT` 消费者以及端到端对拍/重建测试，不得再落盘「只建表不读写」的占位 schema。
