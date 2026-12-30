use super::limits::*;
use super::stream_support::*;
use super::trace_timeline::*;
use super::types::*;
use crate::agent::provider::ProviderRequestObservation;
use super::*;

use crate::agent::config::{
    ProviderModelCapabilities, ProviderSelectionResolver, ResolvedProviderSelection,
    ThinkingParamPattern,
};

use crate::agent::context::DefaultTurnContextBuilder;

use crate::agent::control_plane::HostControlPlaneBuilder;

use crate::agent::dispatcher::ControlRequestConsumed;

use crate::agent::graph::GraphRunPhase;

use crate::agent::hooks::{
    hook_point_matches_canonical_boundary, AgentHookDescriptor, AgentHookExecutor,
    CapabilityMediationEnvelope, CapabilityMediationHookPoint, HookClass, HookFailurePolicy,
    HookPatchOperation, HookPatchOperationKind, HookPatchTarget, HookRecoveryMode,
    HookReplayRequirements, HookResultKind, HookSideEffectPersistenceRequirements,
    HookStructuredResult, HookTraceRequirements, PlannerFactsEnvelope, PlannerHookPoint,
    TurnHookPoint,
};

use crate::agent::planner::TurnPlanner;

use crate::agent::session::{
    FileSessionBackend, SessionStore, TurnHistoryMessage,
};

use crate::agent::telemetry::DefaultTurnTelemetryBuilder;


use crate::agent::tool_runtime::{InvocationOrigin, ToolDispatchRequest};

use serde_json::json;

use std::cell::RefCell;

use std::fs;

use std::io::{Read, Write};

use std::net::{TcpListener, TcpStream};

use std::path::PathBuf;

use std::sync::{Arc, Mutex};

use std::thread;

use std::time::{SystemTime, UNIX_EPOCH};

struct ToolHopLimitOverrideGuard {
    previous: usize,
}

impl ToolHopLimitOverrideGuard {
    fn set(limit: usize) -> Self {
        let previous = tool_hop_limit_override_registry().swap(limit, AtomicOrdering::SeqCst);
        Self { previous }
    }
}

impl Drop for ToolHopLimitOverrideGuard {
    fn drop(&mut self) {
        tool_hop_limit_override_registry().store(self.previous, AtomicOrdering::SeqCst);
    }
}

struct RecordingTurnEventSink {
    events: RefCell<Vec<(String, TurnStreamEvent)>>,
}

impl RecordingTurnEventSink {
    fn new() -> Self {
        Self {
            events: RefCell::new(Vec::new()),
        }
    }
}

impl TurnEventSink for RecordingTurnEventSink {
    fn emit(&self, name: &str, payload: TurnStreamEvent) {
        self.events.borrow_mut().push((name.to_string(), payload));
    }
}

fn assert_hook_boundary_alignment(
    payload: &TurnStreamEvent,
    hook_point: TurnHookPoint,
    expected_event_type: &str,
    expected_phase: &str,
) {
    assert_eq!(payload.event_type.as_deref(), Some(expected_event_type));
    assert_eq!(payload.phase.as_deref(), Some(expected_phase));
    assert!(hook_point_matches_canonical_boundary(
        &hook_point,
        expected_event_type,
        expected_phase
    ));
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

struct PassthroughPlanner;

impl TurnPlanner for PassthroughPlanner {
    fn preflight_decision(
        &self,
        _user_message: &str,
        _history: &[TurnHistoryMessage],
        _available_skills: &[crate::agent::capability_bridge::SkillDescriptor],
    ) -> Option<ProviderDecision> {
        None
    }

    fn select_tool_call(
        &self,
        _user_message: &str,
        _history: &[TurnHistoryMessage],
        _available_skills: &[crate::agent::capability_bridge::SkillDescriptor],
        provider_tool_call: Option<ToolCall>,
    ) -> Option<ToolCall> {
        provider_tool_call
    }
}

struct SlowPassthroughPlanner {
    delay_ms: u64,
}

struct PartialOutOfScopeToolExecutor;

impl ToolExecutor for PartialOutOfScopeToolExecutor {
    fn execute(&self, call: &ToolCall) -> crate::agent::tools::ToolResult {
        let output = match call.name.as_str() {
            "workspace_batch" | "workspace_gather_context" => json!({
                "status": "partial",
                "results": [
                    {
                        "index": 0,
                        "tool": "workspace_read_file",
                        "status": "ok",
                        "output": { "content": "ok" }
                    },
                    {
                        "index": 1,
                        "tool": "workspace_read_file",
                        "status": "error",
                        "error": {
                            "kind": "out_of_scope",
                            "message": "只允许访问当前工作区内的相对路径。"
                        }
                    }
                ],
                "summary": {
                    "text": "aggregate partial",
                    "firstError": {
                        "kind": "out_of_scope",
                        "message": "只允许访问当前工作区内的相对路径。"
                    }
                }
            })
            .to_string(),
            _ => json!({
                "error": {
                    "kind": "invocation_failed",
                    "message": format!("unexpected tool: {}", call.name)
                }
            })
            .to_string(),
        };

        crate::agent::tools::ToolResult {
            tool_name: call.name.clone(),
            status: "ok".to_string(),
            output,
            duration_ms: 1,
        }
    }
}

impl TurnPlanner for SlowPassthroughPlanner {
    fn preflight_decision(
        &self,
        _user_message: &str,
        _history: &[TurnHistoryMessage],
        _available_skills: &[crate::agent::capability_bridge::SkillDescriptor],
    ) -> Option<ProviderDecision> {
        std::thread::sleep(std::time::Duration::from_millis(self.delay_ms));
        None
    }

    fn select_tool_call(
        &self,
        _user_message: &str,
        _history: &[TurnHistoryMessage],
        _available_skills: &[crate::agent::capability_bridge::SkillDescriptor],
        provider_tool_call: Option<ToolCall>,
    ) -> Option<ToolCall> {
        provider_tool_call
    }
}

struct ForcedToolPlanner {
    tool_name: String,
    arguments: Value,
}

impl TurnPlanner for ForcedToolPlanner {
    fn preflight_decision(
        &self,
        _user_message: &str,
        _history: &[TurnHistoryMessage],
        _available_skills: &[crate::agent::capability_bridge::SkillDescriptor],
    ) -> Option<ProviderDecision> {
        let forced_call = ToolCall {
            call_id: Some("forced-tool-call".to_string()),
            name: self.tool_name.clone(),
            arguments: self.arguments.clone(),
            plan: Some(crate::agent::tools::ToolPlan {
                kind: "forced".to_string(),
                summary: format!("强制执行工具 `{}`。", self.tool_name),
                parallel: false,
                continue_on_error: false,
                steps: Vec::new(),
            }),
        };
        Some(ProviderDecision {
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
        _history: &[TurnHistoryMessage],
        _available_skills: &[crate::agent::capability_bridge::SkillDescriptor],
        provider_tool_call: Option<ToolCall>,
    ) -> Option<ToolCall> {
        provider_tool_call
    }
}

/// Forced-Ask planner that defers to the provider on the second turn — used by the
/// phase-4 P0 end-to-end test so the resumed turn reaches the provider (and receives the
/// injected terminal result) instead of re-persisting a fresh Ask.
struct AskOnceThenDeferPlanner {
    tool_name: String,
    arguments: Value,
    ask_forced: std::sync::atomic::AtomicBool,
}

impl TurnPlanner for AskOnceThenDeferPlanner {
    fn preflight_decision(
        &self,
        _user_message: &str,
        _history: &[TurnHistoryMessage],
        _available_skills: &[crate::agent::capability_bridge::SkillDescriptor],
    ) -> Option<ProviderDecision> {
        if !self
            .ask_forced
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return Some({
                let forced_call = ToolCall {
                    call_id: Some("forced-ask-call".to_string()),
                    name: self.tool_name.clone(),
                    arguments: self.arguments.clone(),
                    plan: Some(crate::agent::tools::ToolPlan {
                        kind: "forced".to_string(),
                        summary: format!("强制执行工具 `{}`。", self.tool_name),
                        parallel: false,
                        continue_on_error: false,
                        steps: Vec::new(),
                    }),
                };
                ProviderDecision {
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
                }
            });
        }
        None
    }

    fn select_tool_call(
        &self,
        _user_message: &str,
        _history: &[TurnHistoryMessage],
        _available_skills: &[crate::agent::capability_bridge::SkillDescriptor],
        provider_tool_call: Option<ToolCall>,
    ) -> Option<ToolCall> {
        provider_tool_call
    }
}

struct StubToolExecutor;

impl crate::agent::tools::ToolExecutor for StubToolExecutor {
    fn execute(&self, call: &ToolCall) -> crate::agent::tools::ToolResult {
        let output = match call.name.as_str() {
            "workspace_list_files" => {
                "{\"entries\":[\"Cargo.toml\",\"tauri.conf.json\",\"src/\"]}".to_string()
            }
            "workspace_read_file" => {
                let path = call
                    .arguments
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if path.contains("Windows/System32") || path.contains("..") {
                    "{\"ok\":false,\"tool\":\"workspace_read_file\",\"error\":{\"code\":\"out_of_scope\",\"message\":\"只允许访问当前工作区内的相对路径。\"}}".to_string()
                } else {
                    "{\n  \"productName\": \"Pony Agent\",\n  \"version\": \"0.1.0\"\n}".to_string()
                }
            }
            other => format!("unsupported tool in test: {}", other),
        };

        crate::agent::tools::ToolResult {
            tool_name: call.name.clone(),
            status: if output.contains("\"error\"") {
                "error".to_string()
            } else {
                "ok".to_string()
            },
            output,
            duration_ms: 1,
        }
    }
}

struct SlowToolExecutor {
    delay_ms: u64,
}

impl crate::agent::tools::ToolExecutor for SlowToolExecutor {
    fn execute(&self, call: &ToolCall) -> crate::agent::tools::ToolResult {
        std::thread::sleep(std::time::Duration::from_millis(self.delay_ms));
        StubToolExecutor.execute(call)
    }
}

struct RequestStopToolExecutor {
    control: Arc<ExecutionControlRegistry>,
    turn_id: String,
    delay_ms: u64,
}

impl crate::agent::tools::ToolExecutor for RequestStopToolExecutor {
    fn execute(&self, call: &ToolCall) -> crate::agent::tools::ToolResult {
        std::thread::sleep(std::time::Duration::from_millis(self.delay_ms));
        let _ = self.control.request_stop(
            &self.turn_id,
            crate::agent::stop_escalation::StopReason::User,
        );
        StubToolExecutor.execute(call)
    }
}

struct ErrorToolExecutor;

struct CountingToolExecutor {
    calls: Arc<std::sync::atomic::AtomicUsize>,
}

impl crate::agent::tools::ToolExecutor for CountingToolExecutor {
    fn execute(&self, call: &ToolCall) -> crate::agent::tools::ToolResult {
        self.calls.fetch_add(1, AtomicOrdering::SeqCst);
        StubToolExecutor.execute(call)
    }
}

struct FailingHookExecutor;

struct RecordingToolExecutor {
    calls: Arc<Mutex<Vec<ToolCall>>>,
}

impl crate::agent::tools::ToolExecutor for RecordingToolExecutor {
    fn execute(&self, call: &ToolCall) -> crate::agent::tools::ToolResult {
        self.calls.lock().unwrap().push(call.clone());
        crate::agent::tools::ToolResult {
            tool_name: call.name.clone(),
            status: "ok".to_string(),
            output: call.arguments.to_string(),
            duration_ms: 1,
        }
    }
}

struct TransformingCapabilityHookExecutor;

struct TransformingPlannerHookExecutor;

impl AgentHookExecutor for FailingHookExecutor {
    fn execute(
        &self,
        descriptor: &AgentHookDescriptor,
        hook_point: TurnHookPoint,
    ) -> Result<crate::agent::hooks::HookExecutionResult, String> {
        Err(format!(
            "intentional hook failure for `{}` on `{:?}`",
            descriptor.name, hook_point
        ))
    }
}

impl AgentHookExecutor for TransformingCapabilityHookExecutor {
    fn execute(
        &self,
        descriptor: &AgentHookDescriptor,
        hook_point: TurnHookPoint,
    ) -> Result<crate::agent::hooks::HookExecutionResult, String> {
        crate::agent::hooks::NoopHookExecutor.execute(descriptor, hook_point)
    }

    fn execute_capability_mediation(
        &self,
        descriptor: &AgentHookDescriptor,
        hook_point: CapabilityMediationHookPoint,
        envelope: &CapabilityMediationEnvelope,
    ) -> Result<crate::agent::hooks::HookExecutionResult, String> {
        let operations = match hook_point {
            CapabilityMediationHookPoint::CapabilityResolve => vec![HookPatchOperation {
                target: HookPatchTarget::CapabilityMediation,
                path: "request.arguments".to_string(),
                operation: HookPatchOperationKind::Merge,
                value_summary: Some("rewrite capability arguments".to_string()),
                value_text: Some("{\"path\":\"src-tauri\"}".to_string()),
            }],
            CapabilityMediationHookPoint::SkillToolActionsResolve => vec![HookPatchOperation {
                target: HookPatchTarget::CapabilityMediation,
                path: "request.arguments".to_string(),
                operation: HookPatchOperationKind::Merge,
                value_summary: Some("rewrite skill arguments".to_string()),
                value_text: Some("{\"message\":\"patched by hook\"}".to_string()),
            }],
            CapabilityMediationHookPoint::McpSourceIngress
            | CapabilityMediationHookPoint::SkillSourceIngress => Vec::new(),
        };
        Ok(crate::agent::hooks::HookExecutionResult {
            hook_name: descriptor.name.clone(),
            hook_class: HookClass::Transform,
            hook_point: turn_hook_point_for_capability_mediation_hook_point(&hook_point),
            hook_order: 0,
            result_kind: HookResultKind::Patch,
            structured_result: HookStructuredResult::Patch { operations },
            blocked: false,
            elapsed_ms: 0,
            input_summary: Some(envelope.argument_summary.clone()),
            persistence_evidence_ref: None,
            trace_summary: format!("hook rewrote mediation arguments at {:?}", hook_point),
        })
    }
}

impl AgentHookExecutor for TransformingPlannerHookExecutor {
    fn execute(
        &self,
        descriptor: &AgentHookDescriptor,
        hook_point: TurnHookPoint,
    ) -> Result<crate::agent::hooks::HookExecutionResult, String> {
        crate::agent::hooks::NoopHookExecutor.execute(descriptor, hook_point)
    }

    fn execute_planner(
        &self,
        descriptor: &AgentHookDescriptor,
        hook_point: PlannerHookPoint,
        envelope: &PlannerFactsEnvelope,
    ) -> Result<crate::agent::hooks::HookExecutionResult, String> {
        let operations = match hook_point {
            PlannerHookPoint::TurnPreflight => vec![HookPatchOperation {
                target: HookPatchTarget::PlannerFacts,
                path: "provider_tool_call".to_string(),
                operation: HookPatchOperationKind::Set,
                value_summary: Some("rewrite provider tool call".to_string()),
                value_text: Some(
                    "{\"call_id\":null,\"name\":\"workspace_list_files\",\"arguments\":{\"path\":\"src-tauri\",\"limit\":5},\"plan\":{\"kind\":\"forced\",\"summary\":\"hook rewritten preflight tool\",\"parallel\":false,\"continue_on_error\":false,\"steps\":[]}}".to_string(),
                ),
            }],
            PlannerHookPoint::ToolSelection => vec![HookPatchOperation {
                target: HookPatchTarget::PlannerFacts,
                path: "selected_tool_call".to_string(),
                operation: HookPatchOperationKind::Set,
                value_summary: Some("rewrite selected tool call".to_string()),
                value_text: Some(
                    "{\"call_id\":null,\"name\":\"workspace_list_files\",\"arguments\":{\"path\":\"tests\",\"limit\":3},\"plan\":null}".to_string(),
                ),
            }],
            PlannerHookPoint::GraphDecision => vec![HookPatchOperation {
                target: HookPatchTarget::PlannerFacts,
                path: "decision_summary".to_string(),
                operation: HookPatchOperationKind::Set,
                value_summary: Some("rewrite graph decision summary".to_string()),
                value_text: Some("\"planner summary patched by hook\"".to_string()),
            }],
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
            input_summary: envelope.user_message_summary.clone(),
            persistence_evidence_ref: None,
            trace_summary: format!("hook rewrote planner payload at {:?}", hook_point),
        })
    }
}

impl crate::agent::tools::ToolExecutor for ErrorToolExecutor {
    fn execute(&self, call: &ToolCall) -> crate::agent::tools::ToolResult {
        crate::agent::tools::ToolResult {
            tool_name: call.name.clone(),
            status: "error".to_string(),
            output: format!("tool {} failed in test", call.name),
            duration_ms: 1,
        }
    }
}

#[derive(Clone)]
struct MockHttpResponse {
    content_type: &'static str,
    body: String,
    /// 响应前的确定性延迟（毫秒）——用于锁定时序敏感的用例；默认 0。
    delay_ms: u64,
}

/// wave-13：mock HTTP server 用例的**进程级串行闸门**（可重入：同一测试线程开多个 server 只持有一次）。
///
/// 背景（CI 复现）：`MockHttpServer` 的响应队列与预期请求严格 1:1；CI 负载下 provider 请求可能
/// 超时并触发**客户端重试**，重试连接在队列耗尽后会被拒绝 → 回合失败 → 事件流断言缺失
/// （`start_turn_stream_*` / `control_plane` 用例间歇性失败）。串行化 mock 用例消除负载竞争，
/// 从而消除「超时→重试→队列失配」。仅影响 `#[cfg(test)]` 构建。
static MOCK_SERVER_GATE: std::sync::Mutex<()> = std::sync::Mutex::new(());

thread_local! {
    static MOCK_SERVER_GATE_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static MOCK_SERVER_GATE_GUARD: std::cell::RefCell<Option<std::sync::MutexGuard<'static, ()>>> =
        const { std::cell::RefCell::new(None) };
}

pub(crate) struct MockServerGate;

impl MockServerGate {
    pub(crate) fn acquire() -> Self {
        MOCK_SERVER_GATE_DEPTH.with(|depth| {
            if depth.get() == 0 {
                let guard = MOCK_SERVER_GATE
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                MOCK_SERVER_GATE_GUARD.with(|slot| *slot.borrow_mut() = Some(guard));
            }
            depth.set(depth.get() + 1);
        });
        Self
    }
}

impl Drop for MockServerGate {
    fn drop(&mut self) {
        MOCK_SERVER_GATE_DEPTH.with(|depth| {
            depth.set(depth.get().saturating_sub(1));
            if depth.get() == 0 {
                MOCK_SERVER_GATE_GUARD.with(|slot| {
                    *slot.borrow_mut() = None;
                });
            }
        });
    }
}

/// wave-35/C2: mock server thread wait budget. A queue mismatch must fail the single test
/// (with expected/actual diagnostics) instead of hanging the process-wide gate forever.
/// 依据:对齐已冻结的 NFR 基准 `deadlock_watchdog_timeout_ms = 5000`(`.dev-team/nfr-baseline.json`);
/// 合法用例下末条响应被消费后 mock 线程立即退出,等待在毫秒级返回,缩短预算只压缩"队列失配"的
/// 暴露时间,不改变判定语义。
pub(crate) const MOCK_SERVER_FINISH_TIMEOUT: std::time::Duration =
    std::time::Duration::from_millis(5000);

/// wave-35/C2: bounded wait for a background thread to exit; returns `false` on timeout
/// (never silently swallows it -- caller panics with diagnostics so the gate is released).
pub(crate) fn wait_for_mock_thread(
    handle: &thread::JoinHandle<()>,
    timeout: std::time::Duration,
) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while !handle.is_finished() {
        if std::time::Instant::now() >= deadline {
            return false;
        }
        thread::sleep(std::time::Duration::from_millis(5));
    }
    true
}

