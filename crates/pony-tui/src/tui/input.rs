//! 键盘/输入判定层（原 `tui.rs` 内联实现，机械外移）。
//! 只做「事件 → 动作」的纯判定，不触碰终端、不持有状态机。

use super::{KeyCode, KeyModifiers, InteractionMode, ComposerControlAction, StreamingKeyDisposition, TERMINAL_MULTIPLEXER_ENV_KEYS, KeyboardEnhancementFlags, SubSessionShortcut, SubSessionStep};

/// Ctrl+Z 是否为「挂起 TUI」快捷键（纯函数，便于在无 TTY 环境断言）。
///
/// 只认「恰好 CONTROL + `Char('z')`」：带 Shift 时字符会变成 `Char('Z')`，
/// 带 Alt 时 modifiers 不等，故重做类组合（Ctrl+Shift+Z）不会被误判为挂起。
/// 非 unix 无 POSIX 作业控制，恒 `false` —— Ctrl+Z 必须保持原样插入输入框。
pub fn is_suspend_shortcut(code: KeyCode, modifiers: KeyModifiers) -> bool {
    if !cfg!(unix) {
        return false;
    }
    modifiers == KeyModifiers::CONTROL && code == KeyCode::Char('z')
}

/// Ctrl+O 是否为「切换隐藏 Agent 过程」快捷键（纯函数，便于在无 TTY 环境断言）。
///
/// 只认「恰好 CONTROL + `Char('o')`」：带 Shift 时字符会变成 `Char('O')`、带 Alt 时
/// modifiers 不等，故不会被误判，避免与终端复制类组合键冲突。
///
/// **全局语义**：本判定不依赖 `InteractionMode`。事件循环把它放在**所有模态分支之前**
/// （与 F2/F3 同级），因此设置面板、各选择器、审批/问答等模态打开时同样生效——
/// 这正是它与“面板内才可用”的 `Ctrl+T`/`Ctrl+R` 的关键区别（模型面板另有 `Ctrl+M` 别名，
/// 见 `tui.rs` 面板快捷键分支，仅 kitty 协议终端生效）。与 `/settings` 读写
/// 同一 `hide_process` 字段并共用同一落盘点（契约 C12）。
pub fn is_hide_process_shortcut(code: KeyCode, modifiers: KeyModifiers) -> bool {
    modifiers == KeyModifiers::CONTROL && code == KeyCode::Char('o')
}

/// Shift+Tab（主快捷键）或 Ctrl+P（兼容）是否为「轮转切换协作模式（审批/自动/规划）」快捷键。
///
/// 契约 C1（K2）：kitty 键盘协议把 Shift+Tab 上报为 `Tab + SHIFT`，与传统的 `BackTab`
/// 同义，故两者都命中；裸 `Tab`（模式内选项轮转）不命中。
pub fn is_permission_mode_shortcut(code: KeyCode, modifiers: KeyModifiers) -> bool {
    (modifiers == KeyModifiers::CONTROL && code == KeyCode::Char('p'))
        || code == KeyCode::BackTab
        || (code == KeyCode::Tab && modifiers.contains(KeyModifiers::SHIFT))
}

/// Ctrl+L 是否为「切换消息流 / Bots 模式」全局快捷键。
///
/// 只认「恰好 CONTROL + `Char('l')`」，全仓无冲突；窄终端下切入 Bots 模式会自动回退渲染。
pub fn is_bots_layout_shortcut(code: KeyCode, modifiers: KeyModifiers) -> bool {
    modifiers == KeyModifiers::CONTROL && code == KeyCode::Char('l')
}

/// 当前模态下是否应切换 Bots 模式：仅 `Normal` 生效，审批/问答/选择器模态只吞键不翻转后台视图。
pub fn should_handle_bots_layout_shortcut(
    mode: &InteractionMode,
    code: KeyCode,
    modifiers: KeyModifiers,
) -> bool {
    *mode == InteractionMode::Normal && is_bots_layout_shortcut(code, modifiers)
}

