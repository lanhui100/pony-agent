//! 宽松行距（`relaxed_spacing`）接线测试。
//!
//! 终端行高不可调，插整行是唯一的「行距」手段；但**全行插行**会让同屏正文行数腰斩。
//! 故最终口径只加厚**块边界**，本测试锁住四条：
//! 1. 默认紧凑：`message_lines_for` 的基线不变（正文行紧邻）；
//! 2. 宽松口径下正文相邻行**仍然紧邻**，且连续正文的总行数与紧凑完全一致
//!    （即「行距只花在段落与标题上」，视口密度不退化）；
//! 3. 段间 2 行、ATX 标题前后各 1 行，且标题后紧跟空行时不得叠成 3 行；
//! 4. 代码块 / 连续列表项不受影响（整块内容不得被拆散）。
//!
//! 渲染入口用私有的 `message_lines_with_ctx`（同 crate 子模块可直接构造上下文），
//! 保证测的就是 `ui()` 逐帧渲染走的那份实现。

use super::*;

fn message(role: MessageRole, content: &str) -> ChatMessage {
    ChatMessage {
        role,
        content: content.to_string(),
        timestamp_ms: 0,
    }
}

fn plain(lines: &[Line<'static>]) -> Vec<String> {
    lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect()
}

fn relaxed_lines(content: &str, width: usize) -> Vec<Line<'static>> {
    message_lines_with_ctx(
        &message(MessageRole::Assistant, content),
        width,
        &MessageRenderCtx {
            prev_role: None,
            prev_trailing_blanks: 0,
            is_last: false,
            has_preceding_lines: false,
            spinner_tick: 0,
            hide_process: false,
            thinking_collapsed: false,
            relaxed_spacing: true,
        },
    )
}

/// 两个非空白行之间夹着的连续空白行数（若找不到或中间夹带任何非空白行则返回 `None`）。
fn blank_run_between(texts: &[String], first: &str, second: &str) -> Option<usize> {
    let start = texts.iter().position(|text| text.trim() == first)?;
    let end = texts.iter().skip(start + 1).position(|text| text.trim() == second)? + start + 1;
    let between = &texts[start + 1..end];
    if !between.iter().all(|text| text.trim().is_empty()) {
        return None;
    }
    Some(between.len())
}

#[test]
fn compact_baseline_keeps_body_lines_adjacent() {
    let lines = message_lines_for(&message(MessageRole::Assistant, "第一行\n第二行"), 80);
    let texts = plain(&lines);
    assert_eq!(
        blank_run_between(&texts, "第一行", "第二行"),
        Some(0),
        "默认紧凑口径下正文行必须紧邻: {texts:#?}"
    );
}

#[test]
fn relaxed_keeps_body_lines_adjacent() {
    let texts = plain(&relaxed_lines("第一行\n第二行\n第三行", 80));
    assert_eq!(
        blank_run_between(&texts, "第一行", "第二行"),
        Some(0),
        "宽松行距只在块边界生效，正文行内不得插行: {texts:#?}"
    );
    assert_eq!(
        blank_run_between(&texts, "第二行", "第三行"),
        Some(0),
        "宽松行距只在块边界生效，正文行内不得插行: {texts:#?}"
    );
}

#[test]
fn relaxed_does_not_change_dense_body_line_count() {
    // 核心不变量：连续正文（无空行、无标题）两种口径行数必须相同 ——
    // 宽松只把留白花在段落与标题上，不牺牲同屏可见行数。
    let content = "一\n二\n三\n四\n五";
    let compact = message_lines_for(&message(MessageRole::Assistant, content), 80);
    let relaxed = relaxed_lines(content, 80);
    assert_eq!(
        compact.len(),
        relaxed.len(),
        "连续正文下宽松口径不得增加行数: compact={:#?} relaxed={:#?}",
        plain(&compact),
        plain(&relaxed)
    );
}

