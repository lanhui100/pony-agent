# Agent Note: 拆解 13,811 行 runtime/tests.rs 单文件测试热点为按主题子模块

Status: implemented

## Problem

`crates/pony-agent-core/src/agent/runtime/tests.rs` 膨胀至 **13,811 行**（近 150 次提交触碰 9 次，全仓第二大 Rust 文件），所有 runtime 单元测试均追加在同一文件尾部，成为多 Agent 并行开发的高频合并冲突热点（参见 [2026-11-29-core-monolith-decomposition-and-state-scoping.md](../../proposed/architecture/2026-11-29-core-monolith-decomposition-and-state-scoping.md) 与 `backlog:B1795916673404`）。

## Decision

按主题将 `runtime/tests.rs` 无损拆分为 `crates/pony-agent-core/src/agent/runtime/tests/` 模块目录，保持零行为变更与外部测试路径完全兼容：

1. `tests/mod.rs`（2,873 行）保留全部共享夹具/Mock（含 `control_plane/mod.rs` 引用的 `MockServerGate`、`wait_for_mock_thread`、`MOCK_SERVER_FINISH_TIMEOUT`，对外路径零改动）；
2. 将 149 个测试函数按主题拆入 8 个子模块文件（`streaming_and_hops_{a,b}.rs`、`tools_and_approval_{a,b}.rs`、`cancel_and_recovery.rs`、`core_and_regression.rs`、`metrics_and_usage.rs`、`context_and_compaction.rs`），并将同级 `tests_interrupted_cleanup.rs` 经 `git mv` 归位至 `tests/` 目录，**每个文件均低于 3,000 行阈值**；
3. 从 `scripts/file-size-baseline.json` 删除 `runtime/tests.rs` 的 13,811 行超限豁免条目（豁免总数 **55 → 54**），并将 4 条既有长测试函数的 `fn-lines` 基线路径对表至新子模块文件。

## Alternatives considered

- **方案 A：按主题拆为真实 Rust 子模块目录 `runtime/tests/`（本决策）**。彻底消除尾部追加冲突、支持按主题 `cargo test` 局部回归，且 `file-size-baseline.json` 净减 1 条 13.8k 行超限债务。
- **方案 B：使用 `include!()` 拼接切片文件**。落选：破坏 IDE/rust-analyzer 导航与独立模块边界，不符合本仓模块治理规范。

## Consequences

- **正向**：消除 13,811 行单文件冲突热点；`scripts/file-size-baseline.json` 豁免数净降 1 条（55 → 54）；所有 163 个 `agent::runtime::tests` 用例 100% 保留并通过。
- **验证**：`cargo test -p pony-agent-core --lib agent::runtime::tests`（163 passed, 0 failed）、`npm run size:check`（0 新增违例 / 54 存量）、`npm run rust:lint`（0 新增债）、`ci-verify.sh`、`backlog-gate.sh` 全绿。
