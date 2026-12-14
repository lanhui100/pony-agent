# PR 审核脚本切换至 `ponycli --output-format json --quiet --no-persist`

Date: 2026-12-14
Status: implemented
Backlog: `B1797220819699` (depends on `B1797220819631`)
Scope: `scripts/pr-review.mjs`, `scripts/pr-review.spec.mjs`

## Context

此前 `scripts/pr-review.mjs` 通过 `--output-format jsonl --result-json <tmp>` 调用 `ponycli`，并将 `stdout` 重定向到 `/dev/null` 以规避大量 JSONL 流事件撑爆 `spawnSync` 管道缓冲（`ENOBUFS`）。随着 Wave 1（`B1797220819631`）为 `ponycli` 补齐 `--output-format json`、`--quiet` 与 `--no-persist`，无头审核脚本可以直接消费单行 `ResultEnvelope` JSON 并避免写入任何会话持久化文件。

## Decision

1. **CLI 调用升级**：`buildPonycliArgs()` 改为传递 `--output-format json --quiet --no-persist`，移除 `--output-format jsonl` 与 `--result-json <tmp>`。
2. **临时文件直写防 `ENOBUFS`**：`spawnSync` 将 `stdout`（`ponycli-stdout.json`）与 `stderr`（`ponycli-stderr.log`）分别直写到本次运行的 `tmpDir` 文件描述符，既规避管道 `maxBuffer` 上限，也保证退出时随 `tmpDir` 统一清理。
3. **单行封套 Fail-Closed 解析**：新增 `parseSingleResultEnvelopeFromStdout(rawStdout)`，严格要求 `stdout` 去除空行后恰好为 1 行合法 JSON；若为空、多行夹杂杂音或 JSON 损坏，立即 Fail-Closed（exit 2）。
4. **`--quiet` 失败诊断回退**：保留 `exit=4`（`ProviderNetwork`）指数退避抖动重试与 `stderr` 尾部截取；当进程非零退出时，自动从 `stdout` 封套提取并截断 `failure_reason`（受 `STDERR_TAIL_LIMIT` 上限约束）；若 `stderr` 同时存在偶发告警则合并展示，避免 `--quiet` 下丢诊断或偶发 `stderr` 掩盖结构化根因。

## Alternatives considered

1. **继续保留 `--result-json` 仅补充 `--quiet --no-persist`**：仍需管理额外输出文件且未能端到端验证 `ponycli --output-format json` 单行契约，放弃。
2. **使用 `spawnSync(..., { stdio: ['ignore', 'pipe', stderrFd] })` 直接内存读取 `stdout`**：当审核报告附带极大 `notes` 或意外多行输出时可能触发 Node 默认 `1 MB` `maxBuffer` 的 `ENOBUFS` 错误；直写临时文件可彻底消除此隐患，且实现简单。

## Verification

- `node scripts/pr-review.spec.mjs` 全部通过（覆盖参数断言、单行封套解析、多行杂音 Fail-Closed、`--quiet` 失败 `failure_reason` 回退、>6 MB 大单行 `stdout` 无 `ENOBUFS`、`exit=4` 重试与 8 MB `stderr` 尾部保留）。
- `npm run size:check` 保持 `0 new violation(s)`。
