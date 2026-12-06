# Agent Note: Switch ponycli serve and acp-server to lazy SQLite SessionStore

Status: implemented

## Problem

1. **启动全量加载导致内存暴涨**：`ponycli serve`（[`crates/pony-cli/src/serve_cli.rs`](../../../../crates/pony-cli/src/serve_cli.rs)）与 `ponycli acp-server`（[`crates/pony-cli/src/acp_server.rs`](../../../../crates/pony-cli/src/acp_server.rs)）在未指定 `--data-dir` 时调用 `SessionStore::new()`，在指定 `--data-dir` 时调用 `SessionStore::open_sqlite_at()`。两者均触发全量装载路径（`SqliteSessionBackend::load_store`），随后 `fill_index_only_rows_from_index_projection` 调用无过滤的 `load_store_normalized(conn, None)` 全表读取全部历史会话正文、节点快照、trace 及 `build_context_observations` 水合。在本机真实历史库（`sessions.db` 3.9 GB、`session-logs` 8.0 GB）实测下，拉起 `ponycli serve` 15 秒内仍未完成端口监听，单线程 RSS 已飙升至 2.27 GB（VSZ 3.22 GB）且继续增长；在无 cgroup 限制的宿主机上会瞬间耗尽物理内存与 Swap，连带拖死同机桌面合成器或共享显存进程。虽然 TUI 已通过 [targeted-session-load-and-lazy-store](../architecture/2026-11-13-targeted-session-load-and-lazy-store.md) 与 [storage-ssot-slim-index-zstd-checkpoint-and-bco-retention](../architecture/2026-12-05-storage-ssot-slim-index-zstd-checkpoint-and-bco-retention.md) 切换至 `SessionStore::open_lazy()`，但 CLI 控制面服务端入口仍停留在全量装载。
2. **启动同步无界 BCO 淘汰导致 WAL 写入阻塞**：切换至稀疏装载后，内存已稳定在低水位（约 15 MB），但实测发现在存量 `build_context_observations` 表较大（本机 1741 行 / 498.6 MB，其中 1436 行 / 407.7 MB 已超 7 天 TTL）时，`open_lazy_at` 与 `open_sqlite_at` 在启动主线程同步执行无界全表删除 `prune_build_context_observations`，单事务往 WAL 狂写数百 MB（实测 4 秒写入 284 MB）导致启动阻塞超过 10 秒；一旦超时中断则会整事务回滚并在下次启动重复卡死。
3. **直发未水合会话回合的读取时序空洞**：客户端在不提前调用 `POST /v1/sessions`（或 `session/new`）的情况下直接对已有未装载会话发起 `POST /v1/sessions/:id/turns` 或 `session/prompt` 时，`AgentRuntime::enter_turn` 与 `prepare_turn -> auto_compact_before_turn` 在 `snapshot_at` 之前以只读路径访问 `SessionStore`，触发 `session_read_unloaded_denied`、使 `turn_trace_count` 退化为 0 并静默跳过轮前自动压缩。

## Decision

1. **在 `pony-storage` 抽出指定路径的稀疏装载入口**：在 [`crates/pony-storage/src/session/store_sparse.rs`](../../../../crates/pony-storage/src/session/store_sparse.rs) 新增 `SessionStore::open_lazy_at(sqlite_path: &Path) -> Self`，保持与原 `open_lazy()` 完全一致的 `SqliteSessionBackend::new_slim`、非只读 BCO 清理以及同库 `pending_asks`（`ask_store`）挂载语义；`SessionStore::open_lazy()` 改为委托 `Self::open_lazy_at(&crate::sqlite_session::default_sqlite_path())`。
2. **统一切换 `ponycli serve` 与 `ponycli acp-server` 到稀疏懒装载**：
   - `crates/pony-cli/src/serve_cli.rs` 的 `resolve_session_store` 在指定 `--data-dir` 时调用 `SessionStore::open_lazy_at(&dir.join("serve-sessions.db"))`，未指定时调用 `SessionStore::open_lazy()`。
   - `crates/pony-cli/src/acp_server.rs` 抽出并调用 `resolve_session_store(data_dir: Option<&Path>) -> SessionStore`，分别映射至 `SessionStore::open_lazy_at(&dir.join("acp-sessions.db"))` 与 `SessionStore::open_lazy()`。
