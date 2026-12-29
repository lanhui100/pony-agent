//! 输入框多行导航单测：↑/↓ 跨行移动 + 首尾行边界 + 8 行显示上限。
//!
//! 覆盖：
//! - 键位判据 [`composer_vertical_navigation`]：只认裸 ↑/↓（返回方向），带 Shift/Alt/Ctrl 一律 `None`；
//! - 高度上限 [`composer_input_height`] / [`MAX_COMPOSER_ROWS`]：正文 1~n 行夹在 `[2, 8]`；
//! - 光标目标 [`vertical_cursor_target`]：同列跨行（含软折行 / CJK 宽字符），
//!   首行 ↑ ⇒ 文字头部、尾行 ↓ ⇒ 文字末尾，中间行更短时落到行尾且不横向漂移；
//! - 状态接线 [`TuiState::move_cursor_vertical`]：按上一帧文本区宽度算列，编辑动作清空期望列。

use super::*;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent::new(code, modifiers)
}

fn up() -> ComposerVerticalDirection {
    ComposerVerticalDirection::Up
}

fn down() -> ComposerVerticalDirection {
    ComposerVerticalDirection::Down
}

#[test]
fn vertical_navigation_only_bare_up_and_down() {
    assert_eq!(
        composer_vertical_navigation(&key(KeyCode::Up, KeyModifiers::NONE)),
        Some(up()),
        "裸 ↑ 必须走输入框内跨行移动"
    );
    assert_eq!(
        composer_vertical_navigation(&key(KeyCode::Down, KeyModifiers::NONE)),
        Some(down()),
        "裸 ↓ 必须走输入框内跨行移动"
    );
    for code in [KeyCode::Up, KeyCode::Down] {
        for modifiers in [
            KeyModifiers::SHIFT,
            KeyModifiers::ALT,
            KeyModifiers::CONTROL,
        ] {
            assert_eq!(
                composer_vertical_navigation(&key(code, modifiers)),
                None,
                "{modifiers:?} + {code:?} 不得抢走既有语义"
            );
        }
    }
    for code in [
        KeyCode::Left,
        KeyCode::Right,
        KeyCode::PageUp,
        KeyCode::PageDown,
        KeyCode::Char('k'),
    ] {
        assert_eq!(
            composer_vertical_navigation(&key(code, KeyModifiers::NONE)),
            None,
            "{code:?} 不是垂直导航键"
        );
    }
}

#[test]
fn composer_height_caps_at_eight_rows() {
    assert_eq!(MAX_COMPOSER_ROWS, 8, "输入框最多显示 8 行");
    assert_eq!(composer_input_height(0), 2, "空输入 = 1 行正文 + 1 行呼吸");
    assert_eq!(composer_input_height(1), 2, "单行 + 呼吸");
    assert_eq!(composer_input_height(6), 7, "上限内逐行长高");
    assert_eq!(composer_input_height(7), 8, "第 7 行正文刚好撑满 8 行");
    assert_eq!(composer_input_height(8), 8, "第 8 行正文进入窗口滚动");
    assert_eq!(
        composer_input_height(10_000),
        8,
        "长正文不得突破 8 行上限"
    );
}

#[test]
fn first_line_up_goes_to_text_head_last_line_down_to_text_end() {
    // 单行：↑ ⇒ 文字头部，↓ ⇒ 文字末尾。
    let text = "hello";
    assert_eq!(
        vertical_cursor_target(text, 3, 80, up(), None),
        (0, Some(3)),
        "首行 ↑ 必须落到文字头部"
    );
    assert_eq!(
        vertical_cursor_target(text, 3, 80, down(), None),
        (5, Some(3)),
        "尾行 ↓ 必须落到文字末尾"
    );

    // 显式换行：第二行 ↑ 回到首行同列；尾行 ↓ 到全文末尾。
    let text = "ab\ncdef";
    assert_eq!(vertical_cursor_target(text, 4, 80, up(), None), (1, Some(1)));
    assert_eq!(
        vertical_cursor_target(text, 4, 80, down(), None),
        (7, Some(1))
    );
    assert_eq!(
        vertical_cursor_target(text, 1, 80, up(), None),
        (0, Some(1)),
        "首行 ↑ 不受列影响：一律到文字头部"
    );
}

