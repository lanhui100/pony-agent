# Agent Note: 插件 sidecar 清理误用外部 `kill -9 -<pgid>` 导致 UID 1000 全进程被 SIGKILL

Status: implemented

## Problem

2026-12-17 下午至 12-18 凌晨，devserver 上 UID 1000 下的进程在 11 个毫无关联的时间点被同一秒级
集体 SIGKILL（`16:19:25`、`21:03:53`、`21:07:59`、`22:52:55`、`22:58:12`、`23:07:37`、`23:26:29`、
`23:46:05`、`23:48:45`、`23:50:18`、`00:20:19`）：Windows SSH 会话（`sshd` 用户子进程）、`pproxy.service`、
`pony-tunnel.service`、`gemini-app2api`/`minio-dev` Docker 容器（容器内 UID 1000）、`dsh-*-web`、
`pony-sentry`、全部 GitHub Actions Runner 全部同时 `status=9/KILL`；而 UID 0 的 `k3s`/`tailscaled`、
UID 65532 的 magpie 完全未动——说明是向 UID 1000 全体进程广播 SIGKILL。

根因在 `crates/pony-tools/src/plugin_host/loader.rs` 的 `terminate_and_reap`：它通过外部命令
`Command::new("kill").args(["-9", &format!("-{pgid}")])` 终止 sidecar 进程组。本机
`/usr/bin/kill` 为 procps-ng 4.0.4，未加 `--` 分隔符时会把 `-<pid>` 当作选项解析；`strace` 实测：

- `/usr/bin/kill -0 -1849000` → 系统调用 `kill(-1, 0)`；`/usr/bin/kill -0 -234567` → `kill(-2, 0)`；
- 只有 `/usr/bin/kill -0 -- -1849000` 才落到真正的进程组 `kill(-1849000, 0)`。

当 sidecar 子进程 PID 落在 `1xxxxx` 区间（`process_group(0)` 使 pgid == pid）时，`kill -9 -1xxxxx`
被解析为 `kill(-1, SIGKILL)` ——向调用者（dm, UID 1000）有权限发信号的全部进程广播强杀。每次
`p2_c_plugin_wiring` 测试（以及其它走 `stop_plugin`/`Drop`/`stop_all` 的插件测试）收尾即触发一次，
正好对应 11 次团灭与 `pproxy` 重启计数 11、`gemini-app2api` 容器 `RestartCount=11`。

## Decision

`terminate_and_reap` 不再启动外部 `kill` 进程，改用与同仓库其它进程组回收点（`process.rs`、
`transport.rs`、`mcp_client.rs`、`hook_commands.rs`）一致的直呼系统调用，并加 `pgid > 1` 护栏：

```rust
if pgid > 1 {
    unsafe { libc::kill(-pgid, libc::SIGKILL); }
}
let _ = sidecar.child.kill();
let _ = sidecar.child.wait();
```

- `pgid` 来自本管理器以 `CommandExt::process_group(0)` 启动的子进程（pgid == pid），`-pgid <= -2`
  严格只向该子进程组投递信号，不存在 `kill(-1, ...)` 语义。
- 保留 `child.kill()` + `child.wait()` 兜底，确保直接子进程被回收、不留僵尸。

## Alternatives considered

1. **保留外部命令但补 `--` 分隔符（`kill -9 -- -<pgid>`）** —— 否决：外启动一个进程做一次系统调用
   本身多余，且不同发行版/版本的 procps kill 行为存在差异（本机 4.0.4 已证）；直呼 `libc::kill`
   与仓库内既有实现一致、零外部依赖、无解析歧义。
2. **改用 `nix` crate 的 `killpg`** —— 否决：`libc` 已是本 crate 直接依赖（`Cargo.toml` 第 33 行），
   新增依赖不为收益买单；其它插件/工具模块也用 `libc::killpg`。
3. **只保留 `sidecar.child.kill()`（仅杀直接子进程）** —— 否决：sidecar 常是 shell 脚本起一个孙进程
   （如测试里的 `sidecar.sh` 调 `sleep`），只杀直接子进程会留下孙进程，违反「无孤儿进程」契约。
4. **改测试来规避 PID 1xxxxx 区间** —— 否决：这是生产代码路径（插件宿主真实会走到 `stop_plugin`/`Drop`），
   测试只是把它暴露出来；改测试是掩盖缺陷。

## Consequences

- 机械收据（2026-12-18 01:10–01:16）：`cargo test --manifest-path /home/dm/pony-agent/Cargo.toml -p pony-tools plugin_host`
  → 23 passed / 0 failed；`cargo test --manifest-path /home/dm/pony-agent/Cargo.toml -p pony-cli --test p2_c_plugin_wiring`
  → 5 passed / 0 failed（Exit Code 0）；测试前后 `pproxy-server` PID 1850782、`gemini-app2api` 容器 PID 1849668
  完全不变，`VERIFIED: zero collateral kills!`。
- 所有插件的 sidecar 启停现在都走 `libc::kill(-pgid, SIGKILL)`（带 `pgid > 1` 守卫），不再依赖
  系统 `kill` 的可执行文件与参数解析。
- 现有 `p2_2_load_trusted_plugins_registers_tool_starts_sidecar_and_skips_tampered` 与
  `p2_c_cli_subcommand_install_list_enable_verify_remove` 回归覆盖了停止与回收路径。
