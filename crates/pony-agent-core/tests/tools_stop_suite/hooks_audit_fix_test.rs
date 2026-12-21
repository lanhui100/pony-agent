//! tools/hooks 审核缺陷修复（`fix/tools-hooks-audit`）—— 独立 Test Agent 黑盒验收。
//!
//! 契约真值源：`.dev-team/contract-matrix-tools-hooks-fix.md` §W1-A C1–C5。
//!
//! 为什么走「真实命令钩子 + `PONY_HOOKS_FILE`」而不是 `set_hook_executor_for_test`：
//! - 集成测试（`tests/**`）链接的是**非 `cfg(test)`** 的 `pony-agent-core` lib；
//!   `set_hook_executor_for_test` 是 `#[cfg(test)]`，`dispatch_hook_trace_records` 与
//!   `HookDispatchOutcome` 是 `pub(crate)`，三者在本测试写域内均不可达。
//! - 因此 C1–C4 一律经 public 入口驱动：把本用例临时生成的 hooks 配置写进
//!   `PONY_HOOKS_FILE`（先用生产解析器 `build_hooks_from_json_str` 自检夹具合法），
//!   由 `AgentRuntimeBuilder::build()` → `build_default_hooks()` 装配真实的
//!   `CommandHookExecutor`，再用 `AgentRuntime::start_turn_stream` 跑真实回合。
//!   断言 `turn:failed` / trace `blocked=true` / provider 请求数 / trace summary，即
//!   `HookDispatchOutcome.fail_turn_error` 契约在公开可观察面上的投影。
//! - 红相纪律：失败必须是断言不成立（契约缺失），不得是编译错误；禁止 `#[ignore]` / `todo!()`。

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use pony_agent_core::agent::config::{
    ProviderModelCapabilities, ProviderSelectionResolver, ResolvedProviderSelection,
    ThinkingParamPattern,
};
use pony_agent_core::agent::hook_commands::build_hooks_from_json_str;
use pony_agent_core::agent::hooks::HookTraceRecord;
use pony_agent_core::agent::provider::{ProviderAuthType, ProviderProtocol};
use pony_agent_core::agent::runtime::{
    AgentRuntime, AgentRuntimeBuilder, TurnInput, TurnStreamEvent,
};
use pony_agent_core::agent::turn_flow::TurnEventSink;

// ─────────────────────────────────────────────────────────────────────────────
// 夹具：隔离临时目录（Drop 清理）
// ─────────────────────────────────────────────────────────────────────────────

struct TempDir {
    root: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let sequence = COUNTER.fetch_add(1, Ordering::SeqCst);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|value| value.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "pony-agent-hooks-audit-{tag}-{}-{nanos}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("创建 hooks 验收临时目录失败");
        // canonicalize 用于消解 macOS `/var` → `/private/var` 这类软链（否则 workspace 根
        // 与工具侧解析结果不一致）。但 Windows 上它会产出 `\\?\C:\...` verbatim 形态：
        // cmd.exe 既打不开这种路径的 `.cmd` 脚本，`type nul > "\\?\…"` / `if exist "\\?\…"`
        // 也会静默失效（钩子照常 exit 0，marker 却不落盘）。故统一去掉前缀，夹具全程用
        // 普通绝对路径——与 B230 / B1795482668208 同源处置。
        let root = strip_verbatim_prefix(dir.canonicalize().unwrap_or(dir));
        Self { root }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 夹具：hooks 配置 / 命令钩子脚本（argv 形态，免 shell 引号转义）
// ─────────────────────────────────────────────────────────────────────────────

fn hooks_config_json(hook_name: &str, argv: &[String], hook_point: &str, on_failure: &str) -> Value {
    let mut hooks = serde_json::Map::new();
    hooks.insert(
        hook_name.to_string(),
        json!({
            "argv": argv,
            "hookPoints": [hook_point],
            "onFailure": on_failure,
        }),
    );
    json!({ "hooks": Value::Object(hooks) })
}

/// 写一个跨平台命令钩子脚本，返回可直接填进配置 `argv` 的启动参数。
fn write_hook_script(
    dir: &TempDir,
    name: &str,
    unix_body: &str,
    windows_body: &str,
) -> Vec<String> {
    if cfg!(windows) {
        let path = dir.path(&format!("{name}.cmd"));
        fs::write(&path, windows_body).expect("写 windows hook 脚本失败");
        vec![
            "cmd".to_string(),
            "/C".to_string(),
            path.to_string_lossy().into_owned(),
        ]
    } else {
        let path = dir.path(&format!("{name}.sh"));
        fs::write(&path, unix_body).expect("写 unix hook 脚本失败");
        vec!["sh".to_string(), path.to_string_lossy().into_owned()]
    }
}

/// 把固定 JSON 应答落盘，脚本只负责把它原样打到 stdout（绕开 shell 引号/转义坑）。
fn write_hook_response(dir: &TempDir, name: &str, body: &str) -> PathBuf {
    let path = dir.path(name);
    fs::write(&path, body).expect("写 hook 应答 JSON 失败");
    path
}

fn output_file_command(path: &Path) -> String {
    if cfg!(windows) {
        format!("type \"{}\"\r\n", shell_path_text(path))
    } else {
        format!("cat '{}'\n", shell_path_text(path))
    }
}

/// 去掉 Windows 的 `\\?\` / `\\?\UNC\` verbatim 前缀；Unix 下为恒等变换。
///
/// 为什么必须去：Windows 的 `std::fs::canonicalize` 产出 `\\?\C:\...`，而 cmd.exe 打不开
/// 该形态的 `.cmd` 脚本，`type nul > "\\?\…"`、`if exist "\\?\…"` 也会静默无效。夹具的钩子
/// 全是 cmd 脚本，路径一旦带前缀，钩子既跑不起来、状态文件也写不出。与仓库既有 B230 /
/// B1795482668208 的 `shell_path` 同源处置。
fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    let raw = path.to_string_lossy().into_owned();
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path
    }
}

