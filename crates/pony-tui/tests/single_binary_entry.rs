//! L2-T 功能验收（单二进制 `pony` 入口 · P1）：契约 C1/C2/C4/C5/C6/C7/C9。
//!
//! 契约真值源：`.dev-team/contract-matrix-single-binary-pony.md` §1（v2 裁决版）。
//! 覆盖映射：
//! - C1：`pony_tui::{route_args, EntryRoute, CliAction}` 导出面 + 纯函数确定性；
//! - C2：首参数路由矩阵（`Tui` / `TuiAction(parse_cli_action(..))` / `Cli`）；
//! - C4：`pony` 子进程可见文本按程序名渲染（含 `pony` 语义、不含 `ponycli`）；
//! - C5：`pony` 无参非 TTY 走 TUI 路径（exit 1 + 既有非 TTY 提示，不出现 CLI `Usage:`）；
//! - C6：`pony --version` / `pony --help` 保持既有 TUI 契约；
//! - C7：`pony -p` / `pony --bogus` 走 CLI 解析（exit 2 + CLI 错误语义，不出现 `TUI Error`）；
//! - C9：`ponycli` 兼容壳旧契约（`--version` / `--help`）不被破坏。
//!
//! 子进程一律 `stdin(Stdio::null())`（非 TTY）；所有断言均对真实输出/退出码做，
//! 无 `#[ignore]`、无恒真断言。

use std::path::Path;
use std::process::{Command, Output, Stdio};

use pony_tui::{parse_cli_action, route_args, CliAction, EntryRoute};

/// 被测主二进制（`pony-tui` 的 `[[bin]] name = "pony"`，cargo 注入）。
const PONY_BIN: &str = env!("CARGO_BIN_EXE_pony");

fn argv(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_string()).collect()
}

/// 以**非 TTY**（stdin=null、stdout/stderr 管道）运行任意二进制。
fn run_non_tty(bin: impl AsRef<Path>, args: &[&str]) -> Output {
    Command::new(bin.as_ref())
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap_or_else(|err| panic!("spawn {} 失败: {err}", bin.as_ref().display()))
}

fn run_pony(args: &[&str]) -> Output {
    run_non_tty(PONY_BIN, args)
}

fn stdout_text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr_text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// 用户可见输出 = stdout + stderr（C4 口径「可见输出」合并两流）。
fn combined_text(output: &Output) -> String {
    format!("{}\n{}", stdout_text(output), stderr_text(output))
}

fn exit_code(output: &Output) -> i32 {
    output
        .status
        .code()
        .unwrap_or_else(|| panic!("子进程必须正常退出（非信号终止），status={:?}", output.status))
}

/// C4 红线：用户可见文本中不得再出现旧程序名 `ponycli`（大小写不敏感）。
fn assert_no_legacy_program_name(output: &Output, context: &str) {
    let text = combined_text(output);
    assert!(
        !text.to_lowercase().contains("ponycli"),
        "[{context}] 可见输出不得含旧程序名 `ponycli`，实际输出:\n{text}"
    );
}

// ───────────────────────────── C1 / C2：纯函数路由矩阵 ─────────────────────────────

#[test]
fn c1_route_args_contract_surface_and_empty_argv_is_tui() {
    // Arrange
    let empty: Vec<String> = Vec::new();

    // Act
    let route = route_args(&empty);

    // Assert：空 argv → Tui；三态可构造/可比较（C1 契约面）
    assert_eq!(route, EntryRoute::Tui, "空 argv 必须路由到交互 TUI");
    let _cli: EntryRoute = EntryRoute::Cli;
    let _tui_action: EntryRoute = EntryRoute::TuiAction(CliAction::Version);
}

#[test]
fn c2_tui_action_first_args_delegate_to_parse_cli_action() {
    // Arrange：契约 C2 列出的 TUI 动作首参数 + 边界组合
    let cases: &[&[&str]] = &[
        &["resume"],
        &["resume", "session-abc"],
        &["resume", "-x"],
        &["update"],
        &["update", "--check"],
        &["update", "--bogus"],
        &["update", "--pin"],
        &["--version"],
        &["-V"],
        &["--help"],
        &["-h"],
        &["--doctor"],
        &["--demo-ask-user"],
    ];

    for case in cases {
        // Act
        let args = argv(case);
        let route = route_args(&args);

        // Assert：TuiAction(X) 且 X 与 parse_cli_action 逐字相等（既有 TUI 动作语义不变）
        let expected = EntryRoute::TuiAction(parse_cli_action(&args));
        assert_eq!(route, expected, "argv={case:?} 路由结果必须等于 TuiAction(parse_cli_action)");
    }
}

