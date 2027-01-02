# Agent Note: Windows 卡顿 P0 修复与后端飞行记录仪

Status: implemented

## Problem

Windows 桌面端在多会话 / Agent Team 运行期间出现偶发系统级卡顿（低 CPU/内存占用下的瞬时 UI 与系统响应停顿）。排查定位出三类高概率根因，且缺少运行时免手动采集的离线诊断轨迹：

1. **子进程创建未隐藏控制台窗口**：`subagent_runtime.rs`（10 处 git 调用）与 `pony-tools` 中部分 Windows `Command::new` 调用缺少 `CREATE_NO_WINDOW`，高频触发时产生短命控制台窗口创建与 DWM/安全软件抖动。
2. **`AgentStateTracker` 锁内同步原子写盘**：高频心跳/状态更新在持有 `self.entries.lock()` 期间同步执行临时文件写入与替换，阻塞并发状态查询与控制面响应。
3. **16 个同步 `team_*` Tauri 命令与缺乏飞行记录仪**：剩余同步 `team_*` 命令直接阻塞 Tauri 主线程/IPC 线程；同时桌面端缺乏类似飞行记录仪的常驻轻量埋点与一键打开诊断目录能力，无法事后直接取证。

## Decision

1. **Windows 控制台隐藏统一收口**：`subagent_runtime.rs`（10 处 git 调用）与 `pony-tools`（`git_read_extensions.rs`、`hook_commands.rs`、`lsp.rs`、`mcp_client.rs`、`plugin_host/transport.rs`）统一接入 `hide_console_window`（`CREATE_NO_WINDOW`）。
2. **`AgentStateTracker` 改为 500ms 防抖异步合并写盘**：
   - 新增 `LeasePersistWorker` 后台线程，释放 `self.entries.lock()` 后再入队，按 500ms 真实防抖窗口合并突发写入。
   - `persist_generation` 在持有 `self.entries.lock()` 时于 `clone_for_persist` 内单调递增铸造，worker 仅接受严格更新的代数，防止并发乱序回写旧快照。
   - 支持显式 `flush_persistence()` 与 `Drop` 自动刷盘；线程创建失败时打 `tracing::error!` 并退化为同步 `persist_entries`，避免静默丢状态。
   - **崩溃窗口语义**：进程非正常强杀（不经过 `Drop`）时最多丢失最后 500ms 租约状态；重启恢复仍沿用既有 `Working -> Interrupted` 规则。
3. **剩余 16 个同步 `team_*` Tauri 命令异步化**：`src-tauri/src/commands/team.rs` 全部改为 `async fn` + `BlockingHelper::spawn`，并记录耗时埋点（使用 `u64::try_from`）。
4. **新增后端飞行记录仪（默认开启 + 前端开关 + 一键打开目录）**：
   - 新增 `crates/pony-observability/src/flight_recorder.rs` 并在 `crates/pony-observability/src/lib.rs`、`crates/pony-agent-core/src/agent/mod.rs` 导出。
   - `src-tauri/src/lib.rs` 启动 2s 周期轻量后台采样线程；新增 3 个仅桌面端支持的 Tauri 命令：`get_flight_recorder_status`、`export_flight_recorder_snapshot`、`open_diagnostics_dir`（并在 `crates/pony-cli/src/web_rpc.rs` 的 `DESKTOP_ONLY_COMMANDS` 中登记，Web 模式统一返回 `501 unsupported_in_web`）。
   - `app_settings.rs`、`settings.rs` 与前端 store/类型新增持久化开关 `flightRecorderEnabled`（默认 `true`），并在通用设置提供开关与「打开诊断目录」按钮。
   - 异常快照落盘禁止 `sync_all()`（避免在卡顿现场反向放大磁盘阻塞），本地目录滚动保留最多 10 份 JSON 快照，不引入任何网络出口。
   - 红线存储路径 `crates/pony-storage/src/session/log_store.rs` 仅在 `sync_all()` 前后增加 `Instant::now()` 计时与 `record_log_fsync` 原子累加，不改变 fsync、写入或错误契约。

## Alternatives considered

- **维持 `AgentStateTracker` 锁内同步原子写盘，仅增大节流间隔**：虽可减少写次数，但每次落盘仍直接持有 `entries` 互斥锁阻塞查询，且在 Windows Defender 实时扫描或磁盘抖动时仍会放大卡顿 → 落选。
- **飞行记录仪默认关闭，要求用户复现前手动开启**：偶发卡顿难以二次复现，默认关闭会错过真实首发现场；默认开启轻量内存原子计数 + 异常时异步无 `sync_all` 写本地快照（带 UI 开关）兼顾零感知开销与一次取证 → 落选。
- **异常快照调用 `sync_all()` 确保绝对落盘**：卡顿现场本身往往伴随 IO/杀软争用，在诊断器里 `sync_all()` 会制造二次卡顿；诊断快照属 best-effort 观测数据，禁用 `sync_all()` 更安全 → 落选。
- **将飞行记录仪快照接入远端日志/指标上报**：增加新网络出口与隐私审核面，与用户「本地直接拿文件放进会话诊断」的诉求不符 → 落选。
