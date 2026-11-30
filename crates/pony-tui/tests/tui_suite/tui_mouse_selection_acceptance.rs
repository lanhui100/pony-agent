// TUI 鼠标文本选择与复制常规功能契约测试
// 严格遵循 AAA 原则与零假测试规范

use pony_tui as tui;

use tui::{
    encode_osc52_copy, extract_selected_text, is_coord_selected, MouseSelectionState, TextCoord,
    TuiState,
};

// ---------------------------------------------------------------------------
// 1. 坐标比较与规范化 normalized_range（正向拖选、反向拖选）
// ---------------------------------------------------------------------------

#[test]
fn test_mouse_selection_normalized_range_forward() {
    // Arrange: anchor 在前，head 在后（正向拖拽）
    let mut selection = MouseSelectionState::default();
    let anchor = TextCoord { line: 1, col: 5 };
    let head = TextCoord { line: 3, col: 10 };
    selection.anchor = Some(anchor);
    selection.head = Some(head);

    // Act
    let normalized = selection.normalized_range();

    // Assert
    assert_eq!(
        normalized,
        Some((anchor, head)),
        "正向拖拽规范化结果应保持 anchor 为起点，head 为终点"
    );
}

#[test]
fn test_mouse_selection_normalized_range_backward() {
    // Arrange: anchor 在后，head 在前（反向拖拽）
    let mut selection = MouseSelectionState::default();
    let anchor = TextCoord { line: 4, col: 2 };
    let head = TextCoord { line: 1, col: 8 };
    selection.anchor = Some(anchor);
    selection.head = Some(head);

    // Act
    let normalized = selection.normalized_range();

    // Assert
    assert_eq!(
        normalized,
        Some((head, anchor)),
        "反向拖拽规范化结果应将 head 调整为起点，anchor 调整为终点"
    );
}

#[test]
fn test_mouse_selection_normalized_range_same_line_backward() {
    // Arrange: 同一行反向拖拽
    let mut selection = MouseSelectionState::default();
    let anchor = TextCoord { line: 2, col: 20 };
    let head = TextCoord { line: 2, col: 5 };
    selection.anchor = Some(anchor);
    selection.head = Some(head);

    // Act
    let normalized = selection.normalized_range();

    // Assert
    assert_eq!(
        normalized,
        Some((head, anchor)),
        "同一行反向拖拽时列号小的应作为起点"
    );
}

#[test]
fn test_mouse_selection_normalized_range_empty_or_partial() {
    // Arrange
    let mut selection = MouseSelectionState::default();

    // Act & Assert 1: 两者皆为空
    assert_eq!(selection.normalized_range(), None);

    // Act & Assert 2: 仅 anchor 存在
    selection.anchor = Some(TextCoord { line: 0, col: 0 });
    assert_eq!(selection.normalized_range(), None);

    // Act & Assert 3: 仅 head 存在
    selection.anchor = None;
    selection.head = Some(TextCoord { line: 0, col: 0 });
    assert_eq!(selection.normalized_range(), None);
}

// ---------------------------------------------------------------------------
// 2. is_coord_selected 单行、跨行首尾、中间行的范围命中判定
// ---------------------------------------------------------------------------

#[test]
fn test_is_coord_selected_single_line() {
    // Arrange
    let anchor = TextCoord { line: 2, col: 5 };
    let head = TextCoord { line: 2, col: 15 };

    // Act & Assert: 正向与反向均应命中
    assert!(!is_coord_selected(TextCoord { line: 2, col: 4 }, anchor, head));
    assert!(is_coord_selected(TextCoord { line: 2, col: 5 }, anchor, head));
    assert!(is_coord_selected(TextCoord { line: 2, col: 10 }, anchor, head));
    assert!(is_coord_selected(TextCoord { line: 2, col: 15 }, anchor, head));
    assert!(!is_coord_selected(TextCoord { line: 2, col: 16 }, anchor, head));

    // 反向 anchor/head 判定结果一致
    assert!(is_coord_selected(TextCoord { line: 2, col: 10 }, head, anchor));
    assert!(!is_coord_selected(TextCoord { line: 2, col: 20 }, head, anchor));
}

