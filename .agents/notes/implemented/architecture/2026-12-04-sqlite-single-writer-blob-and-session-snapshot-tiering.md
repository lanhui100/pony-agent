# Agent Note: StoragePort、SQLite 单写队列批量刷盘、大对象 Blob 与会话快照分层

Status: implemented

## Context

`B1796122744754`（`[P1-3]`）要求：
1. 单机 SQLite 前置单写队列批量刷盘，20 路并发高频写入零 `SQLITE_BUSY`；
2. 大附件 / 超长工具输出独立存 Blob，仅在日志或载荷中记指针（小载荷保持内联）；
3. 支持闲置会话内存换出与定期快照加速恢复，并保留未来切换 PostgreSQL / S3 的 `StoragePort` 端口。

## Decision

1. **SQLite 单写队列批量刷盘引擎（`crates/pony-storage/src/sqlite_single_writer.rs`）**：
   - 新增 `SqliteSingleWriterSnapshotStore`（实现 `SessionSnapshotPort`）：所有写操作（`save_snapshot_json` / `delete_snapshot`）经有界同步通道汇聚到单一后台写线程，唤醒后以单次 `BEGIN IMMEDIATE ... COMMIT` 事务最多合并 64 条写操作批量落盘（group commit），彻底消除多路并发写 `SQLITE_BUSY`；
   - `Drop` 时发送优雅 `Shutdown` 信号并 join 写线程，确保队列中残余批次全部提交不丢数据；
   - `CompositeStoragePort::local_sqlite(sqlite_path, blob_root)` 将 `SqliteSingleWriterSnapshotStore` 与 `LocalBlobStore`（SHA-256 两级目录分片 + 原子 temp+rename）组合为单机默认生产 `StoragePort`（`backend_kind = "local_sqlite"`），与已有 `remote_storage`（PostgreSQL / S3）共享同一 `StoragePort` trait。
2. **控制面分层快照缓存与大输出外置门面（`crates/pony-agent-core/src/agent/control_plane/{mod.rs, agent_state_commands.rs}`）**：
   - 新增 `HostControlPlaneBuilder::with_default_local_storage()`（在 `sessions.db` 同目录装配 `session-snapshots.db` + `blobs/`，测试路径 `HostControlPlaneBuilder::new()` 保持纯内存隔离）；
   - 新增 `save_tiered_session_snapshot`（落盘单写队列并写热 `SessionLruCache`）、`load_tiered_session_snapshot`（优先命热缓存，miss 时从 `StoragePort` 回读并回填热缓存）、`evict_idle_session_snapshots`（按 `idle_ttl` 换出闲置热会话，持久化快照保留在 SQLite 随时快读）；
   - 新增 `externalize_tool_output`（超 16 KiB 自动外置为 `ExternalizedPayload::External { blob }`，否则内联）与 `resolve_tool_output`。

## Consequences

- **正向**：20 路并发线程 500 次高频快照写入实测零 `SQLITE_BUSY`；超大工具输出外置后日志/快照体积受控且可按 SHA-256 精确回读；闲置会话可安全换出内存并在下次访问时从快照秒级恢复；上层控制面完全面向 `StoragePort` 编程，未来切换 PostgreSQL/S3 零改动。
- **边界**：单写队列写线程按 `DEFAULT_WRITER_QUEUE_CAPACITY = 1024` 施加自然背压；读操作直接通过独立 WAL 读连接执行，与写线程互不阻塞。

## Alternatives considered

1. **在 `sqlite_session.rs` 直接加进程级大 `Mutex<Connection>` 串行化**：无法把并发写合并进单次 `BEGIN IMMEDIATE ... COMMIT` 事务（每次写仍是一次独立 fsync），高并发吞吐受限。采用单写线程批量刷盘同时解决 `SQLITE_BUSY` 与事务合并吞吐。
2. **所有工具输出一律外置为 Blob 文件**：对几百字节的小输出会引入多余磁盘 I/O 与 inode 碎片。保留 16 KiB 阈值，小输出内联、大输出外置。

## Reintroduction conditions

若未来将生产存储切换为 PostgreSQL + 对象存储（`remote-storage` feature），只需在 `HostControlPlaneBuilder::storage_port(...)` 注入远端 `StoragePort` 实现，无需改动 `save_tiered_session_snapshot` / `load_tiered_session_snapshot` / `externalize_tool_output` / `SessionLruCache` 上层逻辑。

## Verification

- `cargo test -p pony-storage --lib sqlite_single_writer`（1/1 PASS，20 并发 × 25 次 = 500 写零 `SQLITE_BUSY`）
- `cargo test -p pony-storage --lib storage_port` + `session_lru`
- `cargo test -p pony-agent-core --test p1_primitives_c`（含 `p1_3_sqlite_single_writer_blob_externalization_and_idle_eviction_roundtrip`）
- `cargo check -p pony-tui -p pony-cli --all-targets`、`size:check`、`adr:check`、`rust:lint`、`backlog lint/doctor/verify-archive` 全绿。
