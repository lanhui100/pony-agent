//! `pony update` 子进程 stderr 静默/verbose/出错脱敏 debug 契约测试。
//!
//! 驱动真实二进制 `env!("CARGO_BIN_EXE_pony")` 验证：
//! 1. 默认成功路径（`--check`）下 stderr 静默，不输出 `[pony-update]` 阶段日志与 debug 块；
//! 2. 显式 `--verbose` / `-v` 下实时输出 `[pony-update]` 阶段日志，且不重复输出失败 debug 块；
//! 3. 失败路径下 stderr 一次性输出 `诊断日志（debug）：` 与 `[pony-update]` 轨迹，且严格脱敏
//!    URL 中的 `userinfo`（账密）、`query`（如签名/token）与 `fragment`。

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const PONY_BIN: &str = env!("CARGO_BIN_EXE_pony");

struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::SeqCst);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "pony-update-stderr-{label}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&path)
            .unwrap_or_else(|err| panic!("创建隔离临时目录 {} 失败：{err}", path.display()));
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct MockRoute {
    status: u16,
    content_type: &'static str,
    body: Vec<u8>,
}

struct MockHttpServer {
    base: String,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockHttpServer {
    fn start(routes: Vec<(String, MockRoute)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback mock server");
        listener
            .set_nonblocking(true)
            .expect("set_nonblocking on mock listener");
        let addr = listener.local_addr().expect("mock local_addr");
        let base = format!("http://{addr}");
        let map: HashMap<String, MockRoute> = routes.into_iter().collect();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 4096];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let raw_path = req
                            .lines()
                            .next()
                            .and_then(|line| line.split_whitespace().nth(1))
                            .unwrap_or("/");
                        let path_only = raw_path.split('?').next().unwrap_or(raw_path);
                        let (status, reason, ct, body): (u16, &str, &str, &[u8]) =
                            if let Some(route) = map.get(path_only) {
                                let reason = match route.status {
                                    200 => "OK",
                                    404 => "Not Found",
                                    500 => "Internal Server Error",
                                    _ => "Status",
                                };
                                (route.status, reason, route.content_type, &route.body)
                            } else {
                                (404, "Not Found", "text/plain", b"not found")
                            };
                        let header = format!(
                            "HTTP/1.1 {status} {reason}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(header.as_bytes());
                        let _ = stream.write_all(body);
                        let _ = stream.flush();
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            base,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for MockHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn run_pony_update(root: &TempRoot, args: &[&str], extra_envs: &[(&str, String)]) -> Output {
    let base = root.path();
    let system_path = std::env::var_os("PATH")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| std::ffi::OsString::from("/usr/local/bin:/usr/bin:/bin"));
    let mut cmd = Command::new(PONY_BIN);
    cmd.arg("update")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear()
        .env("PATH", system_path)
        .env("HOME", base.join("home"))
        .env("XDG_CONFIG_HOME", base.join("xdg-config"))
        .env("XDG_DATA_HOME", base.join("xdg-data"))
        .env("PONY_AGENT_DATA_DIR", base.join("pony-agent-data"))
        .env("PONY_OTEL_TOKEN", "ci-test-token")
        .env("TERM", "dumb");
    for (k, v) in extra_envs {
        cmd.env(k, v);
    }
    cmd.output()
        .unwrap_or_else(|err| panic!("spawn {PONY_BIN} 失败：{err}"))
}

fn sample_manifest_json(version: &str, platform: &str) -> Vec<u8> {
    serde_json::json!({
        "schema": "pony-cli-manifest",
        "surface": "cli",
        "version": version,
        "generated_at": "2026-12-31T00:00:00Z",
        "platforms": {
            platform: {
                "asset": format!("pony-{platform}"),
                "sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                "size": 1024
            }
        }
    })
    .to_string()
    .into_bytes()
}

#[test]
fn update_check_default_is_silent_on_stderr_and_verbose_emits_phase_logs() {
    let Some(platform) = pony_agent_core::agent::updater::current_platform() else {
        return;
    };
    let root = TempRoot::new("silent-and-verbose");
    let target = root.path().join("pony-target");
    fs::write(&target, b"dummy").expect("write dummy target");

    let version = "99.9.9";
    let server = MockHttpServer::start(vec![
        (
            "/pony-agent/pony-cli-latest.json".to_string(),
            MockRoute {
                status: 200,
                content_type: "application/json",
                body: sample_manifest_json(version, platform),
            },
        ),
        (
            format!("/pony-agent/notes/pony-cli-{version}.md"),
            MockRoute {
                status: 200,
                content_type: "text/markdown; charset=utf-8",
                body: b"## Features\n- feat(update): clean quiet output\n".to_vec(),
            },
        ),
    ]);

    let envs = vec![
        (
            "PONY_UPDATE_MIRROR_BASE",
            format!("{}/pony-agent", server.base),
        ),
        ("PONY_UPDATE_ALLOW_INSECURE", "1".to_string()),
        (
            "PONY_UPDATE_INSTALL_PATH",
            target.to_string_lossy().to_string(),
        ),
    ];

    // 1) 默认模式：stderr 不得输出 [pony-update] 阶段日志或 debug 块
    let quiet = run_pony_update(&root, &["--check"], &envs);
    let quiet_stdout = String::from_utf8_lossy(&quiet.stdout);
    let quiet_stderr = String::from_utf8_lossy(&quiet.stderr);
    assert_eq!(
        quiet.status.code(),
        Some(0),
        "默认 --check 应 exit 0\nstdout:\n{quiet_stdout}\nstderr:\n{quiet_stderr}"
    );
    assert!(
        quiet_stdout.contains("v99.9.9") && quiet_stdout.contains("clean quiet output"),
        "stdout 应展示新版本与更新内容：\n{quiet_stdout}"
    );
    assert!(
        !quiet_stderr.contains("[pony-update]"),
        "默认成功路径 stderr 不得输出阶段日志：\n{quiet_stderr}"
    );
    assert!(
        !quiet_stderr.contains("诊断日志（debug）"),
        "默认成功路径 stderr 不得输出失败 debug 块：\n{quiet_stderr}"
    );

    // 2) --verbose / -v 模式：stderr 实时输出阶段日志
    for flag in ["--verbose", "-v"] {
        let verbose = run_pony_update(&root, &["--check", flag], &envs);
        let verbose_stderr = String::from_utf8_lossy(&verbose.stderr);
        assert_eq!(
            verbose.status.code(),
            Some(0),
            "{flag} --check 应 exit 0\nstderr:\n{verbose_stderr}"
        );
        assert!(
            verbose_stderr.contains("[pony-update] phase=discover"),
            "{flag} 应实时输出阶段日志：\n{verbose_stderr}"
        );
        assert!(
            !verbose_stderr.contains("诊断日志（debug）"),
            "{flag} 成功路径不应打印失败 debug 块：\n{verbose_stderr}"
        );
    }
}

#[test]
fn update_failure_flushes_sanitized_debug_logs_without_leaking_credentials_or_query() {
    let root = TempRoot::new("error-sanitized");
    let target = root.path().join("pony-target");
    fs::write(&target, b"dummy").expect("write dummy target");

    let server = MockHttpServer::start(vec![(
        "/manifests/pony-cli-latest.json".to_string(),
        MockRoute {
            status: 500,
            content_type: "text/plain",
            body: b"upstream error".to_vec(),
        },
    )]);

    // 在 URL 中注入 userinfo（账密）、query（签名/token）与 fragment，验证报错与 debug 均严格脱敏
    let host_port = server
        .base
        .strip_prefix("http://")
        .expect("mock server base starts with http://");
    let secret_manifest_url = format!(
        "http://alice:super-secret-pass@{host_port}/manifests/pony-cli-latest.json?X-Amz-Signature=topsecret999&token=ghp_leak123#frag-secret"
    );

    let envs = vec![
        ("PONY_UPDATE_MANIFEST_URL", secret_manifest_url),
        ("PONY_UPDATE_ALLOW_INSECURE", "1".to_string()),
        (
            "PONY_UPDATE_INSTALL_PATH",
            target.to_string_lossy().to_string(),
        ),
    ];

    let output = run_pony_update(&root, &["--check"], &envs);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code(),
        Some(3),
        "清单 HTTP 500 应返回网络/清单退出码 3\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains("诊断日志（debug）："),
        "失败路径必须输出诊断日志标题：\n{stderr}"
    );
    assert!(
        stderr.contains("[pony-update] phase=discover"),
        "失败路径必须输出脱敏阶段轨迹：\n{stderr}"
    );

    for secret in [
        "alice",
        "super-secret-pass",
        "X-Amz-Signature",
        "topsecret999",
        "ghp_leak123",
        "frag-secret",
    ] {
        assert!(
            !stderr.contains(secret) && !stdout.contains(secret),
            "输出不得泄露敏感片段 {secret:?}\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
    }

    // 同一失败路径在 --verbose / -v 下应实时输出阶段日志，且不重复输出 `诊断日志（debug）：` 块
    for flag in ["--verbose", "-v"] {
        let verbose_fail = run_pony_update(&root, &["--check", flag], &envs);
        let v_stderr = String::from_utf8_lossy(&verbose_fail.stderr);
        assert_eq!(verbose_fail.status.code(), Some(3), "{flag} 失败应 exit 3");
        assert!(
            v_stderr.contains("[pony-update] phase=discover"),
            "{flag} 失败应输出阶段日志：\n{v_stderr}"
        );
        assert!(
            !v_stderr.contains("诊断日志（debug）："),
            "{flag} 失败不得重复吐出失败 debug 块：\n{v_stderr}"
        );
    }
}

#[test]
fn update_json_mode_stdout_is_pure_single_line_json_and_notes_404_degrades_silently() {
    let Some(platform) = pony_agent_core::agent::updater::current_platform() else {
        return;
    };
    let root = TempRoot::new("json-and-notes-404");
    let target = root.path().join("pony-target");
    fs::write(&target, b"dummy").expect("write dummy target");

    let version = "99.9.9";
    // 1) notes 含换行与引号时，--json stdout 必须是单行合法 JSON
    let server_with_notes = MockHttpServer::start(vec![
        (
            "/pony-agent/pony-cli-latest.json".to_string(),
            MockRoute {
                status: 200,
                content_type: "application/json",
                body: sample_manifest_json(version, platform),
            },
        ),
        (
            format!("/pony-agent/notes/pony-cli-{version}.md"),
            MockRoute {
                status: 200,
                content_type: "text/markdown; charset=utf-8",
                body: b"## Features\n- feat: support \"quoted\" notes\n- second line\n".to_vec(),
            },
        ),
    ]);
    let envs_notes = vec![
        (
            "PONY_UPDATE_MIRROR_BASE",
            format!("{}/pony-agent", server_with_notes.base),
        ),
        ("PONY_UPDATE_ALLOW_INSECURE", "1".to_string()),
        (
            "PONY_UPDATE_INSTALL_PATH",
            target.to_string_lossy().to_string(),
        ),
    ];
    let json_ok = run_pony_update(&root, &["--check", "--json"], &envs_notes);
    let json_ok_stdout = String::from_utf8_lossy(&json_ok.stdout);
    let json_ok_stderr = String::from_utf8_lossy(&json_ok.stderr);
    assert_eq!(
        json_ok.status.code(),
        Some(0),
        "--check --json 应 exit 0\nstderr:\n{json_ok_stderr}"
    );
    assert_eq!(
        json_ok_stdout.lines().count(),
        1,
        "--json stdout 必须是严格单行：\n{json_ok_stdout}"
    );
    let parsed_ok: serde_json::Value =
        serde_json::from_str(json_ok_stdout.trim()).expect("--json stdout 必须是合法 JSON");
    assert_eq!(parsed_ok["ok"], serde_json::Value::Bool(true));
    assert!(
        parsed_ok["release_notes"]
            .as_str()
            .is_some_and(|s| s.contains("\"quoted\"")),
        "release_notes 应正确转义在 JSON 内：{parsed_ok}"
    );
    assert!(
        json_ok_stderr.trim().is_empty(),
        "--json 成功路径 stderr 应完全静默：\n{json_ok_stderr}"
    );

    // 2) MinIO 独立 notes 返回 404 时严格静默降级、不阻塞 --check，且 exit 0
    let server_no_notes = MockHttpServer::start(vec![(
        "/pony-agent/pony-cli-latest.json".to_string(),
        MockRoute {
            status: 200,
            content_type: "application/json",
            body: sample_manifest_json(version, platform),
        },
    )]);
    let envs_404 = vec![
        (
            "PONY_UPDATE_MIRROR_BASE",
            format!("{}/pony-agent", server_no_notes.base),
        ),
        ("PONY_UPDATE_ALLOW_INSECURE", "1".to_string()),
        (
            "PONY_UPDATE_INSTALL_PATH",
            target.to_string_lossy().to_string(),
        ),
    ];
    let degraded = run_pony_update(&root, &["--check", "--json"], &envs_404);
    assert_eq!(degraded.status.code(), Some(0), "notes 404 不得阻塞 --check");
    let parsed_degraded: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&degraded.stdout).trim())
            .expect("notes 404 降级时 stdout 仍应为合法 JSON");
    assert!(
        parsed_degraded.get("release_notes").is_none(),
        "notes 缺失时不应输出 release_notes 字段：{parsed_degraded}"
    );

