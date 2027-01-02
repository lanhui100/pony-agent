//! TUI 启动初始化、首帧后控制面装载、运行日志轮转与 Demo 入口。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use crossterm::event::{EnableBracketedPaste, EnableMouseCapture, PushKeyboardEnhancementFlags};
use crossterm::execute;
use crossterm::terminal::{EnterAlternateScreen, enable_raw_mode};
use pony_agent_core::agent::control_plane::HostControlPlane;

use crate::tui::{
    TuiTerminal, draw_synchronized, new_tui_terminal,
    AgentRuntimeBuilder, AskUserQuestion, ChatMessage, HostControlPlaneBuilder, IsTerminal,
    MessageRole, ProviderRegistryStore, QuestionOption, ResumeTarget, SessionStore, TerminalGuard,
    TuiPreferencesStore, TuiState, UiEvent, capture_terminal_state, detect_home_dir, event_loop,
    install_panic_restore_hook, install_shutdown_signal_handlers, io,
    keyboard_enhancement_push_flags, now_epoch_ms, persistence_status, restore_terminal_modes, ui,
};

use super::control_requests::sync_pending_control_request;
use super::session_ops::{SelectionReset, hydrate_goal_state, hydrate_state_from_session, refresh_session_selector};
use super::turn_sink::{DynamicProviderResolver, sync_state_with_registry};

pub(crate) fn build_control_plane(workspace: &std::path::Path, gateway_url: &str, model: &str) -> HostControlPlane {
    // 彻底复用桌面端体系：直接使用与桌面端相同的生产环境默认 SessionStore（默认加载与写入 ~/.pony-agent/sessions.sqlite 或 sessions.json）
    // 使得 TUI 创建和更新的会话在桌面端无缝可见与互通。
    // 网关 key 解析链（env > env 别名 > 遗留 ponyllm.toml）单源在 pony-provider：
    // 与 CLI 入口共用同一条链，避免两条入口同机同配置拿到不同的 key。
    let api_key = pony_agent_core::agent::config::gateway_api_key_from_env_or_legacy_config();

    let resolver = DynamicProviderResolver {
        gateway_url: gateway_url.to_string(),
        api_key,
        model: model.to_string(),
        registry: ProviderRegistryStore::new(),
    };

    let runtime_builder = AgentRuntimeBuilder::desktop()
        // wave-65 C1：TUI 是**唯一**打开「审批挂起可恢复」的宿主 —— 桌面（src-tauri）与 CLI
        // 仍是默认 `false`（fail-fast `approval_resume_unavailable`，INV-2 零回归）。
        .host_approval_resume(true)
        // B148：稀疏装载——启动只读轻量元数据索引，会话内容在 hydrate 时定向装载。
        .session_store(SessionStore::open_lazy())
        .provider_resolver(Box::new(resolver))
        .workspace_root(workspace.to_path_buf());

    HostControlPlaneBuilder::desktop()
        .with_default_lease_persistence()
        .with_default_subagent_queue()
        .runtime_builder(runtime_builder)
        .with_local_plugins()
        .with_mcp_sources(Some(workspace.to_path_buf()))
        .build()
}

/// 启动期「首帧先画 + 控制面后台装载」。
///
/// `build_control_plane` 内部 `SessionStore::new()` 是启动路径上唯一的同步重活：真实库
/// （1.2GB / 150+ 会话 / 88k 事件）实测 3.5–5.5s 全花在 SQLite 装载与会话日志 fold 上。
/// 旧实现把它排在首帧之前 ⇒ 用户在备用屏上只看到空白，把「装载慢」感知成「初始化页慢」。
///
/// 语义与直接调用 `build_control_plane` **一致**：装载失败即启动失败（不降级成空控制面、
/// 不吞错、不重试）；装载线程 panic 经通道断开上报。
const REPAINT_INTERVAL: Duration = Duration::from_millis(80);
const LOADING_NOTICE: &str = "正在装载会话库…";