3. **启动路径 BCO 淘汰改为有界小批**：在 [`crates/pony-storage/src/sqlite_session_commit.rs`](../../../../crates/pony-storage/src/sqlite_session_commit.rs) 新增 `STARTUP_BCO_PRUNE_MAX_ROWS = 16` 与 `prune_build_context_observations_bounded[_tx]`；`SessionStore::open_lazy_at` 与 `SessionStore::open_sqlite_at` 在启动期改调有界版本（单次最多删除 16 行，防止大事务写爆 WAL），同时完整保留原 `prune_build_context_observations` 供离线维护与测试使用。
4. **运行时回合入口快路径按需水合与稀疏元数据一致读**：
   - `AgentRuntime::enter_turn`（[`crates/pony-agent-core/src/agent/runtime/mod.rs`](../../../../crates/pony-agent-core/src/agent/runtime/mod.rs)）在调用 `session_turn_sequence`（读取 `turn_trace_count`）与 `prepare_turn -> auto_compact_before_turn`（读取 `snapshot_at_readonly`）之前，先按 `SessionStore::needs_hydration`（[`crates/pony-storage/src/session/store_sparse.rs`](../../../../crates/pony-storage/src/session/store_sparse.rs)）快路径判断并触发单会话定向 `hydrate_session`，同时对全量模式、已装载会话与全新未入库会话保持零写锁开销。
   - `SessionStore::stamp_workspace_id`（[`crates/pony-storage/src/session/store.rs`](../../../../crates/pony-storage/src/session/store.rs)）在判定是否已有 `workspace_id` 时回退读取 `lazy_meta_workspace_owner`，避免未水合历史会话已有工作区归属时被误判为 `None`。
5. **补齐隔离回归验证**：在 `crates/pony-storage/src/sqlite_session_commit.rs`、`crates/pony-storage/src/session/tests/context_loading_invariants.rs`、`crates/pony-cli/tests/p2_a_http_sse_server.rs` 与 `crates/pony-cli/tests/p2_b_acp_server.rs` 验证 `open_lazy_at` / `resolve_session_store` 的稀疏模式、`ask_store` 持久化、列表零装载可见性、直发未水合会话 turn 的自动定向 hydrate 与历史保留、`stamp_workspace_id` 稀疏元数据一致性，以及有界 BCO 淘汰的零上限/单会话/全库/共享预算收敛行为。

## Alternatives considered

- **仅在测试与文档中要求 `ponycli serve` 必须传入空 `--data-dir`**：落选——无法保护直接运行 `ponycli serve` 默认数据目录的真实用户，且 `--data-dir` 长期积累历史会话后重启同样会再次触发内存爆炸。
- **在 `fill_index_only_rows_from_index_projection` 强行增加硬字节截断预算**：落选——控制面服务启动本就不需要把全部历史会话正文装入内存，强行截断还会破坏显式调用全量装载路径（如离线维护/迁移）的数据完整性语义。
- **在 `serve` 与 `acp-server` 侧回退使用 `SessionStore::memory_only()`**：落选——违背 `--data-dir` 持久化与重启恢复未决 Ask 的契约。
- **把无界 BCO 淘汰丢进启动后台线程或彻底关闭启动淘汰**：落选——后台无限循环线程易在短生命周期 CLI/测试退出时与 SQLite 连接争抢并遗留 WAL 未收口；彻底关闭则丧失渐进回收过期 BCO 的能力，有界小批（16 行/次）兼顾秒级启动与渐进收敛。
- **只在 `http_server` 与 `acp_server` 各自入口补 `hydrate_session`**：落选——把水合责任分散到各协议适配层易在未来新入口遗漏；在 `AgentRuntime::enter_turn` 统一收口即可覆盖 HTTP、ACP、TUI 与所有直连 runtime 的 turn 路径。

## Consequences

- **正向收益**：`ponycli serve` 与 `ponycli acp-server` 在大历史库下启动只加载轻量元数据索引并最多淘汰 16 行过期 BCO，不再触发全库正文、trace、observation 反序列化深拷贝及 WAL 大事务写阻塞，监听就绪时间从超时/崩溃降至秒级，常驻内存保持在低水位；同时直发未水合会话 turn 能自动单会话按需 hydrate 并保留历史与自动压缩能力，延续 [2026-11-13 ADR](../architecture/2026-11-13-targeted-session-load-and-lazy-store.md) 与 [2026-12-05 ADR](../architecture/2026-12-05-storage-ssot-slim-index-zstd-checkpoint-and-bco-retention.md) 的精简索引与 BCO 淘汰契约。
- **行为边界**：未装载的历史会话仅在控制面读取/写入对应会话（例如 `ensure_session_registered`、turn 执行等）时按需单会话定向 hydrate；存量超大 BCO 表通过多次启动渐进淘汰至稳态（一次性彻底清空仍可走离线压实脚本 `--prune-bco-days`）。