    // 3) --json 失败路径：stdout 仍为单行合法 JSON 错误收据
    let server_err = MockHttpServer::start(vec![(
        "/manifests/pony-cli-latest.json".to_string(),
        MockRoute {
            status: 500,
            content_type: "text/plain",
            body: b"boom".to_vec(),
        },
    )]);
    let envs_err = vec![
        (
            "PONY_UPDATE_MANIFEST_URL",
            format!("{}/manifests/pony-cli-latest.json", server_err.base),
        ),
        ("PONY_UPDATE_ALLOW_INSECURE", "1".to_string()),
        (
            "PONY_UPDATE_INSTALL_PATH",
            target.to_string_lossy().to_string(),
        ),
    ];
    let json_fail = run_pony_update(&root, &["--check", "--json"], &envs_err);
    let json_fail_stdout = String::from_utf8_lossy(&json_fail.stdout);
    assert_eq!(json_fail.status.code(), Some(3));
    assert_eq!(
        json_fail_stdout.lines().count(),
        1,
        "--json 失败时 stdout 必须是严格单行：\n{json_fail_stdout}"
    );
    let parsed_fail: serde_json::Value =
        serde_json::from_str(json_fail_stdout.trim()).expect("--json 失败 stdout 必须是合法 JSON");
    assert_eq!(parsed_fail["ok"], serde_json::Value::Bool(false));
}