/// 当前模态下是否应由全局分支消费权限轮转快捷键（Shift+Tab 主 / Ctrl+P 兼容）。
///
/// - Ctrl+P：模型面板（`SelectingModel`）内专用于加入/移出「智选」，因此必须放行到模态分支。
/// - Shift+Tab（`BackTab` 或 kitty 的 `Tab+SHIFT`）：`Normal` / `AskUserQuestion` /
///   `PermissionApproval` 生效（契约 C1：审批弹窗态正是最需要立刻切到自动模式的场景），
///   且**任务抽屉打开时必须让位** —— 抽屉是非模态覆盖层（`toggle_task_center` 不改 `mode`，
///   仍是 `Normal`），`Tab`/`BackTab` 归它切页签，而全局分支在事件循环里排在抽屉分支之前，
///   不排除就会被吞成权限轮转。`SelectingModel` 等其它模态不生效（保持既有语义）。
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "任务抽屉打开与否是与模态正交的覆盖层状态，单列 bool 比构造枚举更贴近调用点"
)]
pub fn should_handle_global_permission_shortcut(
    mode: &InteractionMode,
    code: KeyCode,
    modifiers: KeyModifiers,
    task_center_open: bool,
) -> bool {
    let is_shift_tab = code == KeyCode::BackTab
        || (code == KeyCode::Tab && modifiers.contains(KeyModifiers::SHIFT));
    if is_shift_tab {
        if task_center_open {
            return false;
        }
        return matches!(
            *mode,
            InteractionMode::Normal
                | InteractionMode::AskUserQuestion
                | InteractionMode::PermissionApproval
        );
    }
    *mode != InteractionMode::SelectingModel && is_permission_mode_shortcut(code, modifiers)
}

/// Ctrl+X 是否为「归档当前会话」快捷键（纯函数，便于在无 TTY 环境断言）。
///
/// 契约真源 `.dev-team/contract-matrix-tui-resume-archive.md` **C6**，只认「**恰好**
/// `CONTROL` + `Char('x')`」——判定口径是 `modifiers == KeyModifiers::CONTROL`（严格相等，
/// 非 `contains`）。故以下一律**不命中**：`Ctrl+Shift+X`（字符变 `Char('X')` 或带 SHIFT 位）、
/// `Alt+X`、`Shift+X`、`Ctrl+Alt+X`、裸 `x`（无修饰键）。
///
/// 生效范围（契约 C6，Lead 裁决）：**Normal 模式（输入框态）全局可用**，语义 = 无参归档
/// 当前会话（`archive_plan(.., None)`，归档后换新 session_id，见 C5）；
/// `InteractionMode::SelectingSession` 面板内**不生效**（面板内 `d`/`u` 归档/取消归档、
/// `a` 显示归档）——同一快捷键不在两种模态下漂移语义。
pub fn is_archive_shortcut(
    code: crossterm::event::KeyCode,
    modifiers: crossterm::event::KeyModifiers,
) -> bool {
    modifiers == KeyModifiers::CONTROL && code == KeyCode::Char('x')
}

/// 是否「带修饰键的 Enter」＝换行语义（裸 Enter 才是提交）。
///
/// 口径（B277 统一）：`SHIFT` / `ALT` / `CONTROL` **任一**即换行。Shift+Enter 是对外
/// 宣称键位；Alt+Enter 是传统终端兜底；Ctrl+Enter 在 kitty 协议下上报为
/// `CSI 13;5u`，若落到提交语义会把用户「想换行」的手势直接发出去，故一并归为换行。
/// 判定用 `intersects`（含 `Ctrl+Shift+Enter`），不看具体组合顺序。
// Enter 语义与键盘增强标志的真值源已抽到 core 纯函数层（`agent::tui_enter_action`）；
// 此处 glob 再导出，让 `tui::` 路径与内联本文件的测试二进制照旧解析。
pub use crate::tui_enter_action::*;

