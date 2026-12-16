# Agent Note: 纯文档 PR 跳过 `ponycli Headless Review`（判定复用 `ci-scope`）

Status: implemented

## Problem

`ponycli Headless Review` 对每个同仓 PR 无条件运行，实测单次 20 分 21 秒（run 49549504342，2026-12-15），
其中绝大部分墙钟花在 `cargo build -p pony-cli --bin ponycli` 与一次网关 LLM 往返。

但本仓高频 PR 类型不是代码：账本归档、ADR 记录、文档与规格更新占多数
（[2026-11-20-ci-scope-split.md](2026-11-20-ci-scope-split.md) 已就 Rust 全量门做过同源判断——
"32 分钟机器时间换一行 JSONL 的校验，不能拿保守当理由"）。LLM 审查是同一个问题的第二份账单：
一篇 `.md` 的措辞改动不需要模型去审"是否存在并发缺陷或契约破坏"，而且它还有两项额外成本：
网关 token 与一个会**误报阻断**的判定面（本次实证：PR #284 因 `provider_model` 归因缺口被判 P1 阻断，
该项确实是真缺陷，但与文档 PR 完全无关）。

结论：跳过判定本身不缺理由，缺的是**判定真值只有一份**。若在 workflow 里另写一套"哪些路径算文档"
的白名单，它必然与 `scripts/ci-scope.mjs` 漂移——改了一处忘另一处，门禁静默失效。

## Decision

1. **判定真值仍只有 `scripts/ci-scope.mjs` 一份**，新增输出字段 `needs_review`：

   | 情形 | `needs_review` | 理由 |
   |---|---|---|
   | `docs/`、`backlog/`、`openspec/`、`.agents/notes/` 下的 `.md`/`.markdown`/`.txt`/`.jsonl`、根级 `*.md` | `false` | 纯文案与账本，无代码语义 |
   | 上述目录里的**非文案扩展名**（如 `docs/observability.yaml`、`openspec/**/config.yaml`） | `true` | 目录前缀不是证据：这些是声明/配置真值源 |
   | `docs/contracts/` | `true` | Rust 测试读盘事实源（与 `needs_rust` 同款排除） |
   | `.agents/skills/` | `true` | 喂给 agent 的**可执行契约**，改它即改行为，只是后缀恰好是 `.md` |
   | 任意层级的 `AGENTS.md` / `CLAUDE.md` / `AGENTS.local.md` / `CLAUDE.local.md`、`docs/standards/` | `true` | 同上：agent **自动加载**的治理契约（常载 standing orders / 文档标准 / 编码前必读规范；`CLAUDE.md` 是指向 `AGENTS.md` 的**被跟踪软链**，只改指向同样能改 agent 读到的指令）。这些路径与 `docs/standards/` 一律**小写比较**——Windows/macOS 大小写不敏感，`docs/agents.md` 就是 `docs/AGENTS.md` |
   | 代码面 / 前端面 / 未知路径 | `true` | fail-safe |
   | 空 diff | `false` | 没有东西可审 |
   | base 解析失败 / 脚本异常 | `true` | fail-safe：宁可多跑一次 |

   `.agents/skills/` 刻意与 `isDocsOnlyFile` **不同口径**：它对 Rust 是文档面（不跑编译门），
   对审查面是代码面（必须审）。两套口径各自写在同一个文件里，而不是散到两个系统。

2. **`pr-review.yml` 新增前置 `review-scope` job**，把 `needs_review` 传给 `ponycli-review` 的 `if`：

   ```yaml
   # 实际口径（首轮写成 == 'true' 是错的，见下方 fail-closed 段）：
   if: |
     !cancelled() &&
     github.event.pull_request.head.repo.full_name == github.repository &&
     (needs.review-scope.result != 'success' ||
      needs.redline-gate.result != 'success' ||
      needs.review-scope.outputs.needs_review != 'false' ||
      needs.redline-gate.outputs.redline_hit == 'true')
   ```