pub(crate) fn build_control_plane_after_first_frame(
    terminal: &mut TuiTerminal,
    state: &mut TuiState,
) -> Result<HostControlPlane, Box<dyn std::error::Error>> {
    let workspace = state.workspace.clone();
    let gateway_url = state.gateway_url.clone();
    let model = state.model.clone();
    let (tx, rx) = channel();
    std::thread::Builder::new()
        .name("pony-tui-control-plane".to_string())
        .spawn(move || {
            let _ = tx.send(build_control_plane(&workspace, &gateway_url, &model));
        })
        .map_err(|error| format!("控制面装载线程启动失败：{error}"))?;

    // 首帧：不等装载，先把初始化页画出来。
    draw_synchronized(terminal, |f| ui(f, state))?;
    // 装载期重绘节拍：既要及时响应终端 resize，也不能把静止的 splash 打成忙等。
    loop {
        match rx.recv_timeout(REPAINT_INTERVAL) {
            Ok(control_plane) => {
                // 装载期提示必须在进入主循环前清掉，否则会盖住真实的启动提示。
                state.status_notice = None;
                return Ok(control_plane);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                // 每帧重设（TTL 按帧续期）：装载超过 `STATUS_NOTICE_TTL_MS` 时提示仍在，
                // 用户不会把初始化页当成卡死。
                state.set_status_notice(LOADING_NOTICE);
                draw_synchronized(terminal, |f| ui(f, state))?;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err("控制面装载线程异常退出（panic），启动中止".into());
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Design tokens —— 极简克制的高级感：
//   · 单色为骨：一块近乎无色的暖黑画布 + 暖白文字，拒绝高饱和撞色；
//   · 单一强调色（骨色/bone）只用于「光标、选中、进行中」三处语义；
//   · 层级靠留白与字重，而非描边、胶囊、色块；
//   · 分隔只用 1px 发丝线（hairline），永不画整块边框卡片。
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(debug_assertions)]
pub fn audit_ask_bootstrap_enabled() -> bool {
    cfg!(debug_assertions) && std::env::var("PONY_AUDIT_ASK_BOOTSTRAP").is_ok()
}

/// 契约（修订13）：解析 `PONY_AUDIT_ASK_BOOTSTRAP` 的 JSON（`{"prompt":…,"options":[…]}`）。
///
/// 解析失败一律 `None` —— 调用方按「未启用」处理（fail-closed），不猜、不兜底造问题。
#[cfg(debug_assertions)]
pub(crate) fn audit_ask_bootstrap_arguments() -> Option<serde_json::Value> {
    let raw = std::env::var("PONY_AUDIT_ASK_BOOTSTRAP").ok()?;
    let parsed: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let prompt = parsed.get("prompt")?.as_str()?.trim().to_string();
    if prompt.is_empty() {
        return None;
    }
    // 工具 schema 统一要求 `description`（`with_description` 注入的必填字段，模型每次调用都会带），
    // 引导也必须给出，否则在参数校验阶段就被拒（invalid_arguments），永远到不了 WaitingHost。
    let description = parsed
        .get("description")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("审计引导：拉起一次 Ask 闭环");
    let mut arguments = serde_json::json!({
        "question": prompt,
        "description": description,
    });
    if let Some(options) = parsed.get("options").and_then(|value| value.as_array()) {
        // 生产 schema 里 `ask_user.options` 是 **string 数组**（见 tools.rs 的 input_schema）。
        // 审计 env 允许写 {"label":…,"description":…} 便于人读，这里统一降维成 label 字符串；
        // 无法识别的条目 ⇒ 整体 fail-closed（返回 None），不猜。
        let mut labels: Vec<String> = Vec::with_capacity(options.len());
        for option in options {
            match option {
                serde_json::Value::String(label) => labels.push(label.clone()),
                serde_json::Value::Object(map) => {
                    labels.push(map.get("label")?.as_str()?.to_string());
                }
                _ => return None,
            }
        }
        if !labels.is_empty() {
            arguments["options"] =
                serde_json::Value::Array(labels.into_iter().map(serde_json::Value::String).collect());
        }
    }
    Some(arguments)
}

/// 契约（修订13）：用**生产 API** 造一条真实 pending Ask，之后什么都不做。
///
/// `dispatch_governed("builtin:ask_user")` 经既有治理管道判定 `WaitingHost` →
/// `persist_pending_request` 写入 kind=`Interaction` 的 PendingControlRequest；
/// 随后的面板拉起完全依赖既有 500ms `list_pending_asks` 轮询，
/// 提交走既有 `submit_ask_answers` → `answer_ask` 的真实 CAS。
/// **不往任何队列塞东西、不合成 request id、不绕过 CAS**。
#[cfg(debug_assertions)]
pub(crate) fn audit_ask_bootstrap(control_plane: &HostControlPlane, session_id: &str) {
    let Some(arguments) = audit_ask_bootstrap_arguments() else {
        eprintln!(
            "[pony-tui][audit] PONY_AUDIT_ASK_BOOTSTRAP 解析失败，按未启用处理（fail-closed）"
        );
        return;
    };
    let execution_policy = pony_agent_core::execution_policy::ExecutionPolicy::interactive_default();
    let context = pony_agent_core::agent::dispatcher::DispatchContext {
        session_id: Some(session_id.to_string()),
        host_control_available: execution_policy.is_interactive(),
        execution_policy: Some(execution_policy),
        ..Default::default()
    };
    let outcome = control_plane.ask_dispatcher.dispatch_governed(
        pony_agent_core::agent::tool_runtime::ToolDispatchRequest {
            origin: pony_agent_core::agent::tool_runtime::InvocationOrigin::Model,
            descriptor_id: "builtin:ask_user".to_string(),
            call_id: format!("call-audit-ask-{}", uuid::Uuid::new_v4()),
            arguments,
        },
        &context,
    );
    match outcome.control_outcome {
        Some(control) if control.kind == pony_agent_core::agent::tools::ToolControlKind::WaitingHost => {
            eprintln!(
                "[pony-tui][audit] ask 引导已写入真实 pending request: {}（等待既有轮询拉起面板）",
                control.request_id
            );
        }
        other => eprintln!(
            "[pony-tui][audit] ask 引导未产生 WaitingHost（control_outcome={other:?}，\
             status={:?}，result={:?}），面板不会出现",
            outcome.execution_status,
            outcome
                .result
                .as_ref()
                .map(|result| (result.status.clone(), result.output.chars().take(200).collect::<String>()))
        ),
    }
}

/// TUI 运行日志（stderr 被 dup2 到这里）的落盘路径。
///
/// 优先级：`PONY_TUI_RUNTIME_LOG`（审计/测试注入——每个 scenario 独占一个文件，避免把历史
/// panic 算进本次结论）> `<home>/.pony-agent/tui-logs/tui-runtime.log`。
#[expect(clippy::unnecessary_wraps, reason = "保留 Option 返回以兼容调用方")]
pub(crate) fn tui_runtime_log_path() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("PONY_TUI_RUNTIME_LOG") {
        let path = PathBuf::from(explicit);
        if !path.as_os_str().is_empty() {
            return Some(path);
        }
    }
    Some(
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".pony-agent")
            .join("tui-logs")
            .join("tui-runtime.log"),
    )
}

/// 运行日志单文件上限：超过就滚动一次（`tui-runtime.log` → `tui-runtime.log.1`）。
///
/// 长期运行的 TUI 会话把 stderr 全量落入该文件，实测单个文件曾涨到 552MB 且无上限。
/// 只保留一个历史文件；多进程同时写入时，已持有旧 inode 的进程会继续写归档文件，
/// 属已知取舍（避免为此引入跨进程日志框架）。
pub(crate) const TUI_RUNTIME_LOG_MAX_BYTES: u64 = 64 * 1024 * 1024;

pub(crate) fn rotate_runtime_log_if_oversized(path: &std::path::Path) {
    let Ok(metadata) = std::fs::metadata(path) else {
        return;
    };
    if metadata.len() <= TUI_RUNTIME_LOG_MAX_BYTES {
        return;
    }
    let mut backup = path.as_os_str().to_os_string();
    backup.push(".1");
    let backup = std::path::PathBuf::from(backup);
    let _ = std::fs::remove_file(&backup);
    let _ = std::fs::rename(path, &backup);
}

#[cfg(unix)]
fn redirect_stderr_to_log_file(path: &std::path::Path) -> bool {
    use std::os::unix::io::AsRawFd;
    let Ok(file) = std::fs::OpenOptions::new().create(true).append(true).open(path) else {
        return false;
    };
    let fd = file.as_raw_fd();
    // SAFETY: `fd` 为本作用域内刚打开且有效的日志文件句柄，单线程启动期将其复制到 STDERR_FILENO。
    unsafe { libc::dup2(fd, libc::STDERR_FILENO) >= 0 }
}

#[cfg(windows)]
const STD_ERROR_HANDLE: u32 = 0xFFFF_FFF4;

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn SetStdHandle(n_std_handle: u32, h_handle: *mut std::ffi::c_void) -> i32;
    #[cfg(test)]
    fn GetStdHandle(n_std_handle: u32) -> *mut std::ffi::c_void;
}

