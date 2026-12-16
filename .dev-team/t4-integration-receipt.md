# T4 集成收据 · feat/model-selection-l2-l3 × origin/main 冲突修复

- 任务 ID：`task-d029cb6f-6273-4e2e-b24e-5c4df5c61dc1`
- 状态：**已生成可合入的集成分支**（未直接改动并发会话的 `feat/model-selection-l2-l3`，该分支当前在其 worktree `/home/dm/pony-agent-worktrees/model-selection-l2-l3` 有未提交改动 cfd812de+2 文件）
- 集成分支：`integrate/model-selection-l2-l3-on-main`（基于 `feat/model-selection-l2-l3` @ cfd812de，合并 `origin/main` @ 3c1991f4）
- 合并提交：`b0d22188`

## 冲突与解决

| 文件 | 冲突类型 | 解决 |
|---|---|---|
| `crates/pony-tui/src/tui/state.rs` | content（2 处） | ① import 行采纳 origin/main（`new_session_id, normalize_paste,`）；② `open_model_selector/cancel_model_selector/next_model/prev_model/select_current_model` 旧副本按 origin/main 删除（已外移到 `model_panel.rs`）；保留本分支 `model_selection_registry` 字段与 `None` 默认值 |
| `backlog/log/20261215T135524Z-provider-2ffb.jsonl` | add/add | 保留 origin/main 5 行 + 追加本分支 `dedup B1797342936646` 两行（共 7 行） |
| `docs/observability.yaml` | 自动合并 | 双方 2026-12-15 归属登记段均保留（智选 + 会话级各 1 条） |
| `crates/pony-tui/src/tui/model_panel.rs` | 自动合并 + 语义移植 | origin/main 新方法 `select_current_model` 不含会话级写入——手工移植：跨提供商先切 `current_provider_id` → 写 `self.model`/窗口 → `persist_selected_model` 成功后再 `publish_session_model_selection`（契约 §1.2/A1：落盘失败不写会话级 pending） |
| `crates/pony-tui/tests/tui_suite/model_selection_persistence.rs` / `model_selection_write_path.rs` | 衍生编译适配 | `ProviderModelConfig` 构造补 `note: None`（#285 新增可选字段；纯字段补齐，无逻辑改动） |

## 验证（Lead 实测）

| 验证项 | 命令 | Exit | 结果 |
|---|---|---|---|
| 全目标编译 | `bash scripts/cargo-lane.sh check -p pony-tui --all-targets` | 0 | 通过（首轮报 2 处 missing field `note` → 补字段后通过） |
| 会话选择契约 | `bash scripts/cargo-lane.sh test -p pony-tui --test tui_suite model_selection` | 0 | `7 passed; 0 failed`（A1/A2/A3/A4/C7 全绿） |
| 全量 TUI 验收 | `bash scripts/cargo-lane.sh test -p pony-tui --test tui_suite` | 0 | `521 passed; 0 failed` |
| 编辑器单测 | `bash scripts/cargo-lane.sh test -p pony-tui --lib model_window_editor` | 0 | `21 passed; 0 failed` |

## 后续动作（交由并发会话/人工）

- 在 `feat/model-selection-l2-l3` 所在 worktree 完成当前未提交改动后，可直接把集成分支作为合并结果（如 `git merge integrate/model-selection-l2-l3-on-main` 或 rebase/cherry-pick `b0d22188`），或由维护者把该分支快进到集成结果；
- 本分支尚未包含 `fix/audit-p0-p2` 的主分支侧修复（两分支独立；`fix/audit-p0-p2` 合入 main 后再做一次 rebase 即可生效）。
