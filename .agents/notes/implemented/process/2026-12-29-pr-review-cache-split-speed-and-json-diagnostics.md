# Agent Note: PR 自动审核缓存读写分离、耗时收敛与 JSON 失败脱敏诊断

Status: implemented

## Problem

在 [2026-12-28-pr-review-diff-visibility-cache-and-ci-crate-coverage.md](2026-12-28-pr-review-diff-visibility-cache-and-ci-crate-coverage.md) 与 [2026-12-29-pr-review-decouple-trusted-main-from-pr-base.md](2026-12-29-pr-review-decouple-trusted-main-from-pr-base.md) 修复盲审与基线耦合后，对 PR #374 / #376 实跑日志与 Langfuse trace（`3c2a0245ad1520538780718ab46a5d41`）复盘确认仍存在三类影响效率与可观测性的缺陷：

1. **审核二进制缓存仍 100% 写入失败**：Run `52426889638` 显示即便 `pony-review` 声明了 `actions: write`，GitHub 后端仍对 `workflow_run`（及 `pull_request_target`）强制施加 `Cache mode: read`（防缓存投毒策略），导致 `actions/cache@v4` 收尾必报 `Cache reservation failed: cache write denied: token has no writable scopes`，每次审核被迫重复冷编约 2 分钟。
2. **审核耗时偏长（常态 17–30 分钟甚至触发 1800s 超时）**：
   - `crates/pony-tools/src/capabilities/git_read_extensions.rs` 的 5 个只读 Git 扩展工具声明了 `additionalProperties: false` 且未包含可选 `description` 字段，模型按内建工具习惯传入 `description` 后首调必撞 `invalid_arguments`，主审与子智能体各白白浪费重试轮次。
   - `scripts/pr-review.mjs` 未透传 `--max-tool-hops`，导致模型无法在合适步数收到运行时收敛提醒；且提示词与 `.agents/skills/pr-review/SKILL.md` 未对中小规模改动默认收束为单路速审，导致 4 文件小改动也派发零上下文子智能体从头重读全部文件。
3. **JSON 解析失败无诊断上下文**：PR #374 / #375 / #376 连续三次出现 `无法从审核输出中解析合法单一 JSON 对象`，但 `extractJsonPayload` 与 `renderFailClosedMarkdown` 只输出固定错误句，既不区分首尾格式/截断形态，也不附带脱敏后的回复摘要与 `turn_id`/耗时，排查完全盲盒。

## Decision

1. **缓存读写分离（`.github/workflows/ci.yml` + `.github/workflows/pr-review.yml`）**：
   - 在 `ci.yml` 新增仅在 `github.event_name == 'push' && github.ref == 'refs/heads/main'` 触发的 `warm-pony-review-cache` job（**不加入 `verify.needs`，不阻塞或拖慢任何 PR CI**）：检出到 `path: trusted-base` 对齐 `hashFiles` 路径，先用 `actions/cache/restore@v4` 检查命中（命中即跳过构建），未命中时复用 `Swatinem/rust-cache@v2` 编译 `pony` 并经 `actions/cache/save@v4` 写入缓存。
   - `pr-review.yml` 的 `pony-review` 将 `actions/cache@v4` 改为纯只读 `actions/cache/restore@v4`，移除无效的 `actions: write` 权限，消除告警与无效打包耗时。
   - 在 `scripts/pr-review.spec.mjs` Section 12 机械断言两端缓存 key 表达式逐字一致、`pr-review.yml` 纯只读、`warm-pony-review-cache` 不进入 `verify.needs`。
