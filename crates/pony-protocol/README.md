# pony-protocol（L0 契约层）

全仓**唯一的共享类型与常量契约**：桌面端、TUI、CLI、存储与工具层都从这里取类型，因此本 crate 必须保持
无 IO、无运行时依赖（`scripts/check-crate-layering.mjs` 登记为 L0，禁止 `reqwest` / `rusqlite`，
禁止 tokio 的 `rt` / `rt-multi-thread` / `full` 特性）。

## 配置与语义（Configuration & Semantics）

- 纯类型 + 常量 + 纯函数：serde 结构（`tool_contract` / `turn_event` / `control_types` / `provider_types`）、
  预算与限流常量（`budget`、`constants`）、错误码（`error_code`）、路径归一（`path_auth`、`sqlite_paths`）。
- 关键默认值集中在 `src/constants.rs`：`DEFAULT_RUN_TIMEOUT_MS = 120_000`、`DEFAULT_TOOL_TIMEOUT_MS = 10_000`、
  `MAX_FULL_READ_BYTES = 120_000`、`DEFAULT_MAX_OUTPUT_BYTES = 512 KiB`、`SUBAGENT_MAX_CONCURRENT_CEILING = 8`。
  改这些值等于改全仓行为，必须带 ADR。
- `test-support` feature 只由 `pony-test-support` 传递启用（把数据目录隔离到临时目录），生产构建永不开启。

## 限制与边界（Limitations）

- **不许放业务逻辑**：本 crate 只描述「数据长什么样」，编排与副作用归上层 crate。
- 新增依赖先看分层门：任何网络 / 数据库 / 异步运行时的引入都会被 `npm run layering:check` 判红。
- 类型改动是跨 crate 契约变更：改字段即需同提交更新消费方与 `src/types/`（前端 TS 镜像）。

## 验证

- `npm run rust:lint:protocol`（clippy 棘轮，基线 `scripts/clippy-baseline-protocol.json`）
- `npm run layering:check`（L0 依赖白名单）