#[test]
fn test_is_coord_selected_multi_line_boundary_and_intermediate() {
    // Arrange: 跨行选区从 (1, 10) 到 (3, 5)
    let anchor = TextCoord { line: 1, col: 10 };
    let head = TextCoord { line: 3, col: 5 };

    // Act & Assert:
    // 行 0: 彻底在选区外
    assert!(!is_coord_selected(TextCoord { line: 0, col: 15 }, anchor, head));

    // 行 1 (首行): col < 10 不命中，col >= 10 命中
    assert!(!is_coord_selected(TextCoord { line: 1, col: 9 }, anchor, head));
    assert!(is_coord_selected(TextCoord { line: 1, col: 10 }, anchor, head));
    assert!(is_coord_selected(TextCoord { line: 1, col: 999 }, anchor, head));

    // 行 2 (中间行): 任意列均命中
    assert!(is_coord_selected(TextCoord { line: 2, col: 0 }, anchor, head));
    assert!(is_coord_selected(TextCoord { line: 2, col: 50 }, anchor, head));

    // 行 3 (尾行): col <= 5 命中，col > 5 不命中
    assert!(is_coord_selected(TextCoord { line: 3, col: 0 }, anchor, head));
    assert!(is_coord_selected(TextCoord { line: 3, col: 5 }, anchor, head));
    assert!(!is_coord_selected(TextCoord { line: 3, col: 6 }, anchor, head));

    // 行 4: 彻底在选区外
    assert!(!is_coord_selected(TextCoord { line: 4, col: 0 }, anchor, head));
}

// ---------------------------------------------------------------------------
// 3. extract_selected_text 纯文本提取（单行部分、整行、跨行、越界安全）
// ---------------------------------------------------------------------------

#[test]
fn test_extract_selected_text_single_line_partial_and_full() {
    // Arrange
    let lines = vec![
        "Hello World".to_string(),
        "Rust TUI Mouse Selection".to_string(),
    ];

    // Act 1: 单行部分提取 "World" (col 6..=10)
    let text1 = extract_selected_text(
        &lines,
        TextCoord { line: 0, col: 6 },
        TextCoord { line: 0, col: 10 },
    );
    // Assert 1
    assert_eq!(text1, "World");

    // Act 2: 整行选取 (col 0..=10)
    let text2 = extract_selected_text(
        &lines,
        TextCoord { line: 0, col: 0 },
        TextCoord { line: 0, col: 10 },
    );
    // Assert 2
    assert_eq!(text2, "Hello World");
}

#[test]
fn test_extract_selected_text_multi_line() {
    // Arrange
    let lines = vec![
        "First line".to_string(),
        "Second line content".to_string(),
        "Third and final line".to_string(),
    ];

    // Act: 跨三行选区 (0, 6) 到 (2, 4)
    // line 0: "line"
    // line 1: "Second line content"
    // line 2: "Third"
    let text = extract_selected_text(
        &lines,
        TextCoord { line: 0, col: 6 },
        TextCoord { line: 2, col: 4 },
    );

    // Assert
    let expected = "line\nSecond line content\nThird";
    assert_eq!(text, expected);
}

#[test]
fn test_extract_selected_text_out_of_bounds_safety() {
    // Arrange
    let lines = vec!["Short".to_string()];

    // Act 1: col 远超该行字符长度 (自动饱和到行末字符)
    let text1 = extract_selected_text(
        &lines,
        TextCoord { line: 0, col: 1 },
        TextCoord { line: 0, col: 100 },
    );
    // Assert 1: "hort"
    assert_eq!(text1, "hort");

    // Act 2: line 远超 lines.len()
    let text2 = extract_selected_text(
        &lines,
        TextCoord { line: 10, col: 0 },
        TextCoord { line: 20, col: 5 },
    );
    // Assert 2: 优雅返回空串
    assert_eq!(text2, "");

    // Act 3: 空 lines
    let empty_lines: Vec<String> = vec![];
    let text3 = extract_selected_text(
        &empty_lines,
        TextCoord { line: 0, col: 0 },
        TextCoord { line: 0, col: 5 },
    );
    // Assert 3
    assert_eq!(text3, "");
}

// ---------------------------------------------------------------------------
// 4. OSC 52 编码输出格式断言（空串、普通英文字符、中文字符）
// ---------------------------------------------------------------------------

#[test]
fn test_encode_osc52_copy_format() {
    // Arrange & Act & Assert 1: 空串
    // "" base64 为 ""
    let empty_osc = encode_osc52_copy("");
    assert_eq!(empty_osc, "\x1b]52;c;\x07");

    // Arrange & Act & Assert 2: 普通英文
    // "hello" base64 为 "aGVsbG8="
    let ascii_osc = encode_osc52_copy("hello");
    assert_eq!(ascii_osc, "\x1b]52;c;aGVsbG8=\x07");

    // Arrange & Act & Assert 3: 中文字符
    // "复制测试" UTF-8 字节: [229, 164, 141, 229, 136, 182, 230, 181, 139, 232, 175, 149]
    // base64 为 "5aSN5Yi25rWL6K+V"
    let cjk_osc = encode_osc52_copy("复制测试");
    assert_eq!(cjk_osc, "\x1b]52;c;5aSN5Yi25rWL6K+V\x07");
    assert!(cjk_osc.starts_with("\x1b]52;c;"));
    assert!(cjk_osc.ends_with("\x07"));
}

