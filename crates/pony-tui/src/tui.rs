//! pony-tui: Claude Code 风格的终端全屏 Agent 交互界面
//! 基于 ratatui + crossterm 构建，支持对话历史、流式输出、工具状态与多行输入。

// ponylint:file-size-exempt until 2026-12-31 tui.rs 结构庞大正在实施模块化重构拆分（B1795831357716 修正方括号写法）

use crossterm::{
    event::{
        EnableBracketedPaste, EnableMouseCapture, KeyboardEnhancementFlags, KeyCode,
        KeyModifiers, PushKeyboardEnhancementFlags,
    },
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen},
};
use std::io::Write;
use pony_agent_core::agent::ask_persistence::AskLifecycleState;
use pony_agent_core::agent::config::{
    ProviderCapabilityPreset, ProviderModelConfig, ProviderReasoningEffort, ProviderRegistryStore,
    ProviderRegistryView, ProviderSelectionResolver, ResolvedProviderSelection, UpstreamPolicy,
};
use pony_agent_core::agent::control_plane::{
    HostControlPlane, HostControlPlaneBuilder, StartTurnStreamCommand, StopTurnCommand,
};
use pony_agent_core::agent::goal::{GoalActivation as AgentGoalActivation, GoalData};
// W3：Team 可见性数据源（全部来自真实运行时，不造数据）。
use pony_agent_core::agent::metrics_snapshot::{
    context_ratio_for_window, format_unit_fraction_percent, TurnMetricsSnapshot,
};
use pony_agent_core::agent::model_preferences::{ModelPreferences, ModelPreferencesStore};
// 上下文窗口文案：模型面板徽标与 `w` 编辑器共用同一十进制口径（K=1000 / M=1_000_000），
// 与桌面端 `formatTokenUnit` 对齐——三处各写一份就会出现「同一个窗口两个数字」。
use pony_agent_core::agent::model_window::format_context_window;
// 显示偏好（/settings 与 Ctrl+O 的唯一真值）：独立文件持久化，与桌面端 settings.json 契约解耦。
use pony_agent_core::agent::headless::PermissionMode;
use pony_agent_core::agent::tui_preferences::{TuiPreferences, TuiPreferencesStore};
// PA-172 §7.1（遗留 #7/#12）：续轮**单循环租约**已抽入库模块 `agent::goal_lease`，
// 本文件只 `use`（不再本地定义），语义逐字不变。
use pony_agent_core::agent::goal_lease::{
    new_goal_round_loop_lease_registry, GoalRoundLoopLease, GoalRoundLoopLeaseRegistry,
};
use pony_agent_core::agent::orchestration::{
    inbox_pending_len, is_driving, list_agents, list_agents_for_session,
    list_subagent_runs_for_session, team_task_list, team_task_list_for_session,
    teammate_session_id, TeamTaskItem, TeammateMember, TeammateStatus,
};
use pony_agent_core::agent::provider::ProviderProtocol;
use pony_agent_core::agent::todo::{TodoItem, TodoStatus as StoreTodoStatus};
use pony_agent_core::agent::runtime::{
    compact_outcome_message, AgentRuntimeBuilder, ManualCompactionOutcome, SessionTitleOutcome,
    TurnInput, TurnStreamEvent,
};
use pony_agent_core::agent::session::{
    estimate_tool_roundtrip_surface_tokens, is_main_session_id, last_context_input_tokens,
    new_session_id, session_usage_totals, turn_usage_totals_from_snapshot, ContextSurfaceLedger,
    SessionStore, SessionUsageLedger,
};
use pony_agent_core::agent::stop_escalation::StopReason;
// wave-60 §C8：双击 Esc 的纯判定状态机（与桌面端 `src/lib/runtime/stop-sequence.ts` 同判据）。
use pony_agent_core::agent::stop_sequence::{StopIdentity, StopSequenceState, STOP_SEQUENCE_MS};
use pony_agent_core::agent::turn_flow::{TurnEventSink, TurnSpeedBasis};
// wave-67：semver 解析/比较的唯一真值源迁入 `agent::updater`（`pony update` 与 `/update` 共用）。
// 为什么是 `pub use`：本模块原先对外暴露 `tui::parse_semver_triple` / `tui::is_newer_semver`
//（`tests/slash_commands_acceptance.rs` 的 T6 /update 契约仍在直接调用），重导出保持该可见性，
// 内部继续使用同一实现（不产生两份 semver 逻辑）。
pub use pony_agent_core::agent::updater::{is_newer_semver, parse_semver_triple};
use ratatui::{
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
    Frame, Terminal,
};
// 初始化页品牌标：终端图形协议（sixel / kitty / iTerm2）渲染真实位图；
// 仅支持 halfblocks 的终端仍走自绘字符画（更清晰，配色与 Canvas 一致）。
use ratatui_image::{
    picker::{Picker, ProtocolType},
    FilterType, Resize as ImageResize, StatefulImage,
};
use std::io::IsTerminal;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;








/// raw mode 之前的 termios 快照指针（信号处理器内直接 `tcsetattr`，不分配内存）。
#[cfg(unix)]
static ORIGINAL_TERMIOS_PTR: std::sync::atomic::AtomicPtr<libc::termios> =
    std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

/// 预打开的还原写通道（`/dev/tty` 的 fd；-1 ⇒ 不可用）。
///
/// 为什么预打开：信号处理器里只能调用 async-signal-safe 的 `write(2)`（不能 open/分配内存）；
/// 且 `io::stdout()` 被重定向或已返回 EIO 时，只有直写 `/dev/tty` 还能把还原串送达终端。
#[cfg(unix)]
static RESTORE_TTY_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);





#[cfg(unix)]
extern "C" fn handle_shutdown_sigaction(
    sig: libc::c_int,
    info: *mut libc::siginfo_t,
    _ucontext: *mut libc::c_void,
) {
    let sender_pid = if info.is_null() {
        0
    } else {
        // SAFETY: 上面已判定 info 非空；该指针由内核在 SA_SIGINFO 回调期间提供，
        // 在本函数返回前始终有效，借用出的引用不会悬垂。
        let info_ref = unsafe { &*info };
        #[cfg(target_os = "linux")]
        // SAFETY: 只读取内核已填好的 siginfo_t 字段，info_ref 在本作用域内有效。
        let pid = unsafe { info_ref.si_pid() };
        #[cfg(not(target_os = "linux"))]
        let pid = info_ref.si_pid;
        pid
    };

    if sender_pid > 0 && is_child_or_descendant(sender_pid) {
        write_ignored_signal_notice(sig, sender_pid);
        return;
    }

    SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
    write_signal_notice(sig);
}

#[cfg(unix)]
extern "C" fn handle_sigcont_signal(_sig: libc::c_int) {
    // SIGCONT 之前终端能力已被 SIGTSTP 处理器拆掉（raw / 备用屏 / 鼠标 / paste / kitty 栈），
    // 这里只置位，真正的重建由主循环消费 —— 信号上下文里不能分配内存、不能画帧。
    request_terminal_refresh();
    // 重新武装 SIGTSTP：挂起前处理器把自己复位成了默认处置（见 handle_sigtstp_signal），
    // 恢复执行后必须重新接管，否则第二次 Ctrl+Z 又会把终端留在 raw + 备用屏。
    install_suspend_signal_handler();
}

/// SIGTSTP（Ctrl+Z）：先把终端交还用户 shell，再真正挂起进程。
///
/// 顺序不可交换：默认处置直接停进程，终端会留在 raw + 备用屏 + kitty 协议态，
/// 用户回到 shell 后每个按键都变成 `ESC[117u` 这类转义序列被当正文回显。
/// 故先做 async-signal-safe 还原（`write` + `tcsetattr`，见 [`restore_terminal_for_signal`]），
/// 再把 SIGTSTP 复位为默认处置并 `raise(SIGSTOP)`——SIGSTOP 不可被捕获，必定停住进程。
#[cfg(unix)]
extern "C" fn handle_sigtstp_signal(_sig: libc::c_int) {
    restore_terminal_for_signal();
    unsafe {
        libc::signal(libc::SIGTSTP, libc::SIG_DFL);
        libc::raise(libc::SIGSTOP);
    }
}











