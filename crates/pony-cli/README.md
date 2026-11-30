# pony-cli（L5 无头 CLI 入口）

`ponycli` 二进制的参数解析与子命令执行核心。归属库模块（`src/lib.rs`）而非 `src/main.rs`：
验收测试 `tests/cli_suite/` 与二进制通过**公共库契约**耦合，不再用 `#[path = "../src/main.rs"]`
（那会触发 bin-as-module 死代码掩蔽门）。

## 配置与语义（Configuration & Semantics）

- 入口 `src/main.rs`：`--version` 优先于一切（不装 observability、不解析参数、不读配置）；
  维护子命令（ADR 0099）在常规解析之前拦截。
- stdout 契约：`--output-format jsonl/sse` 时 stdout **只**承载结构化事件；`text` 与基线逐字节兼容。
- 权限档位默认 `read_only`：无头形态没人在环确认，所以默认最严；提权必须显式传参。
- 子命令面（如 `ponycli models`）复用 `pony_agent_core::cli` 与 `agent::headless` 的公共类型，不在本 crate 复刻判据。

## 限制与边界（Limitations）

- 不允许 `rusqlite` / `tauri`（L5 分层门）；不直接渲染终端 UI（那是 `pony-tui` 的职责）。
- 结构化输出格式是**对外契约**：改字段等于破版，需要 ADR 与消费方（`scripts/audit/replay.sh` 等）同步。
- 本 crate 没有公开制品（只本机 `npm run cli:build`），发布矩阵见 `scripts/cli-platforms.mjs`。

## 验证

- `npm run rust:lint:cli`（基线 `scripts/clippy-baseline-cli.json`）
- `cargo test -p pony-cli`（`tests/cli_suite/`：验收、`ponycli --version` 契约）