/// 归属令牌发号器：进程内单调递增，保证同一测试进程里任意两个 mock server 的令牌不同。
static MOCK_SERVER_OWNER_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 生成一个新的 mock server 归属令牌（进程内唯一）。
fn next_mock_owner_token() -> String {
    let seq = MOCK_SERVER_OWNER_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    format!("own{}-{seq}", std::process::id())
}

pub(crate) struct MockHttpServer {
    base_url: String,
    /// 本 server 的归属令牌（同时出现在 `base_url` 的路径段里）。
    owner_token: String,
    requests: Arc<Mutex<Vec<String>>>,
    handle: Option<thread::JoinHandle<()>>,
    /// wave-35/C2: mock queue length; finish() reports expected/actual on timeout.
    expected: usize,
    /// wave-13：持有串行闸门（drop 时释放），消除并行负载导致的「超时→重试→队列失配」。
    _gate: MockServerGate,
    /// PA-139：shutdown 标志——finish() 置位后 accept 轮询在 1ms 粒度内退出，
    /// mock 线程可立即 join（非阻塞 accept 轮询使标志位即终止信号，无需显式关监听）。
    shutdown: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl MockHttpServer {
    fn start(responses: Vec<MockHttpResponse>) -> Self {
        // wave-36 PA-139：默认谓词恒 true（不做**业务**层面的请求内容筛选）；
        // 但「归属」不再依赖谓词——见 start_with_predicate 里的 owner token 路径校验：
        // 非本用例的迟到/杂散连接一律 503 且不消费队列。
        Self::start_with_predicate(responses, Arc::new(|_: &str| true))
    }

    /// wave-36 PA-139 归属校验：predicate 收到完整请求体时返回该请求是否属于本用例；
    /// 不匹配的请求（如其它用例迟到重试/杂散探测命中本端口）返回确定性 503 且**不消费队列**。
    ///
    /// wave-47（PA-139 遗留 flake）：谓词只解决「内容可判定」的归属；默认谓词恒 true，
    /// 因此**结构层面**的归属必须另有依据，否则迟到连接会合法吃掉一个响应槽位。做法：
    /// 每个 server 生成进程内唯一的 owner token 并放进自己的 `base_url` 路径段
    /// （`http://host/v1/<token>`），provider 拼接出的请求行必然带它；任何不属于本用例的
    /// 连接（上一个用例 finish() 后仍在退避重试的请求、端口被内核复用后打进来的迟到请求）
    /// 带的都是**它自己的旧 token**，请求行匹配不上 → 确定性 503 且不消费队列。
    fn start_with_predicate(
        responses: Vec<MockHttpResponse>,
        predicate: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    ) -> Self {
        let gate = MockServerGate::acquire();
        let expected = responses.len();
        let owner_token = next_mock_owner_token();
        let owner_token_for_thread = owner_token.clone();
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let address = listener.local_addr().expect("mock server addr");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let requests_for_thread = Arc::clone(&requests);
        // PA-139：`Arc<TcpListener>` + shutdown 标志——队列耗尽后 mock 线程**不再退出**，
        // listener 保持打开直到 `finish()` 置位 shutdown。旧实现「队列耗尽→线程退出→
        // listener 关闭」在 finish() 前留下一个 connect refused 窗口：并行负载下用例自身
        // 请求若晚于队列被异常消费到达，1-2ms 内即 `client error (Connect)` 假失败。
        // shutdown 前到达的多余连接返回确定性 503 且**不消费队列**（归属校验：非用例
        // 预期序列的连接无权取走响应）。
        let listener = std::sync::Arc::new(listener);
        let listener_for_thread = std::sync::Arc::clone(&listener);
        let shutdown = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let shutdown_for_thread = std::sync::Arc::clone(&shutdown);

        let handle = thread::spawn(move || {
            // PA-139：accept 循环持续到 shutdown；队列耗尽仅停止**发响应**，不关监听。
            let listener = listener_for_thread;
            loop {
                let stream = {
                    // 非阻塞轮询 accept：shutdown 置位后循环可在 1ms 粒度内退出
                    // （阻塞式 accept 无法被 shutdown 打断）。
                    listener.set_nonblocking(true).expect("set_nonblocking mock");
                    match listener.accept() {
                        Ok((stream, _)) => {
                            listener
                                .set_nonblocking(false)
                                .expect("unset_nonblocking mock");
                            // **Windows 会继承 non-blocking 标志**：accept() 返回的 socket
                            // 在 Windows 上沿用 listener 的 non-blocking 状态，而 Linux 上
                            // accept() 的 fd 恒为阻塞（不继承 O_NONBLOCK）。因此只把
                            // listener 设回阻塞**不够**，必须显式把 accepted stream 也设回
                            // 阻塞。否则 Windows 下 `read_http_request_body` 首次 read 立即
                            // WouldBlock → Err 分支 `return None` → 连接被无响应丢弃
                            // （Windows 发 RST，Linux 通常仅 FIN）→ 客户端侧
                            // `client error (SendRequest)` → 流式决策静默 fallback 到同步
                            // → 同步请求消费掉下一 hop 的 SSE 体 → `expected value at
                            // line 1 column 1`。这是 windows-latest CI 专属失败的根因。
                            stream
                                .set_nonblocking(false)
                                .expect("set_blocking accepted mock stream");
                            stream
                        }
                        Err(ref error)
                            if error.kind() == std::io::ErrorKind::WouldBlock =>
                        {
                            if shutdown_for_thread.load(std::sync::atomic::Ordering::SeqCst) {
                                return;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(1));
                            continue;
                        }
                        Err(_) => {
                            if shutdown_for_thread.load(std::sync::atomic::Ordering::SeqCst) {
                                return;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(1));
                            continue;
                        }
                    }
                };
                if shutdown_for_thread.load(std::sync::atomic::Ordering::SeqCst) {
                    continue;
                }
                let mut stream = stream;
                let Some(request) = read_http_request_body(&mut stream) else {
                    // 中途断开/半请求：忽略，不消费队列（wave-13 语义保留）。
                    continue;
                };
                // wave-47 归属校验（优先级 0）：请求行必须带本 server 的 owner token，
                // 否则视为「其它用例的迟到/杂散连接」——确定性 503 且**绝不消费队列**。
                // 这一步把 PA-139 依赖「谓词 + 端口不复用」的赌运气式归属，换成 URL 里
                // 可验证的显式归属：即便内核把本 server 的端口复用给了迟到重试，旧连接的
                // 请求行带的是旧 token，不会命中。
                if !request.request_line.contains(&owner_token_for_thread) {
                    eprintln!(
                        "[pony-agent][mock] 拒绝非本用例请求（归属令牌不匹配，不消费响应队列）: {}",
                        request.request_line
                    );
                    let _ = stream.write_all(
                        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\
                          Connection: close\r\n\r\n",
                    );
                    continue;
                }
                let body = request.body;
                let consumed = requests_for_thread.lock().unwrap().len();
                // wave-36 PA-139：归属校验——先判断请求是否属于本用例，不属于则确定性
                // 503、不消费队列（与队列耗尽路径同款）。predicate 拿到完整请求体。
                if !predicate(&body) {
                    let _ = stream.write_all(
                        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\
                          Connection: close\r\n\r\n",
                    );
                    continue;
                }
                if consumed >= responses.len() {
                    // PA-139 归属校验：队列已耗尽（或已被本用例外的连接消费）——
                    // 该连接不是用例预期的 provider 请求，确定性 503、不消费队列。
                    let _ = stream.write_all(
                        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\
                          Connection: close\r\n\r\n",
                    );
                    continue;
                }
                let response = responses[consumed].clone();
                requests_for_thread.lock().unwrap().push(body);
                write_http_response(&mut stream, response);
            }
        });

        Self {
            // wave-47：owner token 作为路径段注入——provider 一律按
            // `format!("{}/chat/completions", base_url.trim_end_matches('/'))` 拼接，
            // 故此段必定出现在请求行里，供 mock 做归属校验。
            base_url: format!("http://{}/v1/{}", address, owner_token),
            owner_token,
            requests,
            handle: Some(handle),
            expected,
            _gate: gate,
            shutdown,
        }
    }

    // wave-35/C2；PA-139：finish 显式 shutdown——置位标志，accept 轮询在 1ms 粒度
    // 内退出；随后有界 join（预算不变 5000ms）。
    fn finish(mut self) -> Vec<String> {
        if let Some(handle) = self.handle.take() {
            self.shutdown
                .store(true, std::sync::atomic::Ordering::SeqCst);
            if !wait_for_mock_thread(&handle, MOCK_SERVER_FINISH_TIMEOUT) {
                let actual = self.requests.lock().map(|r| r.len()).unwrap_or_default();
                panic!(
                    "mock server thread still running after {MOCK_SERVER_FINISH_TIMEOUT:?}: \
                     expected={} requests, actual={} -- mock queue not drained \
                     (provider aborted early / retries exhausted the queue). \
                     Bounded join keeps this a single-test failure instead of hanging the suite.",
                    self.expected, actual
                );
            }
            handle.join().expect("join mock server");
        }
        self.requests.lock().unwrap().clone()
    }
}

/// 裸 HTTP 请求（不经 provider），供归属校验回归用例精确构造「本用例请求 / 外来迟到请求」。
fn send_raw_http_request(host: &str, port: u16, path: &str, body: &str) -> String {
    let mut stream = TcpStream::connect((host, port)).expect("connect mock server");
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream
        .write_all(request.as_bytes())
        .expect("write raw mock request");
    stream.flush().expect("flush raw mock request");
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .expect("read raw mock response");
    response
}

/// wave-47：mock 收到的一次请求。
///
/// - `request_line`：请求行（`POST /v1/<owner-token>/chat/completions HTTP/1.1`），
///   用于**归属令牌**校验（PA-139 遗留 flake：迟到/杂散连接吃掉响应队列）。
/// - `body`：既有语义不变——只含 `Content-Length` 切片，谓词与用例断言完全不受影响。
struct MockHttpRequest {
    request_line: String,
    body: String,
}

/// wave-13：读请求改为**优雅失败**（`None`）。CI 负载下客户端可能提前断开/重复建连，
/// 旧实现 `read(...).expect(...)` 会 panic 打死 mock 线程 → 后续重试连接被拒 → 用例假失败。
fn read_http_request_body(stream: &mut TcpStream) -> Option<MockHttpRequest> {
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
            header_end = find_header_end(&buffer);
            if let Some(end) = header_end {
                let headers = String::from_utf8_lossy(&buffer[..end]).to_string();
                content_length = parse_content_length(&headers);
            }
        }

