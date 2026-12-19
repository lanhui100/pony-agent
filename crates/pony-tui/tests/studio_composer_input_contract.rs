//! L2-T 红相契约：Studio 工坊模式输入框（composer）中文渲染与光标位置。
//!
//! 缺陷背景：`render_studio_composer` 把 `layout_input` 返回的**字符索引区间**
//! 当作**字节索引**用于 `display.get(...)`，CJK 输入落在非字符边界时返回 `None`
//! → 输入行退化为空行（显示为空白），光标列也按错误字节切片计算。
//!
//! 验收口径（黑盒，仅走公开入口 `pony_tui::tui::ui` + ratatui `TestBackend`）：
//! 1. Studio 模式（120×32）下 `set_input("你好")` 必须渲染出「你好」。
//! 2. 混合 ASCII+CJK（`abc你好world`）可见且不 panic。
//! 3. 光标列必须按字符显示宽度（CJK 占 2 列）落位。
//! 4. 空输入 placeholder 回归不破。
//! 5. CJK 长文本软折行不 panic 且内容可见。
//!
//! 几何常量（120×32 终端、默认 Studio 布局，供断言引用）：
//! - content.x = 3，content.width = 114
//! - 左栏宽 = (114 * 46) / 100 = 52，输入框 `area.x = 3`
//! - 单行/多行输入框底部贴齐 footer 上方：`composer_y = 28`（1 行正文）
//!   或 `25`（4 行正文）；输入正文从 `x = area.x + 3 = 6` 起排（前缀「 › 」）。
//! - 1 行正文时硬件光标行 = 29；4 行折行且光标在末行时同样为 29。

use pony_tui::tui::{studio::ViewMode, str_width, ui, InteractionMode, TuiState};
use ratatui::backend::TestBackend;
use ratatui::Terminal;

const WIDTH: u16 = 120;
const HEIGHT: u16 = 32;
/// 输入正文起始列：content.x(3) + composer 前缀「 › 」(3)。
const TEXT_X: u16 = 6;

struct StudioRender {
    rows: Vec<String>,
    screen: String,
    cursor: (u16, u16),
}

fn studio_state(input: &str) -> TuiState {
    let mut state = TuiState::default();
    state.studio.mode = ViewMode::Studio;
    state.mode = InteractionMode::Normal;
    state.set_input(input);
    state
}

fn render_studio(state: &mut TuiState) -> StudioRender {
    let mut terminal = Terminal::new(TestBackend::new(WIDTH, HEIGHT)).expect("test terminal");
    terminal
        .draw(|f| ui(f, state))
        .expect("draw studio ui");
    let cursor_pos = terminal.get_cursor_position().expect("read cursor position");
    let buf = terminal.backend().buffer();
    let mut rows = Vec::with_capacity(usize::from(HEIGHT));
    for y in 0..HEIGHT {
        let mut row = String::new();
        let mut x = 0u16;
        while x < WIDTH {
            let symbol = buf[(x, y)].symbol();
            row.push_str(symbol);
            let advance = u16::try_from(str_width(symbol).max(1)).unwrap_or(1);
            x = x.saturating_add(advance);
        }
        rows.push(row);
    }
    let screen = rows.join("\n");
    StudioRender {
        rows,
        screen,
        cursor: (cursor_pos.x, cursor_pos.y),
    }
}

fn assert_studio_branch_active(output: &StudioRender) {
    assert!(
        output.screen.contains("主理") && output.screen.contains("Ctrl+L 消息流"),
        "夹具必须落在 Studio 双栏分支（否则本文件断言无意义）：\n{}",
        output.screen
    );
}

#[test]
fn studio_mode_renders_cjk_input_text() {
    // Arrange
    let mut state = studio_state("你好");

    // Act
    let output = render_studio(&mut state);

    // Assert
    assert_studio_branch_active(&output);
    assert!(
        output.screen.contains("你好"),
        "Studio 输入框必须显示 CJK 输入「你好」（字符索引不得当字节索引用）：\n{}",
        output.screen
    );
    assert_eq!(
        output.cursor,
        (TEXT_X + 4, 29),
        "光标应停在「你好」之后（2 字符 × 2 列 = 4 列）:\n{}",
        output.screen
    );
}

#[test]
fn studio_mode_renders_mixed_ascii_and_cjk_input() {
    // Arrange
    let mut state = studio_state("abc你好world");

    // Act
    let output = render_studio(&mut state);

    // Assert
    assert_studio_branch_active(&output);
    assert!(
        output.screen.contains("abc你好world"),
        "混合 ASCII+CJK 输入必须完整可见且不 panic：\n{}",
        output.screen
    );
    assert_eq!(
        output.cursor,
        (TEXT_X + 12, 29),
        "混合文本显示宽度 = 3 + 4 + 5 = 12 列，光标必须落在末尾：\n{}",
        output.screen
    );
}

#[test]
fn studio_mode_cursor_column_respects_cjk_char_width() {
    // Arrange: 4 个 CJK 字符，光标左移两次停在「你好|世界」。
    let mut state = studio_state("你好世界");
    state.move_cursor_left();
    state.move_cursor_left();
    assert_eq!(state.input_cursor, 2, "夹具必须把光标停在「你好|世界」");

    // Act
    let output = render_studio(&mut state);

    // Assert
    assert!(
        output.screen.contains("你好世界"),
        "输入文本必须完整可见：\n{}",
        output.screen
    );
    assert_eq!(
        output.cursor,
        (TEXT_X + 4, 29),
        "光标按显示列（「你好」= 4 列）落位，不得按字符数或字节数错算：\n{}",
        output.screen
    );
}

#[test]
fn studio_mode_empty_input_shows_placeholder_and_prompt_cursor() {
    // Arrange
    let mut state = studio_state("");

    // Act
    let output = render_studio(&mut state);

    // Assert
    assert_studio_branch_active(&output);
    assert!(
        output.screen.contains("发给主理，或 @搭档 插队…"),
        "空输入回退 placeholder 不得被破坏：\n{}",
        output.screen
    );
    assert_eq!(
        output.cursor,
        (TEXT_X, 29),
        "空输入时光标停在输入起点：\n{}",
        output.screen
    );
}

#[test]
fn studio_mode_soft_wraps_long_cjk_input_without_panic() {
    // Arrange: 80 个 CJK 字符 = 160 列；输入区宽 48 列 → 每行 24 字 → 共 4 行（可视上限 4 行）。
    let text = "你好世界".repeat(20);
    let mut state = studio_state(&text);

    // Act
    let output = render_studio(&mut state);

    // Assert
    let content_rows: Vec<&str> = output
        .rows
        .iter()
        .filter(|row| row.contains("你好世界"))
        .map(String::as_str)
        .collect();
    assert_eq!(
        content_rows.len(),
        4,
        "CJK 长文本应按 48 列软折为 4 行且全部可见，实际 {} 行：{content_rows:?}\n{}",
        content_rows.len(),
        output.screen
    );
    assert!(
        content_rows
            .iter()
            .all(|row| row.contains("你好世界你好世界")),
        "每个可见折行都应保留完整 CJK 内容：{content_rows:?}\n{}",
        output.screen
    );
    // 末行剩余 8 字（16 列），光标停在末尾：x = 6 + 16 = 22，行 = 第 4 个可视行（y = 29）。
    assert_eq!(
        output.cursor,
        (TEXT_X + 16, 29),
        "软折行末行光标列必须按最后一行文本宽度计算：\n{}",
        output.screen
    );
}
