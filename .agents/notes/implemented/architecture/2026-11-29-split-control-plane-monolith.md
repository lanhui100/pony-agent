# Agent Note: 分域拆解 10,740 行 control_plane/mod.rs 热点并净降规模基线

Status: implemented

## Problem

`crates/pony-agent-core/src/agent/control_plane/mod.rs` 膨胀至 **10,740 行**（近 150 提交触碰 8 次），将命令/查询 DTO（729 行）、流式终态采集器 `RecordingTurnEventSink`（200 行）、`HostControlPlane` 核心实现（2,858 行）与 6,966 行单元测试全部堆在同一文件，造成高频合并冲突并占用 `scripts/file-size-baseline.json` 一条超万行豁免（参见 [2026-11-29-core-monolith-decomposition-and-state-scoping.md](../../proposed/architecture/2026-11-29-core-monolith-decomposition-and-state-scoping.md) 与 `backlog:B1795916673404`）。

## Decision

在保持 `HostControlPlane` 对外签名与全部 `lock-scope:check` 锁域规则零变化的前提下，将 `control_plane/mod.rs` 按职责无损拆分为独立子模块：

1. `control_plane/types.rs`（736 行）：承接全部 `pub struct`/`pub enum` 命令/查询/视图 DTO，由 `mod.rs` 通过 `pub use types::*;` 原位再导出；
2. `control_plane/recording_sink.rs`（209 行）：承接 `RecordingTurnEventSink` 与 `RecordedTurnTerminal`，由 `mod.rs` 以 `pub(crate) use` 暴露；
3. `control_plane/tests/` 目录 + `wave65_r2_approval_tests.rs`：将原内联的 6,966 行测试拆为 `tests/mod.rs`（共享夹具）与 4 个主题测试文件（`history_and_session.rs`、`graph_and_stream.rs`、`monitor_and_capability.rs`、`ask_plan_and_misc.rs`）；
4. `control_plane/mod.rs` 收敛至 **2,858 行（< 3,000 行阈值）**，从 `scripts/file-size-baseline.json` 删除 `control_plane/mod.rs` 的 10,740 行 `file-lines` 豁免并同步对表 3 条测试 `fn-lines` 路径。

## Alternatives considered

- **方案 A：提取 `types.rs` + `recording_sink.rs` + `tests/` 子模块目录，保留 `HostControlPlane` 核心方法在 `mod.rs`（本决策）**。立刻将 `mod.rs` 从 10,740 行压至 2,858 行，零破坏公开 API、零触动 `lock-scope:check` 锁域与 4 份 Clippy 基线文件，可独立快速验收合入。
- **方案 B：一次将 `impl HostControlPlane` 也拆成 5 个新文件**。落选：波及 24 个受 `lock-scope:check` 看守的 graph-run 方法与 54 条 Clippy 基线条目，增大跨平台基线与并发合并风险。

## Consequences

- **正向**：消除 10,740 行单文件冲突热点；`scripts/file-size-baseline.json` 净减 1 条超万行豁免；`B1795916673404`（`runtime/tests.rs` + `control_plane/mod.rs`）全部闭环。
- **验证**：`cargo test -p pony-agent-core --lib agent::control_plane`（82 passed, 0 failed, 0 warning）、`npm run size:check`、`npm run lock-scope:check`、`rust:lint` / `rust:lint:tui` / `rust:lint:cli`（0 新增债）、`ci-verify.sh`、`backlog-gate.sh` 全绿。