#[test]
fn c2_tui_action_spot_checks_keep_existing_semantics() {
    // Arrange / Act / Assert：每个首参数的既有动作语义（行为/文案/退出码逐字不变的前提）
    let cases: &[(&[&str], CliAction)] = &[
        (&["--version"], CliAction::Version),
        (&["-V"], CliAction::Version),
        (&["--help"], CliAction::Help),
        (&["-h"], CliAction::Help),
        (&["--doctor"], CliAction::Doctor),
        (&["--demo-ask-user"], CliAction::DemoAskUser),
        (&["resume"], CliAction::ResumeTui(None)),
        (
            &["resume", "session-abc"],
            CliAction::ResumeTui(Some("session-abc".to_string())),
        ),
    ];
    for (case, expected) in cases {
        let args = argv(case);
        assert_eq!(
            route_args(&args),
            EntryRoute::TuiAction(expected.clone()),
            "argv={case:?} 必须保持既有 TUI 动作语义"
        );
    }

    // 非法参数组合仍是 TuiAction(Invalid(..))（不得因首参数命中而静默落到 CLI）
    let invalid_cases: &[&[&str]] = &[&["resume", "-x"], &["update", "--bogus"], &["update", "--pin"]];
    for case in invalid_cases {
        let args = argv(case);
        let route = route_args(&args);
        assert_eq!(
            route,
            EntryRoute::TuiAction(parse_cli_action(&args)),
            "argv={case:?} 必须等于 TuiAction(parse_cli_action)"
        );
        assert!(
            matches!(route, EntryRoute::TuiAction(CliAction::Invalid(_))),
            "argv={case:?} 必须解析为 TuiAction(Invalid)，实际 {route:?}"
        );
    }
}

#[test]
fn c2_cli_first_args_route_to_cli_branch() {
    // Arrange：契约 C2 列举的「其余任何参数」样本
    let cases: &[&[&str]] = &[
        &[""],
        &["--"],
        &["-p", "hi"],
        &["--output-format", "jsonl"],
        &["init"],
        &["serve"],
        &["sessions", "backfill"],
        &["models", "list"],
        &["acp", "--list"],
        &["config", "effective"],
        &["plugin", "list"],
        &["node", "connect"],
        &["hello"],
        &["--bogus"],
        &["-p"],
        &["--output-format"],
    ];

    for case in cases {
        // Act
        let args = argv(case);
        let route = route_args(&args);

        // Assert
        assert_eq!(route, EntryRoute::Cli, "argv={case:?} 必须路由到 CLI 分支");
    }
}

#[test]
fn c1_route_args_is_deterministic_for_repeated_calls() {
    // Arrange：覆盖三类路由的代表输入
    let probes: Vec<Vec<String>> = vec![
        Vec::new(),
        argv(&["--version"]),
        argv(&["-p", "hi"]),
        argv(&["update", "--pin"]),
        argv(&["sessions", "backfill"]),
        argv(&[""]),
    ];

    for probe in &probes {
        // Act
        let first = route_args(probe);
        let second = route_args(probe);

        // Assert：纯函数确定性（&[String] 不可变签名在编译期保证无副作用）
        assert_eq!(first, second, "route_args 对同一输入必须确定性返回，argv={probe:?}");
    }
}

// ───────────────────────────── C4：程序名渲染（子进程） ─────────────────────────────

#[test]
fn c4_pony_help_renders_pony_program_name_and_no_legacy_name() {
    // Arrange / Act
    let output = run_pony(&["--help"]);

    // Assert：TUI 帮助（C6）以 `pony` 呈现，且不再出现 `ponycli`
    assert_eq!(exit_code(&output), 0, "pony --help 必须退出 0，stderr={}", stderr_text(&output));
    assert_no_legacy_program_name(&output, "pony --help");
    assert!(
        stdout_text(&output).contains("pony "),
        "pony --help 必须以 `pony` 作为程序名语义输出，实际 stdout:\n{}",
        stdout_text(&output)
    );
    assert!(
        stdout_text(&output).contains("用法: pony"),
        "pony --help 必须保留既有 TUI 用法行 `用法: pony`，实际 stdout:\n{}",
        stdout_text(&output)
    );
}

