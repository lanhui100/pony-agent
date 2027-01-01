# Agent Note: 加固 Pony Agent Review 受信隔离、红线阻断与自动合并 SHA 锁定

Status: implemented

## Problem

在 `.github/workflows/pr-review.yml` 与 `scripts/pr-review.mjs` 引入 `pull_request_target` 与自动 Squash 合并后（见 [2026-12-15-auto-merge-and-pony-agent-review.md](2026-12-15-auto-merge-and-pony-agent-review.md)），安全审计发现四类可被绕过或导致错误合并的漏洞：

1. **P0-1 受信构建被父目录 PR 配置污染**：`ponycli-review` 先把 PR head 检出到 `$GITHUB_WORKSPACE` 根，再把受信 base 检出到 `$GITHUB_WORKSPACE/trusted-base`。Cargo 会向上递归读取祖先目录的 `.cargo/config.toml`，导致 PR 分支可通过篡改 `.cargo/config.toml`（如 `rustc-wrapper` / `linker`）在 `trusted-base` 构建 `ponycli` 时执行不可信代码。
2. **P0-2 评审工作区读取 PR 不可信指令**：审核脚本以 `$GITHUB_WORKSPACE`（PR head）作为 `--workspace` 传入 `ponycli -w`，使评审器加载 PR 分支中的 `.agents/skills/pr-review/SKILL.md`、`AGENTS.md` 等工作区指令，可被提示词注入篡改审核结论。
3. **P0 红线自动放行与输出未闭环**：`resolveMergeDecision` 忽略了 `.github/redline-paths.txt` 命中结果，且 `auto-merge` job 仅看 `ponycli-review` 退出码，修改 CI/门禁/沙箱/供应链的高危 PR 仍可自动合并。
4. **P1-1 / P1-2 自动合并竞态与草稿 PR 处理缺陷**：`revoke-auto-merge` 将 `--disable-auto` 失败降级为 warning 放行，无法区分「未启用」与「权限/网络失败」；`auto-merge` 未校验当前 PR head 是否等于已审核 SHA，也未传入 `--match-head-commit`；草稿 PR 未监听 `ready_for_review` 且武装 auto-merge 会直接报错。

## Decision

本决策**部分取代** [2026-12-15-auto-merge-and-pony-agent-review.md](2026-12-15-auto-merge-and-pony-agent-review.md) 中的红线路径放行与自动合并判定部分，保留其 `pull_request_target` 受信 base 骨架与 `Pony Agent Review` 命名，并落地以下加固：

1. **构建与检出双子目录隔离（P0-1）**：`.github/workflows/pr-review.yml` 中 `redline-gate` 与 `ponycli-review` 均将 PR head 检出到 `path: pr-head`（`fetch-depth: 0`），受信 base 检出到 `path: trusted-base`（`fetch-depth: 0`）；并新增显式断言步骤确认 `$GITHUB_WORKSPACE/.cargo/config.toml` 与 `$GITHUB_WORKSPACE/.cargo` 不存在，消除 Cargo 配置向上继承风险。
   - **实测回退（2026-12-16）**：#290 曾把 `trusted-base` 改检到 `${{ runner.temp }}/trusted-base`，实跑直接 `##[error]Repository path '/home/runner/work/_temp/trusted-base' is not under '/home/runner/work/pony-agent/pony-agent'`（`actions/checkout@v4` 硬限制，job 12 秒即 fail-closed）。已回退为本条的双并列子目录 + 根 `.cargo` 断言；`Build ponycli` 步骤补 `working-directory: trusted-base` 与 `$PWD` 必须是 workspace 子目录的纵深防御断言。