3. **两条硬约束（不因跳过而放宽）**：
   - **判定脚本从受信 base 取**（`git show "${PR_BASE_SHA}:scripts/ci-scope.mjs"`），与 `redline-gate`
     提取受信裁判同款理由——否则本 PR 改一行 `ci-scope.mjs` 就能让自己跳过审查。
   - **红线命中时照旧审查**（`|| needs.redline-gate.outputs.redline_hit == 'true'`）：
     改 `.github/`、`.meta/`、`scripts/pr-review*`、`crates/pony-storage/` 等"裁判与高爆炸半径"路径的 PR，
     即使它同时改了文档，也仍然走 LLM 审查。
     注意此约束的**权重在本 PR 期间被 #288 抬高了**：那条改动把红线从"打 `needs-human-approval`
     暂停合并"降级为"仅作重点提示、不阻断自动合并"，人工复核这一层随之消失。
     于是「红线命中 ⇒ 强制 LLM 审查」成了裁判类改动**仅剩的独立把关**，不是可有可无的额外保险。
4. **可观测**：`review-scope` job 输出 `scope_reason` 并写入 `$GITHUB_STEP_SUMMARY`，
   跳过时检查栏可见 `Review Scope` 的结论，不需要点进日志猜"为什么没审"。
5. **`git diff` 必须 `--no-renames`**：git 默认开重命名检测，`git mv crates/x/src/lib.rs docs/x.md`
   只会输出目标路径 ⇒ 分类器把代码搬迁看成纯文档改动，Rust 门与 LLM 审查同时静默跳过。
   这是**既有漏洞**（`needs_rust` 一直受影响），本记录把它一并收口；`scripts/pr-review.mjs`
   的红线检查早有同款处理与回归样本，此处对齐。

## Alternatives considered

- **方案 A（采纳）：`ci-scope` 扩一个字段 + workflow 前置 job 消费它**。判定与 Rust 分流同源同文件，
  两套口径（`isDocsOnlyFile` / `isReviewSkippableFile`）并排放在一起，漂移在 review 时一眼可见；
  受信 base 提取让跳过规则自身不可被 PR 篡改。
- **方案 B：在 `pr-review.yml` 里用 `paths-ignore` / 内联 glob 白名单**。落选：这是第二份真值。
  `ci-scope.mjs` 的 `SAFE_PREFIXES` 与 `docs/contracts/` 例外一旦调整，workflow 那份不会跟着变，
  结果是"改了判定以为生效、其实没生效"——正是本仓 `ci-scope` 建立时要消灭的形态。
- **方案 C：把 `.agents/skills/` 也算进文档面一起跳过**。落选：skills 是 agent 的执行契约
  （触发条件、步骤、硬底线），改它等同于改 agent 行为；把它算作"低价值文档"会让**最有杠杆**的一类
  改动失去独立审查。宁可多审一类。
- **方案 D：整体关掉 `ponycli-review`，改成本地按需运行**。落选：它在仓库文档口径里被称作
  "必检门禁"（[2026-12-13-pr-review-workflow-fail-closed.md](2026-12-13-pr-review-workflow-fail-closed.md)
  的用词），且是代码 PR 唯一的独立 LLM 审查面——本次 PR #284 就靠它抓出了真实的 P1 归因缺口；
  整条砍掉等于把"有人审"换成"没人审"。

  口径澄清（两处用词不冲突，指的不是同一件事）：那条 ADR 说的"必检"是**该 job 自己不许静默假绿**
  （缺密钥必须红，不许 `success` 了事）；而 GitHub 分支保护层面的 **required status checks**
  只登记 `verify` / `governance` / `release-check`（`gh api repos/.../rules/branches/main` 实测）。
  本记录据此判断"跳过省的是时间与 token，不是解阻塞"，并把这条差别写进 Consequences，
  避免后来者把"跳过"误读成"少了一道能挡合并的门"。