// ---------------------------------------------------------------------------
// 5. TuiState 初始鼠标选择状态默认值与清理重置方法
// ---------------------------------------------------------------------------

#[test]
fn test_tuistate_initial_mouse_selection_defaults_and_clear() {
    // Arrange: 构造默认 TuiState
    let mut state = TuiState::default();

    // Assert 1: 默认开关开启，selection 处于未激活状态
    assert!(state.mouse_capture, "mouse_capture 默认应处于开启状态");
    assert!(!state.mouse_selection.active, "初始状态下选区不应处于激活状态");
    assert_eq!(state.mouse_selection.anchor, None);
    assert_eq!(state.mouse_selection.head, None);
    assert_eq!(state.mouse_selection.debounce_until, None);
    assert_eq!(state.mouse_selection.copied_range, None);

    // Act: 模拟产生选区与防抖状态
    state.mouse_selection.active = true;
    state.mouse_selection.anchor = Some(TextCoord { line: 1, col: 2 });
    state.mouse_selection.head = Some(TextCoord { line: 3, col: 4 });
    state.mouse_selection.debounce_until = Some(std::time::Instant::now());
    state.mouse_selection.copied_range = Some((
        TextCoord { line: 1, col: 2 },
        TextCoord { line: 3, col: 4 },
    ));

    // Act: 调用重置方法
    state.mouse_selection.clear();

    // Assert 2: 验证全部字段已被完全重置
    assert!(!state.mouse_selection.active);
    assert_eq!(state.mouse_selection.anchor, None);
    assert_eq!(state.mouse_selection.head, None);
    assert_eq!(state.mouse_selection.debounce_until, None);
    assert_eq!(state.mouse_selection.copied_range, None);
}


// ---------------------------------------------------------------------------
// Wave 1: 跨行软折行无损复制（LineCopyMeta）与输入框选区高亮对齐
// ---------------------------------------------------------------------------

fn render_tui_buffer(state: &mut TuiState, width: u16, height: u16) -> ratatui::buffer::Buffer {
    let backend = ratatui::backend::TestBackend::new(width, height);
    let mut terminal = ratatui::Terminal::new(backend).expect("create TestBackend");
    terminal.draw(|f| tui::ui(f, state)).expect("draw ui");
    terminal.backend().buffer().clone()
}

fn push_assistant(state: &mut TuiState, content: &str) {
    state.messages.push(tui::ChatMessage {
        role: tui::MessageRole::Assistant,
        content: content.to_string(),
        timestamp_ms: 0,
    });
}

#[test]
fn test_cross_line_soft_wrap_url_and_english_copy_is_continuous() {
    let mut state = TuiState::default();
    let long_url = "https://github.com/lanhui100/pony-agent/pull/142/files/very-long-segment-for-wrapping";
    push_assistant(&mut state, long_url);
    let _ = render_tui_buffer(&mut state, 48, 20);
    state.ensure_full_text();

    assert!(
        state.rendered_lines_text.len() >= 2,
        "48 列宽度下长 URL 应发生软折行: {:?}",
        state.rendered_lines_text
    );
    let copied = tui::extract_selection_across_with_meta(
        &state.rendered_lines_text,
        &state.rendered_lines_meta,
        &state.last_input_lines,
        &state.last_input_meta,
        TextCoord { line: 0, col: 0 },
        TextCoord {
            line: state.rendered_lines_text.len() - 1,
            col: usize::MAX,
        },
    );
    assert_eq!(copied, long_url, "跨行软折行复制必须还原连续无断层的完整 URL");
}

#[test]
fn test_cross_line_soft_wrap_cjk_paragraph_has_no_rail_gap_or_spurious_newline() {
    let mut state = TuiState::default();
    let paragraph = "这是一段用于验证终端跨行鼠标复制不会产生换行断层和多余前导空格的中文长段落测试文本";
    push_assistant(&mut state, paragraph);
    let _ = render_tui_buffer(&mut state, 44, 20);
    state.ensure_full_text();

    assert!(state.rendered_lines_text.len() >= 2, "中文长段落在窄终端应折为多行");
    let copied = tui::extract_selection_across_with_meta(
        &state.rendered_lines_text,
        &state.rendered_lines_meta,
        &state.last_input_lines,
        &state.last_input_meta,
        TextCoord { line: 0, col: 0 },
        TextCoord {
            line: state.rendered_lines_text.len() - 1,
            col: usize::MAX,
        },
    );
    assert_eq!(copied, paragraph, "中文软折行跨行复制不得混入换行符或 RAIL 空格");
}

