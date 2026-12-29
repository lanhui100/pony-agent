//! 终端生命周期：信号处理、raw mode 捕获/恢复、重入流程、恢复提示（原 `tui.rs` 内联实现，机械外移）。
//! 不变量：任何退出路径都必须能走 [`restore_terminal_modes`]，禁止在别处直接 `disable_raw_mode`。

use super::{execute, AtomicBool, Ordering, Write, io, disable_raw_mode, enable_raw_mode, Terminal, keyboard_enhancement_push_flags, PushKeyboardEnhancementFlags, EnterAlternateScreen, EnableMouseCapture, EnableBracketedPaste};
#[cfg(unix)]
use super::{ORIGINAL_TERMIOS_PTR, RESTORE_TTY_FD, handle_sigtstp_signal, handle_shutdown_sigaction, handle_sigcont_signal};

// T2c：SIGINT/SIGTERM 信号到达时不直接杀死进程，而是置位该标志；
// 主循环每个 tick（≤16ms）检测后正常 break，走统一的终端恢复保证器。
pub static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);

/// 终端重入请求：进程被 `fg` 唤回（SIGCONT）或终端被外部重置时置位。
///
/// 置位方是信号处理器 `handle_sigcont_signal`；消费方是主循环每 tick 的
/// [`take_refresh_request`]，取走后按 [`terminal_reentry_plan`] 重建 raw mode /
/// 备用屏 / 鼠标 / bracketed paste / kitty 键盘增强协议。
pub static REFRESH_REQUESTED: AtomicBool = AtomicBool::new(false);

/// 置位「终端需要重建」请求。
pub fn request_terminal_refresh() {
    REFRESH_REQUESTED.store(true, Ordering::SeqCst);
}

/// 一次性取走「终端需要重建」请求：`true` 表示自上次取走后被置位过。
///
/// 必须是单次 `swap` 而不是「先 load 再 store」：两次读之间可能再来一个信号，
/// 拆开会把那一次请求吞掉（多次信号合并成一次重建可接受，丢请求不可接受）。
pub fn take_refresh_request() -> bool {
    REFRESH_REQUESTED.swap(false, Ordering::SeqCst)
}

/// ADR 0075：最近一次终端还原是否**未能完整送达**输入侧/屏幕侧还原串（幂等标记）。
/// 退出提示据此决定是否附加一条可复制执行的手工恢复命令（见 `resume_hint_block`）。
pub static TERMINAL_RESTORE_INCOMPLETE: AtomicBool = AtomicBool::new(false);

/// 终端**输入侧**协议还原串（收到后终端不再把按键编码成转义序列）。
///
/// 残留这些模式时的现象：退出 TUI 后敲任何键都变成 `ESC[117u` / `ESC[9;5u` 这类
/// kitty 键盘协议编码，被 shell 当正文回显，终端看起来"输入全是乱码"。
/// - `<1u`×3 / `<u`：弹掉 kitty 键盘增强协议栈（crossterm 的弹栈写作 `<1u`，部分终端只认 `<u`）；
///   重复三次兜底「代理层吞掉或错配一次 pop」的情形（ADR 0075）
/// - `=0u`：与栈无关地显式把键盘协议标志置零（唯一绝对还原，**必须排在弹栈之后**：
///   弹栈会把栈里保存的旧标志写回终端，顺序反了等于没清）
/// - `>4;0m`：关 xterm modifyOtherKeys
/// - `?1000l` `?1002l` `?1003l` `?1006l` `?1015l`：关各级鼠标追踪（含 any-motion 与 SGR）
/// - `?2004l`：关 bracketed paste
pub const TERMINAL_INPUT_MODES_RESET: &[u8] =
    b"\x1b[<1u\x1b[<1u\x1b[<1u\x1b[<u\x1b[=0u\x1b[>4;0m\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1015l\x1b[?2004l";

/// 终端**输出侧**还原串：关闭 DEC 同步输出（`?2026l`）+ 退出备用屏 + 显示光标。
pub const TERMINAL_SCREEN_RESET: &[u8] = b"\x1b[?2026l\x1b[?1049l\x1b[?25h";

/// 进入 raw mode 之前快照 termios 并预打开 `/dev/tty`。
///
/// 还原通道必须在"终端可能已经坏掉"之前就绪，否则信号/panic 路径无通道可用。
#[cfg(unix)]
pub fn capture_terminal_state() {
    // SAFETY: `libc::termios` is a plain C struct where an all-zero bit pattern is valid prior to `tcgetattr`.
    let mut original: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: `original` is a valid aligned pointer to `libc::termios` for the duration of `tcgetattr`.
    if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &raw mut original) } == 0 {
        ORIGINAL_TERMIOS_PTR.store(Box::into_raw(Box::new(original)), Ordering::SeqCst);
    }
    if let Ok(tty) = std::fs::OpenOptions::new().write(true).open("/dev/tty") {
        use std::os::unix::io::AsRawFd;
        RESTORE_TTY_FD.store(tty.as_raw_fd(), Ordering::SeqCst);
        // 进程级写通道：生命周期与进程一致，提前 forget 以免 fd 在 handler 中被关闭。
        std::mem::forget(tty);
    }
}

