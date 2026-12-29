//! 验收测试：TUI Ctrl+C 二次按键退出保护。
//!
//! 全部确定性、无 sleep、无真实终端：
//! - 纯状态机 `CtrlCExitArm`：首次上膛、窗口内二次确认、超时自动撤防、任意键撤防；
//! - 三态衔接：流式中断保持单按、有草稿先清草稿且不自动进入退出上膛；
//! - 可见反馈：底栏渲染 `再按一次 Ctrl+C 退出`，撤防/过期时只清自身不误伤其它提示，帮助面板同步；
//! - 主循环接线护栏：验证非 Ctrl+C 键撤防、到期定时唤醒、画帧前同步与退出分支门控。

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use pony_tui as tui;

fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent::new(code, modifiers)
}

#[test]
fn first_ctrl_c_arms_and_second_within_window_confirms_exit() {
    let mut arm = tui::CtrlCExitArm::new();
    let window = tui::CTRL_C_EXIT_CONFIRM_WINDOW_MS;

    assert_eq!(arm.expires_at_ms(window), None);
    assert!(!arm.is_armed_at(1_000, window));

    // 第 1 次按下：上膛提示，不退出。
    assert_eq!(arm.press(1_000, window), tui::CtrlCExitVerdict::Armed);
    assert_eq!(arm.expires_at_ms(window), Some(1_000 + window));
    assert!(arm.is_armed_at(1_000, window));
    assert!(arm.is_armed_at(1_000 + window, window));
    assert!(!arm.is_armed_at(1_000 + window + 1, window));

    // 窗口内（含边界）第 2 次按下：确认退出并清膛。
    assert_eq!(
        arm.press(1_000 + window, window),
        tui::CtrlCExitVerdict::ConfirmExit
    );
    assert_eq!(arm.expires_at_ms(window), None);

    // 清膛后再次按下：重新进入第 1 次上膛。
    assert_eq!(
        arm.press(1_000 + window + 50, window),
        tui::CtrlCExitVerdict::Armed
    );
}

#[test]
fn expired_arm_clears_and_requires_two_presses_again() {
    let mut arm = tui::CtrlCExitArm::new();
    let window = tui::CTRL_C_EXIT_CONFIRM_WINDOW_MS;

    assert_eq!(arm.press(5_000, window), tui::CtrlCExitVerdict::Armed);
    // 窗口边界内未过期。
    assert!(!arm.clear_if_expired(5_000 + window, window));
    assert!(arm.is_armed_at(5_000 + window, window));

    // 超过窗口后自动过期并清膛（幂等）。
    assert!(arm.clear_if_expired(5_000 + window + 1, window));
    assert!(!arm.clear_if_expired(5_000 + window + 2, window));
    assert_eq!(arm.expires_at_ms(window), None);

    // 即使跳过 clear_if_expired，超时后直接再按也只能重新上膛，不会直接退出。
    assert_eq!(arm.press(10_000, window), tui::CtrlCExitVerdict::Armed);
    assert_eq!(
        arm.press(10_000 + window + 1, window),
        tui::CtrlCExitVerdict::Armed
    );
    assert_eq!(
        arm.expires_at_ms(window),
        Some(10_000 + window + 1 + window)
    );
    assert_eq!(
        arm.press(10_000 + window + 500, window),
        tui::CtrlCExitVerdict::ConfirmExit
    );
}

#[test]
fn disarm_cancels_pending_exit_and_only_clears_matching_notice() {
    let mut arm = tui::CtrlCExitArm::new();
    let mut state = tui::TuiState::default();
    let window = tui::CTRL_C_EXIT_CONFIRM_WINDOW_MS;

    assert_eq!(arm.press(2_000, window), tui::CtrlCExitVerdict::Armed);
    state.set_status_notice(tui::CTRL_C_EXIT_CONFIRM_NOTICE);

    // 模拟中途按其它键撤防：应清掉上膛与退出提示。
    assert!(arm.disarm());
    assert!(!arm.disarm());
    assert!(state.clear_status_notice_if_eq(tui::CTRL_C_EXIT_CONFIRM_NOTICE));
    assert!(state.status_notice.is_none());

    // 撤防后即便仍在 2 秒内，再按 Ctrl+C 也必须重新上膛。
    assert_eq!(arm.press(2_300, window), tui::CtrlCExitVerdict::Armed);

    // 若期间有其它系统提示覆盖了 status_notice，撤防/过期清理不得误删新提示。
    state.set_status_notice("已复制到剪贴板");
    assert!(!state.clear_status_notice_if_eq(tui::CTRL_C_EXIT_CONFIRM_NOTICE));
    assert_eq!(
        state.status_notice.as_ref().map(|(text, _)| text.as_str()),
        Some("已复制到剪贴板")
    );
}