#[test]
fn test_code_block_multiline_copy_strips_padding_and_lang_label_and_joins_soft_wraps() {
    let mut state = TuiState::default();
    let code_line_1 = r#"let endpoint = "https://api.example.com/v1/workspaces/pony-agent/sessions";"#;
    let code_line_2 = r#"println!("{endpoint}");"#;
    let md = format!("```rust\n{code_line_1}\n{code_line_2}\n```");
    push_assistant(&mut state, &md);
    let _ = render_tui_buffer(&mut state, 52, 24);
    state.ensure_full_text();

    let copied = tui::extract_selection_across_with_meta(
        &state.rendered_lines_text,
        &state.rendered_lines_meta,
        &state.last_input_lines,
        &state.last_input_meta,
        TextCoord { line: 0, col: 0 },
        TextCoord {
            line: state.rendered_lines_text.len() - 1,
            col: usize::MAX,
        },
    );
    assert_eq!(
        copied.trim(),
        format!("{code_line_1}\n{code_line_2}"),
        "代码块跨行复制应跳过上下内衬、语言标签与 CODE_BAND_PAD 缩进，并保持硬换行与软折行语义"
    );
}

#[test]
fn test_user_block_soft_wrap_copy_is_continuous_without_padding_lines() {
    let mut state = TuiState::default();
    let prompt = "请帮我评估当前终端界面的视觉层级并在跨行复制时保证字符完全连续不出现任何断层";
    state.add_user_message(prompt);
    let _ = render_tui_buffer(&mut state, 46, 20);
    state.ensure_full_text();

    let copied = tui::extract_selection_across_with_meta(
        &state.rendered_lines_text,
        &state.rendered_lines_meta,
        &state.last_input_lines,
        &state.last_input_meta,
        TextCoord { line: 0, col: 0 },
        TextCoord {
            line: state.rendered_lines_text.len() - 1,
            col: usize::MAX,
        },
    );
    assert_eq!(copied.trim(), prompt, "用户块跨行复制不得带入上下装饰空行或左轨空白");
}

#[test]
fn test_composer_selection_highlight_aligns_after_prompt_columns() {
    use ratatui::style::Modifier;

    let mut state = TuiState::default();
    state.input_buffer = "hello world".to_string();
    state.input_cursor = state.input_buffer.chars().count();
    let _ = render_tui_buffer(&mut state, 80, 20);
    let rect = state.last_input_rect.expect("输入框矩形必须已记录");

    // 选中 "world"（正文列 6..=10）
    let anchor = tui::selection_point_at(&state, rect.x + 6, rect.y).expect("命中 w");
    let head = tui::selection_point_at(&state, rect.x + 10, rect.y).expect("命中 d");
    state.mouse_selection.anchor = Some(anchor);
    state.mouse_selection.head = Some(head);
    state.mouse_selection.active = true;

    let buf = render_tui_buffer(&mut state, 80, 20);
    let is_rev = |x: u16| buf[(x, rect.y)].modifier.contains(Modifier::REVERSED);

    assert!(!is_rev(rect.x + 4), "'o' 不应被高亮（修复旧实现左漂 2 列缺陷）");
    assert!(!is_rev(rect.x + 5), "空格不应被高亮");
    assert!(is_rev(rect.x + 6), "'w' 必须高亮");
    assert!(is_rev(rect.x + 10), "'d' 必须高亮");
}

#[test]
fn test_composer_soft_wrap_vs_explicit_newline_copy() {
    let mut state = TuiState::default();
    let long_first = "abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let second = "second line";
    state.input_buffer = format!("{long_first}\n{second}");
    state.input_cursor = state.input_buffer.chars().count();
    let _ = render_tui_buffer(&mut state, 40, 20);

    assert!(
        state.last_input_lines.len() >= 3,
        "窄终端下首行应软折行，加上第二行至少 3 条视觉行: {:?}",
        state.last_input_lines
    );
    let copied = tui::extract_selection_across_with_meta(
        &state.rendered_lines_text,
        &state.rendered_lines_meta,
        &state.last_input_lines,
        &state.last_input_meta,
        TextCoord {
            line: tui::INPUT_LINE_BASE,
            col: 0,
        },
        TextCoord {
            line: tui::INPUT_LINE_BASE + state.last_input_lines.len() - 1,
            col: usize::MAX,
        },
    );
    assert_eq!(
        copied,
        format!("{long_first}\n{second}"),
        "输入框内软折行应无缝拼接，显式换行符应保留"
    );
}