2. **只读 Git 扩展放开可选 `description` 与跳数收敛护栏**：
   - `crates/pony-tools/src/capabilities/git_read_extensions.rs` 为 `GitLog`/`GitShow`/`GitStatus`/`GitRevParse`/`GitMergeBase` 全部加入可选 `description` 属性（保持 `additionalProperties: false`）；`build_safe_git_args` 跳过纯展示键 `description`（绝不写入 git argv，也不因说明文本含 `-c`/`--config` 误报），并补齐单测。
   - `scripts/pr-review.mjs` 新增 `--max-tool-hops`（默认 24，支持 CLI 与 `PONY_REVIEW_MAX_TOOL_HOPS` 覆写）透传给 `pony`，激活运行时收敛提醒；更新 `buildReviewPrompt` 与 `.agents/skills/pr-review/SKILL.md`，明确直接通过 `GitDiff`/`GitShow` 取证、≤ 10 文件优先单路速审、派发子智能体须附带已查明 diff 摘要。（注：默认 24 跳硬顶已由 [2026-12-30-generalized-time-budget-and-pr-review-hops.md](../architecture/2026-12-30-generalized-time-budget-and-pr-review-hops.md) 取代，改为泛化时间预算与中性耗时汇报，`--max-tool-hops` 仅显式传入时生效。）
3. **Fail-Closed JSON 报错脱敏摘要（`scripts/pr-review.mjs`）**：
   - 保持严格单一 JSON 对象契约不变，在 `extractJsonPayload` 细分失败形态（空输出 / 多代码块 / 围栏外夹杂文本 / 首字符非 `{` / 尾字符非 `}` 截断 / JSON 语法错误），并附加 `formatReplyDiagExcerpt`（自动脱敏常见令牌、Bearer、邮箱并转义三反引号，超长仅保留前后 300 字）。
   - `renderFailClosedMarkdown` 在封套解析后异常时附带 `turn_id`、总耗时与原始回复脱敏摘要，并补齐 `scripts/pr-review.spec.mjs` Section 13 正负样本测试。

## Alternatives considered

1. **在 `pr-review.yml` 改用 PAT（Personal Access Token）或 GitHub App Token 强行在 `workflow_run` 写缓存**。否决：在 `workflow_run` 内放开缓存写入违背 GitHub 防缓存投毒隔离设计，且引入高权限静态凭据轮换与泄露面；由受信 `push: main` 单向预热写入、`workflow_run` 纯只读消费既零额外凭据又天然免疫 PR 投毒。
2. **放宽 `extractJsonPayload` 从自然语言回复中正则提取首个 `{...}` 块**。否决：会削弱防提示词注入的 Fail-Closed 边界（恶意 diff 注释可伪造 JSON 片段夹在正文前部劫持结论）；保留单一 JSON 强契约，仅强化失败脱敏摘要与 prompt 收敛约束更安全。
3. **在 `headless_readonly` 彻底移除 `ReadOnlySubagent` 能力**。否决：大型跨模块 PR（40+ 文件、触及多子系统）仍需只读子智能体按正交维度复核；通过 prompt 约束中小改动默认单路速审 + `--max-tool-hops` 收敛护栏，兼顾小 PR 速度与大 PR 深度。

## Consequences

- 正面：主干每次合入 Rust 变动后自动预热审核二进制缓存，所有后续 PR 审核直接只读命中、省去每次 ~2 分钟冷编并消除 `cache write denied` 告警；消除只读 Git 工具首调 `invalid_arguments` 重试与中小 PR 无谓子智能体膨胀；JSON 格式异常可从 PR 评论一步定位原因与 `turn_id`。
- 代价：修改 `.github/workflows/ci.yml`、`.github/workflows/pr-review.yml` 与 `scripts/pr-review.mjs` 均命中 `.github/redline-paths.txt`，本 PR 需人工确认合并；`push: main` 在 Rust 变动后会多跑一个异步 `warm-pony-review-cache` job（不阻塞 PR，且代码未变时 5 秒缓存命中即退）。
- 机械门禁覆盖：`cargo test -p pony-tools --lib git_read_extensions`、`npm run rust:lint`、`npm run review:pr:selftest`、`npm run verify:gate:selftest`、`npm run ci:win-guard:check`、`npm run actions:policy`、`npm run adr:check`、`bash .meta/gates/backlog-gate.sh`。
