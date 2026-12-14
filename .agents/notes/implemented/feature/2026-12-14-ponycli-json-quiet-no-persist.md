# Agent Note: ponycli 新增终态单对象模式 `--output-format json`、`--quiet` 与 `--no-persist`

Status: implemented

## Problem

1. 无头/CI/管道场景只需要最终结构化结论，但 `ponycli` 此前只提供 `text | jsonl | sse`：使用 `jsonl` 时单次审核向 `stdout` 输出 24–53 MB 中间事件流，调用方一旦缓冲就会触发 `ENOBUFS`。
2. `crates/pony-cli/src/main.rs` 此前对所有非 `Text` 输出默认开启 `ConsoleOutput::Enabled` 并打印启动横幅与 `[Pony Agent] Running turn...` 到 `stderr`，导致长会话 `stderr` 也突破 4 MiB。
3. 每次无头调用都会向 `~/.pony-agent/cli-state/` 写入 `cli-sessions.json`、`cli-graph.json` 与 `last_session_id.txt`，在本地开发机或自托管 Runner 高频调用时导致会话账本持续膨胀（实测达 25 MB+）并拖慢启动。

## Decision

1. **新增 `--output-format json`**（`OutputFormat::Json`）：
   - 运行期抛弃全部中间事件流（`CliTurnSink` 不写 `stdout`），仅在终态（含 `Completed / Failed / Timeout / Suspended / Cancelled` 以及参数解析 `Argument Error` / 早期 `Usage / Config` / REPL 拒绝失败）向 `stdout` 输出唯一一行 `ResultEnvelope`（`pony.headless.result.v1`）JSON。
   - 当同时传入 `--result-json <path>` 时先落盘再向 `stdout` 输出最终封套；若落盘失败则同步将封套与退出码升级为 `Failed / Internal(1)`，确保 `stdout` JSON 与进程退出码严格同源。
   - 默认继承 fail-closed 的 `read_only` 权限档位，且禁止进入交互式 REPL（无 prompt 时退 `Usage(2)` 并输出失败态 `ResultEnvelope`）；完全兼容 `--result-json <path>`。
   - `ponycli acp` 显式拒绝 `OutputFormat::Json` 并退 `Usage(2)`，保持 ACP 流式契约不静默退化。
2. **新增 `-q` / `--quiet`**（且 `--output-format json` 未显式 `-v` 时默认启用同等降噪）：
   - 抑制启动横幅、`[Pony Agent] Running turn...` 与 OTel 控制台 `stderr` 输出，仅保留真实错误诊断。
3. **新增 `--no-persist`**：
   - `build_control_plane` 使用 `SessionStore::memory_only_without_bootstrap()` 与内存态 `GraphRunStore::new()`，不创建/写入 `~/.pony-agent/cli-state/`，也不写 `last_session_id.txt`（含 REPL `/clear` 路径）与本地 `pony-agent.log` 日志文件，同时仍只读加载用户配置、provider 注册表与本地插件/技能。
   - 参数解析阶段 fail-closed 拒绝 `--no-persist` 与 `-c/--continue`、`-r/--resume` 组合。

## Alternatives considered

1. **外层调用方覆写 `HOME=$tmpDir` 隔离状态目录**。否决：会顺带隔离用户的 provider 认证配置、技能与 git/ssh 环境，且进程被 `SIGKILL` 强杀时仍会残留临时目录。
2. **仅靠 `--result-json` 而不提供 `--output-format json`**。否决：无法满足标准 Unix 管道（`ponycli --output-format json -p ... | jq .`），且调用方仍必须手动丢弃 `jsonl` 的 `stdout` 洪泛。

## Consequences

- CI、脚本与管道调用方可直接用 `ponycli --output-format json --quiet --no-persist -p ...` 在几 KB 的单一 `stdout` JSON 中获取最终结果，零 `ENOBUFS` 风险、零会话磁盘增长。
- 现有 `text | jsonl | sse` 与 `--result-json` 契约完全向后兼容，无破坏性变更。
