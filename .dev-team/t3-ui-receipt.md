# T3 交付收据 · TUI/Desktop 智选交互修复（executor-ui 受上游配额限制，由 Lead 补位执行）

- 任务 ID：`task-77e122b4-431c-4c06-8c16-76f6da5ca020`
- 执行者：`executor-ui`（spawn 后立即遇上游 429 限流 `quota 冷却 ~757s`，两轮均未开工；Lead 依「运行时自愈穷尽后补位」执行，保留此记录供 Phase 5 审计）
- 分支：`fix/audit-p0-p2`

## 修改文件清单

1. `crates/pony-tui/src/tui/model_window_editor.rs`（push_typed_char 超限提示 + 单测）
2. `crates/pony-tui/src/tui/model_panel.rs`（别名封装、视图切换锚点、空视图不关面板）
3. `crates/pony-tui/src/tui/render/panels.rs`（池成员判定委托新封装）
4. `crates/pony-tui/tests/tui_suite/tui_six_fixes_acceptance.rs`（锚点回归测试 + 空视图模式断言）
5. `src/components/provider-config/useProviderConfigEditor.ts`（providerName 透传 + 备注超限拒存）
6. `src/components/ProviderConfigPage.vue`（智选总览移出与模型行判定/切换传 providerName）
7. `tests/ProviderConfigPage.spec.ts`（备注超限拒存用例）
8. `.dev-team/t3-ui-receipt.md`（本收据）

注：`crates/pony-tui/src/tui/event_loop/keys_modal.rs` 在 origin/main 已具备 `if select_current_model().is_some()` 守卫，无需改动（C16 仅需 `select_current_model` 空视图不 `end_overlay`）。

## 契约核对（C14–C18）

| ID | 状态 | 实现位置与摘要 |
|---|---|---|
| C14 | 已完成 | TUI `model_window_editor.rs::push_typed_char`：Note 满 60 再输入设 `error = Some("简短备注最多 60 个字符")` 且不改 buffer；单测 `note_input_over_limit_reports_error_without_mutating_buffer`。桌面 `useProviderConfigEditor.ts::saveModelForm`：`Array.from(modelForm.note).length > MODEL_NOTE_MAX_CHARS` → `showToast("简短备注最多 60 个字符，请裁剪后再保存")` 并 return，不落盘；组件测试 `rejects saving model note longer than 60 code points instead of silently truncating`。 |
| C15 | 已完成 | `model_panel.rs::cycle_model_panel_filter` 切前捕获 `(provider_id, id)`，切后 `model_panel_index_of_qualified` → `model_panel_index_of` 重锚并钳位；验收测试 `tab_view_switch_preserves_selected_model_anchor`（SmartRoute→All→Preferred→SmartRoute，跨 provider 同 id 场景保持 prov-a/m-a）。 |
| C16 | 已完成 | `model_panel.rs::select_current_model`：`picked == None` 时不再 `end_overlay()`，设 status notice "当前视图没有可选模型" 并返回 None；`keys_modal.rs` Enter 原已有 `is_some()` 守卫。验收测试空视图断言 `mode == SelectingModel`。 |
| C17 | 已完成 | `model_panel.rs::is_model_item_in_delegation_pool(state, provider_id, id, model)` 单源封装（快照优先，否则 `delegation_pool_aliases`）；`panels.rs::is_item_in_delegation_pool` 委托它；`is_model_in_delegation_pool` 保留精确匹配并补 doc 警示。 |
| C18 | 已完成 | `useProviderConfigEditor.ts` 的 `isModelInDelegationPool/toggleModelDelegationPool` 增加可选 providerName 并透传 store；`ProviderConfigPage.vue` 智选总览 `entry.providerName` 与模型行 `detailProvider.name` 全部传入（tooltip/class/aria/click 四处一致）。 |

## 验证命令与机审结果（Lead 实测）

| 验证项 | 命令 | Exit Code | 关键输出 |
|---|---|---|---|
| TUI 编辑器单测 | `bash scripts/cargo-lane.sh test -p pony-tui --lib model_window_editor` | 0 | `22 passed; 0 failed` |
| TUI 验收（六项） | `bash scripts/cargo-lane.sh test -p pony-tui --test tui_suite tui_six_fixes_acceptance` | 0 | `19 passed; 0 failed`（第一次新测试因夹具未设 preferred 导致 Preferred 视图为空→修正夹具后通过） |
| 桌面组件 + 智选单测 | `npx vitest run tests/ProviderConfigPage.spec.ts src/stores/__tests__/provider-tier.spec.ts` | 0 | `2 files; 33 passed` |
| 空白 | `git diff --check -- <T3 files>` | 0 | 无输出 |