#[test]
fn middle_lines_keep_display_column_without_drift() {
    let text = "abcd\nab\nabcdef";
    // 从尾行行尾（列 6）上移到「ab」行：该行更短 ⇒ 落到行尾（换行符位置），但期望列保留 6。
    let (cursor, desired) = vertical_cursor_target(text, 14, 80, up(), None);
    assert_eq!((cursor, desired), (7, Some(6)), "短行落到行尾");

    let (cursor, desired) = vertical_cursor_target(text, cursor, 80, up(), desired);
    assert_eq!((cursor, desired), (4, Some(6)), "继续上移仍按原期望列");

    // 再下移两行：期望列 6 回到长行 ⇒ 光标回到全文末尾。
    let (cursor, desired) = vertical_cursor_target(text, cursor, 80, down(), desired);
    assert_eq!((cursor, desired), (7, Some(6)));
    let (cursor, desired) = vertical_cursor_target(text, cursor, 80, down(), desired);
    assert_eq!((cursor, desired), (14, Some(6)), "回到最右列");
}

#[test]
fn soft_wrap_and_cjk_width_are_respected() {
    // 软折行：宽 3 时 "abcdef" 折成 2 行。
    assert_eq!(
        vertical_cursor_target("abcdef", 1, 3, down(), None),
        (4, Some(1)),
        "下行同列（宽 3 折行）"
    );
    assert_eq!(
        vertical_cursor_target("abcdef", 4, 3, up(), None),
        (1, Some(1))
    );
    // 折行边界上的光标（行 0 行尾）↑ 仍按「首行」处理 ⇒ 文字头部。
    assert_eq!(
        vertical_cursor_target("abcdef", 3, 3, up(), None),
        (0, Some(3))
    );

    // CJK 宽字符：每个汉字 2 列，宽 4 时两字一行。
    assert_eq!(
        vertical_cursor_target("你好世界", 1, 4, down(), None),
        (3, Some(2)),
        "汉字按显示列对齐（你=2 列）"
    );
    assert_eq!(
        vertical_cursor_target("你好世界", 3, 4, up(), None),
        (1, Some(2))
    );
    assert_eq!(
        vertical_cursor_target("你好世界", 0, 4, down(), None),
        (2, Some(0))
    );
}

#[test]
fn empty_text_is_a_no_op() {
    assert_eq!(vertical_cursor_target("", 0, 80, up(), None), (0, Some(0)));
    assert_eq!(vertical_cursor_target("", 0, 80, down(), None), (0, Some(0)));
}

#[test]
fn state_vertical_move_uses_render_width_and_resets_desired_col_on_edit() {
    let mut state = TuiState {
        last_input_rect: Some(Rect {
        x: 0,
        y: 0,
        width: 80,
        height: 2,
    }),
        ..Default::default()
    };
    state.set_input("ab\ncd");
    assert_eq!(state.input_cursor, 5);

    state.move_cursor_vertical(up());
    assert_eq!(
        state.input_cursor, 2,
        "尾行 ↑ 到首行同列（首行只有 2 列 ⇒ 行尾）"
    );
    assert_eq!(state.input_desired_col, Some(2));

    state.move_cursor_vertical(down());
    assert_eq!(state.input_cursor, 5, "首行 ↓ 回到同行同列（尾行行尾）");
    assert_eq!(state.input_desired_col, Some(2));

    // 编辑动作必须清空期望列，否则后续 ↑/↓ 会按陈旧列跳。
    state.insert_char('X');
    assert_eq!(state.input_desired_col, None);
    state.move_cursor_vertical(up());
    assert_eq!(state.input_cursor, 2);
    state.move_cursor_left();
    assert_eq!(state.input_desired_col, None);
}

