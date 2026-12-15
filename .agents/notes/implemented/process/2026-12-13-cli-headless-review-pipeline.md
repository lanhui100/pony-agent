# Agent Note: 接入 ponycli 无头 PR 审核与红线分级合并流水线

Status: implemented

## Problem

在单人多 AI 并行开发（待办驱动 + 并发按需 worktree）场景下，现有流水线缺少两块自动化拼图：

1. 提 PR 前后的代码审核缺乏统一的机器可读契约，难以直接驱动“审核阻断 → Coding Agent 精准定位并自动修复 → 再验证”的闭环；
2. 缺乏可机械判定的“红线路径”分流机制，无法在保证安全边界与门禁不被静默削弱的前提下，让常规 PR 走自动合并、仅对高风险/不可逆变更保留人工确认。

## Decision

落地 `ponycli` 无头审核与红线门禁流水线（与现有 `ci.yml` 并行运行）：

1. **项目内审核技能（`.agents/skills/pr-review/SKILL.md`）**：采用“硬底线 + 指导原则”设计。硬底线锁定写审隔离、严格只读、以工具输出为事实、仅输出精简 JSON Schema（`pass` / `summary` / `blockers[{level: P0|P1, at, why, fix, verify}]` / `notes`）与 Fail-Closed；编排原则交由模型按变更复杂度与风险面自主在单路速审与多视角只读子智能体并行之间伸缩。
2. **统一审核入口（`scripts/pr-review.mjs` 与 `scripts/pr-review.spec.mjs`）**：默认对接 `ponyllm` provider 的 `deepseek-free` 模型（支持 `PONY_REVIEW_PROVIDER` / `PONY_REVIEW_MODEL` / `-g` 网关模式覆盖），自动读取 `.github/redline-paths.txt`，执行严格 JSON Schema 校验、按 `P0 → P1` 排序，并产出机器 JSON 与 PR Markdown 摘要。
3. **红线分流与远程工作流（`.github/redline-paths.txt`、`.github/workflows/pr-review.yml`）**：对修改门禁/CI/审核脚本自身以及权限、沙箱、存储迁移、发布路径的 PR 自动打标 `needs-human-approval`；在配置 `PONYLLM_GATEWAY_URL` 与 `PONYLLM_API_KEY` secrets 后自动运行 `ponycli` 无头复审并按 Fail-Closed 阻断合并。

## Alternatives considered

1. **在脚本里按 diff 行数写死 1/2/3 路审核编排**。否决：行数不能代表真实风险（20 行权限/并发修改的风险远高于 400 行测试数据），僵化规则会削弱模型自主判断能力。
2. **输出重型多字段审计 JSON 或纯自然语言**。否决：纯文本容易正则误判放行；冗余字段增加模型格式出错率，当前精简 Schema（含 `P0/P1` 与 `at/why/fix/verify`）已足以支撑自动合并判断与 Coding Agent 闭环修复，且支持后续增量扩展。
3. **全部 PR 强制人工审批或全部无条件自动合并**。否决：全人工审批拖慢单人并行吞吐；全自动合并在不可逆数据变更和“修改裁判本身”场景下风险不可接受。

## Consequences

- 正面：本地预审与远程 PR 复审共用同一技能与校验脚本，阻断项自带 `P0/P1` 优先级、精确符号位置与验证命令，可直接回流给 Coding Agent 修复；红线路径被确定性拦截。
- 风险与注意：远程 `ponycli-review` job 需在仓库配置 `PONYLLM_GATEWAY_URL` 与 `PONYLLM_API_KEY` secrets 后才会激活；若未来调整 `ponycli --result-json` 封套字段名，需同步更新 `scripts/pr-review.mjs` 的 `extractReviewTextFromEnvelope` 及其自检。

> 2026-12-15 部分取代：红线路径人工审批分流已由 [2026-12-15-auto-merge-and-pony-agent-review.md](2026-12-15-auto-merge-and-pony-agent-review.md) 改为审核通过后自动合并，审核名称改为 Pony Agent Review；其余设计不变。