/// 非 unix（Windows）无 `/dev/tty` 文件语义，还原统一走 stdout + crossterm 命令。
#[cfg(not(unix))]
pub fn capture_terminal_state() {}

/// 信号上下文里的最佳努力还原：只调用 async-signal-safe 的 `write(2)` / `tcsetattr(3)`。
///
/// 唯一调用点是 `handle_sigtstp_signal`：Ctrl+Z 挂起前必须先把终端交还 shell，
/// 否则进程停住时终端留在 raw + 备用屏 + kitty 协议态（恢复执行前 shell 全乱）。
/// 正常退出/panic 路径走 [`restore_terminal_modes`]（可分配、可报错），不复用本函数。
#[cfg(unix)]
pub fn restore_terminal_for_signal() {
    let tty_fd = RESTORE_TTY_FD.load(Ordering::SeqCst);
    if tty_fd >= 0 {
        // SAFETY: `tty_fd` is a valid process-lifetime fd and `TERMINAL_INPUT_MODES_RESET` is a static byte slice; `write` is async-signal-safe.
        unsafe {
            libc::write(
                tty_fd,
                TERMINAL_INPUT_MODES_RESET.as_ptr().cast::<libc::c_void>(),
                TERMINAL_INPUT_MODES_RESET.len(),
            );
        }
    }
    let original = ORIGINAL_TERMIOS_PTR.load(Ordering::SeqCst);
    if !original.is_null() {
        // SAFETY: `original` was leaked via `Box::into_raw` and remains valid for the process lifetime; `tcsetattr` is async-signal-safe.
        unsafe {
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, original);
        }
    }
    if tty_fd >= 0 {
        // SAFETY: `tty_fd` is a valid process-lifetime fd and `TERMINAL_SCREEN_RESET` is a static byte slice; `write` is async-signal-safe.
        unsafe {
            libc::write(
                tty_fd,
                TERMINAL_SCREEN_RESET.as_ptr().cast::<libc::c_void>(),
                TERMINAL_SCREEN_RESET.len(),
            );
        }
    }
}

/// 信号到达的诊断行：用固定栈缓冲 + `write` 输出，避免在信号上下文里分配内存。
#[cfg(unix)]
pub fn write_signal_notice(sig: libc::c_int) {
    const PREFIX: &[u8] = b"[pony-tui] shutdown signal ";
    const SUFFIX: &[u8] = b" received\n";
    let mut buf = [0u8; PREFIX.len() + 3 + SUFFIX.len()];
    let mut len = 0usize;
    buf[..PREFIX.len()].copy_from_slice(PREFIX);
    len += PREFIX.len();
    let mut digits = [0u8; 3];
    let mut remaining = u32::try_from(sig.max(0)).unwrap_or(0);
    let mut count = 0usize;
    loop {
        digits[count] = b'0' + u8::try_from(remaining % 10).unwrap_or(0);
        count += 1;
        remaining /= 10;
        if remaining == 0 || count == digits.len() {
            break;
        }
    }
    for index in (0..count).rev() {
        buf[len] = digits[index];
        len += 1;
    }
    buf[len..len + SUFFIX.len()].copy_from_slice(SUFFIX);
    len += SUFFIX.len();
    // SAFETY: `buf[..len]` is initialized on the stack and `write(STDERR_FILENO, ...)` is async-signal-safe.
    unsafe {
        libc::write(
            libc::STDERR_FILENO,
            buf.as_ptr().cast::<libc::c_void>(),
            len,
        );
    }
}

/// 拦截到子进程发来的非法终止信号时的诊断行输出（不分配内存）。
#[cfg(unix)]
#[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
#[expect(clippy::cast_sign_loss, reason = "已由上下文或领域约束保证非负，符号位转换安全")]
pub fn write_ignored_signal_notice(sig: libc::c_int, pid: libc::pid_t) {
    const P1: &[u8] = b"[pony-tui] ignored shutdown signal ";
    const P2: &[u8] = b" from child process (PID ";
    const P3: &[u8] = b")\n";
    let mut buf = [0u8; 128];
    let mut len = 0usize;
    buf[..P1.len()].copy_from_slice(P1);
    len += P1.len();

    let mut digits = [0u8; 3];
    let mut remaining = sig.max(0) as u32;
    let mut count = 0usize;
    loop {
        digits[count] = b'0' + (remaining % 10) as u8;
        count += 1;
        remaining /= 10;
        if remaining == 0 || count == digits.len() {
            break;
        }
    }
    for index in (0..count).rev() {
        buf[len] = digits[index];
        len += 1;
    }

    buf[len..len + P2.len()].copy_from_slice(P2);
    len += P2.len();

    let mut pid_digits = [0u8; 10];
    let mut pid_rem = pid.unsigned_abs();
    let mut pid_count = 0usize;
    loop {
        pid_digits[pid_count] = b'0' + u8::try_from(pid_rem % 10).unwrap_or(0);
        pid_count += 1;
        pid_rem /= 10;
        if pid_rem == 0 || pid_count == pid_digits.len() {
            break;
        }
    }
    for index in (0..pid_count).rev() {
        buf[len] = pid_digits[index];
        len += 1;
    }

    buf[len..len + P3.len()].copy_from_slice(P3);
    len += P3.len();

    // SAFETY: buf 与 len 都来自本函数栈上独占缓冲（已写入的长度），write(2) 只读取该区间；
    // STDERR_FILENO 恒为有效文件描述符，且本函数不分配内存，适合在信号处理器语义下调用。
    // SAFETY: `buf[..len]` is initialized on the stack and `write(STDERR_FILENO, ...)` is async-signal-safe.
    unsafe {
        libc::write(
            libc::STDERR_FILENO,
            buf.as_ptr().cast::<libc::c_void>(),
            len,
        );
    }
}