#[test]
fn empty_composer_vertical_move_keeps_cursor_at_head() {
    let mut state = TuiState {
        last_input_rect: Some(Rect {
        x: 0,
        y: 0,
        width: 40,
        height: 2,
    }),
        ..Default::default()
    };
    state.move_cursor_vertical(up());
    assert_eq!(state.input_cursor, 0);
    state.move_cursor_vertical(down());
    assert_eq!(state.input_cursor, 0, "空输入框 ↓ 不得越界");
}

#[test]
fn short_paste_is_not_collapsed() {
    let mut state = TuiState::default();
    state.insert_paste("line 1\nline 2\nline 3");
    assert!(state.collapsed_pastes.is_empty(), "不足 4 行且不足 160 字的粘贴不应折叠");
    assert_eq!(state.input_buffer, "line 1\nline 2\nline 3");
}

#[test]
fn long_multiline_paste_collapses_display_only_without_modifying_buffer() {
    let mut state = TuiState::default();
    state.insert_char('请');
    state.insert_char('看');
    state.insert_char('：');

    let long_log = (1..=20)
        .map(|i| format!("2026-12-11 ERROR line-{i} failed to connect to upstream"))
        .collect::<Vec<_>>()
        .join("\n");
    state.insert_paste(&long_log);
    state.insert_char(' ');
    state.insert_char('谢');
    state.insert_char('谢');

    // 原始提交内容必须 100% 完整无损
    assert_eq!(state.input_buffer, format!("请看：{long_log} 谢谢"));
    assert_eq!(state.collapsed_pastes.len(), 1);

    let display = super::render::composer::composer_display_text(&state);
    assert!(display.starts_with("请看：[2026-12-11 ERROR"), "{display}");
    assert!(display.contains("… · 共 20 行]"), "{display}");
    assert!(display.ends_with(" 谢谢"), "{display}");
    assert!(!display.contains("line-20"), "展示层应截断后续行: {display}");

    // 高度测算按折叠后文本计算，不会撑爆 8 行输入框
    let visual_lines = layout_input(&display, 80).len();
    assert_eq!(visual_lines, 1, "折叠后单行展示应仅占 1 行");
}

#[test]
fn long_single_line_paste_collapses_with_char_count_and_cjk_preview() {
    let mut state = TuiState::default();
    let long_single = "这是一段超长的中文日志文本用来验证单行粘贴的开头预览与截断摘要功能".repeat(6);
    state.insert_paste(&long_single);

    assert_eq!(state.input_buffer, long_single);
    assert_eq!(state.collapsed_pastes.len(), 1);
    let label = &state.collapsed_pastes[0].display_label;
    assert!(label.starts_with("[这是一段超长的中文"), "{label}");
    assert!(
        label.ends_with(&format!("… · 共 {} 字]", long_single.chars().count())),
        "{label}"
    );
}

#[test]
fn collapsed_paste_supports_atomic_cursor_navigation_and_deletion() {
    let mut state = TuiState::default();
    state.insert_char('前');
    let pasted = "row1\nrow2\nrow3\nrow4\nrow5";
    state.insert_paste(pasted);
    state.insert_char('后');

    let paste_start = 1;
    let paste_end = 1 + pasted.chars().count();
    assert_eq!(state.input_cursor, paste_end + 1);

    // 左移一步到粘贴块末尾，再左移一步直接整块跳过到粘贴块开头
    state.move_cursor_left();
    assert_eq!(state.input_cursor, paste_end);
    state.move_cursor_left();
    assert_eq!(state.input_cursor, paste_start);

    // 右移一步直接整块跳过到粘贴块末尾
    state.move_cursor_right();
    assert_eq!(state.input_cursor, paste_end);

    // 在粘贴块末尾按一次 Backspace 直接整块删除
    state.backspace();
    assert_eq!(state.input_buffer, "前后");
    assert_eq!(state.input_cursor, 1);
    assert!(state.collapsed_pastes.is_empty());

    // 重新粘贴后，跳到开头按 Delete 也能整块删除
    state.insert_paste(pasted);
    state.move_cursor_left();
    assert_eq!(state.input_cursor, 1);
    state.delete_forward();
    assert_eq!(state.input_buffer, "前后");
    assert!(state.collapsed_pastes.is_empty());
}

