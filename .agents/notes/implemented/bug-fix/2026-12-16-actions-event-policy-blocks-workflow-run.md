# Agent Note: 仓库 Actions 事件策略白名单拦死 workflow_run，审核段 15 次 startup_failure

Status: implemented

## Problem

`Pony Agent Review` 从 #298 上线（2026-12-16T04:38Z）起，`workflow_run` 触发段**连续 15 次全部 `startup_failure`**：0 个 job、无 step 日志、无 annotation，GitHub 明确拒绝 job 级重跑（`cannot be retried`）。同一份 `pr-review.yml` 的 `pull_request_target` 段却一直正常（同期 49 次全部 success，5 个 job 全部被正确解析）。

这个不对称是定位关键：**文件语法、actionlint、文件完整性全部没问题**（`actionlint` exit 0，无冲突标记、无 CRLF、与 #298 版本逐字一致，GitHub 侧 workflow `state=active`）。问题不在文件，在事件。

真因是仓库级 Actions 事件策略：

```
GET /repos/lanhui100/pony-agent/actions/policies
→ id 34038, name "Allow pull_request_target for PR review gate",
  conditions.workflow_path.include = [".github/workflows/pr-review.yml"],
  rules[0] = { type: "restrict_action_events",
               parameters.allowed_events = ["pull_request_target"] }
```

该策略创建于 2026-12-15T23:14Z，是 `pull_request_target` brownout（GitHub 2026-11-16 起的限制期）的应对措施——当时 `pr-review.yml` 只有 `pull_request_target` 一个触发，白名单写一个事件是**正确且充分**的。#298 在 04:38Z 给它加了第二个触发 `workflow_run`，但**没有同步这份策略**，于是新事件在 run 创建阶段被拒，呈现出「文件没错、就是不跑」的形态。

一个容易误判的细节：`startup_failure` 与 `skipped` 长得很像但不是一回事。策略修复后新事件先报 `skipped`（job 级 `if` 判定该 CI run 在 main 上、无对应 open PR，正常跳过），这才证明**事件已经能进来、文件已能编译**。`startup_failure` 是「编译/创建阶段就死」，`skipped` 是「跑到了 job 判定」。修复验证必须看这个跃迁，而不是看结论是否 success。

## Decision

1. **把 `workflow_run` 加入策略白名单**（策略 id 从 34038 重建为 34251）：

   ```json
   { "name": "Allow pull_request_target and workflow_run for PR review gate",
     "target": "actions", "enforcement": "active",
     "conditions": { "workflow_path": { "include": [".github/workflows/pr-review.yml"] } },
     "rules": [{ "type": "restrict_action_events",
                 "parameters": { "allowed_events": ["pull_request_target", "workflow_run"] } }] }
   ```

   用 `POST /actions/policies` 创建（`PUT /actions/policies/{id}` 只在 id 已存在时可用；删除后 PUT 会 404）。

2. **加一条机械门禁** `scripts/check-actions-policy.mjs`：解析 `.github/workflows/pr-review.yml` 的 `on:` 事件集合，与仓库 Actions 策略的 `allowed_events` 逐项比对，缺项即非零退出。理由：这条依赖**结构上不可能靠 review 兜住**——策略在 GitHub 仓库设置里、不在代码里，改 workflow 的人看不到它，改策略的人看不到 workflow。只有机器比对能拦住第二次。

3. **修复顺序记入操作纪律**：遇到 `startup_failure` 时，先 `GET /actions/policies`，再怀疑 YAML。`startup_failure` 的定义就是「run 在 job 创建之前终止」，所以 `runs-on`、runner 资源、`continue-on-error`、重试全都不适用。

## Alternatives considered

- **删掉 `workflow_run` 触发，退回单一 `pull_request_target`**：拒绝。两段式是 #298 的正当设计（轻量红线段即时跑、高成本 LLM 审核段等 CI 绿），退回等于放弃「CI 未绿不烧 token」这条收益，且要重写已上线的 gate 逻辑。根因是策略漏配，不是设计错。
- **把策略放宽成不限事件（删掉 `restrict_action_events` 规则）**：拒绝。这条策略存在的意义就是限制 `pull_request_target` 的暴露面（brownout 期间的必要措施）；为了少维护一行白名单而整体撤掉限制，是拿安全边界换省事。
- **只加文档说明「改 workflow 触发要同步策略」，不加门禁**：拒绝。这正是本次失败的模式——#298 的作者完全知道自己在加 `workflow_run`，缺的不是知识而是提醒机制；而策略在仓库设置里、workflow 在代码里，两侧天然看不到对方。文档提醒在这种跨边界依赖上历史命中率极低。
- **把审核段改回 `pull_request_target` 触发、在 job 内轮询等 CI 绿**：拒绝。轮询要自己实现等待与超时，且 `pull_request_target` 下拿不到 CI 的 conclusion 事件，等于用 40 分钟 job 时间去模拟一个 GitHub 原生事件。原生 `workflow_run` 就是为这个场景设计的。
- **门禁做成「workflow 里声明期望事件、CI 侧读 API 比对」**：暂缓。当前只有一份 workflow 用到 `restrict_action_events`，本地脚本足够；等到第二份 workflow 需要策略时才值得引入声明式配置，现在引入是 YAGNI。

## 补充：审核 P1 修复（同日，`check-actions-policy.mjs`）