#[cfg(all(unix, target_os = "linux"))]
fn is_descendant_via_proc(mut target_pid: libc::pid_t, my_pid: libc::pid_t) -> bool {
    const PREFIX: &[u8] = b"/proc/";
    const SUFFIX: &[u8] = b"/stat\0";
    if target_pid <= 1 || target_pid == my_pid {
        return target_pid == my_pid;
    }
    for _ in 0..16 {
        let mut path = [0u8; 32];
        let mut len = 0;
        path[..PREFIX.len()].copy_from_slice(PREFIX);
        len += PREFIX.len();
        let mut digits = [0u8; 10];
        let mut d_len = 0;
        let mut n = target_pid.unsigned_abs();
        loop {
            digits[d_len] = b'0' + u8::try_from(n % 10).unwrap_or(0);
            d_len += 1;
            n /= 10;
            if n == 0 {
                break;
            }
        }
        for d in digits[..d_len].iter().rev() {
            path[len] = *d;
            len += 1;
        }
        path[len..len + SUFFIX.len()].copy_from_slice(SUFFIX);

        // SAFETY: path 是栈上以 NUL 结尾的字节缓冲，本次调用期间不被移动或释放；
        // path 不以 '/' 开头（固定前缀 "/proc/"），不会被当作相对路径逃逸。
        let fd = unsafe { libc::open(path.as_ptr().cast::<libc::c_char>(), libc::O_RDONLY) };
        if fd < 0 {
            return false;
        }
        let mut buf = [0u8; 512];
        // SAFETY: fd 由上面的 open 成功返回，buf 是本函数栈上独占缓冲，长度参数取 buf.len()-1
        // 以保留结尾 NUL 的位置，写入范围必然落在 buf 内。
        let bytes_read = unsafe {
            libc::read(
                fd,
                buf.as_mut_ptr().cast::<libc::c_void>(),
                buf.len() - 1,
            )
        };
        // SAFETY: fd 有效且此后不再使用；close 失败也只返回错误码，不存在内存安全问题。
        unsafe { libc::close(fd) };
        if bytes_read <= 0 {
            return false;
        }
        let Ok(s) = std::str::from_utf8(&buf[..usize::try_from(bytes_read).unwrap_or(0)]) else {
            return false;
        };
        let Some(after_paren) = s.rfind(')') else {
            return false;
        };
        let rest = &s[after_paren + 1..];
        let mut parts = rest.split_whitespace();
        let _state = parts.next();
        let Some(ppid_str) = parts.next() else {
            return false;
        };
        let Ok(ppid) = ppid_str.parse::<libc::pid_t>() else {
            return false;
        };
        if ppid == my_pid {
            return true;
        }
        if ppid <= 1 {
            return false;
        }
        target_pid = ppid;
    }
    false
}

#[cfg(unix)]
pub fn is_child_or_descendant(sender_pid: libc::pid_t) -> bool {
    if sender_pid <= 1 {
        return false;
    }
    // SAFETY: getpid(2) 无前置条件、不会失败，也不触碰任何指针。
    let my_pid = unsafe { libc::getpid() };
    if sender_pid == my_pid {
        return true;
    }
    if pony_agent_core::agent::process::is_tracked_child_pid(sender_pid) {
        return true;
    }
    #[cfg(target_os = "linux")]
    {
        if is_descendant_via_proc(sender_pid, my_pid) {
            return true;
        }
    }
    false
}

/// 安装 SIGTSTP 接管。
///
/// `signal(2)` 属 async-signal-safe，故 SIGCONT 处理器内也可安全调用（用于重新武装）。
#[cfg(unix)]
#[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
pub fn install_suspend_signal_handler() {
    let suspend_handler = handle_sigtstp_signal as *const () as libc::sighandler_t;
    // SAFETY: `handle_sigtstp_signal` is an `extern "C"` async-signal-safe handler matching `libc::sighandler_t`.
    unsafe {
        libc::signal(libc::SIGTSTP, suspend_handler);
    }
}

