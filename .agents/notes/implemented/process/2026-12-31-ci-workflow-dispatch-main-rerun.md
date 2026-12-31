# Agent Note: CI 工作流增加 `workflow_dispatch`，给自动合并后的主干补跑入口

Status: implemented

## Problem

自动合并（`pr-review.yml` 的 auto-merge job）用的是仓库 `GITHUB_TOKEN`（`GH_TOKEN: ${{ github.token }}`）。GitHub 规定由 `GITHUB_TOKEN` 触发的推送不会引发新的工作流运行，于是自动合并进 `main` 的提交**一条 CI 都没有**：2026-12-31 合并的 #398（`e6c4dd6c`）在 Actions 里 `total_count=0`，同一时间主干最后一次 `CI` 记录仍是修复前的 `32973c76`（failure）。而 `ci.yml` 只有 `push` / `pull_request` 两个触发，既无法人工补跑，也让「主干 CI 是否绿」在自动合并路径上不可验证——#398 的树与通过 CI 的 PR 头 `f50c909e` 完全一致（tree `407c6684`），但主干没有一份属于它自己的执行记录。

## Decision

1. `.github/workflows/ci.yml` 的 `on:` 增加 `workflow_dispatch:`（无入参），作为主干补跑的唯一人工入口。
2. `workflow_dispatch` 事件下 `github.event.before` 与 `github.event.pull_request.base.sha` 都为空，`scripts/ci-scope.mjs` 的 `resolveBase` 返回 null 后落到既有的 `no-base` fail-safe 分支（`needs_*` 全真 ⇒ 跑全量），不需要改 `ci-scope.mjs`。
3. 不改自动合并的令牌：仍用 `GITHUB_TOKEN`，不引入 PAT/App 凭据（见备选 1）。

## Alternatives considered

1. **给 auto-merge 换 PAT/App 令牌，让自动合并也触发 `push` 工作流**。否决：要在仓库 secrets 里长期存放一个带 `workflow` 权限的凭据，爆炸半径大于收益；且「自动合并必跑主干 CI」会让每次合并多一次全量 Linux+Windows 跑批（~25 分钟/次），性价比不如按需补跑。将来若要强制，再单独落条.
2. **在 `pr-review.yml` 的 auto-merge job 末尾调 `gh workflow run CI --ref main`**。否决：这把两个工作流耦合进同一条链，任一步失败都要额外 fail-closed 判定；手动入口更简单，也能覆盖「非自动合并场景下的主干补跑」。
3. **改成 `workflow_run` 由 PR 审核完成后触发**。否决：`workflow_run` 只认 `pr-review.yml` 在策略白名单里（策略 34251），给 `ci.yml` 加它需要同时改仓库级 Actions 事件策略（`.meta` 之外的边界），跨边界成本高于一个手动入口。
4. **什么都不做，接受「自动合并后主干无 CI」**。否决：#398 就是实证——主干上一次记录停在修复前的红色失败，无法区分「已修好但没跑」和「还坏着」。

## Consequences

- 正面：主干任何提交都能用 `gh workflow run CI --ref main` 补跑并拿到全量绿灯；`ci-scope` 的 fail-safe 分支天然兜住空 base。
- 代价：需要有人（或 Agent）记得在自动合并后补跑；这不是自动的。
- 红线提示：本改动命中 `.github/workflows/**`，PR 审核通过后仍需人工确认合并。
- 机械门禁：`bash scripts/ci-scope.spec.sh`、`npm run actions:policy:selftest`、`bash .agents/skills/write-adr/verify-note.sh`。
