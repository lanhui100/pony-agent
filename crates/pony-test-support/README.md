# pony-test-support（TEST 层共享夹具）

工作区各 crate 集成测试复用的夹具与内存桩。存在理由是**编译期隔离**：`pony-agent-core` 若用
dev-dependency 自引用 `test-support` 特性会触发二次编译，故把共享夹具提成独立 crate。

## 配置与语义（Configuration & Semantics）

- `env_lock()`：进程环境 / 全局 OTel 状态的用例互斥锁——同一测试二进制内改环境的用例必须拿它。
- 依赖 `pony-protocol` 的 `test-support` feature，该 feature 把数据目录隔离到临时目录；
  **生产构建永不启用**（真源 `.agents/notes/implemented/bug-fix/2026-11-26-test-support-default-data-dir-isolation.md`）。
- 消费者：`pony-agent-core` / `pony-cli` / `pony-tools` / `pony-tui` 的 dev-dependencies。

## 限制与边界（Limitations）

- 分层登记为 `TEST`：不得被任何生产代码路径依赖（`scripts/check-crate-layering.mjs` 校验）。
- 本 crate 自身无测试（`src_files=1`、无 `#[cfg(test)]`）：它是被测对象的**脚手架**，正确性靠消费方用例体现。
- 夹具只提供隔离与确定性，不提供断言封装——断言留在各 crate 的测试里，避免把判据搬进夹具。

## 验证

- `npm run layering:check`（TEST 层不被生产依赖）
- `npm run cargo:test:shared`（消费方测试全绿即夹具可用）
