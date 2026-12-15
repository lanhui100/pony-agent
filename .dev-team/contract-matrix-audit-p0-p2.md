# 契约矩阵 · 审核发现项修复（audit-p0-p2）

分支：`fix/audit-p0-p2`（基于 `origin/main` 3c1991f4）　分级：C（安全敏感：CI 门禁/自动合并/权限面 + 跨模块 Rust/TS/TUI/桌面）

> 范围：仅修主分支侧缺陷（T1/T2/T3）与当前特性分支集成冲突（T4）。不改变既有公共 API 语义之外的行为，除非条目明确说明。

## T1 · 审核流水线与自动合并加固（P0-1 / P0-2 / P1-1 / P1-2）

| ID | 契约 | 验收断言（机器可验证） | 位置 |
|---|---|---|---|
| C1 | **P0-1 受信 base 构建隔离**：PR head 检出到 `pr-head/` 子目录，trusted base 检出到 `trusted-base/` 子目录；工作区根不得出现 PR 文件（尤其 `.cargo/config.toml`）；`cargo build` 在 `trusted-base/` 内执行 | `.github/workflows/pr-review.yml` 中不存在把 PR head 检出到 `$GITHUB_WORKSPACE` 根的 `actions/checkout`（PR head checkout 必须带 `path: pr-head`）；trusted-base 检出与构建位于独立子目录；用 `git show`/文本断言确认 | `.github/workflows/pr-review.yml:119-148` |
| C2 | **P0-2 评审工作区不读 PR 指令**：`ponycli` 与 `scripts/pr-review.mjs --workspace` 指向受信 base 工作区（`trusted-base/`）；PR head 对象通过本地 `git fetch` 导入 trusted-base 对象库，保证 `git diff base...head` 可用 | workflow 中 review 步骤不得以 PR head 目录为 `--workspace`；PR head checkout 目录仅用于把对象 fetch 进 trusted-base；`.agents/skills/pr-review/SKILL.md` 解析自 trusted-base | `.github/workflows/pr-review.yml:172-184`, `scripts/pr-review.mjs:446-460` |
| C3 | **红线恢复阻断自动合并**：`resolveMergeDecision(report, redlineMatched)`：`!report.pass → changes_requested`；`redlineMatched.length>0 → needs_human_approval`；否则 `auto_merge`；Markdown 徽标同步（Needs Human Approval / 命中红线路径需人工确认合并） | `node scripts/pr-review.spec.mjs` 含红线命中用例断言 `merge_decision === "needs_human_approval"`、徽标文案含 `Needs Human Approval`；无红线 PASS 仍 `auto_merge` | `scripts/pr-review.mjs:463-523` |
| C4 | **自动合并消费受信审核结果**：review 步骤通过 `--github-output` 写出 `merge_decision` 与 `reviewed_head`（空 diff / 正常路径都写）；job `ponycli-review` 输出这两个值；`auto-merge` 仅当 `needs.ponycli-review.outputs.merge_decision == 'auto_merge'` 且同仓 PR 时运行 | `scripts/pr-review.spec.mjs` 覆盖 `--github-output` 写入两字段（至少含红线/无红线场景）；workflow `auto-merge` 的 `if` 包含 `merge_decision == 'auto_merge'` 断言 | `scripts/pr-review.mjs:637-675,769-791`, `.github/workflows/pr-review.yml:17-26,215-237` |
| C5 | **P1-1 撤销 auto-merge fail-closed + head SHA 锁定**：`revoke-auto-merge` 先查 `autoMergeRequest`，存在则 `--disable-auto`（失败重试后仍失败 → exit 1；查询失败 → exit 1；不存在 → exit 0 提示）；`auto-merge` 用 `gh pr view --json headRefOid` 校验当前 head == `reviewed_head`（不等 → exit 1），并带 `--match-head-commit "$REVIEWED_SHA"` | workflow 文本断言：`--match-head-commit`、`headRefOid` 比对、`revoke` job 不以 `|| true`/仅 warning 放行永久失败 | `.github/workflows/pr-review.yml:65-83,215-237` |
| C6 | **P1-2 草稿 PR**：`on.pull_request_target.types` 含 `ready_for_review`；`auto-merge` 在 `gh pr view --json isDraft` 为 true 时友好退出（exit 0，不报错、不武装）；转 ready 后由新事件重跑审核并重新武装 | workflow 文本断言：types 含 `ready_for_review`；auto-merge 步骤含 `isDraft` 分支 | `.github/workflows/pr-review.yml:6-7,226-237` |
| C7 | **文档与规则同步**：新增 ADR `.agents/notes/implemented/process/2026-12-16-review-gate-hardening.md`（含 `## Alternatives considered`）；`.github/redline-paths.txt` 头注释恢复“命中需人工确认合并”；`.agents/skills/pr-review/SKILL.md` 补红线/人工确认说明（如适用） | `npm run adr:check` exit 0；ADR 含必要章节 | 文档 |