pub fn composer_control_action(key: &crossterm::event::KeyEvent) -> Option<ComposerControlAction> {
    if !key.modifiers.contains(KeyModifiers::CONTROL) {
        return None;
    }
    match key.code {
        KeyCode::Char('u') => Some(ComposerControlAction::ClearInput),
        KeyCode::Char('j') => Some(ComposerControlAction::InsertNewline),
        KeyCode::Char('w') => Some(ComposerControlAction::DeleteWordBackward),
        KeyCode::Char('a') => Some(ComposerControlAction::LineHome),
        KeyCode::Char('e') => Some(ComposerControlAction::LineEnd),
        _ => None,
    }
}

/// 壳层历史回填判据：**仅当输入框为空 + 裸 Up** 才命中（shell 风格）。
///
/// 口径：
/// - 输入框非空 ⇒ 一律 `false`：Up 保持原生（桌面=光标移动 / TUI=滚动消息），
///   多行编辑与历史翻页互不干扰；
/// - 带任何修饰键（Shift/Alt/Ctrl）⇒ `false`：Shift+Up 选中等原生行为优先；
/// - 仅「空输入框 + 裸 Up」⇒ `true`：调用方回填最近一条用户消息，**不再**滚动消息区
///   （在 TUI 中即覆盖原有的「Up=上翻消息」行为）。
///
/// 纯函数，便于在无 TTY 环境断言（见 `tui/tests/composer_history_recall_tests.rs`）。
#[expect(clippy::fn_params_excessive_bools, reason = "保持既有显式布尔开关参数签名以维持调用契约")]
pub fn composer_history_recall(key: &crossterm::event::KeyEvent, composer_is_empty: bool) -> bool {
    composer_is_empty
        && key.code == KeyCode::Up
        && !key
            .modifiers
            .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT | KeyModifiers::CONTROL)
}

/// 输入框内的垂直移动方向（↑/↓）。键位判据与光标目标共用同一类型，
/// 避免「同语义两处各传一个 bool」的漂移面。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposerVerticalDirection {
    Up,
    Down,
}

/// ↑/↓ 是否走「输入框内跨行移动」语义（纯函数，命中时返回方向）。
///
/// 口径：
/// - 只认**裸** `Up` / `Down`：带 Shift（终端选中等原生行为）、Ctrl（子会话切换，
///   见 [`sub_session_shortcut`]）、Alt 一律 `None`，交由既有分支处理；
/// - 历史回填（[`composer_history_recall`]）与命令补全弹窗在调用点**先于**本判定生效；
/// - 命中后由调用方按 `vertical_cursor_target` 算目标位置：跨可视行同列移动，
///   首行再按 ↑ ⇒ 文字头部、尾行再按 ↓ ⇒ 文字末尾（不滚动消息区）。
pub fn composer_vertical_navigation(
    key: &crossterm::event::KeyEvent,
) -> Option<ComposerVerticalDirection> {
    if key
        .modifiers
        .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT | KeyModifiers::CONTROL)
    {
        return None;
    }
    match key.code {
        KeyCode::Up => Some(ComposerVerticalDirection::Up),
        KeyCode::Down => Some(ComposerVerticalDirection::Down),
        _ => None,
    }
}

/// 流式期该按键是否应被丢弃：只有**会话控制**类按键要等本轮结束，
/// 输入框编辑类快捷键不等（回归护栏见 `tests/tui_six_fixes_acceptance.rs`）。
///
/// 契约变更（`tui-streaming-input` C1，2026-11-06）：主循环已改由
/// [`streaming_key_disposition`] 裁决，本函数**保留为公共符号**（契约 §2 要求不删），
/// 既是既有测试的回归护栏，也是「编辑类快捷键不受流式影响」这一不变量的可测入口。
pub fn should_skip_while_streaming(key: &crossterm::event::KeyEvent) -> bool {
    composer_control_action(key).is_none()
}

