---
name: git-flow
description: 何时用：多会话/多 worktree 并行开发时的 git 操作——开分支、提交、推送、提 PR、合并、发版，或遇到「不能推 main」「钩子拦截了提交」「worktree 怎么收口」这类问题时。单人 + 多 AI 会话场景下的主干单线契约，含直推拦截与发版路径。
---

# git-flow —— 多会话并发 git 操作手册

契约真源：[ADR 2026-11-18-multi-session-git-contract](../../notes/implemented/process/2026-11-18-multi-session-git-contract.md)。
常载摘要见根 `AGENTS.md` 第 4 节。冲突时以 ADR + `scripts/git-guard.mjs` 代码为准。

## 四条不可协商的规则

1. 写会话隔离**按需**：单会话串行时直接在主工作区开分支；同一时刻 ≥2 个会话写代码时，
   后加入者必须开 worktree（主工作区不与他人共用索引）。回退条件见
   [2026-11-20-worktree-on-demand](../../notes/implemented/process/2026-11-20-worktree-on-demand.md)。
2. 分支名 `<类型>/<任务号或主题>`；提交信息 Conventional Commits。
3. `main` 只能经 PR 前进；同仓 PR 在 Pony Agent Review 通过后由 GitHub auto-merge 自动 Squash 合并且删除源分支（等全部必需检查绿后生效，不绕过门禁）；命中 `.github/redline-paths.txt` 的 PR 仍强制走 Pony Agent Review 并在提示词中标注高风险路径，审核 PASS 后同样放开自动合并（不再要求人工授权）。
4. 发版只额外推 tag，不推进 `main` 历史。

## 日常流程

```bash
# 1) 开分支：单会话直接在主工作区切（无需 worktree）
git -C ~/pony-agent fetch origin main
cd ~/pony-agent
git switch -c feat/B999-my-change origin/main

# 1b) 仅并发场景（已有别的会话在写本仓）才建隔离 worktree，见 worktree-on-demand ADR
# git worktree add -b feat/B999-other ~/pony-agent-worktrees/B999-other origin/main
# cd ~/pony-agent-worktrees/B999-other

# 2) 干活 + 提交（钩子自动跑：敏感信息 / 产物卫生 / 尾随换行 / 提交信息规范）
git add <paths>
git commit -m "feat(tui): 一句话说清改了什么"

# 3) 推送 + 开 PR（pre-push 会拒绝无关分支名与历史改写）
git push -u origin feat/B999-my-change
gh pr create --fill

# 4) Pony Agent Review 通过后自动启用 GitHub Squash auto-merge；等全部必需检查（verify 等）绿后自动合并（命中 redline-paths 仍强制审查，审核通过后同样自动合并）
#    纯文档/账本 PR 只跑轻量门（ci-scope 判定），代码 PR 才跑全量 Rust

# 5) 收口
git -C ~/pony-agent switch main && git -C ~/pony-agent pull --ff-only
git -C ~/pony-agent branch -d feat/B999-my-change
# 并发 worktree 才需要（主干 Squash 合并后建议先 dry-run 巡检再 --apply）：
# git -C ~/pony-agent worktree remove ~/pony-agent-worktrees/B999-other
# npm run git:prune && npm run git:prune:apply
```

## 被钩子拦下时怎么判断

| 拦截信息 | 含义 | 正确处理 |
|---|---|---|
| 禁止提交构建/运行产物目录 | 暂存区混入 `target*/`、`dist/`、`coverage/`、`sessions/` | `git restore --staged <path>`，检查 `.gitignore` |
| 文件必须以恰好一个换行符结尾 | 文本文件尾部 0 个或 ≥2 个换行 | 修文件，别用 `--no-verify` |
| 禁止提交超过 20MB 的文件 | 大资源入库 | 单独评审其版本管理策略（不要硬塞） |
| 提交信息不符合 Conventional Commits | 首行不是 `<type>(<scope>): <subject>` | 改信息；merge/fixup 前缀已豁免 |
| 禁止直接推送 main | 想推主干 | 推特性分支走 PR；灾备才用 `PONY_GUARD_ALLOW_MAIN_PUSH=1` |
| 拒绝改写远端已有历史 | 本地分支不是远端快进的延续 | 先 `git fetch` 再 rebase；确认该分支是否属于他人 |
| 分支名不符合约定 | 缺类型前缀或用了裸名 | `git branch -m feat/B999-topic` |

