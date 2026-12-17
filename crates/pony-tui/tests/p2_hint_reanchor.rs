//! wave-p2 红相验收测试：非 TTY 启动提示与 doctor hint 重锚（`pony -p` / `pony --help`）。
//!
//! 契约真值源：`.dev-team/contract-matrix-wave-p2-pony-hint-reanchor.md` §1。
//! 覆盖映射：
//! - C-P2-1：`c_p2_1_pony_non_tty_hint_reanchored`（`pony` 无参非 TTY → exit 1 + 新引导，无 `ponycli`）
//! - C-P2-2：`c_p2_2_pony_doctor_non_tty_hint_reanchored`（`pony --doctor` 非 TTY → exit 1 + `[fail] stdio` 新引导）
//! - C-P2-5：`c_p2_5_legacy_contracts_not_regressed`（`pony --help` / `ponycli --help` / `pony --bogus` 旧契约）
//!
//! 子进程一律 `stdin(Stdio::null())`（非 TTY）+ `env_clear` 隔离最小环境，
//! 所有断言均对真实输出/退出码做，无 `#[ignore]`、无恒真断言。

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// 被测主二进制（`pony-tui` 的 `[[bin]] name = "pony"`，cargo 注入）。
const PONY_BIN: &str = env!("CARGO_BIN_EXE_pony");

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

/// 本测试自建的唯一临时目录；Drop 时无条件清理（忽略错误）。
struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    fn new(label: &str) -> Self {
        let pid = std::process::id();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("pony-p2-{label}-{pid}-{nanos}-{seq}"));
        std::fs::create_dir_all(&path)
            .unwrap_or_else(|err| panic!("创建隔离临时目录 {} 失败: {err}", path.display()));
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// 以隔离最小环境 + 非 TTY（stdin=null）运行任意二进制。
///
/// 环境：`env_clear` 后仅保留系统 `PATH`，并将 `HOME` / `XDG_CONFIG_HOME` /
/// `XDG_DATA_HOME` / `PONY_AGENT_DATA_DIR` 指向本测试自建唯一临时目录，`TERM=dumb`。
fn run_non_tty_isolated(bin: impl AsRef<Path>, args: &[&str], root: &TempRoot) -> Output {
    let path = root.path();
    let system_path = std::env::var_os("PATH")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| std::ffi::OsString::from("/usr/local/bin:/usr/bin:/bin"));
    Command::new(bin.as_ref())
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear()
        .env("PATH", system_path)
        .env("HOME", path.join("home"))
        .env("XDG_CONFIG_HOME", path.join("xdg-config"))
        .env("XDG_DATA_HOME", path.join("xdg-data"))
        .env("PONY_AGENT_DATA_DIR", path.join("pony-agent-data"))
        .env("TERM", "dumb")
        .output()
        .unwrap_or_else(|err| panic!("spawn {} 失败: {err}", bin.as_ref().display()))
}

fn stdout_text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr_text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// 用户可见输出 = stdout + stderr 合并。
fn combined_text(output: &Output) -> String {
    format!("{}\n{}", stdout_text(output), stderr_text(output))
}

fn exit_code(output: &Output) -> i32 {
    output
        .status
        .code()
        .unwrap_or_else(|| panic!("子进程必须正常退出（非信号终止），status={:?}", output.status))
}

fn assert_contains(haystack: &str, needle: &str, context: &str, output: &Output) {
    assert!(
        haystack.contains(needle),
        "[{context}] 期望包含 {needle:?}，实际输出:\n{}",
        combined_text(output)
    );
}

// ───────────────────────────── C-P2-1：pony 非 TTY 启动提示 ─────────────────────────────

#[test]
fn c_p2_1_pony_non_tty_hint_reanchored() {
    // Arrange
    let root = TempRoot::new("c-p2-1");

    // Act：`pony` 无参，stdin=null（非 TTY）
    let output = run_non_tty_isolated(PONY_BIN, &[], &root);
    let combined = combined_text(&output);

    // Assert：退出码保持 1
    assert_eq!(
        exit_code(&output),
        1,
        "[C-P2-1] `pony` 非 TTY 必须退出 1，实际输出:\n{combined}"
    );
    // Assert：保留可识别诊断关键字
    assert_contains(&combined, "不是交互式终端", "C-P2-1", &output);
    assert_contains(&combined, "TUI 无法启动", "C-P2-1", &output);
    // Assert：引导改为 `pony -p` 非交互调用 + `pony --help`
    assert_contains(&combined, "pony -p", "C-P2-1", &output);
    assert_contains(&combined, "pony --help", "C-P2-1", &output);
    // Assert：用户可见文本不得出现旧程序名 `ponycli`（大小写不敏感）
    assert!(
        !combined.to_lowercase().contains("ponycli"),
        "[C-P2-1] 可见输出不得含旧程序名 `ponycli`，实际输出:\n{combined}"
    );
}