/// 契约 F-D 加固：把终端从 TUI 模式彻底还原（幂等，可重复调用）。
///
/// 与旧实现的差异（对应"退出 TUI 后终端输入变乱码"缺陷的因果闭包）：
/// 1) 写通道优先 `/dev/tty`：旧实现只写 `io::stdout()`，stdout 重定向 / EIO 时整串还原丢失；
/// 2) 还原串无条件写全，不再依赖"push 是否成功"的共享标志——宁可多发一次弹栈；
/// 3) 失败向 stderr 记一条，不再 `let _ =` 静默吞掉（旧实现失败后用户零线索）。
///
/// ── wave-tui-session-resilience 冻结空桩（Protocol 契约，待 Executor 实现）──
/// 以下签名是红相测试的唯一可编译接缝；测试经 `#[path = "../src/bin/tui.rs"]`
/// 引入本模块，禁止改名/改签名/删除。实现时只允许替换函数体，不得新增依赖。
/// 语义见 `.dev-team/contract-matrix-tui-session-resilience.md` C1–C8。

























pub const AVAILABLE_COMMANDS: &[(&str, &str)] = &[
    ("/resume", "选择并恢复历史会话"),
    ("/archive", "归档当前会话（/archive <id> 归档指定会话）"),
    ("/rewind", "撤回到某个用户轮次（会话 + 已写文件）"),
    ("/provider", "管理与切换模型提供商"),
    ("/models", "切换当前活跃模型（Ctrl+R / Ctrl+M；面板内 w 改上下文窗口）"),
    ("/thinking", "设置思考强度 (Reasoning Effort)"),
    ("/permission", "查看或切换工具执行权限级别"),
    ("/settings", "设置 TUI 显示与交互偏好"),
    ("/plan", "进入 Plan 模式：写/执行锁定，出方案后 /approve 批准；/plan off 直接退出"),
    ("/goal", "设置或查看当前会话目标"),
    ("/approve", "批准当前会话已提交的 Plan 方案（退出 Plan 模式，解锁写/执行）"),
    ("/panel", "打开任务抽屉：Goal / Tasks / Agents / Jobs（同 Ctrl+T）"),
    ("/tasks", "切换/查看完整 Team 任务看板（Ctrl+T 打开任务抽屉）"),
    ("/agents", "查看 Team 角色与状态"),
    ("/teams", "查看 Team 角色与状态（同 /agents）"),
    ("/clear", "清空当前消息上下文"),
    ("/compact", "压缩当前会话上下文"),
    ("/title", "用 AI 重新生成当前会话标题"),
    ("/help", "查看命令与快捷键列表"),
    ("/update", "检查更新与升级新版本"),
    ("/quit", "安全退出 TUI 界面"),
];

mod state;
pub use self::state::*;
mod runtime_bridge;
pub use self::runtime_bridge::*;

#[path = "tui/protocol.rs"]
pub mod protocol;
#[path = "tui/terminal.rs"]
mod terminal;
pub use self::terminal::*;
#[path = "tui/persistence_status.rs"]
pub mod persistence_status;
#[path = "tui/selection.rs"]
mod selection;
pub use self::selection::*;
mod event_loop;
#[path = "tui/projection.rs"]
mod projection;
pub use self::projection::*;

#[path = "tui/input.rs"]
pub mod input;
pub use self::input::*;
#[path = "tui/queue.rs"]
mod queue;
#[path = "tui/goal_command.rs"]
mod goal_command;
// B193：首轮门非成功终态 → 可见停止原因的纯函数（唯一判定点）。
#[path = "tui/goal_round_stop.rs"]
mod goal_round_stop;
pub use self::goal_round_stop::first_round_stop_reason;
// B194：排队消息正文可见（内联面板）+ Alt+S 立即发送裁决。
#[path = "tui/queue_panel.rs"]
mod queue_panel;
pub use self::queue_panel::{
    inline_queue_height, queue_immediate_action, render_inline_queue, QueueImmediateAction,
};
#[path = "tui/shortcuts.rs"]
mod shortcuts;
// `/resume` 行渲染 + 归档裁决的纯函数契约层（契约真源
// `.dev-team/contract-matrix-tui-resume-archive.md` C1~C5）。
#[path = "tui/resume_list.rs"]
pub mod resume_list;
// 2026-11-17：状态条（任务摘要 + 提示/队列 + 模型·权限）与后台作业投影。
#[path = "tui/status_bar.rs"]
mod status_bar;
#[path = "tui/jobs_panel.rs"]
mod jobs_panel;
#[path = "tui/task_center.rs"]
mod task_center;
#[path = "tui/permission_panel.rs"]
mod permission_panel;
// 这些再导出服务于「测试以 `#[path] mod tui;` 内联本文件」的多个测试二进制：
// 每个测试只用到其中一部分，故在各测试 crate 里必然出现 unused_imports ——
// 用 allow 收口，避免 CI 的 deny-warnings 被测试选择集差异打穿。
#[allow(unused_imports)]
pub use self::jobs_panel::{JobStatus, JobsViewState};
#[allow(unused_imports)]
pub use self::status_bar::{status_line as status_bar_line, task_summary, TaskGlance};
#[allow(unused_imports)]
pub use self::task_center::{
    agent_picks, content_lines as task_center_lines, height as task_center_height,
    move_selection, scroll_by as task_center_scroll, selectable_count, selection_line_offset,
    AgentPick, TaskCenterState, TaskCenterTab,
};
#[path = "tui/goal_panel.rs"]
mod goal_panel;
pub use self::queue::*;

#[path = "tui/errors.rs"]
mod errors;
pub use self::errors::*;
#[path = "tui/text.rs"]
mod text;
pub use self::text::*;
// 状态行可见性：min-dwell（防工具态一闪而过）+ 轮内工具活动聚合。
#[path = "tui/status_dwell.rs"]
mod status_dwell;
pub use self::status_dwell::*;
#[path = "tui/markdown.rs"]
mod markdown;
pub use self::markdown::*;
#[path = "tui/table.rs"]
mod table;
// 初始化页品牌标：轮廓数据 + 渐变/抗锯齿 + 终端图形协议判定（详见 `tui/splash.rs`）。
#[path = "tui/splash.rs"]
mod splash;
pub use self::splash::*;
// 模型面板统一导航空间（ADR 0100）：优选栏前置 + 全部模型，索引 ↔ 渲染行。
#[path = "tui/model_panel.rs"]
mod model_panel;
pub use self::model_panel::*;
// ADR 0113「撤回」：双击 Esc / `/rewind` 的两段式覆盖层（轮次 → 范围 → 执行）。
#[path = "tui/rewind.rs"]
mod rewind;
// `/models` 面板的上下文窗口编辑器（`w`）：逐模型声明的入口（真源 `agent::model_window`）。
#[path = "tui/model_window_editor.rs"]
mod model_window_editor;
// `/resume` 会话列表与 provider/model 面板的视图模型（B1795831358336 Phase 2）：
// 纯数据 + 纯格式化，不依赖 `TuiState`，从 `tui.rs` 整块切出。
#[path = "tui/view_models.rs"]
mod view_models;
pub use self::view_models::*;
// 消息区渲染的纯排版层（B1795831358336 Phase 2）：无状态纯函数，跨 `tui` 模块调用。
#[path = "tui/render_text.rs"]
mod render_text;
use self::render_text::{
    blank, blank_rail, faint, hairline, ink, ink_soft, is_markdown_heading_line, layout_input,
    layout_input_with_breaks, muted, pad_line_with_bg, push_blank, push_prefixed,
    push_prefixed_with_meta, push_user_block_with_meta, push_wrapped, RenderedLines,
    tool_line_spans, wrap_line, CARET, GLYPH_DONE, GLYPH_FAIL, GLYPH_RUNNING,
};
// 滚动几何与状态动效字形（B1795831358336 Phase 2）：无状态纯函数。
#[path = "tui/scroll_motion.rs"]
mod scroll_motion;
pub use self::scroll_motion::*;
use self::view_models::format_session_row_time;
pub use self::model_window_editor::ModelWindowEditState;
// 模型面板列表的唯一构建入口：窗口徽标 / 声明来源随行携带，
// 四个「打开或刷新面板」的路径共用它（各写一份就会有一半行缺字段）。
use self::model_window_editor::model_items_for_provider;

pub use protocol::*;

// ── 波次 43：宿主控制请求 → TUI 视图投影（真实运行时接线）─────────────────
//
// 这里的四个映射是整个「交互面板不再是死代码」的接缝：数据一律来自真实的
// 控制面快照（list_pending_asks）、todo 存储（todo_list）、goal 存储
// （active_goal_for_session / plan_list），而不是测试构造的假数据。

pub async fn perform_update_check() -> Result<UpdateCheckOutcome, String> {
    pony_agent_core::agent::updater::perform_release_check(env!("CARGO_PKG_VERSION")).await
}

