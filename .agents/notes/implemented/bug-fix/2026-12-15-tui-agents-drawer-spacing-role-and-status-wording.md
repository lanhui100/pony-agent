# Agent Note: Ctrl+T Agents 页签分区留白、默认角色不上屏、空闲态文案修正

Status: implemented

## Problem

用户在 `Ctrl+T` 任务抽屉的 Agents 页签里报了三处读起来别扭的地方，都在
`crates/pony-tui/src/tui/task_center.rs`：

1. **分区之间没有间距**。「队友 / 子智能体 / ACP 委派」三段的分区标题紧贴上一段的最后
   一行，整块读下来像一张连续的表格，用户分不清某一行属于哪个分区。
2. **默认角色占位上屏**。`spawn_teammate` 未显式指定 `role` 时，后端
   （`pony_agent_core::agent::orchestration::register_teammate`）把 `role` 填成占位值
   `teammate`，于是每一行都渲染成 `名字（teammate）` —— 与分区标题「队友」同义反复，
   纯噪声。
3. **「未激活」不是 `inactive` 的准确字眼**。`TeammateStatus::Inactive` 的语义是
   「上一轮 turn 正常收口，当前没有待办」（`crates/pony-agent-core/src/agent/orchestration.rs`
   的枚举注释），「未激活」读起来像「从没启用过 / 被停用」，误导用户。同时 `active`
   （已登记且有待驱动消息，或刚派生尚未开始跑）被归到兜底分支显示「空闲」，也不准确。

顺带暴露的结构问题：行布局规则（分区标题 / 可选槽位 / 空行）在
`agents_rows`、`agents_selected_row`、`row_pick_indices` **三处各写一遍**，注释里已经
写着「两处条件一旦漂移，鼠标命中与键盘选中的行号就会错位」。本次要往布局里插空行，
必须动这三处，正是最容易错位的时刻。

## Decision

### 1. 分区之间统一留一个空行

新增 `push_agent_section(out, title)`：前面已有内容时先压一条 `gap_row()` 再放分区标题。
队友 → 子智能体、子智能体 → ACP 委派 之间各留一行呼吸；空行不可选、不可点（pick 为 `None`）。
历史兜底分区与提示行原有的空行规则保持不变。

### 2. 默认占位角色 `teammate` 不上屏

`teammate_row` 只在 `meaningful_teammate_role(role)` 返回 `Some` 时才渲染 `（role）`：
空白与 `teammate`（大小写不敏感）返回 `None`。显式角色（`reviewer` / `executor` / `worker` …）
照旧展示 —— 它们携带真实分工信息。

真值源仍是 core 的 `register_teammate`（`role.unwrap_or_else(|| "teammate")`），TUI 侧用
`DEFAULT_TEAMMATE_ROLE` 常量对齐，并在注释里写明出处。

### 3. 六态文案改为与枚举语义一致

- `inactive` → **空闲**（上一轮已收口、无待办）
- `active`（及其它未列出的兜底状态）→ **排队中**（已登记、有待驱动消息或刚派生尚未开跑）
- 其余不变：`failed` 失败 / `interrupted` 已中断 / `running` 运行中 / `provisioning` 启动中 /
  `completed|done` 已完成。

`active` 与 `inactive` 的样式区分（`style_muted` vs `style_faint`）保持不变，
`highlight_selected_line` 的提亮逻辑继续覆盖最弱的 `GHOST` 色。

### 4. 行布局收成单一真值源

新增 `agents_layout(state) -> Vec<(Row, Option<usize>)>`：一趟构建出「逻辑行 + 该行的可选
条目下标」。三个消费方全部从它派生：

- `agents_rows` = 取 `Row`
- `row_pick_indices`（Agents 分支）= 取 `Option<usize>`
- `agents_selected_row` = `position(|(_, pick)| pick == Some(selected))`

`agents_selected_row` 原先手算 `row_index` 的 45 行与 `row_pick_indices` 的 60 行分支全部删除。
以后再加/删一行（分区间距就是一次插入）只有一处需要改。

## Alternatives considered

- **只在「队友 → 子智能体」之间插空行**：完全照用户原话，改动面最小。否决理由：同一页签里
  「子智能体 → ACP 委派」仍会紧贴，三段的分区节奏一半有一半没有，看起来像漏改；统一「分区之间
  一律留一行」才是可解释的规则。
- **整行删掉角色括号（不再展示任何 role）**：最省事。否决理由：`reviewer` / `executor` /
  `worker` 这类显式角色是用户区分队友的唯一信息（名字往往是人名），删掉等于丢信息；只隐藏
  后端自动填的占位值 `teammate` 就能解决噪声。
- **`inactive` 改成「待命」，`active` 保持「空闲」**：`待命` 也说得通。否决理由：`active`
  的真实语义是「有待驱动消息 / 刚派生未开跑」，「空闲」是错的；若 `inactive` 叫「待命」而
  `active` 叫「空闲」，两个词几乎同义且仍然错配。改成「空闲 / 排队中」后两态各自准确。
- **不动三处重复逻辑，只在三处各补一条 `None`**：diff 更小。否决理由：三处手算行号本来就是
  这次风险的来源，补完这行下一次插入还会踩；收敛成 `agents_layout` 后渲染与命中表在结构上
  不可能错位，净删约 70 行。

## Consequences

- 新增回归测试 `agents_sections_are_separated_by_gap_and_default_teammate_role_is_hidden`
  （`crates/pony-tui/src/tui/tests/task_center_acp_and_jobs_tests.rs`）：断言分区标题前有空行、
  `teammate` 角色不上屏、显式 `reviewer` 角色仍上屏。
- 既有断言随文案更新：`待命队友`（active）由 ` · 空闲` 改为 ` · 排队中`，
  `停用队友`（inactive）由 ` · 未激活` 改为 ` · 空闲`。
- 验证：`cargo-lane check -p pony-tui --all-targets` exit 0；`-p pony-tui --lib` 416 passed；
  `--test tui_suite` 517 passed；`npm run rust:lint:tui` 对 `task_center.rs` / 测试文件新增 0
  （同批另有一个 `state.rs` 的 `clippy::single_match_else` 新增，来自并发会话的改动，不在本次范围）。
- `/agents` 花名册面板（`crates/pony-tui/src/tui/render/panels.rs`）仍按 wire 值展示原始
  `role` / `status`（英文小写），本次不改：它是诊断面，与抽屉的用户面口径不同。
- 若将来要把 `inactive` 与 `active` 合并成同一展示态，前提是用户不再需要区分「有消息排队」与
  「彻底空闲」；届时删掉 `排队中` 这一支即可，真值源只有 `agents_layout` 与 `teammate_status_visual` 两处。
