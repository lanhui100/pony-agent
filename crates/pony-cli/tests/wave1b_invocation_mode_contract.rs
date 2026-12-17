//! Wave 1b 契约测试：`ponycli` 启动期交互与运行时交互解耦。
//!
//! 覆盖以下验收门禁：
//! 1. PTY + `-p` 缺 Key（且本地 `providers.json` 真实存在已配置 provider，使 `!configured.is_empty()` 为真）
//!    立即返回 `ExitCode::Config (3)` 并提示备用 provider，绝不卡死在交互菜单；
//! 2. `-p` + 未关闭的 piped stdin 绝不阻塞等待 EOF，进程正常越过启动横幅与会话初始化并进入单轮执行；
//! 3. `Headless` / `InteractiveRepl` ⇒ `NonInteractive`，`Server` ⇒ `Interactive`。

use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use pony_cli::invocation_mode::{build_cli_execution_policy, CliInvocationMode};
use pony_cli::parse_cli_args;
use pony_protocol::execution_policy::{HostInteraction, PermissionProfile};

fn ponycli_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ponycli"))
}

fn isolated_temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pony-wave1b-{label}-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// 按真实 `ProviderRegistryStorage` snake_case 存储层结构写一份 `providers.json`：
/// 当前激活 `missing-key-provider` 缺失 Key，但存在已配置 Key 的 `configured-backup`，
/// 确保 `configured_providers(&view)` 非空，真实触发旧版 `main.rs:253` 的 PTY 交互菜单分支。
fn write_configured_providers_fixture(home_dir: &std::path::Path) {
    let cfg_dir = home_dir.join(".config").join("pony-agent");
    std::fs::create_dir_all(&cfg_dir).expect("create config dir");
    let providers_json = serde_json::json!({
        "selected_provider_id": "missing-key-provider",
        "providers": [
            {
                "id": "missing-key-provider",
                "name": "Missing Key Provider",
                "protocol": "openai-completions",
                "base_url": "http://127.0.0.1:9/v1",
                "api_key_env_var": "",
                "api_key_value": "",
                "models": [
                    {
                        "id": "gpt-4o-mini",
                        "name": "GPT-4o Mini",
                        "model": "gpt-4o-mini",
                        "temperature": 0.2,
                        "maxOutputTokens": 4096
                    }
                ],
                "selected_model_id": "gpt-4o-mini"
            },
            {
                "id": "configured-backup",
                "name": "Configured Backup",
                "protocol": "openai-completions",
                "base_url": "http://127.0.0.1:9/v1",
                "api_key_env_var": "",
                "api_key_value": "sk-dummy-configured-for-test",
                "models": [
                    {
                        "id": "gpt-4o-mini",
                        "name": "GPT-4o Mini",
                        "model": "gpt-4o-mini",
                        "temperature": 0.2,
                        "maxOutputTokens": 4096
                    }
                ],
                "selected_model_id": "gpt-4o-mini"
            }
        ]
    });
    std::fs::write(
        cfg_dir.join("providers.json"),
        serde_json::to_string_pretty(&providers_json).unwrap(),
    )
    .expect("write providers.json");
}

#[test]
fn prompt_with_unclosed_pipe_stdin_does_not_block() {
    let home = isolated_temp_dir("unclosed-pipe");
    let ws = isolated_temp_dir("unclosed-pipe-ws");
    write_configured_providers_fixture(&home);

    let mut cmd = Command::new(ponycli_bin());
    cmd.arg("-p")
        .arg("hello from non-blocking test")
        .arg("-w")
        .arg(&ws)
        .arg("--no-persist")
        // 提供显式 gateway + api-key，确保越过启动校验进入 main.rs 的 stdin 判定与 run_single_turn，
        // 在 --timeout-secs 5 预算内快速退出而非阻塞在 read_stdin_if_piped()。
        .arg("--gateway")
        .arg("http://127.0.0.1:1/v1")
        .arg("--api-key")
        .arg("sk-test-nonblocking")
        .arg("--timeout-secs")
        .arg("5")
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("PONY_API_KEY")
        .env_remove("CI")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let started = Instant::now();
    let mut child = cmd.spawn().expect("spawn ponycli");
    // 刻意持有 stdin 写端不关闭，模拟宿主未关闭管道的真实场景。
    let _keep_stdin_open = child.stdin.take().expect("piped stdin handle");

    let deadline = Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            break status;
        }
        assert!(
            started.elapsed() < deadline,
            "ponycli with `-p` blocked on unclosed piped stdin for > {}s",
            deadline.as_secs()
        );
        std::thread::sleep(Duration::from_millis(50));
    };

    let mut stdout_buf = String::new();
    if let Some(mut out) = child.stdout.take() {
        let _ = out.read_to_string(&mut stdout_buf);
    }
    let mut stderr_buf = String::new();
    if let Some(mut err) = child.stderr.take() {
        let _ = err.read_to_string(&mut stderr_buf);
    }

    let code = status.code().unwrap_or(-1);
    assert!(
        matches!(code, 4 | 7),
        "expected turn-level provider/timeout failure (4 or 7), not early Usage(2)/Config(3), got {code} (stdout: {stdout_buf:?}, stderr: {stderr_buf:?})"
    );
    let combined = format!("{stdout_buf}\n{stderr_buf}");
    assert!(
        combined.contains("Session"),
        "expected process to pass startup banner and initialize session before turn execution, got: {combined:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "expected fast exit without blocking on stdin, took {:?}",
        started.elapsed()
    );

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&ws);
}

