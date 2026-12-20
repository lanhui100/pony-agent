//! L2-T 红相契约（对照 `.dev-team/contract-matrix-studio-composer-input.md` C1–C5）。
//!
//! 缺陷根因：`render_studio_composer` 把 `layout_input` 返回的**字符索引区间**
//! 当作**字节索引**去切 `&str`，并把字节偏移 `cursor_byte` 与字符区间混算；
//! 非 ASCII 时切点落到 UTF-8 字符中间 ⇒ `display.get(..)` 返回 `None` ⇒
//! 输入行退化为空行/丢字，光标列归零或错位。
//!
//! ## 契约映射
//! - **C1** `c1_pure_cjk_input_is_visible`：纯 CJK 输入完整可见且不 panic。
//! - **C2** `c2a_mixed_ascii_cjk_input_is_visible` / `c2b_soft_wrap_keeps_all_characters`：
//!   混合文本可见；软折行后按行拼接正文逐字符等于原始输入（不丢字）。
//! - **C3** `c3a_cursor_column_counts_cjk_width` /
//!   `c3b_cursor_at_end_counts_cjk_width` / `c3c_cursor_on_wrapped_second_line`：
//!   光标列按显示宽度（CJK=2、ASCII=1），软折行时行号与续行偏移正确。
//! - **C4** `c4_empty_input_placeholder_regression`：空输入 placeholder 与光标回归守卫。
//! - **C5** 命令级门禁（不在本文件内建用例）：红相目标 `cargo-lane test -p pony-tui
//!   --test studio_composer_input_contract`，绿相另需 `cargo-lane test -p pony-tui` 全绿。
//!
//! ## 环境尺寸说明（与契约示例的偏差及原因）
//! 契约 §3 示例写的 80×24 / 宽 20 无法命中 Studio 双栏分支：
//! `render::ui` 在 `area.width < 24` 时统一降级为「终端窗口过小」（`render/mod.rs:65`），
//! `StudioState::is_active_for_size` 又要求宽度 ≥ `STUDIO_MIN_WIDTH`(100) 且高度 ≥ 12
//! （`studio/state.rs:148`），否则回退为消息流渲染。本文件真实命中 `render_studio_composer`
//! 的入口条件是 **120×32**（Studio 激活）；C2(b) 的窄宽软折行改为「120×32 + 长 CJK 文本
//! 超出左栏输入区 `inner_w = 62`」触发，不依赖窄终端降级路径。
//!
//! 几何口径（120×32，`TuiState::default()` + Studio + Normal）：
//! - content.x = 3；content.width = 114，usable_w = 111；左栏 6:4 占比宽 = (111 * 60) / 100 = 66；输入框 `area.x = 3`、`inner_w = 62`。
//! - 前缀「 › 」占 3 列，输入正文起点 `body_x = 6`（由 buffer 中 `›` 单元格列 + 2 实测）。
//! - 单行输入：`composer_y = 28`，正文首行（含前缀）y = 29；
//!   4 行输入：`composer_y = 25`，可见正文行 y = 26..=29。

use pony_tui::tui::{studio::ViewMode, str_width, ui, InteractionMode, TuiState};
use ratatui::backend::TestBackend;
use ratatui::Terminal;

const WIDTH: u16 = 120;
const HEIGHT: u16 = 32;

struct StudioRender {
    rows: Vec<String>,
    screen: String,
    cursor: (u16, u16),
    /// 输入框首行（含前缀 ` › `）所在 buffer 行号。
    prompt_row: u16,
    /// 输入正文起始 buffer 列（前缀之后第一列）。
    body_x: u16,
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

    let (prompt_row, prompt_x) = (0..HEIGHT)
        .flat_map(|y| (0..WIDTH).map(move |x| (y, x)))
        .find(|&(y, x)| buf[(x, y)].symbol() == "›")
        .expect("未找到 Studio 输入框前缀 ›（渲染分支可能未进入 Studio）");
    let screen = rows.join("\n");

    StudioRender {
        rows,
        screen,
        cursor: (cursor_pos.x, cursor_pos.y),
        prompt_row,
        // 前缀「 › 」三列：`›` 之后还有 1 列空格，所以正文起点 = `›` 列 + 2。
        body_x: prompt_x.saturating_add(2),
    }
}

