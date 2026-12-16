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

2. **加一条机械门禁** `scripts/actions-policy-check.mjs`：解析 `.github/workflows/pr-review.yml` 的 `on:` 事件集合，与仓库 Actions 策略的 `allowed_events` 逐项比对，缺项即非零退出。理由：这条依赖**结构上不可能靠 review 兜住**——策略在 GitHub 仓库设置里、不在代码里，改 workflow 的人看不到它，改策略的人看不到 workflow。只有机器比对能拦住第二次。

3. **修复顺序记入操作纪律**：遇到 `startup_failure` 时，先 `GET /actions/policies`，再怀疑 YAML。`startup_failure` 的定义就是「run 在 job 创建之前终止」，所以 `runs-on`、runner 资源、`continue-on-error`、重试全都不适用。

## Alternatives considered

- **删掉 `workflow_run` 触发，退回单一 `pull_request_target`**：拒绝。两段式是 #298 的正当设计（轻量红线段即时跑、高成本 LLM 审核段等 CI 绿），退回等于放弃「CI 未绿不烧 token」这条收益，且要重写已上线的 gate 逻辑。根因是策略漏配，不是设计错。
- **把策略放宽成不限事件（删掉 `restrict_action_events` 规则）**：拒绝。这条策略存在的意义就是限制 `pull_request_target` 的暴露面（brownout 期间的必要措施）；为了少维护一行白名单而整体撤掉限制，是拿安全边界换省事。
- **只加文档说明「改 workflow 触发要同步策略」，不加门禁**：拒绝。这正是本次失败的模式——#298 的作者完全知道自己在加 `workflow_run`，缺的不是知识而是提醒机制；而策略在仓库设置里、workflow 在代码里，两侧天然看不到对方。文档提醒在这种跨边界依赖上历史命中率极低。
- **把审核段改回 `pull_request_target` 触发、在 job 内轮询等 CI 绿**：拒绝。轮询要自己实现等待与超时，且 `pull_request_target` 下拿不到 CI 的 conclusion 事件，等于用 40 分钟 job 时间去模拟一个 GitHub 原生事件。原生 `workflow_run` 就是为这个场景设计的。
- **门禁做成「workflow 里声明期望事件、CI 侧读 API 比对」**：暂缓。当前只有一份 workflow 用到 `restrict_action_events`，本地脚本足够；等到第二份 workflow 需要策略时才值得引入声明式配置，现在引入是 YAGNI。
