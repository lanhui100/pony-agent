# Agent Note: Linux bwrap 沙箱支持可配置网络访问（默认放行，支持 settings 与环境变量收紧）

Status: implemented

## Problem

PR #347（`7977f19`）在 Linux 平台启用了 `NativeSandboxBackend` 真实 `bwrap` 探活与命令包装（`wrap_command_with_bwrap`），但全仓 `SandboxRequest.allow_network` 均硬编码为 `false`（`crates/pony-tools/src/tools/run.rs` 的 `run_sandbox_request`、`crates/pony-tools/src/dispatcher.rs` 预检等），且 `settings.json` 与环境变量未暴露任何网络开关。

结果导致在安装有 `bwrap` 的 Linux 开发机上，所有 `Run` 工具命令被无条件附加 `--unshare-net` 切入孤立 network namespace：
- `git fetch` / `git pull` / `git push`、`cargo`、`npm`、`curl` 等正常开发联网操作全部失败（DNS 解析失败 / `Network is unreachable`）；
- 即使宿主机配置了本地代理（如 `127.0.0.1:8899`），由于 `--unshare-net` 隔离了 loopback 命名空间，代理端口在沙箱内同样不可达。

## Decision

保留 `bwrap` 的文件系统只读根（`--ro-bind / /`）、仅工作区可写（`--bind <ws> <ws>`）、独立 `/tmp`、`--unshare-pid`、`--unshare-ipc` 与 `--die-with-parent` 强制隔离边界，同时将网络命名空间策略从硬编码 `false` 改为**可配置、默认放行、支持显式收紧与非法值 fail-closed**：

1. **`AppSettings` 新增可选字段 `sandbox_allow_network: Option<bool>`**（落盘键 `sandboxAllowNetwork`，`crates/pony-tools/src/app_settings.rs` 同步 `src/types/settings.ts`）：
   - `None`（缺省，不写盘）等价于 `true`（共享宿主网络命名空间，保证开发机 `git`/包管理/本机代理开箱可用）；
   - 设为 `false` 时附加 `--unshare-net` 强制断网隔离。
2. **环境变量覆盖 `PONY_SANDBOX_ALLOW_NETWORK`**（`resolve_sandbox_allow_network` / `resolve_sandbox_allow_network_with_env`）：
   - 优先级：`PONY_SANDBOX_ALLOW_NETWORK` > `settings.json`（`sandboxAllowNetwork`）> 默认 `true`；
   - 仅接受 `1/true/yes/on` 与 `0/false/no/off`（忽略首尾空白与大小写）；空串回落 `settings.json`；**任意无法识别的非空值 fail-closed 返回 `false`**，防止用户试图断网时因拼写错误静默放行。
3. **全链路单源透传**：
   - `build_governed_executor_inner` 在加载 `AppSettings` 时解析生效的 `sandbox_allow_network`（`settings.json` 损坏时沿用 fail-closed 取 `false`），同步注入 `GovernedDispatcher::set_sandbox_allow_network`（预检 `SandboxRequest`）与 `ToolRouter::with_sandbox_allow_network`（`run_sandbox_request` -> `maybe_wrap_linux_sandbox` -> `wrap_command_with_bwrap`）。

## Alternatives considered

1. **保持默认 `allow_network = false`，仅增加 `settings.json` 开关让用户手动打开** —— 否决：对于本地开发型 coding agent，`git fetch/pull`、拉依赖、访问本机代理是高频基础能力；PR #347 引入的是未通知用户的行为回归，默认断网会导致每个 Linux 用户升级后立即卡死在无法拉取代码。保留文件系统/PID/IPC 隔离并默认允许网络、同时提供 `sandboxAllowNetwork: false` 与 `PONY_SANDBOX_ALLOW_NETWORK=0` 严格断网选项，兼顾开箱可用与高安全场景。
2. **彻底禁用 Linux `bwrap` 包装** —— 否决：`bwrap` 提供的只读根文件系统（阻止误写 `~/.ssh`、`/etc` 与工作区外目录）与 `--die-with-parent` 进程树防孤儿价值显著，不应因网络问题退回无沙箱透传。
3. **在 `bwrap --unshare-net` 内通过 `slirp4netns` / proxy socket 转发代理** —— 否决：引入额外系统二进制依赖与复杂网络栈故障面，且无法直接支持 SSH / 各类本机服务与企业代理配置，复杂度远超收益。

## Verification

- `cargo test -p pony-tools --lib app_settings::tests::sandbox_allow_network_round_trip_and_resolution_precedence`
- `cargo test -p pony-tools --lib sandbox::tests::wrap_command_with_bwrap_toggles_unshare_net_flag`
- `cargo test -p pony-tools --lib sandbox::tests::bwrap_allow_network_shares_host_netns_while_keeping_fs_readonly`
- `cargo test -p pony-tools --test sandbox_allow_network_test`
- `npm run adr:check`、`node scripts/check-file-size.mjs --baseline ...`、`npm run rust:lint`、`npm run cargo:check:release`
