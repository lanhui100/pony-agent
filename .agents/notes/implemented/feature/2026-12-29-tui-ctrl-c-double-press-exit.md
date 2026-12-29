# Agent Note: TUI Ctrl+C 二次按键退出保护

Status: implemented

## Problem

在 `pony-tui` 中，`Ctrl+C` 已具备三态保护（流式回复中中断本轮、非流式有草稿时清空草稿、非流式且无草稿时退出），但空闲无草稿时按一次 `Ctrl+C` 仍会直接结束整个 TUI 进程。用户在中断流式回复刚结束、清空输入草稿后手抖多按一次，或习惯性按 `Ctrl+C` 复制文本时，极易误退当前会话。

## Decision

在 `crates/pony-tui/src/tui/input.rs` 新增与时钟/终端解耦的纯状态机 `CtrlCExitArm`（含 `CtrlCExitVerdict::{Armed, ConfirmExit}`、`CTRL_C_EXIT_CONFIRM_WINDOW_MS = 2_000` 与 `CTRL_C_EXIT_CONFIRM_NOTICE = "再按一次 Ctrl+C 退出"`），并在 `crates/pony-tui/src/tui/event_loop/mod.rs` 接入退出保护：

1. **只守退出分支，保留现有三态前两态**：
   - 流式回复中按 `Ctrl+C` 仍单按中断本轮（不要求双击，保持 wave-60 §C9 契约），同时撤防任何残留退出上膛；
   - 非流式且输入框有草稿时按 `Ctrl+C` 仍清空草稿，且清草稿本身不自动进入退出上膛（防止清草稿时连续两下误退）；
   - 非流式且输入框为空时，首次 `Ctrl+C` 返回 `Armed` 并在底部状态栏展示 `再按一次 Ctrl+C 退出`，2 秒内第二次 `Ctrl+C` 返回 `ConfirmExit` 并退出主循环。
2. **明确撤防与准时清提示**：
   - 在 2 秒窗口内按下任意非 `Ctrl+C` 按键（或触发粘贴/进入流式回复）立即调用 `disarm()` 撤防，并仅在当前 `status_notice` 仍是退出提示文案时将其清掉，避免误删其他系统回执；
   - 主循环将上膛到期时刻并入 `cap_poll_ms` 唤醒，并在画帧前检查 `clear_if_expired`，确保空闲状态下 2 秒到期后准时自动撤防并重绘消掉提示。
3. **不拦截强制/显式退出通道**：
   - `/quit`、`/exit` 斜杠命令及外部进程信号（`SIGINT` / `SIGTERM` / `SIGHUP` → `SHUTDOWN_REQUESTED`）保持单次优雅退出与完整终端还原，不受按键二次确认影响。
4. **同步可见说明**：
   - `crates/pony-tui/src/tui/shortcuts.rs` 的 `Ctrl+C` 帮助条目同步更新为“空闲连按两次退出”。

## Alternatives considered

- **把流式中断或清草稿也统一改成双击，或清草稿后直接进入待退出态**：流式中断要求单按即时响应（wave-60 §C9 已有明确契约）；清草稿后立刻上膛会让习惯连按两下清输入的用户直接误退，保护效果打折，因此否决。
- **使用全屏确认弹窗（`Are you sure? [y/N]`）**：弹窗会遮挡正文、打断键盘肌肉记忆，且增加额外模态分支与焦点管理复杂度，不如业界通用（Claude Code / Node REPL）的 2 秒底栏轻提示 + 再次 `Ctrl+C` 简洁自然，因此否决。
- **把双击状态放进 `ctrl_c_action` 加第三个 `bool` 参数**：既破坏原有三态纯函数的清晰分层，又违反本仓 `max-fn-params-bools = 0` 的 Rust 工程规范，因此改为独立的状态机 `CtrlCExitArm` 组合在 `CtrlCAction::Exit` 分支之后。

## Consequences

- 空闲无草稿状态下误触单次 `Ctrl+C` 不再直接关闭 TUI，2 秒内二次按下可流畅退出，且正常操作无额外弹窗打断。
- 在不支持 Kitty 键盘协议、将长按 `Ctrl+C` 持续上报为多个 `Press` 事件的传统终端上，长按仍会连续触发两次并退出，符合长按即有意退出的直觉，无需引入高延迟防抖。
- 回归与契约验证由 `crates/pony-tui/tests/tui_suite/tui_ctrl_c_exit_guard.rs` 覆盖上膛、窗口内确认、超时重上膛、任意键撤防、清草稿不连带退出、以及常规/Bots 底栏提示渲染。