/// 格式化面向用户的 /update 检查与升级反馈文案
pub fn format_update_feedback(outcome: &UpdateCheckOutcome) -> String {
    if outcome.has_update {
        let mut msg = format!(
            "✨ 发现新版本：v{}（当前版本：v{}）\n",
            outcome.latest_version, outcome.current_version
        );
        if let Some(notes) = &outcome.release_notes {
            let trimmed = notes.trim();
            if !trimmed.is_empty() {
                msg.push_str(&format!("\n📝 更新说明：\n{}\n", trimmed));
            }
        }
        if let Some(url) = &outcome.release_url {
            msg.push_str(&format!("\n🔗 发布页面：{}", url));
        }
        msg.push_str(
            "\n\n💡 升级指引：\n- 源码开发环境：git pull && npm run cli:build\n- 桌面端：在设置中点击「检查更新」并一键升级\n- 本机升级（CLI 二进制）：pony update",
        );
        msg
    } else {
        format!(
            "当前已是最新版本（v{}），无需升级。",
            outcome.current_version
        )
    }
}


/// 契约 F-D：终端恢复的 RAII 守卫。
///
/// 为什么需要它：`enable_raw_mode()` 之后的任何失败/panic（`execute!` 失败、`Terminal::new()`
/// 失败、`build_control_plane` panic、`?` 提前返回）都会把用户终端留在 raw + 备用屏状态。
/// 守卫在 raw mode 生效后**立刻**建立，作用域覆盖整个运行期：正常退出走显式 `restore()`，
/// 异常路径由 `Drop` 兜底。
pub struct TerminalGuard {
    restore: Option<Box<dyn FnMut()>>,
}

impl TerminalGuard {
    /// 接受任意 `FnMut() + 'static` 恢复闭包。
    ///
    /// 用泛型参数而非 `Box<dyn FnMut()>`：调用点既能直接传闭包
    /// （`TerminalGuard::new(move || …)`），也能传已装箱的 `Box<dyn FnMut()>`，
    /// 内部统一装箱存储，调用方无需关心间接层。
    pub fn new(restore: impl FnMut() + 'static) -> Self {
        Self {
            restore: Some(Box::new(restore)),
        }
    }

    /// 执行终端恢复。**幂等**：闭包只会被执行一次，重复调用静默 no-op。
    ///
    /// 恢复闭包**永不把 panic 传播出去**：在 `Drop`（尤其是 unwind 期间）再 panic 会直接
    /// abort 进程并把终端留在 raw 态，这比丢一条诊断更糟。故这里捕获并写 stderr
    /// （stderr 已被 dup2 到 `~/.pony-agent/tui-logs/tui-runtime.log`）。
    pub fn restore(&mut self) {
        if let Some(mut restore) = self.restore.take() {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| restore()));
            if outcome.is_err() {
                eprintln!(
                    "[pony-tui] terminal restore closure panicked; swallowed to keep Drop panic-free"
                );
            }
        }
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        self.restore();
    }
}



/// 契约 F-G + 跨会话隔离：goal 自动续轮的取消令牌（**按会话分区**）。
///
/// 旧实现是进程级 `Arc<AtomicBool>`：任何会话的新消息都会 `reset()`，于是用户切到 B 会话
/// 并发一句话之后，A 会话仍在跑的续轮循环被**重新武装**，继续把 A 的目标跑进 B 的界面
/// （跨会话串话的根因之一）。现在取消/重置都以 session id 为键：
/// - `cancel_for`：只停该会话的续轮（Esc 停当前会话；切走会话时停**旧会话**）；
/// - `reset_for`：只重新武装该会话（新用户消息 = 该会话自己的新取消周期）；
/// - `is_cancelled_for`：续轮边界判据。
///
/// 用共享容器而非 channel：Esc 在 UI 线程置位、续轮循环在 turn 线程读取，
/// 语义只要求「下一轮开始前看到」，不需要排队。
#[derive(Clone, Debug, Default)]
pub struct GoalRoundCancelToken {
    cancelled: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
}

impl GoalRoundCancelToken {
    pub fn new() -> Self {
        Self {
            cancelled: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
        }
    }

    /// 请求取消**指定会话**：下一次轮次边界生效（已在跑的那一轮由 `stop_turn` 中止）。
    pub fn cancel_for(&self, session_id: &str) {
        let session = session_id.trim();
        if session.is_empty() {
            return;
        }
        self.cancelled
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(session.to_string());
    }

    /// 重新武装**指定会话**（该会话的新一轮用户消息提交时调用）。
    pub fn reset_for(&self, session_id: &str) {
        self.cancelled
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(session_id.trim());
    }

    /// 该会话是否已被请求取消续轮。
    pub fn is_cancelled_for(&self, session_id: &str) -> bool {
        let session = session_id.trim();
        if session.is_empty() {
            // 无会话事实 ⇒ 视为已取消（fail-closed：绝不因「不知道自己是谁」而继续续轮）。
            return true;
        }
        self.cancelled
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(session)
    }
}

/// 契约 F-G：goal 自动续轮的轮次边界判定（纯函数，可单测）。
///
/// `cancelled`（用户已按 Esc）或已用满预算（`consecutive >= max`）都必须中止下一轮。
pub fn should_abort_goal_rounds(cancelled: bool, consecutive: u32, max: u32) -> bool {
    cancelled || consecutive >= max
}

/// 契约 F-G3：会话里仍有**待作答**的 Ask / 审批请求时，goal 续轮必须让位给人。
///
/// 为什么必须停：续轮会立刻开新 turn（携带宿主续轮文案），而新一轮入口会按「对话顺序」
/// 把旧提问判为过期——挂在 Ask 上等待人类输入的模型因此永远收不到答案，只能重复提问
/// （实测 16 轮自转、17 条 Ask 连续 superseded）。
pub fn goal_rounds_must_yield_to_pending_requests(
    pending_asks: usize,
    pending_approvals: usize,
) -> bool {
    pending_asks > 0 || pending_approvals > 0
}

/// 契约 P-1：解析「当前生效 provider id」的优先级（纯函数，可单测）。
///
/// 顺序：`state_id` 命中注册表 → 注册表选中项命中 → 注册表首个 provider → `None`。
/// 为什么 state 优先：`/provider` 切换是用户显式动作，内存里的 `current_provider_id` 若不优先，
/// 界面报"已切换"而发送仍走注册表旧值时就是**假成功**（本波 BLOCKING 项）。
pub fn pick_active_provider_id(
    state_id: Option<&str>,
    registry_selected: Option<&str>,
    provider_ids: &[&str],
) -> Option<String> {
    if let Some(id) = state_id {
        if provider_ids.contains(&id) {
            return Some(id.to_string());
        }
    }
    if let Some(id) = registry_selected {
        if provider_ids.contains(&id) {
            return Some(id.to_string());
        }
    }
    provider_ids.first().map(|id| (*id).to_string())
}



/// 契约 P-5：一次性状态提示的存活时长（毫秒）。
pub const STATUS_NOTICE_TTL_MS: u64 = 4_000;

/// C23：队列反馈（`queue_notice`）在指标行的存活时长（毫秒）。
///
/// 到期后指示行回落到「排队 N 条 · 本轮结束后自动发送」，避免短时反馈长期顶替队列计数。
pub const QUEUE_NOTICE_TTL_MS: u64 = 5_000;

/// wave-63 §T3：stopping 期间按键的状态提示文案。
///
/// 必须走 `status_text` / `status_word` 通道（流式期唯一可见的状态位），
/// **不得**改用 `status_notice`（流式期被 `should_render_status_notice` 抑制，等于静默吞）。
pub const STOPPING_KEY_HINT: &str = "已请求停止，等待安全收口…";

/// wave-60 §C8：当前墙钟毫秒（供 `StopSequenceState::press` 注入；纯读数，无副作用）。
pub fn now_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// wave-60 §C8：生成本次按键的停止身份，并维护「generation 代次」。
///
/// 口径：`turn_id` 变化（新一轮 / 轮次收口）⇒ generation 自增 ⇒ 旧上膛失效；
/// 同一 turn_id 的连续按键保持同一 generation，双击判定才可能命中。
pub fn next_stop_identity(
    generation: &mut u64,
    current_turn: &mut Option<String>,
    session_id: &str,
    turn_id: Option<&str>,
) -> StopIdentity {
    let turn = turn_id.unwrap_or("").to_string();
    if current_turn.as_deref() != Some(turn.as_str()) {
        *generation = (*generation).wrapping_add(1);
        *current_turn = Some(turn.clone());
    }
    StopIdentity {
        session_id: Some(session_id.to_string()),
        turn_id: turn,
        generation: *generation,
    }
}

/// 契约 P-5：状态提示是否应当渲染（纯函数）。
///
/// 流式期让位给进度短语（思考中/生成中/执行中），非流式期在 TTL 内显示一次性提示。
pub fn should_render_status_notice(is_streaming: bool, age_ms: u64, ttl_ms: u64) -> bool {
    !is_streaming && age_ms < ttl_ms
}

