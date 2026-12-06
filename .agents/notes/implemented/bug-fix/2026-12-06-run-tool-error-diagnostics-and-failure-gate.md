# Agent Note: Preserve Run failure diagnostics, tighten command-position denylist, and exempt non_zero_exit from same-tool failure gate

Status: implemented

## Problem

在真实生产排障会话 `pa_01a24925-0836-7a93-8483-84aff80aea01` 中，Agent 已完成 76 步排查（595s），却在 step 77–80 因 `Run` 连续 4 次失败被防打转熔断直接终止（`turn.failed`）。回放日志发现三个独立缺陷叠加放大了这次意外中断：

1. **高风险片段子串误杀普通参数**：`crates/pony-tools/src/tools/run.rs` 的 `denied_run_command_reason` 对小写整串执行 `padded.contains("reboot")` 等子串匹配，导致 `curl` 查询 Prometheus 告警/指标名 `RouterRebootFixVerificationFailed`、`job_copilot_router_reboot_fix_verification_passed` 被误拦截为 `command_denied`（step 77–78）。
2. **桥接层丢弃 `Run` 非零退出的 `stdout`/`stderr`**：`crates/pony-tools/src/tools/run.rs` 虽完整构造了含 `stdout`/`stderr`/`exitCode`/`exitCodeClass` 的 `ToolResult.output`，但经 `crates/pony-tools/src/governed_executor.rs`（`legacy_error_message`）与 `crates/pony-tools/src/dispatcher.rs`（`DispatchError::into_outcome`）桥接失败路径时，只提取 `error.code`/`error.message` 重建最小 JSON，将 `stdout`/`stderr` 全部丢弃。模型在 step 79–80 看不到 Python 报错输出，只能盲猜重试。
3. **同工具连续失败闸将 `non_zero_exit` 视同工具级打转**：`crates/pony-agent-core/src/agent/runtime/stream_support.rs` 的 `ConsecutiveFailureTracker::record` 将 `Run` 执行不同命令返回的 `non_zero_exit` 计入「忽略入参差异的同工具计数」（`same_tool_count >= 4`），与前序误拦截的 `command_denied` 叠加直接硬杀整轮，与可观测性侧「`non_zero_exit` 为命令级语义信号而非工具故障」的既有口径不一致。

## Decision

1. **结构化错误载荷无损透传**（`crates/pony-tools/src/governed_executor.rs`、`crates/pony-tools/src/dispatcher.rs`）：
   - `legacy_error_message` 在 `ToolResult.output` 为 `{ "ok": false, "error": { "code", "message", ... }, ... }` JSON 对象时，补齐 `error.kind`（若缺失）后原样序列化透传。
   - `DispatchError` 新增 `structured_output: Option<String>`，`handler_failure` 解析该结构化 JSON 并提取 `code`/`message`/`cancelled`（`tool_cancelled` 仍映射为 `aborted`），`into_outcome` 优先输出 `structured_output`；`finalize_execution` 在超字节预算时降级回退至最小错误载荷，守住预算边界。
2. **危险命令匹配收紧至可执行命令位置**（`crates/pony-tools/src/tools/run.rs`）：
   - 用引号感知的 shell 子命令切分（`;`、`&&`、`||`、`|`、`&`、换行）提取每条子命令的可执行命令词（跳过行首环境变量赋值与 `sudo`/`doas`/`env`/`command`/`exec`/`nohup`/`time` 包装器并取 basename），仅在命令位置拦截 `reboot`/`shutdown`/`halt`/`poweroff`/`mkfs*`/`diskpart`/`remove-item`/`del`/`erase`、`rmdir /s` 及 `systemctl reboot|poweroff|halt`，不再误杀参数、URL 或引号内标识符子串。
3. **`non_zero_exit` 从「忽略入参的同工具计数」豁免**（`crates/pony-agent-core/src/agent/runtime/stream_support.rs`）：
   - `ConsecutiveFailureTracker::record` 遇到 `error_code == "non_zero_exit"` 时，仍照常推进三元组指纹计数 `(tool, arg_fingerprint, error_code)`（同一条命令连续失败满 3 次依旧熔断），但将 `same_tool_count` 归零，避免不同探测命令返回非零退出码或与前序拦截混计时误掐断正常排障。

## Alternatives considered

- **仅调高 `PONY_AGENT_MAX_CONSECUTIVE_SAME_TOOL_FAILURES` 默认阈值（例如 4 → 10）**：治标不治本——模型依然看不到 `stderr` 只能盲试，且 `reboot` 子串误杀依旧存在，还会放宽 `JobOutput`/`workspace_read_file` 等真实工具级打转的止损窗口。
- **修改 `PrimitiveToolHandler::execute` 的 trait 返回签名以携带 `ToolResult`**：影响全仓所有 primitive handler 与测试桩，改动面过大；利用 `DispatchError::structured_output` + `handler_failure` 解析结构化 JSON 保持了 trait 签名与全部既有调用方的零破坏兼容。
- **将 `non_zero_exit` 从 `tool_failure_signal` 中完全移除**：会破坏第一道三元组指纹闸（同一条报错命令无限重试将失去 3 次止损保护）及既有 `harness_optimizations_test` 契约；仅从 `same_tool_count` 豁免既保留了同命令防死循环，又放行了正常多步排障。

## Consequences

- `Run` 返回非零退出码时，模型能直接读取 `stdout`、`stderr`、`exitCode` 与 `exitCodeClass`，大幅减少盲试。
- 查询包含 `reboot`/`shutdown`/`halt` 等字样的指标名、日志或文件路径不再触发 `command_denied`，同时真实危险命令（含 `sudo`/管道/分号链式调用）继续被拒绝。
- 验证命令：`bash scripts/cargo-lane.sh test -p pony-tools --lib`、`bash scripts/cargo-lane.sh test -p pony-agent-core --lib -- consecutive_failure_tracker same_tool_consecutive_failures tool_failure_signal`、`npm run rust:lint`、`bash .agents/skills/write-adr/verify-note.sh`。