/// `libc` 是 `[target.'cfg(unix)'.dependencies]` 依赖，Windows 目标不存在该 crate，
/// 因此整套信号接管必须 cfg(unix) 门控（否则 Windows 编译报 E0433）。
#[cfg(unix)]
#[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
pub fn install_shutdown_signal_handlers() {
    // SAFETY: `libc::sigaction` is a plain C struct where an all-zero bit pattern is valid before populating fields.
    let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
    // sa_sigaction 字段类型是 usize，函数指针转整数只能经 as 完成（libc ABI 契约）。
    #[expect(
        clippy::as_conversions,
        reason = "sa_sigaction 字段以 usize 承载函数指针，这是 sigaction(2) 的既定 ABI"
    )]
    let handler_addr = handle_shutdown_sigaction as usize;
    sa.sa_sigaction = handler_addr;
    sa.sa_flags = libc::SA_SIGINFO;
    // SAFETY: `sa.sa_mask` is a valid aligned `sigset_t`.
    unsafe {
        libc::sigemptyset(std::ptr::from_mut(&mut sa.sa_mask));
    }

    // SAFETY: `sa` points to a valid `sigaction` with an async-signal-safe `SA_SIGINFO` handler.
    unsafe {
        libc::sigaction(libc::SIGINT, std::ptr::from_ref(&sa), std::ptr::null_mut());
    }
    // SAFETY: `sa` points to a valid `sigaction` with an async-signal-safe `SA_SIGINFO` handler.
    unsafe {
        libc::sigaction(libc::SIGTERM, std::ptr::from_ref(&sa), std::ptr::null_mut());
    }
    // pty 会话被关闭（如 `script` 收到 SIGINT 后退出）时，TUI 进程会收到 SIGHUP；
    // 同样走优雅退出路径以执行终端恢复，而不是默认终止并留下 alternate screen。
    // SAFETY: `sa` points to a valid `sigaction` with an async-signal-safe `SA_SIGINFO` handler.
    unsafe {
        libc::sigaction(libc::SIGHUP, std::ptr::from_ref(&sa), std::ptr::null_mut());
    }

    let cont_handler = handle_sigcont_signal as *const () as libc::sighandler_t;
    // SAFETY: `handle_sigcont_signal` is an `extern "C"` async-signal-safe handler matching `libc::sighandler_t`.
    unsafe {
        libc::signal(libc::SIGCONT, cont_handler);
    }

    // Ctrl+Z：接管 SIGTSTP 以便挂起前还原终端（默认处置会把终端留在 raw + 备用屏）。
    install_suspend_signal_handler();
}

/// 非 unix（Windows）无 POSIX 信号语义：不接管信号，保持控制台默认行为。
#[cfg(not(unix))]
pub fn install_shutdown_signal_handlers() {}

/// 把还原串写到终端：unix 优先直写 `/dev/tty`（stdout 被重定向 / 返回 EIO 时仍有效），
/// 失败再退回 stdout。
#[cfg(unix)]
#[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
#[expect(clippy::cast_possible_wrap, reason = "SQLite 整数列或 POSIX 进程号边界转换在业务值域内不会回绕")]
pub fn write_restore_bytes(bytes: &[u8]) -> io::Result<()> {
    let tty_fd = RESTORE_TTY_FD.load(Ordering::SeqCst);
    if tty_fd >= 0 {
        // SAFETY: `tty_fd` is a valid process-lifetime fd and `bytes` is a valid readable slice for this call.
        let written = unsafe {
            libc::write(
                tty_fd,
                bytes.as_ptr().cast::<libc::c_void>(),
                bytes.len(),
            )
        };
        if written == bytes.len() as isize {
            return Ok(());
        }
    }
    let mut out = io::stdout();
    out.write_all(bytes)?;
    out.flush()
}

/// 非 unix：无 `/dev/tty` 语义，普通文本（如退出提示）直接写 stdout。
#[cfg(not(unix))]
pub fn write_restore_bytes(bytes: &[u8]) -> io::Result<()> {
    let mut out = io::stdout();
    out.write_all(bytes)?;
    out.flush()
}

/// 退出后打印的会话续接提示（两行：首行为说明，第二行为可整行复制执行的纯命令）。
///
/// 注意：返回值包含 `\n`（`继续该会话请运行：\npony resume <session_id>`），第二行为可整行
/// 复制的纯命令；保留 `resume_hint_line` 函数名系历史 API 兼容。
///
/// 只负责**文案**，写入通道由 [`print_resume_hint`] 负责：两者分离后，文案可被单测
/// 直接断言，不必在无 TTY 环境里伪造终端。
pub fn resume_hint_line(session_id: &str) -> String {
    format!("继续该会话请运行：\npony resume {session_id}")
}

/// ADR 0075 C9：还原不完整时追加的手工恢复提示（单行、可直接复制执行）。
///
/// 首选 `reset`（同时复位 raw mode 与终端私有模式）；应急串用 POSIX `printf`，而不是
/// `$'...'`（后者是 bash/zsh 扩展，dash/sh 不认）；显式置零 `ESC[=0u` 与栈无关。
pub fn terminal_recovery_hint_line() -> String {
    "终端按键异常时可执行 `reset` 复位；应急：printf '\\033[<1u\\033[=0u\\033[>4;0m'".to_string()
}

/// 退出提示要如实说明的「持久化事实」——由调用点（`run_tui`）采集，本模块只做纯文案。
///
/// 真实事故：只读实例（抢不到 `sessions.db.lock`）每轮提交都失败，旧实现照样打印
/// `pony resume <id>`；退出后用户照做只会得到「会话尚无历史记录」——那条提示是假承诺。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersistenceEvidence {
    /// 该 id 在会话库里真的有可恢复历史。
    Persisted,
    /// 库里没有该 id：本次会话没落库（典型：并发第二实例只读 / 提交边界持续失败）。
    NotPersisted,
}