/// 按契约口径重建第 `offset` 个可视正文行：去掉正文起点前的 3 列提示前缀后 `trim_end()`。
///
/// 正文起点之前全为单宽字符（空格 / `›`），因此按字符跳过 `body_x` 个即等价跳过列数。
/// 左栏右缘紧邻双栏分隔线 `│`，重建正文时须在分隔线处截断（分隔线不属于中栏正文）。
fn body_line(output: &StudioRender, offset: usize) -> String {
    let y = usize::from(output.prompt_row).saturating_add(offset);
    let row = output
        .rows
        .get(y)
        .unwrap_or_else(|| panic!("可视输入行越界：y={y}，屏幕：\n{}", output.screen));
    let after_prefix: String = row.chars().skip(usize::from(output.body_x)).collect();
    let before_divider = after_prefix
        .split_once('│')
        .map_or(after_prefix.as_str(), |(left, _)| left);
    before_divider.trim_end().to_string()
}

fn assert_studio_branch_active(output: &StudioRender) {
    assert!(
        output.screen.contains("主理") && output.screen.contains("Ctrl+L 消息流"),
        "夹具必须落在 Studio 双栏分支（否则本文件断言无意义）：\n{}",
        output.screen
    );
}

/// 断言光标落在指定可视行，且相对正文起点的显示列偏移正确。
fn assert_cursor_at(
    output: &StudioRender,
    expected_line_offset: usize,
    expected_col_offset: u16,
    context: &str,
) {
    let expected_y = output.prompt_row + u16::try_from(expected_line_offset).unwrap_or(0);
    assert_eq!(
        output.cursor.1, expected_y,
        "{context}：光标视觉行错误（应为首行 + {expected_line_offset}）\n{}",
        output.screen
    );
    let actual_offset = output.cursor.0.saturating_sub(output.body_x);
    assert_eq!(
        actual_offset, expected_col_offset,
        "{context}：光标列相对正文起点偏移错误（实际 x={}，正文起点={}，期望偏移 {expected_col_offset}）\n{}",
        output.cursor.0, output.body_x, output.screen
    );
}

// ── C1 ────────────────────────────────────────────────────────────────────────

#[test]
fn c1_pure_cjk_input_is_visible() {
    // Arrange
    let mut state = studio_state("你好世界");
    assert_eq!(state.input_cursor, 4, "夹具：光标须在 4 字符输入末尾");

    // Act
    let output = render_studio(&mut state);

    // Assert
    assert_studio_branch_active(&output);
    let line0 = body_line(&output, 0);
    assert!(
        line0.contains("你好世界") && line0 == "你好世界",
        "C1：纯 CJK 输入必须完整显示（不得因字符/字节索引混用变空行），实际正文行={line0:?}\n{}",
        output.screen
    );
    assert_cursor_at(&output, 0, 8, "C1 末尾光标列（你好世界=8 列）");
}

// ── C2 ────────────────────────────────────────────────────────────────────────

#[test]
fn c2a_mixed_ascii_cjk_input_is_visible() {
    // Arrange
    let mut state = studio_state("hi 你好 abc");
    assert_eq!(state.input_cursor, 9, "夹具：光标须在 9 字符输入末尾");

    // Act
    let output = render_studio(&mut state);

    // Assert
    assert_studio_branch_active(&output);
    let line0 = body_line(&output, 0);
    assert_eq!(
        line0, "hi 你好 abc",
        "C2(a)：ASCII+CJK 混排必须单行完整可见，不得截断/空行\n{}",
        output.screen
    );
    // 显示宽 = "hi "(3) + 你好(4) + " abc"(4) = 11。
    assert_cursor_at(&output, 0, 11, "C2(a) 末尾光标列（显示宽 11）");
}