PR 审核（`workbuddy/deepseek-v4.1-flash`）给出两条 P1 —— 都是**门禁自身静默失效**的缺陷，
即「门禁看起来在跑、实际什么都没判」，比不设门更危险。两条均已按审核的验收标准修复。

### P1-1 入口守卫在含空格/CJK/Windows/软链接路径下静默 exit 0

原实现 `if (process.argv[1] && import.meta.url === \`file://${path.resolve(process.argv[1])}\`)`
比的是「百分号编码的 file URL」与「原始路径拼接的伪 URL」。路径含空格（`%20`）、中文
（`%E4…`）、Windows（`file:///C:/…`）或被软链接调用时两者**永不相等** ⇒ `main()` 从不执行，
`npm run actions:policy:selftest` 零输出 exit 0 —— 恰与本文件头部契约「跳过必须打印理由，
不允许静默 exit 0」相悖。

修复：改为按路径比较（`fs.realpathSync` 两侧 + `fileURLToPath`，与 `scripts/backlog.mjs`、
`scripts/check-secrets.mjs` 一致），并回退到纯路径比较兜底 realpath 失败。

**负样本实证**：把守卫改回旧写法、在 `/tmp/a b 测试/`（含空格 + 中文）下跑 `--selftest`
⇒ **零输出、exit 0**，缺陷复现；修复版在同一路径下打印 18 例全绿。

### P1-2 策略零命中被误判为 `ok`

`evaluate()` 里匹配用精确字符串相等，当 `restricting.length > 0` 但 `GUARDED_WORKFLOWS`
无一文件命中任何 include 时，循环体一次都不执行，直接返回 `ok` 并打印「触发声明与事件白名单
一致」——从未比较过任何事件却宣称一致。策略是在代码之外被改的，这种「零命中」只能说明
**本门禁看不见它**。

修复：统计 `matchedPairs`，`restricting.length > 0 && matchedPairs === 0` ⇒ `undecidable`
（exit 2）；include 中出现无法与受保护表精确对应的模式（通配符 / 未纳管路径）⇒ 直接计入
`findings`（violation），不再静默 `continue`。

### 同步修的非阻断项

- **入口守卫的 S16 递归陷阱**：S16 用 `spawnSync` 子进程跑 `--selftest` 会无限递归
  （子进程再跑 selftest → 再 spawn）。加哨兵 argv `--selftest-child` 阻断递归。
  为什么用 argv 不用环境变量：新增 `PONY_*` 环境变量必须登记 `docs/contracts/env-vars.json`，
  否则 `npm run env:check` 判红（首版用了 `PONY_ACTIONS_POLICY_SELFTEST_CHILD`，CI 实测
  `[env-registry] FAIL 未登记环境变量` 后被换掉）——为测试内部哨兵引入公共命名面是过度设计。
- **错误分类收窄**：原先 catch 里对任意异常做 `/\b(403|404)\b/` 分类，策略详情读取若因
  「策略在列表与详情之间被删」返回 404，会被误判成「凭据无 admin（exit 0 跳过）」。
  现在**只有策略列表读取失败**才做权限分类，详情及后续一律 fail-closed → `undecidable`。
- **解析器两处补全**：带引号的事件键（`"workflow_run":`）原先被静默丢弃（假阴性方向 ——
  漏的正是该被白名单覆盖的事件）；块状列表 `on:\n  - push` 原先被误报「未解析出任何事件」。
  两者均已修，并补 S17/S18 锁定。
- **脚本改名 `scripts/check-actions-policy.mjs`**：原路径不匹配 `.github/redline-paths.txt`
  的 `scripts/check-*` 通配 ⇒ 后续若有人单独改它不会触发人工批准合并。改名后自动纳入红线，
  使「门禁自身受保护」与仓内既有 `check-*` 门禁同口径。
- **AGENTS.md §3 登记**：`npm run actions:policy` / `actions:policy:selftest` 补进门禁速查。

selftest 从 12 例增至 18 例（S13/S14/S15 锁零命中三形态、S16 锁入口守卫、S17/S18 锁解析器）。

### Alternatives considered

- **只在 selftest 里加断言，不改入口守卫**：拒绝。S16 只能发现「改了之后退化」，而旧守卫
  在 CI（Linux 无空格路径）下恰好能工作 ⇒ CI 永远绿、本地/Windows 永远静默，这条断言在
  CI 上根本发现不了问题。必须改实现。
- **用 `import.meta.url.endsWith(process.argv[1])` 之类的字符串兜底**：拒绝。仍是字符串比较，
  编码与路径规范化差异（`./`、`..`、尾斜杠、大小写盘符）会造成假匹配/假不匹配；按路径比较
  是语义正确的写法，且仓内已有两处先例。
- **零命中判 `skipped`（exit 0）而非 `undecidable`（exit 2）**：拒绝。`skipped` 语义是
  「仓库未启用该策略」（`restricting.length === 0`，合理跳过）；而「启用了但本门禁看不见」
  是**判不了**，必须让调用方知道，否则等于自己给自己发豁免。
- **把 include 通配符当违规而非不可判定**：这里选择了违规（`findings`）。通配符覆盖的
  workflow **不在受保护表里**，本门禁对它完全失明；报成违规是 fail-closed 方向，能把
  「策略改宽成 `.github/workflows/*`」这种逃逸显式暴露出来。
- **给详情读取的 404 也保留权限放过**：拒绝。那就把「策略被并发删除」这种 404 伪装成
  「没权限、跳过」，是假阴性。只有列表端点（`GET /actions/policies`）的 403/404 才是
  稳定的权限事实。
