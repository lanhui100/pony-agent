# Agent Note: 解耦 PR 审核受信执行面与 PR 差异基线

Status: implemented

## Problem

PR #375（[2026-12-28-pr-review-diff-visibility-cache-and-ci-crate-coverage.md](2026-12-28-pr-review-diff-visibility-cache-and-ci-crate-coverage.md)）合入 `main`（`5b7327d7`）修复无头审核“盲审”与缓存权限后，既已开启的 PR #374 重跑 `PR Review & Redline Gate`（Run `52309728330`）仍复现完全相同的盲审阻断。

根因在于 `.github/workflows/pr-review.yml` 将两个本应解耦的提交引用混绑为同一个 `pr.base.sha`：

1. **PR 差异基线**：用于计算 `base...head` 改动文件清单、红线匹配与审核 diff，必须锚定 PR 自身基线，避免将主干后续合入的无关改动混入该 PR。
2. **受信执行面（`trusted-base`）**：用于检出并构建 `pony` 审核二进制、计算缓存 key、加载 `.agents/skills/pr-review/SKILL.md` 与读取 `scripts/pr-review.mjs`、`.github/redline-paths.txt`、`scripts/ci-scope.mjs`。

当 PR 开启后未同步最新主干时，GitHub API 返回的 `pr.base.sha` 仍停留在旧提交（PR #374 为 `2c68c762`）。即使 `workflow_run` 运行在最新 `main`（`5b7327d7`），`pony-review` 仍会把 `trusted-base` 检出到旧 `pr.base.sha`，现场冷编一套不含 #375 修复的旧版 `pony` 二进制；同时 `redline-gate` 与 `resolve-review-target` 也继续读取旧版红线规则与分流脚本，既让主干审核器修复与规则收紧对存量 PR 失效，又因不同 PR 停在不同旧基线导致二进制缓存无法跨 PR 复用。

相关既有决策：
- [2026-12-16-review-gate-hardening.md](2026-12-16-review-gate-hardening.md)
- [2026-12-28-pr-review-diff-visibility-cache-and-ci-crate-coverage.md](2026-12-28-pr-review-diff-visibility-cache-and-ci-crate-coverage.md)

## Decision

1. **拆分受信执行面与 PR 差异基线（`.github/workflows/pr-review.yml`）**：
   - `redline-gate`、`resolve-review-target` 与 `pony-review` 三个 job 的 `trusted-base` 检出均固定使用 `${{ github.sha }}`（当前运行该 workflow 的受信默认分支最新提交），并显式校验 `git -C "$TRUSTED_WS" rev-parse HEAD == "$TRUSTED_SHA"`（不一致即 Fail-Closed）。
   - `scripts/pr-review.mjs`、`.github/redline-paths.txt`、`scripts/ci-scope.mjs` 与 `pony` 构建/缓存及工作区技能（`SKILL.md`）一律取自 `TRUSTED_SHA`（`${{ github.sha }}`），不再从陈旧 `PR_BASE_SHA` 提取。
   - `--base "$PR_BASE_SHA" --head "$PR_HEAD_SHA"` 继续保留 PR 自身基线与头提交，确保 diff、红线与变更面判定严格只涵盖当前 PR 自身改动。
2. **维持对象库完备与零检出隔离**：
   - `pony-review` 仅通过本地 `git -C "$TRUSTED_WS" fetch --no-tags "$PR_HEAD_WS" HEAD` 将 PR head 提交对象导入受信工作区对象库，不向 `trusted-base` 工作树检出任何 PR 文件。
   - 若 PR 目标非默认分支或存在跨分支历史导致 `trusted-base` 缺少 `PR_BASE_SHA^{commit}`，从隔离的 `pr-head` 补导该提交对象（先写临时 ref `refs/pony-import/pr-base` 再本地 fetch，避免裸 SHA fetch 兼容性差异），并强制验证 `PR_BASE_SHA^{commit}`、`PR_HEAD_SHA^{commit}` 与 `merge-base` 均存在，否则 Fail-Closed。
3. **同提交机械守卫（`scripts/pr-review.spec.mjs`）**：
   - 新增 Section 11 回归测试：静态断言 `.github/workflows/pr-review.yml` 三处 `trusted-base` 均锁定 `github.sha`、禁止从 `PR_BASE_SHA` 提取脚本与规则、保留 `--base "$PR_BASE_SHA"` 差异基线；并用真实双仓临时环境模拟「主干已前进且收紧红线、滞后 PR 导入对象库至最新主干」，验证 diff 仅含 PR 自身改动、工作树零 PR 文件且命中主干最新红线规则。

## Alternatives considered

1. **不改 `pr-review.yml`，要求所有存量 PR 每次主干更新审核器后手动 rebase/merge `main`**。否决：人工成本高且容易遗忘；更严重的是安全侧红线规则（`.github/redline-paths.txt`）或审核脚本修补后，未同步的老 PR 仍会按旧规则放行，违背“受信门禁以主干最新规则为准”的安全假设，且不同老 PR 各自冷编旧版 `pony` 会反复浪费 runner 时间与缓存配额。
2. **将 `--base` 也统一改成 `github.sha`（最新 `main`）而非 `pr.base.sha`**。否决：使用三点 diff `main...pr_head` 虽在大多数快进场景等价于 `merge-base(main, pr_head)..pr_head`，但对目标分支非 `main` 或含反向合并提交的 PR 会算错差异范围；保留 `pr.base.sha` 作为差异基准、仅将执行环境与规则锁定到 `github.sha` 职责最清晰且零误算风险。
3. **直接把 PR head 检出到审核工作区运行 `pony`**。否决：破坏 [2026-12-16-review-gate-hardening.md](2026-12-16-review-gate-hardening.md) 建立的 P0 隔离边界，会导致 `pony` 读取 PR 中被篡改的 `AGENTS.md` / `SKILL.md` / `.cargo/config.toml`。

## Consequences

- 正面：主干合入审核器修复、缓存优化或红线规则收紧后，所有已开启且未同步的存量 PR 重跑即可立即生效；所有并发与存量 PR 共享同一份最新 `main` 的 `pony` 二进制缓存，消除重复冷编。
- 代价：`redline-gate` 与 `resolve-review-target` 新增一次 `fetch-depth: 1` 浅检出（耗时约 2 秒）；本 PR 命中 `.github/redline-paths.txt`（`.github/workflows/**`），审核通过后需人工确认合并。
- 机械门禁覆盖：`npm run review:pr:selftest`、`npm run actions:policy`、`npm run adr:check`、`bash .meta/gates/backlog-gate.sh`、`npm run git:guard:selftest`。
