# Agent Note: Workspace 跨层依赖收口、L5 宿主 IO 归位与分层白名单门禁

Status: implemented

## Problem

在 [2026-11-25-build-test-layering-and-workspace-crate-split.md](./2026-11-25-build-test-layering-and-workspace-crate-split.md) 完成 6 层 11-crate 拆分后，各层 `Cargo.toml` 与源码中存在四处跨层依赖倒置与死依赖残留：

1. L5 `pony-tui`（`crates/pony-tui/src/tui.rs`）自建 `reqwest::Client` 重复实现更新检查；
2. L5 `pony-cli`（`crates/pony-cli/src/main.rs`）直开 SQLite 绕过 `pony-storage`；
3. L3 `pony-tools/Cargo.toml` 残留零源码引用的 `rusqlite(bundled)` 死依赖；
4. L1 `pony-observability` 持有 `usage_ledger.rs` 与 `frontend_diagnostics.rs` 两个 SQLite 模块，迫使 L2 `pony-storage` 把 `&rusqlite::Connection` 倒灌进 L1，并让 `pony-provider` 等上层传递依赖 `rusqlite(bundled)`。

## Decision

按**方案 A（两波次小 PR）**全量收敛四处跨层依赖并上线机械依赖白名单门禁：

1. **门禁先行**（PR #123）：新增 `scripts/check-crate-layering.mjs` 与 `scripts/check-crate-layering.spec.mjs` 接入 `npm run verify`，强制登记全部 11 个 workspace 成员并拦截新增跨层依赖。
2. **波次 1**（PR #124，参见 [2026-11-29-crate-layering-wave1-host-io.md](./2026-11-29-crate-layering-wave1-host-io.md)）：删除 `pony-tools` 死挂 `rusqlite`；新增 `pony-storage::sqlite_inspect::verify_session_db_readable` 收口 `pony-cli` 并移除 `rusqlite`；将 `pony-tui` 更新检查收敛至 `pony-agent-core::agent::updater::perform_release_check` 并移除 `reqwest`。
3. **波次 2（本提交）**：将 `usage_ledger.rs` 与 `frontend_diagnostics.rs` 经 `git mv` 从 `crates/pony-observability/src/` 迁入 `crates/pony-storage/src/`，从 `crates/pony-observability/Cargo.toml` 移除 `rusqlite(bundled)`，`pony-agent-core::agent` 再导出路径保持零破坏，同步对表 4 份 `scripts/clippy-baseline*.json` 中的文件路径，并清空 `scripts/check-crate-layering.mjs` 的最后 1 条临时豁免。

## Alternatives considered

- **方案 A：全量收口两波落地 + 机械白名单门禁（本决策）**。彻底恢复 6 层单向依赖，摘除全部 4 条临时豁免，`pony-observability` 与 `pony-provider` 不再耦合 SQLite，对外符号路径零破坏。
- **方案 B：仅做波次 1，永久特批 L1 `pony-observability` 保留 `rusqlite`**。落选：L1 被全树依赖，留着 `rusqlite(bundled)` 会造成长期传递编译负担与 L2→L1 反向灌连接倒置。
- **方案 C：维持现状仅靠文档约定**。落选：违背常载命约第 2 条，无法防止多 Agent 并发开发下的跨层依赖回流。

## Consequences

- **正向**：`scripts/check-crate-layering.mjs` 临时豁免归零（11 成员 / 0 违规 / 0 豁免）；`pony-observability`、`pony-tools`、`pony-cli` 均移除 `rusqlite`，`pony-tui` 移除 `reqwest`；`B1795916673521` 完整闭环。
- **验证**：7-crate `cargo check --all-targets`、`cargo test -p pony-storage --lib usage_ledger`（8 passed）、`frontend_diagnostics`（3 passed）、`rust:lint` / `rust:lint:tui` / `rust:lint:cli`（0 新增债）、`layering:check`、`size:check`、`ci-verify.sh`、`backlog-gate.sh`、`node scripts/observability/gate.mjs` 全绿。
