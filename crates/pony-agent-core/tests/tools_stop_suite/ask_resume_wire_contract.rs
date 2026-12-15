//! Ask 续轮的两条 L2 契约（独立 Test Agent 冻结，仅写测试、不改实现）：
//!
//! **T1 线缆工具名契约**：会话级一次性注入（`GraphAskResumeInjection`）最终落成的 native
//! assistant `tool_calls` 里 `function.name` 必须是**模型可见名**（Ask 场景 `Ask`、方案审阅
//! 场景 `ExitPlanMode`），**绝不能**是描述符 id（`builtin:ask_user` / `builtin:plan_control`）。
//! 事故：`pa_01a2780b-9587-7af2-a6eb-a822bc0b6e15` 里注入把描述符 id 当线缆名发出，上游以
//! 400 `INVALID_TOOL_CALL` 拒绝整轮请求。断言分两层：
//! - **落点层**：`answer_ask_in_session` 在无 ask-wait 绑定时产生的注入载荷本身（持久化到
//!   `GraphRunStore` 的 `sessionAskInjections`），`toolName` / `terminalResult.toolName`；
//! - **线缆层**：真实跑一轮后 mock provider 收到的请求体里 `messages[].tool_calls[].function.name`。
//!
//! **T2 resume 三态契约**：`graph_resume_ask` 的三条 Ok 语义必须可区分 ——
//! ①无 ask-wait 绑定、答案已由会话注入落点 ⇒ `resumed=false` + `landed="session_injection"`；
//! ②幂等重放 ⇒ `resumed=false` + `landed="already_landed"`；
//! ③真实 resume ⇒ `resumed=true` + `landed="resume"`（`resumed` 键是本次新增契约位）。
//! 事故：TUI 曾把三条 Ok 一律当成「需要续轮」，于是 ① 场景下新起一轮去抢同一个 graph run，
//! 撞 `Graph run ... already has an active turn`。
//!
//! 纪律（test-expert L2）：AAA 结构、零假测试（每条断言都验证返回值或状态突变）、禁止裸
//! `sleep` 盲等（一律显式条件轮询）、隔离内存 store、谁创建谁清理临时目录、无真实凭据。

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use pony_agent_core::agent::ask_persistence::{
    open_in_memory_ask_store, AskLifecycleState, AskPersistenceResult, AskPersistenceStore,
    PersistedAsk,
};
use pony_agent_core::agent::config::{
    ProviderModelCapabilities, ProviderSelectionResolver, ResolvedProviderSelection,
    ThinkingParamPattern,
};
use pony_agent_core::agent::control_plane::{
    HostControlPlane, HostControlPlaneBuilder, StartTurnStreamCommand,
};
use pony_agent_core::agent::dispatcher::{DispatchContext, GovernedDispatcher};
use pony_agent_core::agent::governed_executor::LegacyCompatiblePolicyEvaluator;
use pony_agent_core::agent::graph::{
    GraphAskWaitBinding, GraphRun, GraphRunPhase, GraphRunStore, GraphRunner,
};
use pony_agent_core::agent::provider::{ProviderAuthType, ProviderProtocol};
use pony_agent_core::agent::runtime::{AgentRuntimeBuilder, TurnInput, TurnStreamEvent};
use pony_agent_core::agent::session::SessionStore;
use pony_agent_core::agent::tool_runtime::{
    FakeClock, InvocationOrigin, PendingControlRequestKind, RuntimeClock, ToolDispatchRequest,
};
use pony_agent_core::agent::tools::ToolRegistrySnapshot;
use pony_agent_core::agent::turn_flow::TurnEventSink;

/// 模型可见（线缆）工具名真值：Ask 场景与方案审阅场景。
const MODEL_NAME_ASK: &str = "Ask";
const MODEL_NAME_EXIT_PLAN_MODE: &str = "ExitPlanMode";
/// 描述符 id —— **不得**出现在线缆 `function.name` 上。
const DESCRIPTOR_ID_ASK: &str = "builtin:ask_user";
const DESCRIPTOR_ID_PLAN: &str = "builtin:plan_control";

const ASK_QUESTION: &str = "继续吗？";
const CONTINUATION_TEXT: &str = "续轮完成。";
/// 显式条件轮询的硬上界（毫秒）。
const WAIT_BUDGET_MS: u64 = 10_000;

// ─────────────────────────────────────────────────────────────────────────────
// 隔离夹具（谁创建谁清理）
// ─────────────────────────────────────────────────────────────────────────────

/// 用例独占临时目录（`Drop` 删除，避免脏数据污染后续运行）。
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let unique = format!(
            "pony-ask-wire-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock before epoch")
                .as_nanos()
        );
        let path = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&path).expect("create isolated temp dir");
        Self { path }
    }

    fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// 真实受管 dispatcher（builtin registry + 确定性时钟 + 宿主中介策略评估器）。
