use super::*;

use crate::agent::config::{
    ProviderModelCapabilities, ProviderSelectionResolver, ResolvedProviderSelection,
    ThinkingParamPattern,
};

use crate::agent::context::DefaultTurnContextBuilder;

use crate::agent::dispatcher::DispatchContext;

use crate::agent::graph::{
    GraphAskWaitBinding, GraphEngine,
};

use crate::agent::hooks::{
    turn_hook_point_for_planner_hook_point, AgentHookDescriptor, AgentHookExecutor,
    HistoryStateHookEnvelope, HistoryStateHookExecutor, HistoryStateHookPoint, HookClass,
    HookDenyDecision, HookFailurePolicy, HookPatchOperation, HookPatchOperationKind,
    HookPatchTarget, HookRecoveryMode, HookReplayRequirements, HookResultKind,
    HookSideEffectPersistenceRequirements, HookStructuredResult, HookTraceRequirements,
    NoopHookExecutor, PlannerFactsEnvelope, PlannerHookPoint, TurnHookPoint,
};

use crate::agent::planner::{LocalTurnPlanner, TurnPlanner};

use crate::agent::provider::ProviderAuthType;

use crate::agent::provider::ProviderProtocol;

use crate::agent::runtime::TurnStreamEvent;

use crate::agent::session::SessionStore;

use crate::agent::telemetry::DefaultTurnTelemetryBuilder;

use crate::agent::tool_runtime::{
    FakeClock, InvocationOrigin,
    ToolDispatchRequest,
};

use crate::agent::tools::ToolRouter;

use crate::agent::tools::{
    ToolCall, ToolDescriptor, ToolDescriptorSource, ToolDisplayMetadata, ToolExecutionPolicy,
    ToolExposure, ToolHandlerProvenance, ToolIdentity, ToolKind, ToolPermissionDeclaration,
    ToolPlan,
};

use crate::agent::turn_flow::TurnEventSink;

use serde_json::{json, Value};

use std::fs;

use std::io::{Read, Write};

use std::net::{TcpListener, TcpStream};

use std::sync::{Arc, Mutex};

use std::thread;

use std::time::{SystemTime, UNIX_EPOCH};

struct NoopSink;

struct StaticHistoryStateHookExecutor {
    start_results: Vec<crate::agent::hooks::HookExecutionResult>,
    resolved_results: Vec<crate::agent::hooks::HookExecutionResult>,
}

impl HistoryStateHookExecutor for StaticHistoryStateHookExecutor {
    fn execute(
        &self,
        envelope: &HistoryStateHookEnvelope,
    ) -> Result<Vec<crate::agent::hooks::HookExecutionResult>, String> {
        Ok(match envelope.hook_point {
            HistoryStateHookPoint::HistoryCheckoutStart
            | HistoryStateHookPoint::BranchRestoreStart
            | HistoryStateHookPoint::BranchForkStart
            | HistoryStateHookPoint::BranchSwitchStart => self.start_results.clone(),
            HistoryStateHookPoint::HistoryCheckoutResolved
            | HistoryStateHookPoint::BranchRestoreResolved
            | HistoryStateHookPoint::BranchForkResolved
            | HistoryStateHookPoint::BranchSwitchResolved => self.resolved_results.clone(),
        })
    }
}

#[derive(Clone)]
struct StaticResolver {
    selection: ResolvedProviderSelection,
}

impl ProviderSelectionResolver for StaticResolver {
    fn resolve_provider_selection(
        &self,
        _provider_id: Option<&str>,
        _model_id: Option<&str>,
    ) -> ResolvedProviderSelection {
        self.selection.clone()
    }
}

struct MockHttpResponse {
    content_type: &'static str,
    body: String,
}

struct MockHttpServer {
    pending: Arc<Mutex<Vec<MockHttpResponse>>>,
    base_url: String,
    address: String,
    handle: Option<thread::JoinHandle<()>>,
    /// wave-35/C2: initial queue length; finish() reports expected/actual on timeout.
    expected: usize,
    /// wave-13：与 runtime mock 用例共享同一串行闸门，消除并行负载导致的
    /// 「provider 请求超时 → 客户端重试 → mock 队列失配 → 回合失败」抖动。
    _gate: crate::agent::runtime::tests::MockServerGate,
    /// 控制面全局状态串行锁：保证 mock server 生命周期内同时持有 control plane 锁。
    _cp_lock: ControlPlaneTestLock,
}

