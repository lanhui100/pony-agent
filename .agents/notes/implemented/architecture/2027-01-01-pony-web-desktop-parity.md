# Agent Note: `pony web` 与桌面端全链路能力对齐与四层验证门禁

Status: implemented

## Problem

1. **Web 模式与桌面端 RPC 契约存在大面积断层**：改造前，前端 `src/` 共调用 85 个 `safeInvoke` 命令，而 `pony web`（`crates/pony-cli/src/web_rpc.rs`）仅映射了 43 个（另 5 个为 `DESKTOP_ONLY_COMMANDS` 返回 `501`），剩余 **37 个命令返回 `404 unknown_rpc_command`**——包括主聊天流式执行链路（`resolve_graph_run_submission_plan`、`start_graph_run_stream`、`continue_graph_run_stream`、`resume_graph_run_stream`、`graph_resume_ask`、`ask_lifecycle_state`）、三态协作模式（`collaboration_mode_get/set`）、Plan/Goal/Jobs/Team/History/Attachment/Provider/Governance/Frontend Diagnostics 等核心命令。
2. **实时事件通道在 Web 模式下存在链路缺口**：
   - `pony web` 缺少 `TurnEventSink` 桥接，`turn:*` 与 `turn:retry` 无法进入 `HostControlPlane::event_bus()`；
   - `goal://changed`、`goal://round`、`goal://cleared`、`goal://rounds_stopped` 未注册 observer 桥接到 `event_bus()`；
   - 前端 `src/stores/runtime/orchestration.ts` 在切换/新建/初始化会话时未调用 `reconnectWebEvents(sessionId)`，导致 SSE 仍绑定在旧会话；
   - `web_ws.rs` 实时事件转发未把已发送的 `event_id` 写入 `seen_ids`/`seen_order`，重连补发可能产生重复事件。
3. **启动参数与宿主环境差异**：`pony web` 缺少独立 `--data-dir` 参数，且未向 `AgentRuntimeBuilder` 传递 `workspace_root`、未启用 `.with_default_lease_persistence()` 与 `.with_local_plugins()`；前端 `useTraceProjection.ts` 与 `frontend-flight-recorder.ts` 存在未保护的 `navigator.clipboard` 与裸 `window.__TAURI__` 判断。

## Decision

在**零破坏桌面端 Tauri 与既有 `pony serve` 硬化边界（PR #415）**的前提下，补齐 `pony web` 全链路能力并建立永久化四层验证门禁：

1. **模块化补齐全部 37 个缺失 RPC（85/85 静态契约闭环）**：
   - 新增 `crates/pony-cli/src/web_rpc_stream.rs`：实现 `WebTurnEventSink`（将 `TurnStreamEvent` 与 `turn:retry` 桥接到 `HostControlPlane::event_bus()`）与 `SinkCleanupGuard`（在 `prepare_*` 之后、`tokio::spawn` 之前同步注册 sink 并在退出/panic 时反注册），补齐流式图执行、`graph_resume_ask`、`ask_lifecycle_state`、`collaboration_mode_get/set`。
   - 新增 `crates/pony-cli/src/web_rpc_domain.rs`：补齐 Plan、Goal、Jobs、Team、History、Attachment、Provider、Capability、Usage Governance 与 Frontend Diagnostics 共 29 个领域 RPC，并保持 `get_service_api_key` 掩码返回与桌面端一致。
   - 在 `crates/pony-cli/src/web_rpc.rs` 中将 `team_drain_settlements` 返回形状对齐桌面端 `{ notices, message, displayText, needsWakeup }`，并将高危/写敏感命令（`get_service_api_key`、`set_service_api_key`、`save_delegation_pool`、`fetch_provider_models`、`collaboration_mode_set`、`job_kill`、`team_interrupt_agent`、`import_attachment`、`export_frontend_trace_json`、`export_frontend_trace_chrome_trace`）纳入 `ADMIN_ONLY_COMMANDS` 阻止 `Device` 凭据越权；对 `fetch_provider_models` 强制校验 `http/https` 且回退使用服务端存储密钥时校验 `baseUrl` origin 与已配置 Provider 一致，防 SSRF 与密钥外泄。
2. **补齐实时事件桥接、会话切换重连与运行时装配**：
   - `crates/pony-cli/src/web_cli.rs` 新增 `--data-dir` 参数，向 `AgentRuntimeBuilder` 透传 `workspace_root`，开启 `.with_default_lease_persistence()` 与 `.with_local_plugins()`，并注册 `install_web_goal_event_observer` 桥接 Goal 实时事件。
   - `crates/pony-cli/src/web_ws.rs` 在转发实时事件时维护 `WS_SEEN_IDS_CAP` 有界去重窗口。
   - `src/stores/runtime/orchestration.ts` 在会话切换/新建/初始化时调用 `reconnectWebEvents(sessionId)`，`src/lib/webTransport.ts` 引入 `connectingSseSessionId` 消除票据请求在飞时的重复重连竞态，`useTraceProjection.ts` 与 `frontend-flight-recorder.ts` 兼容纯 HTTP Web 环境。
3. **永久化四层验证门禁**：
   - 新增 `crates/pony-cli/tests/p4_f_web_desktop_parity.rs`（L1 静态全量 `safeInvoke` 扫描 + L2 后端 RPC/RBAC/CLI 集成测试）与 `src/stores/__tests__/webDesktopParity.spec.ts`（L3 前端重连与兼容单测），配合真实 `pony web` 二进制黑盒冒烟（L4）防止未来新增桌面命令遗漏 Web 映射。

## Alternatives considered

1. **在前端为 Web 模式维护一套独立于桌面端的精简 UI 或跳过缺失 RPC**：否决。会造成桌面与 Web 长期双轨分叉、维护成本翻倍，且违背 `pony web` 复用同一份 `dist/` 前端产物的初衷。
2. **通过动态代理直接把所有 HTTP RPC 反射转发给 Tauri 命令层**：否决。`pony-cli` 不能依赖 Tauri 运行时（`src-tauri`），且 Web 暴露在 HTTP/SSE/WS 边界，必须显式维护 `ADMIN_ONLY_COMMANDS` RBAC 与 SSRF/路径边界防线。
3. **将 `fetch_provider_models` 留给 Device 凭据调用或允许任意 `baseUrl` 回退已存密钥**：否决。独立安全审查指出这会导致持 Device 令牌的客户端将服务端存储的 Provider API Key 外泄到受控 URL，必须同时纳入 `ADMIN_ONLY_COMMANDS` 并强制 origin 匹配。

## Consequences

- 正面：`pony web` 启动后可运行与桌面端一致的完整前端工作台（流式对话、三态协作模式、Goal/Plan/Team/Jobs/History/Diagnostics 全部打通），并由 `p4_f_web_desktop_parity` 静态扫描门禁保证后续新增前端 `safeInvoke` 命令不会静默遗漏 Web 后端实现。
- 代价：Web 模式仍保留 5 个操作系统原生命令为 `501 unsupported_in_web`（文件对话框/系统打开等），前端继续通过 `isTauriAvailable()` / Web 文件上传降级处理；Device 令牌无法修改协作模式或拉取/导出敏感配置，仅 Owner 令牌拥有完整管理权限。
- 机械门禁覆盖：`npm run adr:check`、`npm run backlog:gate`、`npm run size:check`、`npm run frontend:layering:check`、`npm run secrets:check:all`、`npm run build`、`cargo test -p pony-cli --test p4_f_web_desktop_parity`、`vitest`。