#[test]
fn relaxed_paragraph_gap_is_two_blank_lines() {
    let compact = plain(&message_lines_for(
        &message(MessageRole::Assistant, "段一\n\n段二"),
        80,
    ));
    let relaxed = plain(&relaxed_lines("段一\n\n段二", 80));
    assert_eq!(
        blank_run_between(&compact, "段一", "段二"),
        Some(1),
        "紧凑口径段落间距 1 行: {compact:#?}"
    );
    assert_eq!(
        blank_run_between(&relaxed, "段一", "段二"),
        Some(2),
        "宽松口径段落间距加厚到 2 行: {relaxed:#?}"
    );
}

#[test]
fn relaxed_adds_breathing_around_headings() {
    // markdown 渲染会剥掉 `#` 记号，断言按渲染后的文本取值。
    let texts = plain(&relaxed_lines("正文一\n## 小节\n正文二", 80));
    assert_eq!(
        blank_run_between(&texts, "正文一", "小节"),
        Some(1),
        "标题前留 1 行呼吸: {texts:#?}"
    );
    assert_eq!(
        blank_run_between(&texts, "小节", "正文二"),
        Some(1),
        "标题后留 1 行呼吸: {texts:#?}"
    );
    // 紧凑口径不得出现标题呼吸（否则宽松开关会无声地改掉默认观感）。
    let compact = plain(&message_lines_for(
        &message(MessageRole::Assistant, "正文一\n## 小节\n正文二"),
        80,
    ));
    assert_eq!(
        blank_run_between(&compact, "正文一", "小节"),
        Some(0),
        "紧凑口径标题前不留白: {compact:#?}"
    );
    assert_eq!(
        blank_run_between(&compact, "小节", "正文二"),
        Some(0),
        "紧凑口径标题后不留白: {compact:#?}"
    );
}

#[test]
fn relaxed_heading_followed_by_blank_line_does_not_triple() {
    // 标题后已是源空行时，标题呼吸与段间加厚必须收敛到 2 行，不得叠出 3 行。
    let texts = plain(&relaxed_lines("## 小节\n\n正文", 80));
    assert_eq!(
        blank_run_between(&texts, "小节", "正文"),
        Some(2),
        "标题 + 源空行只压成段间 2 行: {texts:#?}"
    );
}

#[test]
fn relaxed_keeps_code_block_compact() {
    let content = "说明\n```rust\nfn a() {}\nfn b() {}\n```";
    // 语法高亮会把一行拆成多个 span，按整行拼接后的文本匹配行号。
    let texts = plain(&relaxed_lines(content, 80));
    let code_a = texts
        .iter()
        .position(|text| text.contains("fn a()"))
        .expect("代码行 a 必须渲染");
    let code_b = texts
        .iter()
        .position(|text| text.contains("fn b()"))
        .expect("代码行 b 必须渲染");
    assert_eq!(code_b, code_a + 1, "代码块行必须保持紧邻");
}

#[test]
fn relaxed_keeps_consecutive_list_items_compact() {
    // markdown 渲染会把 `- ` 规范化成 `· `，断言按渲染后的字形取值。
    let texts = plain(&relaxed_lines("- 甲\n- 乙\n- 丙", 80));
    assert_eq!(
        blank_run_between(&texts, "· 甲", "· 乙"),
        Some(0),
        "连续列表项之间不得插行距: {texts:#?}"
    );
    assert_eq!(
        blank_run_between(&texts, "· 乙", "· 丙"),
        Some(0),
        "连续列表项之间不得插行距: {texts:#?}"
    );
}

#[test]
fn settings_toggle_flips_relaxed_spacing() {
    let mut state = TuiState::default();
    assert!(!state.relaxed_spacing);
    let index = state
        .settings_rows()
        .iter()
        .position(|row| row.0 == "relaxed_spacing")
        .expect("/settings 必须暴露 relaxed_spacing 开关");
    state.settings_selected_index = index;
    let toggled = state.toggle_selected_setting();
    assert_eq!(toggled, Some(("relaxed_spacing", true)));
    assert!(state.relaxed_spacing);
    let toggled_back = state.toggle_selected_setting();
    assert_eq!(toggled_back, Some(("relaxed_spacing", false)));
    assert!(!state.relaxed_spacing);
}