impl MockHttpServer {
    fn start(responses: Vec<MockHttpResponse>) -> Self {
        // wave-36 PA-139 对称加固：默认归属校验恒 true，既有调用方语义不变。
        Self::start_with_predicate(responses, Arc::new(|_: &str| true))
    }

    /// wave-36 PA-139 对称加固：归属校验——predicate 收到完整请求体时判定该请求
    /// 是否属于本用例；不匹配的连接（其它用例的杂散请求/探测命中本端口）返回
    /// 确定性 503 且**不消费队列**（与 runtime/tests.rs MockHttpServer 同路径），
    /// 修复「任何连接读到完整请求体即可取走队列响应」的无归属缺陷。
    fn start_with_predicate(
        responses: Vec<MockHttpResponse>,
        predicate: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    ) -> Self {
        let cp_lock = control_plane_test_lock();
        let gate = crate::agent::runtime::tests::MockServerGate::acquire();
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let address = listener.local_addr().expect("mock server addr");
        let pending = Arc::new(Mutex::new(responses));
        let expected = pending.lock().expect("mock response lock").len();
        let pending_for_thread = Arc::clone(&pending);
        let handle = thread::spawn(move || loop {
            // 队列为空 → 退出（与旧语义一致）。
            if pending_for_thread.lock().expect("mock response lock").is_empty() {
                break;
            }
            // 只在**完整成功读取**后才弹出响应：中途断开/accept 失败直接忽略重等，
            // 保证客户端重试仍能获得队列中的正确响应（消除队列失配型抖动）。
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(std::time::Duration::from_millis(1));
                continue;
            };
            let Some(_body) = read_http_request_body(&mut stream) else {
                continue;
            };
            // wave-36 PA-139 归属校验：不属于本用例的请求 503、不消费队列。
            if !predicate(&_body) {
                let _ = stream.write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\
                      Connection: close\r\n\r\n",
                );
                continue;
            }
            let response = {
                let mut responses = pending_for_thread.lock().expect("mock response lock");
                if responses.is_empty() {
                    break;
                }
                responses.remove(0)
            };
            write_http_response(&mut stream, response);
        });

        Self {
            pending,
            base_url: format!("http://{}/v1", address),
            address: address.to_string(),
            handle: Some(handle),
            expected,
            _gate: gate,
            _cp_lock: cp_lock,
        }
    }

    fn finish(mut self) {
        let remaining = self.pending.lock().expect("mock response lock").len();
        for _ in 0..remaining {
            if let Ok(mut stream) = TcpStream::connect(&self.address) {
                let _ = stream.write_all(
                    b"POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\n{}",
                );
            }
        }
        if let Some(handle) = self.handle.take() {
            // wave-35/C2: bounded join -- a queue mismatch must fail this single test
            // with diagnostics, never hang the shared process-wide mock gate.
            if !crate::agent::runtime::tests::wait_for_mock_thread(
                &handle,
                crate::agent::runtime::tests::MOCK_SERVER_FINISH_TIMEOUT,
            ) {
                panic!(
                    "mock server thread still running after {:?}: expected={} responses, \
                     actual(unconsumed)={} -- mock queue not drained; bounded join keeps \
                     this a single-test failure instead of hanging the suite.",
                    crate::agent::runtime::tests::MOCK_SERVER_FINISH_TIMEOUT,
                    self.expected,
                    remaining
                );
            }
            handle.join().expect("join mock server");
        }
        assert_eq!(
            remaining, 0,
            "mock server finished with {remaining} unconsumed responses"
        );
    }
}

struct TransformingPlannerHookExecutor;

struct BlockingSkillSourceIngressHookExecutor;

impl AgentHookExecutor for TransformingPlannerHookExecutor {
    fn execute(
        &self,
        descriptor: &AgentHookDescriptor,
        hook_point: TurnHookPoint,
    ) -> Result<crate::agent::hooks::HookExecutionResult, String> {
        NoopHookExecutor.execute(descriptor, hook_point)
    }

