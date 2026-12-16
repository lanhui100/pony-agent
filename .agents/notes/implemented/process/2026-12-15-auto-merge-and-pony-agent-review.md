# Agent Note: 取消人工合并审批并更名为 Pony Agent Review

Status: implemented

> **部分取代（2026-12-16）**：红线路径恢复阻断自动合并、auto-merge 消费受信审核输出/HEAD 锁定/撤销 fail-closed/草稿 PR 处理见 [2026-12-16-review-gate-hardening.md](2026-12-16-review-gate-hardening.md)。下文 Decision 第 1 条与 Consequences 末条的红线自动放行部分已被取代，其余设计仍有效。

## Problem

AI coding 的产出速度已超过人工逐个审核并点合并的能力：只要 PR 需要人批准或人工点 Merge，吞吐上限就被人力卡住，队列积压。原流程里有两处人工节点：命中 `.github/redline-paths.txt` 的 PR 被打 `needs-human-approval` 标签并判定 `merge_decision=needs_human_approval`，以及所有 PR 最终靠人工在 GitHub 点 Squash and merge。

同时审核检查名 `ponycli Headless Review` 指向实现方式（`ponycli` 的无头调用）而非职责本身，容易与 `ponycli` 其他无头命令混淆。

## Decision

1. **红线路径不再阻断自动合并**：`.github/workflows/pr-review.yml` 删除 `needs-human-approval` 打标步骤；`scripts/pr-review.mjs` 的 `resolveMergeDecision` 在审核 PASS 时一律返回 `auto_merge`（`changes_requested` 仅由 blockers 触发），红线命中保留在 `redline_matched` 与评论中作为重点核查提示。**（2026-12-16 部分取代：红线命中已恢复返回 `needs_human_approval` 并阻断自动合并，见 [2026-12-16-review-gate-hardening.md](2026-12-16-review-gate-hardening.md)。）**
2. **审核通过后自动 Squash 合并**：`pr-review.yml` 的审核 job 在 secrets 已配置且审核退出码为 0 时执行 `gh pr merge --squash --auto --delete-branch`，启用 GitHub auto-merge；由 GitHub 等待 `verify`、`governance`、`release-check` 等全部必需检查通过后再合并，不绕过任何 CI 门禁。审核失败/Fail-Closed 仍 exit 1 阻断（契约不变）。
3. **名称改为 Pony Agent Review（实质不变）**：workflow job 名、步骤名、脚本输出与 Markdown 报告标题、`pr-review` 技能描述及 `AGENTS.md` / `git-flow` 流程文档中的 `ponycli Headless Review` 统一改为 `Pony Agent Review`；执行实体仍是无头只读 `ponycli` 调用与同一 JSON Schema。
4. 旧决策 [2026-12-13-cli-headless-review-pipeline.md](2026-12-13-cli-headless-review-pipeline.md) 中的红线分级人工审批部分由本条取代，其余流水线设计不变。
5. **受信 base 与最小权限（防 PR 自审自批）**：workflow 改用 `pull_request_target`，门禁定义始终取自受信 base；审核脚本/红线规则从 base 提交读取，缺失即 Fail-Closed、不回退 PR 工作区文件；`ponycli` 从独立的受信 base checkout 构建，PR head 仅作只读审阅对象；所有 checkout 设 `persist-credentials: false`；写权限只授予不检出、不执行 PR 代码的 `auto-merge` / `revoke-auto-merge` job，审核 job 仅保留 `contents: read + issues: write`。
6. **失效复审撤销 auto-merge**：每次新提交先由 `revoke-auto-merge` 执行 `gh pr merge --disable-auto`，审核通过后 `auto-merge` 再重新武装，避免「提交 A 通过已武装 auto-merge → 提交 B 审核失败仍被合并」。

## Alternatives considered

1. **保留红线路径人工审批，其他 PR 自动合并**。否决：AI coding 速度已超过人工审核能力，红线路径恰好包含高频的门禁、脚本与工具链改动，保留人工节点仍会成为吞吐瓶颈；审核质量由 Pony Agent Review 模型与全部必需 CI 检查共同把关。
2. **审核通过后直接 `gh pr merge --squash` 立即合并**。否决：会绕过尚未完成的 `verify`、`governance`、`release-check` 等必需检查；改用 GitHub auto-merge（`--auto`）在全部必需检查通过后合并，保持门禁约束。
3. **只改检查显示名与文案，保留 `needs_human_approval` 判定**。否决：`merge_decision` 字段与 `needs-human-approval` 标签仍会驱动下游按人工审批处理，名称与行为口径不一致。
4. **继续只在文档里强调人工合并，不改 workflow**。否决：workflow 是 PR 合并入口，人工节点必须从 workflow 与脚本判定面移除才真正生效。
5. **保留 `pull_request`（执行 PR 版本 workflow）并只做文案改名**。否决：PR 可自改 workflow 绕过审核或直接自合（实测审核 P0）；改用 `pull_request_target` 受信 base 定义 + 最小权限 + 独立 auto-merge job，在不恢复人工审批的前提下补上确定性自改保护。

## Consequences

- 正面：同仓 PR 在审核通过且全部必需检查绿后自动 Squash 合并并删除源分支，人工只处理审核阻断项（`changes_requested`），吞吐不再被点 Merge 卡住。
- 依赖：仓库需开启 Allow auto-merge；未开启时 workflow 的 auto-merge 步骤失败并打印 `::error::`，不会静默跳过或绕过门禁。
- 红线路径仍有审核模型重点核查提示，但不再确定性阻断；修改门禁/审核脚本的 PR 也会在模型确认 PASS 后自动合并，属已接受的权衡。**（2026-12-16 修订：红线路径命中已恢复为确定性阻断自动合并，修改门禁/审核脚本的 PR 需人工确认合并，见 [2026-12-16-review-gate-hardening.md](2026-12-16-review-gate-hardening.md)。）**