#[test]
fn render_input_draws_collapsed_paste_pill_on_compact_line() {
    let mut state = TuiState::default();
    let pasted = "alpha first line\nsecond\nthird\nfourth\nfifth";
    state.insert_paste(pasted);

    let backend = ratatui::backend::TestBackend::new(60, 3);
    let mut terminal = ratatui::Terminal::new(backend).expect("创建测试终端");
    terminal
        .draw(|f| {
            super::render::composer::render_input(f, f.area(), &mut state);
        })
        .expect("渲染输入框");

    let buf = terminal.backend().buffer();
    let line0: String = (0..60).map(|x| buf[(x, 0)].symbol()).collect();
    assert!(line0.contains("alpha first line"), "首行应展示开头预览: {line0}");
    assert!(line0.contains("5"), "首行应展示总行数摘要: {line0}");
    assert!(!line0.contains("fifth"), "首行不应展开后续内容: {line0}");
    // 预览块区域应带有 SURFACE_SEL 胶囊底色
    assert_eq!(buf[(2, 0)].bg, theme::SURFACE_SEL);
}

#[test]
fn collapsed_paste_ending_with_backslash_does_not_trigger_line_continuation() {
    let mut state = TuiState::default();
    let pasted = "echo a \\\necho b \\\necho c \\\necho d \\";
    state.insert_paste(pasted);
    assert_eq!(state.collapsed_pastes.len(), 1);
    assert!(
        !state.ends_with_uncollapsed_backslash(),
        "折叠粘贴块末尾自带的反斜杠不得被当作用户输入续行符"
    );

    // 用户自己在折叠块后再敲一个反斜杠，则应视为普通续行符
    state.insert_char('\\');
    assert!(state.ends_with_uncollapsed_backslash());
}

#[test]
fn cancel_or_start_add_provider_resets_cursor_and_backspace_never_panics() {
    let mut state = TuiState::default();
    state.set_input("abc");
    state.start_add_provider();
    assert_eq!(state.input_cursor, 0);
    state.backspace();
    assert_eq!(state.input_cursor, 0);

    state.set_input("xyz");
    state.cancel_add_provider();
    assert_eq!(state.input_cursor, 0);
    state.backspace();
    assert_eq!(state.input_cursor, 0);
}

#[test]
fn trailing_newline_does_not_inflate_line_count_or_falsely_collapse() {
    let mut state = TuiState::default();
    state.insert_paste("a\nb\nc\n");
    assert!(
        state.collapsed_pastes.is_empty(),
        "3 行带尾随换行不应误判为 4 行触发折叠"
    );

    let mut state20 = TuiState::default();
    let lines20 = (1..=20).map(|i| format!("line-{i}")).collect::<Vec<_>>().join("\n") + "\n";
    state20.insert_paste(&lines20);
    assert_eq!(state20.collapsed_pastes.len(), 1);
    assert!(
        state20.collapsed_pastes[0].display_label.ends_with("… · 共 20 行]"),
        "{}",
        state20.collapsed_pastes[0].display_label
    );

    let mut state_single = TuiState::default();
    let single_170 = "a".repeat(170) + "\n";
    state_single.insert_paste(&single_170);
    assert_eq!(state_single.collapsed_pastes.len(), 1);
    assert!(
        state_single.collapsed_pastes[0].display_label.ends_with("… · 共 170 字]"),
        "{}",
        state_single.collapsed_pastes[0].display_label
    );

    let mut state_ws = TuiState::default();
    state_ws.insert_paste("\t \n \n\t\n ");
    assert_eq!(state_ws.collapsed_pastes.len(), 1);
    assert_eq!(state_ws.collapsed_pastes[0].display_label, "[粘贴文本… · 共 4 行]");
}