fn rendered_state_lines(state: &mut TuiState, width: usize) -> Vec<String> {
    state.ensure_render_cache(width, 0);
    state
        .render_cache
        .cache_lines
        .iter()
        .flat_map(|block| plain(block))
        .collect()
}

#[test]
fn hide_process_inserts_blank_line_between_turn_assistant_messages() {
    let mut state = TuiState::default();
    state.set_hide_process(true);
    state.messages.push(message(MessageRole::User, "请检查项目"));
    state.messages.push(message(MessageRole::Thinking, "先看目录"));
    state
        .messages
        .push(message(MessageRole::Assistant, "第一步：检查目录结构。"));
    state
        .messages
        .push(message(MessageRole::ToolCall, "shell · ls"));
    state
        .messages
        .push(message(MessageRole::ToolResult, "ok"));
    state.messages.push(message(MessageRole::Thinking, "再看配置"));
    state
        .messages
        .push(message(MessageRole::Assistant, "第二步：核对配置文件。"));
    state
        .messages
        .push(message(MessageRole::ToolCall, "read_file · Cargo.toml"));
    state
        .messages
        .push(message(MessageRole::ToolResult, "ok"));
    state
        .messages
        .push(message(MessageRole::Assistant, "第三步：全部检查完毕。"));

    let texts = rendered_state_lines(&mut state, 80);
    assert_eq!(
        blank_run_between(&texts, "第一步：检查目录结构。", "第二步：核对配置文件。"),
        Some(1),
        "Ctrl+O 隐藏中间过程后，turn 内相邻 Agent 消息之间必须保留 1 行空白: {texts:#?}"
    );
    assert_eq!(
        blank_run_between(&texts, "第二步：核对配置文件。", "第三步：全部检查完毕。"),
        Some(1),
        "Ctrl+O 隐藏中间过程后，turn 内后续相邻 Agent 消息之间同样必须保留 1 行空白: {texts:#?}"
    );
    // User 与首条 Assistant 之间仅保留 User 块自身的下内衬 + 1 行呼吸（共 2 行空白），不得额外叠加。
    assert_eq!(
        blank_run_between(&texts, "请检查项目", "第一步：检查目录结构。"),
        Some(2),
        "隐藏首段 Thinking 后，User 与首条 Assistant 间距不得被重复叠加: {texts:#?}"
    );
}

#[test]
fn hide_process_relaxed_spacing_uses_two_blank_lines_between_turn_assistant_messages() {
    let mut state = TuiState::default();
    state.set_hide_process(true);
    state.relaxed_spacing = true;
    state
        .messages
        .push(message(MessageRole::Assistant, "第一段回复"));
    state
        .messages
        .push(message(MessageRole::ToolCall, "shell · ls"));
    state
        .messages
        .push(message(MessageRole::ToolResult, "ok"));
    state
        .messages
        .push(message(MessageRole::Assistant, "第二段回复"));

    let texts = rendered_state_lines(&mut state, 80);
    assert_eq!(
        blank_run_between(&texts, "第一段回复", "第二段回复"),
        Some(2),
        "宽松行距 + 隐藏过程下，turn 内相邻 Agent 消息之间应保留 2 行空白: {texts:#?}"
    );
}