非目标：不改 GitHub Repository Ruleset（仅给出建议命令与理由）；不改 `pr-review-guidelines` 逻辑；不改 `docs-only skip`（PR #290 范围，避免冲突）。

## T2 · 智选机制 Rust/TS 核心修复（P2-1/2/4/5/6/7）

| ID | 契约 | 验收断言 | 位置 |
|---|---|---|---|
| C8 | **tier 推断参数阈值化**：模型名中 `(\d+(\.\d+)?)b` token 数值 ≤ 8.0 → Light（覆盖 0.5b/0.6b/1.5b/7b/8b 等，不再靠枚举表漏项）；新增 `large` → Advanced；`chatgpt` 前缀按 `gpt` 家族处理（`chatgpt-4o-latest` → Standard）；`gpt-oss-*` → Standard；已有全部既有断言不变 | Rust `pony-protocol` delegation tests + TS `provider-tier.spec.ts` 共用夹具 `tests/fixtures/smart-route-parity.json` 逐条通过；含 `qwen3-0.6b→light`、`mistral-large-2411→advanced`、`chatgpt-4o-latest→standard`、`gpt-oss-120b→standard` | `crates/pony-protocol/src/delegation.rs:124-193`, `src/stores/providers.ts:528-579` |
| C9 | **note 规范化 Rust↔TS 严格一致 + 剥离格式符**：两边都剥离 Unicode 格式字符（Cf：软连字符 U+00AD、零宽 U+200B-200F、BiDi U+202A-202E/2066-2069、U+2060-206F、U+FEFF、U+FFF9-FFFB 等），空白折叠规则一致（含 U+0085 按空白折叠）；≤60 Unicode 码点、尾随 trim | 共享夹具 `tests/fixtures/smart-route-parity.json` 内 `note` 用例逐条两端结果相等；新增含 BiDi/零宽/FEFF/NEL 用例 | `crates/pony-protocol/src/delegation.rs:84-100`, `src/stores/providers.ts:514-526` |
| C10 | **智选池别名口径统一**：TS `delegationPoolAliases(providerId, model, providerName?)` 增加 `providerName/id`、`providerName/model` 别名，与核心 `entry_qualified_match` 一致；`isInDelegationPool`/`toggleDelegationPool` 接受可选 providerName | TS 单测：以 `Provider Name/model-id` 存储的旧条目可判定在池中并可被移出 | `src/stores/providers.ts:884-905,1021-1055`, `crates/pony-provider/src/delegation.rs:220-261` |
| C11 | **能力约束委派优先优选**：`resolve_declarative_target` 在未指定 `tier`（仅 `required_capabilities`）时，先在 `eligible` 中取 `is_preferred` 的条目，否则取首个（最低等级）；池上下文指南文案同步说明；“配置池时回落全局默认模型可越池”在函数文档/ADR 明确记载 | Rust 单测：池内同时存在 preferred advanced 与 light 时，仅 `required_capabilities` 请求选中 preferred advanced；无 preferred 时仍选 light | `crates/pony-provider/src/delegation.rs:589-691,404-425` |
| C12 | **~~默认模型 selector 口径一致~~（Lead 裁决：否决并回退）**：`active_default_model_selector` 要求显式 `selected_provider_id` 是有意安全不变量——既有测试 `explicit_model_in_pool_never_escapes_to_forbidden_provider` 与 `default_branch_inherits_host_or_falls_back_to_global_default` 证明：无显式默认选择时禁止回落全局默认，避免越过智选池白名单逃逸到未授权 provider。改动后两测试转红 ⇒ 回退 `validation.rs` 全部改动（保留原语义） | 回退后 `cargo-lane test -p pony-provider --lib delegation` 10/10 通过（含上述两条不变量）；本项以文档补注 `active_default_model_id`（UI 展示用）与 `active_default_model_selector`（路由回落用，需显式默认）差异理由 | `crates/pony-provider/src/config/validation.rs:232-258`（未改） |
| C13 | **共享一致性夹具**：`tests/fixtures/smart-route-parity.json` 成为 Rust/TS 推断与 note 规范化的单真源夹具（tier 用例 + note 用例） | 两端测试读取同一文件并通过 | 新文件 |

非目标：不改 `HostAvailabilityCheck::Skip` 行为（仅补注释说明）；不改 `delegation_pool` JSON 键名；不改既有协议字段。

## T3 · TUI / Desktop 交互修复（P2-3 / P2-4 / P2-9 / P2-11）

