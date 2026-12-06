# Agent Note: 存储层唯一真源收敛与瘦身（停掉 SQLite 五重双写 + Zstd 分帧日志 + 有界 Checkpoint + BCO 淘汰）

Status: implemented

## Context

`B1795665157821` 指出尽管写入已切换至 `session-logs`，`SqliteSessionBackend` 仍在每次落盘时执行五重冗余双写（`session_turn_traces`、`normalized_turn_traces.raw_json`、`normalized_history_nodes.snapshot_json`、`normalized_sessions.provider_native_transcript_json` 与旧 blob），导致 `sessions.db` 与明文 `session-logs` 持续膨胀，且 `build_context_observations` 缺少 TTL 与条数淘汰机制。

## Decision

1. **精简索引模式与生产入口接线（`crates/pony-storage/src/sqlite_session.rs` + `sqlite_session_commit.rs` + `session/fold.rs` + `store.rs` + `store_sparse.rs`）**：
   - 新增 `SqliteSessionBackend::with_slim_index_mode(bool)` 与 `SqliteSessionBackend::new_slim(db_path)`：启用后 `AppendTrace` 仅写 `normalized_turn_traces` 轻量元数据列（`raw_json = NULL`），跳过 `session_turn_traces` 与 `sync_blob_trace_tx`；`UpdateHistoryNode`/`CompactHistory` 置 `snapshot_json = NULL`；`AppendProviderTranscript`/`ReplaceProviderTranscript` 跳过写入 `provider_native_transcript_json`。
   - 生产入口 `SessionStore::open_sqlite_at`（`store.rs`）与 `SessionStore::open_lazy`（`store_sparse.rs`）统一切换至 `SqliteSessionBackend::new_slim`，并保持 `new_with_trace_mode` 与 legacy 读路径兼容。
2. **Zstd 校验和分帧日志（`crates/pony-storage/src/session/log_zstd.rs`）**：
   - 基于 `zstd = "0.13"` 实现 `append_checksummed_zstd_frame`（每批独立标准 Zstd 帧 + `include_checksum(true)` 32-bit XXH64 帧尾校验）、`decode_zstd_to_string_tolerant` / `read_zstd_events`（多帧流读取 + 撕裂尾帧容错）与 `compact_plain_log_to_zstd`（256KB 分帧 + 原子回读校验）。
   - `fold::read_log_events_from_path` 已接入 `.jsonl.zstd` 透明回读兜底。
3. **有界可丢弃 Checkpoint 与冷会话后缀重放（`crates/pony-storage/src/session/log_checkpoint.rs` + `fold.rs`）**：
   - 新增 `SessionCheckpoint`（携带 `as_of_seq` 水位、摘要与最近有界窗口 `MAX_CHECKPOINT_HISTORY_ITEMS = 200` / `MAX_CHECKPOINT_TRACE_ITEMS = 100`），以 Zstd 压缩保存至 `checkpoint.zstd`。
   - `log_checkpoint::replay_session_from_checkpoint_or_log` 提供有界冷会话预览/后缀重放入口（命中有效 `checkpoint.zstd` 时仅读取 `seq > as_of_seq` 后缀；缺失或损坏时静默丢弃并回退全量重放），而 `fold::read_session_state` 保持全量 `fold_session(&events)` 以确保元数据、分支 DAG 与记忆字段不丢失。
4. **`build_context_observations` 淘汰与离线压实脚本升级（`sqlite_session_commit.rs` + `store.rs` + `store_sparse.rs` + `scripts/compact-sessions-db.mjs`）**：
   - 新增 `BcoRetentionPolicy` 与 `SqliteSessionBackend::prune_build_context_observations`（按 TTL、单会话上限与全库上限淘汰），并已接入 `SessionStore::open_sqlite_at` 与 `open_lazy` 启动生命周期（非只读句柄自动执行；后续由 [cli-serve-acp-lazy-session-store](../bug-fix/2026-12-06-cli-serve-acp-lazy-session-store.md) 收敛为启动期有界小批 `prune_build_context_observations_bounded` 并扩展至 `open_lazy_at`）；
   - `scripts/compact-sessions-db.mjs` 新增 `--slim-ssot`（在确认 `session-logs/` 存在后清理 SQLite 四重冗余大列）与 `--prune-bco-days` / `--prune-bco-max`（支持独立执行条数上限淘汰）。

## Alternatives considered

- **直接删表（`DROP TABLE session_turn_traces`）**：落选——存量尚未迁移的旧库仍依赖 legacy 读兜底，保留表结构、停掉新写入并配合 `--slim-ssot` 离线清理可实现零停机平滑收敛。
- **使用无帧校验和的单流压缩**：落选——崩溃时整文件损坏无法只丢尾帧；多帧 + XXH64 校验和保证已提交前缀独立可验。

## Consequences

- 正向：生产默认入口已全面启用精简索引模式与启动期 BCO 自动淘汰，读路径已支持 `.jsonl.zstd` 与 `checkpoint.zstd` 后缀重放。
- 约束：既有 `SqliteSessionBackend::new()` / `new_with_trace_mode()` 保留给显式测试旧双写契约的集成用例；存量库历史大列可通过 `scripts/compact-sessions-db.mjs --slim-ssot` 离线回收。