#[test]
fn hide_process_incremental_streaming_preserves_assistant_gap() {
    let mut state = TuiState::default();
    state.set_hide_process(true);
    state
        .messages
        .push(message(MessageRole::Assistant, "首段回复"));
    state
        .messages
        .push(message(MessageRole::ToolCall, "shell · ls"));
    state
        .messages
        .push(message(MessageRole::ToolResult, "ok"));
    state.messages.push(message(MessageRole::Assistant, "次段"));

    // 首次全量构建缓存
    let initial = rendered_state_lines(&mut state, 80);
    assert_eq!(blank_run_between(&initial, "首段回复", "次段"), Some(1));

    // 流式追加到末条 Assistant：命中增量尾块重算分支（must_rebuild == false）
    state.messages.last_mut().expect("last assistant").content.push_str("继续输出");
    let updated = rendered_state_lines(&mut state, 80);
    assert_eq!(
        state.render_cache.stats.rebuilt_messages, 1,
        "流式追加必须命中增量尾块重算分支"
    );
    assert_eq!(
        blank_run_between(&updated, "首段回复", "次段继续输出"),
        Some(1),
        "增量重算末条 Assistant 时，前驱隐藏过程必须跳过，保持 1 行空白不跳动: {updated:#?}"
    );
}

#[test]
fn hide_process_dedups_trailing_blank_after_code_block_in_previous_assistant() {
    let mut state = TuiState::default();
    state.set_hide_process(true);
    state.messages.push(message(
        MessageRole::Assistant,
        "说明：
```rust
fn a() {}
```",
    ));
    state
        .messages
        .push(message(MessageRole::ToolCall, "shell · cargo check"));
    state
        .messages
        .push(message(MessageRole::ToolResult, "ok"));
    state
        .messages
        .push(message(MessageRole::Assistant, "后续结论。"));

    let compact = rendered_state_lines(&mut state, 80);
    let code_idx = compact
        .iter()
        .position(|line| line.contains("fn a()"))
        .expect("代码行必须渲染");
    let next_idx = compact
        .iter()
        .position(|line| line.trim() == "后续结论。")
        .expect("后续结论必须渲染");
    // 代码块带 1 行底部色带 padding + 1 行空白，与后续结论之间总计 2 行空白（含 1 行色带 padding），
    // 不应再叠加额外空白行。
    assert_eq!(
        next_idx - code_idx,
        3,
        "代码块结尾已含 1 行尾空行，紧凑态下不得叠成双空行: {compact:#?}"
    );

    state.relaxed_spacing = true;
    let relaxed = rendered_state_lines(&mut state, 80);
    let code_idx = relaxed
        .iter()
        .position(|line| line.contains("fn a()"))
        .expect("代码行必须渲染");
    let next_idx = relaxed
        .iter()
        .position(|line| line.trim() == "后续结论。")
        .expect("后续结论必须渲染");
    assert_eq!(
        next_idx - code_idx,
        4,
        "代码块结尾已含 1 行尾空行，宽松态下应补足到 2 行空白（不得叠成 3 行）: {relaxed:#?}"
    );
}

#[test]
fn hide_process_skips_empty_assistant_message_without_phantom_gap() {
    let mut state = TuiState::default();
    state.set_hide_process(true);
    state
        .messages
        .push(message(MessageRole::Assistant, "第一段"));
    state
        .messages
        .push(message(MessageRole::ToolCall, "shell · ls"));
    state.messages.push(message(MessageRole::Assistant, "   "));
    state
        .messages
        .push(message(MessageRole::ToolResult, "ok"));
    state
        .messages
        .push(message(MessageRole::Assistant, "第二段"));

    let texts = rendered_state_lines(&mut state, 80);
    assert_eq!(
        blank_run_between(&texts, "第一段", "第二段"),
        Some(1),
        "空内容 Assistant 不得插入多余空行或打断间距: {texts:#?}"
    );
}


fn render_ui_buffer(state: &mut TuiState, width: u16, height: u16) -> ratatui::buffer::Buffer {
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height))
        .expect("TestBackend 必须可创建");
    terminal
        .draw(|frame| ui(frame, state))
        .expect("ui() 渲染不得失败");
    terminal.backend().buffer().clone()
}

fn buffer_row_text(buf: &ratatui::buffer::Buffer, y: u16) -> String {
    (0..buf.area.width)
        .map(|x| buf[(x, y)].symbol())
        .collect::<String>()
}

