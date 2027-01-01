# Agent Note: MCP 渐进式披露、Streamable-HTTP 统一传输、按需懒连接与宿主自动装配

Status: implemented

- **关联 PR**：`#413`（分支 `feat/mcp-progressive-disclosure`）
- **相关记录**：
  - `docs/contracts/mcp-config.v1.schema.json`（MCP 配置 v1 契约，扩展 Streamable-HTTP 与渐进式披露字段）
  - `docs/architecture/tool-runtime-descriptor-registry.md`（工具描述符注册表与 `tool_search` 延迟提升契约）

## Problem

在 MCP 客户端进入多 server、数十至上百工具规模后，原有实现存在四类结构性缺口：

1. **工具 schema 全量前置注入导致上下文膨胀与 KV-Cache 抖动**：所有已连接 MCP server 的完整 `inputSchema` 在首轮全部进入系统工具列表，单 server 超过 15 个工具或总工具数超过 25 个时显著挤占推理预算。
2. **远程 Streamable-HTTP 传输未与配置主链统一**：`mcp-config-v1` 早期仅允许 `stdio` 并在遇到 `url` 时拒绝，导致已有 `StreamableHttpMcpClient` 无法经统一 `McpToolChannel`、健康快照、重连与审批链装配。
3. **启动期全量建连与静态工具面**：启动即拉起所有 MCP server 子进程/网络会话，缺少 `lazy` 零启动副作用路径；服务端发出 `notifications/tools/list_changed` 或发生瞬时断连时无法动态刷新与安全重连，且 `McpResourceSurface` 未接线到真实通道。
4. **宿主入口缺少开箱即用的受控装配**：CLI `serve` 与 TUI 启动未接入 `HostControlPlaneBuilder::with_mcp_sources`，导致生产宿主无法按统一 fail-soft 与信任门控加载 MCP。

## Decision

在 `pony-tools`、`pony-agent-core`、`pony-acp`、`pony-cli`、`pony-tui` 统一落地以下契约与实现：

1. **分级渐进式披露与阈值（`toolLoading`）**：
   - `mcpServers.<id>` 新增可选字段 `toolLoading`：`auto`（默认）、`eager`、`on-demand`。
   - `auto` 模式下，单 server 工具数 `> 15`（`AUTO_DEFER_SERVER_TOOL_THRESHOLD`）或所有已连接 server 总工具数 `> 25`（`AUTO_DEFER_TOTAL_TOOL_THRESHOLD`）时自动降级为 `Deferred`；`on-demand` 强制延迟；`eager` 强制前置。
   - 延迟 server 仅向系统提示词前缀注入紧凑的 server 级目录（server id、截断后 description、工具数或 `lazy; connect on demand`），不含单工具 `inputSchema`，且按 `ExecutionPolicy` 过滤。
2. **`tool_search` 延迟提升、单实例隔离与预算守卫**：
   - `tool_search` 新增可选参数 `serverId`（或 `server_id`）、`select`（精确工具名数组）、`loadAll`（或 `load_all`），返回体新增 `elevatedCount` 与 `loadAllRefusedReason`。
   - `loadAll: true` 受 `MAX_LOAD_ALL_SERVER_TOOLS = 10` 硬守卫，超出时拒绝批量提升并返回 `loadAllRefusedReason` 引导模型使用 `query` 或 `select`。
   - 提升集合维护在 `AgentRuntime` 实例级状态中，不污染全局通道或子 Agent；MCP 工具面与 `tool_search` 延迟检索共用单一准入谓词 `AgentRuntime::is_mcp_overlay_allowed(harness_mode)`（同时要求 `!harness_mode.is_minimal()` 与挂载 `mcp_overlay`），且提升前严格过 `ExecutionPolicy` 与 `ToolSurfacePolicy`。
3. **Streamable-HTTP 统一传输、安全边界与动态刷新**：
   - `mcpServers.<id>` 支持 `transport: "streamable-http"`（或显式提供 `url`）、`headers`（仅允许 `${env:PONY_MCP_*}` 间接引用，禁止 `host` / `content-length` / `transfer-encoding` 及 CRLF 注入，URL 禁止 userinfo 凭据且 `Debug` 输出脱敏 query 参数与 header 值）、`timeoutMs`（clamp 至合法区间）、`description`（覆盖远端 `InitializeResult.instructions`，UTF-8 字符边界安全截断至 32 KiB）。
   - `McpClient` 协商支持 `2024-11-05` 与 `2025-03-26`，`tools/list` / `resources/list` 支持分页游标（上限 32 页、单 server 256 工具、单 schema 64 KiB），`take_tools_list_changed()` 排空通道时对 `pending` 沿用超出 32 条淘汰最旧无主响应的有界策略，防止通知刷新永久卡死。
   - 统一提供退避重连（仅对可信只读工具透明重试，写工具 fail-closed 防非幂等重复执行）及真实 `McpResourceSurface` 接线。
4. **按需懒连接（`connectMode: "lazy"`）与宿主启动自动加载**：
   - `mcpServers.<id>` 新增可选字段 `connectMode`：`eager`（默认）或 `lazy`（启动零建连、零子进程/网络副作用，首次 `tool_search` 或显式调用时按策略守卫唤醒；`ReadOnly` 策略下禁止唤醒不可信 lazy server）。
   - `HostControlPlaneBuilder::with_mcp_sources(workspace_root)` 在 CLI `serve` 与 TUI 启动时 fail-soft 自动装载 MCP；工作区级 `<workspace>/.mcp.json` 继续受 `PONY_MCP_TRUST_WORKSPACE` 供应链信任门控（默认关闭，仅用户显式启用时加载）。
5. **`pony-acp` inherit 语义收窄**：
   - ACP 子进程继承配置时仅透传 `stdio` MCP server，显式跳过 `streamable-http` server，避免将带私有网关凭据头的远程 HTTP 配置隐式外传给外部 ACP 代理。

## Alternatives considered

- **始终全量加载所有 MCP 工具 schema，不做渐进式披露**：落选。多 server 场景下系统工具定义轻易突破数万 token，显著抬高首 token 延迟并挤占有效工作上下文，且无法支持上百工具的 MCP 生态。
- **把 `tool_search` 提升状态写入全局 `McpToolChannel` 而非 `AgentRuntime` 实例**：落选。全局提升会导致不同权限策略（如 `ReadOnly` 主会话与受限子 Agent）之间发生工具面串扰，破坏多租户与最小权限隔离。
- **在 `pony-acp` inherit 中将 Streamable-HTTP header 明文序列化透传给外部 ACP 进程**：落选。外部 ACP 代理属于独立信任边界，透传已展开的鉴权 header 会造成凭据泄露面扩大；收窄为 stdio-only 保持最小暴露。
- **对 `take_tools_list_changed()` 在 `pending` 满 32 条时直接 `break` 停止排空**：落选。已超时放弃的请求 id 永不再被 `request()` 消费，无主响应累积满 32 条后会永久锁死通知排空，导致动态工具刷新静默失效；沿用有界淘汰最旧条目兼顾内存上界与自愈能力。
