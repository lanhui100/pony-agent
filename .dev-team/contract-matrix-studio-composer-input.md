# 契约矩阵：Studio 输入框（composer）中文字符渲染

> 状态：**契约冻结（B 级）**。Owner：Protocol Agent（`protocol-agent`）。
> 任务分级：**B 级** —— 机械触发：变更面命中 `.dev-team/blast-keywords.txt:14`（`saturating_add`），且跨「UI 渲染」与「输入光标映射」两个关注面（`crates/pony-tui/src/tui/studio/render.rs` 的折行布局 + 光标定位）。
> 真源：`crates/pony-tui/src/tui/render_text.rs:345` 的 `layout_input_with_breaks` 返回**字符索引**区间；`TuiState::input_cursor` 是**字符下标**（`crates/pony-tui/src/tui/state.rs:505-506`）。

## 1. 写域（严格边界）

| 角色 | 允许写 | 禁止 |
|---|---|---|
| Protocol Agent（本文件） | `.dev-team/contract-matrix-studio-composer-input.md`、`.dev-team/nfr-baseline-studio-composer-input.json` | 业务代码、测试、git 写操作 |
| Test Agent（红相 L2 验收） | `crates/pony-tui/tests/studio_composer_input_contract.rs`、`.dev-team/red-phase-studio-composer-input.log` | 业务代码 |
| Executor（最小修复） | `crates/pony-tui/src/tui/studio/render.rs`（仅 `render_studio_composer` 及其接线） | 测试文件、其他模块、git 写操作 |

## 2. 根因与证据（path:line，已实测复核）

**根因一句话**：`layout_input` 产出的是**字符索引**区间 `(char_start, char_end)`，而渲染函数 `render_studio_composer` 把它当**字节偏移**去切 `&str`（`display.get(..)`），并把**字节偏移** `cursor_byte` 与字符区间混算 —— 纯 ASCII 时两者数值相等所以不显形，非 ASCII（CJK）时字符索引落不到 UTF-8 字符边界 ⇒ `display.get` 返回 `None` ⇒ 该行退化成空串（只剩前缀），光标列也归零/错行。

| 位置 | 证据 | 后果 |
|---|---|---|
| `crates/pony-tui/src/tui/studio/render.rs:161-163` | `let display = composer_display_text(state);` → `let wrapped_lines = layout_input(&display, inner_w);` | 折行区间来自 `layout_input`（字符索引） |
| `crates/pony-tui/src/tui/studio/render.rs:227` | `render_studio_composer(f, composer_rect, &display, &wrapped_lines, state.input_cursor);` | 传入 `state.input_cursor`（字符下标，见 `state.rs:505-506`） |
| `crates/pony-tui/src/tui/render_text.rs:345-371` | `layout_input_with_breaks` 文档与实现均按 `chars: Vec<char>` 的 `enumerate()` 下标 `i` 产出 `(start, end, LineBreakKind)` —— **字符索引**，非字节偏移 | 区间语义真值源 |
| `crates/pony-tui/src/tui/render_text.rs:374-380` | `layout_input` 直接 map 掉 `LineBreakKind`，保留 `(char_start, char_end)` | 同上 |
| `crates/pony-tui/src/tui/studio/render.rs:654-657` | `let cursor_byte = display.char_indices().nth(cursor_char).map_or(display.len(), \|(b, _)\| b);` | 这是**字节偏移**（注释名也写了 byte） |
| `crates/pony-tui/src/tui/studio/render.rs:658-664` | `cursor_row` 用 `cursor_byte >= b_start && cursor_byte <= b_end` 与**字符区间**比较 | 非 ASCII 时行号错判 |
| `crates/pony-tui/src/tui/studio/render.rs:677` | `let line_text = display.get(b_start..b_end).unwrap_or("");` | 把字符区间当字节区间切 `&str`：非 ASCII 时切点非字符边界 ⇒ `None` ⇒ 空行（CJK 输入整行消失） |
| `crates/pony-tui/src/tui/studio/render.rs:692-696` | `display.get(a..cursor_byte.clamp(a, b))` —— `a`/`b` 是字符索引、`cursor_byte` 是字节偏移 | 混用两套索引口径 ⇒ 光标列错（`None` ⇒ `0` 或切到错误位置） |
| `crates/pony-tui/src/tui/studio/render.rs:697-703` | `cx = x + 3 + col_w`、`cy = y + 1 + rel_row`、`set_cursor_position((cx, cy))` | 光标列错误的落点 |
| `crates/pony-tui/src/tui/studio/render.rs:638-652` | 空输入分支：绘制 placeholder `发给主理，或 @搭档 插队…` 并设光标 `(x+3, y+1)` | 回归基线，不得被修复破坏 |

**修复方向（不限制实现细节，仅约束行为）**：`render_studio_composer` 内部必须用**单一索引口径**（建议按 `Vec<char>` 或 `char_indices()` 统一换算为字节边界）完成「行切片 / 行判定 / 光标列」，`layout_input` 与 `state.input_cursor` 的字符索引语义不下沉改动。

## 3. 契约条目 C1..C5（黑盒可机械验收）