/// 契约 F-N：计划模式横幅（诚实措辞）。
///
/// `/plan` 只是界面提示，**不限制工具执行**；旧文案容易让人误以为进入只读模式。
pub fn plan_mode_banner(active: bool) -> Option<&'static str> {
    if active {
        Some("计划模式 · 仅界面提示，不限制工具执行")
    } else {
        None
    }
}

/// 契约 F-M：Ask 提交判定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AskSubmitVerdict {
    Submit,
    Reject(&'static str),
}

/// 契约 F-M：Ask 提交判定（纯函数）。
///
/// 自由输入非空白 ⇒ 直接可提交（无选项的问题只有这一条路）；
/// 否则必须有选项且已选中一项才可提交 —— 任何「空白提交」都必须被拒绝并给出可读理由，
/// 而不是靠伪造的「确认/取消」两项让一次 Enter 蒙混过关。
pub fn ask_submit_verdict(
    has_options: bool,
    selected: Option<usize>,
    typed: &str,
) -> AskSubmitVerdict {
    if !typed.trim().is_empty() {
        return AskSubmitVerdict::Submit;
    }
    if !has_options {
        return AskSubmitVerdict::Reject("请输入回答后再提交（该问题没有可选项）");
    }
    match selected {
        Some(_) => AskSubmitVerdict::Submit,
        None => AskSubmitVerdict::Reject("请选择一个选项，或输入自定义回答后再提交"),
    }
}

/// 兼容兜底文案：**句柄种类未知**时对「请求已不在待决集合」的中性描述。
///
/// ADR 0074 / DSH 对齐：Ask 没有墙钟失效语义，因此这里**不得**再断言「失效」——
/// 具体原因由 [`ask_settled_notice`] 按宿主真实生命周期给出；本常量只覆盖「不知道原因」的
/// 兼容路径（审批另有 [`APPROVAL_STALE_NOTICE`]）。
pub const ASK_STALE_NOTICE: &str = "该提问已收口，已同步最新状态";

/// Ask 收口文案（按宿主**真实生命周期**分派，单一真源）。
pub const ASK_SETTLED_ANSWERED_NOTICE: &str = "该提问已完成作答，已同步最新状态";
pub const ASK_SETTLED_CANCELLED_NOTICE: &str = "该提问已忽略，已同步最新状态";
pub const ASK_SETTLED_SUPERSEDED_NOTICE: &str = "该提问已被新对话取代，已同步最新状态";
pub const ASK_SETTLED_ORPHANED_NOTICE: &str = "该提问所属会话已归档，已同步最新状态";

/// 宿主真值显示**仍待作答**时的文案：用于「CAS 冲突但记录还是 Pending」的对账场景
/// （例如另一终端刚改过版本），此时面板保留，文案不得宣称已收口。
pub const ASK_STILL_PENDING_NOTICE: &str = "该提问仍在等待作答，已同步最新状态";

/// 生命周期读取失败（本地库 IO / 锁异常）时的状态行提示：**面板保持**，等下一次同步重试。
pub const ASK_LIFECYCLE_READ_FAILED_NOTICE: &str =
    "提问状态读取失败，面板保持（详情见 tui-runtime.log）";

/// 按宿主真实生命周期挑「已收口」文案（纯函数）。
///
/// 为什么不能靠错误散文猜：`ask_state_conflict: Ask `x` is Answered, not Pending` 这类宿主串
/// 大小写/措辞随实现漂移，一处 `contains` 对不上就会把「已作答」误报成「失效」。真值只有
/// 持久化层的那一个 `state`。
pub fn ask_settled_notice(lifecycle: Option<AskLifecycleState>) -> &'static str {
    match lifecycle {
        Some(AskLifecycleState::Answered) => ASK_SETTLED_ANSWERED_NOTICE,
        Some(AskLifecycleState::Cancelled) => ASK_SETTLED_CANCELLED_NOTICE,
        Some(AskLifecycleState::Superseded) => ASK_SETTLED_SUPERSEDED_NOTICE,
        Some(AskLifecycleState::Orphaned) => ASK_SETTLED_ORPHANED_NOTICE,
        // `Pending`（对账窗口内仍待作答）与 `None`（记录不可得/GC）都不宣称「已收口」。
        Some(AskLifecycleState::Pending) => ASK_STILL_PENDING_NOTICE,
        None => ASK_STALE_NOTICE,
    }
}

/// wave-65 R3（F3）：**审批**失效（过期 / 被宿主收口 / 已不可 CAS）的专属文案。
///
/// 为什么不能复用 [`ASK_STALE_NOTICE`]：审批不是「提问已失效」—— 它意味着**本轮不会自动继续**，
/// 用户必须重新发起该操作。复用 Ask 文案会让用户以为「还有后续、等着就行」，于是干等一个
/// 永远不会到来的续轮。
pub const APPROVAL_STALE_NOTICE: &str = "该审批已过期，本轮不会自动继续；请重新发起该操作";

/// 控制请求失效时按**句柄种类**选择文案（审批 / 提问各自一句，R3 之后不再互相顶替）。
pub fn stale_pending_notice(handle: Option<&PendingUiRequest>) -> &'static str {
    match handle {
        Some(handle) if handle.is_approval => APPROVAL_STALE_NOTICE,
        _ => ASK_STALE_NOTICE,
    }
}

/// 未决快照里是否仍包含该 `request_id`。
///
/// 生命周期判定的**唯一真值**：宿主列表只列 `Pending`，因此「不在列表里」即意味着
/// 已被作答/忽略/取代/归档 —— 客户端据此收面板，而不是拿本地时钟猜。
pub fn snapshot_contains_request(items: &[serde_json::Value], request_id: &str) -> bool {
    items.iter().any(|item| {
        item.get("requestId").and_then(|value| value.as_str()) == Some(request_id)
    })
}

/// 已开的面板是否必须收口：句柄还在，但请求已不在未决快照里。
///
/// 这是取代原「本地 TTL 守卫」的生命周期判据（契约 §6.4：新消息 ⇒ `Superseded` ⇒
/// 旧面板必须消失）。反向不成立：句柄为 `None` 时本函数恒 `false`（没面板可收）。
pub fn pending_panel_should_close(
    items: &[serde_json::Value],
    handle: Option<&PendingUiRequest>,
) -> bool {
    match handle {
        Some(handle) => !snapshot_contains_request(items, &handle.request_id),
        None => false,
    }
}

/// 判断宿主错误串是否属于「控制请求已不可消费」家族（与 `ponysentry` 的证据过滤表同源）。
pub fn is_stale_control_request_error(message: &str) -> bool {
    let msg = message.to_lowercase();
    // 持久化 CAS 的稳定错误码（契约 §4）是**唯一**可归因面：只认码，不认英文散文。
    if STALE_CONTROL_REQUEST_CODES
        .iter()
        .any(|code| msg.contains(code))
    {
        return true;
    }
    // 兼容期：dispatcher 时代的自由文案（旧宿主）。
    msg.contains("cannot be consumed")
        || msg.contains("stale mutation rejected")
        || msg.contains("unknown control request")
        || msg.contains("cannot resume")
}

/// 持久化 CAS 家族的稳定错误码（与桌面端 `ASK_STALE_ERROR_CODES` 同集合）。
///
/// 五码全部是**终态冲突/作用域缺失**：重试永远不会成功，因此一律转成统一中文失效文案，
/// 不得落到「请重试」分支（那会让用户对着一个已经终结的提问反复点）。
pub const STALE_CONTROL_REQUEST_CODES: [&str; 5] = [
    "ask_state_conflict",
    "ask_version_mismatch",
    "ask_not_found",
    "ask_nonce_mismatch",
    "ask_scope_required",
];

/// 契约 F-L：网关地址的用户可见展示（**必须剥离凭据**）。
///
/// 只保留 `scheme://host[:port]/path`：userinfo（`user:pass@`）、query（`?key=sk-…`）、
/// fragment 全部丢弃，避免密钥/账号出现在屏幕与截图证据里。无 scheme 时走保守清洗分支
/// （剥 `user[:pass]@` 与 `?`/`#` 之后的部分），空串返回空串，任何输入都不 panic。
/// 超过 48 字符按**字符**省略（尾部 `…`，总长 ≤ 48）。
pub fn gateway_display(url: &str) -> String {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let sanitized = match url::Url::parse(trimmed) {
        Ok(parsed) => {
            let host = parsed.host_str().unwrap_or("");
            if host.is_empty() {
                // 非分层 URL（如 `mailto:`）：无可展示的 host，直接不给。
                return String::new();
            }
            let mut out = format!("{}://{}", parsed.scheme(), host);
            if let Some(port) = parsed.port() {
                out.push(':');
                out.push_str(&port.to_string());
            }
            let path = parsed.path();
            if !path.is_empty() && path != "/" {
                out.push_str(path);
            }
            out
        }
        Err(_) => {
            // 无 scheme / 不可解析：保守清洗 —— 丢弃 query 与 fragment，再剥凭据前缀。
            let without_query = trimmed
                .split(['?', '#'])
                .next()
                .unwrap_or("")
                .trim();
            match without_query.rsplit_once('@') {
                Some((_, host_and_path)) => host_and_path.to_string(),
                None => without_query.to_string(),
            }
        }
    };
    gateway_display_ellipsize(&sanitized, 48)
}

