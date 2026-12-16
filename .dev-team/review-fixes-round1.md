# PR #296 审核修复收据（第 1 轮 · 4 条 P1 阻断项）

审核运行：`49684463864`（Pony Agent Review，结论 `CHANGES_REQUESTED`，4 P1 阻断）。

| # | 阻断项 | 修复 | 验证 |
|---|---|---|---|
| 1 | `redline-quoted-path-bypass`（`scripts/pr-review.mjs` 按行读 `git diff --name-only`，含引号/特殊字符路径被 C 引用转义绕过红线） | `getChangedFiles` 改用 `git diff -z --no-renames --name-only` 按 NUL 切分；`matchRedlinePaths` 不再 `.trim()`/引号反解 | `node scripts/pr-review.spec.mjs`（新增 8g-2：`.github/workflows/x"y.yml` 命中红线 + PASS 仍 `needs_human_approval`）ALL PASS |
| 2 | `partial-alias-param-plumbing`（`useProviderConfigEditor.ts:313 smartRouteEntries` 漏传 providerName，legacy 别名在总览为空） | 调用补传 `provider.name`；新增组件测试：`Alpha/model-a1` legacy 别名在总览可见且可移出 | `npx vitest run tests/ProviderConfigPage.spec.ts src/stores/__tests__/provider-tier.spec.ts` 34 passed |
| 3 | `anchor-lookup-drops-provider-identity`（`model_panel_index_of_qualified` 仅 SmartRoute 用复合键，All/Preferred 退化为按 id；新增测试为空洞夹具） | `model_panel_index_of_qualified` 在 All/Preferred/SmartRoute 均优先按 `(provider_id,id)` 匹配（无 provider_id 的条目按 current_provider_id 解释），找不到才回退按 id；验收测试改为两个 provider 同名模型 `shared-model` 且列表逆序，确保退化即红 | `cargo-lane test -p pony-tui --test tui_suite tab_view_switch_preserves_selected_model_anchor` 1 passed；`cargo-lane check -p pony-tui --all-targets` exit 0 |
| 4 | `adr-supersede-not-annotated`（旧 ADR 未标部分取代且正文矛盾；AGENTS/git-flow 未补红线例外） | 2026-12-15 旧 ADR 头部加「部分取代」blockquote，并修正 Decision 1 / Consequences 末条现状；`AGENTS.md` §4 与 `.agents/skills/git-flow/SKILL.md` 自动合并条款补红线例外 | `npm run adr:check` PASS；`grep 部分取代` 命中 2 处 |

## 验证汇总
- `node scripts/pr-review.spec.mjs` → ALL PASS
- `node scripts/pr-review-guidelines.spec.mjs` → ALL PASS
- `npx vitest run tests/ProviderConfigPage.spec.ts src/stores/__tests__/provider-tier.spec.ts` → 2 files / 34 passed
- `npx vue-tsc --noEmit` → exit 0
- `bash scripts/cargo-lane.sh test -p pony-tui --test tui_suite tab_view_switch_preserves_selected_model_anchor` → 1 passed
- `bash scripts/cargo-lane.sh check -p pony-tui --all-targets` → exit 0
- `npm run adr:check` → PASS

## 非阻断提示（未本轮处理，留档）
- `saveModelForm` 60 码点校验作用于未规范化 note（review 建议按规范化后判长）。
- `toggleDelegationPool` 读-改-写并发串行化；`is_model_item_in_delegation_pool` 快照短路；Rust 别名不含 provider 显示名；`model_window_editor` 断言硬编码 60。
- `verification-receipt` 的 DEGRADED 自签说明与 Test-Evidence trailer：本 PR 未带 `Dev-Team-Batch` / `Team-Run` trailer，`contract:test-evidence` 门跳过；独立测试证据待人工/CI 复核。