    fn execute_planner(
        &self,
        descriptor: &AgentHookDescriptor,
        hook_point: PlannerHookPoint,
        envelope: &PlannerFactsEnvelope,
    ) -> Result<crate::agent::hooks::HookExecutionResult, String> {
        let operations = match hook_point {
            PlannerHookPoint::GraphDecision => vec![HookPatchOperation {
                target: HookPatchTarget::PlannerFacts,
                path: "decision_summary".to_string(),
                operation: HookPatchOperationKind::Set,
                value_summary: Some("rewrite graph decision summary".to_string()),
                value_text: Some("\"planner summary patched by hook\"".to_string()),
            }],
            _ => Vec::new(),
        };
        Ok(crate::agent::hooks::HookExecutionResult {
            hook_name: descriptor.name.clone(),
            hook_class: HookClass::Transform,
            hook_point: turn_hook_point_for_planner_hook_point(&hook_point),
            hook_order: 0,
            result_kind: HookResultKind::Patch,
            structured_result: HookStructuredResult::Patch { operations },
            blocked: false,
            elapsed_ms: 0,
            input_summary: envelope.current_decision_summary.clone(),
            persistence_evidence_ref: None,
            trace_summary: format!("hook rewrote planner payload at {:?}", hook_point),
        })
    }
}

impl AgentHookExecutor for BlockingSkillSourceIngressHookExecutor {
    fn execute(
        &self,
        descriptor: &AgentHookDescriptor,
        hook_point: TurnHookPoint,
    ) -> Result<crate::agent::hooks::HookExecutionResult, String> {
        NoopHookExecutor.execute(descriptor, hook_point)
    }

    fn execute_capability_mediation(
        &self,
        descriptor: &AgentHookDescriptor,
        hook_point: crate::agent::hooks::CapabilityMediationHookPoint,
        envelope: &crate::agent::hooks::CapabilityMediationEnvelope,
    ) -> Result<crate::agent::hooks::HookExecutionResult, String> {
        match hook_point {
            crate::agent::hooks::CapabilityMediationHookPoint::SkillSourceIngress => {
                crate::agent::hooks::HookExecutionResult::guard_decision(
                    descriptor,
                    crate::agent::hooks::TurnHookPoint::SkillSourceIngress,
                    HookStructuredResult::Deny(HookDenyDecision {
                        reason_code: "skill_source_blocked".to_string(),
                        message: "skill source ingress blocked by hook".to_string(),
                    }),
                    Some(envelope.source_id.clone().unwrap_or_default()),
                )
            }
            _ => NoopHookExecutor.execute(
                descriptor,
                crate::agent::hooks::turn_hook_point_for_capability_mediation_hook_point(
                    &hook_point,
                ),
            ),
        }
    }
}

fn transform_hook_descriptor(
    name: &str,
    priority: i32,
    hook_point: TurnHookPoint,
) -> AgentHookDescriptor {
    AgentHookDescriptor {
        contract_version: "agent-hooks-v1".to_string(),
        name: name.to_string(),
        class: HookClass::Transform,
        priority,
        timeout_ms: 1_000,
        allowed_hook_points: vec![hook_point],
        allowed_result_kinds: vec![HookResultKind::Patch],
        can_block: false,
        default_failure_policy: HookFailurePolicy::Ignore,
        allowed_failure_policies: vec![HookFailurePolicy::Ignore, HookFailurePolicy::FailTurn],
        default_recovery_mode: HookRecoveryMode::ReplayRequired,
        trace_requirements: HookTraceRequirements {
            include_name: true,
            include_hook_point: true,
            include_elapsed_ms: true,
            include_result_summary: true,
        },
        replay_requirements: HookReplayRequirements {
            include_hook_order: true,
            include_input_summary: true,
        },
        side_effect_persistence_requirements: HookSideEffectPersistenceRequirements {
            require_persistence_evidence: false,
            require_effect_summary: false,
        },
    }
}

