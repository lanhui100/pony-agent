# Agent Note: 无头只读审核的证据基线对齐能力边界与速审阈值单一真源

Status: implemented

## Problem

`.agents/skills/pr-review/SKILL.md` 第 2 条硬底线原要求「涉及编译、单测或门禁的结论必须以真实命令输出为依据」，但 PR 自动审核运行在 `headless_readonly` 形态：没有 Shell 工具、工作区固定在受信主干的检出（不含 PR 文件），根本无法执行编译/单测/门禁命令。审核模型面对这条互相矛盾的要求，要么声称已执行（不实证据），要么据此拒答/误判，导致审核结论失真与反复重跑。

同时，速审阈值「≤ 10 个文件」在 `SKILL.md` 与 `scripts/pr-review.mjs` 两处硬编码，属于同一事实两个家，任一改动都会漂移。此外，审核缺少一条对「契约文档与治理语义一致性」的轻量核对要求——只查同提交 ADR 与文档事实是否与 diff 一致（`AGENTS.md` 标注「靠 review」的项），不复刻 CI 机械门禁。

相关既有决策：
- [2026-12-29-pr-review-decouple-trusted-main-from-pr-base.md](2026-12-29-pr-review-decouple-trusted-main-from-pr-base.md)
- [2026-12-16-review-gate-hardening.md](2026-12-16-review-gate-hardening.md)

## Decision

1. **改写 `SKILL.md` 第 2 条硬底线**：审核结论一律以真实 `git diff` 与只读代码/git 对象证据为准；编译、单测与机械门禁由独立 CI 检查负责；无头只读审核不具备 Shell 能力且工作区停在受信主干，不得声称已执行命令，也不得凭空断言机械门禁可放行。
2. **速审阈值单一真源**：在 `scripts/pr-review.mjs` 导出 `SMALL_CHANGE_FILE_THRESHOLD = 10`，触发提示词由该常量生成；`SKILL.md` 只保留「中小规模/单点修复/配置增量默认单路速审」的定性原则，不再写死数字；`scripts/pr-review.spec.mjs` 补边界单测锁住阈值。
3. **新增轻量治理一致性核对条目**（`SKILL.md` 第二节）：变更触及对外契约、架构行为、安全边界/白名单或非平凡设计决策时，核对同提交 ADR 与对应文档是否同步更新且与真实 diff 一致；不复刻、不替代 CI 机械门禁清单。

## Alternatives considered

1. **继续保留「编译、单测、门禁结论须以真实命令输出为依据」，靠审核侧自行豁免**。否决：审核运行形态无 Shell 是结构事实，规则与能力矛盾会让模型输出不实证据或系统性拒答，且无法用机械门禁约束（审核输出是自由文本 + JSON）。
2. **让审核工作区检出 PR 代码并临时跑测试**。否决：会突破 [2026-12-16-review-gate-hardening.md](2026-12-16-review-gate-hardening.md) 建立的受信主干隔离边界（PR 可篡改构建配置/规则/技能文件），且无头审核加 Shell 执行面的安全成本与耗时都不可接受；CI 已是编译/单测/门禁的权威执行面。
3. **保留 `SKILL.md` 与 `scripts/pr-review.mjs` 各写一份阈值**。否决：两处数字会漂移，且触发提示词与技能描述的判定不一致时无法归因；接入常量导出并补单测后由 `review:pr:selftest` 机械锁住。
4. **让审核复刻 CI 门禁清单逐项核对**。否决：审核无 Shell 无法机械验证，逐项复刻只会产生伪证据并延长审核耗时；只保留「靠 review」的语义一致性项，机械门禁交还 CI。

## Consequences

- 审核不再声称执行过无法执行的命令，结论锚定可定位的 diff/只读证据；CI 仍是编译、单测与机械门禁的唯一权威执行面。
- 速审阈值只有一处真源，改动脚本常量即同步触发提示词；`scripts/pr-review.spec.mjs` 边界用例覆盖阈值两侧。
- `SKILL.md` 增加一条轻量核对门槛：触及契约/架构/安全/治理的 PR 若缺失同提交 ADR 或文档事实不一致，将被审核拦截。
- 本 PR 命中 `.github/redline-paths.txt`（`.agents/skills/pr-review/**`、`scripts/pr-review*`），审核通过后需人工确认合并。
- 机械门禁覆盖：`npm run review:pr:selftest`、`npm run adr:check`、`bash .meta/gates/backlog-gate.sh`。