- **方案 E：保留审查但对文档 PR 只发评论不阻断**。落选：仍要付 20 分钟构建与一次网关往返，
  省不掉主要成本，还多出一个"绿了但没审"的模糊态。

## Consequences

- 纯文档/账本/ADR PR 省掉约 20 分钟墙钟与一次网关 LLM 往返；代码 PR 行为完全不变。
- `scripts/ci-scope.spec.sh` 新增 26 条正负样本（全量 56 条）：
  Q1–Q4 跳过面、R1–R6 必须审、S 空 diff、T no-base fail-safe、
  U1–U2 重命名绕过、V1–V3 目录内非文案文件、W1–W8 agent 常载契约文档（含 `CLAUDE.md` 软链与大小写变体）。
  其中 R4 锁 `.agents/skills/` 必须审、**R5 是反向断言**（skills 仍跳过 Rust 门，锁的是两套口径分离）、
  R6 锁"混合改动不能被文档那条稀释成跳过"、U1/U2 锁 `git mv` 进文档面不得绕过门禁、
  W1/W3/W4 锁 agent 常载契约文档必须审、W2 锁它们仍跳过 Rust、W5 锁普通架构文档仍跳过、W6–W8 锁软链与大小写别名绕过。
- 跳过只在**非必需检查**上生效；`verify` / `governance` / `release-check` 三条 required checks 不受影响，
  文档 PR 仍要过账本门、ADR 门与体积门。
- 跳过规则自身受红线保护：`scripts/ci-scope*` 已登记进 `.github/redline-paths.txt` 第 1 类
  "修改裁判本身"，放宽跳过面的 PR 会命中 `redline_hit` ⇒ **强制走 LLM 审查**
  （#288 起红线本身不再阻断合并，故这里的"强制审查"是唯一兜底，详见 Decision 3）。
- **auto-merge 必须认「正当跳过」这一形态**：`auto-merge` 原本只在
  `needs.ponycli-review.result == 'success'` 时启用自动合并。若只是跳过审查，result 是 `skipped`，
  文档/账本 PR 就永远等不到自动合并——"跳过审查"会退化成"永远合不进去"。
  故条件扩为 `success || (skipped && review-scope.needs_review == 'false')`，
  且 `skipped` 的放行**锚在 review-scope 的显式结论上**，不能只看 result：
  否则 review-scope 自身失败导致的 skip 也会被当正当跳过而放行。