fn guard_hook_descriptor(
    name: &str,
    priority: i32,
    hook_point: TurnHookPoint,
) -> AgentHookDescriptor {
    AgentHookDescriptor {
        contract_version: "agent-hooks-v1".to_string(),
        name: name.to_string(),
        class: HookClass::Guard,
        priority,
        timeout_ms: 1_000,
        allowed_hook_points: vec![hook_point],
        allowed_result_kinds: vec![HookResultKind::Allow, HookResultKind::Deny],
        can_block: true,
        default_failure_policy: HookFailurePolicy::FailTurn,
        allowed_failure_policies: vec![HookFailurePolicy::Ignore, HookFailurePolicy::FailTurn],
        default_recovery_mode: HookRecoveryMode::ReplayRequired,
        trace_requirements: HookTraceRequirements {
            include_name: true,
            include_hook_point: true,
            include_elapsed_ms: true,
            include_result_summary: true,
        },
        replay_requirements: HookReplayRequirements {
            include_hook_order: true,
            include_input_summary: true,
        },
        side_effect_persistence_requirements: HookSideEffectPersistenceRequirements {
            require_persistence_evidence: false,
            require_effect_summary: false,
        },
    }
}

/// wave-13：与 runtime mock 同构的**优雅失败**读（`None`），避免 CI 负载下客户端提前
/// 断开触发 panic 打死 mock 线程，从而导致后续重试连接被拒、用例假失败。
fn read_http_request_body(stream: &mut TcpStream) -> Option<String> {
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 4096];
    let mut header_end = None;
    let mut content_length = 0usize;

    loop {
        let read = match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => read,
            Err(_) => return None,
        };
        buffer.extend_from_slice(&chunk[..read]);

        if header_end.is_none() {
            if let Some(index) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                header_end = Some(index + 4);
                let headers = String::from_utf8_lossy(&buffer[..index + 4]);
                for line in headers.lines() {
                    let lowercase = line.to_ascii_lowercase();
                    if let Some(value) = lowercase.strip_prefix("content-length:") {
                        content_length = value.trim().parse::<usize>().unwrap_or(0);
                    }
                }
            }
        }

        if let Some(header_end) = header_end {
            let body_len = buffer.len().saturating_sub(header_end);
            if body_len >= content_length {
                break;
            }
        }
    }

    let body_start = header_end.unwrap_or(buffer.len());
    Some(String::from_utf8_lossy(&buffer[body_start..]).to_string())
}

fn write_http_response(stream: &mut TcpStream, response: MockHttpResponse) {
    let body_len = response.body.len();
    let payload = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        response.content_type, body_len, response.body
    );
    let _ = stream.write_all(payload.as_bytes());
    let _ = stream.flush();
}

fn json_response(body: serde_json::Value) -> MockHttpResponse {
    MockHttpResponse {
        content_type: "application/json",
        body: body.to_string(),
    }
}

fn json_completion(text: &str) -> MockHttpResponse {
    json_response(json!({
        "choices": [
            {
                "message": {
                    "role": "assistant",
                    "content": text
                }
            }
        ],
        "usage": {
            "prompt_tokens": 1,
            "completion_tokens": 1,
            "total_tokens": 2
        }
    }))
}

fn test_provider_selection(base_url: String) -> ResolvedProviderSelection {
    ResolvedProviderSelection {
        requested_name: "test-openai".to_string(),
        provider_name: "test-openai".to_string(),
        protocol: ProviderProtocol::OpenAiCompletions,
        base_url,
        auth_type: ProviderAuthType::Auto,
        api_key_env_var: "TEST_API_KEY".to_string(),
        api_key: Some("test-key".to_string()),
        model: "gpt-5.4".to_string(),
        temperature: 0.2,
        max_output_tokens: 1024,
        reasoning_effort: None,
        reasoning_budget_tokens: None,
        capabilities: ProviderModelCapabilities {
            context_window_tokens: Some(128_000),
            supports_tools: true,
            supports_streaming: true,
            supports_image_input: false,
            supports_reasoning: true,
            ..Default::default()
        },
        thinking_param_pattern: ThinkingParamPattern::EffortStandard,
    }
}