/// C1–C4 纯函数裁决：按键 + 「输入框是否有正文」⇒ 处置。
///
/// 口径（与契约 §1 逐条对齐）：
/// - **Enter**（裸键）＝唯一可能「提交」的键：有正文 ⇒ `QueueSubmit`
///   （流式中排队，绝不并发 spawn 第二个 turn）；无正文 ⇒ `Reject`（不入队空气泡）。
/// - **Shift/Alt/Ctrl+Enter** ＝ 换行（编辑动作）⇒ `Forward`。
/// - 其余按键（可打印字符、Backspace/Delete、方向键、Home/End、Tab 补全、
///   Ctrl+U/J/W/A/E 编辑快捷键、Ctrl+T/Ctrl+R 面板快捷键（模型面板另有 Ctrl+M 别名，
///   仅 kitty 协议终端上报为 `Char('m')`+CONTROL；其余终端降级为 Enter）、F2/F3、Esc）一律 `Forward`
///   —— 流式守卫不再吞键（C1/C3）。Esc / Ctrl+C / 面板模态分支在调用点**先于**本裁决生效。
#[expect(clippy::fn_params_excessive_bools, reason = "保持既有显式布尔开关参数签名以维持调用契约")]
pub fn streaming_key_disposition(
    key: &crossterm::event::KeyEvent,
    composer_has_text: bool,
) -> StreamingKeyDisposition {
    if key.code != KeyCode::Enter {
        return StreamingKeyDisposition::Forward;
    }
    if is_newline_enter(key) {
        // Shift/Alt/Ctrl+Enter = 换行（编辑语义，不是提交）。
        return StreamingKeyDisposition::Forward;
    }
    if composer_has_text {
        StreamingKeyDisposition::QueueSubmit
    } else {
        StreamingKeyDisposition::Reject
    }
}

/// C19：PlanMode 面板真正要「吞掉」的按键（Esc / Up / Down / PageUp / PageDown / Home / End）。
///
/// 其余按键**不得**被面板分支吞掉：计划面板只是界面提示（不限制工具执行），
/// 打开时输入框仍应完整可用（旧实现 `_ => {}` + `continue` 让整段输入失效）。
pub fn plan_mode_consumes_key(key: &crossterm::event::KeyEvent) -> bool {
    matches!(
        key.code,
        KeyCode::Esc
            | KeyCode::Up
            | KeyCode::Down
            | KeyCode::PageUp
            | KeyCode::PageDown
            | KeyCode::Home
            | KeyCode::End
    )
}

/// C25：按键的**简化分类**（绝不把用户输入的正文字符写进日志）。
pub fn key_class_label(key: &crossterm::event::KeyEvent) -> String {
    match key.code {
        KeyCode::Char(_) => "Char".to_string(),
        other => format!("{other:?}"),
    }
}



/// Shift+Enter 换行依赖 kitty 键盘协议的 DISAMBIGUATE 标志。
///
/// 旧实现用 `supports_keyboard_enhancement()` 做阻塞式探测（发 `CSI ? u` 等最多 2s 回执）：
/// 在 tmux、VS Code 内置终端与部分 VTE 上会被误判为 `false`，标志从未 push，于是 Shift+Enter
/// 被终端降级成裸 Enter（＝发送）。新口径：只要不是 `TERM=dumb` 就无条件 push
/// （未知 CSI 会被终端静默忽略；push 失败只降级告警，不改变其他行为）。
pub fn keyboard_enhancement_should_push() -> bool {
    keyboard_enhancement_should_push_for(std::env::var("TERM").ok().as_deref())
}

/// [`keyboard_enhancement_should_push`] 的纯函数内核：只有 `TERM` 缺失或为 `dumb` 才放弃 push
/// （纯函数便于断言，避免测试里改全局环境变量）。
pub fn keyboard_enhancement_should_push_for(term: Option<&str>) -> bool {
    !matches!(
        term.unwrap_or_default().trim().to_ascii_lowercase().as_str(),
        "" | "dumb"
    )
}

/// ADR 0075：探测当前进程是否运行在复用器 / pty 代理层下（读真实环境变量）。
pub fn terminal_multiplexer() -> Option<String> {
    terminal_multiplexer_for_env(|key| std::env::var(key).ok())
}