/// 按**字符**省略：总长 ≤ `max`（含尾部 `…`）。
fn gateway_display_ellipsize(text: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max - 1).collect();
    out.push('…');
    out
}

pub const REASONING_EFFORT_OPTIONS: &[(Option<ProviderReasoningEffort>, &str, &str)] = &[
    (None, "默认 (Default)", "遵循模型默认"),
    (Some(ProviderReasoningEffort::Low), "低 · low", "轻量思考，快速响应"),
    (Some(ProviderReasoningEffort::Medium), "中 · medium", "平衡思考深度与耗时"),
    (Some(ProviderReasoningEffort::High), "高 · high", "深度思考，适合复杂逻辑"),
    (Some(ProviderReasoningEffort::Max), "极高 · max", "最大推理深度"),
];

// ── 鼠标选择与复制契约模型 ───────────────────────────────────────────────────




#[path = "tui/theme.rs"]
pub mod theme;

/// 左右统一沟槽宽度（视觉留白，禁止内容贴边）。
mod render;
pub use self::render::*;

mod ask_panel;
pub use self::ask_panel::*;


/// wave-34：非交互 CLI 入口。
#[derive(Debug)]
pub enum CliAction {
    RunTui,
    /// `pony resume [<session-id>]`：恢复指定会话；`None` = 恢复最近一次会话。
    ResumeTui(Option<String>),
    Version,
    Help,
    Doctor,
    /// `pony update [--check] [--force] [--pin <ver>] [--json]`（wave-67 CLI 自更新）。
    ///
    /// `check` = 只检查不安装；`force` = 允许降级/同版本重装；`pin` = 指定版本；
    /// `json` = stdout 只输出一行 JSON 收据。
    Update {
        check: bool,
        force: bool,
        pin: Option<String>,
        json: bool,
    },
    /// `pony update --help`：打印自更新子命令的说明后退出（0）。
    UpdateHelp,
    DemoAskUser,
    Invalid(String),
}

pub fn parse_cli_action(args: &[String]) -> CliAction {
    match args.iter().next() {
        None => CliAction::RunTui,
        Some(a) if a == "resume" => match args.get(1) {
            None => CliAction::ResumeTui(None),
            // 第二个位置参数必须是会话 id；`-` 开头说明用户把别的选项拼错了，直接报错，
            // 避免把 `pony resume --foo` 当成「恢复名为 --foo 的会话」。
            Some(id) if id.starts_with('-') => CliAction::Invalid(id.clone()),
            Some(id) => CliAction::ResumeTui(Some(id.clone())),
        },
        // `pony update`：自更新子命令。未知选项与 `--pin` 缺值一律走 Invalid（退出码 2），
        // 且在消息里自带本子命令的取值口径，避免用户只看到通用 usage 无从下手。
        Some(a) if a == "update" => {
            let mut check = false;
            let mut force = false;
            let mut json = false;
            let mut pin: Option<String> = None;
            let mut rest = args.iter().skip(1);
            while let Some(flag) = rest.next() {
                match flag.as_str() {
                    // 子命令级帮助：不进 TUI、不触发下载，直接给本子命令的口径与退出码。
                    "--help" | "-h" => return CliAction::UpdateHelp,
                    "--check" => check = true,
                    "--force" => force = true,
                    "--json" => json = true,
                    "--pin" => match rest.next() {
                        Some(version) if !version.is_empty() && !version.starts_with('-') => {
                            pin = Some(version.clone());
                        }
                        _ => {
                            return CliAction::Invalid(
                                "--pin（缺少版本号，用法 pony update --pin <ver>）".to_string(),
                            )
                        }
                    },
                    other => {
                        return CliAction::Invalid(format!(
                            "{other}（pony update 仅支持 --check / --force / --pin <ver> / --json）"
                        ))
                    }
                }
            }
            CliAction::Update {
                check,
                force,
                pin,
                json,
            }
        }
        Some(a) if a == "--version" || a == "-V" => CliAction::Version,
        Some(a) if a == "--help" || a == "-h" => CliAction::Help,
        Some(a) if a == "--doctor" => CliAction::Doctor,
        Some(a) if a == "--demo-ask-user" => CliAction::DemoAskUser,
        Some(a) if a.starts_with('-') => CliAction::Invalid(a.clone()),
        Some(_) => CliAction::RunTui,
    }
}

/// `pony resume [<id>]` 的解析结果。
pub struct ResumeTarget {
    pub session_id: String,
    /// 该会话是否已有持久化记录（否则只是「沿用这个 id 开新会话」）。
    pub existed: bool,
}

/// `pony resume [<id>]` 的目标解析：`None` 取最近会话；显式 id 一律接受。
///
/// 为什么显式 id 不做「必须存在」校验：退出提示里的 id 是复制粘贴来的，若用户当前会话
/// 还没产生任何轮次（未落库），严格校验会让提示变成假承诺。这里改为「存在就恢复历史、
/// 不存在就以该 id 开新会话」，并在 TUI 内给出可见说明。
fn resolve_resume_target(requested: Option<&str>) -> Result<ResumeTarget, String> {
    // P1 启动提速：这里只做**一次廉价 meta 查询**（单条只读 SELECT），不做整库装载。
    // 全量装载（日志 fold / 索引投影补全 / 自愈）留给控制面的唯一一次 `SessionStore::new()`；
    // 否则进 TUI 前会把同一份库完整读两遍（生产库 1.2GB 时这是启动卡顿主因）。
    let (session_id, existed) =
        pony_agent_core::agent::session::resolve_resume_target(requested)?;
    Ok(ResumeTarget { session_id, existed })
}
// W3b：主会话 id 判定统一走 `pony_agent_core::agent::session::is_main_session_id`
// （队友/子代理会话只经 `/agents` 进入，不混入 `/resume` 默认列表）。



fn cli_version_string() -> String {
    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "<unknown>".to_string());
    format!(
        "pony {} · {}-{}\nbinary: {}",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        exe
    )
}

fn cli_help_string() -> String {
    format!(
        "pony {} — 交互式 TUI Agent\n\n\
用法: pony [选项]\n       pony resume [<session-id>]   恢复会话（缺省 = 最近一次）\n       pony update [选项]          升级本机 pony 二进制到最新 CLI 版本（详见 `pony update --help`）\n\n\
选项:\n  --version, -V   显示版本与二进制路径后退出\n  --help, -h      显示本帮助后退出\n  --doctor        终端环境自检（TTY/颜色/尺寸/locale/日志目录/PATH 冲突）\n\n\
退出 TUI 后会打印 `pony resume <session-id>`，复制即可以同一会话继续。\n\n\
交互键位:\n  Enter           发送输入\n  Shift+Enter     输入内换行（Alt+Enter / Ctrl+J 同为换行）\n  /               命令前缀（/help /clear /quit /exit 等）\n  Esc             清空输入 / 中断弹窗\n  Ctrl-C          退出 TUI\n  F2              切换鼠标捕获（默认开；关闭后可用鼠标选择文本）\n  ↑ / ↓           历史翻页\n  PageUp/PageDown 消息滚动\n",
        env!("CARGO_PKG_VERSION")
    )
}