预检命令（不用真的提交就能验证守卫没退化）：`npm run git:guard:selftest`。

## 发版流程（main 受保护后）

```bash
git switch -c chore/release-v0.1.200 origin/main
npm run release                      # 本地 bump + commit（不提前打 tag），不推送
git push -u origin chore/release-v0.1.200
gh pr create --fill                  # → Pony Agent Review 通过后自动 Squash 合并（与普通 PR 一致，含红线路径）
npm run release:push                 # 校验 origin/main 已含目标版本后基于 origin/main 打 tag 并推送；未合入则 exit 1 且本地零副作用
```

**全仓统一使用 Squash Merge**：不再在 PR 合并前提前打本地 tag，消除发版 PR 与普通 PR 合并方式分裂导致的人工误操作风险。

## 并发下的共享文件

- `backlog/log/<批次>.jsonl`（v3 批次日志）：用 `node scripts/backlog.mjs record/start/resolve` 写入本会话独占批次文件，不要修改他人批次文件（旧 `backlog/tasks.jsonl` 已退役）。
- 版本四处同步（`package.json` / `src-tauri/Cargo.toml` / `src-tauri/tauri.conf.json` / `.version.json`）：`pre-commit` 已移除 Windows 专属 auto-bump（ADR `2026-11-24-git-flow-guard-hardening`），所有平台统一把版本 bump 收敛到发版 PR（`npm run release`）一次完成。

## 真相源（冲突以它们为准）

按优先级从高到低，任何一条与本文不一致时以它们为准：

1. `scripts/git-guard.mjs` —— 本地守卫**代码**即判定真源（暂存卫生规则表、分支名正则、提交信息正则、`main` 直推拦截条件）。
2. 远端 Repository Ruleset：`gh api repos/lanhui100/pony-agent/rules/branches/main`（注意旧 `branches/main/protection` 已 404）。远端是最终权威，本地钩子只做快速失败。
3. `.agents/notes/implemented/process/2026-11-18-multi-session-git-contract.md`（四条硬规则）与
   `.agents/notes/implemented/process/2026-11-20-worktree-on-demand.md`（worktree 何时建/何时退）、
   `.agents/notes/implemented/process/2026-11-24-git-flow-guard-hardening.md`（钩子加固与版本 bump 收敛）、
   `.agents/notes/implemented/process/2027-01-01-auto-merge-all-reviewed-prs.md`（Pony Agent Review 通过后全量放开自动合并）。
4. 根 `AGENTS.md` 第 4 节（常载摘要，**摘要与真源冲突时真源赢**）。

## 步骤

开工前先读：`scripts/git-guard.mjs`（规则表）、`.githooks/`（挂载点）、`package.json` 的 `release` / `release:push` / `git:prune` 脚本。

