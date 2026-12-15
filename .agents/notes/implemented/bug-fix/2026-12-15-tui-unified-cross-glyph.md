# Agent Note: TUI 否定态字形收敛为单一 `✘`

Status: implemented

## Problem

用户在 TUI 里同时看到两种「叉」：底栏目标段与任务看板的阻塞态画 `✕`（U+2715
MULTIPLICATION X），而队友/子智能体失败态、作业失败态画 `✘`（U+2718 HEAVY BALLOT X），
模型窗口编辑器的禁用开关位又是第三种 `✗`（U+2717 BALLOT X）。三者语义同属「否定」，
却分散在 7 个文件里各写字面量：

- `crates/pony-tui/src/tui/text.rs`：`GLYPH_BLOCKED = "✕"`
- `crates/pony-tui/src/tui/render_text.rs`：`GLYPH_FAIL = "✕"`（消息区自带的第二份真值）
- `crates/pony-tui/src/tui/task_center.rs`：阻塞行、队友失败、live/历史子智能体失败各写 `✕` / `✘`
- `crates/pony-tui/src/tui/render/panels.rs`：任务看板阻塞态 `✕`
- `crates/pony-tui/src/tui/jobs_panel.rs`：失败 `✘`、被杀 `✕`（同一面板两种叉）
- `crates/pony-tui/src/tui/model_window_editor.rs`：禁用位 `✗`
- `crates/pony-agent-core/src/agent/orchestration/settlement.rs`：结算文案前缀 `✕`

同屏两种叉不是配色问题，是**字形真值分裂**：常量只覆盖了一部分调用点，剩下的继续写裸字面量，
于是每次「统一字形」的后续改动都会漏掉几处（上一轮
`2026-12-12-tui-drawer-emoji-glyph-and-session-history-backfill.md` 只统一了 emoji 候选码位，
叉号这一族仍留在字面量里）。

## Decision

**全 TUI 的「否定」字形只认一个常量 `text::GLYPH_CROSS = "✘"`（U+2718）。**

- 选 U+2718 而不是 U+2715 / U+2717 的理由是码位属性，不是审美：`✘` **不在** UCD
  `emoji-data.txt` 的 `Emoji` 属性内（同族在册的是 `✔`(U+2714) 与 `✖`(U+2716)），
  所以它天然不会被终端回落到彩色 emoji 字体，也不需要 VS15 这类「按文本呈现」的补丁；
  而 `✕`/`✗` 虽同样不在册，但没有「更重」的视觉权重，失败/阻塞这类需要被看见的态偏轻。
- `GLYPH_BLOCKED` 保留为 `GLYPH_CROSS` 的**语义别名**（调用点读起来仍是「阻塞」），
  `render_text::GLYPH_FAIL` 同样收敛为别名 —— 保留符号名是为了不惊动 400+ 处既有断言，
  但两处都不再持有独立字面量。
- 作业面板的「失败」与「被杀」**合并成同一个 match 臂**：对用户而言都是「这个作业没成」，
  区别由行尾状态词（`failed` / `killed`）承担，不再靠字形再加一层分叉
  （顺带消掉一条 `clippy::match_same_arms` 新增告警）。
- 消息区 `split_leading_system_status_glyph` 仍**接受** `✕ ` / `✗ ` 前缀，但一律归一化为
  `✘` 再渲染：存量会话日志与历史 turn trace 里写死的是旧前缀，渲染侧必须照收不误
  （向后兼容读、单向写新）。
- 生产侧文案同步改字：`settlement.rs` 的结算行前缀由 `✕` 改为 `✘`，`turn_steer` 的断言随之更新。
- 审计脚本 `tools/tui-audit/checks.py` 的三处叉号正则同时接受新旧码位，避免工具面与新口径脱钩。

不在本次范围：`crates/pony-cli` 的 `✔ ok` / `✘ Failed` 前缀（CLI 是另一套输出面，
`✘` 本就是它的失败字形，无需改动）；`scripts/*.spec.mjs` 的 `✗` 是 Node 自检脚本的控制台前缀，
不属于 TUI 渲染。

## Alternatives considered

- **统一到 `✕`(U+2715)**：只需改 3 处（失败/禁用），改动面最小。否决理由：`✕` 是乘号语义，
  在「阻塞/失败」位置视觉过轻，且现有用户反馈里被当作「两种叉」的另一半正是它；
  统一到更重的 `✘` 才符合「异常必须被看见」的既有配色纪律（`DANGER` 语义）。
- **统一到 `✖`(U+2716 HEAVY MULTIPLICATION X)**：形状最接近 `✕` 的加粗版。否决理由：
  `✖` 在 `emoji-data.txt` 里是 `Emoji` + `Extended_Pictographic`，正是上一轮 ADR 花整节
  避开的彩色 emoji 候选码位，用它等于把刚修好的坑重开。
- **只把 `✕` 改成 `✘`、保留 `✗` 给禁用位**：禁用位与失败位语义确实不同（一个是「没开」，
  一个是「坏了」）。否决理由：两者在同一屏（模型窗口编辑器紧邻模型列表）出现时仍是两种叉，
  用户诉求是「全部改为一套」；语义差异已由颜色（`faint()` vs `DANGER`）承担，无需第三套字形。
- **直接删掉 `GLYPH_BLOCKED` / `GLYPH_FAIL` 两个符号名，全部改叫 `GLYPH_CROSS`**：
  真值最干净。否决理由：这两个名字被 20+ 处测试与渲染点引用，纯改名不带来任何用户可见收益，
  却把 diff 扩到不可评审；保留别名的成本只是一行 `= GLYPH_CROSS`。

## Consequences

- 新增回归断言：`GLYPH_CROSS == "✘"`、`GLYPH_BLOCKED == GLYPH_CROSS`、
  `render_text::GLYPH_FAIL == GLYPH_CROSS`（`tui/tests/drawer_history_and_glyph_tests.rs`），
  以后任何一处再写裸叉号字面量都会在这里被判红。
- 剩余「叉号字面量」只允许出现在两类位置：消息区旧前缀解析（`"✕ "` / `"✗ "` 的
  `strip_prefix`）与解释性注释。其余渲染路径一律走常量。
- 验证：`cargo-lane check -p pony-tui --all-targets` exit 0、`pony-tui --lib` 415 passed、
  `--test tui_suite` 512 passed、`core --lib runtime::turn_steer` 6 passed、
  `npm run rust:lint:tui` PASS（新增/恶化 0）。
- 若将来要为「禁用」与「失败」重新分叉字形，条件是出现真实的用户混淆证据（而非审美偏好），
  且新码位必须先在 `emoji-data.txt` 里确认不在 `Emoji` 属性内。
