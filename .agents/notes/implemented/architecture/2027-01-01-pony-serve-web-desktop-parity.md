# Agent Note: `pony serve --web` 静态面复用、安全边界与 RPC CAS Fail-Closed 契约

Status: implemented

## Problem

1. **`pony serve` 缺少 Web 静态工作台启动能力**：既有的 `2027-01-01-pony-web-desktop-parity.md` 仅补齐了独立子命令 `pony web`，而 `pony serve` 无法直接托管 `dist/` 前端静态产物，也未装配 `.with_default_lease_persistence()`、`.with_local_plugins()`、`.with_mcp_sources(...)` 及 Goal/Subagent 实时事件桥接，导致 `pony serve` 无法作为桌面端等价的 Web 工作台入口。
2. **Web 会话持久化目录污染与事件链路缺口**：`pony web` 未传 `--data-dir` 时会回退到 `--workspace`，把 `serve-sessions.db` 写入用户项目仓库；同时 `pony web` 与 `pony serve` 均缺少 `install_web_subagent_event_observer` 与 `.with_mcp_sources(...)`，子智能体流式增量与项目级 MCP 配置无法同步到 Web 端。
3. **Ask / 审批 RPC 缺少版本参数时静默降级**：`crates/pony-cli/src/web_rpc.rs` 对 `ask_answer`、`ask_cancel`、`control_approve_request` 缺失 `expected_version` / `version` 时使用 `.unwrap_or(1)` 静默回退，绕过了 CAS 并发防线；同时 `map_core_error` 未保留 `ask_*` 领域错误码，导致前端无法识别陈旧 Ask 竞争；`stop_turn` 丢弃了 `stopReason`。
4. **前端 Web 认证切换与可观测性区分不足**：`HomeSessionSidebar.vue` 在 `setup()` 阶段一次性求值 `isTauriAvailable()`，Web 端异步交换 Launch Token 认证完成后侧栏不会响应刷新；`telemetry.ts` 与 `frontend-flight-recorder.ts` 未区分桌面 Tauri 与纯 HTTP Web 运行态。

## Decision

在**完全复用 `HttpServerConfig` 与既有 PR #415 安全防线**的前提下，为 `pony serve` 引入 `--web` 模式并收紧 RPC CAS 边界：

1. **`pony serve --web` 与 `pony web` 的职责分工及 `HttpServerConfig` 复用**：
   - `pony serve` 定位为通用控制面服务入口：默认仅暴露 HTTP/SSE/WS/RPC 控制面（不托管静态前端，零额外攻击面）；显式传入 `--web`（或 `--web-dir <dir>`）时启用与 `pony web` 完全一致的 `WebStaticRoot` 静态托管与运行时装配（`HostControlPlaneBuilder` 启用 lease 持久化、本地插件、MCP 来源，注册 Goal/Subagent 事件桥接）。
   - `pony web` 继续作为面向交互式用户的快捷入口（默认启用静态托管与自动打开浏览器）。两条路径共享同一 `HttpServerConfig` 校验与 `HttpControlPlaneServer::bind` 实现，避免静态托管、鉴权、TLS、CORS 与事件总线出现双轨漂移。
   - `pony web` 的 `resolve_web_data_dir` 仅消费显式 `--data-dir`，不再回退到 `--workspace`，默认写入系统应用数据目录，杜绝 `serve-sessions.db` 污染用户 Git 仓库。
2. **非 loopback + `--web` 时自动生成 Launch Token 打印到 stderr 的安全取舍**：
   - 纯 HTTP 控制面模式（`pony serve` 未启用 `--web`）完全保留原有硬化契约：绑定非 loopback 地址时未显式提供 `--token` 将在 `HttpServerConfig::validate()` 阶段 fail-closed 拒绝启动。
   - 启用 `--web` 且未显式提供 `--token` 时，与 `pony web` 对齐，自动生成高熵随机 Launch Token，作为 `bearer_token` 注入 `HttpServerConfig`，并仅通过本地 `stderr` 输出带 `#token=...` 片段的启动 URL（URL fragment 不随 HTTP 请求发送给服务端或代理日志，且前端交换短期票据后会立即清除 fragment）。这样即使在容器/远程主机配合 `--host 0.0.0.0 --web` 启动时，也不会出现无鉴权裸奔端口；若需固定凭证或对接反向代理自动化脚本，仍可通过 `--token` 显式覆盖。
