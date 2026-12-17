//! W4：`pony resume` CLI 解析与退出提示的验收测试。
//!
//! 缺陷背景（ADR 0062）：TUI 退出后终端停在 kitty 键盘协议/鼠标追踪态，且没有
//! `pony resume <session-id>` 续接入口。本文件只断言 **CLI 面**（纯函数）：
//! - `parse_cli_action` 对 `resume` / `resume <id>` / 非法 `-` 开头的解析；
//! - `resume_hint_line` 的文案单源（必须包含可直接复制的 `pony resume <id>`）。
//!
//! 真实 PTY 的终端还原证据由 `tools/tui-audit/check_exit_resume.py` 承担。
//!
//! 铁律：每条用例都有真实断言；无 `#[ignore]`/skip；不改被测实现。

use pony_tui as tui;

use tui::CliAction;

#[test]
fn parse_cli_action_without_args_starts_tui() {
    assert!(matches!(tui::parse_cli_action(&[]), CliAction::RunTui));
}

#[test]
fn parse_resume_without_id_targets_latest_session() {
    let args = vec!["resume".to_string()];
    match tui::parse_cli_action(&args) {
        CliAction::ResumeTui(None) => {}
        other => panic!("`resume` 必须解析为 ResumeTui(None)，实际 {other:?}"),
    }
}

#[test]
fn parse_resume_with_explicit_session_id() {
    let args = vec!["resume".to_string(), "session-abcd1234".to_string()];
    match tui::parse_cli_action(&args) {
        CliAction::ResumeTui(Some(id)) => assert_eq!(id, "session-abcd1234"),
        other => panic!("`resume <id>` 必须解析为 ResumeTui(Some(id))，实际 {other:?}"),
    }
}

#[test]
fn parse_resume_with_flag_like_id_is_invalid() {
    let args = vec!["resume".to_string(), "--foo".to_string()];
    assert!(
        matches!(tui::parse_cli_action(&args), CliAction::Invalid(_)),
        "`resume --foo` 不得被当成会话 id（否则用户拼错选项会静默开一个假会话）"
    );
}

#[test]
fn resume_hint_line_is_copy_pastable() {
    let hint = tui::resume_hint_line("session-abcd1234");
    let lines: Vec<&str> = hint.lines().collect();
    assert_eq!(
        lines.len(),
        2,
        "退出提示必须为两行（说明行 + 可整行复制的命令行），实际 = {hint:?}"
    );
    assert_eq!(
        lines[0], "继续该会话请运行：",
        "首行必须为面向用户的说明文案，实际 = {:?}",
        lines[0]
    );
    assert_eq!(
        lines[1], "pony resume session-abcd1234",
        "第二行必须严格为可直接整行复制执行的纯命令，实际 = {:?}",
        lines[1]
    );
}