/// 非 reasoning 模型配置：走 planner 预检决策 + tool-selection 修补流程（Ask stream 测试用，
/// 与 runtime 测试的 `test_chat_provider_selection` 一致）。
fn test_chat_provider_selection(base_url: String) -> ResolvedProviderSelection {
    ResolvedProviderSelection {
        requested_name: "test-openai-chat".to_string(),
        provider_name: "test-openai-chat".to_string(),
        protocol: ProviderProtocol::OpenAiCompletions,
        base_url,
        auth_type: ProviderAuthType::Auto,
        api_key_env_var: "TEST_API_KEY".to_string(),
        api_key: Some("test-key".to_string()),
        model: "gpt-4.1-mini".to_string(),
        temperature: 0.2,
        max_output_tokens: 1024,
        reasoning_effort: None,
        reasoning_budget_tokens: None,
        capabilities: ProviderModelCapabilities {
            context_window_tokens: Some(128_000),
            supports_tools: true,
            supports_streaming: true,
            supports_image_input: false,
            supports_reasoning: false,
            ..Default::default()
        },
        thinking_param_pattern: ThinkingParamPattern::EffortStandard,
    }
}

static CONTROL_PLANE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

thread_local! {
    static CONTROL_PLANE_LOCK_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static CONTROL_PLANE_LOCK_GUARD: std::cell::RefCell<Option<std::sync::MutexGuard<'static, ()>>> =
        const { std::cell::RefCell::new(None) };
}

pub(crate) struct ControlPlaneTestLock;

impl ControlPlaneTestLock {
    pub(crate) fn acquire() -> Self {
        CONTROL_PLANE_LOCK_DEPTH.with(|depth| {
            if depth.get() == 0 {
                let guard = CONTROL_PLANE_LOCK
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                CONTROL_PLANE_LOCK_GUARD.with(|slot| *slot.borrow_mut() = Some(guard));
            }
            depth.set(depth.get() + 1);
        });
        Self
    }
}

impl Drop for ControlPlaneTestLock {
    fn drop(&mut self) {
        CONTROL_PLANE_LOCK_DEPTH.with(|depth| {
            depth.set(depth.get().saturating_sub(1));
            if depth.get() == 0 {
                CONTROL_PLANE_LOCK_GUARD.with(|slot| {
                    *slot.borrow_mut() = None;
                });
            }
        });
    }
}

pub(crate) fn control_plane_test_lock() -> ControlPlaneTestLock {
    ControlPlaneTestLock::acquire()
}

fn build_test_control_plane(
    responses: Vec<MockHttpResponse>,
) -> (
    HostControlPlane,
    MockHttpServer,
    crate::agent::runtime_helper::TestRuntimeGuard,
) {
    let rt_guard = crate::agent::runtime_helper::TestRuntimeGuard::new();
    let server = MockHttpServer::start(responses);
    let runtime = AgentRuntime::with_dependencies(
        SessionStore::memory_only(),
        Box::new(StaticResolver {
            selection: test_provider_selection(server.base_url.clone()),
        }),
        Box::new(ToolRouter::new()),
        Box::new(LocalTurnPlanner),
        Box::new(DefaultTurnContextBuilder),
        Box::new(DefaultTurnTelemetryBuilder),
    );
    (HostControlPlane::with_runtime(runtime), server, rt_guard)
}

fn in_memory_ask_store() -> Arc<dyn crate::agent::ask_persistence::AskPersistenceStore> { Arc::from(crate::agent::ask_persistence::open_in_memory_ask_store().expect("in-memory ask store must open")) }

fn temp_sessions_path() -> std::path::PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before unix epoch")
        .as_nanos();
    std::env::temp_dir()
        .join(format!("pony-agent-control-plane-test-{stamp}"))
        .join("sessions.json")
}

impl TurnEventSink for NoopSink {
    fn emit(&self, _name: &str, _payload: TurnStreamEvent) {}
}

/// PA-095 #2：计数代理——拦截 save_store（整包写）与 AppendMessage/
/// UpdateSessionMeta 命令，为写放大消除提供结构性断言。
use crate::agent::capability_bridge::{McpSourceSnapshot, SkillSourceSnapshot};

use crate::agent::hooks::HookTraceRecord;

use crate::agent::session::{
    AttachmentAssetMap, PersistCommand, PersistedStore,
    SessionAttachmentIndex, SessionBackend, SessionBackendMutationResult,
    SessionBackendTraceLoadResult, SessionState, SessionTraceMutation,
};