/// 把路径渲染成可安全嵌入 sh / cmd 脚本的文本（见 [`strip_verbatim_prefix`]）。
fn shell_path_text(path: &Path) -> String {
    strip_verbatim_prefix(path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

/// 状态化钩子：首次调用放行（创建 marker），之后一律拒绝。
fn allow_once_then_deny_script(
    marker: &Path,
    allow_file: &Path,
    deny_file: &Path,
) -> (String, String) {
    let unix_body = format!(
        "if [ -f '{marker}' ]; then cat '{deny}'; else : > '{marker}'; cat '{allow}'; fi\n",
        marker = shell_path_text(marker),
        allow = shell_path_text(allow_file),
        deny = shell_path_text(deny_file),
    );
    let windows_body = format!(
        "@echo off\r\nif exist \"{marker}\" (\r\n  type \"{deny}\"\r\n) else (\r\n  type nul > \"{marker}\"\r\n  type \"{allow}\"\r\n)\r\n",
        marker = shell_path_text(marker),
        allow = shell_path_text(allow_file),
        deny = shell_path_text(deny_file),
    );
    (unix_body, windows_body)
}

// ─────────────────────────────────────────────────────────────────────────────
// 夹具：静态 provider 解析 + mock HTTP provider + 事件记录 sink
// ─────────────────────────────────────────────────────────────────────────────

struct StaticProviderResolver {
    selection: ResolvedProviderSelection,
}

impl ProviderSelectionResolver for StaticProviderResolver {
    fn resolve_provider_selection(
        &self,
        _provider_id: Option<&str>,
        _model_id: Option<&str>,
    ) -> ResolvedProviderSelection {
        self.selection.clone()
    }
}

fn provider_selection(base_url: String) -> ResolvedProviderSelection {
    ResolvedProviderSelection {
        requested_name: "hooks-audit-test".to_string(),
        provider_name: "hooks-audit-test".to_string(),
        protocol: ProviderProtocol::OpenAiCompletions,
        base_url,
        auth_type: ProviderAuthType::Auto,
        api_key_env_var: "HOOKS_AUDIT_TEST_API_KEY".to_string(),
        api_key: Some("hooks-audit-test-key".to_string()),
        model: "hooks-audit-test-model".to_string(),
        temperature: 0.0,
        max_output_tokens: 256,
        reasoning_effort: None,
        reasoning_budget_tokens: None,
        capabilities: ProviderModelCapabilities {
            context_window_tokens: Some(8_192),
            supports_tools: true,
            supports_streaming: false,
            supports_image_input: false,
            supports_reasoning: false,
            ..Default::default()
        },
        thinking_param_pattern: ThinkingParamPattern::EffortStandard,
    }
}

#[derive(Default)]
struct RecordingSink {
    captured: Mutex<Vec<(String, TurnStreamEvent)>>,
}

impl RecordingSink {
    fn new() -> Self {
        Self::default()
    }

    fn events_named(&self, name: &str) -> Vec<TurnStreamEvent> {
        self.captured
            .lock()
            .expect("recording sink lock poisoned")
            .iter()
            .filter(|(captured_name, _)| captured_name == name)
            .map(|(_, payload)| payload.clone())
            .collect()
    }

    fn names(&self) -> Vec<String> {
        self.captured
            .lock()
            .expect("recording sink lock poisoned")
            .iter()
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// 跨所有事件汇总指定 hook 的 trace 记录（失败事件 / trace 事件都可能承载它）。
    fn hook_records_for(&self, hook_name: &str) -> Vec<HookTraceRecord> {
        self.captured
            .lock()
            .expect("recording sink lock poisoned")
            .iter()
            .flat_map(|(_, payload)| payload.hook_trace_records.clone().unwrap_or_default())
            .filter(|record| record.hook_name == hook_name)
            .collect()
    }
}

impl TurnEventSink for RecordingSink {
    fn emit(&self, name: &str, payload: TurnStreamEvent) {
        self.captured
            .lock()
            .expect("recording sink lock poisoned")
            .push((name.to_string(), payload));
    }
}

enum MockReply {
    ToolCall {
        call_id: &'static str,
        name: &'static str,
        arguments: Value,
    },
    Text(String),
}

struct MockProviderServer {
    base_url: String,
    addr: String,
    requests: Arc<Mutex<Vec<String>>>,
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockProviderServer {
    fn start(replies: Vec<MockReply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("mock provider 必须能绑定回环端口");
        let port = listener.local_addr().expect("mock provider 地址").port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let replies = Arc::new(Mutex::new(VecDeque::from(replies)));
        let shutdown = Arc::new(AtomicBool::new(false));
        let requests_for_thread = Arc::clone(&requests);
        let replies_for_thread = Arc::clone(&replies);
        let shutdown_for_thread = Arc::clone(&shutdown);

        let handle = std::thread::spawn(move || {
            while !shutdown_for_thread.load(Ordering::SeqCst) {
                let Ok((mut stream, _addr)) = listener.accept() else {
                    return;
                };
                let body = read_http_request_body(&mut stream);
                requests_for_thread
                    .lock()
                    .expect("mock provider request lock poisoned")
                    .push(body);
                let reply = replies_for_thread
                    .lock()
                    .expect("mock provider reply queue poisoned")
                    .pop_front();
                let payload = match reply {
                    Some(MockReply::ToolCall {
                        call_id,
                        name,
                        arguments,
                    }) => tool_call_completion_body(call_id, name, &arguments),
                    Some(MockReply::Text(text)) => text_completion_body(&text),
                    // 队列耗尽：返回可辨识文本，让多余请求在断言里显形。
                    None => text_completion_body("mock-provider-queue-exhausted"),
                };
                write_http_json(&mut stream, &payload);
            }
        });

        Self {
            base_url: format!("http://127.0.0.1:{port}/v1"),
            addr: format!("127.0.0.1:{port}"),
            requests,
            shutdown,
            handle: Some(handle),
        }
    }

    fn request_bodies(&self) -> Vec<String> {
        self.requests
            .lock()
            .expect("mock provider request lock poisoned")
            .clone()
    }
}

impl Drop for MockProviderServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        // 用一次空连接唤醒 accept，令 mock 线程及时退出。
        let _ = TcpStream::connect(self.addr.clone());
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// 失败断言里只展示请求体前缀，避免把整段系统提示/工具 schema 灌进日志。
fn body_preview(body: &str) -> String {
    let prefix: String = body.chars().take(80).collect();
    format!("{prefix}...(len={})", body.len())
}

fn request_bodies_preview(bodies: &[String]) -> Vec<String> {
    bodies.iter().map(|body| body_preview(body)).collect()
}

fn read_http_request_body(stream: &mut TcpStream) -> String {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 4096];
    let mut header_end: Option<usize> = None;
    let mut content_length = 0usize;
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
            Err(_) => break,
        }
        if header_end.is_none() {
            if let Some(index) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                header_end = Some(index + 4);
                let headers = String::from_utf8_lossy(&buffer[..index + 4]).to_lowercase();
                for line in headers.lines() {
                    if let Some(value) = line.strip_prefix("content-length:") {
                        content_length = value.trim().parse::<usize>().unwrap_or(0);
                    }
                }
            }
        }
        if let Some(header_end) = header_end {
            if buffer.len().saturating_sub(header_end) >= content_length {
                break;
            }
        }
    }
    let body_start = header_end.unwrap_or(buffer.len());
    String::from_utf8_lossy(&buffer[body_start..]).to_string()
}

