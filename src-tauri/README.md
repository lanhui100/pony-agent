# Pony Agent Desktop Host (`src-tauri`)

Pony Agent 的 Tauri v2 桌面宿主壳层，负责原生窗口管理、托盘与平台安全边界、前端 IPC 桥接、事件投递及进程生命周期治理。所有核心智能体运行时、工具执行、会话持久化与模型网络交互均委托给 `crates/pony-agent-core`（经由 `pub use pony_agent_core::agent` 再导出）。

## 目录与模块分工

- `src/lib.rs`：桌面端唯一装配入口（`run()`），注册 Tauri 插件（`single-instance`、`dialog`、`updater`、`process`）、托管全局状态（`HostControlPlane`、`StreamDebugMetricsState`、`TurnTaskRegistry::with_max_concurrent(3)`、`SessionAuthorizationModes`），安装 `goal_events`，并在 `RunEvent::ExitRequested` / `RunEvent::Exit` 上执行有界 OTel flush 与 `otel::shutdown()`。
- `src/commands/`：按业务域拆分的 16 个 IPC 命令模块（`acp`、`ask`、`capability`、`diagnostics`、`goal`、`history`、`host`、`jobs`、`plan`、`session`、`settings`、`system`、`team`、`turn`、`workspace` 及 `mod.rs`）。命令名、参数签名与返回形状受 `src-tauri/tests/tauri_command_surface.rs` 冻结清单保护。
- `src/tauri_adapter.rs`：核心 `TurnStreamEvent` 到 Tauri 窗口事件的投递适配器，负责流式事件转发、取消有界抢占（`CANCEL_PREEMPTION_GRACE`）与异步 sink 回收。
- `src/turn_task_registry.rs`：会话级并发 turn 任务注册表（默认最大并发 3），维护单会话单飞与取消句柄。
- `src/goal_events.rs` / `src/goal_resume.rs`：监听 core 广播的 `GoalEvent` 并投影为 `goal://changed`、`goal://round`、`goal://cleared` 窗口事件；维护桌面端续轮驱动的会话授权模式记忆。
- `src/platform.rs`：窗口图标/样式、系统托盘，以及 Fail-Closed 外部链接打开实现（`ALLOWED_OPEN_HOSTS` 白名单 + Windows `ShellExecuteW`）。
- `src/blocking_helper.rs`：阻塞型存储/控制面调用的统一 `spawn_blocking` 封装。

## 架构边界与不变量

1. **薄壳宿主边界**：`src-tauri` 只做参数翻译、状态注入、事件投递与桌面平台适配，不承载独立调度、模型调用或持久化业务语义。
2. **命令面冻结**：新增或修改 IPC 命令必须同步更新 `src/commands/`、`lib.rs` 的 `generate_handler!` 与 `src-tauri/tests/tauri_command_surface.rs`。
3. **外部链接 Fail-Closed**：前端一律经 `src/lib/open-external-url.ts` 调用桌面命令，Rust 端强制校验 HTTPS 与 `platform.rs::ALLOWED_OPEN_HOSTS`；白名单变更必须同提交更新根 `AGENTS.md`。
4. **退出有界可观测性收口**：`ExitRequested` 与 `Exit` 必须经 `pony_agent_core::agent::otel::flush_on_exit` 执行有界 flush（3000ms 上限、幂等），避免退出卡死或丢 span。
5. **版本四处同步**：`src-tauri/Cargo.toml` 与 `src-tauri/tauri.conf.json` 的版本号必须与根 `package.json`、`.version.json` 保持严格一致（由 `npm run version:check` 校验）。
