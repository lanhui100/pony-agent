//! `pony` 进程级端到端回归测试套件。
//!
//! 通过 `pony_test_support::pony_bin()` 在隔离临时目录下驱动真实二进制，覆盖：
//! - 顶层帮助与维护子命令（`sessions` / `config`）`--help` 与 fail-closed 契约
//! - `text` 模式下真实 `turn:tool` 事件的工具调用/结果排版、错误展示、折叠、`-v` / `PONY_CLI_VERBOSE=1` 与降噪
//! - 无头 `jsonl` 纯净 stdout、`--result-json` 原子落盘与权限、`--timeout-secs`、上游 500 退出码映射
//! - `plugin` 安装/校验/启停/篡改拦截/卸载全生命周期
//! - `acp` / `serve` / `node` 安全与参数互斥护栏

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

/// RAII 临时目录守卫：即使测试 panic 也会自动清理，避免 `/tmp` 泄漏。
struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("pony-cli-e2e-{label}-{}", uuid::Uuid::now_v7()));
        fs::create_dir_all(&path).expect("create temp test dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn isolated_cmd(root: &Path, args: &[&str]) -> Command {
    let home = root.join("home");
    let cfg = root.join("xdg_config");
    let state = root.join("xdg_state");
    let data = root.join("data");
    let ws = root.join("workspace");
    for d in [&home, &cfg, &state, &data, &ws] {
        let _ = fs::create_dir_all(d);
    }
    let mut cmd = Command::new(pony_test_support::pony_bin());
    cmd.args(args)
        .current_dir(&ws)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &cfg)
        .env("XDG_STATE_HOME", &state)
        .env("PONY_AGENT_DATA_DIR", &data)
        .env_remove("PONYLLM_API_KEY")
        .env_remove("PONYLLM_GATEWAY_URL")
        .env_remove("PONY_CLI_VERBOSE")
        .env_remove("NO_COLOR")
        .env_remove("TERM")
        .env_remove("PONY_OTEL_FORCE_REPORT")
        .stdin(Stdio::null());
    #[cfg(windows)]
    {
        cmd.env("USERPROFILE", &home)
            .env("APPDATA", &cfg)
            .env("LOCALAPPDATA", &state);
    }
    cmd
}

fn run_isolated(root: &Path, args: &[&str]) -> Output {
    isolated_cmd(root, args).output().expect("spawn pony")
}

/// 极简本地 Mock OpenAI 兼容 SSE 网关，用于确定性端到端验证。
struct MockGateway {
    url: String,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockGateway {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock gateway");
        let addr = listener.local_addr().expect("local addr");
        listener
            .set_nonblocking(true)
            .expect("set nonblocking listener");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        handle_mock_http(&mut stream, &stop_flag);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(15));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            url: format!("http://127.0.0.1:{}", addr.port()),
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for MockGateway {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn parse_content_length(header_bytes: &[u8]) -> usize {
    let headers = String::from_utf8_lossy(header_bytes);
    for line in headers.lines() {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        if k.eq_ignore_ascii_case("content-length") {
            return v.trim().parse().unwrap_or(0);
        }
    }
    0
}

fn read_http_body(stream: &mut std::net::TcpStream) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut header_end: Option<usize> = None;
    let mut content_len: usize = 0;

    while let Ok(n) = stream.read(&mut chunk) {
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if header_end.is_none() {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                header_end = Some(pos + 4);
                content_len = parse_content_length(&buf[..pos]);
            }
        }
        if let Some(end) = header_end {
            if buf.len() >= end + content_len {
                let slice_end = (end + content_len).min(buf.len());
                return String::from_utf8_lossy(&buf[end..slice_end]).to_string();
            }
        }
    }
    let body_bytes = header_end.map_or(&[][..], |end| &buf[end..]);
    String::from_utf8_lossy(body_bytes).to_string()
}

fn extract_user_and_tool_state(body: &str) -> (String, bool) {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(body) else {
        return (String::new(), false);
    };
    let mut has_tool = false;
    let mut last_user = String::new();
    if let Some(msgs) = val.get("messages").and_then(|v| v.as_array()) {
        for m in msgs {
            let role = m.get("role").and_then(|v| v.as_str()).unwrap_or("");
            if role == "tool" {
                has_tool = true;
            }
            if role == "user" {
                let text = match m.get("content") {
                    Some(serde_json::Value::String(s)) => s.clone(),
                    Some(serde_json::Value::Array(arr)) => arr
                        .iter()
                        .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                        .collect::<Vec<_>>()
                        .join("\n"),
                    _ => String::new(),
                };
                if !text.is_empty() && !text.trim_start().starts_with("<system-reminder>") {
                    last_user = text;
                }
            }
        }
    }
    (last_user.trim().to_string(), has_tool)
}