/// `pony update --help` 的说明（取值口径、退出码与全部 PONY_UPDATE_* 环境变量）。
fn update_help_string() -> String {
    format!(
        "pony update {} — 把本机 pony 二进制升级到最新 CLI 版本\n\n\
用法: pony update [选项]\n\n\
选项:\n  --check                只检查是否有更新，不下载、不安装\n  --force                允许降级 / 同版本重装（默认拒绝降级）；版本相同但本机内容与官方件不同时，也要给 --force 才会覆盖\n  --pin <版本>           指定目标 CLI 版本（core 版本线，如 0.1.157；降级需同时给 --force）\n  --json                 stdout 只输出一行 JSON 收据（日志一律走 stderr）\n  --help, -h             显示本帮助后退出\n\n\
退出码: 0 成功（含「已是最新」）· 1 校验失败（sha256 / 回验 / 回验超时）· 2 用法错误（含拒绝降级）\n        3 网络 / HTTP / 清单 / 无可用平台资产 · 4 安装失败（目标不可写 / 并发锁 / rename 失败）\n\n\
环境变量（非法值一律回退默认）:\n  PONY_UPDATE_API_BASE               默认 https://api.github.com\n  PONY_UPDATE_REPO                   默认 lanhui100/pony-agent\n  PONY_UPDATE_MANIFEST_URL           指定清单地址（镜像/测试；http 需同时设 ALLOW_INSECURE）\n  PONY_UPDATE_ALLOW_INSECURE=1       仅与 MANIFEST_URL 同时设置时放开 http/localhost\n  PONY_UPDATE_DOWNLOAD_BUDGET_SECS   制品下载预算，默认 300，范围 1..=1800\n  PONY_UPDATE_INSTALL_PATH           指定安装目标（测试/CI 用；默认当前可执行文件）\n\n\
完整性: 强制校验清单 sha256 与字节数，失败不触碰现有二进制；安装后跑新二进制 --version 回验（10s 超时即回滚）。\n\
平台: 当前仅发布 linux-x86_64；Windows 运行中 exe 无法替换，请用桌面端安装包。",
        env!("CARGO_PKG_VERSION")
    )
}

fn run_doctor() -> i32 {
    let mut fail = 0usize;

    // a) TTY：stdin 必须是 TTY（TUI 读取键盘）；stdout 允许被重定向（便于把报告存档/管道断言）。
    let in_tty = std::io::stdin().is_terminal();
    let out_tty = std::io::stdout().is_terminal();
    match (in_tty, out_tty) {
        (true, true) => println!("[ok] stdio: stdin=TTY stdout=TTY · 交互终端就绪"),
        (true, false) => println!("[warn] stdio: stdout 已重定向 · 报告可正常输出，TUI 内仍使用真实终端"),
        (false, _) => {
            fail += 1;
            println!("[fail] stdio: stdin 非交互终端（TUI 需要 TTY；CLI 场景可用 ponycli）");
        }
    }

    // b) 颜色环境
    let term = std::env::var("TERM").unwrap_or_default();
    let colorterm = std::env::var("COLORTERM").unwrap_or_default();
    let nocolor = std::env::var("NO_COLOR").unwrap_or_default();
    if term.is_empty() {
        println!("[warn] TERM: <unset> · 真彩色可能降级");
    } else {
        println!("[ok] TERM: {term}");
    }
    if colorterm.contains("truecolor") || colorterm.contains("24bit") {
        println!("[ok] COLORTERM: {colorterm} · 真彩色可用");
    } else {
        let shown = if colorterm.is_empty() { "<unset>" } else { &colorterm };
        println!("[warn] COLORTERM: {shown} · 未启用 truecolor");
    }
    if nocolor.is_empty() {
        println!("[ok] NO_COLOR: <unset> · 颜色输出未被禁用");
    } else {
        println!("[warn] NO_COLOR: {nocolor} · 颜色输出被禁用");
    }

    // c) 终端尺寸
    match crossterm::terminal::size() {
        Ok((w, h)) if w >= 8 && h >= 24 => println!("[ok] size: {w}x{h} · ≥24 行 × 8 列"),
        Ok((w, h)) => {
            fail += 1;
            println!("[fail] size: {w}x{h} · 低于最低要求 24 行 × 8 列，界面将错乱");
        }
        Err(e) => {
            fail += 1;
            println!("[fail] size: <n/a> · 无法读取终端尺寸: {e}");
        }
    }

    // d) locale UTF-8
    let mut utf8_ok = false;
    let mut seen = String::new();
    for v in ["LC_ALL", "LC_CTYPE", "LANG"] {
        if let Ok(val) = std::env::var(v) {
            if !val.is_empty() {
                seen.push_str(&format!("{v}={val} "));
                let lower = val.to_lowercase();
                if lower.contains("utf-8") || lower.contains("utf8") {
                    utf8_ok = true;
                }
            }
        }
    }
    let seen = seen.trim().to_string();
    if utf8_ok {
        println!("[ok] locale: {seen} · UTF-8 就绪");
    } else if seen.is_empty() {
        println!("[warn] locale: <unset> · LC_ALL/LC_CTYPE/LANG 未设置，中文/CJK 可能错位");
    } else {
        println!("[warn] locale: {seen} · 非 UTF-8 locale，中文/CJK 可能错位");
    }

    // e) tui-logs 可写
    let log_dir = dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".pony-agent")
        .join("tui-logs");
    if std::fs::create_dir_all(&log_dir).is_ok() {
        let probe = log_dir.join(".doctor-probe");
        match std::fs::write(&probe, b"ok") {
            Ok(_) => {
                let _ = std::fs::remove_file(&probe);
                println!("[ok] tui-logs: {} · 可写", log_dir.display());
            }
            Err(e) => {
                fail += 1;
                println!("[fail] tui-logs: {} · 不可写: {e}", log_dir.display());
            }
        }
    } else {
        fail += 1;
        println!("[fail] tui-logs: {} · 无法创建目录", log_dir.display());
    }

    // f) PATH 冲突：按 canonicalize 去重（同一 realpath 只列一条），且仅列「与当前 exe 不同」者。
    let exe_self = std::env::current_exe().ok().and_then(|p| std::fs::canonicalize(p).ok());
    let mut conflicts: Vec<PathBuf> = Vec::new();
    let mut seen_canon: Vec<PathBuf> = Vec::new();
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join("pony");
            if !cand.is_file() {
                continue;
            }
            let canon = std::fs::canonicalize(&cand).unwrap_or_else(|_| cand.clone());
            if Some(&canon) == exe_self.as_ref() || seen_canon.contains(&canon) {
                continue;
            }
            seen_canon.push(canon);
            conflicts.push(cand);
        }
    }
    if conflicts.is_empty() {
        println!("[ok] PATH: 无 pony 冲突");
    } else {
        let list = conflicts.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(" ");
        println!("[warn] PATH: {list} · PATH 冲突：SSH 下可能调到其它 pony 二进制");
    }

    if fail == 0 { 0 } else { 1 }
}

/// 可观测性引导（Wave-5 P0 修复：CLI/TUI 交付形态此前**完全没有** tracing 与 issue 引导）。
///
/// 契约：
/// - 装配 panic hook（崩溃上报 PonySentry）与 OTel provider（trace 导出）；
/// - 配置解析与 Tauri 侧**同一套语义**：settings 持久化 > 环境变量 > 内置公网默认端点；
/// - **上报门禁默认关闭**（`agentTraceReporting` 缺省 `false`），需用户在设置里显式开启
///   （写入 `~/.config/pony-agent/settings.json`）才会产生 span 与导出；关闭态零 span 零 egress；
/// - 失败只降级为 `log_json("warn", ...)`：绝不 panic、绝不阻塞启动（trace 不可用不阻断业务）。
///
/// 日志落盘路径取 `otel::log::bin_log_file_path()` 单源（轮转 512KiB / 降级 / 脱敏同样复用
/// `otel::log` 既有实现），本文件不再自持一份路径规则。
struct ObservabilityBootstrap;

impl ObservabilityBootstrap {
    fn install() -> Self {
        pony_agent_core::agent::ponysentry::install_panic_hook();
        // Wave-5 P0-A：日志落盘（复用 otel::log 的 512KiB 轮转 / 降级 / 脱敏实现，不另写一套）。
        if let Some(log_path) = pony_agent_core::agent::otel::log::bin_log_file_path() {
            pony_agent_core::agent::otel::log::set_log_file_path(log_path);
        }
        // Wave-5 P0-B：仅 CLI/TUI 打开 core 侧 turn 失败上报（桌面端由前端 `TurnExecutionFailed`
        // 上报，保持关闭以避免重复 issue）。
        pony_agent_core::agent::ponysentry::enable_turn_failure_capture(true);

        // settings 优先（与 `src-tauri` 的 `load_app_settings` 等价的双路径同步）。
        let settings = pony_agent_core::agent::app_settings::AppSettingsStore::new().load_view();
        pony_agent_core::agent::otel::set_agent_trace_reporting(settings.agent_trace_reporting);
        pony_agent_core::agent::cost::set_budget_usd(settings.cost_budget_usd);
        // Wave-7：用量治理策略（None ⇒ 默认：enforcement=false，软告警不阻断）。
        pony_agent_core::agent::usage_governance::set_policy(
            settings.usage_governance_policy.clone(),
        );

        let snapshot = settings.otel_settings_snapshot();
        if let Err(err) = pony_agent_core::agent::otel::init(
            pony_agent_core::agent::otel::OtelConfig::from_settings(Some(&snapshot)),
        ) {
            pony_agent_core::agent::otel::log::log_json(
                "warn",
                &format!("otel 装配失败，trace 上报已禁用：{err}"),
                None,
            );
        }
        // PonySentry 凭据分发（settings > env > 构建期 option_env! > 缺省）。
        // 无 token ⇒ fail-closed 零 egress；token 不进任何日志/Debug。
        // 历史缺口：CLI/TUI 只有构建期烧录通道，桌面端之外的形态一条 issue 都发不出去。
        let ponysentry_settings = settings.ponysentry_settings_snapshot();
        pony_agent_core::agent::ponysentry::init_from_settings(Some(&ponysentry_settings));
        Self
    }
}