fn governed_dispatcher() -> Arc<GovernedDispatcher> {
    let registry =
        Arc::new(ToolRegistrySnapshot::builtin().expect("builtin tool registry must construct"));
    let clock: Arc<dyn RuntimeClock> = Arc::new(FakeClock::new(1_000));
    let dispatcher = GovernedDispatcher::new(registry, clock);
    dispatcher.register_policy_evaluator(Arc::new(LegacyCompatiblePolicyEvaluator));
    Arc::new(dispatcher)
}

fn memory_ask_store() -> Arc<dyn AskPersistenceStore> {
    Arc::from(open_in_memory_ask_store().expect("in-memory ask store must open"))
}

/// 控制面：隔离内存会话库 + 显式 graph store / ask store / dispatcher。
fn plane(
    graph_store: GraphRunStore,
    store: Arc<dyn AskPersistenceStore>,
    dispatcher: Arc<GovernedDispatcher>,
    workspace: &Path,
) -> HostControlPlane {
    let runtime = AgentRuntimeBuilder::new()
        .session_store(SessionStore::memory_only())
        .workspace_root(workspace)
        .build();
    HostControlPlaneBuilder::new()
        .runtime(runtime)
        .graph_run_store(graph_store)
        .ask_store(store)
        .ask_dispatcher(dispatcher)
        .build()
}

/// 经真实受管派发路径抛出一个 Ask（可选携带 run 身份），返回 `(request_id, version)`。
fn dispatch_ask(
    dispatcher: &GovernedDispatcher,
    session_id: &str,
    run_id: Option<&str>,
    call_id: &str,
) -> (String, u64) {
    let outcome = dispatcher.dispatch_governed(
        ToolDispatchRequest {
            origin: InvocationOrigin::Model,
            descriptor_id: DESCRIPTOR_ID_ASK.to_string(),
            call_id: call_id.to_string(),
            arguments: json!({
                "question": ASK_QUESTION,
                "options": ["是", "否"],
                "description": "ask-resume 线缆契约",
            }),
        },
        &DispatchContext {
            session_id: Some(session_id.to_string()),
            run_id: run_id.map(str::to_string),
            turn_id: Some(format!("turn-{call_id}")),
            host_control_available: true,
            ..Default::default()
        },
    );
    let outcome_debug = format!("{outcome:?}");
    let request_id = outcome
        .control_outcome
        .unwrap_or_else(|| {
            panic!(
                "夹具：宿主中介 Ask 必须返回 control outcome（call_id={call_id}，outcome={outcome_debug}）"
            )
        })
        .request_id;
    let version = dispatcher
        .pending_request(&request_id)
        .expect("夹具：派发后 dispatcher 镜像必须可读")
        .version;
    (request_id, version)
}

/// 读取落盘 graph store 的**会话级注入队列**（`sessionAskInjections`），按键展开为对象列表。
///
/// 持久化形态是 `{ "<session>\u{1f}<request_id>": <injection> }`（见 `graph.rs` 的
/// `serialize_ask_injection_queues`），故按值里的 `requestId` 定位。
fn session_injections(graph_path: &Path) -> Vec<Value> {
    let raw = std::fs::read_to_string(graph_path).unwrap_or_else(|_| "{}".to_string());
    let parsed: Value = serde_json::from_str(&raw).unwrap_or_else(|_| json!({}));
    parsed
        .get("sessionAskInjections")
        .and_then(Value::as_object)
        .map(|object| object.values().cloned().collect())
        .unwrap_or_default()
}

fn injection_for(graph_path: &Path, request_id: &str) -> Value {
    session_injections(graph_path)
        .into_iter()
        .find(|injection| injection.get("requestId").and_then(Value::as_str) == Some(request_id))
        .unwrap_or_else(|| {
            panic!(
                "夹具：`{request_id}` 必须已被落成会话级注入；实际队列 = {:?}",
                session_injections(graph_path)
            )
        })
}

fn expect_ok<T>(context: &str, result: Result<T, String>) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{context} —— 实际错误: {error}"),
    }
}

fn json_str(value: &Value, key: &str, context: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("{context}：必须带字符串字段 `{key}`，实际 = {value}"))
        .to_string()
}

fn json_bool(value: &Value, key: &str, context: &str) -> bool {
    value
        .get(key)
        .and_then(Value::as_bool)
        .unwrap_or_else(|| panic!("{context}：必须带布尔字段 `{key}`，实际 = {value}"))
}

// ─────────────────────────────────────────────────────────────────────────────
// 测试替身：落点记账失败（复现「答案已入队、landing 账本未写」这一真实失败形态）
// ─────────────────────────────────────────────────────────────────────────────

/// 包装真实 store：**读转发、`mark_landed` 一律失败**。
///
/// 用途：`graph_resume_ask` 的 `landed="session_injection"` 分支要求「答案已入会话注入队列、
/// 但 landing 账本尚未落账」。生产里这由 `mark_landed` 写失败触发（`answer_ask_in_session`
/// 只 eprintln 不失败，见 `ask_plan_commands.rs` 的 `mark_answer_landed`），测试里用本替身
/// 确定性地制造同一形态，避免依赖磁盘故障。定义在集成测试二进制内，不进任何生产 crate。
struct NoLandingLedgerStore {
    inner: Arc<dyn AskPersistenceStore>,
}