fn write_sse(stream: &mut std::net::TcpStream, chunks: &[serde_json::Value]) {
    let mut payload = String::new();
    for c in chunks {
        payload.push_str("data: ");
        payload.push_str(&c.to_string());
        payload.push_str("\n\n");
    }
    payload.push_str("data: [DONE]\n\n");
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{payload}"
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

fn handle_mock_http(stream: &mut std::net::TcpStream, stop: &AtomicBool) {
    let body = read_http_body(stream);
    let (user_text, has_tool) = extract_user_and_tool_state(&body);

    if user_text.contains("TRIGGER_500") {
        let resp = "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"error\":{\"message\":\"mock 500\"}}";
        let _ = stream.write_all(resp.as_bytes());
        return;
    }

    if user_text.contains("TRIGGER_SLOW") {
        // 可中断慢响应：收到 stop 信号立即退出，避免 Drop::join 阻塞测试收口。
        for _ in 0..80 {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        let c = serde_json::json!({
            "id": "slow", "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {"role": "assistant", "content": "late"}, "finish_reason": "stop"}]
        });
        write_sse(stream, &[c]);
        return;
    }

    if let Some(target_path) = user_text.strip_prefix("TRIGGER_READ_TOOL:") {
        if !has_tool {
            // `Read`（gather_context）契约把 `description` 列入 required（`with_description`
            // 注入），缺它会直接 `invalid_arguments`；这里按真实模型面构造完整参数。
            let args_json = serde_json::json!({
                "path": target_path.trim(),
                "description": "读取测试样例文件",
            })
            .to_string();
            let c1 = serde_json::json!({
                "id": "c-tool", "object": "chat.completion.chunk",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_read_1",
                            "type": "function",
                            "function": {
                                "name": "Read",
                                "arguments": args_json
                            }
                        }]
                    },
                    "finish_reason": null
                }]
            });
            let c2 = serde_json::json!({
                "id": "c-tool", "object": "chat.completion.chunk",
                "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
            });
            write_sse(stream, &[c1, c2]);
            return;
        }
    }

    let reply = if has_tool {
        "MOCK_AFTER_TOOL_OK".to_string()
    } else {
        format!("MOCK_OK:{user_text}")
    };
    let c1 = serde_json::json!({
        "id": "c-ok", "object": "chat.completion.chunk",
        "choices": [{"index": 0, "delta": {"role": "assistant", "content": reply}, "finish_reason": null}]
    });
    let c2 = serde_json::json!({
        "id": "c-ok", "object": "chat.completion.chunk",
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 12, "completion_tokens": 6, "total_tokens": 18}
    });
    write_sse(stream, &[c1, c2]);
}

