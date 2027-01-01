# Agent Note: pony serve 与 pony web 安全边界与 RPC 审批作用域加固

Status: implemented

## Problem

对 `pony serve` 与 `pony web` 共用的 HTTP/WebSocket 控制面进行实机黑盒与代码级安全审计后，确认存在四处高危安全与授权边界缺陷：

1. **跨会话审批越权（RPC `control_approve_request`）**：`web_rpc.rs` 此前将 `sessionId` 视为可选参数，缺省或为空时回退至全局 `approve_control_request`，允许调用方在未绑定目标会话的情况下批准任意挂起请求。
2. **Node Hub 路由缺少身份 RBAC 与标识校验（`/v1/nodes/*`）**：`node_hub_http.rs` 未接收 `&AuthPrincipal`，导致仅具普通设备权限的 `Device` token（经 `POST /v1/auth/connect` 签发）也能访问节点注册、心跳、指令派发与结果读取等高权限路由；同时解码后的 `node_id` / `command_id` 未做合法标识符校验。
3. **一次性 WS Ticket 升级缺少 CSWSH Origin 校验（`GET /v1/ws?ticket=...`）**：`try_handle_pre_auth_routes` 直接消费票据并升级 WebSocket，未校验跨站 `Origin` 头，存在跨站 WebSocket 劫持风险，且若校验置于消费之后会导致恶意站点消耗合法票据。
4. **文件浏览缺少根目录隔离与敏感凭证文件过滤（`GET /v1/fs/list`）**：未将 `--workspace` 收紧为浏览根（`fs_root`），调用方可浏览 `$HOME` 及任意宿主机绝对路径；黑名单仅含 4 个敏感目录且未过滤 `.env`、私钥、凭证文件及指向敏感文件或根外目录的符号链接。

## Decision

1. **强制 RPC 审批会话作用域**：`crates/pony-cli/src/web_rpc.rs` 中 `control_approve_request` 改为通过 `req_str` 强制要求非空 `sessionId`，彻底移除无 `sessionId` 回退全局审批的兼容路径；缺失或全空白 `sessionId` 一律返回 `400 missing_arg`。同时 `is_forbidden_authorize_path` 统一委托 `web_fs::has_sensitive_segment` 保持单源。
2. **封锁 `Device` principal 访问 `/v1/nodes/*` 并钉死边缘节点鉴权载体**：
   - `handle_node_request` 接收 `principal: &AuthPrincipal`，非管理员身份（`!principal.can_manage_devices()`，包含浏览器/移动端通过 `/v1/auth/connect` 获取的 `Device` 令牌）统一返回 `403 forbidden_principal`。
   - 明确边缘节点反向连接（star-node edge client）的鉴权载体为 launch bearer token（或本机 loopback 匿名），不复用面向 Web 终端的 `Device` token；未来若引入独立边缘节点签发体系，须使用专门的 `Node` principal 角色而非放宽 `Device` 权限。
   - 所有 `/v1/nodes/*` 路由对解码后的 `node_id` 与 `command_id` 校验 `is_valid_identifier`，非法参数返回 `400 invalid_node_id` / `invalid_command_id`。
3. **WS Ticket 升级前置 CSWSH `Origin` 校验**：
   - `crates/pony-cli/src/web_hardening.rs` 新增 `check_cswsh_for_ticket_ws`，在 `http_server.rs` 的 `try_handle_pre_auth_routes` 中于 `consume_ws_ticket` **之前**执行。
   - 若请求携带 `Origin` 头，必须满足同源或显式配置的 `cors_origins` 白名单，否则返回 `403 csrf_origin_rejected` 且不消耗一次性票据；若请求完全缺失 `Origin` 头，则放行以兼容原生非浏览器客户端（信任前提：浏览器发起的 WebSocket 握手必定附带 `Origin` 头，CSWSH 攻击面均携带 `Origin`）。