// ───────────────────────────── C-P2-2：pony --doctor stdio 行 ─────────────────────────────

#[test]
fn c_p2_2_pony_doctor_non_tty_hint_reanchored() {
    // Arrange
    let root = TempRoot::new("c-p2-2");

    // Act：`pony --doctor`，stdin=null（非 TTY）
    let output = run_non_tty_isolated(PONY_BIN, &["--doctor"], &root);
    let combined = combined_text(&output);

    // Assert：`fail != 0 ⇒ 1` 语义（非 TTY stdio 触发 fail → exit 1）
    assert_eq!(
        exit_code(&output),
        1,
        "[C-P2-2] `pony --doctor` 非 TTY 必须退出 1，实际输出:\n{combined}"
    );
    // Assert：存在 `[fail] stdio` 行
    let stdio_line = combined
        .lines()
        .find(|line| line.contains("[fail] stdio"))
        .unwrap_or_else(|| {
            panic!("[C-P2-2] 未找到 `[fail] stdio` 行，实际输出:\n{combined}")
        });
    // Assert：该行（及合并输出）引导 `pony -p`
    assert!(
        stdio_line.contains("pony -p"),
        "[C-P2-2] `[fail] stdio` 行必须引导 `pony -p`，实际行: {stdio_line:?}\n完整输出:\n{combined}"
    );
    // Assert：可见文本不得含旧程序名 `ponycli`（大小写不敏感）
    assert!(
        !combined.to_lowercase().contains("ponycli"),
        "[C-P2-2] doctor 输出不得含旧程序名 `ponycli`，实际输出:\n{combined}"
    );
}

// ───────────────────────────── C-P2-5：兼容壳旧契约不回退 ─────────────────────────────

#[test]
fn c_p2_5_legacy_contracts_not_regressed() {
    // Arrange
    let root = TempRoot::new("c-p2-5");

    // Act 1：`pony --help`
    let pony_help = run_non_tty_isolated(PONY_BIN, &["--help"], &root);
    let pony_help_text = combined_text(&pony_help);

    // Assert 1：exit 0 + 既有帮助项 + 不含旧程序名
    assert_eq!(
        exit_code(&pony_help),
        0,
        "[C-P2-5] `pony --help` 必须退出 0，实际输出:\n{pony_help_text}"
    );
    assert_contains(&pony_help_text, "--doctor", "C-P2-5 pony --help", &pony_help);
    assert_contains(&pony_help_text, "resume", "C-P2-5 pony --help", &pony_help);
    assert_contains(
        &pony_help_text,
        "--version",
        "C-P2-5 pony --help",
        &pony_help,
    );
    assert!(
        !pony_help_text.to_lowercase().contains("ponycli"),
        "[C-P2-5] `pony --help` 不得含旧程序名 `ponycli`，实际输出:\n{pony_help_text}"
    );

    // Act 2：`ponycli --help`（兼容壳）
    let ponycli = pony_test_support::ponycli_bin();
    let ponycli_help = run_non_tty_isolated(&ponycli, &["--help"], &root);
    let ponycli_help_text = combined_text(&ponycli_help);

    // Assert 2：exit 0 + 保持旧程序名 `Usage: ponycli `
    assert_eq!(
        exit_code(&ponycli_help),
        0,
        "[C-P2-5] `ponycli --help` 必须退出 0，实际输出:\n{ponycli_help_text}"
    );
    assert_contains(
        &ponycli_help_text,
        "Usage: ponycli ",
        "C-P2-5 ponycli --help",
        &ponycli_help,
    );

    // Act 3：`pony --bogus`（走 CLI 参数错误路径）
    let bogus = run_non_tty_isolated(PONY_BIN, &["--bogus"], &root);
    let bogus_text = combined_text(&bogus);

    // Assert 3：exit 2 + CLI 错误语义，不含 `TUI Error`
    assert_eq!(
        exit_code(&bogus),
        2,
        "[C-P2-5] `pony --bogus` 必须退出 2，实际输出:\n{bogus_text}"
    );
    assert!(
        bogus_text.contains("unknown argument") || bogus_text.contains("Argument Error"),
        "[C-P2-5] `pony --bogus` 必须含 CLI 参数错误语义，实际输出:\n{bogus_text}"
    );
    assert!(
        !bogus_text.contains("TUI Error"),
        "[C-P2-5] `pony --bogus` 不得出现 `TUI Error`，实际输出:\n{bogus_text}"
    );
}