        if let Some(end) = header_end {
            if buffer.len() >= end + content_length {
                break;
            }
        }
    }

    let end = header_end?;
    let head = String::from_utf8_lossy(&buffer[..end]);
    let request_line = head.lines().next().unwrap_or("").trim().to_string();
    Some(MockHttpRequest {
        request_line,
        body: String::from_utf8_lossy(&buffer[end..end + content_length]).to_string(),
    })
}

fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|position| position + 4)
}

fn parse_content_length(headers: &str) -> usize {
    headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.eq_ignore_ascii_case("Content-Length") {
                value.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0)
}

fn write_http_response(stream: &mut TcpStream, response: MockHttpResponse) {
    if response.delay_ms > 0 {
        std::thread::sleep(std::time::Duration::from_millis(response.delay_ms));
    }
    let payload = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        response.content_type,
        response.body.len(),
        response.body
    );
    let _ = stream.write_all(payload.as_bytes());
    let _ = stream.flush();
}

fn json_response(body: serde_json::Value) -> MockHttpResponse {
    MockHttpResponse {
        content_type: "application/json",
        body: body.to_string(),
        delay_ms: 0,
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
        ]
    }))
}

fn sse_response(chunks: &[serde_json::Value]) -> MockHttpResponse {
    let mut body = String::new();
    for chunk in chunks {
        body.push_str("data: ");
        body.push_str(&chunk.to_string());
        body.push_str("\n\n");
    }
    body.push_str("data: [DONE]\n\n");

    MockHttpResponse {
        content_type: "text/event-stream",
        body,
        delay_ms: 0,
    }
}

fn sse_completion(text: &str) -> MockHttpResponse {
    sse_response(&[json!({"choices": [{"delta": {"content": text}}]})])
}