fn write_http_json(stream: &mut TcpStream, body: &str) {
    let payload = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.as_bytes().len(),
        body
    );
    let _ = stream.write_all(payload.as_bytes());
    let _ = stream.flush();
}

fn tool_call_completion_body(call_id: &str, tool_name: &str, arguments: &Value) -> String {
    json!({
        "choices": [{
            "message": {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": call_id,
                    "type": "function",
                    "function": {
                        "name": tool_name,
                        "arguments": arguments.to_string(),
                    }
                }]
            }
        }],
        "usage": { "prompt_tokens": 5, "completion_tokens": 5, "total_tokens": 10 }
    })
    .to_string()
}

fn text_completion_body(text: &str) -> String {
    json!({
        "choices": [{
            "message": { "role": "assistant", "content": text }
        }],
        "usage": { "prompt_tokens": 7, "completion_tokens": 7, "total_tokens": 14 }
    })
    .to_string()
}

// ─────────────────────────────────────────────────────────────────────────────
// 夹具：runtime 装配（经 PONY_HOOKS_FILE 注入真实命令钩子）
// ─────────────────────────────────────────────────────────────────────────────

/// 用给定 hooks 配置构建 runtime：仅在构建窗口内设置 `PONY_HOOKS_FILE`，
/// 构建完成立即恢复原值（`build_default_hooks()` 在 runtime 构造时一次性读取）。
fn build_runtime_with_hook_config(
    dir: &TempDir,
    base_url: String,
    workspace: &Path,
    config: &Value,
) -> AgentRuntime {
    let config_text = serde_json::to_string(config).expect("序列化 hooks 配置失败");
    // 夹具自检：配置必须能被生产解析器注册成功，避免红相原因漂移成「夹具写错」。
    let (_registry, executor) =
        build_hooks_from_json_str(&config_text).expect("hooks 夹具配置必须可被生产解析器解析");
    assert!(
        !executor.is_empty(),
        "hooks 夹具配置必须至少注册一个命令执行器（否则钩子永不触发）"
    );

    let config_path = dir.path("hooks.json");
    fs::write(&config_path, &config_text).expect("写 hooks 配置文件失败");

    let previous = std::env::var_os("PONY_HOOKS_FILE");
    std::env::set_var("PONY_HOOKS_FILE", &config_path);
    let runtime = AgentRuntimeBuilder::desktop()
        .session_store(pony_test_support::memory_only_session_store())
        .provider_resolver(Box::new(StaticProviderResolver {
            selection: provider_selection(base_url),
        }))
        .workspace_root(workspace)
        .build();
    match previous {
        Some(value) => std::env::set_var("PONY_HOOKS_FILE", value),
        None => std::env::remove_var("PONY_HOOKS_FILE"),
    }
    runtime
}

