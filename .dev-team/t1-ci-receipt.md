# T1 交付收据 · 审核流水线与自动合并加固（executor-ci）

- 任务 ID：`task-f745d644-a735-4d09-883f-27b64a541f76`
- 执行者：`executor-ci`
- 分支：`fix/audit-p0-p2`

## 修改文件清单（全部位于 write_scopes + 本收据）

1. `.github/workflows/pr-review.yml`
2. `scripts/pr-review.mjs`
3. `scripts/pr-review.spec.mjs`
4. `.github/redline-paths.txt`
5. `.agents/skills/pr-review/SKILL.md`
6. `.agents/notes/implemented/process/2026-12-16-review-gate-hardening.md`（新建）
7. `.dev-team/t1-ci-receipt.md`（交付收据）

## 契约矩阵逐条核对（C1–C7）

| ID | 状态 | 实现位置与摘要 |
|---|---|---|
| C1 | 已完成 | `.github/workflows/pr-review.yml`：`redline-gate` 与 `ponycli-review` 的 PR head checkout 均改为 `path: pr-head`（`fetch-depth: 0`），trusted base 保持 `path: trusted-base`（`fetch-depth: 0`）；两个 job 均新增根工作区 `.cargo/config.toml` / `.cargo` 不存在断言步骤；`cargo build` 仍在 `working-directory: trusted-base` 执行；移除 `redline-gate` 废弃 `outputs`。 |
| C2 | 已完成 | `.github/workflows/pr-review.yml`：`ponycli-review` 审核前校验 `pr-head` HEAD 等于 `PR_HEAD_SHA`，执行 `git -C "$TRUSTED_WS" fetch --no-tags "$PR_HEAD_WS" HEAD` 导入对象并验证 `${PR_HEAD_SHA}^{commit}` 与 `merge-base "$PR_BASE_SHA" "$PR_HEAD_SHA"`（均 fail-closed）；从 `trusted-base` 提取受信脚本/红线文件，并以 `--workspace "$TRUSTED_WS" --ponycli-bin "$TRUSTED_WS/target/debug/ponycli"` 运行审核。 |
| C3 | 已完成 | `scripts/pr-review.mjs`：`resolveMergeDecision(report, redlineMatched)` 恢复 `!report.pass -> "changes_requested"`、`redlineMatched.length > 0 -> "needs_human_approval"`、否则 `"auto_merge"`；`renderMarkdownReport` 恢复 `⚠️ PASS (Needs Human Approval)` 徽标与「命中红线路径（需人工确认合并，不自动合并）」行文案；`scripts/pr-review.spec.mjs` 同步更新并扩展红线断言。 |
| C4 | 已完成 | `scripts/pr-review.mjs`：新增 `appendGithubReviewOutput`，在空 diff 早退分支与正常审核分支均向 `--github-output` 追加写入 `merge_decision=<value>` 与 `reviewed_head=<headRef>`（保留 `--check-redline-only` 现有输出不变）；`.github/workflows/pr-review.yml` `review` 步骤传入 `--github-output "$GITHUB_OUTPUT"`，`ponycli-review` 导出 `merge_decision` / `reviewed_head`，`auto-merge` 的 `if` 条件增加 `needs.revoke-auto-merge.result == 'success' && needs.ponycli-review.outputs.merge_decision == 'auto_merge'`；`scripts/pr-review.spec.mjs` 覆盖 PASS / 空 diff / 红线三类 `--github-output` 断言。 |
| C5 | 已完成 | `.github/workflows/pr-review.yml`：`revoke-auto-merge` 先查 `gh pr view "$PR_URL" --json autoMergeRequest --jq '.autoMergeRequest != null'`（查询失败 exit 1，false exit 0，true 最多 3 次 `--disable-auto` 间隔 2s/4s，全失败 exit 1）；`auto-merge` 校验 `REVIEWED_SHA` 非空且与 `headRefOid` 相等（不等 exit 1），并以 `--match-head-commit "$REVIEWED_SHA"` 武装 auto-merge。 |
| C6 | 已完成 | `.github/workflows/pr-review.yml`：`on.pull_request_target.types` 增加 `ready_for_review`；`auto-merge` 先查询 `gh pr view --json isDraft --jq '.isDraft'`，为 `true` 时打印提示并 `exit 0` 跳过武装。 |
| C7 | 已完成 | 新建 `.agents/notes/implemented/process/2026-12-16-review-gate-hardening.md`（含 `Status: implemented`、`## Problem`、`## Decision`、`## Alternatives considered`、`## Consequences`、部分取代说明与 ruleset required checks 建议命令）；更新 `.github/redline-paths.txt` 首行注释与 `.agents/skills/pr-review/SKILL.md` 红线/受信隔离说明。 |

> 注：旧 ADR `.agents/notes/implemented/process/2026-12-15-auto-merge-and-pony-agent-review.md` 不在 T1 `write_scopes` 内，未做编辑；新 ADR 已显式链入并注明部分取代关系，如需反向补链可由 Lead 统一处理。

## 验证命令与机审结果

| 验证项 | 命令 | Exit Code | 关键输出 |
|---|---|---|---|
| pr-review 单测 | `node scripts/pr-review.spec.mjs` | `0` | `pr-review.spec.mjs: ALL PASS` |
| guidelines 单测 | `node scripts/pr-review-guidelines.spec.mjs` | `0` | `pr-review-guidelines.spec.mjs: ALL PASS` |
| YAML + bash -n + 契约断言 | `python3` 解析 `.github/workflows/pr-review.yml`（PyYAML + 逐 step `bash -n` + checkout 路径/outputs/if 断言） | `0` | `YAML + bash -n + contract assertions: ALL PASS` |
| ADR 校验 | `bash .agents/skills/write-adr/verify-note.sh .agents/notes/implemented/process/2026-12-16-review-gate-hardening.md && npm run adr:check` | `0` | `verify-note: 全部通过` + `归档封印：通过（121 条）` |
| 空白与格式检查 | `git diff --check -- <T1 6 files>` | `0` | 无输出（通过） |
| 隔离 fetch 冒烟 | 本地临时双仓模拟 `trusted-base` + `pr-head`（detached HEAD）本地 `fetch HEAD` + `merge-base` + 三点 diff | `0` | `ISOLATED_FETCH_SMOKE: PASS` |