impl NoLandingLedgerStore {
    fn new(inner: Arc<dyn AskPersistenceStore>) -> Self {
        Self { inner }
    }
}

impl AskPersistenceStore for NoLandingLedgerStore {
    fn load_pending(&self, session_id: &str) -> AskPersistenceResult<Vec<PersistedAsk>> {
        self.inner.load_pending(session_id)
    }

    fn upsert(&self, ask: &PersistedAsk) -> AskPersistenceResult<()> {
        self.inner.upsert(ask)
    }

    fn load_ask(
        &self,
        session_id: &str,
        request_id: &str,
    ) -> AskPersistenceResult<Option<PersistedAsk>> {
        self.inner.load_ask(session_id, request_id)
    }

    fn find_ask(&self, request_id: &str) -> AskPersistenceResult<Option<PersistedAsk>> {
        self.inner.find_ask(request_id)
    }

    fn transition_scoped(
        &self,
        session_id: &str,
        request_id: &str,
        expected_version: u64,
        expected_nonce: &str,
        from: AskLifecycleState,
        to: AskLifecycleState,
    ) -> AskPersistenceResult<PersistedAsk> {
        self.inner.transition_scoped(
            session_id,
            request_id,
            expected_version,
            expected_nonce,
            from,
            to,
        )
    }

    fn transition_scoped_with_answer(
        &self,
        session_id: &str,
        request_id: &str,
        expected_version: u64,
        expected_nonce: &str,
        from: AskLifecycleState,
        to: AskLifecycleState,
        answer: &Value,
    ) -> AskPersistenceResult<PersistedAsk> {
        self.inner.transition_scoped_with_answer(
            session_id,
            request_id,
            expected_version,
            expected_nonce,
            from,
            to,
            answer,
        )
    }

    fn load_unlanded_answered_payloads(
        &self,
        session_id: &str,
    ) -> AskPersistenceResult<Vec<(PersistedAsk, Value)>> {
        self.inner.load_unlanded_answered_payloads(session_id)
    }

    fn is_landed(&self, session_id: &str, request_id: &str) -> AskPersistenceResult<bool> {
        self.inner.is_landed(session_id, request_id)
    }

    fn mark_landed(
        &self,
        _session_id: &str,
        request_id: &str,
        _at_ms: u64,
    ) -> AskPersistenceResult<()> {
        Err(format!(
            "ask_store_write_failed: mark_landed rejected for `{request_id}` (NoLandingLedgerStore test double)"
        ))
    }

    fn load_unlanded_answered(
        &self,
        session_id: &str,
    ) -> AskPersistenceResult<Vec<PersistedAsk>> {
        self.inner.load_unlanded_answered(session_id)
    }

    fn supersede_pending_on_user_message(
        &self,
        session_id: &str,
        at_ms: u64,
    ) -> AskPersistenceResult<usize> {
        self.inner.supersede_pending_on_user_message(session_id, at_ms)
    }

