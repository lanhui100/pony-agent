# Agent Note: Workspace 跨层依赖收口、L5 宿主 IO 归位与分层白名单门禁

Status: proposed

> **人工已批准（2026-11-28）**：按**方案 A + 两波次小 PR**落地（波次 1：删 `pony-tools` 死挂 `rusqlite`、收口 `pony-tui` 更新检查与 `pony-cli` 直开 SQLite + 上线 `check-crate-layering.mjs` 对 L1 暂挂工单豁免；波次 2：将 `pony-observability` 的 `usage_ledger`/`frontend_diagnostics` SQL 层迁入 `pony-storage` 并摘除 L1 `rusqlite` 与临时豁免）。落地进度见 `backlog:B1795916673521` / `backlog:B1795916674120`。
> 本文件**仍留在 `proposed/`**直到代码在同一提交里落地——批准 ≠ 实现，提前迁 `implemented/` 即假闭环。

## Problem

在 [2026-11-25-build-test-layering-and-workspace-crate-split.md](../../implemented/architecture/2026-11-25-build-test-layering-and-workspace-crate-split.md) 完成 6 层 11-crate 拆分后，各层 `Cargo.toml` 与源码中仍存在四处明显的跨层依赖倒置与死依赖残留，削弱了分层隔离收益：

1. **L5 `pony-tui` 越层自建 HTTP 客户端并重复实现更新检查**：`crates/pony-tui/src/tui.rs:766-790`（`perform_update_check`）在 UI crate 内直接构造 `reqwest::Client::builder()` 访问 GitHub Releases API 与 S3 回退，与 `crates/pony-agent-core/src/agent/updater.rs:771-785` 构成平行实现，并迫使 `crates/pony-tui/Cargo.toml` 直接依赖 `reqwest`。
2. **L5 `pony-cli` 越层直开 SQLite**：`crates/pony-cli/src/main.rs:1920` 直接调用 `rusqlite::Connection::open_with_flags(..., SQLITE_OPEN_READ_ONLY)` 读取会话数据库，绕过 `pony-storage` 抽象边界。
3. **L3 `pony-tools` 残留死依赖 `rusqlite(bundled)`**：`crates/pony-tools/Cargo.toml:25` 声明 `rusqlite = { version = "0.31", features = ["bundled"] }`，但全 `crates/pony-tools/src/` 源码对 `rusqlite` 命中数为 **0**，纯属拆包遗留的 C 编译负担。
4. **L1 `pony-observability` 反向内嵌 SQLite DDL/DML**：`crates/pony-observability/src/usage_ledger.rs:12` 与 `frontend_diagnostics.rs:1` 直接依赖 `rusqlite(bundled)` 建表与查询，使 L1 可观测性底座强绑定具体存储引擎。

此外，仓库尚无静态依赖边界门禁防止未来 PR 重新引入跨层 `Cargo.toml` 依赖。

## Proposal

在人工拍板后，按以下四步收敛跨层依赖并建立机械守护（与 [2026-11-28-protocol-decouple-and-bridge-inversion.md](./2026-11-28-protocol-decouple-and-bridge-inversion.md) 互补，不重叠其 L0 `OnceLock` 范围）：

1. **立删 `pony-tools` 死依赖**：移除 `crates/pony-tools/Cargo.toml:25` 的 `rusqlite` 声明并同步 `Cargo.lock`。
2. **收口 `pony-tui` 更新检查至 `pony-agent-core::agent::updater`**：将 `tui.rs:766-790` 的更新检查改为调用 `pony-agent-core` 统一更新检查接口，随后从 `crates/pony-tui/Cargo.toml` 移除 `reqwest`。
3. **收口 `pony-cli` 只读查询至 `pony-storage`**：在 `pony-storage` 暴露最小只读检查 helper，替换 `crates/pony-cli/src/main.rs:1920` 的直接 `rusqlite` 打开，从 `crates/pony-cli/Cargo.toml` 移除 `rusqlite`。
4. **裁决 L1 `pony-observability` 的 SQLite 归属并新增分层门禁**：请人类二选一拍板「方案 A：把 `usage_ledger`/`frontend_diagnostics` 的 SQLite 实现迁至 `pony-storage`，L1 仅留 sink trait」或「方案 B：允许 L1 保留 `rusqlite` 但显式写入白名单」；随后新增 `scripts/check-crate-layering.mjs` 接入 `npm run verify`，机械校验每个 workspace crate 的 `Cargo.toml` 依赖白名单（L0 禁 `tokio/rt`，L3 `pony-tools` 禁 `rusqlite`，L5 `pony-tui`/`pony-cli` 禁 `reqwest`/`rusqlite`）。

## Alternatives considered

- **方案 A：全量收口（删 `pony-tools` 死依赖 + TUI/CLI 归位 + `pony-observability` SQLite 迁 `pony-storage` + 依赖白名单门禁，推荐）**。彻底恢复 6 层单向依赖与单源更新/存储实现，显著降低叶子 crate 编译体积；代价是 `pony-observability` 需拆出 2 个 trait 适配层。
- **方案 B：仅修前三项（`pony-tools`、`pony-tui`、`pony-cli`）并加白名单门禁，L1 `pony-observability` 暂保留 `rusqlite` 特批**。改动面小、风险极低，可先快速止血；但 L1 可观测性仍携带 `bundled` SQLite 依赖。
- **方案 C：维持现状，仅在文档提醒不新增跨层依赖**。落选：违背常载命约第 2 条，口头约定在多 Agent 并发开发下无法阻止依赖回流。

## Acceptance criteria

1. `crates/pony-tools/Cargo.toml`、`crates/pony-cli/Cargo.toml` 无 `rusqlite` 依赖；`crates/pony-tui/Cargo.toml` 无 `reqwest` 依赖。
2. `crates/pony-tui/src/tui.rs` 不再直接构造 `reqwest::Client`，统一复用 `pony-agent-core::agent::updater`。
3. 新增 `scripts/check-crate-layering.mjs` 及其负样本自检接入 `npm run verify`，违规跨层依赖返回非零退出码。
4. `npm run cargo:check:shared`、`npm run test:l3` 与 `npm run rust:lint` 全绿。

## Risks

- `pony-tui` 更新检查切换至 `updater.rs` 时需核对 5s 超时与 GitHub/S3 回退文案是否与现有 TUI 单元测试断言一致。
- 若采纳方案 A 迁移 `usage_ledger`/`frontend_diagnostics`，需同步更新 `docs/observability.yaml` 中的模块路径并确保 `sessions.db` 表结构与现有查询零回归。
