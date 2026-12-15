# Agent Note: 可观测性门禁 D1 只跳过「不引入内容」的 clean auto-merge，消除 PR merge ref 假红而不放过 evil merge

Status: implemented

## Problem

`scripts/observability/gate.mjs` 的 `ruleD1` 要求「区间内最后一次动过
`docs/observability.yaml` 的提交」带 `[decl-change-approved]` 口令。判定对象靠这条选取：

```js
latest = git(["log", `${baseRef}..HEAD`, "-1", "--pretty=%H", "--", DECL_PATH]);
```

在 GitHub Actions 的 `pull_request` 事件下，检出的是 **merge ref**
（`refs/pull/N/merge`），HEAD 是 GitHub 自动生成的 merge commit，消息形如
`Merge <head-sha> into <base-sha>`。当 base 侧也动过声明（main 上他人已合入的声明改动，
常态）时，merge 的结果树与两个父都不同，`git log -- <path>` 的历史简化
（`--simplify-history`）就不会省略这个 merge commit，它因此成为「最后一次动过声明的提交」；
而自动生成的消息**永远不可能**带口令。

结论：**凡「PR 改了声明 + 走 pull_request 事件」必然判红**，与作者是否真的批准无关。

实证（PR #282）：

```
[FAIL] [D1] docs/observability.yaml 在本次变更中被修改（提交 e33ae1d），
       但其提交信息缺少 [decl-change-approved]；声明变更必须显式批准
```

`e33ae1d` 是 merge commit。在同一 merge ref 上对比：

```
$ git log origin/main..HEAD -1 --pretty='%h %s' -- docs/observability.yaml
e33ae1df Merge ...

$ git log origin/main..HEAD -1 --no-merges --pretty='%h %s' -- docs/observability.yaml
e47819ca docs(observability): ... [decl-change-approved]   ← 正确的那个
```

#281 能过纯属走运：它由 `push` 事件触发，base 是单父提交，区间内没有 merge 层。

复现要点（写进测试夹具）：**base 侧必须也动过声明**。若只有 head 侧改声明，merge 结果树
等于 head 侧的树，git 历史简化会把 merge 省略掉，缺陷测不出来——这是本缺陷长期潜伏的原因。

## Decision

`ruleD1` 不再按「非 merge」一刀切，而是按「**是否实际产出内容**」选取：在区间内按新→旧遍历
动过声明的提交，取第一个满足「非 merge」**或**「自带内容的 merge」的提交。

```js
function selectDeclaringCommit(baseRef) {
  for (const sha of git(["log", `${baseRef}..HEAD`, "--pretty=%H", "--", DECL_PATH])...) {
    if (!isMergeCommit(sha)) return sha;              // 手写提交：它就是内容产出者
    if (mergeBringsOwnContent(sha)) return sha;       // evil merge：必须参与口令判定
    // clean auto-merge：不引入内容，跳过
  }
}
// 自带内容 = `git diff-tree --cc -r <sha> -- <path>` 输出超过「仅 sha 一行」
```

**为什么这不是一刀切 `--no-merges`（初版方案，被 review 否决）**：merge commit 在
**冲突解决**（PR 分支 `git merge main` 后手改声明）或手工 evil merge 时**可以真实引入内容**。
一刀切会跳过它、退而选中更早的已批准提交，于是未批准内容被静默放行——直接打穿 D1
「任何未批准的追加都会被拦」的既有契约。机械复现（headless review 的 P1 blocker）：

```
$ git log main..HEAD -1 --pretty='%h %s' -- docs/observability.yaml
e4a20b2 Merge main into feat          ← 这个 merge 在冲突解决时追加了未批准内容
$ git log main..HEAD -1 --no-merges --pretty='%h %s' -- docs/observability.yaml
8e7f95c docs: approved [decl-change-approved]   ← 跳到已批准的旧提交，门禁放行
```

**为什么 `--cc` 能区分两者**：`git diff-tree --cc` 只展示「相对所有父都不同」的合并块。
clean auto-merge 里每个区块都至少与一个父相同 ⇒ 不产生 diff 块，输出仅 merge 自身的 sha 一行；
冲突解决/evil merge 改写了内容 ⇒ 出现完整 `diff --cc` 块。实测：clean = 1 行，冲突解决 = 12 行。

**这不放宽判据**：只有「相对所有父都无自身差异」的 merge 被跳过，而这类 merge 在数学上
不可能引入任何内容；任何真实改动（含 evil merge 的）仍会成为「最后一次实际产出内容的提交」
而被要求口令。D1-c/D1-e/D1-g 锁死搭便车与 evil merge 两条路径。

D1 的三条既有语义一字未改（测试断言原样保留）：

- D1-a：唯一一次声明改动未批准 → 拦截
- D1-b：早期历史改动未批准、最后一次已批准 → 放行（不因历史全红）
- D1-c：先批准再追加未批准改动 → 拦截（不可搭便车）

新增两条回归锁住本次修复：