4. **`pony serve` 与 `pony web` 双入口统一接入 `fs_root` 与敏感项过滤**：
   - `HttpServerConfig` 新增 `fs_root: Option<PathBuf>` 及 `.with_fs_root(...)`，`serve_cli.rs` 与 `web_cli.rs` 均接入显式 `--workspace`（`parsed.workspace` / `parsed.workspace_dir`）；显式指定 `--workspace` 时 `/v1/fs/list` 拒绝访问根目录外路径（`403 forbidden_path`）并将根目录 `parent_path` 钳制为 `null`，未指定时保持既有 `$HOME` 兜底兼容。
   - `SENSITIVE_DIR_SEGMENTS` 扩展至 `.ssh`、`.gnupg`、`.aws`、`.kube`、`.docker`、`.azure`、`.gcloud` 及相邻段 `.config/gcloud`；新增 `is_sensitive_file_name` 过滤 `.env`、`.env.*`、`.netrc`、`.npmrc`、`.pypirc`、`.htpasswd`、`.git-credentials`、`.pgpass`、`kubeconfig`、SSH 私钥、`.pem`/`.key`/`.p12`/`.pfx`/`.ppk`、`credentials`/`credentials.json`。
   - 对符号链接先执行 `canonicalize`，断链按 fail-closed 隐藏，并同时校验解析后路径是否命中敏感目录、是否逃逸 `fs_root`、以及目标文件名是否命中 `is_sensitive_file_name`（拦截 `notes.txt -> .env` 类良性命名绕过）。
5. **对外契约同步口径**：本仓无独立对外 OpenAPI/RPC 协议文档需同步，本次 RPC 必填参数、HTTP `400`/`403` 错误码及安全边界变更的契约同步**靠 review**，并以本 ADR 与端到端回归测试作为真源。

## Related

- HTTP 服务与鉴权接线：`crates/pony-cli/src/http_server.rs`
- `pony serve` 入口：`crates/pony-cli/src/serve_cli.rs`
- `pony web` 入口：`crates/pony-cli/src/web_cli.rs`
- RPC 审批与敏感路径复用：`crates/pony-cli/src/web_rpc.rs`
- Node Hub 权限与标识校验：`crates/pony-cli/src/node_hub_http.rs`
- WS Ticket CSWSH 守卫：`crates/pony-cli/src/web_hardening.rs`
- 文件浏览根目录与黑名单：`crates/pony-cli/src/web_fs.rs`
- 回归测试：`crates/pony-cli/tests/pony_serve_hardening_regression.rs`、`crates/pony-cli/tests/p4_c_pony_web_m3.rs`

## Alternatives considered

- **在 `control_approve_request` 保留「无 `sessionId` 回退全局审批」以维持旧客户端兼容**：会持续暴露跨会话审批越权面，且控制面所有会话内审批均应具备明确 `sessionId` 上下文；宁可 fail-closed 返回 `400 missing_arg`，故不选。
- **允许 `Device` principal 访问 `/v1/nodes/*` 的只读或边缘节点子路由**：`Device` token 是面向 Web/移动端 UI 通过 `/v1/auth/connect` 签发的终端会话凭证，与集群节点控制面职责不同；混用会导致任意已配对浏览器设备越权接管或探测节点集群，故不选。
- **在 `consume_ws_ticket` 之后校验 `Origin` 或直接拒绝所有无 `Origin` 的 WS 升级**：先消费后校验会让跨站页面借一次恶意请求烧毁合法票据（DoS）；而一刀切拒绝无 `Origin` 请求会破坏 CLI/原生客户端连接，故采用「先校验 `Origin`、存在即强验、缺失对原生客户端放行」方案。
- **仅在 `pony serve` 接入 `fs_root` 或仅靠黑名单过滤而不引入 `fs_root`**：`pony web` 同样解析 `--workspace` 且暴露面更大（支持非 loopback 与 TLS），遗漏会导致同一 `/v1/fs/list` 接口半边失守；纯黑名单无法覆盖业务敏感文件与系统目录，故双入口同步接入 `fs_root` 并叠加黑名单与符号链接目标检查。

## Consequences

- 远程客户端调用 `control_approve_request` 必须携带非空 `sessionId`，缺失将收到 `400 missing_arg`；`Device` token 调用任何 `/v1/nodes/*` 接口将收到 `403 forbidden_principal`。
- `pony serve --workspace <dir>` 与 `pony web --workspace <dir>` 下 `/v1/fs/list` 严格受限于工作区根目录，敏感凭证文件、敏感目录及断链/逃逸/指向敏感文件的符号链接均被过滤。
- 剩余边界：`check_cswsh_for_ticket_ws` 依赖浏览器 WS 握手必带 `Origin` 的规范；未传 `--workspace` 启动时 `fs_root` 为 `None`，仍沿用 `$HOME` 兜底与敏感黑名单防护。
