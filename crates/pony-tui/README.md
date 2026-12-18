# pony-tui（L5 终端交互入口）

`pony` 二进制的终端界面（ratatui + crossterm）。入口 `src/main.rs` 只有一行 `pony_tui::run_main();`，
真正实现位于 `src/tui/`（模块化拆分见 ADR `2026-11-07-tui-decomposition-and-size-gate`）。

## 配置与语义（Configuration & Semantics）

- 独占备用屏（alternate screen）是**终端控制权契约**：TUI 期间 stdout 不承载结构化事件，
  需要机器可读输出请用 `pony <子命令>`（由 `pony-cli` 库提供），不要在本入口加 JSON 模式。
- `tui_enter_action`：进入 TUI 前的动作决策（如是否先执行 slash 命令）。
- 交互面覆盖：Ask 面板、审批、计划模式、目标（goal）首轮暂停、slash 命令、错误文案。
  这些契约由 `tests/tui_suite/` 下的 `*_contract.rs` / `*_regression.rs` 用例锁定。

## 限制与边界（Limitations）

- 不允许 `reqwest` / `rusqlite` / `tauri`（L5 分层门）：网络走 `pony-provider`，持久化走 `pony-storage`。
- 渲染层不做业务判断：状态真源在 `pony-agent-core`，本 crate 只投影与转发意图。
- 终端能力差异（图片协议、真彩色、宽字符）必须在降级路径上可用，不能假定支持。

## 验证

- `npm run rust:lint:tui`（基线 `scripts/clippy-baseline-tui.json`）
- `cargo test -p pony-tui`（`tests/tui_suite/`：验收 + 审计回归 + Ask 布局 + 中断契约）