- D1-d：已批准改动 + 之后一层无口令 merge commit（merge ref 形态）→ 放行（修复前红）
- D1-e：merge commit 之后再追加未批准的真实改动 → 仍拦截（证明搭便车防线未被打穿）

验证证据：修复前 `npx vitest run tests/acceptance/wave47/gate-conformance.spec.ts`
exit 1（D1-d `expected 2 to be +0`）；修复后同命令 exit 0（10/10 通过）。
在真实仓库构造 merge ref（`git worktree add --detach /tmp/gatechk origin/main` +
`git merge --no-ff <branch>`）对照：旧 gate exit 2 误判，新 gate exit 0。

## Alternatives considered

0. **（初版方案，已否决）一刀切 `git log --no-merges` 跳过所有 merge commit**。否决理由：
   它在「clean auto-merge」这一种形态下是对的，但把「冲突解决时手改声明」的 merge 一起跳过了，
   未批准内容被静默放行（复现见 Decision）。这是 headless review 抓到的 P1 blocker，
   修复后改用 `--cc` 精确判定「merge 是否自带内容」。
1. **改用 `GITHUB_SHA` 直接取 head 提交的信息**——被否。`GITHUB_SHA` 在
   `pull_request` 事件里指向的就是 merge commit，同样拿不到口令；要拿到 PR 的真实头提交得
   先 `git rev-parse HEAD^2`，把「事件语义知识」耦合进门禁脚本，本地预检（无 GitHub 环境变量）
   与 CI 就得走两条不同代码路径，判定口径出现第二份。
2. **在 workflow 里 checkout head ref（`refs/pull/N/head`）而非 merge ref**——被否。这会
   让 CI 检出的树**不再是合并结果**，`ruleA`/`ruleB` 与全部构建步骤都跑在一个「可能合不进 main」
   的幻影树上，通过与否失去意义；且 base 对比要改成三点合并语义，影响面远超 D1 一处。
   保留 merge ref + 门禁侧忽略 merge 层，改动面最小且语义最干净。
3. **要求 merge commit 也带口令**——被否。GitHub 自动生成的 merge commit 消息由平台写入，
   作者无法编辑，除非改用自定义 merge 工作流；这等于把「人批准」扭曲成「平台消息格式匹配」，
   且对 squash / rebase 合并方式立刻失效。
4. **改为逐提交全查**（每个区间内动过声明的提交都必须带口令）——被否（既有理由，仍成立）：
   历史里存在口令约定之前的老改动，逐查会在引入约定时一次性全红，门禁随即被无视。
5. **改为 `some(任一提交带口令)`**——被否（既有理由，仍成立）：实测可绕，先提交带口令的改动
   再追加不带口令的改动即可搭便车通过。

## Consequences

- PR 改声明走 `pull_request` 事件不再结构性假红；口令放在真实手写提交上即可生效。
- D1 的「最后一次非 merge 提交」语义成为门禁口径的一部分，后续改 `ruleD1` 必须同时跑
  D1-a~e 五条，否则可能悄悄打穿搭便车防线。
- 本地预检（`GATE_BASE=HEAD`）行为不变：本地区间通常无 merge commit，`--no-merges` 是空操作。
- 局限（靠 review）：本修复只处理 merge commit 这一层。若某天 CI 改为 squash/rebase 合并并
  检出别的 ref 形态，需重新核对 `latest` 的选取口径——门禁不会自动发现这一点。

### 追加（同日，同一缺陷的第二处真源）

**问题**：`.github/workflows/observability-gate.yml` 里还有一份**内联复制**的 D1 判定
（`LATEST=$(git log ... -1 --pretty=%H -- docs/observability.yaml)`），用于「本机/自带 skill 的
runner 走权威器 `audit-diff.sh`，GitHub 托管 runner 没有 skill 才走 `gate.mjs`」这条分支。
只改 `gate.mjs` 时，带 skill 的 runner 仍按旧口径选中 merge commit。

**实证**：修复 `gate.mjs` 后重跑 PR #282，`Observability Gate` 转绿，但该 job 日志仍打印
`declaration changed in 4be9f8aea9e8e56fd48ba3b109a1eb629066db43; flag=none` —— `4be9f8ae` 正是
GitHub 生成的 merge commit。本次之所以没红，是因为该 runner 恰好没有 skill、最终走的是
`gate.mjs`；内联那段算出的 `FLAG` 空串被后面的引擎覆盖了。**判定结果绿了，但双源漂移仍在**：
换一台带 skill 的 runner（自建/本地预检）就会立刻复现假红。

**处置**：给 workflow 内联那一处同样加 `--no-merges`，并写清与 `gate.mjs` 同口径、判据由
D1-a~e 守护。两处必须同改，否则口径再次分裂。

**为什么不把内联那段删掉、统一只留 `gate.mjs`**：`audit-diff.sh` 是权威器（skill 分发、
跨仓复用），`--decl-approved` 是它的入参，调用方必须自己算出口令位——这个 `FLAG` 计算无法
下沉进权威器而不改变其签名。所以「算 FLAG」这件事天然有两份调用点，只能靠「同口径 + 同测试
守护」约束，不能靠删代码消除。