    fn gc_orphans(
        &self,
        archived_session_ids: &[String],
        now_ms: u64,
    ) -> AskPersistenceResult<usize> {
        self.inner.gc_orphans(archived_session_ids, now_ms)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 本地回环 mock provider（只为拿到真实线缆请求体）
// ─────────────────────────────────────────────────────────────────────────────

struct MockProviderServer {
    base_url: String,
    addr: String,
    requests: Arc<Mutex<Vec<String>>>,
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockProviderServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("mock provider 必须能绑定回环端口");
        let port = listener.local_addr().expect("mock provider 地址").port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let requests_for_thread = Arc::clone(&requests);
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
                write_http_json(&mut stream, &text_completion_body(CONTINUATION_TEXT));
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

    fn request_count(&self) -> usize {
        self.requests
            .lock()
            .expect("mock provider request lock poisoned")
            .len()
    }

    fn request_body(&self, index: usize) -> Option<String> {
        self.requests
            .lock()
            .expect("mock provider request lock poisoned")
            .get(index)
            .cloned()
    }

    fn wait_request_count(&self, expected: usize) -> bool {
        wait_until(|| self.request_count() >= expected, WAIT_BUDGET_MS)
    }
}

impl Drop for MockProviderServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr.clone());
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// 显式条件轮询（禁止裸 sleep 盲等）：谓词为真即返回，超时返回 false。
fn wait_until<F: FnMut() -> bool>(mut predicate: F, timeout_ms: u64) -> bool {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        if predicate() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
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

fn text_completion_body(text: &str) -> String {
    json!({
        "choices": [{ "message": { "role": "assistant", "content": text } }],
        "usage": { "prompt_tokens": 7, "completion_tokens": 7, "total_tokens": 14 }
    })
    .to_string()
}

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

/// 非流式 OpenAI 兼容选择（测试用虚拟凭据，绝不触碰真实上游）。
fn provider_selection(base_url: String) -> ResolvedProviderSelection {
    ResolvedProviderSelection {
        requested_name: "ask-wire-test".to_string(),
        provider_name: "ask-wire-test".to_string(),
        protocol: ProviderProtocol::OpenAiCompletions,
        base_url,
        auth_type: ProviderAuthType::Auto,
        api_key_env_var: "ASK_WIRE_TEST_API_KEY".to_string(),
        api_key: Some("ask-wire-dummy-key".to_string()),
        model: "ask-wire-test-model".to_string(),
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

/// 记录型 sink（本轮事件序列断言用）。
#[derive(Default)]
struct RecordingSink {
    captured: Mutex<Vec<(String, TurnStreamEvent)>>,
}

impl RecordingSink {
    fn new() -> Self {
        Self::default()
    }

    fn names(&self) -> Vec<String> {
        self.captured
            .lock()
            .expect("recording sink lock poisoned")
            .iter()
            .map(|(name, _)| name.clone())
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

// ═════════════════════════════════════════════════════════════════════════════
// T1 线缆工具名契约
// ═════════════════════════════════════════════════════════════════════════════

/// T1-A（落点层，Ask 场景）：无 ask-wait 绑定时作答产生的会话级注入，其 `toolName` 与
/// `terminalResult.toolName` 必须是模型可见名 `Ask`，且**不得**是描述符 id。
#[test]
fn t1a_session_injection_lands_the_model_visible_ask_name() {
    // Arrange：隔离临时目录 + 落盘 graph store（便于观察注入载荷）+ 内存 ask store。
    let dir = TempDir::new("t1a");
    let graph_path = dir.join("graph-runs.json");
    let store = memory_ask_store();
    let dispatcher = governed_dispatcher();
    let control_plane = plane(
        GraphRunStore::persistent(&graph_path),
        Arc::clone(&store),
        Arc::clone(&dispatcher),
        &dir.path,
    );
    let session_id = "session-t1a";
    let (request_id, version) = dispatch_ask(&dispatcher, session_id, None, "call-t1a");

    // Act：作答（无 ask-wait 绑定 ⇒ 走会话级注入落点）。
    let answered = expect_ok(
        "T1-A：作答必须成功",
        control_plane.answer_ask_in_session(session_id, &request_id, version, json!("继续")),
    );

    // Assert ①：落点是会话注入队列（不是 resume）。
    assert_eq!(
        answered.get("landed").and_then(Value::as_str),
        Some("queue"),
        "T1-A 夹具：无 ask-wait 绑定的作答必须落在会话注入队列，实际 = {answered}"
    );

    // Assert ②：注入载荷的工具名是模型可见名，不是描述符 id。
    let injection = injection_for(&graph_path, &request_id);
    let tool_name = json_str(&injection, "toolName", "T1-A");
    assert_eq!(
        tool_name, MODEL_NAME_ASK,
        "T1-A：会话注入的 toolName 必须是模型可见名 `{MODEL_NAME_ASK}`（线缆 function.name 的真源），实际 = {tool_name:?}"
    );
    assert_ne!(
        tool_name, DESCRIPTOR_ID_ASK,
        "T1-A：toolName 绝不能是描述符 id `{DESCRIPTOR_ID_ASK}` —— 该名字会被上游以 INVALID_TOOL_CALL 拒绝"
    );

    // Assert ③：终结结果里的 toolName 同源（模型看到的是同一个工具名）。
    let terminal_tool_name = injection
        .get("terminalResult")
        .and_then(|terminal| terminal.get("toolName"))
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("T1-A：terminalResult 必须带 toolName，实际 = {injection}"));
    assert_eq!(
        terminal_tool_name, MODEL_NAME_ASK,
        "T1-A：terminalResult.toolName 必须与注入的 toolName 同为模型可见名，实际 = {terminal_tool_name:?}"
    );

    // Assert ④：注入承载的是用户真实答案（不是占位）。
    let answer = injection
        .get("terminalResult")
        .and_then(|terminal| terminal.get("output"))
        .and_then(|output| output.get("answer"))
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("T1-A：terminalResult.output.answer 必须存在，实际 = {injection}"));
    assert_eq!(
        answer, "继续",
        "T1-A：注入必须承载用户真实答案，实际 = {answer:?}"
    );
}

/// T1-B（落点层，方案审阅场景）：`intent = plan_review` 的 Ask 作答后，注入的工具名必须是
/// `ExitPlanMode`，且**不得**是 `builtin:plan_control`。
///
/// 夹具说明：`ExitPlanMode` 的 pending 记录在真实链路里由 `plan_control` 派发创建；这里直接经
/// **公开** `AskPersistenceStore::upsert` 落一条带 `plan_review` intent 的记录（意图载荷用
/// 真值源 `plan_mode::plan_review_intent` 构造），再走真实 `answer_ask_in_session` 落点路径。
#[test]
fn t1b_plan_review_session_injection_lands_the_model_visible_exit_plan_mode_name() {
    // Arrange
    let dir = TempDir::new("t1b");
    let graph_path = dir.join("graph-runs.json");
    let store = memory_ask_store();
    let dispatcher = governed_dispatcher();
    let control_plane = plane(
        GraphRunStore::persistent(&graph_path),
        Arc::clone(&store),
        Arc::clone(&dispatcher),
        &dir.path,
    );
    let session_id = "session-t1b";
    let request_id = "control-t1b-plan-review";
    let call_id = "call-t1b";
    let record = PersistedAsk {
        request_id: request_id.to_string(),
        version: 1,
        nonce: "nonce-t1b".to_string(),
        session_id: session_id.to_string(),
        run_id: None,
        turn_id: "turn-t1b".to_string(),
        call_id: call_id.to_string(),
        kind: PendingControlRequestKind::Interaction,
        prompt: "批准这份方案吗？".to_string(),
        options: vec!["批准执行".to_string(), "继续规划".to_string()],
        multi_select: false,
        intent: Some(pony_agent_core::agent::plan_mode::plan_review_intent(
            "# 方案\n- 第一步",
            call_id,
            1,
        )),
        state: AskLifecycleState::Pending,
        created_at_ms: 1_000,
        answered_at_ms: None,
    };
    expect_ok(
        "T1-B 夹具：带 plan_review intent 的 pending 记录必须落盘",
        store.upsert(&record),
    );
    // dispatcher 镜像与持久化记录对齐（真实链路里派发时已同步，这里补上同一形态）。
    let _ = dispatcher.hydrate_persisted_ask(
        &record,
        pony_agent_core::agent::tool_runtime::PendingControlRequestState::Pending,
    );

    // Act：以「继续规划」作答（不触发批准，避免依赖 Plan 模式全局状态）。
    let answered = expect_ok(
        "T1-B：方案审阅 Ask 作答必须成功",
        control_plane.answer_ask_in_session(
            session_id,
            request_id,
            1,
            json!({ "answer": "继续规划" }),
        ),
    );
    assert_eq!(
        answered.get("landed").and_then(Value::as_str),
        Some("queue"),
        "T1-B 夹具：无 ask-wait 绑定的作答必须落在会话注入队列，实际 = {answered}"
    );

    // Assert：注入工具名是 `ExitPlanMode`，不是 `builtin:plan_control`。
    let injection = injection_for(&graph_path, request_id);
    let tool_name = json_str(&injection, "toolName", "T1-B");
    assert_eq!(
        tool_name, MODEL_NAME_EXIT_PLAN_MODE,
        "T1-B：方案审阅注入的 toolName 必须是模型可见名 `{MODEL_NAME_EXIT_PLAN_MODE}`，实际 = {tool_name:?}"
    );
    assert_ne!(
        tool_name, DESCRIPTOR_ID_PLAN,
        "T1-B：toolName 绝不能是描述符 id `{DESCRIPTOR_ID_PLAN}`（上游会以 INVALID_TOOL_CALL 拒绝）"
    );
    let terminal_tool_name = injection
        .get("terminalResult")
        .and_then(|terminal| terminal.get("toolName"))
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("T1-B：terminalResult 必须带 toolName，实际 = {injection}"));
    assert_eq!(
        terminal_tool_name, MODEL_NAME_EXIT_PLAN_MODE,
        "T1-B：terminalResult.toolName 必须同为模型可见名，实际 = {terminal_tool_name:?}"
    );
}

/// T1-C（线缆层）：经真实作答落点产生的注入，下一轮请求体里 assistant `tool_calls` 的
/// `function.name` 必须是 `Ask`，且整轮请求体不得出现描述符 id。
#[test]
fn t1c_real_landing_is_serialized_to_the_wire_with_the_ask_name() {
    // Arrange：mock provider 回一段纯文本，保证该轮能收口。
    let server = MockProviderServer::start();
    let dir = TempDir::new("t1c");
    let graph_path = dir.join("graph-runs.json");
    let store = memory_ask_store();
    let dispatcher = governed_dispatcher();
    let runtime = AgentRuntimeBuilder::new()
        .session_store(SessionStore::memory_only())
        .provider_resolver(Box::new(StaticProviderResolver {
            selection: provider_selection(server.base_url.clone()),
        }))
        .workspace_root(&dir.path)
        .build();
    let control_plane = HostControlPlaneBuilder::new()
        .runtime(runtime)
        .graph_run_store(GraphRunStore::persistent(&graph_path))
        .ask_store(Arc::clone(&store))
        .ask_dispatcher(Arc::clone(&dispatcher))
        .build();
    let session_id = "session-t1c";
    let call_id = "call-t1c";
    let (request_id, version) = dispatch_ask(&dispatcher, session_id, None, call_id);
    expect_ok(
        "T1-C 夹具：作答必须成功并落在会话注入队列",
        control_plane.answer_ask_in_session(session_id, &request_id, version, json!("继续")),
    );

    // Act：跑一轮（注入会被本轮的 provider 请求消费）。
    let sink = RecordingSink::new();
    control_plane.start_turn_stream(
        &sink,
        StartTurnStreamCommand {
            turn_id: "turn-t1c-1".to_string(),
            input: turn_input(session_id, "（宿主续轮）请基于刚才的回答继续。"),
        },
    );

    // Assert ①：本轮真的打到了 provider（否则线缆断言无意义）。
    assert!(
        server.wait_request_count(1),
        "T1-C 夹具：本轮必须在 {WAIT_BUDGET_MS}ms 内打出 provider 请求，实际事件 = {:?}",
        sink.names()
    );
    let raw = server
        .request_body(0)
        .expect("T1-C：第 1 次 provider 请求体必须被 mock 记录");

    // Assert ②：assistant 的 tool_calls 里，原 call_id 对应的 function.name 是 `Ask`。
    let body: Value = serde_json::from_str(&raw).expect("T1-C：provider 请求体必须是合法 JSON");
    let messages = body
        .get("messages")
        .and_then(Value::as_array)
        .unwrap_or_else(|| panic!("T1-C：请求体必须带 messages 数组，实际 = {raw}"));
    let mut serialized_names: Vec<String> = Vec::new();
    for message in messages {
        let Some(calls) = message.get("tool_calls").and_then(Value::as_array) else {
            continue;
        };
        for call in calls {
            let name = call
                .get("function")
                .and_then(|function| function.get("name"))
                .and_then(Value::as_str)
                .unwrap_or_else(|| panic!("T1-C：tool_calls 条目必须带 function.name，实际 = {call}"));
            serialized_names.push(name.to_string());
        }
    }
    assert_eq!(
        serialized_names,
        vec![MODEL_NAME_ASK.to_string()],
        "T1-C：注入的合成 assistant tool_call 在线缆上必须恰好一个、且 function.name = `{MODEL_NAME_ASK}`，实际 = {serialized_names:?}"
    );

    // Assert ③：整轮请求体不得出现描述符 id（事故里被拒的字面量）。
    assert!(
        !raw.contains(DESCRIPTOR_ID_ASK),
        "T1-C：provider 请求体绝不能出现描述符 id `{DESCRIPTOR_ID_ASK}`（上游会 400 INVALID_TOOL_CALL），实际请求体 = {raw}"
    );
}

/// T1-D（线缆层，历史脏名防线）：已落盘的旧注入（`tool_name = builtin:ask_user`，跨版本升级 /
/// 崩溃恢复 / sweep 重建的形态）在出线缆前必须被归一化成 `Ask`。
#[test]
fn t1d_legacy_descriptor_id_injection_is_normalized_before_the_wire() {
    // Arrange：直接把旧形态注入塞进落盘 graph store（模拟升级前写入的数据）。
    let server = MockProviderServer::start();
    let dir = TempDir::new("t1d");
    let graph_path = dir.join("graph-runs.json");
    let session_id = "session-t1d";
    let request_id = "req-t1d-legacy";
    let call_id = "call-t1d-legacy";
    let mut graph_store = GraphRunStore::persistent(&graph_path);
    graph_store.queue_ask_injection_for_session(
        session_id,
        pony_agent_core::agent::graph::GraphAskResumeInjection {
            request_id: request_id.to_string(),
            run_id: String::new(),
            turn_id: "turn-t1d-legacy".to_string(),
            call_id: call_id.to_string(),
            // 事故形态：描述符 id 被当作工具名落盘。
            tool_name: DESCRIPTOR_ID_ASK.to_string(),
            assistant_transcript: Value::Null,
            terminal_result: json!({
                "toolCallId": call_id,
                "toolName": DESCRIPTOR_ID_ASK,
                "status": "ok",
                "output": { "ok": true, "requestId": request_id, "answer": "继续" },
            }),
        },
    );

    let store = memory_ask_store();
    let dispatcher = governed_dispatcher();
    let runtime = AgentRuntimeBuilder::new()
        .session_store(SessionStore::memory_only())
        .provider_resolver(Box::new(StaticProviderResolver {
            selection: provider_selection(server.base_url.clone()),
        }))
        .workspace_root(&dir.path)
        .build();
    let control_plane = HostControlPlaneBuilder::new()
        .runtime(runtime)
        .graph_run_store(graph_store)
        .ask_store(store)
        .ask_dispatcher(dispatcher)
        .build();

    // Act：跑一轮，让旧注入上线缆。
    let sink = RecordingSink::new();
    control_plane.start_turn_stream(
        &sink,
        StartTurnStreamCommand {
            turn_id: "turn-t1d-1".to_string(),
            input: turn_input(session_id, "继续"),
        },
    );

    // Assert：线缆上的 function.name 被归一化成 `Ask`。
    assert!(
        server.wait_request_count(1),
        "T1-D 夹具：本轮必须在 {WAIT_BUDGET_MS}ms 内打出 provider 请求，实际事件 = {:?}",
        sink.names()
    );
    let raw = server
        .request_body(0)
        .expect("T1-D：第 1 次 provider 请求体必须被 mock 记录");
    let body: Value = serde_json::from_str(&raw).expect("T1-D：provider 请求体必须是合法 JSON");
    let messages = body
        .get("messages")
        .and_then(Value::as_array)
        .unwrap_or_else(|| panic!("T1-D：请求体必须带 messages 数组，实际 = {raw}"));
    let mut serialized_names: Vec<String> = Vec::new();
    for message in messages {
        let Some(calls) = message.get("tool_calls").and_then(Value::as_array) else {
            continue;
        };
        for call in calls {
            let name = call
                .get("function")
                .and_then(|function| function.get("name"))
                .and_then(Value::as_str)
                .unwrap_or_else(|| panic!("T1-D：tool_calls 条目必须带 function.name，实际 = {call}"));
            serialized_names.push(name.to_string());
        }
    }
    assert_eq!(
        serialized_names,
        vec![MODEL_NAME_ASK.to_string()],
        "T1-D：旧注入（落盘时是描述符 id）在线缆上必须被归一化成 `{MODEL_NAME_ASK}`，实际 = {serialized_names:?}\n\
         根因定位：`product_visible_tool_name(\"builtin:ask_user\")` 返回 `\"builtin:ask_user\"` ——\n\
         `canonical_tool_name` 的匹配表只登记了产品名与 primitive 名（`Ask` / `ask_user` / `ask.user`），\n\
         不剥离 `builtin:` 前缀，于是未命中的名字按「外部/动态工具」原样透传。\n\
         `inject_ask_resume_into_planning_request` 的出线缆归一化因此对历史脏名不生效。"
    );
}

// ═════════════════════════════════════════════════════════════════════════════
// T2 resume 三态契约
// ═════════════════════════════════════════════════════════════════════════════

/// T2-A：无 ask-wait 绑定但答案已由会话注入落点 ⇒ `resumed=false` + `landed=session_injection`。
///
/// 夹具：用 `NoLandingLedgerStore` 让 landing 账本写失败（生产里同一形态由磁盘写失败触发），
/// 从而保留「已入队、未记账」这一分支前置条件。
#[test]
fn t2a_unbound_answer_landed_by_session_injection_reports_no_resume() {
    // Arrange
    let dir = TempDir::new("t2a");
    let graph_path = dir.join("graph-runs.json");
    let real_store = memory_ask_store();
    let store: Arc<dyn AskPersistenceStore> =
        Arc::new(NoLandingLedgerStore::new(Arc::clone(&real_store)));
    let dispatcher = governed_dispatcher();
    let control_plane = plane(
        GraphRunStore::persistent(&graph_path),
        Arc::clone(&store),
        Arc::clone(&dispatcher),
        &dir.path,
    );
    let session_id = "session-t2a";
    let (request_id, version) = dispatch_ask(&dispatcher, session_id, None, "call-t2a");
    let answered = expect_ok(
        "T2-A 夹具：作答必须成功",
        control_plane.answer_ask_in_session(session_id, &request_id, version, json!("继续")),
    );
    assert_eq!(
        answered.get("landed").and_then(Value::as_str),
        Some("queue"),
        "T2-A 夹具：无绑定作答必须落在会话注入队列，实际 = {answered}"
    );
    assert!(
        !expect_ok(
            "T2-A 夹具：landing 账本读必须可用",
            store.is_landed(session_id, &request_id)
        ),
        "T2-A 夹具：本用例要求 landing 账本未落账（否则会走 already_landed 分支）"
    );

    // Act
    let resumed = expect_ok(
        "T2-A：无绑定 + 已入会话注入 ⇒ graph_resume_ask 必须是成功返回（不是 Err）",
        control_plane.graph_resume_ask("run-t2a-unbound", &request_id, version, json!("继续")),
    );

    // Assert：两种字段同时可区分。
    assert!(
        !json_bool(&resumed, "resumed", "T2-A"),
        "T2-A：答案已由会话注入落点 ⇒ resumed 必须为 false（原轮仍在跑，宿主不得新起续轮），实际 = {resumed}"
    );
    assert_eq!(
        resumed.get("landed").and_then(Value::as_str),
        Some("session_injection"),
        "T2-A：landed 必须是 `session_injection`，实际 = {resumed}"
    );
}

/// T2-B：幂等重放 ⇒ `resumed=false` + `landed=already_landed`。
#[test]
fn t2b_idempotent_replay_reports_no_resume() {
    // Arrange：正常 store ⇒ 作答后 landing 账本已落账。
    let dir = TempDir::new("t2b");
    let graph_path = dir.join("graph-runs.json");
    let store = memory_ask_store();
    let dispatcher = governed_dispatcher();
    let control_plane = plane(
        GraphRunStore::persistent(&graph_path),
        Arc::clone(&store),
        Arc::clone(&dispatcher),
        &dir.path,
    );
    let session_id = "session-t2b";
    let (request_id, version) = dispatch_ask(&dispatcher, session_id, None, "call-t2b");
    expect_ok(
        "T2-B 夹具：作答必须成功",
        control_plane.answer_ask_in_session(session_id, &request_id, version, json!("继续")),
    );
    assert!(
        expect_ok(
            "T2-B 夹具：landing 账本读必须可用",
            store.is_landed(session_id, &request_id)
        ),
        "T2-B 夹具：正常作答后 landing 账本必须已落账"
    );

    // Act：重放一次 resume（客户端可能在落点已发生后仍调用）。
    let replay = expect_ok(
        "T2-B：已落账后的 resume 必须是幂等 Ok（不得 Err）",
        control_plane.graph_resume_ask("run-t2b-unbound", &request_id, version, json!("继续")),
    );

    // Assert
    assert!(
        !json_bool(&replay, "resumed", "T2-B"),
        "T2-B：幂等重放 ⇒ resumed 必须为 false，实际 = {replay}"
    );
    assert_eq!(
        replay.get("landed").and_then(Value::as_str),
        Some("already_landed"),
        "T2-B：landed 必须是 `already_landed`，实际 = {replay}"
    );
}

/// T2-C：真实 resume ⇒ `resumed=true` + `landed=resume`，且 graph run 真的被推回 `Ready`
/// （状态突变），随后的重放转为 `already_landed`。
#[test]
fn t2c_real_resume_reports_resume_and_moves_the_run_back_to_ready() {
    // Arrange：真实 run + 绑定 ask-wait。
    let dir = TempDir::new("t2c");
    let session_id = "session-t2c";
    let run_id = "run-t2c";
    let mut graph_store = GraphRunStore::new();
    GraphRunner::new().start_run(
        &mut graph_store,
        GraphRun {
            id: run_id.to_string(),
            goal: "T2-C 真实 resume".to_string(),
            session_id: Some(session_id.to_string()),
            phase: GraphRunPhase::Running,
            steps: Vec::new(),
            active_turn_id: Some("turn-t2c-1".to_string()),
            last_completed_turn_id: None,
            stop_reason: None,
            last_handoff: None,
            resume_count: 0,
            last_decision: None,
            control_boundary_evidence: Vec::new(),
            created_at_ms: 1_000,
            updated_at_ms: 1_000,
        },
    );
    let store = memory_ask_store();
    let dispatcher = governed_dispatcher();
    let control_plane = plane(
        graph_store,
        Arc::clone(&store),
        Arc::clone(&dispatcher),
        &dir.path,
    );
    let (request_id, version) =
        dispatch_ask(&dispatcher, session_id, Some(run_id), "call-t2c");
    let binding = GraphAskWaitBinding {
        request_id: request_id.clone(),
        expected_version: version,
        run_id: run_id.to_string(),
        turn_id: "turn-t2c-1".to_string(),
        session_id: Some(session_id.to_string()),
        call_id: "call-t2c".to_string(),
        tool_name: MODEL_NAME_ASK.to_string(),
        assistant_transcript: json!({ "assistantMessage": {} }),
        created_at_ms: 1_000,
    };
    expect_ok(
        "T2-C 夹具：绑定 ask-wait 必须成功",
        control_plane.graph_bind_ask_wait(run_id, binding),
    );
    let answered = expect_ok(
        "T2-C 夹具：作答必须成功",
        control_plane.answer_ask_in_session(session_id, &request_id, version, json!("继续")),
    );
    assert_eq!(
        answered.get("landed").and_then(Value::as_str),
        Some("resume"),
        "T2-C 夹具：有 ask-wait 绑定的作答必须落在 resume 语义，实际 = {answered}"
    );

    // Act
    let resumed = expect_ok(
        "T2-C：真实 resume 必须成功",
        control_plane.graph_resume_ask(run_id, &request_id, version, json!("继续")),
    );

    // Assert ①：契约位可区分。
    assert!(
        json_bool(&resumed, "resumed", "T2-C"),
        "T2-C：真实 resume ⇒ resumed 必须为 true（宿主据此才新起续轮），实际 = {resumed}"
    );
    assert_eq!(
        resumed.get("landed").and_then(Value::as_str),
        Some("resume"),
        "T2-C：landed 必须是 `resume`，实际 = {resumed}"
    );

    // Assert ②：状态突变 —— run 回到 Ready、resume_count 递增、ask-wait 已被消费。
    let run = control_plane
        .load_graph_run(pony_agent_core::agent::control_plane::GraphRunQuery {
            run_id: Some(run_id.to_string()),
        })
        .expect("T2-C：run 必须仍可读");
    assert_eq!(
        run.phase,
        GraphRunPhase::Ready,
        "T2-C：真实 resume 必须把 run 从 WaitingUser 推回 Ready"
    );
    assert_eq!(
        run.resume_count, 1,
        "T2-C：真实 resume 必须把 resume_count 从 0 递增到 1"
    );
    let waits = control_plane.graph_list_ask_waits(run_id);
    assert_eq!(
        waits.as_array().map(Vec::len),
        Some(0),
        "T2-C：resume 后该 run 不得再残留 ask-wait，实际 = {waits}"
    );

    // Assert ③：同一请求重放 ⇒ 转为 already_landed（证明 landing 账本被真实推进）。
    let replay = expect_ok(
        "T2-C：重放必须幂等 Ok",
        control_plane.graph_resume_ask(run_id, &request_id, version, json!("继续")),
    );
    assert!(
        !json_bool(&replay, "resumed", "T2-C"),
        "T2-C：重放 ⇒ resumed 必须为 false，实际 = {replay}"
    );
    assert_eq!(
        replay.get("landed").and_then(Value::as_str),
        Some("already_landed"),
        "T2-C：重放 ⇒ landed 必须是 `already_landed`，实际 = {replay}"
    );
}
