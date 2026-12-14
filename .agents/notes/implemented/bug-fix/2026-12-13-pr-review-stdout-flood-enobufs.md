# Agent Note: ponycli 无头复审不得缓冲 stdout（24 MB 事件流触发 ENOBUFS 假失败）

Status: implemented

## Problem

`scripts/pr-review.mjs` 以 `spawnSync(bin, cliArgs, { encoding: "utf8", maxBuffer: 16 MiB })`
调用 `ponycli --output-format jsonl`，把 stdout 整段读进内存。首次在真实网关上跑通链路时，
连续两次直接 `Fail-Closed`：

```
[pr-review FAIL-CLOSED] 启动 ponycli 失败（.../ponycli）：spawnSync ... ENOBUFS
```

实测单次审核的 stdout 体积：小 diff（1 文件、6 KB）**24.6 MB**，中等 diff（7 文件、59 KB）
**53.5 MB**。来源是 jsonl 事件流逐事件回放整段工具结果（`workspace_gather_context` 单条事件
就带完整文件片段），与模型无关、与 diff 大小弱相关——`maxBuffer` 调到 64 MiB 也只是把
同一颗雷往后推。而审核结论本身只从 `--result-json` 封套文件读，stdout 对判定零贡献。

另一层同源噪音：本机 `~/.pony-agent/cli-state/cli-sessions.json` 已涨到 25 MB，
ponycli 每次启动都 `loading sessions` + `startup_repair_deferred` 回放，把 stderr 也灌满，
`run.stderr` 前 500 字符被这些噪声占满，真正的失败原因（`magpie knows no model ...`、
`未提取到文本内容`）反而被挤出诊断窗口。

其次，修好 stdout 后首次让 workflow 真正跑起来（PR #255），`Build ponycli` 步骤仍然失败：
`ponycli` 的 Workspace 依赖链里有 `libdbus-sys`，而 `pr-review.yml` 的 runner 从未装过
`libdbus-1-dev`（`ci.yml` 的 rust 面早有两个 job 装了这一步，而新加的 review job 漏了）——
于是「secrets 已配置、review 步骤却永远跑不到」。

## Decision

`spawnSync` 改 `stdio: ["ignore", "ignore", "pipe"]`：stdout 直接丢弃，只留 stderr 做诊断，
`maxBuffer` 降到 4 MiB 仅约束 stderr。

> **后续修订（2026-12-14）**：上述「stderr 走 4 MiB `pipe`」方案已被
> `.agents/notes/implemented/bug-fix/2026-12-14-pr-review-stderr-tempfile-and-retry.md` 取代（改为直写临时文件并按字节偏移读取尾部），stdout 丢弃与 workflow 依赖决策保持不变。

判据：审核结论的唯一事实源是 `--result-json` 封套（`pony.headless.result.v1`），stdout 只是
给人看的实时事件流；把它当数据源既无收益，又把「审核是否跑通」绑到了「事件流有多大」。
`scripts/pr-review.spec.mjs` 新增 8j 用例：mock ponycli 先写 24 MB stdout 再落封套，
断言脚本仍 `exit 0` 且 `merge_decision=auto_merge`——回退到缓冲 stdout 该用例立刻红。

`.github/workflows/pr-review.yml` 的 `ponycli-review` job 在 build 之前补
`sudo apt-get install -y --no-install-recommends libdbus-1-dev libssl-dev pkg-config`，
与 `ci.yml` 两处 rust job 的清单逐字对齐；步骤带同一个 `if: configured == 'true'`，
保证未配置 secrets 时零额外耗时。

## Alternatives considered

1. **把 `maxBuffer` 提到 128 MiB**。否决：只把阈值往后挪，事件流体积由工具结果决定、无上界；
   而且 128 MiB 字符串缓冲在 CI runner 上是真实的 OOM 风险。
2. **改 ponycli 默认输出 `--output-format text`（人类可读）**。否决：`text` 模式会把诊断与
   正文混在 stdout，正是本仓已经踩过的「事件流里混横幅」问题；jsonl 的事件契约本身没错，
   错的是消费者缓冲它。
3. **保留 stdout 但流式读到临时文件后丢弃**。否决：多一次磁盘写、多一处需要清理的临时文件，
   而结论已由封套承载，读 stdout 没有任何下游消费者。

## Consequences

- 链路可用性不再随 diff 体量波动：24 MB / 53 MB 两档实测均正常产出 `pass: true` 与
  Markdown 摘要（模型 `deepseek-free`，网关 `https://tokens.ponyjob.top`）。
- 诊断面变窄但更准：`run.stderr` 只含真诊断（网关报错、SSE 解析失败原文），不再被
  session 回放日志淹没。
- 远程 job 从「secrets 齐了但 build 必挂」变成「build 能过、review 真跑」：系统依赖清单与
  `ci.yml` 对齐后，`ponycli` 的 dbus 链接依赖在 runner 上满足。
- 已知残留（不在本条范围）：本机 `cli-sessions.json` 25 MB 导致的启动期回放噪声属另一条
  缺陷面，需单独治理；`deepseek-flash` 在网关 `magpie` 路由上不可用（`magpie knows no
  model "deepseek-flash"`），复审默认模型继续用 `deepseek-free`。

> **2026-12-14 更新**：`scripts/pr-review.mjs` 后续已切换至 `ponycli --output-format json --quiet --no-persist` 并将 `stdout`/`stderr` 均直写临时文件以消费单行 `ResultEnvelope`，详见 `../feature/2026-12-14-pr-review-adopt-json-quiet-no-persist.md`。