#[cfg(unix)]
#[test]
fn pty_with_prompt_and_missing_key_exits_config_3_immediately() {
    let home = isolated_temp_dir("pty-missing-key");
    let ws = isolated_temp_dir("pty-missing-key-ws");
    write_configured_providers_fixture(&home);

    // 使用 python3 pty.openpty() 构造真实双端 TTY（stdin + stderr 均为 TTY），
    // 验证 `-p` 触发 CliInvocationMode::Headless 后绝不弹出交互式 provider 选择菜单，而是立刻返回 ExitCode::Config (3)。
    let py_script = r#"
import os, pty, select, subprocess, sys, time

bin_path = sys.argv[1]
ws_path = sys.argv[2]
master, slave = pty.openpty()
try:
    proc = subprocess.Popen(
        [bin_path, "-p", "hello", "-w", ws_path, "--no-persist"],
        stdin=slave,
        stdout=slave,
        stderr=slave,
        close_fds=True,
        start_new_session=True,
    )
    os.close(slave)
    slave = -1
    deadline = time.monotonic() + 8.0
    chunks = []
    while proc.poll() is None and time.monotonic() < deadline:
        r, _, _ = select.select([master], [], [], 0.1)
        if r:
            try:
                data = os.read(master, 4096)
                if data:
                    chunks.append(data)
            except OSError:
                break
    # drain any trailing PTY output after process exit
    while True:
        r, _, _ = select.select([master], [], [], 0.05)
        if not r:
            break
        try:
            data = os.read(master, 4096)
            if not data:
                break
            chunks.append(data)
        except OSError:
            break
    remaining = max(0.0, deadline - time.monotonic())
    if proc.poll() is None and remaining > 0:
        try:
            proc.wait(timeout=remaining)
        except subprocess.TimeoutExpired:
            pass
    if proc.poll() is None:
        proc.kill()
        proc.wait()
        sys.stderr.write("HUNG_IN_PTY_PROVIDER_PROMPT\n")
        sys.exit(99)
    sys.stdout.buffer.write(b"".join(chunks))
    sys.exit(proc.returncode)
finally:
    if slave >= 0:
        os.close(slave)
    os.close(master)
"#;

    let started = Instant::now();
    let output = Command::new("python3")
        .arg("-c")
        .arg(py_script)
        .arg(ponycli_bin())
        .arg(&ws)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("PONY_API_KEY")
        .env_remove("PONYLLM_GATEWAY_URL")
        .env_remove("CI")
        .output()
        .expect("run python3 pty harness");

    let code = output.status.code().unwrap_or(-1);
    let pty_output = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        code, 3,
        "expected ExitCode::Config (3) immediately under PTY + -p missing key, got {code} (pty: {pty_output:?}, stderr: {stderr:?})"
    );
    // 确保 providers.json 未因 schema 校验失败被重命名为 providers.json.invalid-*
    let cfg_dir = home.join(".config").join("pony-agent");
    let has_invalid = std::fs::read_dir(&cfg_dir)
        .expect("read config dir")
        .filter_map(Result::ok)
        .any(|e| e.file_name().to_string_lossy().contains("invalid"));
    assert!(
        !has_invalid,
        "providers.json fixture was rejected as invalid; test would be vacuous"
    );
    // 确认错误提示列出了已配置的备用 provider（证明 !configured.is_empty() 真实为真）
    assert!(
        pty_output.contains("configured-backup"),
        "expected missing-key diagnostic to reference configured-backup (proving configured providers were loaded), got: {pty_output:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(6),
        "expected fast exit under PTY, took {:?}",
        started.elapsed()
    );

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn invocation_mode_maps_headless_and_repl_to_non_interactive_and_server_to_interactive() {
    let args = parse_cli_args(&[
        "ponycli".to_string(),
        "--permission-mode".to_string(),
        "deny".to_string(),
        "-p".to_string(),
        "review".to_string(),
    ])
    .unwrap();

    let headless_policy = build_cli_execution_policy(&args, CliInvocationMode::Headless);
    assert_eq!(headless_policy.interaction, HostInteraction::NonInteractive);
    assert_eq!(headless_policy.profile, PermissionProfile::ReadOnly);

    let repl_policy = build_cli_execution_policy(&args, CliInvocationMode::InteractiveRepl);
    assert_eq!(repl_policy.interaction, HostInteraction::NonInteractive);

    let server_policy = build_cli_execution_policy(&args, CliInvocationMode::Server);
    assert_eq!(server_policy.interaction, HostInteraction::Interactive);
}