#[test]
fn draft_clear_does_not_arm_exit_and_streaming_interrupt_remains_single_press() {
    let mut arm = tui::CtrlCExitArm::new();
    let window = tui::CTRL_C_EXIT_CONFIRM_WINDOW_MS;

    // 按键识别只认 Ctrl+C。
    assert!(tui::is_ctrl_c_key(&key(
        KeyCode::Char('c'),
        KeyModifiers::CONTROL
    )));
    assert!(!tui::is_ctrl_c_key(&key(
        KeyCode::Char('c'),
        KeyModifiers::NONE
    )));
    assert!(!tui::is_ctrl_c_key(&key(
        KeyCode::Char('d'),
        KeyModifiers::CONTROL
    )));
    assert!(!tui::is_ctrl_c_key(&key(KeyCode::Esc, KeyModifiers::NONE)));

    // 流式态仍为单按中断。
    assert_eq!(tui::ctrl_c_action(true, false), tui::CtrlCAction::InterruptTurn);
    assert_eq!(tui::ctrl_c_action(true, true), tui::CtrlCAction::InterruptTurn);

    // 有草稿时第 1 次按 Ctrl+C 走清草稿，不进入退出上膛。
    assert_eq!(tui::ctrl_c_action(false, true), tui::CtrlCAction::ClearDraft);
    arm.disarm();
    assert_eq!(arm.expires_at_ms(window), None);

    // 清草稿成空框后紧接着按 Ctrl+C：首次仍只能上膛提示，再按一次才退出。
    assert_eq!(tui::ctrl_c_action(false, false), tui::CtrlCAction::Exit);
    assert_eq!(arm.press(1_000, window), tui::CtrlCExitVerdict::Armed);
    assert_eq!(arm.press(1_400, window), tui::CtrlCExitVerdict::ConfirmExit);
}

#[test]
fn status_bar_and_shortcuts_reflect_double_press_exit_guard() {
    let mut state = tui::TuiState::default();
    state.set_status_notice(tui::CTRL_C_EXIT_CONFIRM_NOTICE);

    let bar_armed = tui::status_bar_line(&state, 120).to_string();
    assert!(
        bar_armed.contains(tui::CTRL_C_EXIT_CONFIRM_NOTICE),
        "上膛后底栏必须可见提示「{}」，实际：{bar_armed:?}",
        tui::CTRL_C_EXIT_CONFIRM_NOTICE
    );

    assert!(state.clear_status_notice_if_eq(tui::CTRL_C_EXIT_CONFIRM_NOTICE));
    let bar_cleared = tui::status_bar_line(&state, 120).to_string();
    assert!(
        !bar_cleared.contains(tui::CTRL_C_EXIT_CONFIRM_NOTICE),
        "撤防/过期清理后底栏不应残留退出提示，实际：{bar_cleared:?}"
    );

    let shortcuts_src = include_str!("../../src/tui/shortcuts.rs");
    assert!(
        shortcuts_src.contains("空闲连按两次退出"),
        "帮助面板 Ctrl+C 说明必须反映二次退出保护"
    );
}

#[test]
fn event_loop_wires_disarm_before_dispatch_and_wake_on_expiry() {
    let src = include_str!("../../src/tui/event_loop/mod.rs");

    assert!(
        src.contains("sync_ctrl_c_exit_arm(&mut ctx);"),
        "主循环画帧前必须同步检查 Ctrl+C 上膛过期与流式撤防"
    );
    assert!(
        src.contains(".ctrl_c_exit_arm") && src.contains(".expires_at_ms(CTRL_C_EXIT_CONFIRM_WINDOW_MS)"),
        "主循环必须把上膛到期时刻并入 cap_poll_ms，确保空闲期准时清掉底栏提示"
    );
    let input_key_pos = src
        .find("UiEvent::InputKey(key) => {")
        .expect("主循环必须包含 InputKey 分支");
    let disarm_pos = src[input_key_pos..]
        .find("if !is_ctrl_c_key(&key) {")
        .map(|offset| input_key_pos + offset)
        .expect("InputKey 顶部必须在分发前对非 Ctrl+C 键撤防");
    let ctrl_c_pos = src[input_key_pos..]
        .find("if is_ctrl_c_key(&key) {")
        .map(|offset| input_key_pos + offset)
        .expect("InputKey 中必须存在 Ctrl+C 顶层分支");
    assert!(
        disarm_pos < ctrl_c_pos,
        "非 Ctrl+C 撤防点必须位于快捷键与模态分发之前"
    );
    assert!(
        src.contains("CtrlCExitVerdict::Armed") && src.contains("CtrlCExitVerdict::ConfirmExit"),
        "CtrlCAction::Exit 必须经由 CtrlCExitVerdict 二次确认，不得单次直接退出"
    );
}