/// ADR 0075 C9：续接提示块 —— 续接行恒在，**仅当**还原不完整时才追加手工恢复命令。
///
/// 语义等值于「已落库且没有保存失败」的历史行为（老调用点/老测试保持逐字不变）。
#[expect(clippy::fn_params_excessive_bools, reason = "保持既有显式布尔开关参数签名以维持调用契约")]
pub fn resume_hint_block(session_id: &str, restore_incomplete: bool) -> String {
    resume_hint_block_with_evidence(
        session_id,
        restore_incomplete,
        PersistenceEvidence::Persisted,
        false,
        "",
    )
}

/// 退出提示块（带持久化事实）：**只有真的已落库**才给 `pony resume <id>` 承诺。
///
/// - `Persisted`：续接提示两行照常（第二行为可整行复制的纯命令）；若运行期发生过保存失败，
///   紧跟着如实说明「数据可能丢失」；
/// - `NotPersisted`：
///   - `save_failure_observed == false`（未产生新会话的正常退出）：仅输出 1 行面向用户的简洁提示；
///   - `save_failure_observed == true`：不给续接命令，完整输出 3 行诊断（未落库 + 数据可能丢失 + 日志位置）；
/// - `restore_incomplete`：终端自救命令恒排在最后（它和会话内容无关）。
///
/// 纯字符串函数：数据采集全部由调用点完成（本模块不碰 IO），因此可直接单测。
#[expect(clippy::fn_params_excessive_bools, reason = "保持既有显式布尔开关参数签名以维持调用契约")]
pub fn resume_hint_block_with_evidence(
    session_id: &str,
    restore_incomplete: bool,
    evidence: PersistenceEvidence,
    save_failure_observed: bool,
    runtime_log_display: &str,
) -> String {
    let log_pointer = runtime_log_display.trim();
    let mut lines: Vec<String> = Vec::new();
    match evidence {
        PersistenceEvidence::Persisted => {
            lines.push(resume_hint_line(session_id));
            if save_failure_observed {
                lines.push(if log_pointer.is_empty() {
                    "注意：本次运行期间发生过保存失败，最近的内容可能未完整落库（数据可能丢失）。"
                        .to_string()
                } else {
                    format!(
                        "注意：本次运行期间发生过保存失败，最近的内容可能未完整落库（数据可能丢失）；详见 {log_pointer}"
                    )
                });
            }
        }
        PersistenceEvidence::NotPersisted => {
            if save_failure_observed {
                lines.push(format!(
                    "本次会话没有可恢复历史：{session_id} 在会话库里没有可用记录（未落库或历史为空），无法续接。"
                ));
                lines.push(
                    "本次运行期间发生过保存失败：你输入的内容可能已经丢失（数据可能丢失）。"
                        .to_string(),
                );
                lines.push(if log_pointer.is_empty() {
                    "原因与退出信息见 pony TUI 运行日志。".to_string()
                } else {
                    format!("原因与退出信息见 {log_pointer}")
                });
            } else {
                lines.push("本次未产生新会话，已退出。".to_string());
            }
        }
    }
    if restore_incomplete {
        lines.push(terminal_recovery_hint_line());
    }
    lines.join("\n")
}

/// ADR 0075 C10：读取「最近一次还原是否不完整」（幂等，默认 false）。
pub fn terminal_restore_incomplete() -> bool {
    TERMINAL_RESTORE_INCOMPLETE.load(Ordering::SeqCst)
}

/// 把续接提示写到真实终端（stdout 被重定向时仍能送达）。
///
/// 调用时机：**终端还原之后**。提前写会落进备用屏，用户退出后根本看不到。
/// ADR 0075：还原不完整时在续接行后追加手工恢复命令，给出可自行执行的自救路径。
pub fn print_resume_hint(session_id: &str) {
    print_resume_hint_with_evidence(session_id, PersistenceEvidence::Persisted, false, "");
}

/// 退出提示（带持久化事实）：调用点必须先**确认**该 id 真的落库，再决定给不给续接承诺。
///
/// 写入通道与 `write_hint_block` 同源；`print_resume_hint` 是它的「无失败、已落库」特例。
#[expect(clippy::fn_params_excessive_bools, reason = "保持既有显式布尔开关参数签名以维持调用契约")]
pub fn print_resume_hint_with_evidence(
    session_id: &str,
    evidence: PersistenceEvidence,
    save_failure_observed: bool,
    runtime_log_display: &str,
) {
    let restore_incomplete = terminal_restore_incomplete();
    let block = resume_hint_block_with_evidence(
        session_id,
        restore_incomplete,
        evidence,
        save_failure_observed,
        runtime_log_display,
    );
    let line_ending = if restore_incomplete {
        HintLineEnding::CrLf
    } else {
        HintLineEnding::Lf
    };
    write_hint_block(&block, line_ending);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HintLineEnding {
    Lf,
    CrLf,
}

fn format_hint_block_for_terminal(block: &str, line_ending: HintLineEnding) -> String {
    match line_ending {
        HintLineEnding::CrLf => format!("\r\n{}\r\n", block.replace('\n', "\r\n")),
        HintLineEnding::Lf => format!("\n{block}\n"),
    }
}

fn write_hint_block(block: &str, line_ending: HintLineEnding) {
    let text = format_hint_block_for_terminal(block, line_ending);
    let _ = io::stdout().flush();
    if let Err(error) = write_restore_bytes(text.as_bytes()) {
        eprintln!("[pony-tui] 退出提示写入失败：{error}");
    }
}

/// C7/C8：退出清理计划（取消在飞 turn → 有界等待 → 终端还原 → 打印 resume 提示 → 退出）。
/// `inflight_turn=true` 时计划必须包含 cancel；等待上限由 NFR 基准 external_call_timeout_ms 约束。
#[expect(clippy::fn_params_excessive_bools, reason = "保持既有显式布尔开关参数签名以维持调用契约")]
pub fn exit_cleanup_plan(inflight_turn: bool, timeout_ms: u64) -> Vec<&'static str> {
    let _bounded_timeout_ms = timeout_ms.min(3000);
    if inflight_turn {
        vec!["cancel", "wait", "restore", "hint", "exit"]
    } else {
        vec!["wait", "restore", "hint", "exit"]
    }
}