#[test]
fn help_lists_host_plugin_and_node_subcommands() {
    let root = TempDirGuard::new("help");
    // `pony --help` 是 TUI 帮助（既有路由）；CLI 用法经 `pony init --help` 走 CLI 分支验证。
    let out = run_isolated(root.path(), &["init", "--help"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "init --help must exit 0");
    for expected in [
        "Usage: pony",
        "-v, --verbose",
        "pony serve",
        "pony acp-server",
        "pony plugin",
        "pony node connect",
        "Exit codes:",
    ] {
        assert!(
            stdout.contains(expected),
            "--help missing `{expected}`:\n{stdout}"
        );
    }
}

#[test]
fn sessions_and_config_help_and_fail_closed_contract() {
    let root = TempDirGuard::new("maint-fail-closed");
    // `--help` 必须零副作用退出 0
    for args in [
        &["sessions", "--help"][..],
        &["config", "--help"][..],
        &["models", "--help"][..],
    ] {
        let out = run_isolated(root.path(), args);
        assert!(
            out.status.success(),
            "args {args:?} must exit 0, got {:?}",
            out.status.code()
        );
    }
    // 缺参或未知子命令必须 fail-closed 返回 exit 2
    for args in [
        &["sessions"][..],
        &["sessions", "bogus"][..],
        &["config"][..],
        &["config", "bogus"][..],
    ] {
        let out = run_isolated(root.path(), args);
        assert_eq!(
            out.status.code(),
            Some(2),
            "args {args:?} must fail-closed with exit 2, got {:?} (stderr={})",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn text_mode_prints_clean_readable_tool_blocks_and_suppresses_json_log_noise() {
    let root = TempDirGuard::new("text-tool");
    let ws = root.path().join("workspace");
    fs::create_dir_all(&ws).expect("mkdir ws");
    let sample_abs = ws.join("sample.txt");
    fs::write(
        &sample_abs,
        "line_one\nline_two\nline_three\nline_four\nline_five\nline_six\n",
    )
    .expect("write sample");

    let prompt = format!("TRIGGER_READ_TOOL:{}", sample_abs.display());
    let mock = MockGateway::start();
    let out = run_isolated(
        root.path(),
        &[
            "-g",
            &mock.url,
            "--api-key",
            "test-key",
            "-m",
            "test-model",
            "-p",
            &prompt,
        ],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "text turn failed: {:?}\nstderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains("Pony CLI · test-model"), "missing banner:\n{stdout}");
    // 断言只锁语义（工具名 + 参数摘要呈现），不锁完整路径：Windows 临时目录路径较长，
    // 参数摘要会按 `DEFAULT_MAX_ARG_CHARS` 截断，尾部文件名不保证出现在摘要里。
    assert!(
        stdout.contains("⚡ Read") && stdout.contains("path="),
        "missing tool call summary:\n{stdout}"
    );
    assert!(
        stdout.contains("✔ Read") && stdout.contains("│ "),
        "missing indented tool result:\n{stdout}"
    );
    assert!(
        stdout.contains("pass -v to expand"),
        "expected >4 lines tool output to fold by default:\n{stdout}"
    );
    assert!(stdout.contains("MOCK_AFTER_TOOL_OK"), "missing reply:\n{stdout}");
    assert!(stdout.contains("✔ Done ·"), "missing footer:\n{stdout}");
    assert!(
        !stdout.contains("{\"level\":"),
        "default text stdout must not leak OTel JSON logs:\n{stdout}"
    );
    assert!(
        !stdout.contains("\x1b["),
        "piped non-TTY stdout must not contain ANSI escape sequences:\n{stdout}"
    );

    // `-v` 展开全部工具行并在 stderr 输出诊断信息与 Endpoint 行
    let verbose_out = run_isolated(
        root.path(),
        &[
            "-g",
            &mock.url,
            "--api-key",
            "test-key",
            "-m",
            "test-model",
            "-v",
            "-p",
            &prompt,
        ],
    );
    let verbose_stdout = String::from_utf8_lossy(&verbose_out.stdout);
    let verbose_stderr = String::from_utf8_lossy(&verbose_out.stderr);
    assert!(verbose_out.status.success(), "verbose text turn failed");
    assert!(
        verbose_stdout.contains("Endpoint ·")
            && verbose_stdout.contains("line_six")
            && !verbose_stdout.contains("pass -v to expand"),
        "verbose mode must expand all lines & print Endpoint:\n{verbose_stdout}"
    );
    assert!(
        verbose_stderr.contains("[Pony Agent] Running turn..."),
        "verbose mode must route diagnostics to stderr:\n{verbose_stderr}"
    );

    // `PONY_CLI_VERBOSE=True`（大小写不敏感）同样展开
    let env_verbose = isolated_cmd(
        root.path(),
        &[
            "-g",
            &mock.url,
            "--api-key",
            "test-key",
            "-m",
            "test-model",
            "-p",
            &prompt,
        ],
    )
    .env("PONY_CLI_VERBOSE", "True")
    .output()
    .expect("spawn env verbose");
    assert!(env_verbose.status.success());
    assert!(String::from_utf8_lossy(&env_verbose.stdout).contains("line_six"));

    // 工具失败时渲染 `✘ Read`
    let missing_prompt = format!(
        "TRIGGER_READ_TOOL:{}",
        ws.join("does-not-exist.txt").display()
    );
    let err_tool = run_isolated(
        root.path(),
        &[
            "-g",
            &mock.url,
            "--api-key",
            "test-key",
            "-m",
            "test-model",
            "-p",
            &missing_prompt,
        ],
    );
    let err_stdout = String::from_utf8_lossy(&err_tool.stdout);
    assert!(err_tool.status.success());
    assert!(
        err_stdout.contains("✘ Read"),
        "failed tool call must render ✘ Read:\n{err_stdout}"
    );
}

#[test]
fn headless_jsonl_pure_stdout_and_result_envelope_and_exit_codes() {
    let root = TempDirGuard::new("headless");
    let mock = MockGateway::start();

    let no_prompt = run_isolated(root.path(), &["--output-format", "jsonl"]);
    assert_eq!(no_prompt.status.code(), Some(2));

    let envelope_path = root.path().join("result.json");
    let ok = run_isolated(
        root.path(),
        &[
            "-g",
            &mock.url,
            "--api-key",
            "test-key",
            "-m",
            "test-model",
            "-p",
            "hello_jsonl",
            "--output-format",
            "jsonl",
            "--result-json",
            envelope_path.to_str().unwrap(),
        ],
    );
    assert!(ok.status.success(), "jsonl turn must succeed");
    let stdout = String::from_utf8_lossy(&ok.stdout);
    let lines: Vec<&str> = stdout.lines().filter(|l| !l.trim().is_empty()).collect();
    assert!(!lines.is_empty(), "jsonl stdout must not be empty");
    for line in &lines {
        assert!(
            serde_json::from_str::<serde_json::Value>(line).is_ok(),
            "non-JSON line leaked to jsonl stdout: {line}"
        );
    }
    let envelope: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&envelope_path).expect("read envelope"))
            .expect("parse envelope");
    assert_eq!(
        envelope.get("schema").and_then(|v| v.as_str()),
        Some("pony.headless.result.v1")
    );
    assert_eq!(
        envelope.get("final_text").and_then(|v| v.as_str()),
        Some("MOCK_OK:hello_jsonl")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&envelope_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "result-json must be 0600");
    }

    let err500 = run_isolated(
        root.path(),
        &[
            "-g",
            &mock.url,
            "--api-key",
            "test-key",
            "-m",
            "test-model",
            "-p",
            "TRIGGER_500",
            "--output-format",
            "jsonl",
        ],
    );
    assert_eq!(err500.status.code(), Some(4), "HTTP 500 must map to exit 4");

    let timed_out = run_isolated(
        root.path(),
        &[
            "-g",
            &mock.url,
            "--api-key",
            "test-key",
            "-m",
            "test-model",
            "-p",
            "TRIGGER_SLOW",
            "--output-format",
            "jsonl",
            "--timeout-secs",
            "1",
        ],
    );
    assert_eq!(timed_out.status.code(), Some(7), "timeout must exit 7");
    assert!(
        String::from_utf8_lossy(&timed_out.stdout).contains("headless:timeout"),
        "jsonl timeout must emit headless:timeout marker"
    );
}

#[test]
fn plugin_cli_lifecycle_and_tamper_detection() {
    let root = TempDirGuard::new("plugin-cli");
    let reg = root.path().join("registry");
    let bundle = root.path().join("demo-bundle");
    fs::create_dir_all(bundle.join("bin")).unwrap();
    fs::write(
        bundle.join("plugin.json"),
        r#"{"apiVersion":"pony-plugin-v1","name":"demo-e2e","version":"1.0.0","capabilities":["tools"],"tools":[{"name":"ping","description":"ping"}]}"#,
    )
    .unwrap();
    fs::write(bundle.join("bin/sidecar.sh"), "#!/bin/sh\necho ok\n").unwrap();
    fs::write(
        bundle.join("bundle.json"),
        r#"{"sidecar":{"command":"bin/sidecar.sh","args":[],"healthUrl":"http://127.0.0.1:9191/health","port":9191,"autoStart":false}}"#,
    )
    .unwrap();

    let reg_str = reg.to_str().unwrap();
    let bundle_str = bundle.to_str().unwrap();

    assert!(run_isolated(
        root.path(),
        &["plugin", "install", bundle_str, "--registry-dir", reg_str, "--json"]
    )
    .status
    .success());
    assert!(!run_isolated(
        root.path(),
        &["plugin", "install", bundle_str, "--registry-dir", reg_str, "--json"]
    )
    .status
    .success());
    assert!(run_isolated(
        root.path(),
        &["plugin", "verify", "demo-e2e", "--registry-dir", reg_str, "--json"]
    )
    .status
    .success());
    assert!(run_isolated(
        root.path(),
        &["plugin", "enable", "demo-e2e", "--registry-dir", reg_str, "--json"]
    )
    .status
    .success());
    assert!(run_isolated(
        root.path(),
        &["plugin", "disable", "demo-e2e", "--registry-dir", reg_str, "--json"]
    )
    .status
    .success());

    fs::write(
        bundle.join("plugin.json"),
        r#"{"apiVersion":"pony-plugin-v1","name":"demo-e2e","version":"9.9.9"}"#,
    )
    .unwrap();
    assert!(!run_isolated(
        root.path(),
        &["plugin", "verify", "demo-e2e", "--registry-dir", reg_str, "--json"]
    )
    .status
    .success());

    assert!(run_isolated(
        root.path(),
        &["plugin", "remove", "demo-e2e", "--registry-dir", reg_str, "--json"]
    )
    .status
    .success());
}

#[test]
fn acp_serve_and_node_security_and_usage_guards() {
    let root = TempDirGuard::new("guards");

    let acp_list = run_isolated(root.path(), &["acp", "--list"]);
    assert!(acp_list.status.success());
    let acp_out = String::from_utf8_lossy(&acp_list.stdout);
    assert!(
        acp_out
            .lines()
            .filter(|l| !l.trim().is_empty())
            .all(|l| serde_json::from_str::<serde_json::Value>(l).is_ok()),
        "acp --list must emit valid JSONL"
    );

    assert_eq!(
        run_isolated(
            root.path(),
            &["acp", "--agent", "opencode", "--list-sessions", "-p", "hi"]
        )
        .status
        .code(),
        Some(2)
    );
    assert_eq!(
        run_isolated(root.path(), &["serve", "--host", "0.0.0.0"])
            .status
            .code(),
        Some(2)
    );
    assert_eq!(
        run_isolated(
            root.path(),
            &["node", "connect", "--hub", "https://example.com:8080"]
        )
        .status
        .code(),
        Some(2)
    );
    assert_eq!(
        run_isolated(
            root.path(),
            &["node", "connect", "--hub", "http://10.0.0.2:8080"]
        )
        .status
        .code(),
        Some(2)
    );
}

#[test]
fn missing_api_key_exits_fast_with_config_code_and_zero_diagnostic_noise() {
    let root = TempDirGuard::new("missing-key-preflight");
    let out = run_isolated(root.path(), &["-p", "当前项目是什么项目？"]);
    assert_eq!(
        out.status.code(),
        Some(3),
        "missing API key in text mode must exit with ExitCode::Config (3); stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        combined.contains("缺少 API Key"),
        "expected concise missing API key hint, got:\n{combined}"
    );
    for forbidden in [
        "[pony-agent][session]",
        "[pony-agent][runtime]",
        "[pony-runtime]",
        "[pony-provider]",
        "loading sessions from",
        "saving sessions to",
        "event flush dropped",
    ] {
        assert!(
            !combined.contains(forbidden),
            "internal diagnostic `{forbidden}` leaked on missing-key preflight:\n{combined}"
        );
    }
    let sessions_file = root
        .path()
        .join(".pony-agent")
        .join("cli-state")
        .join("cli-sessions.json");
    assert!(
        !sessions_file.exists(),
        "preflight must exit before creating/saving cli-sessions.json"
    );

    // `--result-json` in text mode must still write failure envelope on missing key.
    let envelope_path = root.path().join("missing-key-result.json");
    let with_envelope = run_isolated(
        root.path(),
        &[
            "-p",
            "hello",
            "--result-json",
            envelope_path.to_str().unwrap(),
        ],
    );
    assert!(
        !with_envelope.status.success(),
        "missing API key with --result-json must fail"
    );
    assert!(
        envelope_path.exists(),
        "missing API key with --result-json must still persist ResultEnvelope"
    );

    // `jsonl` mode must NOT be intercepted by text-mode preflight (stdout stays pure JSONL).
    let jsonl_out = run_isolated(root.path(), &["-p", "hello", "--output-format", "jsonl"]);
    assert!(!jsonl_out.status.success());
    let jsonl_stdout = String::from_utf8_lossy(&jsonl_out.stdout);
    for line in jsonl_stdout.lines().filter(|l| !l.trim().is_empty()) {
        assert!(
            serde_json::from_str::<serde_json::Value>(line).is_ok(),
            "non-JSON line leaked to jsonl stdout on missing key: {line}"
        );
    }
}

#[test]
fn text_mode_suppresses_internal_diagnostic_noise_and_verbose_restores_it() {
    let root = TempDirGuard::new("diag-noise-gate");
    let mock = MockGateway::start();

    let quiet = run_isolated(
        root.path(),
        &[
            "-g",
            &mock.url,
            "--api-key",
            "test-key",
            "-m",
            "test-model",
            "-p",
            "TRIGGER_500",
        ],
    );
    assert_eq!(quiet.status.code(), Some(4));
    let quiet_err = String::from_utf8_lossy(&quiet.stderr);
    for forbidden in [
        "[pony-agent][session]",
        "[pony-agent][runtime]",
        "[pony-runtime]",
        "[pony-provider]",
        "loading sessions from",
        "saving sessions to",
        "event flush dropped",
    ] {
        assert!(
            !quiet_err.contains(forbidden),
            "default text mode must suppress `{forbidden}`, got stderr:\n{quiet_err}"
        );
    }

    // Suppressed diagnostics must still be persisted to the log file.
    let log_file = root.path().join(".pony-agent").join("logs").join("pony-agent.log");
    if log_file.exists() {
        let log_text = fs::read_to_string(&log_file).unwrap_or_default();
        assert!(
            log_text.contains("[pony-provider]") || log_text.contains("[pony-runtime]"),
            "suppressed diagnostics must still persist to pony-agent.log"
        );
    }

    let verbose = run_isolated(
        root.path(),
        &[
            "-v",
            "-g",
            &mock.url,
            "--api-key",
            "test-key",
            "-m",
            "test-model",
            "-p",
            "TRIGGER_500",
        ],
    );
    assert_eq!(verbose.status.code(), Some(4));
    let verbose_err = String::from_utf8_lossy(&verbose.stderr);
    assert!(
        verbose_err.contains("[pony-provider]") || verbose_err.contains("[pony-runtime]"),
        "verbose mode (-v) must restore internal diagnostics on stderr, got:\n{verbose_err}"
    );
}

#[test]
fn e2e_provider_short_alias_resolves_without_prefix() {
    let root = TempDirGuard::new("provider-short-alias");

    // 1) `--provider openai` must resolve to `provider-openai` (exit 3 missing key, not exit 2 unknown provider).
    let out = run_isolated(root.path(), &["--provider", "openai", "-p", "hi"]);
    assert_eq!(
        out.status.code(),
        Some(3),
        "short alias `--provider openai` should resolve to provider-openai, stderr:
{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("OPENAI_API_KEY"),
        "expected OPENAI_API_KEY hint after resolving `openai`, got:
{stderr}"
    );

    // 2) `models list --provider openai` must list provider-openai models.
    let models_out = run_isolated(root.path(), &["models", "list", "--provider", "openai"]);
    assert_eq!(
        models_out.status.code(),
        Some(0),
        "models list --provider openai should succeed, stderr:
{}",
        String::from_utf8_lossy(&models_out.stderr)
    );
    let models_stdout = String::from_utf8_lossy(&models_out.stdout);
    assert!(
        models_stdout.contains("provider-openai"),
        "models list --provider openai should return provider-openai entries, got:
{models_stdout}"
    );
}

fn has_session_banner_line(output: &str) -> bool {
    output.lines().any(|line| {
        let trimmed = line.trim();
        trimmed.starts_with("Session") && trimmed.contains('·')
    })
}

#[test]
fn output_format_json_no_persist_and_acp_rejection_e2e() {
    let root = TempDirGuard::new("json-no-persist");

    // 1) `--output-format json --no-persist` without prompt (REPL rejected):
    //    must exit 2, emit single valid ResultEnvelope JSON on stdout, emit no `Session ·` chatter,
    //    and create ZERO files under `$HOME/.pony-agent/cli-state` or `$XDG_STATE_HOME/pony-agent/logs`.
    let repl_out = run_isolated(root.path(), &["--output-format", "json", "--no-persist"]);
    assert_eq!(
        repl_out.status.code(),
        Some(2),
        "json mode without prompt must exit 2, stderr: {}",
        String::from_utf8_lossy(&repl_out.stderr)
    );
    let repl_stdout = String::from_utf8_lossy(&repl_out.stdout);
    let repl_stderr = String::from_utf8_lossy(&repl_out.stderr);
    assert!(
        !has_session_banner_line(&repl_stderr),
        "json mode must suppress `Session ·` chatter on stderr, got: {repl_stderr}"
    );
    let repl_env: serde_json::Value = serde_json::from_str(repl_stdout.trim())
        .unwrap_or_else(|e| panic!("stdout must be single valid ResultEnvelope JSON: {e}; raw={repl_stdout:?}"));
    assert_eq!(repl_env["schema"], "pony.headless.result.v1");
    assert_eq!(repl_env["status"], "failed");
    assert_eq!(repl_env["exit_code"], 2);
    let cli_state_dir = root.path().join("home").join(".pony-agent").join("cli-state");
    let xdg_log_dir = root.path().join("xdg_state").join("pony-agent").join("logs");
    let home_log_dir = root
        .path()
        .join("home")
        .join(".local")
        .join("state")
        .join("pony-agent")
        .join("logs");
    assert!(
        !cli_state_dir.exists(),
        "--no-persist must not create $HOME/.pony-agent/cli-state ({})",
        cli_state_dir.display()
    );
    assert!(
        !xdg_log_dir.exists() && !home_log_dir.exists(),
        "--no-persist must not create local log directory ({} or {})",
        xdg_log_dir.display(),
        home_log_dir.display()
    );
    let default_ws_unix = root.path().join("home").join("pony_agent");
    let default_ws_docs = root.path().join("home").join("Documents");
    assert!(
        !default_ws_unix.exists() && !default_ws_docs.exists(),
        "--no-persist must not bootstrap default workspace directory ({} or {})",
        default_ws_unix.display(),
        default_ws_docs.display()
    );

    // 1b) Negative control (Unix): on Windows, `dirs::home_dir()` reads Win32 KnownFolder
    //     (ignoring `USERPROFILE`), so `HOME`-based directory creation is verified on Unix.
    #[cfg(unix)]
    {
    let control_root = TempDirGuard::new("json-persist-control");
    let control_out = run_isolated(control_root.path(), &["--output-format", "json"]);
    assert_eq!(control_out.status.code(), Some(2));
    let control_cli_state = control_root
        .path()
        .join("home")
        .join(".pony-agent")
        .join("cli-state");
    let control_xdg_log = control_root
        .path()
        .join("xdg_state")
        .join("pony-agent")
        .join("logs");
    let control_home_log = control_root
        .path()
        .join("home")
        .join(".local")
        .join("state")
        .join("pony-agent")
        .join("logs");
    assert!(
        control_cli_state.exists(),
        "without --no-persist, cli-state directory must be created ({})",
        control_cli_state.display()
    );
    assert!(
        control_xdg_log.exists() || control_home_log.exists(),
        "without --no-persist, local log directory must be created ({} or {})",
        control_xdg_log.display(),
        control_home_log.display()
    );
    }

    // 2) Argument Error (`--output-format json --no-persist -c --result-json <file>`) must emit stdout & file envelope
    let early_rj = root.path().join("early-arg-result.json");
    let early_rj_str = early_rj.to_string_lossy().to_string();
    let arg_err_out = run_isolated(
        root.path(),
        &["--output-format", "json", "--no-persist", "-c", "--result-json", &early_rj_str],
    );
    assert_eq!(arg_err_out.status.code(), Some(2));
    let early_rj_val: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(&early_rj).expect("early Argument Error must write --result-json"),
    )
    .expect("valid early --result-json");
    assert_eq!(early_rj_val["status"], "failed");
    assert_eq!(early_rj_val["exit_code"], 2);

    // 2b) Early REPL rejection with unwritable --result-json dir must escalate to exit 1
    let bad_early_dir = root.path().join("unwritable-early-dir");
    fs::create_dir_all(&bad_early_dir).expect("create bad early dir");
    let bad_early_str = bad_early_dir.to_string_lossy().to_string();
    let bad_early_out = run_isolated(
        root.path(),
        &["--output-format", "json", "--no-persist", "--result-json", &bad_early_str],
    );
    assert_eq!(bad_early_out.status.code(), Some(1));
    let arg_stdout = String::from_utf8_lossy(&arg_err_out.stdout);
    let arg_env: serde_json::Value = serde_json::from_str(arg_stdout.trim())
        .unwrap_or_else(|e| panic!("Argument Error under --output-format json must emit ResultEnvelope JSON: {e}; raw={arg_stdout:?}"));
    assert_eq!(arg_env["schema"], "pony.headless.result.v1");
    assert_eq!(arg_env["status"], "failed");
    assert_eq!(arg_env["exit_code"], 2);
    assert!(
        arg_env["failure_reason"]
            .as_str()
            .is_some_and(|s| s.contains("--no-persist")),
        "expected failure_reason to explain --no-persist conflict, got: {arg_env}"
    );

    // 3) `pony acp --agent <id> --output-format json` must fail-closed with exit 2 BEFORE spawning agent
    let acp_out = run_isolated(
        root.path(),
        &["acp", "--agent", "opencode", "--output-format", "json", "-p", "hi"],
    );
    let acp_stderr = String::from_utf8_lossy(&acp_out.stderr);
    assert_eq!(
        acp_out.status.code(),
        Some(2),
        "pony acp --agent opencode --output-format json must reject fail-closed with exit 2, stderr: {acp_stderr}"
    );
    assert!(
        acp_stderr.contains("--output-format json") && !acp_stderr.contains("必须显式给出 --agent"),
        "ACP rejection must hit json guard rather than missing --agent guard, stderr: {acp_stderr}"
    );
    assert!(
        !acp_stderr.contains("[pony] acp: agent="),
        "ACP json rejection must happen before spawning any external agent, stderr: {acp_stderr}"
    );
}


#[test]
fn output_format_json_real_turn_quiet_persist_failure_and_http_500_e2e() {
    let gw = MockGateway::start();
    let root = TempDirGuard::new("json-real-turn");

    // (a) Happy turn with `--output-format json --quiet --no-persist`:
    //     stdout strictly 1 line valid ResultEnvelope, stderr free of chatter, zero HOME/state writes.
    let ok_out = run_isolated(
        root.path(),
        &[
            "--output-format",
            "json",
            "--quiet",
            "--no-persist",
            "-g",
            &gw.url,
            "--api-key",
            "test-key",
            "-m",
            "mock-model",
            "-p",
            "hello",
        ],
    );
    assert_eq!(
        ok_out.status.code(),
        Some(0),
        "happy json turn must exit 0, stderr: {}",
        String::from_utf8_lossy(&ok_out.stderr)
    );
    let ok_stdout = String::from_utf8_lossy(&ok_out.stdout);
    let ok_lines: Vec<&str> = ok_stdout.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(
        ok_lines.len(),
        1,
        "json mode must emit strictly 1 JSON line on stdout, got {} lines: {ok_stdout:?}",
        ok_lines.len()
    );
    let ok_env: serde_json::Value = serde_json::from_str(ok_lines[0])
        .unwrap_or_else(|e| panic!("invalid ResultEnvelope JSON: {e}; raw={ok_stdout:?}"));
    assert_eq!(ok_env["schema"], "pony.headless.result.v1");
    assert_eq!(ok_env["status"], "completed");
    assert_eq!(ok_env["exit_code"], 0);
    assert!(
        ok_env["final_text"].as_str().is_some_and(|t| !t.trim().is_empty()),
        "happy turn envelope must include non-empty final_text: {ok_env}"
    );
    let ok_stderr = String::from_utf8_lossy(&ok_out.stderr);
    assert!(
        !ok_stderr.contains("Running turn") && !has_session_banner_line(&ok_stderr),
        "json --quiet must suppress stderr chatter, got: {ok_stderr}"
    );
    assert!(!root.path().join("home").join("pony_agent").exists());
    assert!(!root.path().join("home").join("Documents").exists());
    assert!(!root.path().join("home").join(".pony-agent").join("cli-state").exists());
    assert!(!root.path().join("xdg_state").join("pony-agent").join("logs").exists());
    assert!(!root.path().join("home").join(".local").join("state").join("pony-agent").join("logs").exists());
    let no_persist_baselines = root.path().join("data").join("PonyAgent").join("session_baselines");
    assert!(
        !no_persist_baselines.exists(),
        "--no-persist must not write session_baselines ({})",
        no_persist_baselines.display()
    );

    // (a2) Negative control: real turn WITHOUT `--no-persist` must materialize session_baselines files.
    let persist_turn_root = TempDirGuard::new("json-real-turn-persist-control");
    let persist_turn_out = run_isolated(
        persist_turn_root.path(),
        &[
            "--output-format",
            "json",
            "--quiet",
            "-g",
            &gw.url,
            "--api-key",
            "test-key",
            "-m",
            "mock-model",
            "-p",
            "hello",
        ],
    );
    assert_eq!(persist_turn_out.status.code(), Some(0));
    let persist_baselines = persist_turn_root
        .path()
        .join("data")
        .join("PonyAgent")
        .join("session_baselines");
    let baseline_count = fs::read_dir(&persist_baselines)
        .map(|rd| rd.filter_map(Result::ok).count())
        .unwrap_or(0);
    assert!(
        baseline_count > 0,
        "without --no-persist, real turn must write session_baselines files under {}",
        persist_baselines.display()
    );

    // (b) `--output-format json --result-json <existing_dir>` (unwritable path):
    //     fail-closed exit 1 + stdout envelope status=failed, exit_code=1, failure_reason non-empty.
    let bad_result_dir = root.path().join("unwritable-dir-target");
    fs::create_dir_all(&bad_result_dir).expect("create bad result dir");
    let bad_dir_str = bad_result_dir.to_string_lossy().to_string();
    let persist_fail_out = run_isolated(
        root.path(),
        &[
            "--output-format",
            "json",
            "--no-persist",
            "--result-json",
            &bad_dir_str,
            "-g",
            &gw.url,
            "--api-key",
            "test-key",
            "-m",
            "mock-model",
            "-p",
            "hello",
        ],
    );
    assert_eq!(
        persist_fail_out.status.code(),
        Some(1),
        "--result-json write failure must escalate to exit 1, stderr: {}",
        String::from_utf8_lossy(&persist_fail_out.stderr)
    );
    let pf_stdout = String::from_utf8_lossy(&persist_fail_out.stdout);
    let pf_lines: Vec<&str> = pf_stdout.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(pf_lines.len(), 1, "expected 1 JSON line on stdout: {pf_stdout:?}");
    let pf_env: serde_json::Value = serde_json::from_str(pf_lines[0]).expect("valid fail envelope");
    assert_eq!(pf_env["status"], "failed");
    assert_eq!(pf_env["exit_code"], 1);
    assert!(
        pf_env["failure_reason"].as_str().is_some_and(|r| !r.trim().is_empty()),
        "expected failure_reason on --result-json write failure: {pf_env}"
    );

    // (c) Failure turn (mock HTTP 500) under `--output-format json --quiet`:
    //     strictly 1 JSON line on stdout and exit code matching classify_failure (4 = ProviderNetwork).
    let err_out = run_isolated(
        root.path(),
        &[
            "--output-format",
            "json",
            "--quiet",
            "--no-persist",
            "-g",
            &gw.url,
            "--api-key",
            "test-key",
            "-m",
            "mock-model",
            "-p",
            "TRIGGER_500",
        ],
    );
    assert_eq!(
        err_out.status.code(),
        Some(4),
        "HTTP 500 under json mode must exit 4 (ProviderNetwork), stderr: {}",
        String::from_utf8_lossy(&err_out.stderr)
    );
    let err_stdout = String::from_utf8_lossy(&err_out.stdout);
    let err_lines: Vec<&str> = err_stdout.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(err_lines.len(), 1, "expected 1 JSON line on HTTP 500: {err_stdout:?}");
    let err_env: serde_json::Value = serde_json::from_str(err_lines[0]).expect("valid 500 envelope");
    assert_eq!(err_env["schema"], "pony.headless.result.v1");
    assert_eq!(err_env["status"], "failed");
    assert_eq!(err_env["exit_code"], 4);

}

#[test]
fn output_format_json_stdout_write_failure_dev_full_e2e() {
    // (d) Unix stdout write failure (`/dev/full`) under `--output-format json` must fail-closed (exit 1).
    #[cfg(unix)]
    if std::path::Path::new("/dev/full").exists() {
        let gw = MockGateway::start();
        let root = TempDirGuard::new("json-dev-full");
        let dev_full = fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .expect("open /dev/full");
        let full_rj = root.path().join("dev-full-reconciled.json");
        let full_rj_str = full_rj.to_string_lossy().to_string();
        let full_out = isolated_cmd(
            root.path(),
            &[
                "--output-format",
                "json",
                "--no-persist",
                "--result-json",
                &full_rj_str,
                "-g",
                &gw.url,
                "--api-key",
                "test-key",
                "-m",
                "mock-model",
                "-p",
                "hello",
            ],
        )
            .stdout(std::process::Stdio::from(dev_full))
            .stderr(std::process::Stdio::piped())
            .output()
            .expect("run pony with stdout=/dev/full");
        assert_eq!(
            full_out.status.code(),
            Some(1),
            "json stdout write error (/dev/full) must fail-closed with exit 1, stderr: {}",
            String::from_utf8_lossy(&full_out.stderr)
        );
        let reconciled: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(&full_rj).expect("reconciled --result-json must exist after /dev/full"),
        )
        .expect("valid reconciled --result-json");
        assert_eq!(reconciled["status"], "failed", "must not leave stale completed envelope: {reconciled}");
        assert_eq!(reconciled["exit_code"], 1, "reconciled exit_code must match process exit 1: {reconciled}");
        // Early-exit paths (REPL rejection & Argument Error) must also escalate to exit 1 on stdout write failure.
        for early_args in [
            &["--output-format", "json", "--no-persist"][..],
            &["--output-format", "json", "--no-persist", "-c"][..],
        ] {
            let dev_full_early = fs::OpenOptions::new()
                .write(true)
                .open("/dev/full")
                .expect("open /dev/full for early exit");
            let early_full_out = isolated_cmd(root.path(), early_args)
                .stdout(std::process::Stdio::from(dev_full_early))
                .stderr(std::process::Stdio::piped())
                .output()
                .expect("run early exit pony with stdout=/dev/full");
            assert_eq!(
                early_full_out.status.code(),
                Some(1),
                "early json exit ({early_args:?}) with stdout=/dev/full must fail-closed with exit 1, stderr: {}",
                String::from_utf8_lossy(&early_full_out.stderr)
            );
        }
    }
}


#[test]
fn output_format_text_quiet_session_banner_control_e2e() {
    let gw = MockGateway::start();
    let root = TempDirGuard::new("text-quiet-session-control");

    // Positive control: text mode WITHOUT `-q` must print the `Session  · <id>` banner line.
    let verbose_out = run_isolated(
        root.path(),
        &[
            "--no-persist",
            "-g",
            &gw.url,
            "--api-key",
            "test-key",
            "-m",
            "mock-model",
            "-p",
            "hello",
        ],
    );
    assert_eq!(verbose_out.status.code(), Some(0));
    let combined_default = format!(
        "{}
{}",
        String::from_utf8_lossy(&verbose_out.stdout),
        String::from_utf8_lossy(&verbose_out.stderr)
    );
    assert!(
        has_session_banner_line(&combined_default),
        "text mode without -q must emit `Session  ·` banner line, got: {combined_default}"
    );

    // Negative control: text mode WITH `-q` must suppress the `Session  · <id>` banner line.
    let quiet_out = run_isolated(
        root.path(),
        &[
            "-q",
            "--no-persist",
            "-g",
            &gw.url,
            "--api-key",
            "test-key",
            "-m",
            "mock-model",
            "-p",
            "hello",
        ],
    );
    assert_eq!(quiet_out.status.code(), Some(0));
    let combined_quiet = format!(
        "{}
{}",
        String::from_utf8_lossy(&quiet_out.stdout),
        String::from_utf8_lossy(&quiet_out.stderr)
    );
    assert!(
        !has_session_banner_line(&combined_quiet),
        "text mode with -q must suppress `Session  ·` banner line, got: {combined_quiet}"
    );
}