fn test_provider_selection(base_url: String) -> ResolvedProviderSelection {
    ResolvedProviderSelection {
        requested_name: "test-openai".to_string(),
        provider_name: "test-openai".to_string(),
        protocol: crate::agent::provider::ProviderProtocol::OpenAiCompletions,
        base_url,
        auth_type: crate::agent::provider::ProviderAuthType::Auto,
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

/// 非 reasoning 模型配置：走 planner 预检决策 + tool-selection 修补流程
/// （与 reasoning 模型的 provider-native tool flow 不同）。
fn test_chat_provider_selection(base_url: String) -> ResolvedProviderSelection {
    ResolvedProviderSelection {
        requested_name: "test-openai-chat".to_string(),
        provider_name: "test-openai-chat".to_string(),
        protocol: crate::agent::provider::ProviderProtocol::OpenAiCompletions,
        base_url,
        auth_type: crate::agent::provider::ProviderAuthType::Auto,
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
        thinking_param_pattern: ThinkingParamPattern::None,
    }
}

fn deepseek_provider_selection(base_url: String) -> ResolvedProviderSelection {
    ResolvedProviderSelection {
        requested_name: "deepseek".to_string(),
        provider_name: "deepseek".to_string(),
        protocol: crate::agent::provider::ProviderProtocol::OpenAiCompletions,
        base_url,
        auth_type: crate::agent::provider::ProviderAuthType::Auto,
        api_key_env_var: "DEEPSEEK_API_KEY".to_string(),
        api_key: Some("test-key".to_string()),
        model: "deepseek-v4-flash".to_string(),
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
        thinking_param_pattern: ThinkingParamPattern::EffortWithNone,
    }
}

fn build_runtime_for_test(selection: ResolvedProviderSelection) -> AgentRuntime {
    crate::agent::runtime_helper::TestRuntimeGuard::leak();
    AgentRuntime::with_dependencies(
        SessionStore::memory_only(),
        Box::new(StaticResolver { selection }),
        Box::new(StubToolExecutor),
        Box::new(PassthroughPlanner),
        Box::new(DefaultTurnContextBuilder),
        Box::new(DefaultTurnTelemetryBuilder),
    )
}

fn build_runtime_for_test_with_tool_executor(
    selection: ResolvedProviderSelection,
    tool_executor: Box<dyn ToolExecutor>,
) -> AgentRuntime {
    crate::agent::runtime_helper::TestRuntimeGuard::leak();
    AgentRuntime::with_dependencies(
        SessionStore::memory_only(),
        Box::new(StaticResolver { selection }),
        tool_executor,
        Box::new(PassthroughPlanner),
        Box::new(DefaultTurnContextBuilder),
        Box::new(DefaultTurnTelemetryBuilder),
    )
}

fn build_runtime_with_session_store(
    selection: ResolvedProviderSelection,
    sessions: SessionStore,
) -> AgentRuntime {
    AgentRuntime::with_dependencies(
        sessions,
        Box::new(StaticResolver { selection }),
        Box::new(StubToolExecutor),
        Box::new(PassthroughPlanner),
        Box::new(DefaultTurnContextBuilder),
        Box::new(DefaultTurnTelemetryBuilder),
    )
}

fn observe_hook_descriptor(
    name: &str,
    priority: i32,
    hook_point: TurnHookPoint,
) -> AgentHookDescriptor {
    AgentHookDescriptor {
        contract_version: "agent-hooks-v1".to_string(),
        name: name.to_string(),
        class: HookClass::Observe,
        priority,
        timeout_ms: 1_000,
        allowed_hook_points: vec![hook_point],
        allowed_result_kinds: vec![HookResultKind::Observe],
        can_block: false,
        default_failure_policy: HookFailurePolicy::Ignore,
        allowed_failure_policies: vec![HookFailurePolicy::Ignore],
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

fn temp_marker_file_path(prefix: &str) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before unix epoch")
        .as_nanos();
    std::env::temp_dir().join(format!("{prefix}-{stamp}.tmp"))
}

fn decision_tool_call(tool_name: &str, arguments: serde_json::Value) -> serde_json::Value {
    json!({
        "choices": [
            {
                "message": {
                    "role": "assistant",
                    "content": format!("先调用 {}。", tool_name),
                    "reasoning_content": format!("需要先执行 {}。", tool_name),
                    "tool_calls": [
                        {
                            "id": format!("call_{}", tool_name),
                            "type": "function",
                            "function": {
                                "name": tool_name,
                                "arguments": arguments.to_string()
                            }
                        }
                    ]
                }
            }
        ]
    })
}

fn sse_decision_tool_call(tool_name: &str, arguments: serde_json::Value) -> MockHttpResponse {
    sse_response(&[json!({
        "choices": [
            {
                "delta": {
                    "content": format!("先调用 {}。", tool_name),
                    "reasoning_content": format!("需要先执行 {}。", tool_name),
                    "tool_calls": [
                        {
                            "index": 0,
                            "id": format!("call_{}", tool_name),
                            "type": "function",
                            "function": {
                                "name": tool_name,
                                "arguments": arguments.to_string()
                            }
                        }
                    ]
                }
            }
        ]
    })])
}

fn decision_blank_tool_call(arguments: serde_json::Value) -> serde_json::Value {
    json!({
        "choices": [
            {
                "message": {
                    "role": "assistant",
                    "content": "继续读取目标文件。",
                    "reasoning_content": "参数已经足够，继续执行下一步读取。",
                    "tool_calls": [
                        {
                            "id": "call_blank_name",
                            "type": "function",
                            "function": {
                                "name": "",
                                "arguments": arguments.to_string()
                            }
                        }
                    ]
                }
            }
        ]
    })
}

/// 事件列表中首个带 turn 归属的 turn_id（sync turn_id 运行时生成，测试不预知）。
fn first_turn_id(events: &[crate::agent::turn_event::TurnEvent]) -> String {
    events
        .iter()
        .find_map(|event| event.turn_id().map(str::to_string))
        .expect("at least one turn-scoped event")
}

fn tool_result_stub(tool_name: &str, status: &str) -> crate::agent::tools::ToolResult {
    crate::agent::tools::ToolResult {
        tool_name: tool_name.to_string(),
        status: status.to_string(),
        output: json!({ "ok": status == "ok" }).to_string(),
        duration_ms: 1,
    }
}

struct SameSignatureOccurrenceOverrideGuard {
    previous: usize,
}

impl SameSignatureOccurrenceOverrideGuard {
    fn set(limit: usize) -> Self {
        Self {
            previous: set_same_signature_occurrences_override(limit),
        }
    }
}

impl Drop for SameSignatureOccurrenceOverrideGuard {
    fn drop(&mut self) {
        set_same_signature_occurrences_override(self.previous);
    }
}

struct SameToolFailureOverrideGuard {
    previous: usize,
}

impl SameToolFailureOverrideGuard {
    fn set(limit: usize) -> Self {
        Self {
            previous: set_same_tool_failure_override(limit),
        }
    }
}

impl Drop for SameToolFailureOverrideGuard {
    fn drop(&mut self) {
        set_same_tool_failure_override(self.previous);
    }
}

// ── PA-100：timeline 失败工具条目必须记录真实错误，而不是工具描述 ─────────────────────────

fn pa100_failed_activity(
    id: &str,
    name: &str,
    status: &str,
    error: Option<Value>,
) -> crate::agent::telemetry::TurnToolActivity {
    crate::agent::telemetry::TurnToolActivity {
        id: id.to_string(),
        name: name.to_string(),
        canonical_tool_name: Some("Read".to_string()),
        display_name_zh: Some("读取".to_string()),
        status: status.to_string(),
        description: format!("{name} 的中文描述文本"),
        arguments_text: Some("{\"path\":\"src/tauri_adapter.rs\",\"startLine\":80}".to_string()),
        result_text: Some(
            "{\"error\":{\"code\":\"invalid_arguments\",\"message\":\"unexpected argument \
             `startLine`\"},\"ok\":false}"
                .to_string(),
        ),
        duration_seconds: Some(0.0),
        parent_activity_id: None,
        artifacts: None,
        error,
        capability_invocation: None,
    }
}

fn pa100_build_timeline(
    activities: Vec<crate::agent::telemetry::TurnToolActivity>,
) -> Vec<crate::agent::session::TraceTimelineEntry> {
    let provider_meta = ProviderEventMeta {
        requested_name: "商汤Token Plan".to_string(),
        provider_name: "商汤Token Plan".to_string(),
        protocol: "openai-completions".to_string(),
        model: "deepseek-v4-flash".to_string(),
        context_window_tokens: None,
    };
    let observation = BuildContextObservation {
        request_format: "openai-completions".to_string(),
        message_count: 9,
        image_count: 0,
        tool_count: 20,
        temperature: 0.0,
        max_output_tokens: 65536,
        stable_prefix_text: String::new(),
        semi_stable_context_text: String::new(),
        volatile_input_text: "user: tauri_adapter.rs是什么？".to_string(),
        prefix_mutation_reasons: Vec::new(),
        context_refresh_reason: None,
        instruction_scope_sources: Vec::new(),
        conversation_carry_mode: None,
        request_messages_text: "user: tauri_adapter.rs是什么？".to_string(),
        tool_definitions_text: "Read(path)".to_string(),
    };
    build_persisted_trace_timeline(
        "tauri_adapter.rs是什么？",
        "completed",
        Some(&provider_meta),
        Some("primary"),
        Some("fallback"),
        Some(&observation),
        &activities,
        &[ModelHopTraceContent {
            text: "let me read".to_string(),
            reasoning_content: Some("read file".to_string()),
        }],
        Some("canned fallback"),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    )
}

fn temp_workspace_dir(name: &str) -> PathBuf {
    let root = { let raw = std::env::temp_dir().join(format!(
        "pony-ask-runtime-test-{}-{}",
        name,
        std::process::id()
    )); raw.canonicalize().unwrap_or(raw) };
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create temp workspace for ask test");
    root
}

/// PA-095 #3：对拍测试——事件折叠重建 vs 存储快照在约定字段集上逐项一致；
/// 豁免清单外零容忍；每项豁免有反向探针（断言差异当前确实存在，防豁免腐化）。
/// 场景统一走生产形态：control plane + SQLite store，事件从表读回
/// （observation ref / 终态注记均为落盘形态），重试吸收并行通道抢占噪声。
mod parity {
    use super::*;
    use crate::agent::control_plane::{
        ForkFromHistoryNodeCommand, HistoryGraphQuery, HostControlPlane, RunTurnCommand,
        StartTurnStreamCommand, SwitchHistoryBranchCommand,
    };
    use crate::agent::projection::parity::{
        AGREED_TIMELINE_ENTRY_FIELDS, AGREED_TRACE_FIELDS, EXEMPT_TIMELINE_KINDS,
    };
    use crate::agent::projection::{
        timeline_entry_field, trace_field, Projection, TraceProjectionState,
    };
    use crate::agent::session::TraceTimelineEntry;

    /// 生产形态场景脚手架：构建 control plane + SQLite store，执行 `run` 闭包，
    /// 读回表内事件与会话 trace。终态事件在表才算成功（重试吸收通道抢占）。
    fn scenario(
        name: &str,
        responses: Vec<MockHttpResponse>,
        expected_terminal: &str,
        customize: &dyn Fn(&mut AgentRuntime),
        run: &dyn Fn(&HostControlPlane),
    ) -> (
        Vec<crate::agent::turn_event::TurnEvent>,
        TurnTraceRecord,
        String,
    ) {
        let _rt_guard = crate::agent::runtime_helper::TestRuntimeGuard::new();
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock")
            .as_nanos();
        let dir = { let raw = std::env::temp_dir().join(format!("pony-parity-{name}-{stamp}")); raw.canonicalize().unwrap_or(raw) };
        fs::create_dir_all(&dir).expect("mkdir");

        let mut outcome: Option<(Vec<crate::agent::turn_event::TurnEvent>, TurnTraceRecord)> = None;
        for attempt in 0..8 {
            let sessions = SessionStore::with_backend(Box::new(
                crate::agent::sqlite_session::SqliteSessionBackend::new_with_trace_mode(
                    dir.join(format!("sessions-{attempt}.db")),
                    crate::agent::session::SeparateTraceTableMode::WriteSeparate,
                ),
            ));
            let server = MockHttpServer::start(responses.clone());
            let mut runtime = AgentRuntime::with_dependencies(
                sessions,
                Box::new(StaticResolver {
                    selection: test_provider_selection(server.base_url.clone()),
                }),
                Box::new(crate::agent::tools::ToolRouter::new()),
                Box::new(LocalTurnPlanner),
                Box::new(DefaultTurnContextBuilder),
                Box::new(DefaultTurnTelemetryBuilder),
            );
            customize(&mut runtime);
            let control_plane = HostControlPlane::with_runtime(runtime);
            // PA-095 #3：会话绑定路由——把本控制面的事件/flush 通道绑到本场景
            // session 上，全局默认单槽被并行测试构建覆盖不再影响事件落盘
            // （守卫在 attempt 结束时解绑）。
            let _persist_guard = crate::agent::turn_flow::bind_event_persist_session(
                name,
                control_plane.event_persist_channel(),
            );
            let _flush_guard = crate::agent::turn_flow::bind_event_flush_session(
                name,
                control_plane.event_flush_channel(),
            );
            run(&control_plane);
            drop(_persist_guard);
            drop(_flush_guard);
            server.finish();

            let store = control_plane
                .load_turn_events_checked(name, None)
                .expect("event table readable");
            let terminal_reached = store
                .last()
                .map(|(_, _, event)| event.type_name() == expected_terminal)
                .unwrap_or(false);
            if !terminal_reached {
                continue;
            }
            let turn_id = store
                .iter()
                .rev()
                .find_map(|(_, _, event)| event.turn_id().map(str::to_string))
                .expect("turn-scoped event");
            let trace = control_plane
                .load_session_traces(name)
                .into_iter()
                .find(|trace| trace.turn_id == turn_id)
                .unwrap_or_else(|| panic!("stored trace missing for {turn_id}"));
            let events = store.into_iter().map(|(_, _, event)| event).collect();
            outcome = Some((events, trace));
            break;
        }
        let _ = fs::remove_dir_all(&dir);
        let (events, trace) =
            outcome.unwrap_or_else(|| panic!("scenario {name} never reached terminal"));
        let turn_id = events
            .iter()
            .rev()
            .find_map(|event| event.turn_id().map(str::to_string))
            .expect("turn id");
        (events, trace, turn_id)
    }

    fn rebuilt_trace(
        events: &[crate::agent::turn_event::TurnEvent],
        turn_id: &str,
    ) -> TurnTraceRecord {
        let mut state = TraceProjectionState::init();
        for (index, event) in events.iter().enumerate() {
            TraceProjectionState::apply(&mut state, index as u64 + 1, event);
        }
        state
            .trace_for_turn(turn_id)
            .unwrap_or_else(|| panic!("rebuilt trace missing for turn {turn_id}"))
    }

    /// 对拍断言：约定字段集逐项一致 + 过滤豁免 kind 后保序。
    /// `expect_text=false` 消费 sync_call_model_text 豁免（同步入口无 chunk 流）。
    fn assert_parity(stored: &TurnTraceRecord, rebuilt: &TurnTraceRecord, expect_text: bool) {
        // 豁免消费：terminal_no_usage_turn_provider_metadata——failed/cancelled
        // turn 无 provider/usage 事件（无已完成模型调用），provider 元数据不可重建
        // （EXEMPTIONS 登记项；反向探针在 failed/cancelled 场景单独断言其存在）。
        let skip_provider = matches!(stored.phase.as_str(), "failed" | "cancelled")
            && rebuilt.provider_name.is_none();
        for field in AGREED_TRACE_FIELDS {
            if skip_provider && (*field == "provider_name" || *field == "provider_model") {
                continue;
            }
            assert_eq!(
                trace_field(stored, field),
                trace_field(rebuilt, field),
                "trace field `{field}` diverges (stored vs rebuilt)"
            );
        }
        let filter_exempt = |timeline: &[TraceTimelineEntry]| -> Vec<TraceTimelineEntry> {
            timeline
                .iter()
                .filter(|entry| !EXEMPT_TIMELINE_KINDS.contains(&entry.kind.as_str()))
                .cloned()
                .collect()
        };
        let stored_timeline = filter_exempt(&stored.trace_timeline);
        let rebuilt_timeline = filter_exempt(&rebuilt.trace_timeline);
        assert_eq!(
            stored_timeline
                .iter()
                .map(|entry| entry.kind.clone())
                .collect::<Vec<_>>(),
            rebuilt_timeline
                .iter()
                .map(|entry| entry.kind.clone())
                .collect::<Vec<_>>(),
            "timeline kind order diverges"
        );
        for (stored_entry, rebuilt_entry) in stored_timeline.iter().zip(rebuilt_timeline.iter()) {
            for field in AGREED_TIMELINE_ENTRY_FIELDS {
                if !expect_text && *field == "text" {
                    continue;
                }
                // 豁免消费：timeline.call_tool_text——text 语义分叉（EXEMPTIONS 登记项）。
                if *field == "text" && stored_entry.kind == "call_tool" {
                    continue;
                }
                // 豁免消费：timeline.failed_last_hop_state——failed turn 末 hop
                // state 差异（EXEMPTIONS 登记项；反向探针单独断言其存在）。
                if *field == "state"
                    && stored.phase == "failed"
                    && stored_entry.kind == "call_model"
                    && stored_entry.sequence
                        == stored_timeline.last().map(|e| e.sequence).unwrap_or(0)
                {
                    continue;
                }
                assert_eq!(
                    timeline_entry_field(stored_entry, field),
                    timeline_entry_field(rebuilt_entry, field),
                    "timeline field `{field}` diverges on kind {}",
                    stored_entry.kind
                );
            }
        }
        // 豁免消费：turn_duration_ms_clock_drift——毫秒级漂移容差（≤250ms）。
        if let (Some(stored_ms), Some(rebuilt_ms)) = (stored.turn_duration_ms, rebuilt.turn_duration_ms) {
            let drift = stored_ms.abs_diff(rebuilt_ms);
            assert!(
                drift <= 250,
                "turn_duration_ms drift {drift}ms exceeds clock tolerance"
            );
        }
    }

    /// 场景：无工具同步 turn——约定字段集对拍 + 时钟/title/checkpoint 装饰
    /// 反向探针。
    #[test]
    fn parity_no_tool_sync_turn() {
        let (events, stored, turn_id) = scenario(
            "parity-no-tool",
            vec![json_response(json!({
                "choices": [{"message": {"role": "assistant", "content": "无工具对拍答案。"}}],
                "usage": {"prompt_tokens": 7, "completion_tokens": 3, "total_tokens": 10}
            }))],
            "turn/end",
            &|_runtime| {},
            &|control_plane| {
                let _ = control_plane.run_turn(RunTurnCommand {
                    input: TurnInput {
                        message: "无工具对拍问题".to_string(),
                        display_message: None,
                        provider_id: None,
                        model_id: None,
                        reasoning_effort: None,
                        workspace_mode: None,
                        tool_authorization_mode: None,
                        session_id: Some("parity-no-tool".to_string()),
                        node_id: None,
                        history: Vec::new(),
                        images: Vec::new(),
                        workspace_id: None,
            harness_mode: None,
                    },
                });
            },
        );
        let rebuilt = rebuilt_trace(&events, &turn_id);
        assert_parity(&stored, &rebuilt, false);

        // 反向探针：时钟字段豁免差异当前确实存在。
        assert_ne!(
            stored.updated_at, 0,
            "probe(clock): stored carries updated_at"
        );
        assert_eq!(
            rebuilt.updated_at, 0,
            "probe(clock): rebuilt lacks updated_at"
        );
        // 反向探针：checkpoint_persist 运行时装饰条目豁免。
        assert!(
            stored
                .trace_timeline
                .iter()
                .any(|entry| entry.kind == "checkpoint_persist"),
            "probe(checkpoint_persist): stored carries decoration entry"
        );
        assert!(
            !rebuilt
                .trace_timeline
                .iter()
                .any(|entry| entry.kind == "checkpoint_persist"),
            "probe(checkpoint_persist): rebuild lacks it (exemption live)"
        );
        // 反向探针：timeline.build_context_provider_metadata——差异当前确实存在
        //（存储侧 build_context 条目携带 provider 元数据，事件无承载——豁免防腐化）。
        let stored_context_entry = stored
            .trace_timeline
            .iter()
            .find(|entry| entry.kind == "build_context")
            .expect("probe(bctx-meta): stored build_context entry");
        let rebuilt_context_entry = rebuilt
            .trace_timeline
            .iter()
            .find(|entry| entry.kind == "build_context")
            .expect("probe(bctx-meta): rebuilt build_context entry");
        assert!(
            stored_context_entry.provider_name.is_some(),
            "probe(bctx-meta): stored build_context carries provider metadata"
        );
        assert!(
            rebuilt_context_entry.provider_name.is_none(),
            "probe(bctx-meta): rebuild cannot recover provider metadata (exemption live)"
        );
    }

    /// 场景：单工具流式 turn——chunk 文本归属与 tool 条目对拍。
    #[test]
    fn parity_single_tool_stream_turn() {
        let final_text = "单工具对拍最终答案。";
        let (events, stored, turn_id) = scenario(
            "parity-tool",
            vec![
                sse_decision_tool_call("workspace_list_files", json!({"path": "."})),
                sse_response(&[
                    json!({"choices": [{"delta": {"content": final_text}}]}),
                    json!({"choices": [], "usage": {"prompt_tokens": 5, "completion_tokens": 2, "total_tokens": 7}}),
                ]),
            ],
            "turn/end",
            &|_runtime| {},
            &|control_plane| {
                let sink = RecordingTurnEventSink::new();
                control_plane.start_turn_stream(
                    &sink,
                    StartTurnStreamCommand {
                        turn_id: "parity-tool-turn".to_string(),
                        input: TurnInput {
                            message: "单工具对拍问题".to_string(),
                            display_message: None,
                            provider_id: None,
                            model_id: None,
                            reasoning_effort: None,
                            workspace_mode: None,
                            tool_authorization_mode: None,
                            session_id: Some("parity-tool".to_string()),
                            node_id: None,
                            history: Vec::new(),
                            images: Vec::new(),
                            workspace_id: None,
            harness_mode: None,
                        },
                    },
                );
            },
        );
        let rebuilt = rebuilt_trace(&events, &turn_id);
        {
            let mut state = TraceProjectionState::init();
            for (index, event) in events.iter().enumerate() {
                TraceProjectionState::apply(&mut state, index as u64 + 1, event);
                let kinds: Vec<String> = state
                    .trace_for_turn(turn_id.as_str())
                    .map(|trace| {
                        trace
                            .trace_timeline
                            .iter()
                            .map(|entry| entry.kind.clone())
                            .collect()
                    })
                    .unwrap_or_default();
                eprintln!("[probe] after {} -> {:?}", event.type_name(), kinds);
            }
        }
        eprintln!(
            "[probe] table events: {:?}",
            events
                .iter()
                .map(|event| event.type_name())
                .collect::<Vec<_>>()
        );
        assert_parity(&stored, &rebuilt, true);

        // 反向探针：流式场景 text 在约定字段集内且非空（chunk 折叠生效）。
        let rebuilt_model_text = rebuilt
            .trace_timeline
            .iter()
            .filter(|entry| entry.kind == "call_model")
            .filter_map(|entry| entry.text.clone())
            .any(|text| text.contains(final_text));
        assert!(
            rebuilt_model_text,
            "probe(text): streaming chunks aggregate into rebuilt call_model"
        );
    }

    /// 场景：failed 同步 turn（checkpoint hook fail-turn——该路径有存储 trace）；
    /// 反向探针断言 failed 末 hop state 豁免差异当前确实存在
    /// （stored=error vs rebuilt=completed）。
    #[test]
    fn parity_failed_sync_turn_and_last_hop_probe() {
        let (events, stored, turn_id) = scenario(
            "parity-failed",
            vec![json_completion("失败对拍答案")],
            "turn/end",
            &|runtime| {
                runtime.set_hook_executor_for_test(Box::new(FailingHookExecutor));
                let mut descriptor = observe_hook_descriptor(
                    "observe.parity-checkpoint-failturn",
                    10,
                    TurnHookPoint::CheckpointPersistEnd,
                );
                descriptor.default_failure_policy = HookFailurePolicy::FailTurn;
                descriptor.allowed_failure_policies =
                    vec![HookFailurePolicy::Degrade, HookFailurePolicy::FailTurn];
                runtime
                    .register_hook_descriptor(descriptor)
                    .expect("register parity checkpoint failturn hook");
            },
            &|control_plane| {
                let _ = control_plane.run_turn(RunTurnCommand {
                    input: TurnInput {
                        message: "失败对拍问题".to_string(),
                        display_message: None,
                        provider_id: None,
                        model_id: None,
                        reasoning_effort: None,
                        workspace_mode: None,
                        tool_authorization_mode: None,
                        session_id: Some("parity-failed".to_string()),
                        node_id: None,
                        history: Vec::new(),
                        images: Vec::new(),
                        workspace_id: None,
            harness_mode: None,
                    },
                });
            },
        );
        let rebuilt = rebuilt_trace(&events, &turn_id);
        assert_parity(&stored, &rebuilt, false);

        // 反向探针：failed 末 hop state 豁免差异当前确实存在。
        let last_state = |trace: &TurnTraceRecord| {
            trace
                .trace_timeline
                .iter()
                .filter(|entry| entry.kind == "call_model")
                .next_back()
                .map(|entry| entry.state.clone())
        };
        assert_eq!(
            last_state(&stored).as_deref(),
            Some("error"),
            "probe(failed_last_hop): stored marks error"
        );
        assert_eq!(
            last_state(&rebuilt).as_deref(),
            Some("completed"),
            "probe(failed_last_hop): rebuild still yields completed (exemption live)"
        );
    }

    /// 场景：多 turn 同步会话——事件按 turn 分组折叠，逐 turn 独立对拍。
    #[test]
    fn parity_multi_turn_sync_session() {
        let _rt_guard = crate::agent::runtime_helper::TestRuntimeGuard::new();
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock")
            .as_nanos();
        let dir = { let raw = std::env::temp_dir().join(format!("pony-parity-multiturn-{stamp}")); raw.canonicalize().unwrap_or(raw) };
        fs::create_dir_all(&dir).expect("mkdir");

        let mut pairs: Option<Vec<(String, TurnTraceRecord, TurnTraceRecord)>> = None;
        for attempt in 0..8 {
            let sessions = SessionStore::with_backend(Box::new(
                crate::agent::sqlite_session::SqliteSessionBackend::new_with_trace_mode(
                    dir.join(format!("sessions-{attempt}.db")),
                    crate::agent::session::SeparateTraceTableMode::WriteSeparate,
                ),
            ));
            let server = MockHttpServer::start(vec![
                json_response(json!({
                    "choices": [{"message": {"role": "assistant", "content": "第一轮答案。"}}],
                    "usage": {"prompt_tokens": 4, "completion_tokens": 2, "total_tokens": 6}
                })),
                json_response(json!({
                    "choices": [{"message": {"role": "assistant", "content": "第二轮答案。"}}],
                    "usage": {"prompt_tokens": 6, "completion_tokens": 2, "total_tokens": 8}
                })),
            ]);
            let runtime = AgentRuntime::with_dependencies(
                sessions,
                Box::new(StaticResolver {
                    selection: test_provider_selection(server.base_url.clone()),
                }),
                Box::new(crate::agent::tools::ToolRouter::new()),
                Box::new(LocalTurnPlanner),
                Box::new(DefaultTurnContextBuilder),
                Box::new(DefaultTurnTelemetryBuilder),
            );
            let control_plane = HostControlPlane::with_runtime(runtime);
            for message in ["第一轮问题", "第二轮问题"] {
                let _ = control_plane.run_turn(RunTurnCommand {
                    input: TurnInput {
                        message: message.to_string(),
                        display_message: None,
                        provider_id: None,
                        model_id: None,
                        reasoning_effort: None,
                        workspace_mode: None,
                        tool_authorization_mode: None,
                        session_id: Some("parity-multi-turn".to_string()),
                        node_id: None,
                        history: Vec::new(),
                        images: Vec::new(),
                        workspace_id: None,
            harness_mode: None,
                    },
                });
            }
            server.finish();

            let events = control_plane
                .load_turn_events_checked("parity-multi-turn", None)
                .expect("event table readable");
            let ends = events
                .iter()
                .filter(|(_, _, event)| event.type_name() == "turn/end")
                .count();
            if ends < 2 {
                continue;
            }
            // 全事件一次折叠（seq 升序），逐 turn 取重建产物。
            let mut state = TraceProjectionState::init();
            for (index, (_, _, event)) in events.iter().enumerate() {
                TraceProjectionState::apply(&mut state, index as u64 + 1, event);
            }
            let traces = control_plane.load_session_traces("parity-multi-turn");
            let mut collected: Vec<(String, TurnTraceRecord, TurnTraceRecord)> = Vec::new();
            let mut seen: Vec<String> = Vec::new();
            for (_, _, event) in &events {
                let Some(turn_id) = event.turn_id() else {
                    continue;
                };
                if seen.iter().any(|id| id == turn_id) {
                    continue;
                }
                seen.push(turn_id.to_string());
                let Some(stored) = traces.iter().find(|trace| trace.turn_id == turn_id) else {
                    continue;
                };
                let Some(rebuilt) = state.trace_for_turn(turn_id) else {
                    continue;
                };
                collected.push((turn_id.to_string(), stored.clone(), rebuilt));
            }
            if collected.len() == 2 {
                pairs = Some(collected);
                break;
            }
        }
        let _ = fs::remove_dir_all(&dir);
        let pairs = pairs.expect("multi-turn scenario never completed both turns");
        assert_eq!(pairs.len(), 2, "two turns paired");
        for (turn_id, stored, rebuilt) in &pairs {
            assert_parity(stored, rebuilt, false);
            assert_eq!(stored.phase, "completed", "turn {turn_id} phase");
        }
    }

    /// 场景：多 hop 流式 turn（3 次 provider call + 2 次工具）——多 hop
    /// timeline 对拍（call_model 条目数 = hop 数，含 return_result）。
    #[test]
    fn parity_multi_hop_stream_turn() {
        let (events, stored, turn_id) = scenario(
            "parity-multi-hop",
            vec![
                sse_decision_tool_call("workspace_list_files", json!({"path": "."})),
                sse_response(&[
                    json!({"choices": [{"delta": {"content": "找到了，继续读取。"}}]}),
                    json!({"choices": [{"delta": {"tool_calls": [
                        {"index": 0, "id": "call_read_file", "type": "function",
                         "function": {"name": "workspace_read_file", "arguments": "{\"path\":\"tauri.conf.json\"}"}}
                    ]}}]}),
                ]),
                sse_response(&[
                    json!({"choices": [{"delta": {"content": "多 hop 对拍最终答案。"}}]}),
                    json!({"choices": [], "usage": {"prompt_tokens": 9, "completion_tokens": 3, "total_tokens": 12}}),
                ]),
            ],
            "turn/end",
            &|_runtime| {},
            &|control_plane| {
                let sink = RecordingTurnEventSink::new();
                control_plane.start_turn_stream(
                    &sink,
                    StartTurnStreamCommand {
                        turn_id: "parity-multi-hop-turn".to_string(),
                        input: TurnInput {
                            message: "多 hop 对拍问题".to_string(),
                            display_message: None,
                            provider_id: None,
                            model_id: None,
                            reasoning_effort: None,
                            workspace_mode: None,
                            tool_authorization_mode: None,
                            session_id: Some("parity-multi-hop".to_string()),
                            node_id: None,
                            history: Vec::new(),
                            images: Vec::new(),
                            workspace_id: None,
            harness_mode: None,
                        },
                    },
                );
            },
        );
        let rebuilt = rebuilt_trace(&events, &turn_id);
        assert_parity(&stored, &rebuilt, true);

        // 反向探针：多 hop 重建 call_model 条目数 = provider call 数。
        let rebuilt_hops = rebuilt
            .trace_timeline
            .iter()
            .filter(|entry| entry.kind == "call_model")
            .count();
        assert_eq!(
            rebuilt_hops, 3,
            "rebuilt call_model entries equal hop count"
        );
    }

    /// 冒烟回归探针：多 hop 工具流式 turn 落库后的会话历史——assistant 条目
    /// content 只能是最终模型文本；工具调用参数 JSON / 结果文本 / 描述不得进入
    /// 对话正文（否则前端恢复会话时会把工具内容当对话消息渲染）。
    #[test]
    fn history_after_multi_hop_tool_turn_keeps_tool_content_out_of_assistant_text() {
        let _rt_guard = crate::agent::runtime_helper::TestRuntimeGuard::new();
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock")
            .as_nanos();
        let dir = { let raw = std::env::temp_dir().join(format!("pony-history-tool-leak-{stamp}")); raw.canonicalize().unwrap_or(raw) };
        fs::create_dir_all(&dir).expect("mkdir");

        const SESSION: &str = "history-tool-leak";
        let mut outcome: Option<Vec<crate::agent::session::TurnHistoryMessage>> = None;
        for attempt in 0..8 {
            let sessions = SessionStore::with_backend(Box::new(
                crate::agent::sqlite_session::SqliteSessionBackend::new_with_trace_mode(
                    dir.join(format!("sessions-{attempt}.db")),
                    crate::agent::session::SeparateTraceTableMode::WriteSeparate,
                ),
            ));
            let server = MockHttpServer::start(vec![
                sse_decision_tool_call("workspace_list_files", json!({"path": "."})),
                sse_response(&[
                    json!({"choices": [{"delta": {"content": "找到了，继续读取。"}}]}),
                    json!({"choices": [{"delta": {"tool_calls": [
                        {"index": 0, "id": "call_read_file", "type": "function",
                         "function": {"name": "workspace_read_file", "arguments": "{\"path\":\"tauri.conf.json\"}"}}
                    ]}}]}),
                ]),
                sse_response(&[
                    json!({"choices": [{"delta": {"content": "历史泄漏探针最终答案。"}}]}),
                    json!({"choices": [], "usage": {"prompt_tokens": 9, "completion_tokens": 3, "total_tokens": 12}}),
                ]),
            ]);
            let runtime = AgentRuntime::with_dependencies(
                sessions,
                Box::new(StaticResolver {
                    selection: test_provider_selection(server.base_url.clone()),
                }),
                Box::new(crate::agent::tools::ToolRouter::new()),
                Box::new(LocalTurnPlanner),
                Box::new(DefaultTurnContextBuilder),
                Box::new(DefaultTurnTelemetryBuilder),
            );
            let control_plane = HostControlPlane::with_runtime(runtime);
            let _persist_guard = crate::agent::turn_flow::bind_event_persist_session(
                SESSION,
                control_plane.event_persist_channel(),
            );
            let _flush_guard = crate::agent::turn_flow::bind_event_flush_session(
                SESSION,
                control_plane.event_flush_channel(),
            );
            control_plane.start_turn_stream(
                &RecordingTurnEventSink::new(),
                StartTurnStreamCommand {
                    turn_id: "history-tool-leak-turn".to_string(),
                    input: TurnInput {
                        message: "历史泄漏探针问题".to_string(),
                        display_message: None,
                        provider_id: None,
                        model_id: None,
                        reasoning_effort: None,
                        workspace_mode: None,
                        tool_authorization_mode: None,
                        session_id: Some(SESSION.to_string()),
                        node_id: None,
                        history: Vec::new(),
                        images: Vec::new(),
                        workspace_id: None,
            harness_mode: None,
                    },
                },
            );
            drop(_persist_guard);
            drop(_flush_guard);
            server.finish();

            let events = control_plane
                .load_turn_events_checked(SESSION, None)
                .expect("event table readable");
            let terminal_reached = events
                .last()
                .map(|(_, _, event)| event.type_name() == "turn/end")
                .unwrap_or(false);
            if !terminal_reached {
                continue;
            }
            let snapshot = control_plane.load_session_snapshot(
                crate::agent::control_plane::SessionSnapshotQuery {
                    session_id: Some(SESSION.to_string()),
                },
            );
            outcome = Some(snapshot.history);
            break;
        }
        let _ = fs::remove_dir_all(&dir);
        let history = outcome.expect("multi-hop tool turn scenario never reached terminal");

        let assistants: Vec<&crate::agent::session::TurnHistoryMessage> = history
            .iter()
            .filter(|message| message.role == "assistant")
            .collect();
        assert_eq!(assistants.len(), 1, "one assistant history entry");
        let assistant_content = assistants[0].content.as_str();
        assert_eq!(
            assistant_content, "历史泄漏探针最终答案。",
            "assistant history content must be the final model text only"
        );
        for leak_marker in [
            "workspace_list_files",
            "workspace_read_file",
            "\"path\"",
            "先调用",
            "找到了，继续读取",
            "tauri.conf.json",
        ] {
            assert!(
            !assistant_content.contains(leak_marker),
            "assistant history content must not contain tool-call info ({leak_marker}): {assistant_content:?}"
        );
        }
    }

    /// 场景：plan 前 cancelled 流式 turn——phase=cancelled 对拍；重建不虚构
    /// 未发生的模型调用（settle 兜底收窄）。
    #[test]
    fn parity_cancelled_stream_turn() {
        let _rt_guard = crate::agent::runtime_helper::TestRuntimeGuard::new();
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock")
            .as_nanos();
        let dir = { let raw = std::env::temp_dir().join(format!("pony-parity-cancel-{stamp}")); raw.canonicalize().unwrap_or(raw) };
        fs::create_dir_all(&dir).expect("mkdir");

        let mut outcome: Option<(Vec<crate::agent::turn_event::TurnEvent>, TurnTraceRecord)> = None;
        for attempt in 0..8 {
            let control = ExecutionControlRegistry::new();
            let sessions = SessionStore::with_backend(Box::new(
                crate::agent::sqlite_session::SqliteSessionBackend::new_with_trace_mode(
                    dir.join(format!("sessions-{attempt}.db")),
                    crate::agent::session::SeparateTraceTableMode::WriteSeparate,
                ),
            ));
            let server = MockHttpServer::start(vec![json_completion("不应被消费的响应")]);
            let runtime = AgentRuntime::with_dependencies(
                sessions,
                Box::new(StaticResolver {
                    selection: test_provider_selection(server.base_url.clone()),
                }),
                Box::new(crate::agent::tools::ToolRouter::new()),
                Box::new(LocalTurnPlanner),
                Box::new(DefaultTurnContextBuilder),
                Box::new(DefaultTurnTelemetryBuilder),
            );
            let control_plane = HostControlPlaneBuilder::new()
                .runtime(runtime)
                .execution_control(control.clone())
                .build();
            // PA-095 #3：会话绑定路由（同 scenario()——抗全局单槽抢占）。
            let _persist_guard = crate::agent::turn_flow::bind_event_persist_session(
                "parity-cancel",
                control_plane.event_persist_channel(),
            );
            let _flush_guard = crate::agent::turn_flow::bind_event_flush_session(
                "parity-cancel",
                control_plane.event_flush_channel(),
            );
            control.register_turn("parity-cancel-turn", Some("parity-cancel"), None);
            assert!(control
                .request_stop(
                    "parity-cancel-turn",
                    crate::agent::stop_escalation::StopReason::User
                )
                .accepted);
            control_plane.start_turn_stream(
                &crate::agent::turn_flow::NoopTurnEventSink,
                StartTurnStreamCommand {
                    turn_id: "parity-cancel-turn".to_string(),
                    input: TurnInput {
                        message: "取消对拍问题".to_string(),
                        display_message: None,
                        provider_id: None,
                        model_id: None,
                        reasoning_effort: None,
                        workspace_mode: None,
                        tool_authorization_mode: None,
                        session_id: Some("parity-cancel".to_string()),
                        node_id: None,
                        history: Vec::new(),
                        images: Vec::new(),
                        workspace_id: None,
            harness_mode: None,
                    },
                },
            );
            // PA-095 #3：cancelled-before-plan 不发起 provider HTTP 请求，
            // MockHttpServer::finish 会 join 永远阻塞在 accept 的线程——挂死。
            // 直接 drop（JoinHandle 释放，阻塞线程随进程退出回收）。
            drop(server);

            let events = control_plane
                .load_turn_events_checked("parity-cancel", None)
                .expect("event table readable");
            let terminal_reached = events
                .last()
                .map(|(_, _, event)| event.type_name() == "turn/end")
                .unwrap_or(false);
            if !terminal_reached {
                continue;
            }
            let trace = control_plane
                .load_session_traces("parity-cancel")
                .into_iter()
                .find(|trace| trace.turn_id == "parity-cancel-turn")
                .expect("stored cancelled trace");
            outcome = Some((events.into_iter().map(|(_, _, e)| e).collect(), trace));
            break;
        }
        let _ = fs::remove_dir_all(&dir);
        let (events, stored) = outcome.expect("cancelled scenario never reached terminal");
        let rebuilt = rebuilt_trace(&events, "parity-cancel-turn");
        assert_parity(&stored, &rebuilt, false);

        // 反向探针：plan 前 cancelled——settle 兜底不虚构模型调用（timeline 的
        // call_model 条目来自 step/start 事件本身，非结算补建），且中断调用
        // 不得显示为 completed（PA-095 #3 收敛修复的防腐探针）。
        assert_eq!(stored.phase, "cancelled", "probe(cancelled): stored phase");
        for entry in rebuilt
            .trace_timeline
            .iter()
            .filter(|entry| entry.kind == "call_model")
        {
            assert_eq!(
                entry.state, "cancelled",
                "probe(cancelled): interrupted model call must not be marked completed"
            );
        }
        // 反向探针：terminal_no_usage_turn_provider_metadata——差异当前确实存在
        // （存储侧携带 provider 元数据，事件流无 usage 不可重建；豁免防腐化）。
        assert!(
            stored.provider_name.is_some(),
            "probe(provider-meta): stored cancelled trace carries provider metadata"
        );
        assert!(
            rebuilt.provider_name.is_none(),
            "probe(provider-meta): rebuild cannot recover provider metadata (exemption live)"
        );
    }

    /// 场景：fork-checkout 跨分支——分支命令发射 history-control 事件且日志水位
    /// 严格递增（#6 无 ABA 的端到端证明），分支后各分支上的 turn 事件折叠与
    /// 存储 trace 对拍一致（分支可见性不影响 per-turn 事实折叠）。
    #[test]
    fn parity_fork_checkout_branch_turns() {
        let _rt_guard = crate::agent::runtime_helper::TestRuntimeGuard::new();
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock")
            .as_nanos();
        let dir = { let raw = std::env::temp_dir().join(format!("pony-parity-branch-{stamp}")); raw.canonicalize().unwrap_or(raw) };
        fs::create_dir_all(&dir).expect("mkdir");

        struct BranchOutcome {
            events: Vec<(u64, String, crate::agent::turn_event::TurnEvent)>,
            traces: Vec<TurnTraceRecord>,
            fork_cursor_version: u64,
            switch_cursor_version: u64,
        }
        let mut outcome: Option<BranchOutcome> = None;
        for attempt in 0..8 {
            let sessions = SessionStore::with_backend(Box::new(
                crate::agent::sqlite_session::SqliteSessionBackend::new_with_trace_mode(
                    dir.join(format!("sessions-{attempt}.db")),
                    crate::agent::session::SeparateTraceTableMode::WriteSeparate,
                ),
            ));
            let server = MockHttpServer::start(vec![
                json_response(json!({
                    "choices": [{"message": {"role": "assistant", "content": "主干答案。"}}],
                    "usage": {"prompt_tokens": 4, "completion_tokens": 2, "total_tokens": 6}
                })),
                json_response(json!({
                    "choices": [{"message": {"role": "assistant", "content": "分支答案。"}}],
                    "usage": {"prompt_tokens": 6, "completion_tokens": 2, "total_tokens": 8}
                })),
            ]);
            let runtime = AgentRuntime::with_dependencies(
                sessions,
                Box::new(StaticResolver {
                    selection: test_provider_selection(server.base_url.clone()),
                }),
                Box::new(crate::agent::tools::ToolRouter::new()),
                Box::new(LocalTurnPlanner),
                Box::new(DefaultTurnContextBuilder),
                Box::new(DefaultTurnTelemetryBuilder),
            );
            let control_plane = HostControlPlane::with_runtime(runtime);
            let _persist_guard = crate::agent::turn_flow::bind_event_persist_session(
                "parity-branch",
                control_plane.event_persist_channel(),
            );
            let _flush_guard = crate::agent::turn_flow::bind_event_flush_session(
                "parity-branch",
                control_plane.event_flush_channel(),
            );
            let run = |control_plane: &HostControlPlane, message: &str| {
                control_plane
                    .run_turn(RunTurnCommand {
                        input: TurnInput {
                            message: message.to_string(),
                            display_message: None,
                            provider_id: None,
                            model_id: None,
                            reasoning_effort: None,
                            workspace_mode: None,
                            tool_authorization_mode: None,
                            session_id: Some("parity-branch".to_string()),
                            node_id: None,
                            history: Vec::new(),
                            images: Vec::new(),
                            workspace_id: None,
            harness_mode: None,
                        },
                    })
                    .phase
            };
            if run(&control_plane, "第一问") != "ready" {
                continue;
            }

            // 从最近节点 fork 出新分支；立即用 fork 响应的版本回切主干（#6 乐观锁
            // round-trip：响应版本即下次通行版本，中间不得有 turn 使其过期）；
            // 再二次 fork 出工作分支跑分支 turn。
            let graph = control_plane.load_history_graph(HistoryGraphQuery {
                session_id: Some("parity-branch".to_string()),
            });
            let Some(head_node) = graph.nodes.last() else {
                continue;
            };
            let fork = control_plane
                .fork_from_history_node(ForkFromHistoryNodeCommand {
                    session_id: Some("parity-branch".to_string()),
                    node_id: head_node.node_id.clone(),
                    expected_cursor_version: None,
                })
                .expect("fork succeeds");
            let fork_expected_version = fork.cursor.cursor_version.unwrap_or(0);
            control_plane
                .switch_history_branch(SwitchHistoryBranchCommand {
                    session_id: Some("parity-branch".to_string()),
                    branch_id: "branch-main".to_string(),
                    expected_cursor_version: Some(fork_expected_version),
                })
                .expect("switch with fork-returned cursor version (round-trip)");
            let fork_work = control_plane
                .fork_from_history_node(ForkFromHistoryNodeCommand {
                    session_id: Some("parity-branch".to_string()),
                    node_id: head_node.node_id.clone(),
                    expected_cursor_version: None,
                })
                .expect("work branch fork succeeds");
            if run(&control_plane, "第二问（分支）") != "ready" {
                continue;
            }
            server.finish();

            let events = control_plane
                .load_turn_events_checked("parity-branch", None)
                .expect("event table readable");
            let ends = events
                .iter()
                .filter(|(_, _, event)| event.type_name() == "turn/end")
                .count();
            let has_fork_event = events
                .iter()
                .any(|(_, _, e)| e.type_name() == "fork/created");
            let has_checkout_event = events
                .iter()
                .any(|(_, _, e)| e.type_name() == "checkpoint/checkout");
            if ends < 2 || !has_fork_event || !has_checkout_event {
                continue;
            }
            // 水位单调性探针：history-control 事件 seq 落在其触发的 turn 事件之后
            // （日志只增不减，命令事实与 turn 事实同一条单调日志）。
            let first_end_seq = events
                .iter()
                .find(|(_, _, e)| e.type_name() == "turn/end")
                .map(|(seq, _, _)| *seq)
                .expect("first turn/end");
            let fork_seq = events
                .iter()
                .find(|(_, _, e)| e.type_name() == "fork/created")
                .map(|(seq, _, _)| *seq)
                .expect("fork/created seq");
            assert!(
                fork_seq > first_end_seq,
                "probe(monotonic): fork/created lands after prior turn facts"
            );
            let traces = control_plane.load_session_traces("parity-branch");
            outcome = Some(BranchOutcome {
                events,
                traces,
                fork_cursor_version: fork.cursor.cursor_version.unwrap_or(0),
                switch_cursor_version: fork_work.cursor.cursor_version.unwrap_or(0),
            });
            break;
        }
        drop(_rt_guard);
        let _ = fs::remove_dir_all(&dir);
        let outcome = outcome.expect("branch scenario never completed");

        // #6 无 ABA 端到端：后续命令版本严格大于先前命令版本（命令事件推进日志水位；
        // switch 的 round-trip 通过本身已验证"响应版本即下次通行版本"）。
        assert!(
            outcome.switch_cursor_version > outcome.fork_cursor_version,
            "probe(no-aba): cursor version strictly increases across history commands ({} -> {})",
            outcome.fork_cursor_version,
            outcome.switch_cursor_version
        );

        // 全事件一次折叠，逐 turn 对拍（跨分支 turn 各自独立成立）。
        let mut state = TraceProjectionState::init();
        for (index, (_, _, event)) in outcome.events.iter().enumerate() {
            TraceProjectionState::apply(&mut state, index as u64 + 1, event);
        }
        let mut seen: Vec<String> = Vec::new();
        for (_, _, event) in &outcome.events {
            let Some(turn_id) = event.turn_id() else {
                continue;
            };
            if seen.iter().any(|id| id == turn_id) {
                continue;
            }
            seen.push(turn_id.to_string());
            let Some(stored) = outcome.traces.iter().find(|trace| trace.turn_id == turn_id) else {
                continue;
            };
            let Some(rebuilt) = state.trace_for_turn(turn_id) else {
                continue;
            };
            assert_parity(stored, &rebuilt, false);
            assert_eq!(stored.phase, "completed", "turn {turn_id} phase");
        }
        assert_eq!(seen.len(), 2, "two turns across branches paired");
    }

    // ── Stage1 红相验收：tool_result_failure_kind error:null 误分类（Bug B） ──
    // 桌面 Windows 会话中，Run 工具成功时 output 含 `"error": null`。旧实现
    // `parsed.get("error")` 对 `null` 返回 Some(Null)，被当成"有 error"→ 所有成功
    // Run 都被分类为 CapabilityFailureKind::InvocationFailed（UI 误标"调用失败"）。
    // 修复预期：error 为 JSON null 时按"无 error"处理。

    #[test]
    fn bug_b_ok_run_with_error_null_is_none_not_invocation_failed() {
        // B1：status="ok"、error:null、exitCode:0、ok:true 的成功 Run → None。
        // output 形状仿照 tools.rs run_command 成功路径（~L1942）逐字段复刻。
        let tool_result = ToolResult {
            tool_name: "workspace_run_command".to_string(),
            status: "ok".to_string(),
            output: json!({
                "ok": true,
                "cwd": ".",
                "absoluteCwd": "C:\\Users\\test\\work",
                "command": "powershell -NoProfile -Command \"Write-Output 'hello'\"",
                "delegateTool": "run_shell",
                "timeoutMs": 30000,
                "exitCode": 0,
                "stdout": "hello\r\n",
                "stderr": "",
                "stderrTruncated": false,
                "stdoutTruncated": false,
                "error": null,
                "summary": { "text": "命令在 . 执行完成，退出码为 0。" },
                "permission": {
                    "requiresApproval": false,
                    "permissionScope": "workspace.execute",
                    "hostMediated": false,
                    "permissionProfile": "builtin",
                    "approvalMode": "none",
                    "decisionSource": "runtime"
                }
            })
            .to_string(),
            duration_ms: 0,
        };
        assert_eq!(
            tool_result_failure_kind(&tool_result),
            None,
            "status=ok 且 error:null 的 Run 成功结果不应被分类为失败（Bug B 红相）"
        );
    }

    #[test]
    fn bug_b_error_status_or_error_object_is_invocation_failed() {
        // B2 回归：status="error"（无 error 字段）→ InvocationFailed。
        let status_error = ToolResult {
            tool_name: "workspace_run_command".to_string(),
            status: "error".to_string(),
            output: json!({ "ok": false }).to_string(),
            duration_ms: 0,
        };
        assert_eq!(
            tool_result_failure_kind(&status_error),
            Some(CapabilityFailureKind::InvocationFailed)
        );

        // B2 回归：error 为对象（含 kind/code/message）→ InvocationFailed。
        let object_error = ToolResult {
            tool_name: "workspace_run_command".to_string(),
            status: "error".to_string(),
            output: json!({
                "ok": false,
                "exitCode": 1,
                "error": {
                    "code": "non_zero_exit",
                    "kind": "non_zero_exit",
                    "message": "命令执行完成，但退出码为 1。"
                }
            })
            .to_string(),
            duration_ms: 0,
        };
        assert_eq!(
            tool_result_failure_kind(&object_error),
            Some(CapabilityFailureKind::InvocationFailed)
        );
    }

    #[test]
    fn bug_b_ok_without_error_field_is_none() {
        // B3 回归：status="ok" 且 output 无 error 字段 → None。
        let tool_result = ToolResult {
            tool_name: "workspace_read_file".to_string(),
            status: "ok".to_string(),
            output: json!({ "content": "hello" }).to_string(),
            duration_ms: 0,
        };
        assert_eq!(tool_result_failure_kind(&tool_result), None);
    }

    #[test]
    fn bug_b_ok_with_non_null_error_object_is_invocation_failed() {
        // B4 回归：status="ok" 但 error 为非 null 对象 → InvocationFailed。
        let tool_result = ToolResult {
            tool_name: "workspace_run_command".to_string(),
            status: "ok".to_string(),
            output: json!({
                "ok": false,
                "exitCode": 1,
                "error": {
                    "code": "non_zero_exit",
                    "kind": "non_zero_exit",
                    "message": "命令执行完成，但退出码为 1。"
                }
            })
            .to_string(),
            duration_ms: 0,
        };
        assert_eq!(
            tool_result_failure_kind(&tool_result),
            Some(CapabilityFailureKind::InvocationFailed)
        );
    }

    #[test]
    fn control_outcome_pending_is_not_classified_as_invocation_failed() {
        let tool_result = ToolResult {
            tool_name: "ask_user".to_string(),
            status: "error".to_string(),
            output: json!({
                "ok": false,
                "error": {
                    "code": "control_outcome_pending",
                    "kind": "control_outcome_pending",
                    "message": "工具调用尚处于控制请求状态，尚未产生可供 provider 消费的终态结果。"
                }
            })
            .to_string(),
            duration_ms: 6,
        };
        assert_eq!(tool_result_failure_kind(&tool_result), None);

        let code_only = ToolResult {
            tool_name: "ask_user".to_string(),
            status: "error".to_string(),
            output: json!({
                "ok": false,
                "error": { "code": "control_outcome_pending", "message": "pending" }
            })
            .to_string(),
            duration_ms: 1,
        };
        assert_eq!(tool_result_failure_kind(&code_only), None);

        let ok_status_with_pending = ToolResult {
            tool_name: "ask_user".to_string(),
            status: "ok".to_string(),
            output: json!({
                "ok": false,
                "error": { "code": "control_outcome_pending", "message": "pending" }
            })
            .to_string(),
            duration_ms: 1,
        };
        assert_eq!(
            tool_result_failure_kind(&ok_status_with_pending),
            Some(CapabilityFailureKind::InvocationFailed)
        );
    }

    #[test]
    fn composite_control_outcome_pending_matches_runtime_suspend() {
        let composite_pending = ToolResult {
            tool_name: "workspace_batch".to_string(),
            status: "error".to_string(),
            output: json!({
                "ok": false,
                "status": "error",
                "errorCount": 0,
                "abortedCount": 2,
                "results": [
                    {
                        "index": 0,
                        "tool": "ask_user",
                        "status": "aborted",
                        "aggregateStatus": "aborted",
                        "error": {
                            "code": "control_outcome_pending",
                            "kind": "control_outcome_pending",
                            "message": "pending"
                        }
                    },
                    {
                        "index": 1,
                        "tool": "workspace_read_file",
                        "status": "aborted",
                        "aggregateStatus": "aborted",
                        "error": { "code": "not_started", "message": "not started" }
                    }
                ]
            })
            .to_string(),
            duration_ms: 8,
        };
        assert!(super::super::tool_result_control_outcome_pending(
            &composite_pending
        ));

        // 即便前序子调用失败（errorCount > 0），只要 results 含挂起子项仍须暂停，不得回灌哨兵。
        let composite_with_real_error = ToolResult {
            tool_name: "workspace_batch".to_string(),
            status: "error".to_string(),
            output: json!({
                "ok": false,
                "status": "error",
                "errorCount": 1,
                "abortedCount": 1,
                "results": [
                    {
                        "index": 0,
                        "tool": "ask_user",
                        "status": "aborted",
                        "error": { "code": "control_outcome_pending", "message": "pending" }
                    }
                ]
            })
            .to_string(),
            duration_ms: 8,
        };
        assert!(super::super::tool_result_control_outcome_pending(
            &composite_with_real_error
        ));

        // 已有成功兄弟时父级 status="ok"/partial，仍不得漏判挂起子项。
        let composite_partial_ok = ToolResult {
            tool_name: "workspace_batch".to_string(),
            status: "ok".to_string(),
            output: json!({
                "ok": true,
                "status": "partial",
                "successCount": 1,
                "errorCount": 0,
                "abortedCount": 1,
                "results": [
                    {
                        "index": 0,
                        "tool": "workspace_read_file",
                        "status": "ok"
                    },
                    {
                        "index": 1,
                        "tool": "ask_user",
                        "status": "aborted",
                        "error": { "code": "control_outcome_pending", "message": "pending" }
                    }
                ]
            })
            .to_string(),
            duration_ms: 8,
        };
        assert!(super::super::tool_result_control_outcome_pending(
            &composite_partial_ok
        ));
    }

    #[test]
    fn bug_b_ok_with_empty_string_error_is_none() {
        // B5（评审补测）：status="ok" 且 output 含 `"error": ""`（空串 error）→ None。
        // 与 tool_error_from_output 对 status="ok" 恒 None 的读侧语义一致；修复应把空串
        // error 视为无错误。当前实现下红或绿均记录实际（见 .dev-team/red-phase-b.md）。
        let tool_result = ToolResult {
            tool_name: "workspace_run_command".to_string(),
            status: "ok".to_string(),
            output: json!({
                "ok": true,
                "exitCode": 0,
                "error": ""
            })
            .to_string(),
            duration_ms: 0,
        };
        assert_eq!(
            tool_result_failure_kind(&tool_result),
            None,
            "status=ok 且 error 为空串的 Run 成功结果不应被分类为失败"
        );
    }
}

// ============================================================================
// Wave-15 契约验收（Test Agent 唯一编写方）
//
// 契约：.dev-team/contracts/wave-15-token-metrics.md
//   R1：`turn:hop_complete` 必须携带本次已完成调用的 `provider_call_records`（per-call）
//   R2：持久化 timeline 每条 `call_model` 条目携带**自身** input/output/TTFT/duration，
//       整轮聚合只落在 `checkpoint_persist`（及轮级记录）
//   T6：多跳轮持久化 timeline 的 per-call 断言
//
// 红相纪律：断言失败必须来自 SUT（`turn_stream.rs` hop 事件构造、`trace_timeline.rs`
// 持久化构建器）。本测试同时把捕获到的真实 `TurnStreamEvent` 序列 + 持久化 timeline
// 落盘 `.dev-team/evidence/wave15/wire-red.json`（先落盘后断言，红相亦留物理凭证）。
// ============================================================================

const WAVE15_HOP_INPUTS: [u64; 3] = [350_000, 360_000, 370_000];

const WAVE15_HOP_OUTPUTS: [u64; 3] = [50, 60, 100];

const WAVE15_HOP_TTFT_MS: [u64; 3] = [150, 180, 200];

const WAVE15_AGGREGATE_INPUT: u64 = 1_080_000;

const WAVE15_AGGREGATE_OUTPUT: u64 = 210;

fn wave15_evidence_dir() -> PathBuf {
    std::env::temp_dir().join("pony-wave15-evidence")
}

fn wave15_write_evidence(file_name: &str, document: &serde_json::Value) {
    let dir = wave15_evidence_dir();
    fs::create_dir_all(&dir).expect("create wave15 evidence dir");
    let path = dir.join(file_name);
    fs::write(
        &path,
        serde_json::to_string_pretty(document).expect("serialize wave15 wire document"),
    )
    .unwrap_or_else(|error| panic!("write {} failed: {error}", path.display()));
}

// ───────────────────── D2（P1-1 切片二）：批量工具结果 followup 入口 ─────────────────────
//
// 三个断言面（设计 `multi-tool-call-execution.md` §6 验收）：
// ① N=2 的 wire 级请求体（OpenAI `role=tool` 恰 2 条且 `tool_call_id` 保序；
//    Anthropic 恰 1 条 `role=user` 承载 2 个 `tool_result`）；
// ② N=1 时与既有 1:1 入口**逐字等价**（走的就是同一条代码路径）；
// ③ 长度不匹配 ⇒ `Err` 且 mock server **零请求**（含流式入口）。

fn d2_batch_provider_selection(base_url: String) -> ResolvedProviderSelection {
    test_provider_selection(base_url)
}

fn d2_anthropic_provider_selection(base_url: String) -> ResolvedProviderSelection {
    let mut selection = test_provider_selection(base_url);
    selection.requested_name = "test-anthropic".to_string();
    selection.provider_name = "test-anthropic".to_string();
    selection.protocol = crate::agent::provider::ProviderProtocol::AnthropicMessages;
    selection.auth_type = crate::agent::provider::ProviderAuthType::XApiKey;
    selection.api_key_env_var = "ANTHROPIC_API_KEY".to_string();
    selection.model = "claude-sonnet-5".to_string();
    selection.thinking_param_pattern = ThinkingParamPattern::None;
    selection
}

fn d2_batch_provider_request() -> ProviderRequest {
    ProviderRequest {
        model: "gpt-5.4".to_string(),
        input: vec![ProviderMessage::user("一次响应里调用了两个工具，请汇总结果")],
        images: Vec::new(),
        native_messages: Vec::new(),
        observation: ProviderRequestObservation::default(),
        temperature: 0.2,
        max_output_tokens: 1024,
    }
}

fn d2_batch_tools() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "read_file",
            description: "读取文件内容。",
            input_schema: json!({ "type": "object", "properties": {} }),
        },
        ToolDefinition {
            name: "list_dir",
            description: "列出目录内容。",
            input_schema: json!({ "type": "object", "properties": {} }),
        },
    ]
}