use std::collections::HashMap;

use std::path::PathBuf;

struct CountingBackend {
    inner: crate::agent::sqlite_session::SqliteSessionBackend,
    save_store_count: Arc<std::sync::atomic::AtomicUsize>,
    append_message_count: Arc<std::sync::atomic::AtomicUsize>,
    update_meta_count: Arc<std::sync::atomic::AtomicUsize>,
}

impl SessionBackend for CountingBackend {
    fn load_store(&self) -> Option<PersistedStore> {
        self.inner.load_store()
    }
    fn save_store(&self, store: &PersistedStore) -> Result<(), String> {
        self.save_store_count
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.save_store(store)
    }
    fn trace_storage_mode(&self) -> crate::agent::session::SeparateTraceTableMode {
        self.inner.trace_storage_mode()
    }
    fn persist_command(
        &self,
        command: PersistCommand,
    ) -> crate::agent::session::PersistCommandOutcome {
        match &command {
            PersistCommand::AppendMessage { .. } => {
                self.append_message_count
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            PersistCommand::UpdateSessionMeta { .. } => {
                self.update_meta_count
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            _ => {}
        }
        self.inner.persist_command(command)
    }
    fn upsert_session(&self, session_id: &str, session: &SessionState) -> bool {
        self.inner.upsert_session(session_id, session)
    }
    fn remove_session(
        &self,
        session_id: &str,
        attachment_assets: &AttachmentAssetMap,
        session_attachment_index: &SessionAttachmentIndex,
        mcp_source_snapshots: &HashMap<String, McpSourceSnapshot>,
        skill_source_snapshots: &HashMap<String, SkillSourceSnapshot>,
    ) -> bool {
        self.inner.remove_session(
            session_id,
            attachment_assets,
            session_attachment_index,
            mcp_source_snapshots,
            skill_source_snapshots,
        )
    }
    fn load_session_traces(&self, session_id: &str) -> SessionBackendTraceLoadResult {
        self.inner.load_session_traces(session_id)
    }
    fn load_turn_events(
        &self,
        session_id: &str,
        up_to_seq: Option<u64>,
    ) -> Vec<(u64, String, crate::agent::turn_event::TurnEvent)> {
        self.inner.load_turn_events(session_id, up_to_seq)
    }
    fn load_turn_events_checked(
        &self,
        session_id: &str,
        up_to_seq: Option<u64>,
    ) -> Result<Vec<(u64, String, crate::agent::turn_event::TurnEvent)>, String> {
        self.inner.load_turn_events_checked(session_id, up_to_seq)
    }
    fn supports_turn_events(&self) -> bool {
        self.inner.supports_turn_events()
    }
    fn validate_event_schema(&self) -> Result<u64, String> {
        self.inner.validate_event_schema()
    }
    fn load_event_watermark(&self, session_id: &str) -> u64 {
        self.inner.load_event_watermark(session_id)
    }
    fn load_build_context_observation(
        &self,
        session_id: &str,
        observation_ref: &str,
    ) -> Option<crate::agent::provider::BuildContextObservation> {
        self.inner
            .load_build_context_observation(session_id, observation_ref)
    }
    fn replace_session_traces(
        &self,
        session_id: &str,
        traces: &[TurnTraceRecord],
    ) -> SessionBackendMutationResult {
        self.inner.replace_session_traces(session_id, traces)
    }
    fn upsert_turn_trace(
        &self,
        session_id: &str,
        trace: &TurnTraceRecord,
        trace_order: usize,
    ) -> SessionBackendMutationResult {
        self.inner.upsert_turn_trace(session_id, trace, trace_order)
    }
    fn update_turn_trace_terminal_event(
        &self,
        session_id: &str,
        turn_id: &str,
        event_id: Option<&str>,
        event_type: Option<&str>,
        event_version: Option<&str>,
        sequence: Option<u64>,
        emitted_at_ms: Option<u64>,
        updated_at: u64,
    ) -> SessionBackendMutationResult {
        self.inner.update_turn_trace_terminal_event(
            session_id,
            turn_id,
            event_id,
            event_type,
            event_version,
            sequence,
            emitted_at_ms,
            updated_at,
        )
    }
    fn append_turn_trace_hook_records(
        &self,
        session_id: &str,
        turn_id: &str,
        hook_trace_records: &[HookTraceRecord],
        updated_at: u64,
    ) -> SessionBackendMutationResult {
        self.inner.append_turn_trace_hook_records(
            session_id,
            turn_id,
            hook_trace_records,
            updated_at,
        )
    }
    fn persist_session_with_trace_mutation(
        &self,
        session_id: &str,
        session: &SessionState,
        mutation: SessionTraceMutation,
    ) -> SessionBackendMutationResult {
        self.inner
            .persist_session_with_trace_mutation(session_id, session, mutation)
    }
    fn attachment_root(&self) -> Option<PathBuf> {
        self.inner.attachment_root()
    }
}

#[path = "tests_materialization.rs"]
mod tests_materialization;

#[path = "tests_flush_dedup.rs"]
mod tests_flush_dedup;

// ── Ask / Plan control-plane surface (PA-076 task 4.4) ─────────────────────────────────

fn host_mediated_ask_descriptor() -> ToolDescriptor {
    let declaration = ToolPermissionDeclaration {
        host_mediated: true,
        ..Default::default()
    };
    ToolDescriptor {
        identity: ToolIdentity {
            descriptor_id: "builtin:ask".to_string(),
            model_name: "Ask".to_string(),
            canonical_name: "ask".to_string(),
            primitive_name: "echo_input".to_string(),
            source: ToolDescriptorSource::Builtin,
        },
        aliases: vec!["ask".to_string(), "builtin:ask".to_string()],
        description: String::new(),
        input_schema: json!({
            "type": "object",
            "properties": { "text": { "type": "string" } },
            "required": ["text"],
            "additionalProperties": false,
        }),
        kind: ToolKind::Interactive,
        exposure: ToolExposure::ModelVisible,
        permission_declaration: declaration,
        execution_policy: ToolExecutionPolicy::default(),
        display_metadata: ToolDisplayMetadata::default(),
        handler_provenance: ToolHandlerProvenance {
            handler_kind: "test".to_string(),
            source_id: "builtin-tools".to_string(),
        },
        source_revision: "test-v1".to_string(),
        composed_descriptor_ids: Vec::new(),
    }
}

struct ForcedToolPlanner {
    tool_name: String,
    arguments: serde_json::Value,
}

impl TurnPlanner for ForcedToolPlanner {
    fn preflight_decision(
        &self,
        _user_message: &str,
        _history: &[crate::agent::session::TurnHistoryMessage],
        _available_skills: &[crate::agent::capability_bridge::SkillDescriptor],
    ) -> Option<crate::agent::provider::ProviderDecision> {
        let forced_call = ToolCall {
            call_id: Some("forced-stream-tool-call".to_string()),
            name: self.tool_name.clone(),
            arguments: self.arguments.clone(),
            plan: Some(ToolPlan {
                kind: "forced".to_string(),
                summary: format!("强制执行工具 `{}`。", self.tool_name),
                parallel: false,
                continue_on_error: false,
                steps: Vec::new(),
            }),
        };
        Some(crate::agent::provider::ProviderDecision {
            output_text: String::new(),
            // D1a：复数视图与单值字段同源派生（永不漂移）。
            tool_calls: crate::agent::provider::tool_calls_from_single(&Some(
                forced_call.clone(),
            )),
            tool_call: Some(forced_call),
            reasoning_content: None,
            reasoning_content_value: None,
            assistant_message: None,
            provider_source: "planner_preflight".to_string(),
            provider_mode: "preflight".to_string(),
            fallback_reason: None,
            token_usage: None,
            served_model: None,
        })
    }

    fn select_tool_call(
        &self,
        _user_message: &str,
        _history: &[crate::agent::session::TurnHistoryMessage],
        _available_skills: &[crate::agent::capability_bridge::SkillDescriptor],
        provider_tool_call: Option<ToolCall>,
    ) -> Option<ToolCall> {
        provider_tool_call
    }
}

mod ask_plan_and_misc;
mod graph_and_stream;
mod history_and_session;
mod monitor_and_capability;