#[test]
fn c4_pony_cli_subcommand_help_renders_pony_usage_and_no_legacy_name() {
    // Arrange：CLI 各子命令帮助（含早期拦截的维护/宿主/服务子命令）
    let cases: &[(&[&str], &str)] = &[
        (&["sessions", "--help"], "Usage: pony "),
        (&["acp", "--help"], "Usage: pony acp"),
        (&["plugin", "--help"], "Usage: pony plugin"),
        (&["serve", "--help"], "Usage: pony serve"),
    ];

    for (case, expected_usage) in cases {
        // Act
        let output = run_pony(case);
        let text = combined_text(&output);

        // Assert：exit 0 + usage 行以 `pony` 渲染 + 不含旧名
        assert_eq!(
            exit_code(&output),
            0,
            "argv={case:?} 帮助必须退出 0，实际 stderr={}",
            stderr_text(&output)
        );
        assert!(
            text.contains(expected_usage),
            "argv={case:?} 必须含 `{expected_usage}`，实际可见输出:\n{text}"
        );
        assert_no_legacy_program_name(&output, &format!("pony {}", case.join(" ")));
    }
}

// ───────────────────────────── C5：无参非 TTY 走 TUI 路径 ─────────────────────────────

#[test]
fn c5_pony_no_args_non_tty_enters_tui_path_and_exits_one() {
    // Arrange / Act
    let output = run_pony(&[]);

    // Assert：exit 1 + 既有 TUI 非 TTY 提示关键字；不得进入 CLI 用法输出
    assert_eq!(exit_code(&output), 1, "pony 无参（非 TTY）必须退出 1");
    let text = combined_text(&output);
    assert!(
        text.contains("不是交互式终端"),
        "必须含既有 TUI 非 TTY 提示关键字，实际输出:\n{text}"
    );
    assert!(text.contains("TUI 无法启动"), "必须含既有 TUI 非 TTY 提示关键字，实际输出:\n{text}");
    assert!(!text.contains("Usage:"), "无参路径不得出现 CLI `Usage:` 用法输出，实际输出:\n{text}");
    assert!(
        !text.contains("Argument Error"),
        "无参路径不得进入 CLI 参数解析错误，实际输出:\n{text}"
    );
}

// ───────────────────────────── C6：既有 TUI 动作契约 ─────────────────────────────

#[test]
fn c6_pony_version_prints_two_line_tui_banner_and_exits_zero() {
    // Arrange / Act
    let output = run_pony(&["--version"]);

    // Assert
    assert_eq!(exit_code(&output), 0, "pony --version 必须退出 0，stderr={}", stderr_text(&output));
    let stdout = stdout_text(&output);
    let mut lines = stdout.lines();
    let first = lines.next().unwrap_or_else(|| panic!("pony --version 无 stdout 首行"));
    let second = lines.next().unwrap_or_else(|| panic!("pony --version 无 stdout 第二行"));
    assert!(first.starts_with("pony "), "首行必须以 `pony ` 开头，实际 {first:?}");
    assert!(first.contains(" · "), "首行必须含 ` · <os>-<arch>`，实际 {first:?}");
    assert!(second.contains("binary:"), "第二行必须含 `binary:`，实际 {second:?}");

    // `-V` 与 `--version` 等价（C2 路由后既有行为不变）
    let short = run_pony(&["-V"]);
    assert_eq!(exit_code(&short), 0, "pony -V 必须退出 0");
    assert_eq!(
        stdout_text(&short).lines().next(),
        Some(first),
        "pony -V 首行必须与 pony --version 首行一致"
    );
}

#[test]
fn c6_pony_help_prints_existing_tui_help_and_exits_zero() {
    // Arrange / Act
    let output = run_pony(&["--help"]);

    // Assert：既有 TUI 帮助关键字 + exit 0
    assert_eq!(exit_code(&output), 0, "pony --help 必须退出 0，stderr={}", stderr_text(&output));
    let stdout = stdout_text(&output);
    assert!(
        stdout.contains("交互式 TUI Agent"),
        "pony --help 必须输出既有 TUI 帮助标题，实际 stdout:\n{stdout}"
    );
    assert!(stdout.contains("用法: pony"), "pony --help 必须含 `用法: pony`，实际 stdout:\n{stdout}");
    assert!(
        stdout.contains("--doctor") && stdout.contains("resume"),
        "pony --help 必须保留既有 TUI 选项说明，实际 stdout:\n{stdout}"
    );
}