impl Drop for ObservabilityBootstrap {
    /// 退出清理（正常 return / 主循环结束 / Ctrl-C 交由 TUI 循环返回后）：先有界 flush，
    /// 再有界 shutdown（各 1000ms，合计 ≤3000ms，幂等，不因网络悬挂卡死退出）。
    fn drop(&mut self) {
        // 先排空 issue 上报队列（有界 1500ms，避免 `--prompt` 这类「报错即退出」丢 issue），
        // 再有界 flush 未到调度周期的尾批 span（r2-dim1 F1），最后关闭 OTel provider。
        pony_agent_core::agent::ponysentry::flush();
        pony_agent_core::agent::otel::flush_on_exit("tui-drop");
        pony_agent_core::agent::otel::shutdown();
    }
}

/// `pony update` 的执行入口（wave-67 协议空桩，实现由 Executor 按契约矩阵 C2 填充）。
///
/// 语义：发现 → 下载 → 校验 sha256 → 原子安装 → 回验（新二进制 `--version` 必须等于
/// 清单版本）；`check` 只检查不安装、`force` 允许降级/重装、`pin` 指定版本、`json` 时
/// stdout 只输出一行 JSON 收据。
///
/// 返回进程退出码：0 成功（含「已是最新」）/ 1 校验失败 / 2 用法错误 / 3 网络·HTTP·清单失败 /
/// 4 安装失败。
///
/// 成功收据的渲染单点：三种状态（已安装 / 同号但内容不一致 / 已是最新或发现新版）只在这里
/// 出文案，`run_update_action` 只负责打印 —— 否则「同号不同内容」这条新判定无法被用例断言。
fn format_update_outcome(
    outcome: &pony_agent_core::agent::updater::UpdateOutcome,
    json: bool,
) -> String {
    if json {
        // `--json`：stdout 只出一行收据（阶段日志一律走 stderr）。
        return serde_json::json!({
            "ok": true,
            "previous": outcome.previous_version,
            "latest": outcome.latest_version,
            "updated": outcome.updated,
            "content_mismatch": outcome.content_mismatch,
            "path": outcome.install_path.display().to_string(),
            "sha256": outcome.sha256,
        })
        .to_string();
    }
    if outcome.updated {
        let short_sha: String = outcome.sha256.chars().take(12).collect();
        return format!(
            "已更新 pony: v{} → v{}，sha256={short_sha}…，路径 {}",
            outcome.previous_version,
            outcome.latest_version,
            outcome.install_path.display()
        );
    }
    if outcome.content_mismatch {
        // 版本同号 ≠ 同一份二进制：本地构建/补丁版、被手工替换过的二进制都同号。
        // 这里既不能报「已是最新」（谎报），也不自动覆盖（毁用户本机定制件）。
        return format!(
            "本机 v{} 与官方发布件内容不一致（本地构建/补丁版，或被替换过）：{}\n未自动覆盖；如需覆盖为官方发布件：pony update --force",
            outcome.latest_version,
            outcome.install_path.display()
        );
    }
    if is_newer_semver(&outcome.latest_version, &outcome.previous_version) {
        return format!(
            "发现新版本 v{}（当前 v{}），运行 pony update 安装",
            outcome.latest_version, outcome.previous_version
        );
    }
    format!("当前已是最新版本（v{}）", outcome.latest_version)
}

fn run_update_action(check: bool, force: bool, pin: Option<String>, json: bool) -> i32 {
    use pony_agent_core::agent::updater::{run_self_update, UpdateOptions};

    let options = UpdateOptions { check, force, pin };
    match run_self_update(&options) {
        Ok(outcome) => {
            println!("{}", format_update_outcome(&outcome, json));
            0
        }
        Err(error) => {
            // 所有错误面统一走 `UpdateError` 的文案与退出码（契约 C2：1/2/3/4）。
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "ok": false,
                        "error": {
                            "code": error.code(),
                            "message": error.user_message(),
                        },
                        "exit_code": error.exit_code(),
                    })
                );
            } else {
                eprintln!("pony update 失败：{}", error.user_message());
            }
            error.exit_code()
        }
    }
}

pub fn run_main() {
    // Wave-5 P0：可观测性引导（panic hook + OTel provider；失败只降级 warn，不阻塞启动）。
    let _observability = ObservabilityBootstrap::install();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let action = parse_cli_action(&args);
    // ADR 0107 §5 P1 取代 ADR 0106 的「单实例 fail-closed」：
    // 日常写不再抢 `<db>.lock`，多进程由 SQLite WAL 串行化，第二实例**正常可用**；
    // `<db>.lock` 现只服务破坏性维护（rebuild / migrate）。因此启动预检退役——若仍保留，
    // 它会在「另一个进程正在 rebuild」时误拒绝用户启动 TUI。
    // 退出提示的真实性（只承诺已落库会话）仍由 `persistence_status::session_persistence_evidence`
    // 在退出路径上保证。
    match action {
        CliAction::Version => {
            println!("{}", cli_version_string());
            std::process::exit(0);
        }
        CliAction::Help => {
            println!("{}", cli_help_string());
            std::process::exit(0);
        }
        CliAction::Doctor => {
            std::process::exit(run_doctor());
        }
        CliAction::UpdateHelp => {
            println!("{}", update_help_string());
            std::process::exit(0);
        }
        CliAction::Update {
            check,
            force,
            pin,
            json,
        } => {
            std::process::exit(run_update_action(check, force, pin, json));
        }
        CliAction::DemoAskUser => {
            let _guard = pony_agent_core::agent::runtime_helper::TestRuntimeGuard::new();
            if let Err(e) = run_tui_demo_ask() {
                eprintln!("TUI Error: {e}");
                // `process::exit` 不跑 Drop ⇒ 显式有界 flush + shutdown，保证末批 span 不丢。
                pony_agent_core::agent::otel::flush_on_exit("tui-error-exit");
                pony_agent_core::agent::otel::shutdown();
                std::process::exit(1);
            }
        }
        CliAction::ResumeTui(requested) => {
            // 目标解析必须在进入 raw mode 之前完成：空库/无参场景的错误要可见，而不是空屏。
            let resume_target = match resolve_resume_target(requested.as_deref()) {
                Ok(target) => target,
                Err(message) => {
                    eprintln!("pony resume: {message}");
                    std::process::exit(2);
                }
            };
            let _guard = pony_agent_core::agent::runtime_helper::TestRuntimeGuard::new();
            if let Err(e) = run_tui(Some(resume_target)) {
                eprintln!("TUI Error: {e}");
                // `process::exit` 不跑 Drop ⇒ 显式有界 flush + shutdown，保证末批 span 不丢。
                pony_agent_core::agent::otel::flush_on_exit("tui-resume-error");
                pony_agent_core::agent::otel::shutdown();
                std::process::exit(1);
            }
        }
        CliAction::Invalid(arg) => {
            eprintln!(
                "pony: 未知参数 {arg}\n用法: pony [--version | --help | --doctor | resume [<session-id>] | update [--check] [--force] [--pin <ver>] [--json]]"
            );
            std::process::exit(2);
        }
        CliAction::RunTui => {
            let _guard = pony_agent_core::agent::runtime_helper::TestRuntimeGuard::new();
            if let Err(e) = run_tui(None) {
                eprintln!("TUI Error: {e}");
                // `process::exit` 不跑 Drop ⇒ 显式有界 flush + shutdown，保证末批 span 不丢。
                pony_agent_core::agent::otel::flush_on_exit("tui-error-exit");
                pony_agent_core::agent::otel::shutdown();
                std::process::exit(1);
            }
        }
    }
}

#[cfg(test)]
#[cfg(test)]
#[path = "tui/tests/wave43_unit_tests.rs"]
mod wave43_unit_tests;

#[cfg(test)]
#[path = "tui/tests/composer_history_recall_tests.rs"]
mod composer_history_recall_tests;