**观测口径（统一）**：
- 黑盒入口：`pony_tui::tui::ui` 配合 `ratatui::backend::TestBackend`（既有测试用法见 `crates/pony-tui/src/tui/studio/render.rs:751-770`）。
- 状态构造：`TuiState::default()` → `state.studio.mode = ViewMode::Studio`，设置 `state.input_buffer` 与 `state.input_cursor`（字符下标）。
- 正文重建：逐 cell 取 `buf[(x, y)].symbol()` 并按 `str_width(symbol).max(1)` 步进（沿用既有 `render_to_string` 口径），每行去掉 3 列前缀（首行 ` › ` / 续行 `   `）后 `trim_end()` 得正文，行号/列号以 buffer 坐标为准。
- 光标位置：`terminal.get_cursor_position()` 返回的 `(x, y)`。

| ID | 断言（验收标准） | 观测方式（黑盒） | 预判红相 |
|---|---|---|---|
| **C1** | **纯 CJK 输入在 Studio 输入框可见且不 panic**：`input_buffer = "你好世界"`、`input_cursor = 4`，80×24 渲染 → 输入框正文行包含完整 `"你好世界"`。 | `render::ui` + TestBackend；正文行重建后 `contains("你好世界")` 为真；整帧无 panic、退出码 0。 | 当前 `display.get(0..4)` 非字符边界 ⇒ `None` ⇒ 该行正文为空，断言失败。 |
| **C2** | **ASCII + CJK 混排可见，软折行边界不丢字**：(a) `input_buffer = "hi 你好 abc"`、`input_cursor = 9`，80×24 → 单行正文包含 `"hi 你好 abc"`；(b) 窄宽度（如 TestBackend 宽 20 ⇒ `inner_w = 16`）输入 `"你好世界你好世界"`（显示宽 24 列）→ 折成多行，按行序把各行正文拼接后逐字符等于原输入（`\n` 显式换行同理，按行拆开后拼接）。 | 同 C1 观测口径；(a) 单行 `contains`；(b) 可见正文行拼接 == 原串（无丢字/无乱序/无 panic）。 | 当前切行 `get` 全部/部分 `None`（空行）或截断，拼接不等于原串。 |
| **C3** | **光标列按显示宽度（CJK=2、ASCII=1），行号按视觉行**：(a) `input_buffer = "a你b"`、`input_cursor = 2`（`'a'`+`'你'` 之后）→ 光标 `y` 等于该正文行所在行，`x` 相对正文起点列偏移 = `str_width("a你") = 3`；(b) 光标置于结尾时 `"你好"`、`input_cursor = 2` → 列偏移 = `4`；(c) 软折行后光标处于第二视觉行时：`y` 递增 1 行、`x` 相对该续行正文起点按该行前置字符显示宽度计。 | `terminal.get_cursor_position()`；正文起点列由该 render 行第一个正文字符的 buffer `x` 确定（或按 `area.x+3` 口径），断言 `cursor_x - body_x == 期望显示宽度`、`cursor_y == 期望视觉行`。 | 当前 `display.get(a..cursor_byte.clamp(a,b))` 混用字符/字节 ⇒ `col_w` 为 0 或错值，列断言失败。 |
| **C4** | **空输入 placeholder 回归不破**：`input_buffer = ""`、`input_cursor = 0`，80×24 → 输入框正文包含 `"发给主理，或 @搭档 插队"`（全角省略号可接受 `…` 截断口径按宽度），且光标位置 = 输入区首行前缀后首列 `(area.x + 3, area.y + 1)`（即与修复前逐点一致）。 | 同 C1 观测 + `get_cursor_position()` 断言 `equals((composer_x + 3, composer_y + 1))`；与既有 placeholder 渲染行为一致。 | 修复误伤空输入分支才会红；作为回归守卫。 |
| **C5** | **既有测试全绿 + 新增契约测试全绿**：(a) 红相验收测试目标通过：`bash scripts/cargo-lane.sh test -p pony-tui --test studio_composer_input_contract` exit 0；(b) 整 crate 既有回归不破：`bash scripts/cargo-lane.sh test -p pony-tui` exit 0（含既有 `studio::render` 单测与 composer 多行导航单测）。 | 两条命令的退出码与测试计数（0 failed）。 | 修复引入编译错/回归时退出码非 0。 |

**边界与已知限制**：
- `composer_display_text(state)` 在存在 `collapsed_pastes` 时返回折叠后文本，其显示光标与 `state.input_cursor` 存在坐标换算（`project_composer_display` 已给出 `display_cursor`）；本批契约**不改变**该折叠语义，`render.rs:227` 现直接传 `state.input_cursor` 的既有行为不在 C1–C4 覆盖范围（如需修复另立任务）。
- 宽字符占 2 列的折行由 `layout_input_with_breaks` 的 `char_width` 决定，本契约只断言最终渲染可见性与光标落点，不改宽度算法。
- 修复不得改变 `layout_input` / `layout_input_with_breaks` 的返回语义（字符索引），也不得改 `render_text.rs`。

## 4. 验收命令口径（不臆造）

- 红相（Test Agent，预期非 0 退出并留原始 stdout 到 `.dev-team/red-phase-studio-composer-input.log`）：
  `bash scripts/cargo-lane.sh test -p pony-tui --test studio_composer_input_contract`
- 绿相（Executor 修复后，两条都应 exit 0）：
  `bash scripts/cargo-lane.sh test -p pony-tui --test studio_composer_input_contract`
  `bash scripts/cargo-lane.sh test -p pony-tui`
- 波形图：C1–C3 红相必须失败（C1/C2 空行或丢字、C3 列错）；C4 在红相阶段可绿（回归守卫）；C5 绿相阶段全绿。