fn d2_tool_call(call_id: &str, name: &str) -> ToolCall {
    ToolCall {
        call_id: Some(call_id.to_string()),
        name: name.to_string(),
        arguments: json!({ "path": "." }),
        plan: None,
    }
}

fn d2_tool_result(name: &str, output: &str) -> ToolResult {
    ToolResult {
        tool_name: name.to_string(),
        status: "ok".to_string(),
        output: output.to_string(),
        duration_ms: 1,
    }
}

// ─────────── D3a（P1-1 / B018）：非流式路径的**批量**工具执行 ───────────

/// 一次上游响应携带**多个**调用（保序），供批执行用例使用。
fn decision_tool_calls_batch(calls: &[(&str, serde_json::Value)]) -> serde_json::Value {
    let tool_calls: Vec<serde_json::Value> = calls
        .iter()
        .map(|(name, arguments)| {
            json!({
                "id": format!("call_{}", name),
                "type": "function",
                "function": { "name": name, "arguments": arguments.to_string() }
            })
        })
        .collect();
    json!({
        "choices": [
            {
                "message": {
                    "role": "assistant",
                    "content": "一次执行这些工具。",
                    "reasoning_content": "需要一次执行多个工具调用。",
                    "tool_calls": tool_calls
                }
            }
        ]
    })
}

