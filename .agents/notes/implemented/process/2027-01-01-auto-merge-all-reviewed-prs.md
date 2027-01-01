# Agent Note: Pony Agent Review 通过后全部放开自动合并（取消红线人工授权阻断）

Status: implemented

## Problem

在 [2026-12-16-review-gate-hardening.md](2026-12-16-review-gate-hardening.md) 中，命中 `.github/redline-paths.txt` 的 PR 即使通过全部 CI 门禁与 Pony Agent Review，仍由 `scripts/pr-review.mjs` 判定为 `merge_decision=needs_human_approval` 并阻断 `.github/workflows/pr-review.yml` 的 `Auto-Merge (Squash)`，必须等待人工点合并。当前仓库已具备完备的受信隔离（`trusted-base` 双子目录 + 根 `.cargo` 断言）、CI 必需门禁（`verify` / `governance` / `release-check`）、head SHA 锁定与失败即撤销机制，红线人工授权停点会持续阻塞高频自动化交付流水线。

## Decision

本决策**部分取代** [2026-12-16-review-gate-hardening.md](2026-12-16-review-gate-hardening.md) 第 3 条（红线路径恢复阻断自动合并），保留其余全部受信隔离、Fail-Closed 撤销、head SHA 锁定与草稿 PR 处理机制，并作如下调整：

1. **经过 Pony Agent Review 且通过的 PR 全部放开自动合并**：`scripts/pr-review.mjs` 中的 `resolveMergeDecision(report, _redlineMatched)` 在 `!report.pass` 时返回 `changes_requested`，在 `report.pass === true` 时一律返回 `auto_merge`，不再因命中红线路径返回 `needs_human_approval`。
2. **保留红线强制审查与高风险提示**：`.github/redline-paths.txt` 与 `redline-gate` / `resolve-review-target` 保持不变——命中红线路径的 PR 依然**不可**走纯文案跳过路径，必须经过 Pony Agent Review 审查，且评审提示词与评论中继续标明命中的红线路径（`redline_matched`），仅将合并判定放开为自动合并。
3. **保留历史评论向后兼容**：`scripts/pr-review.mjs` 的 `VALID_MERGE_DECISIONS` 仍保留 `"needs_human_approval"`，确保增量复审读取历史 PR 审核评论时不会解析失败。
4. **同步文档与测试契约**：更新 `AGENTS.md`（§4 第 3 条）、`.github/redline-paths.txt`、`.github/workflows/pr-review.yml`、`.agents/skills/pr-review/SKILL.md` 及 `scripts/pr-review.spec.mjs`，使治理根文档、脚本、工作流注释、审核技能与单测/端到端断言保持一致。

## Alternatives considered

1. **直接清空或删除 `.github/redline-paths.txt`**：否决。红线清单除了曾用于阻断自动合并外，还承担「禁止纯文案 `ci-scope` 跳过 LLM 审查」与「在审查 Prompt 中提醒重点核查安全/权限/存储/门禁改动」两项职责；保留清单并放开通过后的自动合并更安全。
2. **仅改 `pr-review.yml` 允许 `needs_human_approval` 触发 `auto-merge`**：否决。保留 `needs_human_approval` 文案与 `⚠️ PASS (Needs Human Approval)` 徽标却自动合并会造成状态语义分裂，且与审核结论口径矛盾。

## Consequences

- 正面：所有经过 Pony Agent Review 且判定 `PASS` 的 PR（包括触及红线路径的 PR）均可在 CI 全绿后自动 Squash 合并，消除人工授权瓶颈；同时仍保持「红线必审、Fail-Closed 阻断、head SHA 锁定」的安全底线。
- 代价：触及 CI/门禁/沙箱/供应链等红线路径的 PR 不再有合并前的人工停点，其质量与安全把关由 CI 机械门禁与 Pony Agent Review 共同承担。