/// 输入框多行导航：↑/↓ 跨行移动（首行 ↑ ⇒ 文字头部 / 尾行 ↓ ⇒ 文字末尾）+ 8 行显示上限。
#[cfg(test)]
#[path = "tui/tests/composer_multiline_nav_tests.rs"]
mod composer_multiline_nav_tests;

#[cfg(test)]
#[path = "tui/tests/io_hygiene_tests.rs"]
mod io_hygiene_tests;

#[cfg(test)]
#[path = "tui/tests/table_wiring_tests.rs"]
mod table_wiring_tests;

/// 宽松行距（`relaxed_spacing`）：正文行间呼吸 / 段间距 > 行距 / 代码块与列表豁免。
#[cfg(test)]
#[path = "tui/tests/relaxed_spacing_tests.rs"]
mod relaxed_spacing_tests;

/// wave-65 C4 单测：审批续轮文案与决策接缝（契约 §2 C4）。
///
/// 纪律：真实断言（非空 / 不等 / 具体返回）、不吞异常；「无待决句柄 ⇒ 不续轮」用**真实**
/// control plane 驱动（绝不 mock 出假的成功），且先把 HOME/XDG 重定向到临时沙箱，
/// 保证单测绝不读写用户的 `sessions.db` 与 `~/pony_agent`。
#[cfg(test)]
#[cfg(test)]
#[path = "tui/tests/wave65_approval_unit_tests.rs"]
mod wave65_approval_unit_tests;

/// wave-65 R2（F3）单测：审批计划纯函数 + 授权路径来源的严格性。
///
/// 覆盖契约 §2 C5「R2 增补」的两个单元判据：`approval_plan` 四分支（有 path/无 path × 批准/拒绝），
/// 以及「授权路径只取结构化 `options.path`、绝不回退 `callId`」这条假绿回归防线。
#[cfg(test)]
#[cfg(test)]
#[path = "tui/tests/wave65_r2_approval_plan_tests.rs"]
mod wave65_r2_approval_plan_tests;

/// F-12 冻结验收（B232）：审批续轮必须带回「被挂起回合的原用户指令」。
///
/// 契约：`.dev-team/contract-matrix-approval-resume-context.md` §2 C6/C7/C8。
/// 现场：`pa_01a1e905` 的 `turn-45f905c5` 挂起后，批准续轮请求里第二轮指令完全缺席。
#[cfg(test)]
#[path = "tui/tests/approval_resume_context_tests.rs"]
mod approval_resume_context_tests;


/// ADR 0113 单测：双击 Esc 上膛 + 撤回面板两段式按键裁决 + 菜单文案归约。
#[cfg(test)]
#[path = "tui/tests/rewind_tests.rs"]
mod rewind_tests;

/// 契约 F-D 单测：拼错的斜杠命令判定矩阵 + 拦截提示文案（不吞正文的反例同等锁定）。
#[cfg(test)]
#[path = "tui/tests/unknown_slash_command_tests.rs"]
mod unknown_slash_command_tests;

/// wave-65 R3（F3）单测：审批失效**不复用** Ask 文案。
#[cfg(test)]
#[cfg(test)]
#[path = "tui/tests/wave65_r3_approval_stale_notice_tests.rs"]
mod wave65_r3_approval_stale_notice_tests;

/// B189 复审修复：Ask 收口只认真实生命周期（终态分派 / Pending 保持 / 读失败保持）。
#[cfg(test)]
#[path = "tui/tests/ask_lifecycle_settle_tests.rs"]
mod ask_lifecycle_settle_tests;

/// W3b 单测：子会话导航纯函数 + 身份徽标的窄终端安全性。
#[cfg(test)]
#[cfg(test)]
#[path = "tui/tests/w3b_sub_session_tests.rs"]
mod w3b_sub_session_tests;

/// 上游瞬态错误终态呈现：文案不得自称「正在重试」，且必须被判为醒目 Error 级。
#[cfg(test)]
#[cfg(test)]
#[path = "tui/tests/transient_error_terminal_tests.rs"]
mod transient_error_terminal_tests;

/// 2026-11-14：上游重试进度的状态行呈现（真值来自 `agent::retry`）+ 终态错误单一可见面。
#[cfg(test)]
#[path = "tui/tests/provider_retry_status_tests.rs"]
mod provider_retry_status_tests;

/// 2026-11-16：正文末尾「进行中」状态行的可见性门（backlog:B197）。
#[cfg(test)]
#[path = "tui/tests/running_status_visibility_tests.rs"]
mod running_status_visibility_tests;

/// 2026-11-19：用户可见文案禁用技术词（backlog:B254 C5；Test Agent 冻结）。
#[cfg(test)]
#[path = "tui/tests/b254_plain_copy.rs"]
mod b254_plain_copy;

// ═════════════════════════════════════════════════════════════════════════════
// wave-67：`pony update` CLI 自更新验收测试（契约矩阵 C2 / C4 / C7；Test Agent 冻结）
//
// 分工：
// - 纯协议面（semver / 清单 / plan / sha256 / 原子安装）单测在
//   `pony_agent_core::agent::updater` 的 tests mod（lib 目标：`cargo test -p pony-agent-core --lib updater`）；
// - 本 mod 锁定 **CLI 解析**（C7 第 19/20 条）与 **整链路集成 + L2-AT 对抗注入**（第 8~18 条）：
//   后者经 `run_update_action` + `PONY_UPDATE_*` 逃生舱（MANIFEST_URL + ALLOW_INSECURE + INSTALL_PATH）
//   驱动真实 HTTP 下载/校验/原子安装，因此只存在于 bin 目标，运行方式：
//   `cargo test -p pony-agent-core --bin pony cli_self_update`。
//
// 平台门：自更新在 Windows 不受支持（C6-6：运行中 exe 无法被替换），本组用例以 `cfg(unix)` 编译期
// 裁剪（不是运行期 skip）。
// ═════════════════════════════════════════════════════════════════════════════
#[cfg(all(test, unix))]
#[cfg(test)]
#[path = "tui/tests/cli_self_update_tests.rs"]
mod cli_self_update_tests;

/// ADR 2026-11-27 单测：`/approve` 宿主盖章入口（Plan 模式方案审批的 TUI 侧唯一合法通道）。
///
/// 纪律：用**真实** `HostControlPlane` + 真实 `plan_mode` 注册表驱动（不 mock 成功），
/// 并先把 HOME/XDG 重定向到临时沙箱，保证单测不读写用户的 `sessions.db`。
#[cfg(test)]
#[path = "tui/tests/plan_approve_tests.rs"]
mod plan_approve_tests;
// B076: add /skill: recognition logic

/// Ctrl+G 目标面板 / Ctrl+H 快捷键帮助的**跨模块**不变量单测：
/// 新模式是否仍判为模态、清单 token 与判定函数是否一致、空态是否仍给 `/goal` 入口。
/// 各自模块内的单元测试留在 `tui/shortcuts.rs` / `tui/goal_panel.rs`，此处只锁缝合处。
#[cfg(test)]
#[path = "tui/tests/shortcuts_help_tests.rs"]
mod shortcuts_help_tests;

/// `/models` 面板 `w`：上下文窗口编辑器的验收测试（真实注册表 + 真实渲染）。
#[cfg(test)]
#[path = "tui/tests/model_window_editor_tests.rs"]
mod model_window_editor_tests;

/// B264/A4：`/resume` 行列宽守卫（`resume_row_line` 的 pad 算术；80/120 列两档必覆盖）。
#[cfg(test)]
#[path = "tui/tests/resume_row_layout_tests.rs"]
mod resume_row_layout_tests;

/// 轮末状态噪声回归：resume 误报旧失败（末条判据）+ 停止原因重复占两行（不写消息区）。
#[cfg(test)]
#[path = "tui/tests/turn_end_status_noise_tests.rs"]
mod turn_end_status_noise_tests;

/// Ctrl+T 任务抽屉表现层（2026-11-22 批次 A）：页签空态单行、`←/→` 切页签、
/// 状态栏「后台任务」措辞且计数旁无警告图标。
#[cfg(test)]
#[path = "tui/tests/task_center_panel_tests.rs"]
mod task_center_panel_tests;

/// Ctrl+T 任务抽屉数据接线（2026-11-22 批次 B）：Tasks 读会话 todo、Plan 选最新未终态、
/// Goal 在抽屉内渲染真实目标。
#[cfg(test)]
#[path = "tui/tests/task_center_data_sources_tests.rs"]
mod task_center_data_sources_tests;

/// Ctrl+T 任务抽屉归属与可见性（2026-11-22 批次 C）：Jobs 按会话过滤、Agents 页签展示
/// 活跃 ACP 委派。
#[cfg(test)]
#[path = "tui/tests/task_center_acp_and_jobs_tests.rs"]
mod task_center_acp_and_jobs_tests;