| ID | 契约 | 验收断言 | 位置 |
|---|---|---|---|
| C14 | **备注超限不静默**：TUI `push_typed_char` 在 Note 焦点满 60 字且继续输入时设置 `edit.error = Some("简短备注最多 60 个字符")`（可被下一次有效输入清除）；桌面 `saveModelForm` 在 note 码点数 > 60 时拒绝保存并 `showToast` 提示（不再静默截断） | TUI 单测：满 60 再输入产生 error 且 buffer 仍 60；桌面测试：超 60 保存被拒且未调用 upsertModel/saveRegistry | `crates/pony-tui/src/tui/model_window_editor.rs:278-286`, `src/components/provider-config/useProviderConfigEditor.ts:1151-1208` |
| C15 | **智选视图切锚点**：`cycle_model_panel_filter` 切换 All/Preferred/SmartRoute 时保留当前选中项身份（先按 `(provider_id,id)` 再按 `id` 重锚），越界钳位到 `len-1`/0 | TUI 单测：选中 SmartRoute 中非首项切到 All 仍选中同一 `(provider_id,id)` | `crates/pony-tui/src/tui/model_panel.rs:130-160` |
| C16 | **空视图 Enter 不关面板不误报**：`select_current_model` 当视图为空返回 `None` 时不调用 `end_overlay()`（保持选择面板打开并设提示）；`keys_modal.rs` Enter 分支仅当 `Some` 时 push 切换消息 | TUI 单测：空 SmartRoute 按 Enter 后 mode 仍 `SelectingModel`、无新增 System 消息；非空仍正常切换并关闭 | `crates/pony-tui/src/tui/model_panel.rs:177-192`, `crates/pony-tui/src/tui/event_loop/keys_modal.rs:222-229` |
| C17 | **池成员判定单源封装**：`model_panel.rs` 增加 `is_model_item_in_delegation_pool(state, provider_id, id, model)`（内部走别名判定+smart_route_items 快照），`panels.rs::is_item_in_delegation_pool` 改为委托它；原 `is_model_in_delegation_pool` 保留并标注仅精确匹配 | 单测/编译：TUI tests 全绿；panels.rs 仍按别名正确显示“智选”徽标 | `crates/pony-tui/src/tui/model_panel.rs:109-134`, `crates/pony-tui/src/tui/render/panels.rs:117-129` |
| C18 | **桌面端透传 providerName**：`ProviderConfigPage.vue` / `useProviderConfigEditor.ts` 调用 `isInDelegationPool/toggleDelegationPool` 时传入 `provider.name`，旧 `Provider Name/model` 条目可判定可移出 | 相关前端单测通过（含新增 providerName 用例） | `src/components/provider-config/useProviderConfigEditor.ts:339-366`, `src/components/ProviderConfigPage.vue:481,886,902` |

非目标：不改动智能体抽屉/Ask 面板等无关组件；不新增 TUI 主题色；不改 `render/mod.rs` 面板高度算法（复核未确认缺陷，仅记录）。

## T4 · 特性分支集成（P1-3，`feat/model-selection-l2-l3`）

| ID | 契约 | 验收断言 |
|---|---|---|
| C19 | `git merge origin/main` 进 `feat/model-selection-l2-l3`，解决 3 处冲突：`state.rs`（#285 迁移 `select_current_model` 到 `model_panel.rs` 且跨提供商更新 `current_provider_id`；本分支的落盘 + `publish_session_model_selection` 逻辑移植到 `model_panel.rs::select_current_model`，落盘目标 provider 用 `m.provider_id`）、`docs/observability.yaml`（双方追加条目都保留）、`backlog/log/20261215T135524Z-provider-2ffb.jsonl`（保留 main 行 + 追加分支 dedup 行） | `git merge` 完成无标记；`grep -R '^<<<<<<<'` 为空 |
| C20 | 编译/测试：`bash scripts/cargo-lane.sh check -p pony-tui --all-targets` 或 `cargo-lane check` 目标 crate exit 0；`bash scripts/cargo-lane.sh test -p pony-tui --lib model_panel`（相关用例）通过 | 机器 exit 0 收据 |

## 门禁与证据

- 独立 Test Agent（L2-T）：首步加载 `test-expert`；对本契约矩阵中 C1-C19 逐条独立验证（以机器命令收据为准），不得修改业务实现文件。
- Lead 收口：`node scripts/pr-review.spec.mjs`、`node scripts/pr-review-guidelines.spec.mjs`、`npm run adr:check`、`npm run version:check`、TS vitest 相关 spec、`cargo-lane` 相关 crate check/test、`git diff --check`；结果写入 `.dev-team/` 收据。