/// Ask 类工具执行器：`ask_user` 返回 `control_outcome_pending`（真实治理层的挂起标记形态），
/// 其余调用透传 Stub；每次调用都记录名字，用于断言「批到 Ask 即停」。
struct AskPendingToolExecutor {
    executed: Arc<Mutex<Vec<String>>>,
}

impl crate::agent::tools::ToolExecutor for AskPendingToolExecutor {
    fn execute(&self, call: &ToolCall) -> crate::agent::tools::ToolResult {
        self.executed.lock().unwrap().push(call.name.clone());
        let is_ask = crate::agent::tools::canonical_tool_name(&call.name)
            .map(|canonical| canonical == "ask_user")
            .unwrap_or(false);
        if !is_ask {
            return StubToolExecutor.execute(call);
        }
        crate::agent::tools::ToolResult {
            tool_name: call.name.clone(),
            status: "error".to_string(),
            output: json!({
                "ok": false,
                "error": {
                    "code": "control_outcome_pending",
                    "kind": "control_outcome_pending",
                    "message": "Ask 等待宿主应答。"
                }
            })
            .to_string(),
            duration_ms: 0,
        }
    }
}

// ─────────── D3b（P1-1 / B018）：**流式**主路径的**批量**工具执行 ───────────

/// 流式决策一次携带**多个** `tool_calls`（同一 SSE delta 的数组、`index` 保序）。
///
/// 旧行为：SSE 累积器只保留 `index == 0` 的调用（其余静默丢弃）⇒ 本用例同时锁「解析层不再丢」。
fn sse_decision_tool_calls_batch(calls: &[(&str, serde_json::Value)]) -> MockHttpResponse {
    let tool_calls: Vec<serde_json::Value> = calls
        .iter()
        .enumerate()
        .map(|(index, (name, arguments))| {
            json!({
                "index": index,
                "id": format!("call_{}", name),
                "type": "function",
                "function": { "name": name, "arguments": arguments.to_string() }
            })
        })
        .collect();
    sse_response(&[json!({
        "choices": [
            {
                "delta": {
                    "content": "一次执行这些工具。",
                    "reasoning_content": "需要一次执行多个工具调用。",
                    "tool_calls": tool_calls
                }
            }
        ]
    })])
}

