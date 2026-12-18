//! L2-AT 对抗破坏测试：单二进制 `pony` 入口参数路由与启动分发（契约矩阵 C1/C2/C5/C7）。
//!
//! 三类确定性对抗（零网络、零时序依赖）：
//! 1. 畸形/极端 argv 穿透：`route_args` 必须确定返回且不 panic；首参数不属 TUI 动作集合一律 `Cli`。
//! 2. 子命令伪装/边界混淆：首参数精确匹配集合；`resume`/`update` 等 TUI 动作以 `parse_cli_action`
//!    为真值源（`route_args(args) == EntryRoute::TuiAction(parse_cli_action(args))`）。
//! 3. 进程级安全边界：真实 `pony` 二进制（stdin=null 非 TTY，隔离 HOME、清空环境变量避免触网）
//!    带畸形 CLI 参数必须 fail-fast，不 hang、不进 TUI、不打印 `TUI Error`。
//!
//! `[L2-AT DEGRADED: 无新增IO面]` P1 仅入口参数路由重组，无新增 HTTP/线程/lock 面，
//! 故「超时/延迟/竞态注入」一类对抗项不适用，未伪造。

use pony_tui::{parse_cli_action, route_args, CliAction, EntryRoute};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// 契约 C2 的 TUI 动作首参数集合（精确、大小写敏感）。
const TUI_ACTION_HEADS: &[&str] = &[
    "resume",
    "update",
    "--version",
    "-V",
    "--help",
    "-h",
    "--doctor",
    "--demo-ask-user",
];

