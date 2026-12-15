# Agent Note: ponycli 无头复审 stderr 改直写临时文件、清理 tmpDir 与 exit=4 退避重试

Status: implemented

## Problem

在 PR #255 丢弃 `stdout` 之后，线上多 PR 并行复审继续暴露出三类工程问题：

1. **stderr 突破 4 MiB 仍触发 `ENOBUFS`**：PR #258 涉及较大 TUI 变更，连续两次 `ponycli Headless Review` 均在 `spawnSync` 阶段以 `ENOBUFS` 阻断；根因是 `stdio: ["ignore", "ignore", "pipe"]` + `maxBuffer: 4 MiB` 仍在内存中缓冲 `stderr`。
2. **成功路径泄漏临时目录**：`scripts/pr-review.mjs` 原实现在 `try` 体内直接调用 `process.exit(report.pass ? 0 : 1)`，导致 `finally` 中的 `fs.rmSync(tmpDir, { recursive: true, force: true })` 在成功路径永不执行。叠加 `stderr` 落盘后，每次审核都会在 `os.tmpdir()` 残留数 MB 的 `pony-pr-review-*` 目录。
3. **上游网关瞬时故障即阻断且诊断被头部日志截断**：多 PR 并发时网关偶发限流/5xx 导致 `ponycli` 以 `exit=4`（`ExitCode::ProviderNetwork`）退出，外层脚本无重试即直接 Fail-Closed；同时报错只截 `stderr.slice(0, 500)`，头部被 `otel::init` 告警与 session 启动日志占满，掩盖尾部真实根因。

## Decision

1. **stderr 直写临时文件并按尾部偏移读取（取代 2026-12-13 的 4 MiB `pipe` 决策）**：
   - `spawnSync` 改为 `stdio: ["ignore", "ignore", stderrFd]`，将 `stderr` 直接重定向到 `tmpDir/ponycli-stderr.log`（彻底移除 Node 内存管道与 `maxBuffer` 限制）。
   - 新增 `readStderrTail(filePath, maxChars = 1000)`，仅在异常退出时按字节偏移读取文件末尾窗口（最多 4 KiB）并截取最后 1000 字符作为诊断摘要。
2. **收口 `process.exit` 消除临时目录泄漏**：
   - `try` 块内仅记录 `exitCode = report.pass ? 0 : 1`，退出调用移至 `finally { fs.rmSync(tmpDir, { recursive: true, force: true }); }` 之后，确保成功/阻断/异常三条路径都必定清理临时目录。
3. **仅对 `exit=4`（`ProviderNetwork`）执行受控退避重试，保持 Fail-Closed**：
   - 新增 `--max-retries`（默认 `2`，上限 `5`，即默认最多 3 次尝试）与 `--retry-base-delay-secs`（默认 `15`，上限 `120`，与指数退避封顶 `120s` 对齐）。
   - 仅当退出码为 `4` 时按指数退避 + 随机抖动等待后重试；`Usage(2)/Config(3)/PermissionDenied(6)/Timeout(7)` 及模型给出 `changes_requested` 一律不重试。
   - 每次重试前按总超时预算扣减 `--timeout-secs`，剩余预算不足以容纳退避与最小运行窗口时立即 Fail-Closed，确保不超出 CI job 40 分钟上限。

## Alternatives considered

1. **继续把 `stderr` 的 `maxBuffer` 从 4 MiB 抬到 32/64 MiB**。否决：与之前 stdout 问题同源，只是把阈值往后推，长会话日志无硬上界，且在 runner 上占用无谓内存。
2. **把 `stderr` 也改成 `ignore` 丢弃**。否决：一旦上游网关报 401/429/502 或进程崩溃，将彻底丢失排查线索，违背 Fail-Closed 可诊断要求。
3. **对所有非零退出码统一重试**。否决：`exit=2/3/6` 属配置/权限硬错、`exit=7` 已耗尽单次 30 分钟超时预算，重试只会空耗 token 与 CI 时长。

## Consequences

- `ENOBUFS` 在 `stdout` 与 `stderr` 两条通道上均被根除；`scripts/pr-review.spec.mjs` 8o 用例实测 8 MiB `stderr` 洪泛在成功与失败路径均无 `ENOBUFS` 且保留尾部根因。
- `os.tmpdir()` 不再在成功审核后残留 `pony-pr-review-*` 目录（8b 用例已加回归断言）。
- 多 PR 并行触发网关瞬时抖动时可通过退避抖动自动恢复，重试耗尽或预算不足仍严格保持 Fail-Closed 阻断。

> **2026-12-14 更新**：`scripts/pr-review.mjs` 后续已切换至 `ponycli --output-format json --quiet --no-persist` 并将 `stdout`/`stderr` 均直写临时文件以消费单行 `ResultEnvelope`，详见 `../feature/2026-12-14-pr-review-adopt-json-quiet-no-persist.md`。
