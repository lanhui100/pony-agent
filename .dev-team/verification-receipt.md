# 交付验证收据 · audit-p0-p2

分支：`fix/audit-p0-p2` @ `391eeddd`；集成分支：`integrate/model-selection-l2-l3-on-main` @ `b0d22188`

| 门禁/测试 | 命令 | Exit | 关键结果 |
|---|---|---|---|
| 审核脚本自检 | `node scripts/pr-review.spec.mjs` | 0 | ALL PASS（含红线 needs_human_approval、--github-output PASS/空 diff/红线、PASS badge 等） |
| 指南聚合自检 | `node scripts/pr-review-guidelines.spec.mjs` | 0 | ALL PASS |
| protocol 单测 | `bash scripts/cargo-lane.sh test -p pony-protocol --lib delegation` | 0 | 6 passed（含共享夹具 parity） |
| provider 单测 | `bash scripts/cargo-lane.sh test -p pony-provider --lib delegation` | 0 | 10 passed（C12 回退后含既有不变量 2 例） |
| TUI 编辑器单测 | `bash scripts/cargo-lane.sh test -p pony-tui --lib model_window_editor` | 0 | 22 passed（含新增超限提示） |
| TUI 六项验收 | `bash scripts/cargo-lane.sh test -p pony-tui --test tui_suite tui_six_fixes_acceptance` | 0 | 19 passed（含新增锚点回归、空视图不关面板） |
| TUI 全量验收 | `bash scripts/cargo-lane.sh test -p pony-tui --test tui_suite` | 0 | 515 passed |
| TUI 全目标检查 | `bash scripts/cargo-lane.sh check -p pony-tui --all-targets` | 0 | 通过 |
| TS 前端单测 | `npx vitest run tests/ProviderConfigPage.spec.ts src/stores/__tests__/provider-tier.spec.ts` | 0 | 2 files / 33 passed |
| clippy 棘轮 protocol | `npm run rust:lint:protocol` | 0 | PASS 新增/恶化 0 |
| clippy 棘轮 provider | `npm run rust:lint:provider` | 0 | PASS 新增/恶化 0 |
| clippy 棘轮 tui | `npm run rust:lint:tui` | 0 | PASS 新增/恶化 0 |
| ADR 门禁 | `npm run adr:check` | 0 | verify-note 全部通过 + 归档封印 121 条通过 |
| 版本同步 | `npm run version:check` | 0 | PASSED |
| 账本 lint/doctor | `node scripts/backlog.mjs lint && node scripts/backlog.mjs doctor` | 0 | PASS；B1797377799333 已登记并闭环 |
| 空白检查 | `git diff --check` | 0 | 无输出 |
| 可观测性变更门禁 | `audit-diff.sh --base 3c1991f4 --repo .` | 0 | `[OK] audit-diff: 无越界实现、收口点完整`（扫描 27 文件/966 行新增） |
| 可观测性声明门禁 | `check-declaration.sh .` | 0 | `结论: PASS (exit=0)` 四维一致性通过 |

## 集成分支（T4）追加验证

| 项 | 命令 | Exit | 结果 |
|---|---|---|---|
| 全目标编译 | `bash scripts/cargo-lane.sh check -p pony-tui --all-targets` | 0 | 通过（补 2 处 `note: None` 衍生字段后） |
| 会话选择契约 | `bash scripts/cargo-lane.sh test -p pony-tui --test tui_suite model_selection` | 0 | 7 passed |
| TUI 全量验收 | `bash scripts/cargo-lane.sh test -p pony-tui --test tui_suite` | 0 | 521 passed |
| 编辑器单测 | `bash scripts/cargo-lane.sh test -p pony-tui --lib model_window_editor` | 0 | 21 passed |

## 说明

- 子代理（executor-ci / executor-rust / executor-ui，以及审查用 Subagent）在 2026-12-16 07:1x–07:3x 遇上游 `gemini-app2api/gemini-neon` 429 配额耗尽：executor-ci 完成 T1 并标 complete；executor-rust 写完 T2 主体但未收尾；executor-ui 两轮未开工。缺的收尾与 T3/T4 由 Lead 依「运行时自愈穷尽后补位」完成，审查收据如实标 `DEGRADED + self_signed`，未伪造独立 Test Agent 证据。
- 需要独立验证的残留项（建议 CI 或人工复核）：GitHub Actions 远端实际执行 `pull_request_target` + 双子目录 checkout + 本地 `git fetch` 导入对象路径（receipt 中做过本地双仓模拟冒烟，未在真实 Actions 跑）；ruleset 把 `Pony Agent Review` 加为 required check（外部设置，未自动改，参考命令在 ADR）。