fn args(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

fn is_tui_action_head(head: &str) -> bool {
    TUI_ACTION_HEADS.contains(&head)
}

/// 契约 C2 的独立真值：空 argv → `Tui`；首参数命中集合 → `TuiAction(parse_cli_action)`；其余 → `Cli`。
fn expected_route(argv: &[String]) -> EntryRoute {
    match argv.first() {
        None => EntryRoute::Tui,
        Some(head) if is_tui_action_head(head) => EntryRoute::TuiAction(parse_cli_action(argv)),
        Some(_) => EntryRoute::Cli,
    }
}

/// 断言「确定返回 + 不 panic + 与契约真值一致 + 首参数分类正确」。
fn assert_route(argv: &[String]) {
    let first = route_args(argv);
    let second = route_args(argv);
    assert_eq!(first, second, "route_args 必须确定：{argv:?}");
    assert_eq!(first, expected_route(argv), "契约 C2 路由不符：{argv:?}");
    if let Some(head) = argv.first() {
        if is_tui_action_head(head) {
            assert_eq!(
                first,
                EntryRoute::TuiAction(parse_cli_action(argv)),
                "命中 TUI 动作集合须等于 parse_cli_action：{argv:?}"
            );
        } else {
            assert_eq!(
                first,
                EntryRoute::Cli,
                "首参数 `{head}` 不属 TUI 动作集合，契约 C2 要求 Cli：{argv:?}"
            );
        }
    }
}

fn assert_all_cli(cases: &[Vec<String>]) {
    for argv in cases {
        if let Some(head) = argv.first() {
            assert!(
                !is_tui_action_head(head),
                "用例首参数误入 TUI 集合：{argv:?}"
            );
        }
        assert_eq!(
            route_args(argv),
            EntryRoute::Cli,
            "契约 C2 要求 Cli：{argv:?}"
        );
        assert_route(argv);
    }
}

// ---------------------------------------------------------------------------
// 第 1 类：畸形/极端 argv 穿透
// ---------------------------------------------------------------------------

#[test]
fn adv_route_extreme_length_and_unicode_argv_are_cli() {
    let long_a = "a".repeat(8192);
    let long_flag = format!("--{}", "a".repeat(8192));
    let cases = vec![
        vec![long_a.clone()],
        vec![long_flag],
        vec!["-p".to_string(), long_a.clone()],
        vec!["--prompt".to_string(), long_a.clone()],
        vec!["🎉🚀🦀".to_string()],
        vec!["--版本".to_string()],
        vec!["-🎉".to_string()],
        vec!["\u{0}\u{7}\u{1b}[31m\u{8}\u{7f}".to_string()],
        vec!["\u{feff}resume".to_string()],
        vec!["\u{3000}".to_string()],
        vec!["resume\u{0}".to_string()],
        vec!["upd\u{0}ate".to_string()],
        vec!["--输出格式".to_string()],
        vec!["\\".repeat(4096)],
    ];
    assert_all_cli(&cases);
}

#[test]
fn adv_route_flag_shapes_equals_spaces_and_duplicates_are_cli() {
    let cases = vec![
        args(&["--output-format=jsonl"]),
        args(&["--output-format= jsonl"]),
        args(&["--output-format jsonl"]),
        args(&["--output-format=jsonl "]),
        args(&["--output-format", "jsonl", "--bogus"]),
        args(&["--output-format=jsonl", "--bogus"]),
        args(&["-p", "a", "-p", "b"]),
        args(&["--prompt=a"]),
        args(&["-p=a"]),
        args(&["-pa"]),
        args(&["-p", ""]),
        args(&["-p", "a b c"]),
        args(&["--", "-p", "a"]),
        args(&["--output-format", "--output-format"]),
        args(&["-m", "a", "-m", "b", "-g", "c"]),
        args(&["--key=DUMMY_KEY", "--key=DUMMY_KEY"]),
    ];
    assert_all_cli(&cases);
}

#[test]
fn adv_route_empty_and_dash_only_argv_classification() {
    assert_eq!(route_args(&[]), EntryRoute::Tui);
    assert_route(&[]);

    let cases = vec![
        args(&[""]),
        args(&["--"]),
        args(&["-"]),
        args(&["--", "resume"]),
        args(&["--", "--version"]),
        args(&["--", "update"]),
        args(&["-", "p"]),
        args(&["", "resume"]),
        args(&["--", ""]),
        args(&[""]),
        args(&["---"]),
        args(&["-\u{0}"]),
        args(&["", "", ""]),
    ];
    assert_all_cli(&cases);
}

// ---------------------------------------------------------------------------
// 第 2 类：子命令伪装 / 边界混淆
// ---------------------------------------------------------------------------

#[test]
fn adv_route_subcommand_lookalikes_are_cli() {
    let must_be_cli: &[&[&str]] = &[
        &["updatee"],
        &["sessions", "--help"],
        &["sessions", "backfill"],
        &["acp"],
        &["acp", "--list"],
        &["models", "list"],
        &["config", "effective"],
        &["plugin", "list"],
        &["node", "connect"],
        &["serve"],
        &["init"],
        &["resume2"],
        &["update2"],
        &["--doctorx"],
        &["--hel"],
        &["--help="],
        &["--version=1"],
        &["-VV"],
        &["-v"],
        &["-hx"],
        &["--demo-ask-user2"],
        &[" update"],
        &["update "],
        &["resume "],
    ];
    for case in must_be_cli {
        let argv = args(case);
        assert_eq!(
            route_args(&argv),
            EntryRoute::Cli,
            "契约 C2 要求 Cli：{argv:?}"
        );
        assert_route(&argv);
    }
}

#[test]
fn adv_route_tui_action_heads_follow_parse_cli_action_invariant() {
    let must_be_tui: &[&[&str]] = &[
        &["update"],
        &["update", "--bogus"],
        &["update", "--pin"],
        &["update", "--pin", ""],
        &["update", "--pin", "--force"],
        &["update", "--help"],
        &["update", "--check", "--json", "--force"],
        &["update", "--check", "--check"],
        &["update", "update"],
        &["resume"],
        &["resume", "-x"],
        &["resume", "--", "id"],
        &["resume", "--"],
        &["resume", "id with space"],
        &["resume", ""],
        &["resume", "id1", "id2"],
        &["resume", "会话 id\u{0}\n--bogus"],
        &["--version", "extra"],
        &["--version", "--version"],
        &["--help", "--doctor"],
        &["--help", "--bogus"],
        &["-V", "extra"],
        &["-h", "x"],
        &["--doctor", "--version"],
        &["--doctor", "--bogus"],
        &["--demo-ask-user", "x"],
    ];
    for case in must_be_tui {
        let argv = args(case);
        let expected = EntryRoute::TuiAction(parse_cli_action(&argv));
        assert_eq!(
            route_args(&argv),
            expected,
            "契约 C2：命中首参数须等于 TuiAction(parse_cli_action)：{argv:?}"
        );
        assert_route(&argv);
    }

    assert!(matches!(
        route_args(&args(&["update"])),
        EntryRoute::TuiAction(CliAction::Update { .. })
    ));
    assert!(matches!(
        route_args(&args(&["update", "--bogus"])),
        EntryRoute::TuiAction(CliAction::Invalid(_))
    ));
    assert!(matches!(
        route_args(&args(&["update", "--pin"])),
        EntryRoute::TuiAction(CliAction::Invalid(_))
    ));
    assert!(matches!(
        route_args(&args(&["resume", "-x"])),
        EntryRoute::TuiAction(CliAction::Invalid(_))
    ));
    assert_eq!(
        route_args(&args(&["--version", "extra"])),
        EntryRoute::TuiAction(CliAction::Version)
    );
    assert_eq!(
        route_args(&args(&["--help", "--doctor"])),
        EntryRoute::TuiAction(CliAction::Help)
    );
}

#[test]
fn adv_route_head_classification_is_case_sensitive() {
    let cases: &[&[&str]] = &[
        &["UPDATE"],
        &["Update"],
        &["Resume"],
        &["RESUME"],
        &["--VERSION"],
        &["--Help"],
        &["--HELP"],
        &["-v"],
        &["-H"],
        &["--Doctor"],
        &["--DEMO-ASK-USER"],
    ];
    for case in cases {
        let argv = args(case);
        assert!(!is_tui_action_head(&argv[0]));
        assert_eq!(
            route_args(&argv),
            EntryRoute::Cli,
            "大小写必须精确匹配：{argv:?}"
        );
        assert_route(&argv);
    }
}

// ---------------------------------------------------------------------------
// 第 3 类：进程级安全边界（真实 `pony` 二进制，stdin=null 非 TTY，不触网）
// ---------------------------------------------------------------------------

const PROCESS_BUDGET: Duration = Duration::from_secs(30);
const TUI_USAGE_MARKER: &str = "用法: pony [--version";

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        let base = std::env::temp_dir().join(format!("pony-l2at-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("创建隔离临时目录");
        Self(base)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Outcome {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    timed_out: bool,
}

impl Outcome {
    fn preview(&self) -> String {
        let tail = |s: &str| -> String { s.chars().take(400).collect() };
        format!(
            "stdout={:?} stderr={:?}",
            tail(&self.stdout),
            tail(&self.stderr)
        )
    }

    fn combined(&self) -> String {
        format!("{}{}", self.stdout, self.stderr)
    }
}

/// 以隔离环境运行 `pony`：`env_clear` + 临时 HOME（无任何凭据，保证不触网），stdin=null（非 TTY）。
fn run_pony(argv: &[String], home: &Path) -> Outcome {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_pony"));
    cmd.args(argv)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear()
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("xdg-config"))
        .env("XDG_DATA_HOME", home.join("xdg-data"))
        .env("XDG_STATE_HOME", home.join("xdg-state"))
        .env("XDG_CACHE_HOME", home.join("xdg-cache"))
        .env("PONY_AGENT_DATA_DIR", home.join("pony-agent-data"))
        .env("TERM", "dumb")
        .env("NO_COLOR", "1");
    let mut child = cmd.spawn().expect("启动 pony 二进制失败");
    let started = Instant::now();
    loop {
        match child.try_wait().expect("try_wait pony 失败") {
            Some(_) => break,
            None if started.elapsed() > PROCESS_BUDGET => {
                let _ = child.kill();
                let _ = child.wait();
                return Outcome {
                    code: None,
                    stdout: String::new(),
                    stderr: String::new(),
                    timed_out: true,
                };
            }
            None => std::thread::sleep(Duration::from_millis(25)),
        }
    }
    let output = child.wait_with_output().expect("收集 pony 输出失败");
    Outcome {
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        timed_out: false,
    }
}

#[test]
fn adv_process_cli_routed_malformed_args_exit_2_without_tui_error() {
    let home = TempRoot::new("cli-malformed");
    let long_flag = format!("--{}", "a".repeat(4096));
    let cases: Vec<(Vec<String>, &str)> = vec![
        (args(&["--bogus"]), "unknown argument"),
        (args(&["-p"]), "requires a value"),
        (args(&["--output-format"]), "requires a value"),
        (args(&["--output-format", "bogus-fmt"]), "output-format"),
        (vec![long_flag], "unknown argument"),
    ];
    for (argv, keyword) in cases {
        let out = run_pony(&argv, home.path());
        let detail = out.preview();
        assert!(
            !out.timed_out,
            "pony {argv:?} 超过 {}s 未退出（疑似 hang）",
            PROCESS_BUDGET.as_secs()
        );
        assert_eq!(
            out.code,
            Some(2),
            "契约 C7 要求 exit 2：pony {argv:?}；{detail}"
        );
        assert!(
            !out.combined().contains("TUI Error"),
            "契约 C7：CLI 路由参数不得走 TUI：pony {argv:?}；{detail}"
        );
        assert!(
            out.stderr.contains("Argument Error"),
            "契约 C7：stderr 须含 CLI `Argument Error`：pony {argv:?}；{detail}"
        );
        assert!(
            out.stderr.contains(keyword),
            "契约 C7：stderr 须含 `{keyword}` 语义：pony {argv:?}；{detail}"
        );
        assert!(
            !out.stdout.contains(TUI_USAGE_MARKER),
            "契约 C7：CLI 路由不得打印 TUI 用法：pony {argv:?}；{detail}"
        );
    }
}

#[test]
fn adv_process_positional_arg_never_enters_tui_path() {
    let home = TempRoot::new("positional");
    let out = run_pony(&args(&["hello"]), home.path());
    let detail = out.preview();
    assert!(
        !out.timed_out,
        "pony hello 超过 {}s 未退出（疑似 hang）",
        PROCESS_BUDGET.as_secs()
    );
    let code = out
        .code
        .expect("pony hello 必须以退出码结束（不得被信号杀死）");
    assert!(
        (0..=7).contains(&code),
        "pony hello 退出码应落在既有 CLI ExitCode 0..=7：实际 {code}；{detail}"
    );
    assert!(
        !out.combined().contains("TUI Error") && !out.combined().contains("TUI 无法启动"),
        "契约 C2/C7：位置参数走 CLI，不得进入 TUI：{detail}"
    );
    assert!(
        !out.stdout.contains(TUI_USAGE_MARKER),
        "契约 C2：位置参数走 CLI，不得打印 TUI 用法：{detail}"
    );
    assert!(
        !out.combined().contains("ponycli"),
        "契约 C4：程序名应为 pony 而非 ponycli：{detail}"
    );
}