#[test]
fn adjacent_collapsed_pastes_navigate_and_delete_independently() {
    let mut state = TuiState::default();
    let p1 = "p1-a\np1-b\np1-c\np1-d";
    let p2 = "p2-a\np2-b\np2-c\np2-d";
    state.insert_paste(p1);
    state.insert_paste(p2);
    assert_eq!(state.collapsed_pastes.len(), 2);
    let mid = p1.chars().count();
    let total = mid + p2.chars().count();
    assert_eq!(state.input_cursor, total);

    // ← 从末尾跳到交界，再 ← 跳到开头，→ 跳回交界，再 → 跳回末尾
    state.move_cursor_left();
    assert_eq!(state.input_cursor, mid);
    state.move_cursor_left();
    assert_eq!(state.input_cursor, 0);
    state.move_cursor_right();
    assert_eq!(state.input_cursor, mid);
    state.move_cursor_right();
    assert_eq!(state.input_cursor, total);

    // 在交界处 Backspace 只删第一块，Delete 只删第二块
    state.move_cursor_left();
    assert_eq!(state.input_cursor, mid);
    state.backspace();
    assert_eq!(state.input_buffer, p2);
    assert_eq!(state.collapsed_pastes.len(), 1);
    assert_eq!(state.collapsed_pastes[0].start_char, 0);
    assert_eq!(state.input_cursor, 0);

    state.delete_forward();
    assert!(state.input_buffer.is_empty());
    assert!(state.collapsed_pastes.is_empty());
}

#[test]
fn narrow_wrapped_collapsed_paste_vertical_nav_never_gets_stuck() {
    // 宽度 12 使单个胶囊折成 3 行，从开头按 ↓ 必须直接越过到末尾，再按 ↑ 必须回到开头
    let mut state = TuiState::default();
    let pasted = "alpha-1\nalpha-2\nalpha-3\nalpha-4\nalpha-5";
    state.insert_paste(pasted);
    state.last_input_rect = Some(Rect {
        x: 2,
        y: 0,
        width: 12,
        height: 4,
    });
    let end = pasted.chars().count();

    state.move_cursor_left();
    assert_eq!(state.input_cursor, 0);
    state.move_cursor_vertical(down());
    assert_eq!(state.input_cursor, end, "窄屏折行胶囊内按 ↓ 不得原地卡死");
    state.move_cursor_vertical(up());
    assert_eq!(state.input_cursor, 0, "窄屏折行胶囊内按 ↑ 不得原地卡死");

    // 极限窄终端渲染 + 行首/行尾 + Ctrl+W 带尾随空格删除
    state.move_cursor_right();
    state.insert_char(' ');
    state.insert_char(' ');
    state.cursor_line_home();
    assert_eq!(state.input_cursor, 0);
    state.cursor_line_end();
    assert_eq!(state.input_cursor, end + 2);

    let backend = ratatui::backend::TestBackend::new(10, 6);
    let mut terminal = ratatui::Terminal::new(backend).expect("创建极窄终端");
    terminal
        .draw(|f| {
            super::render::composer::render_input(f, f.area(), &mut state);
        })
        .expect("极窄终端渲染折叠胶囊不得 panic");

    state.delete_word_backward();
    assert!(state.input_buffer.is_empty(), "空格后按 Ctrl+W 应同时删除紧邻的折叠块");
    assert!(state.collapsed_pastes.is_empty());
}