#[cfg(unix)]
pub fn restore_terminal_modes() {
    // stdout 可能仍有未刷出的帧：先刷干净，避免还原串被后续帧覆盖。
    let _ = io::stdout().flush();
    let input_ok = match write_restore_bytes(TERMINAL_INPUT_MODES_RESET) {
        Ok(()) => true,
        Err(error) => {
            eprintln!("[pony-tui] 终端还原（输入模式）失败：{error}");
            false
        }
    };
    if let Err(error) = disable_raw_mode() {
        eprintln!("[pony-tui] disable_raw_mode 失败：{error}");
    }
    let screen_ok = match write_restore_bytes(TERMINAL_SCREEN_RESET) {
        Ok(()) => true,
        Err(error) => {
            eprintln!("[pony-tui] 终端还原（备用屏/光标）失败：{error}");
            false
        }
    };
    // ADR 0075：输入侧与屏幕侧还原串都送达才算完整；否则退出提示附手工恢复命令。
    TERMINAL_RESTORE_INCOMPLETE.store(!(input_ok && screen_ok), Ordering::SeqCst);
}

/// Windows 走 crossterm 命令（老 conhost 下 ANSI 直写不可靠，需走其 WinAPI 分支）。
#[cfg(not(unix))]
pub fn restore_terminal_modes() {
    // Windows 分支逐条 crossterm 命令无可靠失败回传，统一标记「已完整还原」（不附恢复命令）。
    TERMINAL_RESTORE_INCOMPLETE.store(false, Ordering::SeqCst);
    let mut out = io::stdout();
    let _ = execute!(out, crossterm::event::PopKeyboardEnhancementFlags);
    let _ = execute!(out, crossterm::event::DisableBracketedPaste);
    if let Err(error) = disable_raw_mode() {
        eprintln!("[pony-tui] 终端还原（raw mode）失败：{error}");
    }
    let _ = execute!(
        out,
        crossterm::terminal::LeaveAlternateScreen,
        crossterm::event::DisableMouseCapture,
        crossterm::cursor::Show
    );
}

/// 主线程上下文里的挂起：完整还原终端后 `raise(SIGSTOP)`。
///
/// 为什么必须由按键路径主动触发：raw mode 由 `cfmakeraw` 建立，它清掉了 `ISIG`，
/// 于是 Ctrl+Z **不会**产生 SIGTSTP 信号，而是作为 `Char('z')+CONTROL` 从 crossterm
/// 送到事件循环。`handle_sigtstp_signal` 只覆盖「外部 `kill -TSTP` / 未进 raw 的窗口」；
/// 用户真正按 Ctrl+Z 的路径是这里。
///
/// 这里用 [`restore_terminal_modes`] 而非信号版还原：主线程上下文可 flush、可报错、
/// 能清 crossterm 的 raw mode 缓存（否则重入时 `enable_raw_mode` 会静默 no-op）。
/// 恢复执行由 SIGCONT → `REFRESH_REQUESTED` → [`terminal_reentry_plan`] 完成。
#[cfg(unix)]
pub fn suspend_tui() {
    restore_terminal_modes();
    // SAFETY: `raise(SIGSTOP)` is async-signal-safe and suspends the current process.
    unsafe {
        libc::raise(libc::SIGSTOP);
    }
}

/// 非 unix（Windows）无 POSIX 作业控制：Ctrl+Z 不挂起（保持原行为，按键照常插入）。
#[cfg(not(unix))]
pub fn suspend_tui() {}

/// 终端重入（SIGCONT 唤醒 / Ctrl+Z 后 `fg`）必须按序重建的终端能力。
///
/// 挂起时 [`restore_terminal_for_signal`] 拆掉了 raw mode、备用屏与全部输入侧协议；
/// 恢复执行时若只 `enable_raw_mode` 就接着画帧，画面会落进用户 shell 的主屏滚屏区。
/// 因此把「装回哪些能力、什么顺序」表达成显式清单：顺序本身是契约（与启动初始化同序），
/// 且可在无 TTY 环境直接断言，不必伪造终端。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalReentryStep {
    /// 重进 raw mode（挂起时 `tcsetattr` 已回原 termios）。
    RawMode,
    /// 重建 kitty 键盘增强协议栈（还原串弹栈三次后栈已空，必须重新 push）。
    KeyboardEnhancement,
    /// 重进备用屏（挂起时已发 `ESC[?1049l`）。
    AlternateScreen,
    /// 重新开启鼠标捕获（仅当用户未用 F2 主动关闭）。
    MouseCapture,
    /// 重新开启 bracketed paste。
    BracketedPaste,
    /// 清空物理终端 + 失效渲染缓存，强制整屏重绘（备用屏内容已随挂起丢失）。
    ClearAndRedraw,
}

