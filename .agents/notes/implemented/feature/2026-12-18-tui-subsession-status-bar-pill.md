# Agent Note: TUI 子会话状态胶囊与快捷键收敛至底栏左槽

Status: implemented

## Problem

在 `pony-tui` 中，当用户通过 `Ctrl+T` 面板进入某个子智能体或队友会话时，原实现（见已归档的 ADR 0083 §决策 7）在输入框下方额外叠加 1 行独立的 `render_sub_session_badge` 徽标行，同时底栏左侧继续保留主会话的任务摘要（`任务 x/y`、`目标` 等）。这带来两项体验与视觉问题：

1. **底部两行堆叠拥挤且语义冲突**：输入框下方额外增高 1 行，且在子会话视图内仍展示主会话的任务进度，主/子上下文边界模糊。
2. **主/子视觉辨识度不足**：仅靠普通纯文本字符难以一眼区分当前处于子智能体/队友会话还是主会话，且缺少实时的子会话运行状态反馈（如 `运行中`、`待审批`、`失败`、`已完成`、`已中断`）。

## Decision

取代原「输入框下方独立徽标行」设计，将子会话身份、实时状态与快捷键提示统一收敛进底栏左侧槽位（`status_bar::status_line`），与主会话共享完全一致的底部几何高度：

1. **移除独立堆叠行**：删除 `render/mod.rs` 中的 `badge_h` 额外高度计算与 `composer::render_sub_session_badge`，主/子会话统一为 `band_h = input_h + 1`、`bottom_h = input_h + 2`。
2. **低饱和语义胶囊 + `»` 图标**：
   - 在 `theme.rs` 新增低饱和胶囊底色 token：`SUB_PILL_BG`、`SUB_PILL_WARN_BG`、`SUB_PILL_DANGER_BG`（已完成态复用 `SURFACE_SEL`），均满足 WCAG AA 对比度（≥ 4.5:1）。
   - 子会话底栏左槽以无 emoji 的 ` » 子智能体 `（U+00BB）胶囊起排，直接替代主会话任务摘要。
3. **单一投影真值与实时状态优先序**：
   - 在 `projection.rs` 抽离 `sub_session_detail_text` 作为唯一身份详情真值（并对 `name == "子智能体" && role == "subagent"` 去重），由 `status_bar::sub_session_status_spans` 与纯文本投影 `sub_session_badge_text` 共同复用。
   - `sub_session_status_visual` 按 `WaitingApproval > Running > 本视口续问流式/在飞（覆盖终态）> Failed / Completed` 判定子智能体状态；队友状态优先读 `agent_roster_state`，抽屉关闭时按 `active_teammate_target` 校验后回退 `TaskGlance` 快照。
4. **响应式宽度让位**：
   - 中槽（瞬时 `status_notice` / `queue_notice`）优先于静态快捷键文本保留：`sub_hint_tier` 按 `0 → 1 → 2` 压缩、超长 `detail` 局部截断、`→ 3` 后才放弃中槽；
   - 极窄屏（`< 14` 列可用左槽）先让位右槽模型，且 `ellipsize_spans` 在带 `bg` 的 span 内截断时继承 `bg` 样式，避免胶囊右缘被无底色 `…` 劈裂。

## Alternatives considered

1. **方案 A：保留输入框下方独立徽标行，仅优化配色与图标**
   - 优点：不改动 `status_line` 宽度预算与让位状态机。
   - 缺点：仍存在底部 2 行堆叠与主会话任务摘要残留，未解决根本的视觉拥挤与主/子语义冲突。
2. **方案 B：使用 Unicode Emoji（如 🤖 / 🔀）或反白高亮方块作为子会话前缀**
   - 优点：辨识度强。
   - 缺点：Emoji 在不同终端下宽度（1 列 vs 2 列）不一致易引发对齐与换行错位；全反白高亮块在暗色 TUI 主题下视觉噪音过大。`»`（单宽 BMP 字符）+ 低饱和语义胶囊底色兼顾跨终端宽度稳定与视觉层次。
3. **方案 C：直接删除 `sub_session_badge_text` 公开函数**
   - 优点：减少一个函数。
   - 缺点：既有黑盒契约测试（`w3_sub_session_nav_test.rs`）依赖纯文本投影函数；改为由 `sub_session_detail_text` 统一真值并让 `sub_session_badge_text` 委托调用，既消除双真值漂移又保持契约兼容。

## Verification

- `cargo test -p pony-tui --quiet`：全量单测与集成测试通过（覆盖底栏替换主会话摘要、语义胶囊底色、120 列保留中槽提示与排队计数、超长名称局部截断、窄屏不劈裂胶囊、追问覆盖终态与队友目标校验）。
- `cargo clippy -p pony-tui --no-deps --tests -- -D warnings`：0 警告。
- `node scripts/check-file-size.mjs --baseline scripts/file-size-baseline.json`：0 new violation。
- `node scripts/backlog.mjs lint` 与 `npm run adr:check`：通过。
