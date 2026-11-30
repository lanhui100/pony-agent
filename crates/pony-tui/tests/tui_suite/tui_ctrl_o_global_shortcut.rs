//! 独立验收：`Ctrl+O`「隐藏 Agent 过程」升级为**全局快捷键**。
//!
//! 契约真值源：`.dev-team/contract-matrix-tui-process-fold-scroll-settings.md` C12（修订 R2）。
//!
//! 断言分层（全部确定性、无 sleep、无真实终端）：
//! - 纯函数层：`is_hide_process_shortcut` 真值表（仅精确 `Ctrl+O` 命中）；
//! - 源码顺序护栏（机械可查的承诺）：`InputKey` 分发表里 `Ctrl+O` 的消费点必须**早于**
//!   所有「吸收所有按键」的模态分支 —— 否则设置面板 / 选择器 / 审批 / 问答打开时会吞键，
//!   这正是本次修订要修复的缺陷；
//! - 状态机层：`/settings` 面板自身对 `Char('o')` 是 no-op（证明只有前置全局分支能让它
//!   在面板内生效），且快捷开关与面板行读写同一 `hide_process` 字段。

use pony_tui as tui;

use crossterm::event::{KeyCode, KeyModifiers};


#[test]
fn ctrl_o_predicate_only_matches_exact_control_o() {
    assert!(tui::is_hide_process_shortcut(
        KeyCode::Char('o'),
        KeyModifiers::CONTROL
    ));
    // 裸 o / 大写 / 其它修饰键组合都不应触发（避免与终端复制等组合键冲突）。
    assert!(!tui::is_hide_process_shortcut(
        KeyCode::Char('o'),
        KeyModifiers::NONE
    ));
    assert!(!tui::is_hide_process_shortcut(
        KeyCode::Char('O'),
        KeyModifiers::CONTROL
    ));
    assert!(!tui::is_hide_process_shortcut(
        KeyCode::Char('o'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT
    ));
    assert!(!tui::is_hide_process_shortcut(
        KeyCode::Char('o'),
        KeyModifiers::CONTROL | KeyModifiers::ALT
    ));
    assert!(!tui::is_hide_process_shortcut(
        KeyCode::Char('p'),
        KeyModifiers::CONTROL
    ));
    assert!(!tui::is_hide_process_shortcut(KeyCode::F(2), KeyModifiers::NONE));
}

/// 返回 `needle` 在 `src` 中首次出现且位于 `after` 之后的位置。
fn first_after(src: &str, needle: &str, after: usize) -> Option<usize> {
    src[after..].find(needle).map(|i| i + after)
}

#[test]
fn global_ctrl_o_handler_runs_before_every_modal_branch() {
    // 机械护栏（契约 C12 修订 R2）：Ctrl+O 的消费点必须早于所有「吸收所有按键」的模态分支。
    // 若有人把它移回面板快捷键块（模态分支之后），此测试即失败。
    let event_loop_src = include_str!("../../src/tui/event_loop/mod.rs");
    let keys_modal_src = include_str!("../../src/tui/event_loop/keys_modal.rs");
    let input_key = event_loop_src
        .find("UiEvent::InputKey(key) => {")
        .expect("InputKey 分发表必须存在");
    let handler = first_after(
        event_loop_src,
        "if is_hide_process_shortcut(key.code, key.modifiers)",
        input_key,
    )
    .expect("InputKey 分发表里必须存在前置的 Ctrl+O 全局处理分支");
    let modal_dispatch = first_after(
        event_loop_src,
        "keys_modal::handle_modal_key(&mut ctx, key)",
        input_key,
    )
    .expect("InputKey 分发表里必须存在 keys_modal::handle_modal_key 调用");
    assert!(
        handler < modal_dispatch,
        "Ctrl+O 全局分支（偏移 {handler}）必须早于模态分发（偏移 {modal_dispatch}）"
    );
    let before_ctrl_o = &event_loop_src[input_key..handler];
    assert!(
        !before_ctrl_o.contains("InteractionMode::"),
        "Ctrl+O 全局分支之前不得出现任何 InteractionMode 模态拦截"
    );

    // 所有会 `ContinueLoop` 吞掉字符键的模态分支锚点（已外移至 keys_modal.rs）。
    let modal_branches = [
        "if ctx.state.mode == InteractionMode::SelectingSession {",
        "if ctx.state.mode == InteractionMode::SelectingProvider {",
        "if ctx.state.mode == InteractionMode::SelectingModel {",
        "if ctx.state.mode == InteractionMode::SelectingReasoningEffort {",
        "if ctx.state.mode == InteractionMode::Settings {",
        "if ctx.state.mode == InteractionMode::AddingProvider {",
        "if ctx.state.mode == InteractionMode::PermissionApproval {",
        "if ctx.state.mode == InteractionMode::AskUserQuestion {",
        "if ctx.state.mode == InteractionMode::PlanMode && plan_mode_consumes_key(&key) {",
        "if ctx.state.mode == InteractionMode::AgentRoster {",
        "if ctx.state.mode == InteractionMode::TaskBoard {",
    ];
    for modal in modal_branches {
        assert!(
            keys_modal_src.contains(modal),
            "keys_modal.rs 缺少模态分支锚点: {modal}"
        );
    }
}

#[test]
fn settings_panel_does_not_swallow_ctrl_o_char() {
    // 面板自身收到 Char('o') 是 no-op：它不会切换 hide_process。
    // 因此「面板打开时 Ctrl+O 仍生效」唯一的实现路径就是前置全局分支。
    let mut state = tui::TuiState::default();
    state.mode = tui::InteractionMode::Settings;
    let before = state.hide_process;
    assert_eq!(state.handle_settings_key(KeyCode::Char('o')), None);
    assert_eq!(
        state.hide_process, before,
        "Settings handle_settings_key 不得因 Char('o') 改动 hide_process"
    );
}

#[test]
fn shortcut_and_panel_share_single_hide_process_field() {
    // C12：快捷开关（toggle_hide_process）与面板行必须读写同一字段。
    let mut state = tui::TuiState::default();
    assert!(!state.hide_process, "Default 保持过程可见基线");
    let after = state.toggle_hide_process();
    assert!(after && state.hide_process, "切换后字段必须为 true");
    assert_eq!(
        state.settings_rows()[0].2, state.hide_process,
        "面板行状态必须与字段同源"
    );
}
