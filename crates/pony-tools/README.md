# pony-tools（L3 工具执行层）

智能体可调用工具的**实现与治理面**：调度器、策略评估、沙箱执行、MCP、LSP、作业（jobs）、搜索、补丁与终端。

## 配置与语义（Configuration & Semantics）

- `dispatcher` / `dispatcher_composites`：工具注册与分发；工具定义来自 `pony_protocol::tool_contract`。
- `governed_executor`：策略评估器（`GovernedPolicyEvaluator` / `LegacyCompatiblePolicyEvaluator`）与
  `build_governed_executor*` 构造器——**一切外部命令都必须经此**，权限档位（`read_only` 等）在此收敛。
- `path_permission`：路径授权（`AuthorizeStore`），与 `pony-protocol::path_auth` 的归一规则配套。
- `sandbox` / `process` / `terminal` / `execution_control`：进程与沙箱边界；命令不拼接 shell 字符串。
- `mcp_client` / `mcp_config` / `mcp_resources` / `lsp` / `jobs` / `web_access` / `search` / `git_search` /
  `patch` / `attachment_import` / `document_conversion` / `image_artifact`：各类具体工具后端。
- `plan_mode` / `exit_plan_mode` / `ask_control` / `stop_escalation`：与交互式审批、计划模式、停止升级相关的控制面。

## 限制与边界（Limitations）

- 不允许 `rusqlite` / `tauri`（L3 分层门）：持久化走 `pony-storage`，GUI 走 `src-tauri`。
- 工具**只做被要求的事**：不做「顺手」的批量删除、不绕过 `governed_executor` 直接 `Command::new`。
- 沙箱不是安全边界（同机用户态）：真正的隔离靠权限档位 + 白名单 + 用户确认，沙箱只提高误操作成本。
- 工具输出可能被截断（`DEFAULT_MAX_OUTPUT_BYTES`）：需要全量的场景显式分页读取。

## 验证

- `npm run rust:lint:tools`（基线 `scripts/clippy-baseline-tools.json`）
- `npm run layering:check`（L3 依赖白名单）
