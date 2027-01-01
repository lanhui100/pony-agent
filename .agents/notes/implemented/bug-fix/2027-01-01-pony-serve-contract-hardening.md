# Agent Note: `pony serve` HTTP 契约收紧、敏感目录过滤与 CLI 早退去噪

Status: implemented

## Context

在对 `pony serve` 进行三轨端到端真实验证（136 项覆盖生命周期/鉴权/安全边界、节点枢纽与文件系统、会话/流式/审批）期间，发现 7 处对外契约与安全边界缺陷：

1. `/v1/nodes/*` 路由对路径参数未先做百分号解码，且错误 HTTP 方法返回 `404` 而非 `405 Method Not Allowed` + `Allow` 响应头（`crates/pony-cli/src/node_hub_http.rs:145-149`）。
2. `/v1/fs/list` 对非法布尔查询参数 `show_hidden` / `dirs_only` 静默回退默认值而非返回 `400 invalid_query_param`（`crates/pony-cli/src/web_fs.rs:68-77`）；同时列举目录时未过滤常见敏感凭证目录（如 `.ssh`、`.gnupg`、`.aws` 等）及指向这些敏感目录的符号链接（`crates/pony-cli/src/web_fs.rs:198-216`）。
3. `sessionId` / `turnId` / `requestId` 在请求处理路径上做了 `.trim()` 容错，导致含首尾空白的非法标识符被静默归一化而非显式拒绝（`crates/pony-cli/src/http_server.rs:1367-1381,1526-1532,1667-1681,1907-1935`）。
4. `pony --version` / `pony --help` / `pony update --help` 在执行前即调用 `ObservabilityBootstrap::install()`，在未配置 `PONY_OTEL_TOKEN` 的环境里会向 `stdout` 输出 `otel::init` 警告，污染机器可读输出（`crates/pony-tui/src/tui/cli_commands.rs:477-505`）。

## Decision

1. **`/v1/nodes/*` 百分号解码与 `405 + Allow`**：先对路径段执行百分号解码再分发；路径匹配但 HTTP 方法不匹配时统一返回 `405 Method Not Allowed` 并附带准确的 `Allow` 响应头。
2. **`/v1/fs/list` 严格布尔查询参数与敏感目录/符号链接过滤**：
   - `show_hidden` / `dirs_only` 仅接受合法布尔值（`true`/`false`/`1`/`0`），其余非法值返回 `400` 与错误码 `invalid_query_param`。
   - 目录列举阶段过滤敏感凭证目录及解析目标落入敏感目录的符号链接，避免通过浏览接口暴露本地密钥目录结构。
3. **标识符严格化（移除 `.trim()` 容错）**：`sessionId`、`turnId`、`requestId` 拒绝包含首尾空白的输入，直接返回 `400`，确保客户端与服务端标识符语义一一对应。
4. **CLI 纯输出动作早退跳过 `ObservabilityBootstrap::install()`**：在 `crates/pony-tui/src/tui/cli_commands.rs` 的 `run_main` 中，将 `CliAction::Version`、`CliAction::Help`、`CliAction::UpdateHelp` 提前至 `ObservabilityBootstrap::install()` 之前直接打印并返回 `0`，消除 `pony --version` / `--help` / `update --help` 的 `stdout` 噪声。

### 既有客户端影响评估

- **`405 + Allow`**：合法客户端仅使用文档定义的 HTTP 方法，零破坏；仅错误方法调用方从模糊 `404` 变为符合 RFC 9110 的 `405 + Allow`，更易诊断。
- **`/v1/fs/list` `400 invalid_query_param` 与敏感目录过滤**：前端及 SDK 仅传 `true`/`false`，非法查询值属调用错误应显式暴露；敏感凭证目录不在工作区代码浏览预期范围内，过滤不影响正常项目浏览。
- **标识符不再 `.trim()`**：服务端签发的 `sessionId`/`turnId`/`requestId` 均不含空白；仅畸形手拼请求会被拒，防止缓存键/路由键歧义。
- **CLI 早退**：不改变任何正常输出格式与退出码，且修复 `pony --version` 被 OTel 警告行污染的问题。

## Alternatives considered

- **维持静默降级（非法布尔参数回退默认、错误方法返回 404、标识符 `.trim()` 容错）**：掩盖调用方参数错误，并可能引入标识符归一化歧义或路由误判，不符合 fail-closed 契约原则，故拒绝。
- **仅按目录名过滤敏感目录、不解析符号链接**：攻击者或工作区软链可绕过目录名检查指向 `~/.ssh` 等敏感路径，故补充符号链接目标校验。
- **将全局 logger 默认 sink 改为 `stderr` 以根治所有子命令（含 `pony update --json`）的 stdout 污染**：涉及跨模块行为变更（TUI 的 `tui-runtime.log` 抓取与既有日志消费者依赖当前 sink 行为），影响面超出本轮 `pony serve` 验证修复范围。本次先以最小影响面对 `--version` / `--help` / `update --help` 做早退拦截；**残余面**：`pony update --json`（以及 `Doctor`）仍经过 `ObservabilityBootstrap::install()`，在启用 OTel 但缺 `PONY_OTEL_TOKEN` 时仍可能向 stdout 输出 `otel::init` 警告，留待后续独立变更统一切换 logger 默认 sink 至 `stderr`。

## Consequences

- `pony serve` 的 HTTP 方法语义、查询参数校验、标识符严格性与目录列举安全边界全部收敛，并由 `pony_serve_hardening_regression.rs` 与 `pony_version_test.rs` 固化为 Rust 回归测试。
- 同步更新 `.agents/notes/implemented/feature/2026-11-07-cli-self-update.md` 中的既有缺陷登记状态：标明 `--version` / `--help` / `update --help` 已由本 ADR 覆盖，并明确记录 `pony update --json` 为待后续 `stderr` sink 改造收口的残余面。