fn turn_input(session_id: &str, message: &str) -> TurnInput {
    TurnInput {
        message: message.to_string(),
        display_message: None,
        provider_id: None,
        model_id: None,
        reasoning_effort: None,
        workspace_mode: None,
        tool_authorization_mode: None,
        session_id: Some(session_id.to_string()),
        node_id: None,
        history: Vec::new(),
        images: Vec::new(),
        workspace_id: None,
        harness_mode: None,
    }
}

fn run_turn(runtime: &mut AgentRuntime, sink: &RecordingSink, session_id: &str, message: &str) {
    runtime.start_turn_stream(
        sink,
        format!("turn-{session_id}"),
        turn_input(session_id, message),
    );
}

/// 同进程用例共享进程级 env（`PONY_HOOKS_FILE`），统一用套件既有串行闸门。
fn serial_guard() -> std::sync::MutexGuard<'static, ()> {
    crate::env_lock::lock()
}

// ─────────────────────────────────────────────────────────────────────────────
// C1：回合级 hook 点位收到 Deny ⇒ fail_turn_error 必须为 Some（黑盒投影：turn:failed + blocked trace）
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn c1_deny_at_turn_level_hook_points_yields_fail_turn_error() {
    let _env = serial_guard();

    struct PointCase {
        label: &'static str,
        hook_point: &'static str,
        needs_tool_call: bool,
    }

    let cases = [
        PointCase {
            label: "model_call_start",
            hook_point: "model_call_start",
            needs_tool_call: false,
        },
        PointCase {
            label: "tool_call_start",
            hook_point: "tool_call_start",
            needs_tool_call: true,
        },
        PointCase {
            label: "tool_call_end",
            hook_point: "tool_call_end",
            needs_tool_call: true,
        },
        PointCase {
            label: "checkpoint_persist_end",
            hook_point: "checkpoint_persist_end",
            needs_tool_call: false,
        },
        PointCase {
            label: "turn_finalize_end",
            hook_point: "turn_finalize_end",
            needs_tool_call: false,
        },
    ];

    let mut failures: Vec<String> = Vec::new();
    for case in cases {
        let dir = TempDir::new(&format!("c1-{}", case.label));
        let workspace = dir.path("workspace");
        fs::create_dir_all(&workspace).expect("创建 C1 工作区失败");

        let hook_name = format!("audit.c1.{}", case.label);
        let deny_file = write_hook_response(
            &dir,
            "deny.json",
            "{\"decision\":\"deny\",\"reason\":\"c1 deny at hook point\"}",
        );
        let body = output_file_command(&deny_file);
        let argv = write_hook_script(&dir, "deny_hook", &body, &body);
        let config = hooks_config_json(&hook_name, &argv, case.hook_point, "fail_turn");

        let replies = if case.needs_tool_call {
            vec![
                MockReply::ToolCall {
                    call_id: "call-c1",
                    name: "workspace_list_files",
                    arguments: json!({ "path": ".", "limit": 5 }),
                },
                MockReply::Text("followup after tool".to_string()),
            ]
        } else {
            vec![MockReply::Text("plain completion".to_string())]
        };
        let server = MockProviderServer::start(replies);
        let mut runtime =
            build_runtime_with_hook_config(&dir, server.base_url.clone(), &workspace, &config);
        let sink = RecordingSink::new();
        let session_id = format!("session-c1-{}", case.label);
        run_turn(&mut runtime, &sink, &session_id, "c1 deny hook probe");

        let failed_events = sink.events_named("turn:failed");
        if failed_events.is_empty() {
            failures.push(format!(
                "C1 {}: 回合级点位收到 Deny 时 HookDispatchOutcome.fail_turn_error 必须为 Some（表现为 turn:failed）；实际事件={:?}",
                case.label,
                sink.names()
            ));
            continue;
        }
        let error_text = failed_events[0].error.clone().unwrap_or_default();
        if !error_text.contains(&hook_name) {
            failures.push(format!(
                "C1 {}: turn:failed.error 必须携带被拒钩子名 `{hook_name}`，实际={error_text:?}",
                case.label
            ));
        }
        let records = sink.hook_records_for(&hook_name);
        if !records.iter().any(|record| record.blocked) {
            failures.push(format!(
                "C1 {}: trace 必须含钩子 `{hook_name}` 的 blocked=true 记录，实际记录={records:?}",
                case.label
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "C1 回合级 hook Deny 契约未满足：\n{}",
        failures.join("\n")
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// C2：tool_call_start 被 Deny ⇒ 工具不得执行、provider 不收工具结果回灌、turn 终态 failed
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn c2_tool_call_start_deny_blocks_tool_execution_and_provider_backfill() {
    let _env = serial_guard();

    let dir = TempDir::new("c2-tool-deny");
    let workspace = dir.path("workspace");
    fs::create_dir_all(&workspace).expect("创建 C2 工作区失败");

    let hook_name = "audit.c2.tool-start-deny";
    let deny_file = write_hook_response(
        &dir,
        "deny.json",
        "{\"decision\":\"deny\",\"reason\":\"c2 tool_call_start blocked\"}",
    );
    let body = output_file_command(&deny_file);
    let argv = write_hook_script(&dir, "deny_hook", &body, &body);
    let config = hooks_config_json(hook_name, &argv, "tool_call_start", "fail_turn");

    let server = MockProviderServer::start(vec![
        MockReply::ToolCall {
            call_id: "call-c2",
            name: "workspace_list_files",
            arguments: json!({ "path": ".", "limit": 5 }),
        },
        MockReply::Text("must not be requested".to_string()),
    ]);
    let mut runtime =
        build_runtime_with_hook_config(&dir, server.base_url.clone(), &workspace, &config);
    let sink = RecordingSink::new();
    run_turn(&mut runtime, &sink, "session-c2-tool-deny", "c2 tool deny probe");

    let request_bodies = server.request_bodies();
    assert_eq!(
        request_bodies.len(),
        1,
        "C2: tool_call_start 被 Deny 后工具不得执行，provider 侧不得收到工具结果回灌（只应有 1 次请求）；实际请求体预览={:?}",
        request_bodies_preview(&request_bodies)
    );
    let first_request: Value =
        serde_json::from_str(&request_bodies[0]).expect("C2: provider 请求体必须是合法 JSON");
    let message_roles: Vec<&str> = first_request["messages"]
        .as_array()
        .map(|messages| {
            messages
                .iter()
                .filter_map(|message| message["role"].as_str())
                .collect()
        })
        .unwrap_or_default();
    assert!(
        !message_roles.contains(&"tool"),
        "C2: 首次 provider 请求不得包含工具结果回灌；实际消息角色={message_roles:?}"
    );

    let failed_events = sink.events_named("turn:failed");
    assert!(
        !failed_events.is_empty(),
        "C2: Deny 后 turn 终态必须为 failed（turn:failed）；实际事件={:?}",
        sink.names()
    );
    let error_text = failed_events[0].error.clone().unwrap_or_default();
    assert!(
        error_text.contains(hook_name),
        "C2: turn:failed.error 必须携带 hook 证据 `{hook_name}`，实际={error_text:?}"
    );
    assert!(
        sink.events_named("turn:completed").is_empty(),
        "C2: Deny 后不得出现 turn:completed；实际事件={:?}",
        sink.names()
    );
    let records = sink.hook_records_for(hook_name);
    assert!(
        records.iter().any(|record| record.blocked),
        "C2: trace 必须含钩子 `{hook_name}` 的 blocked=true 记录，实际记录={records:?}"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// C3：onFailure=degrade 与 ignore 失败 trace 可区分（degrade 带 degraded 字样）且均不终止回合
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn c3_degrade_and_ignore_failure_traces_are_distinguishable_and_do_not_fail_turn() {
    let _env = serial_guard();

    let hook_name = "audit.c3.failing";
    let mut summaries: BTreeMap<&str, String> = BTreeMap::new();

    for policy in ["degrade", "ignore"] {
        let dir = TempDir::new(&format!("c3-{policy}"));
        let workspace = dir.path("workspace");
        fs::create_dir_all(&workspace).expect("创建 C3 工作区失败");

        let argv = write_hook_script(&dir, "failing_hook", "exit 7\n", "@echo off\r\nexit /b 7\r\n");
        let config = hooks_config_json(hook_name, &argv, "model_call_start", policy);

        let server = MockProviderServer::start(vec![MockReply::Text(
            "completion after hook failure".to_string(),
        )]);
        let mut runtime =
            build_runtime_with_hook_config(&dir, server.base_url.clone(), &workspace, &config);
        let sink = RecordingSink::new();
        let session_id = format!("session-c3-{policy}");
        run_turn(&mut runtime, &sink, &session_id, "c3 hook failure policy probe");

        let records = sink.hook_records_for(hook_name);
        let record = records.first().unwrap_or_else(|| {
            panic!(
                "C3 {policy}: trace 必须记录失败钩子 `{hook_name}`；实际事件={:?}",
                sink.names()
            )
        });
        summaries.insert(policy, record.summary.clone());

        // fail_turn_error 均为 None ⇒ 回合不因钩子失败而终止，按正常完成收口。
        assert!(
            sink.events_named("turn:failed").is_empty(),
            "C3 {policy}: 非 fail_turn 策略下 fail_turn_error 必须为 None（不得出现 turn:failed）；实际事件={:?}",
            sink.names()
        );
        assert!(
            !sink.events_named("turn:completed").is_empty(),
            "C3 {policy}: 钩子失败降级后回合应正常完成；实际事件={:?}",
            sink.names()
        );
    }

    let degrade = &summaries["degrade"];
    let ignore = &summaries["ignore"];
    assert!(
        degrade.to_ascii_lowercase().contains("degraded"),
        "C3: onFailure=degrade 的失败 trace summary 必须含 `degraded` 标记；实际={degrade:?}"
    );
    assert_ne!(
        degrade, ignore,
        "C3: degrade 与 ignore 的失败 trace summary 必须可区分；实际 degrade={degrade:?}, ignore={ignore:?}"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// C4：流式 followup 的 ModelCallStart 钩子 fail_turn 必须终止回合（无第二次 provider 请求）
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn c4_followup_model_call_start_fail_turn_stops_before_second_provider_request() {
    let _env = serial_guard();

    let dir = TempDir::new("c4-followup");
    let workspace = dir.path("workspace");
    fs::create_dir_all(&workspace).expect("创建 C4 工作区失败");

    let marker = dir.path("first-model-call.marker");
    let allow_file = write_hook_response(
        &dir,
        "allow.json",
        "{\"decision\":\"allow\",\"summary\":\"first model call allowed\"}",
    );
    let deny_file = write_hook_response(
        &dir,
        "deny.json",
        "{\"decision\":\"deny\",\"reason\":\"followup model call denied\"}",
    );
    let (unix_body, windows_body) =
        allow_once_then_deny_script(&marker, &allow_file, &deny_file);
    let argv = write_hook_script(&dir, "stateful_hook", &unix_body, &windows_body);
    let hook_name = "audit.c4.followup-model-call";
    let config = hooks_config_json(hook_name, &argv, "model_call_start", "fail_turn");

    let server = MockProviderServer::start(vec![
        MockReply::ToolCall {
            call_id: "call-c4",
            name: "workspace_list_files",
            arguments: json!({ "path": ".", "limit": 5 }),
        },
        MockReply::Text("second provider call must not happen".to_string()),
    ]);
    let mut runtime =
        build_runtime_with_hook_config(&dir, server.base_url.clone(), &workspace, &config);
    let sink = RecordingSink::new();
    run_turn(
        &mut runtime,
        &sink,
        "session-c4-followup",
        "c4 followup model call hook probe",
    );

    assert!(
        marker.exists(),
        "C4 夹具前提：首个 ModelCallStart 必须已被钩子放行（marker 缺失说明首跳未触发钩子）"
    );
    let request_bodies = server.request_bodies();
    assert_eq!(
        request_bodies.len(),
        1,
        "C4: followup 的 ModelCallStart fail_turn 必须终止回合，不得发起第二次 provider 请求；实际请求数={} 请求体预览={:?}",
        request_bodies.len(),
        request_bodies_preview(&request_bodies)
    );
    let failed_events = sink.events_named("turn:failed");
    assert!(
        !failed_events.is_empty(),
        "C4: followup 钩子 fail_turn 必须产生 turn:failed；实际事件={:?}",
        sink.names()
    );
    let error_text = failed_events[0].error.clone().unwrap_or_default();
    assert!(
        error_text.contains(hook_name),
        "C4: turn:failed.error 必须携带钩子名 `{hook_name}`，实际={error_text:?}"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// C5：turn_runner.rs 不得保留与活方法分叉的重复分发实现
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn c5_turn_runner_has_no_divergent_duplicate_hook_dispatch() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src")
        .join("agent")
        .join("runtime")
        .join("turn_runner.rs");
    let source = fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("C5: 读取 {} 失败：{err}", path.display()));

    let has_duplicate_signature = source.contains("pub fn dispatch_hook_trace_records(");
    if has_duplicate_signature {
        assert!(
            source.contains("ingress_mediation"),
            "C5: turn_runner.rs 仍保留 `pub fn dispatch_hook_trace_records(` 且未委托给 ingress_mediation 的活实现（分叉的重复分发实现必须删除或委托）"
        );
    }
}
