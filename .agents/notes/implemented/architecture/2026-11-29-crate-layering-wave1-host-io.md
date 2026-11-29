# Agent Note: Workspace 跨层依赖收口波次一（L3 死依赖与 L5 宿主 IO 归位）

Status: implemented

## Problem

在 [2026-11-29-crate-layering-enforcement-and-host-io-convergence.md](../../proposed/architecture/2026-11-29-crate-layering-enforcement-and-host-io-convergence.md) 登记的四处跨层依赖违规中，有三处属于可直接低风险收口的 L3/L5 越层问题：

1. `crates/pony-tools/Cargo.toml:25` 残留零源码引用的 `rusqlite = { version = "0.31", features = ["bundled"] }` 死依赖；
2. `crates/pony-tui/src/tui.rs:766-790`（`perform_update_check`）在 L5 UI crate 内直接构造 `reqwest::Client`，与 `crates/pony-agent-core/src/agent/updater.rs` 平行重复；
3. `crates/pony-cli/src/main.rs:1920` 在 L5 CLI crate 内直接调用 `rusqlite::Connection::open_with_flags` 绕过 `pony-storage`。

## Decision

落地上述提案的**波次 1**，将三处越层依赖归位并同步收紧分层门禁豁免表（波次 2 的 L1 `pony-observability` SQLite 迁移仍留原 `proposed/` ADR 跟踪）：

1. 删除 `crates/pony-tools/Cargo.toml` 的死依赖 `rusqlite`；
2. 在 `crates/pony-storage/src/sqlite_inspect.rs` 新增 `verify_session_db_readable`，经 `pony-agent-core::agent::verify_session_db_readable` 再导出供 `crates/pony-cli/src/main.rs` 调用，从 `crates/pony-cli/Cargo.toml` 移除 `rusqlite`；
3. 在 `crates/pony-agent-core/src/agent/updater.rs` 新增 `ReleaseCheckOutcome` 与 `perform_release_check`，`crates/pony-tui/src/tui.rs` 通过 `pub use ... as UpdateCheckOutcome` 与薄委托调用复用，从 `crates/pony-tui/Cargo.toml` 移除 `reqwest`；
4. 从 `scripts/check-crate-layering.mjs` 的 `TEMPORARY_EXEMPTIONS` 摘除上述 3 条豁免，仅保留 L1 `pony-observability::rusqlite`（波次 2）。

## Alternatives considered

- **方案 A：先落地波次 1（本决策），波次 2 独立 PR 推进**。改动面小（8 文件），立刻移除 3 个跨层重依赖并收紧分层门禁，零破坏公开签名。
- **方案 B：把波次 1 与波次 2（`pony-observability` 13 个调用文件迁移）捆绑在同一提交**。落选：单 PR 跨 L1/L2/L3/L4/L5 全部层级，评审与回滚半径过大。

## Consequences

- **正向**：`pony-tools`、`pony-cli` 不再依赖 `rusqlite`；`pony-tui` 不再依赖 `reqwest`；`scripts/check-crate-layering.mjs` 临时豁免由 4 条降至 1 条。
- **验证**：`cargo check -p pony-tools -p pony-storage -p pony-agent-core -p pony-cli -p pony-tui --all-targets`、`cargo test -p pony-agent-core --lib updater`（17 passed）、`cargo test -p pony-storage --lib sqlite_inspect`（1 passed）、`rust:lint` / `rust:lint:tui` / `rust:lint:cli`（0 新增债）、`size:check`、`layering:check`、`ci-verify.sh` 全绿。