2. **评审工作区锁定受信 base（P0-2）**：`ponycli-review` 仅通过本地 `git -C trusted-base fetch --no-tags "$GITHUB_WORKSPACE/pr-head" HEAD` 将 PR head 对象导入受信 base 对象库并验证 `merge-base` 存在（失败即 fail-closed），不向 `trusted-base` 工作树检出任何 PR 文件；`scripts/pr-review.mjs` 与 `ponycli` 均以 `$GITHUB_WORKSPACE/trusted-base` 为 `--workspace`，保证审核技能与治理规则均取自受信 base。
3. **红线路径恢复阻断自动合并**：`scripts/pr-review.mjs` 的 `resolveMergeDecision(report, redlineMatched)` 在 `!report.pass` 返回 `changes_requested`，在 `redlineMatched.length > 0` 返回 `needs_human_approval`，仅在无阻断且未命中红线时返回 `auto_merge`；Markdown 报告同步恢复 `⚠️ PASS (Needs Human Approval)` 徽标与「命中红线路径（需人工确认合并，不自动合并）」说明，同步更新 `.github/redline-paths.txt` 头注释与 `.agents/skills/pr-review/SKILL.md`。**（2027-01-01 部分取代：经过 Pony Agent Review 且 PASS 的 PR 已全部放开自动合并，红线路径仅保留强制审查与高风险提示，见 [2027-01-01-auto-merge-all-reviewed-prs.md](2027-01-01-auto-merge-all-reviewed-prs.md)。）**
4. **审核输出与自动合并消费闭环**：`scripts/pr-review.mjs` 在完整审核路径（含空 diff 早退分支与正常分支）通过 `--github-output` 追加写入 `merge_decision` 与 `reviewed_head`；`ponycli-review` job 导出这两个 output。合并 #290 后 `auto-merge` 的 `if` 改为两条正当形态：① 审查真跑了且 `result == 'success' && merge_decision == 'auto_merge'`；② 审查因纯文案面正当跳过（`result == 'skipped' && review-scope.needs_review == 'false' && redline-gate.redline_hit == 'false'`，此时锁定 `github.event.pull_request.head.sha`）。两条形态都要求 `redline-gate` / `revoke-auto-merge` / `review-scope` 三者 `result == 'success'`，并显式写 `!cancelled()`——因为一旦写状态函数就会丢掉 GitHub 隐式的 `success()`，不逐条写回等于把 fail-closed 门禁改成 fail-open。
5. **撤销 fail-closed 与 head SHA 锁定（P1-1）**：`revoke-auto-merge` 先通过 `gh pr view --json autoMergeRequest --jq '.autoMergeRequest != null'` 精确区分「未启用（exit 0）」与「查询失败（fail-closed exit 1）」；已启用时最多 3 次执行 `--disable-auto`（间隔 2s/4s），仍失败则 exit 1。`auto-merge` 在武装前比对 `gh pr view --json headRefOid` 与 `reviewed_head`（为空或不等即 exit 1），并通过 `gh pr merge --squash --auto --delete-branch --match-head-commit "$REVIEWED_SHA"` 锁定合并提交。
6. **草稿 PR 友好跳过与 ready 重审（P1-2）**：`on.pull_request_target.types` 增加 `ready_for_review`；`auto-merge` 先查询 `gh pr view --json isDraft`，为 `true` 时打印提示并 `exit 0` 跳过武装，转为 Ready 后由 `ready_for_review` 重新触发完整审核与自动合并判定。

## Alternatives considered

1. **将 `trusted-base` 检出到 `$RUNNER_TEMP` 目录隔离父目录 `.cargo/config.toml`**。否决：`actions/checkout@v4` 限制 `path` 必须位于 `$GITHUB_WORKSPACE` 内，不支持 `$RUNNER_TEMP`；改为双并列子目录 `pr-head/` + `trusted-base/` 加根路径断言，同样阻断 Cargo 向上继承且兼容 `actions/checkout`。
2. **将红线命中直接设为 `ponycli-review` 退出码非零（整 job 判红）**。否决：红线路径的 PR 在代码质量审核通过时本身并非缺陷，整 job 判红会误导作者与必需检查状态；改由 `merge_decision=needs_human_approval` 阻断 `auto-merge` 并展示明确徽标，保留人工确认合并通道。
3. **保留 `revoke-auto-merge` 的 `|| true` 告警模式，仅在 `auto-merge` 端加 `--match-head-commit`**。否决：若提交 A 已武装 auto-merge，提交 B 审核失败且撤销被静默跳过，则旧 auto-merge 仍可能在必需检查通过后将提交 B 自动合入；必须先查询 `autoMergeRequest` 状态并对真实撤销失败 fail-closed。

## Consequences

- 正面：阻断 PR 通过 `.cargo/config.toml` 执行构建期代码或通过 PR 内指令污染评审器的两条 P0 攻击面；命中 CI/门禁/沙箱/供应链红线路径的 PR 不再自动合并；消除新提交撤销失效与 head 漂移竞态；草稿 PR 不再在 `auto-merge` 报错。
- 代价：命中 `.github/redline-paths.txt` 的 PR 需由维护者人工确认后点 Merge（符合高风险路径治理预期）；`ponycli-review` 需完整拉取 `trusted-base` 历史以支持 `merge-base` 与三点 diff。
- 远端规则建议（本次不直接修改远端 Repository Ruleset）：建议将 `Pony Agent Review` 加入 `main` 分支 ruleset 的 required status checks，确保即便人工手动合并或 `auto-merge` 未触发，未通过 Pony Agent Review 的 PR 也无法合入。查看当前 ruleset 并更新的参考命令：
  - 查看：`gh api repos/lanhui100/pony-agent/rulesets`
  - 更新对应 ruleset 的 `required_status_checks`（在现有检查列表中追加 `{"context": "Pony Agent Review"}`）：`gh api -X PUT repos/lanhui100/pony-agent/rulesets/<RULESET_ID> --input <updated-ruleset.json>`
