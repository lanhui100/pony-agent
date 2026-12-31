# Agent Note: 合并后本地分支清理覆盖无 worktree 分支并立为收口规则

Status: implemented

## Problem

仓库远端开启「合并后自动删除源分支」且审查机器人带 `--delete-branch` 合并，PR 合入远端后源分支在 GitHub 上即刻消失（本地显示 `gone`）。但平台删的只是远端引用，本机仓库里的同名本地分支仍会滞留；项目唯一的清理入口 `npm run git:prune`（`scripts/git-prune-worktrees.mjs`）此前只遍历 `git worktree list --porcelain` 里的工作树，对「已经合并且没有任何 worktree 检出」的普通本地分支完全失明。实证：`feat/release-manifest-surface-field`（PR #397 已合并）与 `fix/jobs-audit-pid-file-race`（PR #398 已合并）两条本地分支在 dry-run 中未进入候选，输出「可安全清理=0」，只能人工 `git branch -D`。

## Decision

1. `scripts/git-prune-worktrees.mjs` 新增纯分类函数 `classifyUnattachedBranches`：扫描本机该仓库的全部 `refs/heads`，跳过已挂在 worktree 上的分支（仍由 `classifyPruneCandidates` 负责），只把满足以下条件的无 worktree 分支列为候选——不是受保护分支（`main/master/develop/dev/production/release`）、无未关闭 PR、且该分支有已合并且无 open 的 PR 或提交已是 `origin/main` 祖先。
2. `runCli` 用 `git for-each-ref refs/heads` 取本地分支全集，对无 worktree 分支同样计算 `origin/main` 祖先关系，合并两类分类结果统一输出；`--apply` 时对无 worktree 候选只执行 `git branch -D`，不触碰工作区。dry-run 输出用「(无 worktree 的本地分支)」标注。
3. 单测 `scripts/git-prune-worktrees.spec.mjs` 追加正负样本：PR 合并可清理、祖先可清理、受保护分支保留、有 open PR 保留、未合入保留、已挂 worktree 分支不被本函数重复判定。
4. 把「PR 合并后清理本机已合并本地分支」立为 Git 收口规则，同步写入 `AGENTS.md` 第 4 节与 `.agents/skills/git-flow/SKILL.md` 的收口步骤：合并后跑 `npm run git:prune`（dry-run）确认，再 `npm run git:prune:apply`；仍默认只读，不接钩子自动执行。

## Alternatives considered

1. **只靠人工 `git branch -D` 清理**。否决：已合并分支在 Squash 合并下被 `git branch --merged` 判为未合入，靠人记会持续滞留（本仓历史上滞留过 30 个已合并 worktree），且本次两条分支就是实证。
2. **在 `post-merge`/定时任务里自动执行 `--apply`**。否决：删除本地分支不可逆且依赖 GitHub 查询与工作树/进程状态；脚本现有安全不变量足够保守，但仍保留「先 dry-run 再由人批准 apply」的两段式，避免后台静默误删。
3. **让脚本同时清理远端分支**。否决：远端「合并后自动删分支」已由仓库设置与审查机器人覆盖，且远端删除超出本脚本只读本机仓库的边界。

## Consequences

- 正面：`npm run git:prune` 的扫描面覆盖本机该仓库的所有已合入本地分支（无论是否挂 worktree），合并后收口有可执行的机械入口。
- 代价：脚本多一次 `git for-each-ref` 与对无 worktree 分支的 `merge-base` 判定；受保护分支名单维护在脚本常量 `PROTECTED_BRANCHES` 中。
- 机械门禁：`npm run git:prune:selftest`（已接入 `npm run verify` 与 CI governance）。