- fail-closed 的实现细节（首轮独立审查抓出的 P1，已修）：`ponycli-review` 的 `if` 写成
  `needs_review != 'false'` 而非 `== 'true'`，因为受信 base 版 `ci-scope.mjs` 可能还没有该字段
  （本规则上线时正是此状态），把"读不到判定"当成"不需要审"会静默丢审查；
  同时 `review-scope` 在脚本未输出该键时显式补 `true` 并打 `::warning::`。
  第二轮独立审查又抓出两处，均已修：
  - `if` 里若不含任何状态函数，GitHub 会**隐式套一层 `success()`**，导致
    `needs.review-scope.result != 'success'` 这些兜底分支永远不执行（fail-closed 变 fail-skip）；
    故 `if` 必须以 `!cancelled()` 开头。
  - 受信 base 里取不到 `scripts/ci-scope.mjs` 时**不再回退到 PR 工作区副本**
    （那等于让 PR 用自己改过的脚本判自己），直接落 `needs_review=true`。
  第四轮（本轮）抓出三条，其中一条是本 PR 自己引入的回归：
  - `review-skip-agent-memory-file`：`CLAUDE.md` 是指向 `AGENTS.md` 的**被跟踪软链**，
    只改软链指向即可换掉 agent 读到的指令，而它落在根级 `*.md` 兜底里被判可跳过；
  - `review-skip-path-case-alias`：`REVIEW_ALWAYS_PATHS` 用了大小写敏感精确匹配，
    而 Windows/macOS 上 `docs/agents.md` 与 `docs/AGENTS.md` 是同一文件；
  - `automerge-gate-failure-fail-open`（**本 PR 引入**）：为了让「跳过审查的纯文案 PR 也能自动合并」
    必须写状态函数，而一旦写 `if` 就丢掉了 GitHub 隐式的 `success()`，
    `redline-gate` / `revoke-auto-merge` 红了 `auto-merge` 照样 `gh pr merge --auto` ——
    把 fail-closed 门禁改成 fail-open。修法：把上游门禁的显式成功判定逐条写回，
    并把 `redline-gate` 补进 `needs`。
  第五轮 `review-skip-subdir-agent-memory-file`：`AGENTS.md` / `CLAUDE.md` 是 agent 的**递归**约定
  （工作区任一层都会被加载），只登记根级三条精确路径时，`docs/CLAUDE.md`、
  `docs/architecture/AGENTS.md` 这类「跳过前缀 + 常载文件名」路径会被判可跳过。
  已改为按 basename 全深度匹配。
  第六轮三条：
  - `review-skip-local-overlay-instruction-bypass`：`INSTRUCTION_CANDIDATES` 里还有
    **优先级更高的 local overlay**（`AGENTS.local.md` / `CLAUDE.local.md`），漏登记即等于
    留一条「把指令写进 .local.md 覆盖 AGENTS.md」的绕过路径；
  - `revoke-auto-merge-failure-swallowed`：撤销 auto-merge 失败只打 warning 就继续，
    job result 恒为 success ⇒ 新增的 `needs.revoke-auto-merge.result == 'success'` 条件形同虚设。
    改为「撤销前先查是否已武装，已武装而撤销失败即 fail-closed」；
  - `trusted-base-under-pr-workspace-cargo-config`（P0，**既有设计缺陷、非本 PR 引入**）：
    受信 base 检在 `$GITHUB_WORKSPACE/trusted-base`，而 cargo 会沿父目录读
    `.cargo/config.toml` ⇒ PR 只需在根目录加一个 `[build] rustc-wrapper` 就能让
    「受信 base 构建」执行 PR 控制的代码，而那一步之后带着网关密钥运行。
    已把受信 base 移到 `$RUNNER_TEMP/trusted-base`（父目录链无可写配置），
    并在构建步骤加纵深防御断言。
  第三轮又抓出一处**自相矛盾**（`review-skip-agent-contract-md`）：本记录一边以
  "skills 是 agent 可执行契约"为由把它排除在跳过面外，一边把根 `AGENTS.md`
  当成"根级 markdown 纯文案"跳过——而根 `AGENTS.md` 承载常载 standing orders 且由 agent 自动加载，
  `docs/AGENTS.md` 与 `docs/standards/` 同理。已改为按**「谁会自动读它」**判定，
  与扩展名无关（`REVIEW_ALWAYS_PATHS` / `REVIEW_ALWAYS_PREFIXES`）。
  另修：`git diff` 补 `-c core.quotepath=false`（否则非 ASCII 路径被八进制转义，纯中文文档 PR
  会退化为全量门——方向 fail-safe 但白跑）；U2 回归样本改用独立 baseline
  （原先与 U1 共用 base，diff 里残留已删代码路径 ⇒ 假绿）。
- 新风险（靠 review）：`isReviewSkippableFile` 新增前缀时若顺手把 skills 类路径写进去，
  spec 的 R4 会判红；但"该不该把一个新目录算作文档"仍是判断项，机械门只保证现有口径不漂移。
- 真源：`.github/workflows/pr-review.yml`、`scripts/ci-scope.mjs`；
  自检 `bash scripts/ci-scope.spec.sh`；相关前案 [2026-11-20-ci-scope-split.md](2026-11-20-ci-scope-split.md)、
  [2026-12-13-pr-review-workflow-fail-closed.md](2026-12-13-pr-review-workflow-fail-closed.md)。
