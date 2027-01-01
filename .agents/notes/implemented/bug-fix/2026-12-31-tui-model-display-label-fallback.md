# Agent Note: TUI 模型展示名回退口径与跨端内部 ID 对账

Status: implemented

## Problem

Windows 桌面端通过 Provider 配置器创建的模型会生成内部 UUID 形式的 `id`（`model-<uuid>`，来自 `src/components/provider-config/useProviderConfigEditor.ts`），并将人类可读名称写入 `name` / `model` 字段（例如 `workbuddy/deepseek-v4.1-flash`）；而 Linux CLI/TUI 自动发现的模型通常满足 `id == name == model`，导致此前未暴露该差异。

TUI 输入框底部状态栏（`crates/pony-tui/src/tui/status_bar.rs`）及欢迎页、Bots 视图、任务中心均通过 `TuiState::resolve_model_display_label(&state.model)` 解析展示文本。此前 `sync_model_preferences_from_view` 仅缓存显式配置的 `alias`，当模型未设置 `alias` 时，`resolve_model_display_label` 直接回退到原始 `state.model`（即内部 UUID `model-b0b9df36-...`），导致 Windows 版 TUI 输入框底栏裸露内部 UUID。

此外，含 `/` 的多级上游模型名（如 `workbuddy/deepseek-v4.1-flash`、`workbuddy/org/deepseek-v4.1-flash`）此前被 `!trimmed.contains('/')` 守卫跳过 `{current_provider_id}/{raw}` 查表与 `direct_match`，在跨提供商同名场景下无法正确命中当前提供商条目。

## Decision

1. **统一模型展示名回退口径**：
   - 在 `crates/pony-tui/src/tui/model_panel.rs` 引入 `resolve_item_display_label(id, name, model, alias)`，按固定优先级解析展示标签：
     `非空 alias` → `非空且非内部 ID 的 name` → `非空且非内部 ID 的 model` → `非空 id`。
   - 当 `name` 为空或本身为内部生成 ID（例如早期配置把 UUID 同写入 `name`）时自动跳过并回退至上游 `model` 名，仅在全部字段均为内部 ID 或为空时才兜底显示 `id`。
   - `crates/pony-tui/src/tui/render/panels.rs::model_original_name` 直接委托 `resolve_item_display_label(..., None)`，消除 `/models` 面板与底栏的重复逻辑与口径分叉。

2. **`TuiState::model_aliases` 语义与统一撞键策略**：
   - `TuiState::model_aliases`（保持既有字段名以兼容调用方与测试）语义升级为「渲染期零读盘的模型展示名缓存」，缓存上述解析后的展示标签而非仅缓存用户别名（已全仓审计，所有读取点均用于展示标签解析）。
   - `sync_model_preferences_from_view` 采用统一的两阶段**先写胜出（first-write-wins）**策略：
     - 先写入当前/默认提供商，再遍历其余提供商；
     - 每个提供商内先写入全部规范 `mid` 键（`{pid}/{mid}`、`{pname}/{mid}`、`mid`），再写入 `upstream != mid` 的上游键（`{pid}/{upstream}`、`{pname}/{upstream}`、`upstream`），全部使用 `.entry(...).or_insert_with(...)`。
     - 这样规范 `{pid}/{mid}` 恒优先于 `upstream` 与 `pname` 键，同一函数内不再混用 `.insert()` 与 `.entry().or_insert_with()`；同提供商下多个模型共享同一 `upstream` 时，无论首个模型是否配置 `alias`，按配置顺序先出现的模型展示名胜出（两个方向均由单测钉死）。

3. **含 `/` 模型名的查表边界**：
   - 移除 `resolve_model_display_label` 中 `{current_pid}/{trimmed}` 查表与 `find_in_items::direct_match` 的 `!trimmed.contains('/')` 限制，以支持 `workbuddy/deepseek-v4.1-flash` 等自带 `/` 的模型名按当前提供商精确命中。
   - 当 `raw` 本身已经是 `other-provider/model` 形式时：`{current_pid}/other-provider/model` 在注册表中不会命中任何键，查询自然落入第 2 步直接查表 `self.model_aliases.get(trimmed)`；在 `find_in_items` 兜底中先扫 `qualified_match` 再扫 `direct_match`，防止跨提供商误命中。

4. **与桌面端 `INTERNAL_MODEL_NAME_PATTERN` 的双端机械对账门禁**：
   - `is_internal_model_id` 按 ASCII 大小写不敏感匹配 `model-<uuid>`、`model-<digits>-<6hex>`、`model-<slug>-default`，与桌面端 `src/components/chat/WorkspaceComposer.vue` 的 `INTERNAL_MODEL_NAME_PATTERN` 保持同口径。
   - 由于 `scripts/ci-scope.mjs` 对纯前端面 PR（`src/**` 除 `src/types/`）会跳过 Rust job，单靠 Rust 测试无法在纯前端 PR 上即时报警。因此建立**双端机械对账**：
     - **前端侧（`verify-frontend`）**：新增 `tests/internal-model-id-parity.spec.ts`，从 `src/components/chat/WorkspaceComposer.vue` 提取 `INTERNAL_MODEL_NAME_PATTERN` 正则字面量（忽略纯格式/空白变更）并比对约定正则字面量与正反例样本向量——任何仅改前端正则的 PR 都会在 `verify-frontend` 中立即非零退出提醒同步 Rust 侧。
     - **Rust 侧（`verify-linux` / `verify-win`）**：在 `crates/pony-tui/src/tui/tests/model_window_editor_tests.rs` 新增 `internal_model_id_matches_desktop_workspace_composer_regex`，提取同一前端正则字面量做比对，并用同一组正反例样本向量校验 `is_internal_model_id` 行为（语义一致性由共享样本向量集与正则字面量变更拦截共同看守，而非形式化等价证明）。

## Alternatives considered

- **仅在 `status_bar.rs` 做局部特判**：会导致欢迎页（`splash.rs`）、Bots 视图（`bots/render.rs`）、任务中心（`task_center.rs`）与 `/models` 面板继续各自回退到 UUID，出现跨视图展示分裂 → 落选。
- **拆分新的 `model_display_labels` 字段保留旧 `model_aliases`**：全仓审计确认不存在只消费「裸用户别名」的读取点，多维护一张并行 HashMap 只会增加同步漏改风险 → 落选，保留字段名并明确文档注释。
- **仅靠注释约定与前端 `WorkspaceComposer.vue` 保持一致**：前端后续新增内部 ID 模板格式时 TUI 会静默分叉 → 落选，改为在 Rust 单测中直接读取前端文件断言正则字面量一致。

## Consequences

- **可见行为变化**：未配置 `alias` 的模型在底栏、启动页、任务中心与 Bots 视图不再回退显示原始 `id`（包括内部 UUID），而是按 `name` → `model` → `id` 展示可读名称；已有单测 `model_alias_persists_and_applies_to_status_bar_splash_and_agents_with_fallback` 与 `cross_provider_same_model_alias_does_not_leak_and_discovery_preserves_alias` 已同步更新断言以锁定新契约。
- **维护成本**：`src/components/chat/WorkspaceComposer.vue` 中 `INTERNAL_MODEL_NAME_PATTERN` 变更时，纯前端 PR 会由 `verify-frontend`（`tests/internal-model-id-parity.spec.ts`）即时拦截，Rust 面 PR 会由 `cargo test -p pony-tui --lib`（`internal_model_id_matches_desktop_workspace_composer_regex`）同步拦截，且两处均先提取正则字面量再比对，避免纯格式改动误报。