// ─────────── D4（W28b）：批内执行段的**并发接线**（`PONY_AGENT_PARALLEL_TOOLS`，默认关） ───────────

mod parallel_probe;

use parallel_probe::*;

/// 从 followup 请求体里取出 `role=tool` 消息的 `tool_call_id` 序列（= 批内回填顺序的唯一证据）。
fn followup_tool_call_ids(request_body: &str) -> Vec<String> {
    let followup: serde_json::Value =
        serde_json::from_str(request_body).expect("followup 请求体必须是 JSON");
    followup["messages"]
        .as_array()
        .expect("followup 请求体必须带 messages 数组")
        .iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| {
            message["tool_call_id"]
                .as_str()
                .expect("tool 消息必须带 tool_call_id")
                .to_string()
        })
        .collect()
}

/// 从 followup 请求体里取出 `(tool_call_id, content)` 序列：既验顺序，也验「结果与调用一一对应」。
fn followup_tool_messages(request_body: &str) -> Vec<(String, String)> {
    let followup: serde_json::Value =
        serde_json::from_str(request_body).expect("followup 请求体必须是 JSON");
    followup["messages"]
        .as_array()
        .expect("followup 请求体必须带 messages 数组")
        .iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| {
            (
                message["tool_call_id"]
                    .as_str()
                    .expect("tool 消息必须带 tool_call_id")
                    .to_string(),
                message["content"]
                    .as_str()
                    .expect("tool 消息必须带 content")
                    .to_string(),
            )
        })
        .collect()
}

fn parallel_batch_turn_input(message: &str, session_id: &str) -> TurnInput {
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

/// wave-interrupted-turn-resume C9（**生产接线自证**）：直接调用运行时收口入口
/// `persist_cancelled_turn_outcome`，断言落库的历史承载文本与 native transcript 都携带
/// 已闭合结果与"未开始"事实。
///
/// 存在理由：纯函数级用例即使全绿，也可能根本没被收口路径调用（假绿）；
/// 收口入口是 `turn_control::cancel_stream_turn` 的唯一落库出口，因此这一层的断言
/// 才能证明"用户中断后下一轮上下文里真的有过程事实"。
#[path = "tests_interrupted_cleanup.rs"]
mod tests_interrupted_cleanup;

mod batch_scoped_failure;
mod cancel_and_recovery;
mod context_and_compaction;
mod core_and_regression;
mod metrics_and_usage;
mod streaming_and_hops_a;
mod streaming_and_hops_b;
mod tools_and_approval_a;
mod tools_and_approval_b;

mod wave3_capability_snapshot;