// ───────────────────────────── C7：带 CLI 参数走 CLI 解析器 ─────────────────────────────

#[test]
fn c7_pony_unknown_flag_uses_cli_parser_and_exits_two() {
    // Arrange / Act
    let output = run_pony(&["--bogus"]);
    let text = combined_text(&output);

    // Assert：exit 2 + CLI 用法错误语义（非 TUI 错误路径）
    assert_eq!(exit_code(&output), 2, "pony --bogus 必须退出 2，实际输出:\n{text}");
    assert!(text.contains("unknown argument"), "必须含 CLI 解析器语义 `unknown argument`，实际输出:\n{text}");
    assert!(text.contains("Argument Error"), "必须含 CLI 错误前缀 `Argument Error`，实际输出:\n{text}");
    assert!(!text.contains("TUI Error"), "不得走 TUI 错误路径（`TUI Error`），实际输出:\n{text}");
    assert!(!text.contains("不是交互式终端"), "不得落入 TUI 非 TTY 分支，实际输出:\n{text}");
    assert_no_legacy_program_name(&output, "pony --bogus");
}

#[test]
fn c7_pony_missing_prompt_value_uses_cli_parser_and_exits_two() {
    // Arrange / Act
    let output = run_pony(&["-p"]);
    let text = combined_text(&output);

    // Assert：exit 2 + 缺值错误语义 + stdout 不含 TUI 帮助
    assert_eq!(exit_code(&output), 2, "pony -p 必须退出 2，实际输出:\n{text}");
    assert!(text.contains("requires a value"), "必须含 CLI 解析器语义 `requires a value`，实际输出:\n{text}");
    assert!(text.contains("Argument Error"), "必须含 CLI 错误前缀 `Argument Error`，实际输出:\n{text}");
    assert!(!text.contains("TUI Error"), "不得走 TUI 错误路径（`TUI Error`），实际输出:\n{text}");
    assert!(
        !stdout_text(&output).contains("交互式 TUI Agent"),
        "stdout 不得含 TUI 帮助，实际 stdout:\n{}",
        stdout_text(&output)
    );
    assert_no_legacy_program_name(&output, "pony -p");
}

// ───────────────────────────── C9：ponycli 兼容壳旧契约 ─────────────────────────────

/// `<major>.<minor>.<patch>` 形态校验（不写死版本号，避免跨 crate 版本耦合）。
fn assert_semver(token: &str, context: &str) {
    let core = token.split(['-', '+']).next().unwrap_or_default();
    let parts: Vec<&str> = core.split('.').collect();
    assert!(
        parts.len() == 3
            && parts
                .iter()
                .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit())),
        "{context}: 版本号必须是 semver 形态，实际 {token:?}"
    );
}

#[test]
fn c9_ponycli_compat_shell_keeps_legacy_version_and_help_contract() {
    // Arrange
    let bin = pony_test_support::ponycli_bin();

    // Act：--version
    let version = run_non_tty(&bin, &["--version"]);

    // Assert：首行 `ponycli <semver>`（与既有 ponycli_version_test 同口径），exit 0
    assert_eq!(
        exit_code(&version),
        0,
        "ponycli --version 必须退出 0，stderr={}",
        stderr_text(&version)
    );
    let stdout = stdout_text(&version);
    let first_line = stdout
        .lines()
        .next()
        .unwrap_or_else(|| panic!("ponycli --version 无 stdout 首行"));
    let version_token = first_line
        .strip_prefix("ponycli ")
        .unwrap_or_else(|| panic!("ponycli --version 首行必须以 `ponycli ` 开头，实际 {first_line:?}"));
    assert_semver(version_token.trim(), "ponycli --version");

    // Act：--help
    let help = run_non_tty(&bin, &["--help"]);
    let help_text = combined_text(&help);

    // Assert：exit 0 + 保持旧程序名 `Usage: ponycli`
    assert_eq!(
        exit_code(&help),
        0,
        "ponycli --help 必须退出 0，stderr={}",
        stderr_text(&help)
    );
    assert!(
        help_text.contains("Usage: ponycli "),
        "ponycli --help 必须保持旧契约 `Usage: ponycli`，实际可见输出:\n{help_text}"
    );
}