/// [`terminal_multiplexer`] 的纯函数内核：注入式读取环境变量，便于单测不改全局 `env`。
/// 命中第一个**非空白**值即返回该变量名；全空 / 缺失返回 `None`（空白值不算复用器）。
pub fn terminal_multiplexer_for_env<F>(get: F) -> Option<String>
where
    F: Fn(&str) -> Option<String>,
{
    TERMINAL_MULTIPLEXER_ENV_KEYS
        .iter()
        .find(|key| {
            get(key)
                .is_some_and(|value| !value.trim().is_empty())
        })
        .map(std::string::ToString::to_string)
}

/// ADR 0075：push 键盘增强标志的**唯一决策点**（按终端拓扑分级）。
///
/// - `TERM` 缺失 / `dumb` ⇒ 不 push；
/// - 复用器 / pty 代理层（`HERDR_*`/`TMUX`/`ZELLIJ`/`STY`/`ABDUCO`，见
///   [`TERMINAL_MULTIPLEXER_ENV_KEYS`]）⇒ **只** `DISAMBIGUATE`：
///   Shift+Enter 照常可用，而「pop 丢失」的后果从「全键盘乱码」降级为「修饰键异常」；
/// - 直连终端 ⇒ `DISAMBIGUATE | REPORT_ALL_KEYS`（保留既有全键位上报能力）。
pub fn keyboard_enhancement_push_flags() -> Option<KeyboardEnhancementFlags> {
    keyboard_enhancement_push_flags_for(
        std::env::var("TERM").ok().as_deref(),
        terminal_multiplexer().as_deref(),
    )
}

/// [`keyboard_enhancement_push_flags`] 的纯函数内核（可注入 TERM 与复用器视图）。
pub fn keyboard_enhancement_push_flags_for(
    term: Option<&str>,
    multiplexer: Option<&str>,
) -> Option<KeyboardEnhancementFlags> {
    if !keyboard_enhancement_should_push_for(term) {
        return None;
    }
    if multiplexer
        .is_some_and(|value| !value.trim().is_empty())
    {
        return Some(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES);
    }
    Some(
        KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
            | KeyboardEnhancementFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES,
    )
}

/// W3b：子会话内 Ctrl+↑/←/→ 的裁决（纯函数，可单测）。
///
/// 只认 **Ctrl + 方向键**：裸方向键是光标移动、Ctrl+Char 是编辑动作、Alt+Up 等一律
/// `None` —— 调用方据此**不消费**这些键（主会话里 Ctrl+←/→ 仍是原光标行为）。
pub fn sub_session_shortcut(key: &crossterm::event::KeyEvent) -> Option<SubSessionShortcut> {
    if !key.modifiers.contains(KeyModifiers::CONTROL) {
        return None;
    }
    match key.code {
        KeyCode::Up => Some(SubSessionShortcut::ReturnToMain),
        KeyCode::Right => Some(SubSessionShortcut::Switch(SubSessionStep::Next)),
        KeyCode::Left => Some(SubSessionShortcut::Switch(SubSessionStep::Prev)),
        _ => None,
    }
}

/// 契约 F-E：输入泵轮询结果的处置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputPumpAction {
    Continue,
    Stop,
}

/// 契约 F-E：`event::poll` 结果的确定性分流。
///
/// - `Ok(_)`（含 `Ok(false)` = 本轮无事件）：继续泵；
/// - `Err(_)`：输入源已不可用（stdin 关闭 / 非 TTY / EINTR 等），必须退出线程——
///   旧实现 `unwrap_or(false)` 会把它当成"无事件"，于是 50ms 一轮永久热旋，且用户毫无提示。
#[expect(clippy::needless_pass_by_value, reason = "保持既有参数值传递签名以维持跨模块与调用点兼容")]
pub fn classify_input_poll(result: std::io::Result<bool>) -> InputPumpAction {
    match result {
        Ok(_) => InputPumpAction::Continue,
        Err(_) => InputPumpAction::Stop,
    }
}

/// 契约 P-4：Ctrl+C 的三态语义。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CtrlCAction {
    InterruptTurn,
    ClearDraft,
    Exit,
}