#[cfg(windows)]
static WINDOWS_STDERR_LOG_FILE: std::sync::Mutex<Option<std::fs::File>> =
    std::sync::Mutex::new(None);

#[cfg(windows)]
fn redirect_stderr_to_log_file(path: &std::path::Path) -> bool {
    use std::os::windows::io::AsRawHandle;
    let Ok(file) = std::fs::OpenOptions::new().create(true).append(true).open(path) else {
        return false;
    };
    let handle = file.as_raw_handle();
    // SAFETY: `handle` 为刚打开的有效文件句柄；成功后转存至静态 Mutex 保持存活，避免 Drop 关闭句柄。
    let ok = unsafe { SetStdHandle(STD_ERROR_HANDLE, handle) } != 0;
    if ok {
        if let Ok(mut guard) = WINDOWS_STDERR_LOG_FILE.lock() {
            *guard = Some(file);
        } else {
            std::mem::forget(file);
        }
    }
    ok
}

#[cfg(not(any(unix, windows)))]
fn redirect_stderr_to_log_file(_path: &std::path::Path) -> bool {
    false
}

fn setup_runtime_log_stderr(
    runtime_log_path: Option<&std::path::Path>,
) -> persistence_status::SaveFailureWitness {
    if let Some(path) = runtime_log_path {
        rotate_runtime_log_if_oversized(path);
    }
    let witness = persistence_status::SaveFailureWitness::capture(runtime_log_path);
    if let Some(path) = runtime_log_path {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    let stderr_redirected = runtime_log_path.is_some_and(redirect_stderr_to_log_file);
    if stderr_redirected {
        pony_agent_core::agent::otel::log::set_stderr_output(true);
    }
    witness
}

/// 初始化 header 依赖的上下文：家目录快照（折叠判据，ADR 0078）与当前 git 分支（ADR 2027-01-02）。
///
/// 两个启动入口（`run_tui` / `run_tui_demo_ask`）共用，避免各自重复两行调用；
/// 分支此后由事件循环周期刷新，会话恢复时由 `hydrate_state_from_session` 重读。
fn init_header_context(state: &mut TuiState) {
    state.home_dir = detect_home_dir();
    state.refresh_git_branch();
}

#[expect(clippy::needless_pass_by_value, clippy::field_reassign_with_default, reason = "保持既有入口签名与状态初始化")]
pub(crate) fn run_tui(resume_session: Option<ResumeTarget>) -> Result<(), Box<dyn std::error::Error>> {
    // SAFETY: 仅在单线程 TUI 启动/演示初始化期修改环境变量，无并发读。
    unsafe {
        std::env::remove_var("NO_COLOR");
    }
    if std::env::var("COLORTERM").is_err() {
        // SAFETY: 仅在单线程 TUI 启动/演示初始化期修改环境变量，无并发读。
        unsafe {
            std::env::set_var("COLORTERM", "truecolor");
        }
    }
    // wave-14：非 TTY 环境（stdin 已关闭 / tmux 非交互管道）下 enable_raw_mode 会报
    // "No such device or address (os error 6)" 且诊断信息会被后续 dup2 吞进日志文件，用户侧零输出。
    // 必须在 dup2 重定向之前提前优雅退出并直接向真实 stderr 打印诊断信息。
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        eprintln!(
            "pony TUI: stdin/stdout 不是交互式终端，TUI 无法启动。\n请在真实终端中运行 `pony`，或使用 `pony -p \"<提示>\"` 进行非交互调用（`pony --help` 查看 CLI 用法）。"
        );
        std::process::exit(1);
    }

    // 将底层 Rust 内核对 stderr/stdout 的日志直接重定向到文件或忽略，
    // 避免 [pony-runtime]、[pony-provider] 等原生 println/eprintln 打印污染 crossterm 屏幕，
    // 防止全屏 TUI 界面被破坏退化为终端滚屏输出。
    // 日志绑定只在 unix 分支使用（dup2 重定向）；非 unix 目标（Windows CI）不进入该分支。
    let runtime_log_path = tui_runtime_log_path();
    // 轮转必须早于 witness 记录起点：轮转后本次从新文件的 0 偏移起算，
    // 上次运行残留在旧文件里的失败痕迹不会被误算进本次结论。
    let save_failure_witness = setup_runtime_log_stderr(runtime_log_path.as_deref());

    // 契约 F-D 加固：还原通道（termios 快照 + /dev/tty 写句柄）必须在 raw mode 生效前就绪；
    // 信号接管也要提前——启动期（加载 SQLite / 构建控制面，数百毫秒级）收到 SIGHUP 时，
    // 旧实现尚未安装处理器，进程被默认终止，终端就留在 raw + 备用屏 + kitty 键盘协议态。
    capture_terminal_state();
    install_shutdown_signal_handlers();
    enable_raw_mode()?;
    // 契约 F-D：raw mode 生效后**立刻**建立 RAII 守卫（早于 Terminal::new / build_control_plane）。
    // 之后任何 `?` 提前返回或 panic 都会经 Drop 恢复终端，不会把用户终端留在 raw + 备用屏。
    // 还原闭包无条件写全还原串（含键盘增强弹栈），不再依赖"push 是否成功"的共享标志。
    install_panic_restore_hook();
    let mut terminal_guard = TerminalGuard::new(restore_terminal_modes);
    let mut stdout = io::stdout();
    // 契约 F-C：启用 bracketed paste —— 大段粘贴作为单个 `Event::Paste` 送达，
    // 而不是被拆成成百上千个按键（后者会触发自动补全/回车提交等误动作）。
    execute!(
        stdout,
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste
    )?;
    // **顺序不变量（B277）**：键盘增强 push 必须晚于 `EnterAlternateScreen`。
    // pty 代理层（herdr 0.7.5）在 pane 进入备用屏的那一刻会清掉它逐 pane 记录的 kitty
    // 标志：push 早于备用屏 ⇒ 代理退回 xterm modifyOtherKeys 编码（Shift+Enter 变成
    // `CSI 27;2;13~`），而 crossterm 0.28.1 不解析该序列 ⇒ 按键被静默丢弃（现场症状：
    // Shift+Enter / Ctrl+Enter 既不换行也不发送）。实测：push 在备用屏之后 ⇒ 代理改为
    // 发 `CSI 13;2u`（回归守卫见 `tools/tui-audit/check_shift_enter.py` 的 a2.7）。
    if let Some(flags) = keyboard_enhancement_push_flags() {
        if let Err(error) = execute!(stdout, PushKeyboardEnhancementFlags(flags)) {
            eprintln!("[pony-tui] 键盘增强协议 push 失败（降级为传统键码）：{error}");
        }
    }
    let mut terminal = new_tui_terminal(stdout)?;

    let mut state = TuiState::default();
    // ADR 0078：header 折叠判据在启动时冻结一次（同时读取当前 git 分支，后续由事件循环周期刷新）。
    init_header_context(&mut state);
    // 启动即与注册表对齐：`selected_provider_id` / `selected_model_id` 必须真正生效，
    // 否则 header 显示的模型与实际发送口径分叉（wave-35c 遗留：sync 函数此前无调用点）。
    sync_state_with_registry(&mut state);
    // 本轮 C11：显示偏好（产品默认「隐藏 + 折叠」）在启动时应用；缺失/损坏回落默认值。
    state.apply_tui_preferences(&TuiPreferencesStore::new().load());
    state.default_harness_mode = pony_agent_core::agent::app_settings::AppSettingsStore::new()
        .load_view()
        .harness_mode;
    // 启动性能：先出首帧（初始化页），控制面在后台线程装载 —— 装载期间界面持续重绘，
    // 用户不再面对空白的备用屏。见 `build_control_plane_after_first_frame`。
    let control_plane = Arc::new(build_control_plane_after_first_frame(
        &mut terminal,
        &mut state,
    )?);

    // 契约（修订13）：审计专用 Ask 引导（仅 debug 构建 + 显式 env，fail-closed）。
    // 只负责「经生产 API 造一条真实 pending Ask」，面板/提交/CAS 全走既有链路。
    #[cfg(debug_assertions)]
    if audit_ask_bootstrap_enabled() {
        audit_ask_bootstrap(&control_plane, &state.session_id);
    }

    // W-A：把控制面的会话级模型选择注册表挂到 TUI 状态上。
    // 不注入 ⇒ `select_current_model` 的 `set_pending` 永不触发，会话级分支恒为 None。
    crate::tui::model_panel::attach_model_selection_registry(
        &mut state,
        control_plane.model_selection_registry(),
    );
    state.attach_team_registry(Arc::clone(control_plane.team_registry()));

    // wave-38 D1：启动时将当前 workspace 登记到控制面，并记住 id。
    state.active_workspace_id = control_plane
        .ensure_workspace_for_root(&state.workspace.display().to_string())
        .map(|record| record.id)
        .map_err(|error| eprintln!("[pony-tui] 启动目录登记为 workspace 失败：{error}"))
        .ok();
    // wave-38 D1：记住启动目录绑定，作为恢复「无归属/死归属」会话时的回退基准。
    state.startup_workspace_id.clone_from(&state.active_workspace_id);

    // 空态初始化页最近会话预览：控制面就绪后预装载可见会话列表（零额外启动首帧延迟）。
    if resume_session.is_none() {
        refresh_session_selector(&mut state, &control_plane, SelectionReset::Reset);
    }

    // `pony resume <id>`：workspace 归属登记完成后再装载快照（hydrate 依赖 startup_workspace_id）。
    if let Some(resume) = resume_session.as_ref() {
        state.session_id.clone_from(&resume.session_id);
        state.reset_session_scope();
        // ADR 0094：`existed` 只反映 legacy `sessions` blob 行。整包写盘曾把「别的实例
        // 建的会话」整行删掉（旧实现对齐内存快照），而规范化表里的轮次/消息仍在——
        // 于是提示里的 id 反而恢复不了。这里先按 id 从规范化表重建，再决定走向。
        let recovered = !resume.existed
            && control_plane.recover_session_from_normalized(&resume.session_id);
        if resume.existed || recovered {
            hydrate_state_from_session(&mut state, &control_plane, &resume.session_id);
            // 跨会话隔离：启动续接会话时立刻把**该会话**的 goal 装载进横幅，
            // 而不是等下一轮 `StreamCompleted` 才回读（那会表现为「目标凭空出现并自动续跑」）。
            hydrate_goal_state(&mut state, &resume.session_id);
            if recovered {
                // 索引行丢失属于「数据自愈」，必须让用户看见，否则会怀疑历史被篡改。
                state.status_text = format!("已恢复会话（索引行曾丢失，已重建）{}", resume.session_id);
                state.messages.push(ChatMessage {
                    role: MessageRole::System,
                    content: format!(
                        "会话 {} 的索引行曾丢失，已按事件表重建历史并回写。",
                        resume.session_id
                    ),
                    timestamp_ms: now_epoch_ms(),
                });
            }
        } else {
            // 显式 id 尚无落库记录：沿用该 id 开新会话，并在界面上如实说明。
            state.status_text = format!("新会话（沿用 id）{}", resume.session_id);
            state.messages.push(ChatMessage {
                role: MessageRole::System,
                content: format!(
                    "会话 {} 尚无历史记录，已沿用该 id 开始新会话。",
                    resume.session_id
                ),
                timestamp_ms: now_epoch_ms(),
            });
        }
    }

    // 启动即对齐协作模式：`apply_tui_preferences` 只改本地 permission_mode，控制面仍停留在
    // 默认「审批」——偏好设成自动/规划时 UI 与内核自治轴/规划态分叉（Ask 照样打断、规划态不生效）。
    // 先把本地真源推到控制面，再重建未决 Ask 面板（自动模式会先结算挂起提问，避免面板闪一下又消失）。
    if let Err(err) =
        crate::tui::sync_collaboration_mode_to_control_plane(&mut state, &control_plane)
    {
        eprintln!("[pony-tui] 启动同步协作模式失败（保留本地判定）：{err}");
    }

    // ADR 0074 / 契约 §6.2「恢复即重建」：启动（含 `pony resume <id>`）后立刻按持久化记录
    // 重建未决 Ask 面板，不等 500ms 轮询 —— 否则重启后用户会先看到一屏空对话，以为提问丢了。
    let _ = sync_pending_control_request(&mut state, &control_plane);

    let (tx, rx): (Sender<UiEvent>, Receiver<UiEvent>) = channel();

    // T2c：无论主循环以何种方式退出（Ctrl-C、/quit、错误 `?` 传播、panic），
    // 都必须恢复终端（disable raw mode + LeaveAlternateScreen + DisableMouseCapture + 光标可见）。
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        event_loop::tui_event_loop(&mut terminal, state, control_plane, rx, tx)
    }));

    eprintln!("[pony-tui] running terminal restore (T2c)");
    // wave-40 R3 + 契约 F-D：撤销键盘增强 / bracketed paste / raw mode / 备用屏 / 鼠标捕获的
    // 整串恢复已收敛进 TerminalGuard 的闭包；这里只调用一次（幂等），Drop 兜底异常路径。
    let _ = io::Write::flush(terminal.backend_mut());
    terminal_guard.restore();

    match result {
        Ok(inner) => {
            // 还原之后再把续接提示交给真实终端：此时备用屏已退出，提示才留在用户屏幕上。
            // P0：这条提示**必须与事实一致**（逻辑与顺序敏感性都在 `persistence_status` 里）。
            if let Ok(session_id) = &inner {
                persistence_status::emit_exit_hint(
                    session_id,
                    &save_failure_witness,
                    runtime_log_path.as_deref(),
                );
            }
            // wave-tui-session-resilience C8：还原与提示之后进程真正退出，
            // 杜绝「主循环已返回、在飞 provider 线程仍持有 /dev/tty」的残留进程。
            if inner.is_ok() {
                pony_agent_core::agent::otel::flush_on_exit("tui-main-loop");
                pony_agent_core::agent::otel::shutdown();
                std::process::exit(0);
            }
            inner.map(|_| ())
        }
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

#[expect(clippy::field_reassign_with_default, reason = "保持既有演示入口状态初始化")]
pub(crate) fn run_tui_demo_ask() -> Result<(), Box<dyn std::error::Error>> {
    // SAFETY: 仅在单线程 TUI 启动/演示初始化期修改环境变量，无并发读。
    unsafe {
        std::env::remove_var("NO_COLOR");
    }
    if std::env::var("COLORTERM").is_err() {
        // SAFETY: 仅在单线程 TUI 启动/演示初始化期修改环境变量，无并发读。
        unsafe {
            std::env::set_var("COLORTERM", "truecolor");
        }
    }
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        eprintln!(
            "pony TUI: stdin/stdout 不是交互式终端，TUI 无法启动。"
        );
        std::process::exit(1);
    }

    let runtime_log_path = tui_runtime_log_path();
    if let Some(path) = runtime_log_path.as_ref() {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    let stderr_redirected = runtime_log_path
        .as_deref()
        .is_some_and(redirect_stderr_to_log_file);
    // 与 run_tui 同一收口：仅在 stderr 已落盘时改道 JSON 日志，严禁污染备用屏。
    if stderr_redirected {
        pony_agent_core::agent::otel::log::set_stderr_output(true);
    }

    // 契约 F-D 加固（与 run_tui 同一闭合）：还原通道先于 raw mode 就绪 + panic 也还原。
    // 演示入口不接管信号（其循环不查 SHUTDOWN_REQUESTED，接管会把 Ctrl-C 吞掉）。
    capture_terminal_state();
    enable_raw_mode()?;
    install_panic_restore_hook();
    let mut terminal_guard = TerminalGuard::new(restore_terminal_modes);
    let mut stdout = io::stdout();
    // 契约 F-C：启用 bracketed paste —— 大段粘贴作为单个 `Event::Paste` 送达，
    // 而不是被拆成成百上千个按键（后者会触发自动补全/回车提交等误动作）。
    execute!(
        stdout,
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste
    )?;
    // 顺序不变量见 `run_tui` 同名注释（B277）：push 必须晚于备用屏。
    if let Some(flags) = keyboard_enhancement_push_flags() {
        if let Err(error) = execute!(stdout, PushKeyboardEnhancementFlags(flags)) {
            eprintln!("[pony-tui] 键盘增强协议 push 失败（降级为传统键码）：{error}");
        }
    }
    let mut terminal = new_tui_terminal(stdout)?;

    let mut state = TuiState::default();
    // ADR 0078：与 `run_tui` 同口径，header 折叠判据启动即冻结。
    init_header_context(&mut state);
    let control_plane = Arc::new(build_control_plane(&state.workspace, &state.gateway_url, &state.model));

    // 预注入 Ask 问题供打磨验证与截图
    let q = AskUserQuestion {
        id: "target_arch".to_string(),
        header: Some("架构与模块选择".to_string()),
        question: "请选择本次交付的执行架构与部署策略：".to_string(),
        multi_select: false,
        options: vec![
            QuestionOption {
                label: "单体轻量架构 (Standalone)".to_string(),
                description: Some("快速轻量启动，无需外部服务依赖".to_string()),
            },
            QuestionOption {
                label: "微服务分布式架构 (Microservices)".to_string(),
                description: Some("高可用集群部署，支持横向弹性扩展".to_string()),
            },
            QuestionOption {
                label: "边缘节点就近调度 (Edge Worker)".to_string(),
                description: Some("超低时延接入，贴近用户地域就近计算".to_string()),
            },
        ],
        plan_review: None,
    };
    state.start_ask_user("demo-ask-101".to_string(), vec![q]);

    let (tx, rx): (Sender<UiEvent>, Receiver<UiEvent>) = channel();

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        event_loop::tui_event_loop(&mut terminal, state, control_plane, rx, tx)
    }));

    // 契约 F-D：恢复统一走守卫（幂等；Drop 兜底 panic / `?` 路径，避免二次恢复）。
    let _ = io::Write::flush(terminal.backend_mut());
    terminal_guard.restore();

    match result {
        Ok(inner) => inner.map(|_| ()),
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

#[cfg(all(test, windows))]
mod windows_stderr_redirect_tests {
    use super::*;

    struct RestoreStderrGuard(*mut std::ffi::c_void);

    impl Drop for RestoreStderrGuard {
        fn drop(&mut self) {
            // SAFETY: 恢复测试前保存的原始 STD_ERROR_HANDLE，随后释放静态文件句柄以便清理临时文件。
            unsafe {
                let _ = SetStdHandle(STD_ERROR_HANDLE, self.0);
            }
            if let Ok(mut guard) = WINDOWS_STDERR_LOG_FILE.lock() {
                *guard = None;
            }
        }
    }

    #[test]
    fn redirect_stderr_routes_eprintln_to_log_file_on_windows() {
        let log_path = std::env::temp_dir().join(format!(
            "pony-tui-win-stderr-{}.log",
            uuid::Uuid::new_v4()
        ));
        // SAFETY: 读取当前进程 STD_ERROR_HANDLE 以便测试结束后恢复。
        let orig = unsafe { GetStdHandle(STD_ERROR_HANDLE) };
        let _guard = RestoreStderrGuard(orig);

        assert!(redirect_stderr_to_log_file(&log_path));
        let marker = "pony-win-stderr-redirect-marker-2026";
        eprintln!("{marker}");
        drop(_guard);

        let content = std::fs::read_to_string(&log_path).expect("log file should exist");
        let _ = std::fs::remove_file(&log_path);
        assert!(
            content.contains(marker),
            "expected eprintln marker in redirected log file, got: {content:?}"
        );
    }
}
