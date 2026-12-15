# PR 审核结构化注释内嵌与跨 PR Coding Guideline 自动沉淀

Date: 2026-12-14
Status: implemented
Backlog: `B1797226682899` (depends on `B1797220819699`)
Scope: `.agents/skills/pr-review/SKILL.md`, `scripts/pr-review.mjs`, `scripts/pr-review.spec.mjs`, `scripts/pr-review-guidelines.mjs`, `scripts/pr-review-guidelines.spec.mjs`

## Context

无头 PR 审核（`ponycli --output-format json --quiet --no-persist`）实现了零本地会话落盘，但历史审核中反复出现的同类 P0/P1 阻断项此前仅以纯文本 Markdown 散落在各个 PR 评论中，无法按稳定错误模式进行跨 PR 精确检索，也缺乏将高频错误自动沉淀为仓库 Coding Guideline 的闭环。

## Decision

1. **稳定根因模式标识 `blocker.pattern`**：
   - 在 `.agents/skills/pr-review/SKILL.md` 中为 `blockers[]` 增加稳定小写 kebab-case 根因短标识 `pattern`（2–64 字符）。
   - 在 `scripts/pr-review.mjs` 中新增 `normalizeBlockerPattern()`，将合法字符串规范化为小写 kebab-case；对非法类型或空白/纯符号 `pattern` 执行 Fail-Closed 拒绝；对历史缺省字段向后兼容归类为 `uncategorized`（不参与聚合晋升）。
2. **PR 评论末尾内嵌隐藏 `pony-review-json` 注释块**：
   - `scripts/pr-review.mjs` 的 `renderMarkdownReport()` 在 Markdown 末尾嵌入由 `embedReviewJsonComment()` 生成的隐藏 `pony-review-json` HTML 注释（schema `pony.pr.review.v1`），并将 JSON 中的 `-->` / `<!--` 转义为 `--\u003e` / `\u003c!--` 以防提前闭合注释或破坏 Markdown 渲染。
   - 配套导出 `extractEmbeddedReviewJson()` 供下游聚合脚本无损解析，由 GitHub 永久托管、零 git 噪音与零本地存储膨胀。
3. **跨 PR 聚合与 Coding Guideline 提案脚本**：
   - 新增 `scripts/pr-review-guidelines.mjs`，支持本地快照（`--input-json`）与 GitHub PR 评论 API（`--repo`）两种数据源。
   - 按 `pattern` 统计跨不同 PR 的未通过阻断项（同一 PR 内多轮审核去重仅计 1 个 PR，忽略 `pass: true` 与 `uncategorized`），扫描规范目录（默认 `docs/standards/pr-review-guidelines`）排除已入库 pattern。
   - 当同类错误在不同 PR 累计出现 ≥ `--min-prs`（默认 3）次且尚未入库时，生成包含反例与根因、正例与验收标准、去重验证命令与来源 PR 链接的 Coding Guideline Markdown 提案，支持 `--write` 落盘与 `--open-pr` 发起人工审阅提案 PR。

## Alternatives considered

1. **将每次 PR 审核 JSON 写入仓库内 `backlog/` 或 `.agents/` 目录**：每次 PR 审核都会产生 git 提交噪音并随 PR 数量线性膨胀仓库体积，违背零 git 噪音目标，放弃。
2. **依赖正则从可读 Markdown 正文反解析阻断项**：Markdown 排版微调即导致解析脆弱，难以稳定提取结构化 `pattern` 与 `verify` 字段；末尾隐藏 HTML 注释块对人类阅读不可见且支持 `JSON.parse` 精确检索，更稳健。

## Verification

- `node scripts/pr-review.spec.mjs` 全部通过（覆盖 `normalizeBlockerPattern`、`embedReviewJsonComment` / `extractEmbeddedReviewJson` 含 `-->` / `<!--` 注入转义、Markdown 内嵌校验）。
- `node scripts/pr-review-guidelines.spec.mjs` 全部通过（覆盖跨 PR 统计、同 PR 多轮去重、`uncategorized` 过滤、已入库排除、dry-run 与 `--write` 幂等性）。
- `npm run size:check` 保持 `0 new violation(s)`。