/// 契约 P-4：Ctrl+C 行为判定（纯函数）。
///
/// 流式中 ⇒ 中断本轮（等价 Esc），**不退出**；否则有草稿 ⇒ 先清草稿（防误触丢整段输入）；
/// 否则进入退出分支（再由 [`CtrlCExitArm`] 守卫二次确认退出）。
#[expect(clippy::fn_params_excessive_bools, reason = "保持既有显式布尔开关参数签名以维持调用契约")]
pub fn ctrl_c_action(is_streaming: bool, has_draft: bool) -> CtrlCAction {
    if is_streaming {
        CtrlCAction::InterruptTurn
    } else if has_draft {
        CtrlCAction::ClearDraft
    } else {
        CtrlCAction::Exit
    }
}

/// Ctrl+C 二次按键退出保护的确认时间窗（毫秒）。
pub const CTRL_C_EXIT_CONFIRM_WINDOW_MS: u64 = 2_000;

/// 首次空闲按 Ctrl+C 时的底部确认提示文案。
pub const CTRL_C_EXIT_CONFIRM_NOTICE: &str = "再按一次 Ctrl+C 退出";

/// 判断按键事件是否为 Ctrl+C。
pub fn is_ctrl_c_key(key: &crossterm::event::KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c')
}

/// 空闲无草稿状态下，Ctrl+C 退出保护的裁决结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CtrlCExitVerdict {
    /// 首次按下（或上次上膛已超时/已撤防）：进入待确认退出态，提示用户再按一次。
    Armed,
    /// 在确认窗口内第二次按下：允许真正退出。
    ConfirmExit,
}

/// Ctrl+C 二次按键退出保护状态机（纯判定，与终端/时钟解耦）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CtrlCExitArm {
    armed_at_ms: Option<u64>,
}

impl CtrlCExitArm {
    /// 构造未上膛的退出保护状态机。
    pub const fn new() -> Self {
        Self { armed_at_ms: None }
    }

    /// 记录一次空闲退出意图下的 Ctrl+C：
    /// 窗口内第二次按下 ⇒ 清膛并返回 [`CtrlCExitVerdict::ConfirmExit`]；
    /// 否则重新上膛并返回 [`CtrlCExitVerdict::Armed`]。
    pub fn press(&mut self, now_ms: u64, window_ms: u64) -> CtrlCExitVerdict {
        let hit = self
            .armed_at_ms
            .is_some_and(|armed| now_ms.saturating_sub(armed) <= window_ms);
        if hit {
            self.armed_at_ms = None;
            CtrlCExitVerdict::ConfirmExit
        } else {
            self.armed_at_ms = Some(now_ms);
            CtrlCExitVerdict::Armed
        }
    }

    /// 返回当前时刻是否仍处于退出确认窗口内。
    pub fn is_armed_at(&self, now_ms: u64, window_ms: u64) -> bool {
        self.armed_at_ms
            .is_some_and(|armed| now_ms.saturating_sub(armed) <= window_ms)
    }

    /// 若当前处于上膛态，返回其到期时刻（毫秒），供主循环安排到期唤醒重绘。
    pub fn expires_at_ms(&self, window_ms: u64) -> Option<u64> {
        self.armed_at_ms
            .map(|armed| armed.saturating_add(window_ms))
    }

    /// 若已超出确认窗口则自动撤防，返回是否刚由上膛转为过期。
    pub fn clear_if_expired(&mut self, now_ms: u64, window_ms: u64) -> bool {
        if self
            .armed_at_ms
            .is_some_and(|armed| now_ms.saturating_sub(armed) > window_ms)
        {
            self.armed_at_ms = None;
            true
        } else {
            false
        }
    }

    /// 立即撤防（中途按其他键、粘贴、清空草稿或进入流式态时调用），返回先前是否上膛。
    pub fn disarm(&mut self) -> bool {
        self.armed_at_ms.take().is_some()
    }
}

impl super::TuiState {
    /// 仅当当前 `status_notice` 文案与 `expected` 精确一致时才清除，避免误删其它系统回执。
    pub fn clear_status_notice_if_eq(&mut self, expected: &str) -> bool {
        if self
            .status_notice
            .as_ref()
            .is_some_and(|(text, _)| text == expected)
        {
            self.status_notice = None;
            true
        } else {
            false
        }
    }
}
