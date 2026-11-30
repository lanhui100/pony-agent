# pony-acp（L3 ACP 客户端层）

ACP（Agent Client Protocol）客户端协议层 —— Pony 作为 ACP **Client** 驱动外部 agent。
分层真源：`docs/architecture/acp-client-integration.md` §3。

## 配置与语义（Configuration & Semantics）

- `protocol`：ACP v1 类型（serde，camelCase；`protocolVersion` 为整数 `1`）。
- `transport`：stdio 双向 JSON-RPC 2.0（出站请求/通知、入站请求分发、stderr 环形缓冲）。
- `config`：外部 agent 清单（`AcpAgentSpec`），独立文件，不改 provider schema。
- `client`：单条会话的协议编排（initialize / session/new / prompt / cancel）。
- `session`：会话驱动 + update 映射 + stopReason 归约 + ask_control 往返。
- `handlers`：反向请求宿主实现骨架（`WorkspaceFsHandler` / `ManagedTerminalHandler`）。
- `registry` / `result` / `delegate_events` / `process_tree`：agent 注册表、结果归一、委派事件、子进程树回收。

## 限制与边界（Limitations）

- 旧的 `server`（agent 侧草稿，协议方向与 v1 相反）**已删除**，不要按它写新代码。
- `handlers` 仍是签名骨架（函数体 `unimplemented!()`），由 executor 落地；调用前先确认已实现。
- 不允许 `rusqlite` / `tauri`（L3 分层门）；子进程一律经 `process_tree` 回收，避免僵尸进程。
- 外部 agent 是不可信对端：入站请求必须按能力白名单分发，不默认放行文件写与终端执行。

## 验证

- `npm run rust:lint:acp`（基线 `scripts/clippy-baseline-acp.json`）
- 契约矩阵历史见 `.dev-team/contract-matrix-acp-*.md`
