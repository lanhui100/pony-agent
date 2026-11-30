# pony-storage（L2 持久化层）

本地持久化**单点**：会话、目标（goal）与租约、花费预算、Todo、trace、审批与问答存档、使用量治理，
统一落在 SQLite（`rusqlite`，bundled 编译）。

## 配置与语义（Configuration & Semantics）

- `sqlite_session` / `session`：会话主存储；`sqlite_paths::data_dir_override` 是**唯一**的数据目录覆盖入口
  （测试经 `pony-protocol/test-support` 注入临时目录，生产走平台默认目录）。
- `goal` / `goal_command` / `goal_lease` / `goal_wrapup`：目标状态机与租约——租约-状态互斥由 `backlog-gate` 之外的
  运行期断言保证，孤儿租约要靠恢复流程清理。
- `ask_persistence`：Ask 面板的问答持久化（含未落地答案）。
- `cost_budget` / `usage_ledger` / `usage_governance`：花费与额度的账本面。
- `trace_persistence` / `projection` / `retry_projection`：trace 与前端投影的落盘与重放。

## 限制与边界（Limitations）

- 不允许 `reqwest` / `tauri`（L2 分层门）：本层不发起网络请求、不依赖 GUI。
- 迁移：schema 变更须可重入（幂等 `CREATE IF NOT EXISTS` + 显式 `ALTER`），禁止破坏性重建——用户数据是唯一不可再生资产。
- 本层不判业务合法性（如目标是否该结束），只保证事务与一致性；状态机判据在 `pony-agent-core`。

## 验证

- `npm run rust:lint:storage`（基线 `scripts/clippy-baseline-storage.json`）
- `npm run cargo:test:regression`（含 `session_storage_suite`）