1. **判并发**：`git worktree list` 看是否已有别的会话在写本仓。单会话 → 主工作区直接切分支；≥2 会话 → 后加入者必须 `git worktree add -b <类型>/<主题> ~/pony-agent-worktrees/<主题> origin/main`。
2. **切分支**：`git fetch origin main` → `git switch -c <类型>/<任务号或主题> origin/main`。
3. **提交**：`git add <paths>` → `git commit -m "<type>(<scope>): <subject>"`；钩子会自动跑暂存卫生、尾随换行、敏感信息、提交信息规范与 ADR/账本门。
4. **推送**：`git push -u origin <分支>`；pre-push 会拒绝直推 `main`、拒绝改写远端既有历史、拒绝不合规分支名。
5. **提 PR**：`gh pr create --fill`，Pony Agent Review 通过后自动启用 GitHub Squash auto-merge，等全部必需检查绿后自动合并（全仓统一 Squash）；命中 `.github/redline-paths.txt` 时仍强制触发 Pony Agent Review，审核通过后同样自动合并。
6. **收口**：切回 `main` 并 `git pull --ff-only` → 删本地分支 → 跑 `npm run git:prune`（dry-run）确认，再 `npm run git:prune:apply` 清孤儿 worktree **与没有挂 worktree 的已合并本地分支**（远端合并后自动删源分支，本机同名分支需自己清；判定与边界见 ADR `2026-12-31-git-prune-unattached-branches`）。
7. **发版**：`chore/release-v*` 分支 → `npm run release` → PR 用 **Squash** 合并 → `npm run release:push`（基于 `origin/main` 打 tag 并推送）。

## 校准样例

- 正例（单会话）：`git switch -c fix/B1795831359338-root-json-cleanup origin/main` → 改代码 → `git commit -m "chore(repo): 清理根目录一次性报告 JSON"` → `git push -u origin fix/...` → PR → Pony Agent Review 通过 → 自动 Squash。**没有**建 worktree，因为同时只有一个会话在写。
- 正例（并发）：第二个会话开工前 `git worktree list` 看到主工作区已有未提交改动 → 建 `~/pony-agent-worktrees/B1795831359338`，主工作区索引不被抢；收口后 `git worktree remove`。
- 反例（钩子拦截的误判）：被拦「禁止直接推送 main」后加 `--no-verify` 或 `PONY_GUARD_ALLOW_MAIN_PUSH=1` 硬推。正确做法是推特性分支走 PR；该环境变量只用于灾备且必须在提交信息里写理由。
- 反例（绕过脚本直推未合入 tag）：手工对未合入的本地提交 `git tag && git push origin vX.Y.Z` —— 会被 `release.yml` 的 `preflight` 主干祖先门禁拦截；必须等 PR 合入后执行 `npm run release:push`。
- 反例（批次日志串写）：往别人的 `backlog/log/<批次>.jsonl` 追加事件。v3 契约是**各写各的批次文件**，改他人文件会让两个 PR 冲突。
- 边界（靠 review）：两人改同一函数不同语义、分支是否该拆——机械门禁看不见，靠 PR 模板自查栏与 review。

## 验证与报告

- **预检（不用真提交）**：`npm run git:guard:selftest`（= `bash scripts/git-guard.spec.sh`，正负样本断言隔离在 mktemp 临时仓库，exit 0 = 守卫未退化）。
- **钩子是否装配**：`git config core.hooksPath` 应为 `.githooks`；未装配时本地门禁静默失效（git 不克隆该配置，新 clone 跑 `npm run hooks:install`），CI 仍兜底。
- **远端权威**：`gh api repos/lanhui100/pony-agent/rules/branches/main` 必须返回规则数组。
- **收口巡检**：`npm run git:prune`（只读）→ `npm run git:prune:apply`；扫描面含「无 worktree 的已合并本地分支」，`--offline` 只按 `origin/main` 祖先判定。
- 报告格式：分支名 + 是否建 worktree + 合并方式（统一 Squash）+ `git:guard:selftest` 与 CI `verify` 的结果。**钩子绿 ≠ 分支语义正确**（是否该拆条、是否该建 worktree 属判断项，靠 review）。

## 不覆盖的边界

- 语义冲突（两人改同一函数的不同行为）机械门禁看不见，靠 review 与 PR 模板自查栏。
- 远端 ruleset 是最终权威；本地钩子只做快速失败，`--no-verify` 绕过后仍会被远端拒绝。
- 强制改写他人分支、删普通远端特性分支不在自动拦截范围，属人工纪律；删除 `main` 与远端 tag 已被 `pre-push` 本地拦截。