fn squeeze_ws(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

fn find_buffer_row(buf: &ratatui::buffer::Buffer, needle: &str) -> Option<u16> {
    let needle = squeeze_ws(needle);
    (0..buf.area.height).find(|y| squeeze_ws(&buffer_row_text(buf, *y)).contains(&needle))
}

#[test]
fn hide_process_assistant_system_assistant_has_no_gluing() {
    let mut state = TuiState::default();
    state.set_hide_process(true);
    state
        .messages
        .push(message(MessageRole::Assistant, "第一段回复"));
    state
        .messages
        .push(message(MessageRole::ToolCall, "shell · ls"));
    state
        .messages
        .push(message(MessageRole::System, "中间系统提示"));
    state
        .messages
        .push(message(MessageRole::Assistant, "第二段回复"));

    let compact = rendered_state_lines(&mut state, 80);
    assert_eq!(
        blank_run_between(&compact, "第一段回复", "· 中间系统提示"),
        Some(1),
        "Assistant → System 之间必须保留 1 行空白: {compact:#?}"
    );
    assert_eq!(
        blank_run_between(&compact, "· 中间系统提示", "第二段回复"),
        Some(1),
        "System → Assistant 之间必须保留 1 行空白: {compact:#?}"
    );

    state.relaxed_spacing = true;
    let relaxed = rendered_state_lines(&mut state, 80);
    assert_eq!(
        blank_run_between(&relaxed, "第一段回复", "· 中间系统提示"),
        Some(1),
        "宽松态下 Assistant → System 保留 1 行空白: {relaxed:#?}"
    );
    assert_eq!(
        blank_run_between(&relaxed, "· 中间系统提示", "第二段回复"),
        Some(2),
        "宽松态下 System → Assistant 保留 2 行空白: {relaxed:#?}"
    );
}

#[test]
fn hide_process_leading_newline_after_code_block_does_not_stack_three_blanks() {
    let mut state = TuiState::default();
    state.set_hide_process(true);
    state.relaxed_spacing = true;
    state.messages.push(message(
        MessageRole::Assistant,
        "说明：
```rust
fn a() {}
```",
    ));
    state
        .messages
        .push(message(MessageRole::ToolCall, "shell · cargo check"));
    state
        .messages
        .push(message(MessageRole::ToolResult, "ok"));
    state
        .messages
        .push(message(MessageRole::Assistant, "

后续结论。"));

    state.ensure_render_cache(80, 0);
    let all_lines: Vec<Line<'static>> = state
        .render_cache
        .cache_lines
        .iter()
        .flatten()
        .cloned()
        .collect();
    let texts = plain(&all_lines);
    let code_idx = texts
        .iter()
        .position(|line| line.contains("fn a()"))
        .expect("代码行必须渲染");
    let next_idx = texts
        .iter()
        .position(|line| line.trim() == "后续结论。")
        .expect("后续结论必须渲染");
    // 代码行后：1 行代码块底色 padding + 2 行 CANVAS 空白（总行差 4），绝不得因前导空行叠成 3 行 CANVAS（行差 5）。
    assert_eq!(
        next_idx - code_idx,
        4,
        "宽松态下代码块后紧跟前导换行的 Assistant 不得叠出 3 行空白: {texts:#?}"
    );
    assert!(
        all_lines[code_idx + 1]
            .spans
            .iter()
            .any(|s| s.style.bg.is_some()),
        "紧邻代码行的必须是带背景色的代码块底色内衬行"
    );
    assert!(
        all_lines[code_idx + 2]
            .spans
            .iter()
            .all(|s| s.style.bg.is_none() && s.content.trim().is_empty()),
        "代码块内衬下方第 1 行必须是画布空白行"
    );
    assert!(
        all_lines[code_idx + 3]
            .spans
            .iter()
            .all(|s| s.style.bg.is_none() && s.content.trim().is_empty()),
        "代码块内衬下方第 2 行必须是画布空白行"
    );
}

#[test]
fn hide_process_markdown_block_starts_and_trailing_blanks_dedup() {
    // 覆盖：前块末尾带空行 / 表格结尾；后块以标题 / 列表 / 代码块 / 表格开头。
    let cases = [
        ("第一段

", "## 小节
正文", "第一段", "小节", 1, 2),
        ("第一段", "- 列表甲
- 列表乙", "第一段", "· 列表甲", 1, 2),
        ("第一段
  
", "第二段", "第一段", "第二段", 1, 2),
    ];
    for (first_body, second_body, first_sentinel, second_sentinel, compact_gap, relaxed_gap) in
        cases
    {
        let mut state = TuiState::default();
        state.set_hide_process(true);
        state
            .messages
            .push(message(MessageRole::Assistant, first_body));
        state
            .messages
            .push(message(MessageRole::ToolCall, "shell · ls"));
        state
            .messages
            .push(message(MessageRole::Assistant, second_body));

        let compact = rendered_state_lines(&mut state, 80);
        assert_eq!(
            blank_run_between(&compact, first_sentinel, second_sentinel),
            Some(compact_gap),
            "紧凑态边界用例 ({first_body:?} -> {second_body:?}) 间距异常: {compact:#?}"
        );

        state.relaxed_spacing = true;
        let relaxed = rendered_state_lines(&mut state, 80);
        assert_eq!(
            blank_run_between(&relaxed, first_sentinel, second_sentinel),
            Some(relaxed_gap),
            "宽松态边界用例 ({first_body:?} -> {second_body:?}) 间距异常: {relaxed:#?}"
        );
    }

    // 表格结尾 -> 后续 Assistant：表格尾部自带 1 行空白，紧凑态不得叠成 2 行。
    let mut table_state = TuiState::default();
    table_state.set_hide_process(true);
    table_state.messages.push(message(
        MessageRole::Assistant,
        "| 列A | 列B |
| --- | --- |
| 值1 | 值2 |",
    ));
    table_state
        .messages
        .push(message(MessageRole::ToolResult, "ok"));
    table_state
        .messages
        .push(message(MessageRole::Assistant, "表后总结"));
    let table_compact = rendered_state_lines(&mut table_state, 80);
    let table_end = table_compact
        .iter()
        .rposition(|line| line.contains('└') || line.contains("值1"))
        .expect("表格必须渲染");
    let summary_idx = table_compact
        .iter()
        .position(|line| line.trim() == "表后总结")
        .expect("表后总结必须渲染");
    assert_eq!(
        summary_idx - table_end,
        2,
        "表格结尾已含 1 行空白，紧凑态与后续 Assistant 之间应恰好 1 行空白: {table_compact:#?}"
    );
}

#[test]
fn hide_process_ctrl_o_toggle_e2e_renders_assistant_gaps_and_preserves_user_bg() {
    let mut state = TuiState {
        auto_scroll: false,
        scroll_offset: 0,
        ..Default::default()
    };
    state.messages.push(message(MessageRole::User, "USERQ"));
    state
        .messages
        .push(message(MessageRole::Thinking, "THINK_STEP"));
    state
        .messages
        .push(message(MessageRole::Assistant, "AGENT_ONE"));
    state
        .messages
        .push(message(MessageRole::ToolCall, "shell · git status"));
    state
        .messages
        .push(message(MessageRole::ToolResult, "ok"));
    state
        .messages
        .push(message(MessageRole::Assistant, "AGENT_TWO"));

    // 1. 默认 hide_process = false：过程可见。
    let visible_buf = render_ui_buffer(&mut state, 100, 30);
    assert!(
        find_buffer_row(&visible_buf, "gitstatus").is_some(),
        "hide_process = false 时工具行必须可见"
    );

    // 2. 模拟 Ctrl+O 切换至 hide_process = true：过程隐藏，Agent 消息之间保留 1 行 CANVAS 空白。
    assert!(state.toggle_hide_process());
    let hidden_buf = render_ui_buffer(&mut state, 100, 30);
    assert!(
        find_buffer_row(&hidden_buf, "gitstatus").is_none(),
        "hide_process = true 时工具行必须隐藏"
    );
    assert!(
        find_buffer_row(&hidden_buf, "THINK_STEP").is_none(),
        "hide_process = true 时思考行必须隐藏"
    );

    let user_row = find_buffer_row(&hidden_buf, "USERQ").expect("USERQ 必须可见");
    let a1_row = find_buffer_row(&hidden_buf, "AGENT_ONE").expect("AGENT_ONE 必须可见");
    let a2_row = find_buffer_row(&hidden_buf, "AGENT_TWO").expect("AGENT_TWO 必须可见");
    let probe_x = hidden_buf.area.width / 2;

    // User → AGENT_ONE：1 行 SURFACE 下内衬 + 1 行 CANVAS 呼吸（行差 3）。
    assert_eq!(a1_row - user_row, 3, "User 与首条 Agent 行差必须为 3");
    assert_eq!(
        hidden_buf[(probe_x, user_row + 1)].bg,
        theme::SURFACE,
        "紧邻用户正文的必须是 SURFACE 下内衬"
    );
    assert_eq!(
        hidden_buf[(probe_x, user_row + 2)].bg,
        theme::CANVAS,
        "紧邻 AGENT_ONE 的必须是 CANVAS 空白行"
    );

    // AGENT_ONE → AGENT_TWO：恰好 1 行全空白 CANVAS 间距（行差 2）。
    assert_eq!(
        a2_row - a1_row,
        2,
        "Ctrl+O 隐藏过程后，AGENT_ONE 与 AGENT_TWO 之间必须恰好 1 行空白（行差 2）"
    );
    assert!(
        buffer_row_text(&hidden_buf, a1_row + 1).trim().is_empty(),
        "AGENT_ONE 与 AGENT_TWO 之间的间距行必须全空白"
    );
    assert_eq!(
        hidden_buf[(probe_x, a1_row + 1)].bg,
        theme::CANVAS,
        "AGENT_ONE 与 AGENT_TWO 之间的间距行底色必须为 CANVAS"
    );

    // 3. 再次 Ctrl+O 切回 hide_process = false：过程恢复可见。
    assert!(!state.toggle_hide_process());
    let restored_buf = render_ui_buffer(&mut state, 100, 30);
    assert!(
        find_buffer_row(&restored_buf, "gitstatus").is_some(),
        "切回 hide_process = false 后工具行必须恢复可见"
    );
}

#[test]
fn hide_process_e2e_running_status_keeps_blank_gap_when_tail_process_hidden() {
    let mut state = TuiState::default();
    state.set_hide_process(true);
    state.is_streaming = true;
    state.transition_runtime_mode(RuntimeMode::ExecutingTool("shell".to_string()));
    state.messages.push(message(MessageRole::User, "USERQ"));
    state
        .messages
        .push(message(MessageRole::Assistant, "正在分析配置"));
    // 末条消息为被隐藏的 ToolCall：cache_lines.last() 为空 Vec。
    state
        .messages
        .push(message(MessageRole::ToolCall, "shell · ls"));

    let buf = render_ui_buffer(&mut state, 100, 30);
    let agent_row = find_buffer_row(&buf, "正在分析配置").expect("Agent 正文必须可见");
    let status_row = find_buffer_row(&buf, "执行")
        .or_else(|| find_buffer_row(&buf, "shell"))
        .expect("流式运行态状态行必须可见");

    assert_eq!(
        status_row - agent_row,
        2,
        "隐藏末条 ToolCall 时，流式状态行与上一条可见 Agent 正文之间必须保留 1 行空白（行差 2）"
    );
    assert!(
        buffer_row_text(&buf, agent_row + 1).trim().is_empty(),
        "Agent 正文与流式状态行之间的间距行必须全空白"
    );
}
