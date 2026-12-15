# Agent Note: TUI 提问面板的层次、换行解析与粘贴归属

Status: implemented

## Problem

TUI 的 `ask_user` 内联面板（`crates/pony-tui/src/tui/ask_panel.rs`）有三处用户可感知的缺陷：

1. **没有层次**。标题 chip（`◆ 提问`）与问题正文都是 `TERRACOTTA_BRIGHT + BOLD`，正文又和选项
   一样铺满整块，整块都在喊，用户看不出「哪一行是标题、哪一行是问题、哪一行是可点的选项」。
2. **换行没被解析**。模型常把换行写成 JSON 双层转义（`"\\n"`），到 TUI 手里就是两个字符
   `\` + `n`；旧实现只做 `replace('\n', " ")`（把**真实**换行压成空格），字面 `\n` 则原样上屏，
   用户看到的是「第一行\n第二行」。
3. **自定义输入行三处问题**：
   - 空态占位 `自定义输入` 用的是与真实输入同色的正文色，读起来像"这里已经有内容了"；
   - 光标只在呼吸的偶数帧插入 `▏`（1 列），行宽每 450ms 变一次，折行行数与面板高度随之抖动；
   - bracketed paste 无条件写 `TuiState::input_buffer`：Ask 面板自由输入聚焦时粘贴既没进那个
     字段（用户看到"字打进去了、粘贴却没出现"），文本还留在被面板遮挡的 Composer 里，下一次
     提交可能把它当消息发出去。

## Decision

按「一处口径、纯函数先行」改三处，全部落在 `ask_panel.rs` / `text.rs`：

- **层次**：标题 chip 保留 `TERRACOTTA_BRIGHT + BOLD`（它是唯一的强调锚点），问题正文降为
  `theme::INK` 常规字重，选项沿用既有「焦点行 `SURFACE_SEL` 整块铺底 + 加粗标签」。三级层次
  靠「强调色加粗 → 正文色常规 → 弱化色常规」拉开，不再靠两处同时加粗。
- **换行**：新增 `text::decode_escaped_newlines`（`\n` / `\r\n` / `\r` / `\t` 还原，其余反斜杠
  序列原样保留）与 `ask_question_lines(question, width)`（还原转义 → 按真实换行分段 → 逐段
  CJK 宽度折行，空行保留为段落分隔）。**高度计算与渲染共用同一函数**，行数不会分叉。
- **占位与光标**：新增 `ASK_CUSTOM_INPUT_PLACEHOLDER`（`自定义输入…`，`theme::GHOST` 最弱前景、
  非粗体），有内容时立刻让位给正文色内容。光标改为**恒定 1 列**：亮帧画 `▏`、暗帧画等宽空格，
  字形变、宽度不变，折行行数与面板高度恒定。
- **粘贴归属**：新增 `TuiState::ask_custom_input_focused()` 与 `insert_paste_routed()`（挂在
  `ask_panel.rs` 的 `impl TuiState` 分块，与判据/渲染同家）。判据与键位处理同一条
  （`ask.is_custom_input_active`）：聚焦时粘贴经 `text::paste_to_single_line` 折叠成单行写入
  `ask.custom_input` 并返回 `true`；未聚焦时回落到 `insert_paste`（Composer）。事件循环的
  `UiEvent::InputPaste` 改调路由入口。
- 选项行与自定义输入行共用内部 `ask_rows_from_content`（折行/缩进/右侧铺底只有一份实现），
  焦点态用 `AskRowFocus` 枚举而非 `bool`（仓内 lint 表把 bool 形参按零容忍登记；公开的
  `ask_option_rows` 保留既有 bool 签名，不因 lint 改外部契约）。

## Alternatives considered

1. **正文继续加粗、只换颜色**：落选。终端里颜色差在 256 色/低对比主题下几乎不可辨，字重是唯一
   跨终端稳定的层次信号；标题既然已加粗，正文再加粗等于没有层次。
2. **在投影层（`ask_question_from_pending`）就还原转义**：落选。投影层拿到的是宿主 `prompt`，
   同一段文本还会进会话记录与桌面端（`AskUserToolCallCard.vue` 自己也认 `\n`）；在渲染层还原
   只影响"怎么显示"，不改数据契约，回滚面最小。
3. **换行只在渲染处 `replace("\\n", "\n")`**：落选。这样会连带改写 `\t`、`\r\n` 与正则/路径里的
   反斜杠，且高度计算与渲染若各写一次必然分叉。抽成纯函数后两处共用同一口径，并有单测锁住
   「非换行转义原样保留」。
4. **光标用终端硬件光标（`Frame::set_cursor_position`）**：落选。Ask 面板是覆盖层，硬件光标
   与 Composer 的光标归属会打架（同一帧只有一个硬件光标位），且隐藏/显示会带来闪烁。
5. **自定义输入支持多行粘贴原样保留**：落选。该字段只有"末尾追加 + 退格"两个编辑操作，多行
   内容既无法定位编辑，提交后模型收到的也是带 `\n` 的"单行"答案；折叠成单行与键入路径同形状。
6. **粘贴路由判据用 `mode == AskUserQuestion`**：落选。Ask 面板打开但焦点在真实选项上时，粘贴
   应当仍归 Composer（用户可能在准备下一条消息）；用 `is_custom_input_active` 才是"谁在接收键入"。

## Consequences

- 面板层次可辨：标题 / 问题 / 选项三级分明，问题正文常规字重更耐读，长问题按段落换行。
- 字面 `\n` 不再上屏；`\n` 一律视为换行是已知取舍（无法区分「模型写的换行」与 Windows 路径
  `\new`），提问正文以自然语言为主，把"换行没生效"判为更严重错误。
- 光标呼吸不再改变面板高度，长文本输入时画面稳定。
- 粘贴落到真正聚焦的字段，不再有"文本悄悄留在被遮挡的 Composer 里"的隐患。
- 机械验收：`crates/pony-tui/src/tui/tests/wave43_unit_tests.rs` 新增 6 例（转义还原与反斜杠保留、
  多行分行渲染、正文非粗体、占位为 GHOST + 光标恒宽、粘贴路由与回落）；既有 22 例与
  `tests/tui_suite`（510 例）全绿；`npm run rust:lint:tui` 无新增债、`npm run size:check` 无新增超限。
- 删除 `ask_custom_input_label`（唯一消费者是本文件内的两处渲染，已由 `ask_custom_input_rows`
  取代）；按常载命约第 3 条检索收据：`grep -rn "ask_custom_input_label" --include=*.rs .` 仅命中
  本文件模块文档（已同提交更新）与只读 worktree 快照。
