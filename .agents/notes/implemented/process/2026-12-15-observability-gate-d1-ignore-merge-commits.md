# Agent Note: 可观测性门禁 D1 跳过 merge commit，消除 PR merge ref 的结构性假红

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

`ruleD1` 选取「最后一次改动」的 `git log` 加 `--no-merges`，只认真实的手写提交：

```js
git(["log", `${baseRef}..HEAD`, "-1", "--no-merges", "--pretty=%H", "--", DECL_PATH])
```

**为什么这不放宽判据**：merge commit 不携带任何内容——它的树只是父提交内容的合并结果，
声明的每一条真实改动都来自某个非 merge 提交。跳过 merge 后，「最后一次」仍然覆盖区间内
全部真实改动，任何未批准的追加依旧会成为最后一次而非被拦。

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
