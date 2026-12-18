# Pony Agent Core (crates/pony-agent-core)

Pony Agent 的核心驱动库，包含调度器、执行引擎、沙箱环境、大模型客户端通信与可观测性集成。

## 配置与运行时规范 (Configuration & Semantics)
- 运行在本地独立进程或作为 Tauri 桌面宿主的原生后端。
- 所有大模型 IO 统一经由该 crate 中的 client 处理，禁止前端直接 fetch 模型。
- 通过独立 workspace crate 提供无头 CLI 子命令库（`crates/pony-cli`，由 `pony` 单二进制驱动）、终端交互（`crates/pony-tui`，`pony`）及无界面 Harness 测试桩（`crates/pony-test-support`）。

## 限制与边界 (Limitations)
- 不包含 GUI 渲染逻辑。
- 必须遵循 Fail-Closed 的外部命令与 URL 打开白名单约束。

## 单二进制入口 `pony`（同一 core 版本线）

| 入口 | 源文件 | 面向对象 | stdout 契约 | 公开制品 |
|---|---|---|---|---|
| `pony` | `crates/pony-tui`（复用 `crates/pony-cli` 库） | 人（终端交互）与机器/脚本（`pony <子命令>`） | 交互界面；`pony update` 走「收据在 stdout、阶段日志在 stderr」；无头子命令 `--output-format jsonl/sse` 时 stdout 只承载结构化事件，`text` 与基线逐字节兼容，权限档位默认 `read_only`（无头形态没人在环确认） | **有**：`pony-tui_<core 版本>_<平台>` + 清单 `pony-cli-latest.json`。平台矩阵真值源 `scripts/cli-platforms.mjs`（[ADR 0108](../../.agents/notes/implemented/process/2026-11-09-cli-release-platform-matrix.md)），自更新协议见 [ADR 0087](../../.agents/notes/implemented/feature/2026-11-07-cli-self-update.md) |

无头 CLI 子命令与终端交互共用同一入口二进制但由**终端控制权契约互斥**（备用屏独占 vs 结构化事件单流），并已通过独立 workspace crate（`crates/pony-tui` 与 `crates/pony-cli` 纯 lib）解耦依赖；启动页品牌标采用 `pony-tui` 内置纯半块像素渲染，不依赖位图图片库。