/// 终端重入计划。顺序与启动初始化一致，`ClearAndRedraw` 恒在末尾。
///
/// `mouse_capture=false`（用户按 F2 关过）时跳过鼠标重建：恢复执行不得悄悄改回用户选择。
#[expect(clippy::fn_params_excessive_bools, reason = "保持既有显式布尔开关参数签名以维持调用契约")]
pub fn terminal_reentry_plan(mouse_capture: bool) -> Vec<TerminalReentryStep> {
    // **顺序不变量（B277）**：`KeyboardEnhancement` 必须排在 `AlternateScreen` 之后，
    // 与启动路径同序。pty 代理层（herdr）在 pane 进入备用屏时会清掉逐 pane 记录的
    // kitty 标志，push 早于备用屏会被作废 ⇒ Shift+Enter 退回 modifyOtherKeys 编码而
    // crossterm 不解析（按键静默丢失）。回归守卫见 `tui_signal_reentry.rs`。
    let mut plan = vec![
        TerminalReentryStep::RawMode,
        TerminalReentryStep::AlternateScreen,
        TerminalReentryStep::KeyboardEnhancement,
    ];
    if mouse_capture {
        plan.push(TerminalReentryStep::MouseCapture);
    }
    plan.push(TerminalReentryStep::BracketedPaste);
    plan.push(TerminalReentryStep::ClearAndRedraw);
    plan
}

/// 重入时**强制**重进 raw mode。
///
/// 为什么不能直接 `enable_raw_mode()`：crossterm 在「它自认为已处于 raw mode」时
/// 直接返回 `Ok(())`（`TERMINAL_MODE_PRIOR_RAW_MODE` 有值即早退）。而 SIGTSTP 处理器
/// 是用 `tcsetattr` 直接把 termios 改回原值的（信号上下文里不能用 crossterm 的
/// 带锁实现），于是 crossterm 的缓存与真实状态分叉：`fg` 之后单发 `enable_raw_mode`
/// 会静默 no-op，终端停在 cooked mode 而 TUI 继续画帧 —— 按键全被 tty 回显成正文。
///
/// 故先 `disable_raw_mode()` 让 crossterm 清掉缓存（对已被处理器还原的 termios 是幂等的），
/// 再真正 `enable_raw_mode()`。
pub fn reenter_raw_mode() -> io::Result<()> {
    let _ = disable_raw_mode();
    enable_raw_mode()
}

/// 按 [`terminal_reentry_plan`] 逐项重建终端。
///
/// 键盘增强协议 push 失败不返回错误：部分终端不支持，降级为传统键码是既有约定
/// （与启动路径同口径），不应因此中断整个重建。
pub fn apply_terminal_reentry<B>(
    terminal: &mut Terminal<B>,
    steps: &[TerminalReentryStep],
) -> io::Result<()>
where
    B: ratatui::backend::Backend + io::Write,
{
    for step in steps {
        match step {
            TerminalReentryStep::RawMode => reenter_raw_mode()?,
            TerminalReentryStep::KeyboardEnhancement => {
                if let Some(flags) = keyboard_enhancement_push_flags() {
                    let _ = execute!(terminal.backend_mut(), PushKeyboardEnhancementFlags(flags));
                }
            }
            TerminalReentryStep::AlternateScreen => {
                execute!(terminal.backend_mut(), EnterAlternateScreen)?;
            }
            TerminalReentryStep::MouseCapture => {
                execute!(terminal.backend_mut(), EnableMouseCapture)?;
            }
            TerminalReentryStep::BracketedPaste => {
                execute!(terminal.backend_mut(), EnableBracketedPaste)?;
            }
            TerminalReentryStep::ClearAndRedraw => terminal.clear()?,
        }
    }
    Ok(())
}

/// 契约 F-D 加固：panic 也先还原终端。
///
/// `TerminalGuard` 的 Drop 覆盖不到 abort / hook 侧 abort 的路径；panic hook 在 unwind 最外层
/// 之前运行，是"进程要死了也要把终端交还"的最后一道闸。与 guard 的还原互为幂等。
pub fn install_panic_restore_hook() {
    // 终端属主是主线程：只有主线程 panic 才代表「这个进程要带着终端一起死了」。
    // 轮次线程 / 输入线程等 worker 的 panic 由 `catch_unwind` 兜底，TUI 仍在运行；
    // 若此处无条件还原，会把 raw mode / 备用屏 / kitty 键盘协议栈提前拆掉，
    // 界面还活着但按键已被 tty 回显成 `^[[13u`、`^[[99;5u` 这类字面垃圾
    // （herdr/tmux 下 `\x1b[<1u` 弹栈还可能不被识别，协议残留更久）。
    let terminal_owner = std::thread::current().id();
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if std::thread::current().id() == terminal_owner {
            restore_terminal_modes();
        }
        previous(info);
    }));
}

