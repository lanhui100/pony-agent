//! 原 `tui.rs` 内联测试模块 `mod cli_self_update_tests`（Step1 机械外移，断言零改动）。

    use super::*;
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, MutexGuard};
    use std::time::{Duration, Instant};

    // ── 临时目录（谁创建谁清理：Drop 时整目录删除） ────────────────────────
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            static SEQ: AtomicUsize = AtomicUsize::new(0);
            let seq = SEQ.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir().join(format!(
                "pony-update-test-{}-{seq}-{label}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("必须能创建测试临时目录");
            Self { path }
        }

        fn join(&self, name: &str) -> PathBuf {
            self.path.join(name)
        }

        /// 残留断言：成功/失败路径都不得留下 `.new*` / `.part` / `.update.lock`。
        fn leftover_artifacts(&self) -> Vec<String> {
            std::fs::read_dir(&self.path)
                .expect("必须能列临时目录")
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.file_name().to_string_lossy().to_string())
                .filter(|name| {
                    name.contains(".new") || name.contains(".part") || name.ends_with(".update.lock")
                })
                .collect()
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        format!("{:x}", hasher.finalize())
    }

    /// 本机在发布侧平台标识白名单里的取值（仅用于构造清单夹具，不依赖 `current_platform()`）。
    fn test_platform() -> &'static str {
        match (std::env::consts::OS, std::env::consts::ARCH) {
            ("linux", "x86_64") => "linux-x86_64",
            ("linux", "aarch64") => "linux-aarch64",
            ("macos", "x86_64") => "macos-x86_64",
            ("macos", "aarch64") => "macos-aarch64",
            other => panic!("本用例组只覆盖 unix 平台，实际={other:?}"),
        }
    }

    fn manifest_json(
        version: &str,
        platform: &str,
        asset: &str,
        sha256: &str,
        size: u64,
    ) -> String {
        json!({
            "schema": "pony-cli-manifest",
            "version": version,
            "generated_at": "2026-11-07T00:00:00Z",
            "platforms": { platform: { "asset": asset, "sha256": sha256, "size": size } }
        })
        .to_string()
    }

    /// 夹具「更新版本」= 本机 crate 版本 patch + 1。
    ///
    /// 不可硬编码：清单版本一旦与本机 `CARGO_PKG_VERSION` 相等，`is_newer_semver` 判「不新」，
    /// updater 会走「同版本内容不一致 ⇒ 不覆盖」分支并 exit 0，整组用例集体假红
    /// （v0.1.184 发版实测：硬编码 0.1.184 撞上 bump 后的本机版本，10 条用例全红）。
    fn fixture_version() -> String {
        let current = env!("CARGO_PKG_VERSION");
        let mut parts = current.split('.');
        let major = parts.next().unwrap_or("0");
        let minor = parts.next().unwrap_or("0");
        let patch: u64 = parts.next().unwrap_or("0").parse().unwrap_or(0);
        format!("{major}.{minor}.{}", patch + 1)
    }

    /// 夹具资产名（与 `fixture_version()` 同源，安装后回验要求自报版本等于清单版本）。
    fn fixture_asset_name() -> String {
        format!("pony-tui_{}_test", fixture_version())
    }

    /// 伪造「新二进制」：`--version` 逐字打印与 `cli_version_string()` 同形的输出
    /// （`pony <ver> · <os>-<arch>` + `binary: <path>`），使 C6-5 的安装后回验可通过。
    fn fake_binary_script(version: &str, install_path: &Path) -> Vec<u8> {
        format!(
            "#!/bin/sh\nprintf 'pony {version} · {}-{}\\nbinary: {}\\n'\n",
            std::env::consts::OS,
            std::env::consts::ARCH,
            install_path.display()
        )
        .into_bytes()
    }

    // ── env 注入守卫：进程级环境变量必须串行化，用例结束逐项还原 ─────────────
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct EnvGuard {
        _lock: MutexGuard<'static, ()>,
        saved: Vec<(&'static str, Option<String>)>,
    }

    impl EnvGuard {
        fn acquire(vars: &[(&'static str, String)]) -> Self {
            let lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
            let mut saved = Vec::new();
            for (key, value) in vars {
                saved.push((*key, std::env::var(key).ok()));
                std::env::set_var(key, value);
            }
            Self {
                _lock: lock,
                saved,
            }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (key, value) in &self.saved {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    // ── 极简 HTTP mock（单线程 + 固定路由；不复用 runtime 的私有 MockHttpServer） ──
    enum Route {
        Json(String),
        Bytes(Vec<u8>),
        Redirect(String),
        /// 声明 `Content-Length` 大于实发字节数（截断注入）。
        Truncated { declared: usize, actual: Vec<u8> },
        /// 先发出响应头，随后停滞 `stall_ms`（超时注入；停滞发生在被测算语里，不是测试盲等）。
        Stall { head: Vec<u8>, stall_ms: u64 },
        /// 返回指定 HTTP 状态码（空响应体；用于 503/404 故障注入）。
        Status(u16),
        /// 前 `remaining_failures` 次命中返回 `status`，之后返回 `200 OK` + `body`。
        FailOnceThenBytes {
            status: u16,
            body: Vec<u8>,
            remaining_failures: AtomicUsize,
        },
    }

    struct MockServer {
        base: String,
        requests: Arc<Mutex<Vec<String>>>,
        shutdown: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl MockServer {
        /// 先占端口再建路由：需要把 mock 自身 base URL 写进 `Location`（重定向用例）时必须两段式。
        fn bind() -> (TcpListener, String) {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
            let address = listener.local_addr().expect("mock server addr");
            (listener, format!("http://{address}"))
        }

        fn start(routes: Vec<(String, Route)>) -> Self {
            let (listener, base) = Self::bind();
            Self::serve(listener, base, routes)
        }

        fn serve(listener: TcpListener, base: String, routes: Vec<(String, Route)>) -> Self {
            listener.set_nonblocking(true).expect("nonblocking mock");
            let requests = Arc::new(Mutex::new(Vec::new()));
            let requests_for_thread = Arc::clone(&requests);
            let shutdown = Arc::new(AtomicBool::new(false));
            let shutdown_for_thread = Arc::clone(&shutdown);
            let handle = std::thread::spawn(move || {
                while !shutdown_for_thread.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, _)) => handle_mock_connection(stream, &routes, &requests_for_thread),
                        Err(ref error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            // 非阻塞 accept 轮询（2ms 粒度）以支持确定性 shutdown；不是测试盲等。
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                base,
                requests,
                shutdown,
                handle: Some(handle),
            }
        }

        fn path_of(&self, suffix: &str) -> String {
            format!("{}{}", self.base, suffix)
        }

        fn requests_snapshot(&self) -> Vec<String> {
            self.requests
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone()
        }
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.shutdown.store(true, Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn handle_mock_connection(
        mut stream: TcpStream,
        routes: &[(String, Route)],
        requests: &Arc<Mutex<Vec<String>>>,
    ) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut buffer = [0u8; 4096];
        let Ok(read) = stream.read(&mut buffer) else {
            return;
        };
        if read == 0 {
            return;
        }
        let request = String::from_utf8_lossy(&buffer[..read]).to_string();
        let path = request
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or("/")
            .to_string();
        requests
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(path.clone());
        // 最长后缀匹配：资产 URL 的路径段由实现决定，按资产名后缀命中，避免把 URL 构造方式写死进测试。
        let route = routes
            .iter()
            .filter(|(suffix, _)| path.ends_with(suffix.as_str()))
            .max_by_key(|(suffix, _)| suffix.len())
            .map(|(_, route)| route);
        match route {
            Some(Route::Json(body)) => write_mock_response(
                &mut stream,
                200,
                "application/json",
                body.as_bytes(),
            ),
            Some(Route::Bytes(body)) => write_mock_response(
                &mut stream,
                200,
                "application/octet-stream",
                body,
            ),
            Some(Route::Redirect(location)) => {
                let _ = write!(
                    stream,
                    "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.flush();
            }
            Some(Route::Truncated { declared, actual }) => {
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {declared}\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(actual);
                let _ = stream.flush();
                // 连接在此 drop：客户端读到的字节数少于声明的 Content-Length（截断）。
            }
            Some(Route::Stall { head, stall_ms }) => {
                let _ = stream.write_all(head);
                let _ = stream.flush();
                std::thread::sleep(Duration::from_millis(*stall_ms));
            }
            Some(Route::Status(status)) => {
                let reason = match *status {
                    404 => "Not Found",
                    503 => "Service Unavailable",
                    500 => "Internal Server Error",
                    _ => "Error",
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.flush();
            }
            Some(Route::FailOnceThenBytes {
                status,
                body,
                remaining_failures,
            }) => {
                let prev = remaining_failures
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
                if prev.is_ok() {
                    let reason = match *status {
                        404 => "Not Found",
                        503 => "Service Unavailable",
                        500 => "Internal Server Error",
                        _ => "Error",
                    };
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.flush();
                } else {
                    write_mock_response(&mut stream, 200, "application/octet-stream", body);
                }
            }
            None => {
                let _ = write!(
                    stream,
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.flush();
            }
        }
    }

    fn write_mock_response(stream: &mut TcpStream, status: u16, content_type: &str, body: &[u8]) {
        let head = format!(
            "HTTP/1.1 {status} OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(body);
        let _ = stream.flush();
    }

    /// 统一的逃生舱注入：只在使用 mock 的用例内生效，用例结束自动还原。
    fn update_env(
        mock: &MockServer,
        install_path: &Path,
        manifest_suffix: &str,
        budget_secs: u64,
    ) -> EnvGuard {
        EnvGuard::acquire(&[
            (
                "PONY_UPDATE_MANIFEST_URL",
                mock.path_of(manifest_suffix),
            ),
            ("PONY_UPDATE_ALLOW_INSECURE", "1".to_string()),
            (
                "PONY_UPDATE_INSTALL_PATH",
                install_path.display().to_string(),
            ),
            (
                "PONY_UPDATE_DOWNLOAD_BUDGET_SECS",
                budget_secs.to_string(),
            ),
        ])
    }

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    // ── C7-19：`pony update` 解析（默认值 + 各旗标） ────────────────────────

    #[test]
    fn parse_cli_action_update_defaults_to_check_install_mode() {
        match parse_cli_action(&args(&["update"])) {
            CliAction::Update {
                check,
                force,
                pin,
                json,
                verbose,
            } => {
                assert!(!check, "裸 `pony update` 必须是「检查并安装」而非 --check");
                assert!(!force, "默认不得允许降级/重装");
                assert!(pin.is_none(), "默认不得指定版本");
                assert!(!json, "默认输出人可读收据而非 JSON");
                assert!(!verbose, "默认静默阶段日志，不得自动开启 verbose");
            }
            other => panic!("`pony update` 必须解析为 CliAction::Update，实际={other:?}"),
        }
    }

    #[test]
    fn parse_cli_action_update_recognises_each_flag() {
        // --check
        match parse_cli_action(&args(&["update", "--check"])) {
            CliAction::Update {
                check,
                force,
                pin,
                json,
                verbose,
            } => {
                assert!(check, "--check 必须置位 check");
                assert!(!force && pin.is_none() && !json && !verbose);
            }
            other => panic!("`update --check` 必须解析为 Update，实际={other:?}"),
        }

        // --json
        match parse_cli_action(&args(&["update", "--json"])) {
            CliAction::Update { check, json, .. } => {
                assert!(json, "--json 必须置位 json");
                assert!(!check);
            }
            other => panic!("`update --json` 必须解析为 Update，实际={other:?}"),
        }

        // --verbose / -v
        for flag in ["--verbose", "-v"] {
            match parse_cli_action(&args(&["update", flag])) {
                CliAction::Update { verbose, .. } => {
                    assert!(verbose, "{flag} 必须置位 verbose");
                }
                other => panic!("`update {flag}` 必须解析为 Update，实际={other:?}"),
            }
        }

        // --force --pin <ver>
        match parse_cli_action(&args(&["update", "--force", "--pin", "0.1.182"])) {
            CliAction::Update { force, pin, .. } => {
                assert!(force, "--force 必须置位 force");
                assert_eq!(
                    pin.as_deref(),
                    Some("0.1.182"),
                    "--pin 必须携带版本号原值"
                );
            }
            other => panic!("`update --force --pin` 必须解析为 Update，实际={other:?}"),
        }
    }

    // ── C7-20：非法用法必须 Invalid 且自带取值口径 ──────────────────────────

    #[test]
    fn parse_cli_action_update_rejects_missing_pin_value_and_unknown_flag() {
        // ① `--pin` 缺值
        match parse_cli_action(&args(&["update", "--pin"])) {
            CliAction::Invalid(message) => {
                assert!(
                    message.contains("--pin"),
                    "缺值错误必须点名 --pin 并给出用法，实际={message}"
                );
            }
            other => panic!("`update --pin`（缺值）必须解析为 Invalid，实际={other:?}"),
        }

        // ② 未知选项
        match parse_cli_action(&args(&["update", "--bogus"])) {
            CliAction::Invalid(message) => {
                assert!(
                    message.contains("--bogus"),
                    "未知选项错误必须点名用户输入，实际={message}"
                );
                assert!(
                    message.contains("--check") && message.contains("--pin"),
                    "未知选项错误必须自带本子命令的取值口径，实际={message}"
                );
            }
            other => panic!("`update --bogus` 必须解析为 Invalid，实际={other:?}"),
        }
    }

    // ── C7-8：正常路径（发现→下载→校验→原子安装→回验） ─────────────────────

    #[test]
    fn update_installs_verified_artifact_end_to_end() {
        // Arrange
        let dir = TempDir::new("e2e-ok");
        let install_path = dir.join("pony");
        let platform = test_platform();
        let asset_name = fixture_asset_name();
        let script = fake_binary_script(&fixture_version(), &install_path);
        let manifest = manifest_json(
            &fixture_version(),
            platform,
            &asset_name,
            &sha256_hex(&script),
            script.len() as u64,
        );
        let mock = MockServer::start(vec![
            (format!("/{asset_name}"), Route::Bytes(script.clone())),
            ("/manifest".to_string(), Route::Json(manifest)),
        ]);
        let _env = update_env(&mock, &install_path, "/manifest", 30);

        // Act
        let code = run_update_action(false, false, None, false);

        // Assert
        assert_eq!(code, 0, "正常路径必须成功退出（退出码 0）");
        assert_eq!(
            std::fs::read(&install_path).expect("安装目标必须存在"),
            script,
            "安装结果必须逐字节等于 mock 资产内容"
        );
        let mode = std::fs::metadata(&install_path)
            .expect("目标元数据必须可读")
            .permissions()
            .mode();
        assert_ne!(mode & 0o111, 0, "安装后必须带可执行位，实际 mode={mode:o}");
        let paths = mock.requests_snapshot();
        assert!(
            paths.iter().any(|path| path.ends_with("/manifest")),
            "必须请求清单，实际请求序列={paths:?}"
        );
        assert!(
            paths.iter().any(|path| path.ends_with(asset_name.as_str())),
            "必须下载清单声明的资产，实际请求序列={paths:?}"
        );
        let leftovers = dir.leftover_artifacts();
        assert!(
            leftovers.is_empty(),
            "成功路径必须清理临时文件与 lock，实际残留={leftovers:?}"
        );
    }

    // ── C7-9：sha256 不匹配 ⇒ 目标逐字节未变 + 无残留 ───────────────────────

    #[test]
    fn update_rejects_sha256_mismatch_without_touching_existing_binary() {
        // Arrange：既有二进制写哨兵内容；清单声明的 sha256 与实际资产不符。
        let dir = TempDir::new("e2e-sha-mismatch");
        let install_path = dir.join("pony");
        std::fs::write(&install_path, b"OLD-INSTALLED-BINARY").expect("必须能写入哨兵二进制");
        let platform = test_platform();
        let asset_name = fixture_asset_name();
        let script = fake_binary_script(&fixture_version(), &install_path);
        let wrong_sha = sha256_hex(b"a-different-payload");
        assert_ne!(wrong_sha, sha256_hex(&script), "夹具必须真的不一致");
        let manifest = manifest_json(
            &fixture_version(),
            platform,
            &asset_name,
            &wrong_sha,
            script.len() as u64,
        );
        let mock = MockServer::start(vec![
            (format!("/{asset_name}"), Route::Bytes(script)),
            ("/manifest".to_string(), Route::Json(manifest)),
        ]);
        let _env = update_env(&mock, &install_path, "/manifest", 30);

        // Act
        let code = run_update_action(false, false, None, false);

        // Assert
        assert_eq!(code, 1, "sha256 不符属校验失败 ⇒ 退出码 1（契约 C2）");
        assert_eq!(
            std::fs::read(&install_path).expect("目标必须仍可读"),
            b"OLD-INSTALLED-BINARY".to_vec(),
            "校验失败必须不触碰既有二进制（逐字节不变）"
        );
        let leftovers = dir.leftover_artifacts();
        assert!(
            leftovers.is_empty(),
            "校验失败路径必须清理临时文件，实际残留={leftovers:?}"
        );
        assert!(
            mock.requests_snapshot()
                .iter()
                .any(|path| path.ends_with(asset_name.as_str())),
            "夹具必须真的把资产下载下来（否则本用例退化为清单层失败）"
        );
    }

    // ── C7-10：404（清单 / 资产） ───────────────────────────────────────────

    #[test]
    fn update_reports_http_status_when_manifest_is_missing() {
        let dir = TempDir::new("e2e-manifest-404");
        let install_path = dir.join("pony");
        // 全部路径 404（mock 未注册任何路由）。
        let mock = MockServer::start(Vec::new());
        let _env = update_env(&mock, &install_path, "/manifest", 30);

        let code = run_update_action(false, false, None, false);

        assert_eq!(code, 3, "清单 404 属网络/HTTP 失败 ⇒ 退出码 3（契约 C2）");
        assert!(
            !install_path.exists(),
            "清单 404 不得写盘（不得创建安装目标）"
        );
        assert!(
            !mock.requests_snapshot().is_empty(),
            "必须真的发出过清单请求"
        );
    }

    #[test]
    fn update_reports_http_status_when_asset_is_missing() {
        let dir = TempDir::new("e2e-asset-404");
        let install_path = dir.join("pony");
        let platform = test_platform();
        let asset_name = fixture_asset_name();
        let script = fake_binary_script(&fixture_version(), &install_path);
        let manifest = manifest_json(
            &fixture_version(),
            platform,
            &asset_name,
            &sha256_hex(&script),
            script.len() as u64,
        );
        // 只注册清单：资产路径一律 404。
        let mock = MockServer::start(vec![(
            "/manifest".to_string(),
            Route::Json(manifest),
        )]);
        let _env = update_env(&mock, &install_path, "/manifest", 30);

        let code = run_update_action(false, false, None, false);

        assert_eq!(code, 3, "资产 404 属网络/HTTP 失败 ⇒ 退出码 3（契约 C2）");
        assert!(!install_path.exists(), "资产 404 不得写盘");
        let paths = mock.requests_snapshot();
        assert!(
            paths.iter().any(|path| path.ends_with(asset_name.as_str())),
            "必须真的尝试下载资产，实际请求序列={paths:?}"
        );
    }

    // ── C7-11：畸形 JSON ────────────────────────────────────────────────────

    #[test]
    fn update_rejects_malformed_manifest_json_without_writing() {
        let dir = TempDir::new("e2e-malformed");
        let install_path = dir.join("pony");
        let mock = MockServer::start(vec![(
            "/manifest".to_string(),
            Route::Json("{\"platforms\":".to_string()),
        )]);
        let _env = update_env(&mock, &install_path, "/manifest", 30);

        let code = run_update_action(false, false, None, false);

        assert_eq!(code, 3, "畸形清单属清单失败 ⇒ 退出码 3（契约 C2）");
        assert!(!install_path.exists(), "畸形清单不得写盘");
        assert!(
            dir.leftover_artifacts().is_empty(),
            "畸形清单不得留下任何临时文件"
        );
    }

    // ── C7-12：平台缺失 ─────────────────────────────────────────────────────

    #[test]
    fn update_reports_unsupported_platform_for_missing_entry() {
        let dir = TempDir::new("e2e-platform-missing");
        let install_path = dir.join("pony");
        // 清单只声明一个「不是本机」的平台。
        let other_platform = if test_platform() == "windows-x86_64" {
            "linux-x86_64"
        } else {
            "windows-x86_64"
        };
        let script = fake_binary_script(&fixture_version(), &install_path);
        let manifest = manifest_json(
            &fixture_version(),
            other_platform,
            "pony-tui_other",
            &sha256_hex(&script),
            script.len() as u64,
        );
        let mock = MockServer::start(vec![
            ("/pony-tui_other".to_string(), Route::Bytes(script)),
            ("/manifest".to_string(), Route::Json(manifest)),
        ]);
        let _env = update_env(&mock, &install_path, "/manifest", 30);

        let code = run_update_action(false, false, None, false);

        assert_eq!(code, 3, "平台缺失属清单失败 ⇒ 退出码 3（契约 C2）");
        assert!(!install_path.exists(), "平台缺失不得写盘");
        let paths = mock.requests_snapshot();
        assert!(
            !paths.iter().any(|path| path.ends_with("/pony-tui_other")),
            "平台缺失时不得下载任何资产，实际请求序列={paths:?}"
        );
    }

    // ── C7-13：下载被截断（声明长度 > 实发） ─────────────────────────────────

    #[test]
    fn update_fails_on_truncated_download_without_writing() {
        let dir = TempDir::new("e2e-truncated");
        let install_path = dir.join("pony");
        let platform = test_platform();
        let asset_name = fixture_asset_name();
        let full_payload = vec![7u8; 1000];
        let manifest = manifest_json(
            &fixture_version(),
            platform,
            &asset_name,
            &sha256_hex(&full_payload),
            full_payload.len() as u64,
        );
        let mock = MockServer::start(vec![
            (
                format!("/{asset_name}"),
                Route::Truncated {
                    declared: 1000,
                    actual: full_payload[..500].to_vec(),
                },
            ),
            ("/manifest".to_string(), Route::Json(manifest)),
        ]);
        let _env = update_env(&mock, &install_path, "/manifest", 30);

        let code = run_update_action(false, false, None, false);

        assert_ne!(code, 0, "截断下载必须失败（不得以 0 收尾）");
        assert!(
            !install_path.exists(),
            "截断下载不得写盘（不得留下半个可执行文件）"
        );
        assert!(
            dir.leftover_artifacts().is_empty(),
            "截断下载不得残留临时文件，实际残留={:?}",
            dir.leftover_artifacts()
        );
    }

    // ── C7-14：lock 已存在 ⇒ NotWritable 且不删他人 lock ─────────────────────

    #[test]
    fn update_refuses_concurrent_instance_and_preserves_foreign_lock() {
        let dir = TempDir::new("e2e-lock");
        let install_path = dir.join("pony");
        let foreign_lock = dir.join("pony.update.lock");
        std::fs::write(&foreign_lock, b"another-pony-update-running")
            .expect("必须能写入他人 lock 文件");
        let platform = test_platform();
        let asset_name = fixture_asset_name();
        let script = fake_binary_script(&fixture_version(), &install_path);
        let manifest = manifest_json(
            &fixture_version(),
            platform,
            &asset_name,
            &sha256_hex(&script),
            script.len() as u64,
        );
        let mock = MockServer::start(vec![
            (format!("/{asset_name}"), Route::Bytes(script)),
            ("/manifest".to_string(), Route::Json(manifest)),
        ]);
        let _env = update_env(&mock, &install_path, "/manifest", 30);

        let code = run_update_action(false, false, None, false);

        assert_eq!(code, 4, "并发实例冲突属安装失败 ⇒ 退出码 4（契约 C2）");
        assert!(
            foreign_lock.exists(),
            "不得删除他人的 lock 文件（否则两个实例会同时进入安装段）"
        );
        assert_eq!(
            std::fs::read(&foreign_lock).expect("他人 lock 必须仍可读"),
            b"another-pony-update-running".to_vec(),
            "他人 lock 内容不得被覆盖"
        );
        assert!(!install_path.exists(), "锁冲突不得写盘");
    }

    // ── C7-15：只读目标目录 ⇒ NotWritable 且无新增文件 ───────────────────────

    #[test]
    fn update_reports_not_writable_for_read_only_install_directory() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new("e2e-readonly");
        let readonly_dir = dir.join("readonly-install");
        std::fs::create_dir_all(&readonly_dir).expect("必须能创建只读目录");
        let install_path = readonly_dir.join("pony");
        let platform = test_platform();
        let asset_name = fixture_asset_name();
        let script = fake_binary_script(&fixture_version(), &install_path);
        let manifest = manifest_json(
            &fixture_version(),
            platform,
            &asset_name,
            &sha256_hex(&script),
            script.len() as u64,
        );
        let mock = MockServer::start(vec![
            (format!("/{asset_name}"), Route::Bytes(script)),
            ("/manifest".to_string(), Route::Json(manifest)),
        ]);
        let _env = update_env(&mock, &install_path, "/manifest", 30);
        std::fs::set_permissions(&readonly_dir, std::fs::Permissions::from_mode(0o555))
            .expect("必须能把安装目录设为只读");

        // 收尾保证：无论断言是否失败都恢复 0o755（否则污染临时目录清理）。
        struct RestorePerms(PathBuf);
        impl Drop for RestorePerms {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
            }
        }
        let _restore = RestorePerms(readonly_dir.clone());

        let code = run_update_action(false, false, None, false);

        assert_eq!(code, 4, "不可写安装目录属安装失败 ⇒ 退出码 4（契约 C2）");
        let entries: Vec<String> = std::fs::read_dir(&readonly_dir)
            .expect("必须能列只读目录")
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .collect();
        assert!(
            entries.is_empty(),
            "只读目录内不得产生任何新增文件，实际={entries:?}"
        );
    }

    // ── C7-16：超时注入（预算内失败，不 hang） ───────────────────────────────

    #[test]
    fn update_aborts_stalled_download_within_budget() {
        let dir = TempDir::new("e2e-stall");
        let install_path = dir.join("pony");
        let platform = test_platform();
        let asset_name = fixture_asset_name();
        let script = fake_binary_script(&fixture_version(), &install_path);
        let manifest = manifest_json(
            &fixture_version(),
            platform,
            &asset_name,
            &sha256_hex(&script),
            script.len() as u64,
        );
        // 停滞 3000ms：若预算未生效，客户端会一直等到服务端关连接（≈3s），断言即红。
        let stall_head = "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 4096\r\nConnection: close\r\n\r\n".as_bytes().to_vec();
        let mock = MockServer::start(vec![
            (
                format!("/{asset_name}"),
                Route::Stall {
                    head: stall_head,
                    stall_ms: 3000,
                },
            ),
            ("/manifest".to_string(), Route::Json(manifest)),
        ]);
        let _env = update_env(&mock, &install_path, "/manifest", 1);

        // Act
        let started = Instant::now();
        let code = run_update_action(false, false, None, false);
        let elapsed = started.elapsed();

        // Assert
        assert_ne!(code, 0, "停滞下载必须在预算内失败（不得以 0 收尾）");
        assert!(
            elapsed < Duration::from_millis(2000),
            "必须按 1s 下载预算中止而不是等对端关连接（实测 {elapsed:?}）"
        );
        assert!(elapsed < Duration::from_secs(10), "整体不得 hang（实测 {elapsed:?}）");
        assert!(!install_path.exists(), "停滞下载不得写盘");
    }

    // ── C7-16b：控制面 body 读取失败必须进重试闭环，且错误文案带底层原因 ─────────
    //
    // 现场缺口（2026-11-08）：body 读到一半被打断时，reqwest 对 body 流错误统一包成
    // `error decoding response body`。旧实现先取响应头、再单独 `.text()`，这段失败既不在
    // 重试闭环内，`{error}` 又只回显外层摘要 ⇒ 用户只看到一句与网络无关的结论。
    #[test]
    fn update_retries_when_manifest_body_read_fails_and_surfaces_the_cause() {
        let dir = TempDir::new("e2e-body-read-fail");
        let install_path = dir.join("pony");
        // 声明 4096 字节、实发 12 字节后关连接 ⇒ 两次尝试都在 body 阶段失败。
        let mock = MockServer::start(vec![(
            "/manifest".to_string(),
            Route::Truncated {
                declared: 4096,
                actual: b"{\"schema\":{".to_vec(),
            },
        )]);
        let _env = update_env(&mock, &install_path, "/manifest", 30);

        let error = pony_agent_core::agent::updater::run_self_update(
            &pony_agent_core::agent::updater::UpdateOptions::default(),
        )
        .expect_err("body 截断必须失败");

        let message = error.user_message();
        let first_line = message.lines().next().unwrap_or_default();
        assert_eq!(
            error.code(),
            "network",
            "body 读失败属网络面（契约 C2 ⇒ 退出码 3）"
        );
        assert!(
            first_line.contains("读取清单失败"),
            "错误必须指明读取的是哪一份控制面文档，实际={first_line}"
        );
        assert_ne!(
            first_line, "网络请求失败：读取清单失败：error decoding response body",
            "错误必须连带展开 source 链（超时/对端提前关连接等原因），实际={first_line}"
        );
        let paths = mock.requests_snapshot();
        assert!(
            paths.len() >= 2,
            "body 读失败必须走重试（≥2 次请求），实际={paths:?}"
        );
        assert!(!install_path.exists(), "失败路径不得写盘");
    }

    // ── C7-17：体积上限（声明超限） ─────────────────────────────────────────

    #[test]
    fn update_rejects_oversized_artifact_without_writing() {
        let dir = TempDir::new("e2e-too-large");
        let install_path = dir.join("pony");
        let platform = test_platform();
        let asset_name = fixture_asset_name();
        let script = fake_binary_script(&fixture_version(), &install_path);
        // 清单声明 size = 128MiB + 1（无需真的造 128MB 流量）。
        let oversized = pony_agent_core::agent::updater::MAX_ARTIFACT_BYTES + 1;
        let manifest = manifest_json(
            &fixture_version(),
            platform,
            &asset_name,
            &sha256_hex(&script),
            oversized,
        );
        let mock = MockServer::start(vec![
            (format!("/{asset_name}"), Route::Bytes(script)),
            ("/manifest".to_string(), Route::Json(manifest)),
        ]);
        let _env = update_env(&mock, &install_path, "/manifest", 30);

        // Act（① CLI 面）：用 `--json` 跑整条命令，锁退出码与「绝不落盘」。
        let code = run_update_action(false, false, None, true);

        // Act（② 错误码真值面）：直接调 CLI 内部同一个入口 `run_self_update`，拿到 `UpdateError`
        // 本体 —— `run_update_action` 的 JSON 收据就是 `error.code()` 的序列化结果。
        //
        // 为什么不在进程内解析 stdout：libtest 用 thread-local 捕获「测试线程」的 stdout，
        // `println!` 被吞进用例缓冲、根本不落 fd 1（本轮实测：dup2 重定向 + 子线程 println 后
        // 捕获文件仍为空串），因此**在门禁命令下无法从 stdout 取 JSON**；改用与 CLI 完全同源的
        // `run_self_update` + `UpdateError::code()`（契约 C1 的真值方法），断言面等价且不依赖
        // `--nocapture`。
        let api_error = pony_agent_core::agent::updater::run_self_update(
            &pony_agent_core::agent::updater::UpdateOptions {
                check: false,
                force: false,
                pin: None,
                verbose: false,
            },
        )
        .expect_err("超限制品必须被拒绝（run_self_update 不得返回 Ok）");

        // Assert
        assert_ne!(code, 0, "超限制品必须失败（不得以 0 收尾）");
        assert!(
            matches!(
                api_error,
                pony_agent_core::agent::updater::UpdateError::TooLarge(_)
            ),
            "超限制品必须映射为 UpdateError::TooLarge，实际={api_error:?}"
        );
        // 错误码级断言（本用例的区分力来源）：`TooLarge ⇒ code() == "too_large"`（契约 C1，
        // 实测 JSON 收据的 error.code 逐字为 "too_large"）。
        // 该断言用于**杀死「删除 updater.rs 两处 MAX_ARTIFACT_BYTES 判断」这一变异**：
        // 收紧前只锁「非零退出 + 不落盘 + 无残留」时，L3-B 变异实测证明删除判断后本用例仍绿
        // （超限被后续 size/sha 校验路径兜住）⇒ 对「超限」分支零区分力；变异后错误会落到
        // size/sha 校验分支并给出别的 error.code（或直接 Ok），两条断言立即变红。
        assert_eq!(
            api_error.code(),
            "too_large",
            "超限制品必须给出 too_large 错误码（契约 C1：UpdateError::TooLarge ⇒ code()），\
             本断言用于杀死『删除 MAX_ARTIFACT_BYTES 判断』这一变异"
        );
        assert!(
            api_error.exit_code() > 0,
            "TooLarge 必须映射为非零退出码（契约 C2），实际={}",
            api_error.exit_code()
        );
        assert!(
            !install_path.exists(),
            "超限制品不得写盘（必须在写入前按声明 size 拒绝）"
        );
        assert!(
            dir.leftover_artifacts().is_empty(),
            "超限路径不得残留临时文件，实际残留={:?}",
            dir.leftover_artifacts()
        );
    }

    // ── C7-18：重定向（同 host 成功 / 白名单外 host 拒绝） ───────────────────

    #[test]
    fn update_follows_same_host_redirect_when_signed_in_escape_hatch() {
        // Arrange：两段式建路由——先占端口拿到 mock base，才能把地址写进 302 的 Location。
        let dir = TempDir::new("e2e-redirect-ok");
        let install_path = dir.join("pony");
        let platform = test_platform();
        let asset_name = fixture_asset_name();
        let script = fake_binary_script(&fixture_version(), &install_path);
        let manifest = manifest_json(
            &fixture_version(),
            platform,
            &asset_name,
            &sha256_hex(&script),
            script.len() as u64,
        );
        let (listener, base) = MockServer::bind();
        let mock = MockServer::serve(
            listener,
            base.clone(),
            vec![
                // 资产请求 ⇒ 302 到同 host 的 /asset-final ⇒ 200 真身。
                (
                    format!("/{asset_name}"),
                    Route::Redirect(format!("{base}/asset-final")),
                ),
                ("/asset-final".to_string(), Route::Bytes(script.clone())),
                ("/manifest".to_string(), Route::Json(manifest)),
            ],
        );
        let _env = update_env(&mock, &install_path, "/manifest", 30);

        // Act
        let code = run_update_action(false, false, None, false);

        // Assert
        assert_eq!(code, 0, "同 host 302 必须被手动跟随并安装成功");
        assert_eq!(
            std::fs::read(&install_path).expect("安装目标必须存在"),
            script,
            "重定向后拿到的资产必须被正确安装"
        );
        let paths = mock.requests_snapshot();
        assert!(
            paths.iter().any(|path| path.ends_with("/asset-final")),
            "必须真的跟随了 302 到 /asset-final，实际请求序列={paths:?}"
        );
        assert!(
            paths.iter().any(|path| path.ends_with(asset_name.as_str())),
            "必须先请求清单声明的资产路径，实际请求序列={paths:?}"
        );
    }

    #[test]
    fn update_rejects_redirect_to_host_outside_allow_list() {
        let dir = TempDir::new("e2e-redirect-offwhitelist");
        let install_path = dir.join("pony");
        let platform = test_platform();
        let asset_name = fixture_asset_name();
        let script = fake_binary_script(&fixture_version(), &install_path);
        let manifest = manifest_json(
            &fixture_version(),
            platform,
            &asset_name,
            &sha256_hex(&script),
            script.len() as u64,
        );
        // 302 指向白名单外的 host（127.0.0.2 与 mock 的 127.0.0.1 不同）。
        let mock = MockServer::start(vec![
            (
                format!("/{asset_name}"),
                Route::Redirect("http://127.0.0.2:1/steal".to_string()),
            ),
            ("/manifest".to_string(), Route::Json(manifest)),
        ]);
        let _env = update_env(&mock, &install_path, "/manifest", 30);

        let code = run_update_action(false, false, None, false);

        assert_eq!(code, 3, "白名单外重定向属网络失败 ⇒ 退出码 3（契约 C4/C2）");
        assert!(
            !install_path.exists(),
            "白名单外重定向不得写盘（必须逐跳校验 host 后才跟随）"
        );
        assert!(
            !mock
                .requests_snapshot()
                .iter()
                .any(|path| path.ends_with("/steal")),
            "不得真的去请求白名单外 host"
        );
    }

    // ── 同号不同内容：不得谎报「已是最新」，也不得自动覆盖本机定制件 ────────────

    /// 现场遗留项回归（2026-11-08）：本机装的是**同号但不同字节**的二进制（本地构建/补丁版），
    /// 官方清单声明的也是同号。旧实现直接回「当前已是最新」= 谎报，且本地补丁版永远无法被
    /// `pony update` 发现/纠正。现口径：如实报告内容不一致，**不下载、不覆盖**（覆盖需 --force）。
    #[test]
    fn update_same_version_with_different_bytes_reports_mismatch_without_overwriting() {
        // Arrange：本机二进制 = 与本进程同号的伪造脚本；官方声明同号但字节不同。
        let dir = TempDir::new("same-version-mismatch");
        let install_path = dir.join("pony");
        let local_bytes = fake_binary_script(env!("CARGO_PKG_VERSION"), &install_path);
        std::fs::write(&install_path, &local_bytes).expect("必须能写入本机二进制");
        let platform = test_platform();
        let asset_name = format!("pony-tui_{}_test", env!("CARGO_PKG_VERSION"));
        let official_bytes = b"OFFICIAL-RELEASE-BYTES-DIFFERENT-FROM-LOCAL".to_vec();
        let manifest = manifest_json(
            env!("CARGO_PKG_VERSION"),
            platform,
            &asset_name,
            &sha256_hex(&official_bytes),
            official_bytes.len() as u64,
        );
        let mock = MockServer::start(vec![
            (
                format!("/{asset_name}"),
                Route::Bytes(official_bytes.clone()),
            ),
            ("/manifest".to_string(), Route::Json(manifest)),
        ]);
        let _env = update_env(&mock, &install_path, "/manifest", 30);

        // Act
        let code = run_update_action(false, false, None, false);

        // Assert
        assert_eq!(code, 0, "同号不同内容属「如实报告」而非错误面（契约 C2）");
        assert_eq!(
            std::fs::read(&install_path).expect("目标必须仍可读"),
            local_bytes,
            "不得自动覆盖本机定制件（覆盖必须显式 --force）"
        );
        let paths = mock.requests_snapshot();
        assert!(
            paths.iter().any(|path| path.ends_with("/manifest")),
            "必须请求清单，实际请求序列={paths:?}"
        );
        assert!(
            !paths.iter().any(|path| path.ends_with(&asset_name)),
            "同号不同内容时不得发起下载，实际请求序列={paths:?}"
        );
        let leftovers = dir.leftover_artifacts();
        assert!(
            leftovers.is_empty(),
            "该路径不得残留临时文件/锁，实际残留={leftovers:?}"
        );
    }

    /// 渲染单点：同一个版本号，必须能区分「内容不一致」与「已是最新」，且 `--json` 收据带
    /// 机器可读字段 `content_mismatch`（下游据此判定，而不是靠中文文案）。
    #[test]
    fn same_version_receipt_distinguishes_content_mismatch_from_up_to_date() {
        use pony_agent_core::agent::updater::UpdateOutcome;

        let base = UpdateOutcome {
            previous_version: "0.1.158".to_string(),
            latest_version: "0.1.158".to_string(),
            updated: false,
            content_mismatch: true,
            install_path: PathBuf::from("/home/u/.local/bin/pony"),
            sha256: "a".repeat(64),
            release_notes: None,
        };

        let mismatch_text = format_update_outcome(&base, false);
        assert!(
            mismatch_text.contains("内容不一致"),
            "必须如实报告内容不一致，实际={mismatch_text}"
        );
        assert!(
            mismatch_text.contains("pony update --force"),
            "必须给出可执行的出路（--force），实际={mismatch_text}"
        );
        assert!(
            !mismatch_text.contains("已是最新"),
            "同号但内容不同绝不能报「已是最新」，实际={mismatch_text}"
        );

        let up_to_date = UpdateOutcome {
            content_mismatch: false,
            ..base.clone()
        };
        assert_eq!(
            format_update_outcome(&up_to_date, false),
            "当前已是最新版本（v0.1.158）",
            "内容一致时保持原有「已是最新」文案不变"
        );

        let receipt = format_update_outcome(&base, true);
        assert!(
            receipt.contains("\"content_mismatch\":true"),
            "`--json` 收据必须带 content_mismatch 字段，实际={receipt}"
        );
    }

    /// MinIO 镜像首选：镜像可用时直接从镜像读取 `pony-cli-latest.json` 与制品并安装，不触发 GitHub 兜底。
    #[test]
    fn minio_mirror_is_used_first_without_hitting_github() {
        let dir = TempDir::new("mirror-first");
        let target = dir.join("pony");
        std::fs::write(&target, b"OLD-BINARY").expect("写旧二进制");
        let version = fixture_version();
        let asset = fixture_asset_name();
        let payload = fake_binary_script(&version, &target);
        let sha = sha256_hex(&payload);
        let manifest = manifest_json(&version, test_platform(), &asset, &sha, payload.len() as u64);

        let mirror = MockServer::start(vec![
            ("/pony-agent/pony-cli-latest.json".to_string(), Route::Json(manifest)),
            (format!("/pony-agent/{asset}"), Route::Bytes(payload.clone())),
        ]);
        let github = MockServer::start(vec![]);

        let _env = EnvGuard::acquire(&[
            ("PONY_UPDATE_MIRROR_BASE", format!("{}/pony-agent", mirror.base)),
            ("PONY_UPDATE_API_BASE", github.base.clone()),
            ("PONY_UPDATE_ALLOW_INSECURE", "1".to_string()),
            ("PONY_UPDATE_INSTALL_PATH", target.to_string_lossy().to_string()),
        ]);

        let outcome = pony_agent_core::agent::updater::run_self_update(
            &pony_agent_core::agent::updater::UpdateOptions::default(),
        )
        .expect("MinIO 镜像可用时应直接完成更新");

        assert!(outcome.updated);
        assert_eq!(outcome.latest_version, version);
        assert_eq!(std::fs::read(&target).expect("读新二进制"), payload);
        assert!(
            github.requests_snapshot().is_empty(),
            "MinIO 命中后不得再去请求 GitHub 兜底，实际={:?}",
            github.requests_snapshot()
        );
        assert!(dir.leftover_artifacts().is_empty());
    }

    /// MinIO 镜像不可用时自动回退 GitHub Releases API 兜底并完成更新。
    #[test]
    fn minio_mirror_failure_falls_back_to_github_releases() {
        let dir = TempDir::new("mirror-fallback");
        let target = dir.join("pony");
        std::fs::write(&target, b"OLD-BINARY").expect("写旧二进制");
        let version = fixture_version();
        let asset = fixture_asset_name();
        let payload = fake_binary_script(&version, &target);
        let sha = sha256_hex(&payload);
        let manifest = manifest_json(&version, test_platform(), &asset, &sha, payload.len() as u64);

        // MinIO 返回 404（无匹配路由）以触发自动降级
        let mirror = MockServer::start(vec![]);

        let (gh_listener, gh_base) = MockServer::bind();
        let releases_payload = json!([
            {
                "draft": false,
                "prerelease": false,
                "published_at": "2026-12-29T12:00:00Z",
                "assets": [
                    {
                        "name": "pony-cli-latest.json",
                        "browser_download_url": format!("{gh_base}/download/pony-cli-latest.json")
                    },
                    {
                        "name": asset,
                        "browser_download_url": format!("{gh_base}/download/{asset}")
                    }
                ]
            }
        ])
        .to_string();
        let github = MockServer::serve(
            gh_listener,
            gh_base,
            vec![
                (
                    "/repos/lanhui100/pony-agent/releases?per_page=20".to_string(),
                    Route::Json(releases_payload),
                ),
                (
                    "/download/pony-cli-latest.json".to_string(),
                    Route::Json(manifest),
                ),
                (format!("/download/{asset}"), Route::Bytes(payload.clone())),
            ],
        );

        let _env = EnvGuard::acquire(&[
            ("PONY_UPDATE_MIRROR_BASE", format!("{}/pony-agent", mirror.base)),
            ("PONY_UPDATE_API_BASE", github.base.clone()),
            ("PONY_UPDATE_ALLOW_INSECURE", "1".to_string()),
            ("PONY_UPDATE_INSTALL_PATH", target.to_string_lossy().to_string()),
        ]);

        let outcome = pony_agent_core::agent::updater::run_self_update(
            &pony_agent_core::agent::updater::UpdateOptions::default(),
        )
        .expect("MinIO 失败时必须自动回退 GitHub 完成更新");

        assert!(outcome.updated);
        assert_eq!(outcome.latest_version, version);
        assert_eq!(std::fs::read(&target).expect("读新二进制"), payload);
        assert!(
            mirror
                .requests_snapshot()
                .iter()
                .any(|p| p == "/pony-agent/pony-cli-latest.json"),
            "应先尝试 MinIO 镜像，实际={:?}",
            mirror.requests_snapshot()
        );
        assert!(
            github
                .requests_snapshot()
                .iter()
                .any(|p| p == "/repos/lanhui100/pony-agent/releases?per_page=20"),
            "镜像失败后应回退 GitHub，实际={:?}",
            github.requests_snapshot()
        );
        assert!(dir.leftover_artifacts().is_empty());
    }

    /// `--pin` 在 MinIO 归档清单未命中且镜像 `pony-cli-latest.json` 版本不匹配时，
    /// 绝不误装 latest，而是回退 GitHub Releases 按清单 version 精确命中目标版本。
    #[test]
    fn minio_pin_mismatch_refuses_latest_and_falls_back_to_github() {
        let dir = TempDir::new("mirror-pin-fallback");
        let target = dir.join("pony");
        std::fs::write(&target, b"OLD-BINARY").expect("写旧二进制");

        let pinned_version = fixture_version();
        let mut parts = pinned_version.split('.');
        let major = parts.next().unwrap_or("0");
        let minor = parts.next().unwrap_or("0");
        let patch: u64 = parts.next().unwrap_or("0").parse().unwrap_or(0);
        let newer_version = format!("{major}.{minor}.{}", patch + 1);

        let pinned_asset = format!("pony-tui_{pinned_version}_test");
        let pinned_payload = fake_binary_script(&pinned_version, &target);
        let pinned_sha = sha256_hex(&pinned_payload);
        let pinned_manifest = manifest_json(
            &pinned_version,
            test_platform(),
            &pinned_asset,
            &pinned_sha,
            pinned_payload.len() as u64,
        );

        let newer_asset = format!("pony-tui_{newer_version}_test");
        let newer_payload = fake_binary_script(&newer_version, &target);
        let newer_sha = sha256_hex(&newer_payload);
        let newer_manifest = manifest_json(
            &newer_version,
            test_platform(),
            &newer_asset,
            &newer_sha,
            newer_payload.len() as u64,
        );

        // MinIO 仅有 newer_version 的 latest 清单，不含 pinned_version 的 manifests/ 归档
        let mirror = MockServer::start(vec![(
            "/pony-agent/pony-cli-latest.json".to_string(),
            Route::Json(newer_manifest),
        )]);

        let (gh_listener, gh_base) = MockServer::bind();
        let releases_payload = json!([
            {
                "draft": false,
                "prerelease": false,
                "published_at": "2026-12-29T12:00:00Z",
                "assets": [
                    {
                        "name": "pony-cli-latest.json",
                        "browser_download_url": format!("{gh_base}/download/pinned-manifest.json")
                    },
                    {
                        "name": pinned_asset,
                        "browser_download_url": format!("{gh_base}/download/{pinned_asset}")
                    }
                ]
            }
        ])
        .to_string();
        let github = MockServer::serve(
            gh_listener,
            gh_base,
            vec![
                (
                    "/repos/lanhui100/pony-agent/releases?per_page=20".to_string(),
                    Route::Json(releases_payload),
                ),
                (
                    "/download/pinned-manifest.json".to_string(),
                    Route::Json(pinned_manifest),
                ),
                (
                    format!("/download/{pinned_asset}"),
                    Route::Bytes(pinned_payload.clone()),
                ),
            ],
        );

        let _env = EnvGuard::acquire(&[
            ("PONY_UPDATE_MIRROR_BASE", format!("{}/pony-agent", mirror.base)),
            ("PONY_UPDATE_API_BASE", github.base.clone()),
            ("PONY_UPDATE_ALLOW_INSECURE", "1".to_string()),
            ("PONY_UPDATE_INSTALL_PATH", target.to_string_lossy().to_string()),
        ]);

        let outcome = pony_agent_core::agent::updater::run_self_update(
            &pony_agent_core::agent::updater::UpdateOptions {
                check: false,
                force: false,
                pin: Some(pinned_version.clone()),
                verbose: false,
            },
        )
        .expect("镜像 --pin 未命中时应自动回退 GitHub 精确安装目标版本");

        assert!(outcome.updated);
        assert_eq!(outcome.latest_version, pinned_version);
        assert_eq!(std::fs::read(&target).expect("读新二进制"), pinned_payload);
        assert!(dir.leftover_artifacts().is_empty());
    }

    /// MinIO 镜像含独立 `notes/pony-cli-<ver>.md` 时：成功安装与 `--check` 均透出清洗后的更新内容；
    /// 同时在人可读与 `--json` 收据中展示。
    #[test]
    fn minio_mirror_fetches_and_formats_release_notes() {
        let dir = TempDir::new("mirror-notes");
        let target = dir.join("pony");
        std::fs::write(&target, b"OLD-BINARY").expect("写旧二进制");
        let version = fixture_version();
        let asset = fixture_asset_name();
        let payload = fake_binary_script(&version, &target);
        let sha = sha256_hex(&payload);
        let manifest = manifest_json(&version, test_platform(), &asset, &sha, payload.len() as u64);
        let notes_md = "\x1b[32m## ✨ Features/新功能\x1b[0m\n- feat(update): 支持展示更新内容 \\#410 ([deadbeef])\n";

        let mirror = MockServer::start(vec![
            ("/pony-agent/pony-cli-latest.json".to_string(), Route::Json(manifest)),
            (
                format!("/pony-agent/notes/pony-cli-{version}.md"),
                Route::Json(notes_md.to_string()),
            ),
            (format!("/pony-agent/{asset}"), Route::Bytes(payload)),
        ]);

        let _env = EnvGuard::acquire(&[
            ("PONY_UPDATE_MIRROR_BASE", format!("{}/pony-agent", mirror.base)),
            ("PONY_UPDATE_ALLOW_INSECURE", "1".to_string()),
            ("PONY_UPDATE_INSTALL_PATH", target.to_string_lossy().to_string()),
        ]);

        let checked = pony_agent_core::agent::updater::run_self_update(
            &pony_agent_core::agent::updater::UpdateOptions {
                check: true,
                force: false,
                pin: None,
                verbose: false,
            },
        )
        .expect("--check 应成功并附带更新内容");
        assert!(!checked.updated);
        let notes = checked
            .release_notes
            .as_deref()
            .expect("MinIO 存在独立 notes 文件时应读取到 release_notes");
        assert!(!notes.contains('\x1b'), "ANSI 转义必须已被剥离：{notes:?}");
        assert!(notes.contains("支持展示更新内容"));

        let human = format_update_outcome(&checked, false);
        assert!(human.contains("更新内容"), "人可读输出应展示更新内容：{human}");
        assert!(human.contains("支持展示更新内容 #410"), "{human}");

        let json_receipt = format_update_outcome(&checked, true);
        assert!(
            json_receipt.contains("\"release_notes\""),
            "JSON 收据应透出 release_notes：{json_receipt}"
        );
    }

    /// GitHub 兜底路径复用 Release 的 `body` 作为更新内容，且 MinIO notes 缺失不阻断更新。
    #[test]
    fn github_fallback_reuses_release_body_as_notes() {
        let dir = TempDir::new("github-notes");
        let target = dir.join("pony");
        std::fs::write(&target, b"OLD-BINARY").expect("写旧二进制");
        let version = fixture_version();
        let asset = fixture_asset_name();
        let payload = fake_binary_script(&version, &target);
        let sha = sha256_hex(&payload);
        let manifest = manifest_json(&version, test_platform(), &asset, &sha, payload.len() as u64);

        let mirror = MockServer::start(vec![]);
        let (gh_listener, gh_base) = MockServer::bind();
        let releases_payload = json!([
            {
                "draft": false,
                "prerelease": false,
                "published_at": "2026-12-31T12:00:00Z",
                "body": "## 🐛 Bug Fixes/修复\n- fix(updater): 修复日志噪声 (#411)",
                "assets": [
                    {
                        "name": "pony-cli-latest.json",
                        "browser_download_url": format!("{gh_base}/download/pony-cli-latest.json")
                    },
                    {
                        "name": asset,
                        "browser_download_url": format!("{gh_base}/download/{asset}")
                    }
                ]
            }
        ])
        .to_string();
        let github = MockServer::serve(
            gh_listener,
            gh_base,
            vec![
                (
                    "/repos/lanhui100/pony-agent/releases?per_page=20".to_string(),
                    Route::Json(releases_payload),
                ),
                (
                    "/download/pony-cli-latest.json".to_string(),
                    Route::Json(manifest),
                ),
                (format!("/download/{asset}"), Route::Bytes(payload)),
            ],
        );

        let _env = EnvGuard::acquire(&[
            ("PONY_UPDATE_MIRROR_BASE", format!("{}/pony-agent", mirror.base)),
            ("PONY_UPDATE_API_BASE", github.base.clone()),
            ("PONY_UPDATE_ALLOW_INSECURE", "1".to_string()),
            ("PONY_UPDATE_INSTALL_PATH", target.to_string_lossy().to_string()),
        ]);

        let outcome = pony_agent_core::agent::updater::run_self_update(
            &pony_agent_core::agent::updater::UpdateOptions::default(),
        )
        .expect("GitHub 兜底更新应成功");
        assert!(outcome.updated);
        assert!(
            outcome
                .release_notes
                .as_deref()
                .is_some_and(|n| n.contains("修复日志噪声")),
            "应复用 GitHub release body：{:?}",
            outcome.release_notes
        );
    }

    /// 下载瞬时故障（HTTP 503）自动重试 1 次：第 2 次成功则正常校验、原子安装并无临时文件残留。
    #[test]
    fn download_retries_once_on_transient_503_and_installs() {
        let dir = TempDir::new("e2e-download-retry-503");
        let target = dir.join("pony");
        std::fs::write(&target, b"OLD-BINARY").expect("写旧二进制");

        let version = fixture_version();
        let asset = fixture_asset_name();
        let payload = fake_binary_script(&version, &target);
        let size = u64::try_from(payload.len()).expect("payload 长度应可转为 u64");
        let manifest = manifest_json(&version, test_platform(), &asset, &sha256_hex(&payload), size);

        let mock = MockServer::start(vec![
            (
                format!("/{asset}"),
                Route::FailOnceThenBytes {
                    status: 503,
                    body: payload.clone(),
                    remaining_failures: AtomicUsize::new(1),
                },
            ),
            ("/manifest".to_string(), Route::Json(manifest)),
        ]);
        let _env = update_env(&mock, &target, "/manifest", 30);

        let outcome = pony_agent_core::agent::updater::run_self_update(
            &pony_agent_core::agent::updater::UpdateOptions::default(),
        )
        .expect("下载遇到瞬时 503 应自动重试 1 次并安装成功");

        assert!(outcome.updated);
        assert_eq!(outcome.latest_version, version);
        assert_eq!(std::fs::read(&target).expect("读新二进制"), payload);

        let paths = mock.requests_snapshot();
        let asset_hits = paths.iter().filter(|p| p.ends_with(asset.as_str())).count();
        assert_eq!(
            asset_hits, 2,
            "瞬时 503 应恰好重试 1 次（共 2 次下载请求），实际请求序列={paths:?}"
        );
        assert!(
            dir.leftover_artifacts().is_empty(),
            "重试成功后不得残留临时文件，实际残留={:?}",
            dir.leftover_artifacts()
        );
    }

    /// 逃生舱单源模式下遇到 HTTP 404 不得重试，也不得回退请求 GitHub Releases。
    #[test]
    fn download_does_not_retry_on_404_in_escape_hatch() {
        let dir = TempDir::new("e2e-download-no-retry-404");
        let target = dir.join("pony");
        std::fs::write(&target, b"OLD-BINARY").expect("写旧二进制");

        let version = fixture_version();
        let asset = fixture_asset_name();
        let payload = fake_binary_script(&version, &target);
        let size = u64::try_from(payload.len()).expect("payload 长度应可转为 u64");
        let manifest = manifest_json(&version, test_platform(), &asset, &sha256_hex(&payload), size);

        let mock = MockServer::start(vec![
            (format!("/{asset}"), Route::Status(404)),
            ("/manifest".to_string(), Route::Json(manifest)),
        ]);
        let github = MockServer::start(vec![]);
        let _env = EnvGuard::acquire(&[
            ("PONY_UPDATE_MANIFEST_URL", mock.path_of("/manifest")),
            ("PONY_UPDATE_API_BASE", github.base.clone()),
            ("PONY_UPDATE_ALLOW_INSECURE", "1".to_string()),
            ("PONY_UPDATE_INSTALL_PATH", target.to_string_lossy().to_string()),
            ("PONY_UPDATE_DOWNLOAD_BUDGET_SECS", "30".to_string()),
        ]);

        let error = pony_agent_core::agent::updater::run_self_update(
            &pony_agent_core::agent::updater::UpdateOptions::default(),
        )
        .expect_err("逃生舱 404 必须失败返回 Err");

        assert!(
            matches!(error, pony_agent_core::agent::updater::UpdateError::HttpStatus(404)),
            "404 必须返回 UpdateError::HttpStatus(404)，实际={error:?}"
        );
        assert_eq!(error.exit_code(), 3, "HTTP 404 必须映射为退出码 3");

        let paths = mock.requests_snapshot();
        let asset_hits = paths.iter().filter(|p| p.ends_with(asset.as_str())).count();
        assert_eq!(
            asset_hits, 1,
            "HTTP 404 不得重试（仅允许 1 次请求），实际请求序列={paths:?}"
        );
        assert!(
            github.requests_snapshot().is_empty(),
            "逃生舱单源模式下不得回退请求 GitHub，实际={:?}",
            github.requests_snapshot()
        );
        assert_eq!(
            std::fs::read(&target).expect("读旧二进制"),
            b"OLD-BINARY".to_vec(),
            "失败后旧二进制必须保持原样"
        );
        assert!(
            dir.leftover_artifacts().is_empty(),
            "失败后不得残留临时文件，实际残留={:?}",
            dir.leftover_artifacts()
        );
    }

    /// MinIO 发现清单成功但下载持续 503 时，自动回退 GitHub Releases 下载并完成强校验安装。
    #[test]
    fn minio_download_failure_falls_back_to_github_releases() {
        let dir = TempDir::new("e2e-minio-dl-fallback-gh");
        let target = dir.join("pony");
        std::fs::write(&target, b"OLD-BINARY").expect("写旧二进制");

        let version = fixture_version();
        let asset = fixture_asset_name();
        let payload = fake_binary_script(&version, &target);
        let size = u64::try_from(payload.len()).expect("payload 长度应可转为 u64");
        let manifest = manifest_json(&version, test_platform(), &asset, &sha256_hex(&payload), size);

        // MinIO：清单 200，制品持续 503
        let mirror = MockServer::start(vec![
            (
                "/pony-agent/pony-cli-latest.json".to_string(),
                Route::Json(manifest.clone()),
            ),
            (format!("/pony-agent/{asset}"), Route::Status(503)),
        ]);

        // GitHub Releases 兜底：返回匹配 version 的 release 资产 URL
        let (gh_listener, gh_base) = MockServer::bind();
        let releases_payload = json!([
            {
                "tag_name": format!("v{version}"),
                "draft": false,
                "prerelease": false,
                "published_at": "2026-12-29T12:00:00Z",
                "assets": [
                    {
                        "name": "pony-cli-latest.json",
                        "browser_download_url": format!("{gh_base}/download/pony-cli-latest.json")
                    },
                    {
                        "name": asset,
                        "browser_download_url": format!("{gh_base}/download/{asset}")
                    }
                ]
            }
        ])
        .to_string();
        let github = MockServer::serve(
            gh_listener,
            gh_base,
            vec![
                (
                    "/repos/lanhui100/pony-agent/releases?per_page=20".to_string(),
                    Route::Json(releases_payload),
                ),
                (
                    "/download/pony-cli-latest.json".to_string(),
                    Route::Json(manifest),
                ),
                (format!("/download/{asset}"), Route::Bytes(payload.clone())),
            ],
        );

        let _env = EnvGuard::acquire(&[
            ("PONY_UPDATE_MIRROR_BASE", format!("{}/pony-agent", mirror.base)),
            ("PONY_UPDATE_API_BASE", github.base.clone()),
            ("PONY_UPDATE_ALLOW_INSECURE", "1".to_string()),
            ("PONY_UPDATE_INSTALL_PATH", target.to_string_lossy().to_string()),
            ("PONY_UPDATE_DOWNLOAD_BUDGET_SECS", "30".to_string()),
        ]);

        let outcome = pony_agent_core::agent::updater::run_self_update(
            &pony_agent_core::agent::updater::UpdateOptions::default(),
        )
        .expect("MinIO 下载持续 503 时必须自动回退 GitHub Releases 完成更新");

        assert!(outcome.updated);
        assert_eq!(outcome.latest_version, version);
        assert_eq!(std::fs::read(&target).expect("读新二进制"), payload);

        let mirror_paths = mirror.requests_snapshot();
        assert!(
            mirror_paths
                .iter()
                .any(|p| p == "/pony-agent/pony-cli-latest.json"),
            "应先从 MinIO 发现清单，实际={mirror_paths:?}"
        );
        assert!(
            mirror_paths.iter().any(|p| p.ends_with(asset.as_str())),
            "应先尝试从 MinIO 下载制品，实际={mirror_paths:?}"
        );

        let gh_paths = github.requests_snapshot();
        assert!(
            gh_paths
                .iter()
                .any(|p| p == "/repos/lanhui100/pony-agent/releases?per_page=20"),
            "MinIO 下载失败后必须查询 GitHub Releases，实际={gh_paths:?}"
        );
        assert!(
            gh_paths.iter().any(|p| p.ends_with(asset.as_str())),
            "必须从 GitHub Releases 下载制品，实际={gh_paths:?}"
        );
        assert!(
            dir.leftover_artifacts().is_empty(),
            "回退安装成功后不得残留临时文件，实际残留={:?}",
            dir.leftover_artifacts()
        );
    }

    /// MinIO 镜像下载失败且 GitHub 兜底也不可用（404）时，整轮失败（退出码 3），旧二进制原样且无残留。
    #[test]
    fn minio_and_github_download_both_fail_preserves_existing_binary() {
        let dir = TempDir::new("e2e-minio-and-gh-fail");
        let target = dir.join("pony");
        std::fs::write(&target, b"OLD-BINARY").expect("写旧二进制");

        let version = fixture_version();
        let asset = fixture_asset_name();
        let payload = fake_binary_script(&version, &target);
        let size = u64::try_from(payload.len()).expect("payload 长度应可转为 u64");
        let manifest = manifest_json(&version, test_platform(), &asset, &sha256_hex(&payload), size);

        // MinIO：清单 200，制品持续 503
        let mirror = MockServer::start(vec![
            (
                "/pony-agent/pony-cli-latest.json".to_string(),
                Route::Json(manifest),
            ),
            (format!("/pony-agent/{asset}"), Route::Status(503)),
        ]);
        // GitHub：未注册任何路由，一律 404
        let github = MockServer::start(vec![]);

        let _env = EnvGuard::acquire(&[
            ("PONY_UPDATE_MIRROR_BASE", format!("{}/pony-agent", mirror.base)),
            ("PONY_UPDATE_API_BASE", github.base.clone()),
            ("PONY_UPDATE_ALLOW_INSECURE", "1".to_string()),
            ("PONY_UPDATE_INSTALL_PATH", target.to_string_lossy().to_string()),
            ("PONY_UPDATE_DOWNLOAD_BUDGET_SECS", "30".to_string()),
        ]);

        let error = pony_agent_core::agent::updater::run_self_update(
            &pony_agent_core::agent::updater::UpdateOptions::default(),
        )
        .expect_err("MinIO 与 GitHub 均失败时必须返回 Err");

        assert_eq!(error.exit_code(), 3, "双源均失败必须映射为退出码 3");
        assert!(
            !github.requests_snapshot().is_empty(),
            "MinIO 下载失败后必须尝试回退 GitHub，实际未发起任何 GitHub 请求"
        );
        assert_eq!(
            std::fs::read(&target).expect("读旧二进制"),
            b"OLD-BINARY".to_vec(),
            "双源均失败时旧二进制必须保持原样"
        );
        assert!(
            dir.leftover_artifacts().is_empty(),
            "双源均失败时不得残留临时文件，实际残留={:?}",
            dir.leftover_artifacts()
        );
    }