3. **`--cors-origin` / `--trust-proxy-proto` / `--tls-cert` + `--tls-key` 的威胁模型与默认拒绝姿态**：
   - `--cors-origin` 默认空列表（严格同源，拒绝跨源凭证请求）；解析器在 CLI 入口即拒绝通配符 `*`、非法 scheme 与含路径/查询的 origin，仅允许精确 `http(s)://host[:port]` 白名单，防止恶意网页利用浏览器 Cookie/凭证发起跨站 RPC。
   - `--trust-proxy-proto` 默认 `false`（不信任 `X-Forwarded-Proto`）；仅当部署在受控 TLS 终结反向代理后显式开启，用于准确判断 Secure Cookie 与对外协议，避免直连客户端伪造转发头降级/绕过传输安全判断。
   - `--tls-cert` 与 `--tls-key` 默认关闭，要求成对提供（单边提供在 CLI 解析阶段即以退出码 2 拒绝），用于在非 loopback 场景下直接启用原生 HTTPS/WSS。
4. **RPC `version` 缺省由 `1` 改为 `400 missing_version` 的兼容性影响**：
   - `ask_answer`、`ask_cancel` 与 `control_approve_request` 改为强制要求显式传入 `expectedVersion` / `expected_version` / `version`，缺失时直接返回 `400 Bad Request`（错误码 `missing_version`），不再静默回退为 `1`。
   - **兼容性影响**：仓内桌面端与 Web 前端（同一 `dist/`）均已透传 `expectedVersion` / `version`，不受影响；但任何依赖旧静默降级语义、未传版本号的外部旧版 HTTP 客户端将从“静默以版本 1 尝试提交”变为明确收到 `400 missing_version`。此变更优先保障分布式多端并发写入下的 CAS 安全性，消除盲写覆盖风险；同时 `map_core_error` 保留 `ask_scope_required` / `ask_not_found` / `ask_version_mismatch` / `ask_state_conflict` / `ask_nonce_mismatch` 领域码，确保前端陈旧态恢复逻辑与桌面端一致。
5. **前端响应式与可观测性对齐**：
   - `HomeSessionSidebar.vue` 改用 `computed` + `subscribeWebAuthState` 监听 Web 认证态变化，并在 `onMounted` 对齐初始态、认证通过后主动触发 `runtimeStore.loadWorkspaces(true)`。
   - `telemetry.ts` 与 `frontend-flight-recorder.ts` 区分 `"tauri"` / `"web"` / `"vue"` 平台并解耦 `tauriAvailable` 与 `persistenceAvailable`。

## Alternatives considered

1. **禁止 `pony serve` 承载 Web 静态面，要求用户统一改用 `pony web`**：否决。运维与容器部署习惯以 `pony serve` 作为统一服务进程入口，在 `pony serve` 上通过显式 `--web` 开关复用同一套 `HttpServerConfig` 与静态托管能力，既保持默认无静态面零扩张，又消除两套命令间的能力断层。
2. **在非 loopback + `--web` 时强制拒绝自动生成 Launch Token（必须手动传 `--token`）**：否决。会破坏 `pony web` 与 `pony serve --web` 在容器/远程开发机一键拉起并生成一次性高熵 Token 的一致性体验；只要未传 `--token` 时强制生成随机高熵 Token 而非放行无鉴权，即可守住“非 loopback 必有鉴权”的安全底线。
3. **继续保留 RPC `version` 缺省回退为 `1` 以兼容未传版本号的旧外部客户端**：否决。静默回退为 `1` 会掩盖客户端漏传版本号的缺陷，在多客户端并发响应 Ask/审批时引入静默覆盖或误判竞争；fail-closed 返回 `400 missing_version` 能第一时间暴露协议调用错误。

## Consequences

- 正面：`pony serve --web` 与 `pony web`、桌面端在静态工作台托管、运行时装配（lease/plugins/MCP）、实时事件桥接（Turn/Goal/Subagent）、Ask/审批 CAS 语义及前端认证响应式上达成一致；新增 `crates/pony-cli/tests/p4_g_serve_web_parity.rs` 与 `tests/HomeSessionSidebar-web-reactivity.spec.ts` 固化回归门禁。
- 代价：未显式传递 `version` / `expectedVersion` 的旧版第三方 HTTP 客户端调用 Ask/审批 RPC 将收到 `400 missing_version`，需按契约补齐版本号参数；`pony serve` CLI 新增 7 个 Web/传输开关需与 `pony web` 同步维护。
- 机械门禁覆盖：`npm run adr:check`、`cargo test -p pony-cli --test p4_g_serve_web_parity`、`npm run test:ui-guard`、`npm run build`。