/// 终端标准输出写缓冲容量（64 KiB）：合并单帧内多次 ANSI 序列写出，减少 tty/SSH write syscall。
pub const TUI_STDOUT_BUF_CAPACITY: usize = 64 * 1024;

/// 带用户态缓冲的标准输出句柄。
pub type TuiStdout = std::io::BufWriter<std::io::Stdout>;

/// 生产 TUI 使用的终端实例类型（缓冲 stdout 后端）。
pub type TuiTerminal = Terminal<ratatui::backend::CrosstermBackend<TuiStdout>>;

/// 创建带 64 KiB 缓冲后端的 TUI 终端实例。
pub fn new_tui_terminal(stdout: std::io::Stdout) -> io::Result<TuiTerminal> {
    let buffered = std::io::BufWriter::with_capacity(TUI_STDOUT_BUF_CAPACITY, stdout);
    let backend = ratatui::backend::CrosstermBackend::new(buffered);
    Terminal::new(backend)
}

/// 以 DEC Synchronized Output（`ESC[?2026h` .. `ESC[?2026l`）包裹单帧绘制。
///
/// - 支持 `?2026` 的终端（Ghostty / Kitty / WezTerm / iTerm2 / Foot / 新版 tmux 等）会把整帧作为原子更新提交，消除撕裂与中间态闪烁；
/// - 不支持该私有模式的终端按 ECMA-48 静默忽略；
/// - 即使 `terminal.draw` 返回错误，也无条件补发 `EndSynchronizedUpdate` 并 flush，防止终端停留在冻结态。
pub fn draw_synchronized<B, F>(terminal: &mut Terminal<B>, f: F) -> io::Result<()>
where
    B: ratatui::backend::Backend + io::Write,
    F: FnOnce(&mut ratatui::Frame<'_>),
{
    let mut unit = ();
    draw_synchronized_with_post(terminal, &mut unit, |frame, ()| f(frame), |_, ()| Ok(()))
}

/// 与 [`draw_synchronized`] 相同，但允许在 `EndSynchronizedUpdate` 之前向同一后端写入后置图形序列（如 Kitty / iTerm2 像素覆盖层）。
pub fn draw_synchronized_with_post<B, S, F, P>(
    terminal: &mut Terminal<B>,
    state: &mut S,
    f: F,
    post_draw: P,
) -> io::Result<()>
where
    B: ratatui::backend::Backend + io::Write,
    F: FnOnce(&mut ratatui::Frame<'_>, &mut S),
    P: FnOnce(&mut B, &mut S) -> io::Result<()>,
{
    crossterm::queue!(
        terminal.backend_mut(),
        crossterm::terminal::BeginSynchronizedUpdate
    )?;
    let draw_result = terminal.draw(|frame| f(frame, state)).map(|_| ());
    let post_result = if draw_result.is_ok() {
        post_draw(terminal.backend_mut(), state)
    } else {
        Ok(())
    };
    let end_result = crossterm::execute!(
        terminal.backend_mut(),
        crossterm::terminal::EndSynchronizedUpdate
    );
    draw_result?;
    post_result?;
    end_result?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_hint_block_normalizes_crlf_when_restore_incomplete() {
        let block = "继续该会话请运行：\npony resume pa_123";
        assert_eq!(
            format_hint_block_for_terminal(block, HintLineEnding::Lf),
            "\n继续该会话请运行：\npony resume pa_123\n"
        );
        assert_eq!(
            format_hint_block_for_terminal(block, HintLineEnding::CrLf),
            "\r\n继续该会话请运行：\r\npony resume pa_123\r\n"
        );
    }

    #[test]
    fn draw_synchronized_wraps_frame_with_dec_2026_markers() {
        let mut sink: Vec<u8> = Vec::new();
        {
            let backend = ratatui::backend::CrosstermBackend::new(&mut sink);
            let options = ratatui::TerminalOptions {
                viewport: ratatui::Viewport::Fixed(ratatui::layout::Rect::new(0, 0, 20, 4)),
            };
            let mut terminal = Terminal::with_options(backend, options).expect("in-memory terminal");
            draw_synchronized(&mut terminal, |frame| {
                let area = frame.area();
                frame.render_widget(ratatui::widgets::Paragraph::new("hello"), area);
            })
            .expect("draw_synchronized");
        }
        let begin = b"\x1b[?2026h";
        let end = b"\x1b[?2026l";
        let begin_pos = sink
            .windows(begin.len())
            .position(|w| w == begin)
            .expect("must emit BeginSynchronizedUpdate");
        let end_pos = sink
            .windows(end.len())
            .rposition(|w| w == end)
            .expect("must emit EndSynchronizedUpdate");
        assert!(begin_pos < end_pos, "BeginSynchronizedUpdate must precede EndSynchronizedUpdate");
        assert!(
            TERMINAL_SCREEN_RESET
                .windows(end.len())
                .any(|w| w == end),
            "TERMINAL_SCREEN_RESET must defensively close ?2026l"
        );
    }
}