#[test]
fn c2b_soft_wrap_keeps_all_characters() {
    // Arrange: 100 个 CJK 字符 = 200 列；inner_w = 62 ⇒ 每行 31 字，共 4 个可视行（31+31+31+7，上限 4）。
    let text = "你好世界".repeat(25);
    let mut state = studio_state(&text);

    // Act
    let output = render_studio(&mut state);

    // Assert
    assert_studio_branch_active(&output);
    let lines: Vec<String> = (0..4).map(|offset| body_line(&output, offset)).collect();
    assert!(
        lines.iter().all(|line| !line.is_empty()),
        "C2(b)：软折行的每个可视行都应有正文，不得出现空行，实际={lines:?}\n{}",
        output.screen
    );
    assert!(
        lines.iter().all(|line| str_width(line) <= 62),
        "C2(b)：可视正文行宽不得超过输入区 inner_w=62，实际={:?}",
        lines.iter().map(|l| str_width(l)).collect::<Vec<_>>()
    );
    let rebuilt = lines.concat();
    assert_eq!(
        rebuilt, text,
        "C2(b)：按行序拼接各可视行正文必须逐字符等于原始输入（不得丢字/乱序），实际 {rebuilt:?}\n{}",
        output.screen
    );
    // 末行剩余 7 字 = 14 列；光标在末尾应落在第 4 个可视行（offset 3）、列偏移 14。
    assert_cursor_at(&output, 3, 14, "C2(b) 软折行末尾光标");
}

// ── C3 ────────────────────────────────────────────────────────────────────────

#[test]
fn c3a_cursor_column_counts_cjk_width() {
    // Arrange: "a你b"，光标停在 'a' + '你' 之后（char 下标 2）。
    let mut state = studio_state("a你b");
    state.move_cursor_left();
    assert_eq!(state.input_cursor, 2, "夹具：光标须停在 a你|b");

    // Act
    let output = render_studio(&mut state);

    // Assert
    assert_studio_branch_active(&output);
    assert_eq!(
        body_line(&output, 0),
        "a你b",
        "C3(a)：正文必须完整可见\n{}",
        output.screen
    );
    // 前置 "a你" 显示宽 = 1 + 2 = 3。
    assert_cursor_at(&output, 0, 3, "C3(a) 光标在 a你|b");
}

#[test]
fn c3b_cursor_at_end_counts_cjk_width() {
    // Arrange
    let mut state = studio_state("你好");
    assert_eq!(state.input_cursor, 2, "夹具：光标在 2 字符末尾");

    // Act
    let output = render_studio(&mut state);

    // Assert
    assert_studio_branch_active(&output);
    assert_eq!(
        body_line(&output, 0),
        "你好",
        "C3(b)：正文必须完整可见\n{}",
        output.screen
    );
    // 末尾光标列偏移 = "你好" 显示宽 = 4。
    assert_cursor_at(&output, 0, 4, "C3(b) 光标在 你好|");
}

#[test]
fn c3c_cursor_on_wrapped_second_line() {
    // Arrange: 31 个 CJK 占满首行 62 列，续行为 "ab你好"（6 列）；
    // 光标停在续行 "ab" 之后（char 下标 33）。
    let text = format!("{}ab你好", "你".repeat(31));
    let mut state = studio_state(&text);
    state.move_cursor_left();
    state.move_cursor_left();
    assert_eq!(state.input_cursor, 33, "夹具：光标须停在续行 ab|你好");

    // Act
    let output = render_studio(&mut state);

    // Assert
    assert_studio_branch_active(&output);
    let line0 = body_line(&output, 0);
    let line1 = body_line(&output, 1);
    assert_eq!(
        line0,
        "你".repeat(31),
        "C3(c)：首行应为 31 个 CJK 字符\n{}",
        output.screen
    );
    assert_eq!(
        line1, "ab你好",
        "C3(c)：续行应完整可见\n{}",
        output.screen
    );
    // 续行前置 "ab" 显示宽 = 2；视觉行 = 首行 + 1。
    assert_cursor_at(&output, 1, 2, "C3(c) 续行光标在 ab|你好");
}

// ── C4 ────────────────────────────────────────────────────────────────────────

#[test]
fn c4_empty_input_placeholder_regression() {
    // Arrange
    let mut state = studio_state("");
    assert_eq!(state.input_cursor, 0, "夹具：空输入光标为 0");

    // Act
    let output = render_studio(&mut state);

    // Assert
    assert_studio_branch_active(&output);
    let line0 = body_line(&output, 0);
    assert!(
        line0.contains("发给主理，或 @搭档 插队"),
        "C4：空输入 placeholder 回归不得被破坏，实际正文行={line0:?}\n{}",
        output.screen
    );
    // 契约 C4：光标 = 输入区首行前缀后首列 (area.x + 3, area.y + 1) = 正文起点 / 首行。
    assert_eq!(
        output.cursor,
        (output.body_x, output.prompt_row),
        "C4：空输入光标必须停在输入区首列 (body_x, prompt_row)\n{}",
        output.screen
    );
}
