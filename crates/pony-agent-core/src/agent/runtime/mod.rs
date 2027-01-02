use crate::agent::capability_bridge::{
    enrich_mcp_source_snapshot, enrich_skill_source_snapshot, CapabilityFailureKind,
    CapabilityRegistry, CapabilityToolExecutionResult, McpSourceSnapshot, SkillFailureLayer,
    SkillInvocationRequest, SkillSourceSnapshot, SkillToolExecutionResult,
};
use crate::agent::config::{
    ProviderReasoningEffort, ProviderRegistryStore, ProviderSelectionResolver,
};
use crate::agent::context::{DefaultTurnContextBuilder, RetrievedContextState, TurnContextBuilder};
use crate::agent::dispatcher::{DispatchContext, GovernedDispatcher};
use crate::agent::dispatcher_composites::GovernedToolExecutor;
use crate::agent::execution_control::ExecutionCheckpoint;
use crate::agent::execution_control::ExecutionControlRegistry;
#[cfg_attr(not(test), expect(unused_imports, reason = "仅在测试目标中使用的内部导入"))]
pub(super) use crate::agent::governed_executor::build_governed_executor;
use crate::agent::graph::{
    GraphAskResumeInjection, GraphAskWaitBinding, GraphDecision, GraphDecisionKind, GraphEngine,
    GraphRun, GraphRunStore, GraphRunner, GraphTurnHandoff,
};
use crate::agent::hooks::{
    build_observe_hook_trace_record, turn_hook_point_for_capability_mediation_hook_point,
    turn_hook_point_for_planner_hook_point, AgentHookDescriptor, AgentHookExecutor,
    AgentHookRegistry, CapabilityMediationEnvelope, CapabilityMediationHookPoint,
    HookFailurePolicy, HookPatchConflictPolicy, HookPatchOperation, HookPatchOperationKind,
    HookStructuredResult, HookTraceRecord, PlannerFactsEnvelope,
    PlannerHookPoint, TurnHookPoint,
};
use crate::agent::input::TurnInputImage;
use crate::agent::planner::{GraphPlanner, LocalTurnPlanner, TurnPlanner};
use crate::agent::provider::{
    build_context_observation, provider_native_assistant_message_with_reasoning,
    provider_native_assistant_message_with_reasoning_value,
    provider_native_assistant_tool_call_message,
    provider_native_assistant_tool_call_message_for_protocol,
    provider_native_assistant_tool_call_message_with_reasoning_value,
    provider_native_assistant_tool_calls_message_for_protocol,
    provider_native_tool_result_message_for_protocol,
    provider_native_tool_results_messages_for_protocol, provider_native_user_message,
    BuildContextObservation, ProviderDecision, ProviderManager, ProviderMessage, ProviderRequest,
    ProviderResponse, ProviderStreamChunk, TokenUsage,
};
use crate::agent::session::SessionTraceMutation;
use crate::agent::session::{
    HistoryBranch, HistoryCheckoutMode, HistoryCursor, HistoryMessageKind, HistoryNode,
    SessionAttachment, SessionOverview, SessionSnapshot, SessionStore, TraceTimelineEntry,
    TurnHistoryMessage, TurnTraceRecord,
};
use crate::agent::telemetry::{
    DefaultTurnTelemetryBuilder, ProviderCallCacheRecord, ProviderCallRetryMeta,
    ProviderLatencyKind, ProviderRequestKind, TurnTelemetryBuilder, TurnToolActivity, TurnTraceStep,
};
use std::path::PathBuf;
use crate::agent::tools::{
    canonical_tool_name, default_permission_facts_for_name, tool_error_from_output,
    ToolCall, ToolDefinition, ToolExecutionContext, ToolExecutor, ToolResult,
};
use crate::agent::tool_runtime::{
    PendingControlRequest, PendingControlRequestKind, PendingControlRequestState,
};
use crate::agent::trace_persistence::{
    spawn_trace_persistence_worker, TracePersistenceCommand, TracePersistenceHandle,
};
use crate::agent::turn_flow::{
    build_failed_turn_result, build_failed_turn_result_with_hooks,
    emit_stream_cancelled, emit_stream_event, emit_stream_event_with_step,
    emit_stream_failed, emit_turn_failed, flush_step_boundary_events, normalize_user_message,
    preview_text,
    provider_decision_stream_guarded_with_mode, provider_decision_with_mode,
    provider_event_meta, provider_failure_message, provider_followup_stream_guarded_with_calls,
    provider_followup_stream_with_mode,
    provider_followup_with_calls, provider_followup_with_mode, runtime_log,
    stream_reasoning_chunks, stream_text_chunks,
    token_usage_parts, ModelHopTraceContent, PersistedTurnOutcome, PlannedTurn, PreparedTurn,
    ProviderEventMeta, SyncToolTurnOutcome, TurnEventEnvelope, TurnEventSink,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Instant;

pub mod turn_runner;

mod compaction_ops;
mod convergence_reminder;
pub(crate) mod todo_reminder;
mod failure_gate;
mod image_normalization;
#[cfg(test)]
mod image_normalization_tests;
mod overflow_rescue;
mod title_ops;
mod ingress_mediation;
mod session_ops;
mod tool_exec;
mod turn_persist;
mod turn_prep;

mod batch_plan;
mod blocked_records;
mod builder;
mod limits;
pub use limits::{active_runtime_limits, with_runtime_limits, RuntimeLimitsOverride};
mod otel_bridge;
mod planner_patches;
mod step_events;
mod stream_support;
mod tool_recovery;
mod trace_timeline;
mod turn_control;
mod turn_events;
mod turn_sync;
mod turn_steer;
mod turn_stream;
mod turn_stream_failures;
mod types;

pub use builder::{AgentRuntimeBuilder, DesktopRuntimePreset};
// F4：错误码单一定义点。宿主（bin/tui.rs 是同包独立 crate root）必须引用该常量拼文案，
// 不得再手写字面量（否则 `docs/observability.yaml` 的 error_classifier 收口点会出现第二定义点）。
pub use turn_control::ASK_RESUME_UNAVAILABLE_CODE;
pub use compaction_ops::{compact_outcome_message, ManualCompactionOutcome};
pub use title_ops::{normalize_title_output, SessionTitleOutcome, TITLE_NO_USER_MESSAGE_ERROR_CODE};
pub(crate) use compaction_ops::{
    compact_session_with_sessions_and_context, last_session_provider_identity,
};
pub(crate) use title_ops::generate_session_title_with_sessions;
pub(crate) use turn_control::{claim_terminal_status, log_terminal_dispatch_suppressed};
pub use types::{PlannerGraphDecisionDispatchOutcome, RunTurnFacts, SUSPENDED_TURN_PHASE, TurnInput, TurnResult, TurnStreamEvent};

/// Which store key a peeked Ask injection came from (run-scoped vs session-scoped).
#[derive(Clone, Debug)]
pub(crate) enum AskInjectionKey {
    Run(String),
    Session(String),
}

/// A peeked (not yet consumed) Ask injection lease. The runtime acks it only after a successful
/// terminal state; dropping the lease without ack leaves the injection queued (contract §5).
#[derive(Clone, Debug)]
pub(crate) struct AskInjectionLease {
    key: AskInjectionKey,
    pub(crate) request_id: String,
    pub(crate) call_id: String,
    pub(crate) injection: GraphAskResumeInjection,
}

use batch_plan::{plan_batch_segments, ToolCallOutcome, execute_segment_in_parallel};
use blocked_records::{blocked_tool_result, build_blocked_skill_invocation_record, build_skill_tool_result, build_blocked_capability_invocation_record, annotate_capability_tool_activities};
use limits::{parallel_tools_enabled, runtime_now_ms, build_tool_hop_limit_error, build_tool_execution_error, max_consecutive_tool_failures_per_turn, build_consecutive_tool_failure_error, max_same_signature_occurrences_per_turn, build_same_tool_consecutive_failure_error, build_tool_followup_limit_error, build_duplicate_tool_call_error, max_tool_hops_per_turn};
pub use limits::{max_tool_followups_per_turn, parse_max_tool_followups_per_turn};
pub use stream_support::tool_failure_signal;
/// wave-54 C4：协议归一上下文输入（turn_flow 的 span 装配面共用同一实现）。
pub(crate) use stream_support::context_input_tokens_for;
use planner_patches::{apply_graph_decision_patches, summarize_provider_decision, graph_decision_kind_label, candidate_capability_ids_for_tool_name};
use stream_support::{normalize_tool_directive, build_provider_call_cache_record, StreamReasoningBatcher, emit_lightweight_delta, match_pending_control_request, SameSignatureTracker, ConsecutiveFailureTracker, ConsecutiveEmptySearchGuard, tool_result_control_outcome_pending, record_tool_execution_for_same_signature, annotate_repeat_tool_soft_reminder, push_buffered_followup_call_record, merge_response_usage_into_accumulators, tool_call_signature, running_tool_activities_with_history, StreamDeltaCoalescer, merge_token_usage};
use tool_recovery::{merge_fallback_reason, PreSuspendHops, recover_tool_followup_completion, finalize_turn_native_transcript, native_transcript_for_tool_turn, insert_post_user_native_tail, native_transcript_for_cancelled_turn, native_transcript_for_failed_turn, recover_tool_followup_completion_stream, StreamToolRecoveryOutcome};
use trace_timeline::{build_persisted_trace_timeline_with_provider_calls, build_turn_trace_title, build_persisted_trace_timeline, should_recall_recent_images, recalled_image_limit, validate_turn_images, build_stream_started_trace_timeline, native_transcript_for_completed_turn, build_stream_progress_trace_timeline};
use turn_events::{emit_sync_turn_started, emit_stream_hop_complete, emit_stream_turn_started};


// 原 pub(crate) 项的 crate 级寻址契约保持（reviewer-b P2-1 后果二修复）
pub(crate) use planner_patches::{apply_capability_argument_patches, apply_planner_patches, normalized_arguments_from_summary};
pub(crate) use types::{CapabilityMediationDispatchOutcome, GraphDecisionDispatchOutcome, HookDispatchOutcome, PlannerDispatchOutcome};
use types::{tool_result_failure_kind, is_out_of_scope_tool_result, is_registry_resource_tool_name, is_registry_tool_search_name, CANCELLED_TURN_MESSAGE, NormalizedToolDirective, ToolTurnHopRecord, RecoveredToolFollowup, ToolTurnSuspension, model_hop_trace_contents, model_hop_trace_contents_with_current, HOOK_FAILTURN_HANDLED_SENTINEL};
pub use types::ToolSurfacePolicy;

pub struct AgentRuntime {
    graph: GraphEngine,
    sessions: Arc<RwLock<SessionStore>>,
    provider_resolver: Box<dyn ProviderSelectionResolver>,
    capability_registry: Arc<RwLock<CapabilityRegistry>>,
    hook_registry: AgentHookRegistry,
    hook_executor: Box<dyn AgentHookExecutor>,
    tool_executor: Box<dyn ToolExecutor>,
    planner: Box<dyn TurnPlanner>,
    context_builder: Box<dyn TurnContextBuilder>,
    telemetry_builder: Box<dyn TurnTelemetryBuilder>,
    /// 后台 trace 落库句柄：可观测性写盘与主对话执行路径解耦。
    trace_persistence: Option<TracePersistenceHandle>,
    /// Shared graph run store backing Ask-wait suspension binding (design.md Decision 5). The
    /// host control plane shares the same store so `graph_bind_ask_wait` / `graph_resume_ask`
    /// observe the binding the runtime creates. `None` when the runtime runs outside a graph.
    graph_runs: Option<Arc<Mutex<GraphRunStore>>>,
    /// Workspace root facts seeded into the governed `DispatchContext` per turn.
    workspace_root: Option<String>,
    /// W3 trace：本 runtime 的 turn 要继承的宿主 `traceparent`（`None` = 自起 root trace）。
    ///
    /// 由 `HostTurnEngine` 建栈后按派发时的宿主 traceparent 注入：teammate/subagent turn 的
    /// `agent.turn` span 因此挂在宿主当前 turn span 之下（同一 trace id）。
    parent_traceparent: Option<String>,
    /// The governed dispatcher the default tool executor executes through, cached once so the
    /// runtime and the host control plane share the exact same `Arc` (design.md Decision 5,
    /// P1-1). Computed from the tool executor at first use; `None` when the executor is not the
    /// governed adapter.
    governed_dispatcher: OnceLock<Option<Arc<GovernedDispatcher>>>,
    /// wave-65 C1：宿主是否具备「审批（`Approval`）挂起可恢复」能力（唯一开关）。
    ///
    /// 默认 `false` ⇒ 桌面（`src-tauri`）/ CLI 行为逐字不变（仍 fail-fast
    /// `approval_resume_unavailable`）。只有 TUI 侧经
    /// `AgentRuntimeBuilder::host_approval_resume(true)` 打开。
    host_approval_resume: bool,
    /// P0-C：按运行时/控制面实例隔离的 Provider 冷却注册表。
    pub(crate) cooldown_registry: Arc<crate::agent::provider::ProviderCooldownRegistry>,
    /// 子智能体/队友工作区写域白名单（`None` = 继承父工作区全写权限）。
    allowed_write_scopes: Option<Vec<String>>,
    /// 子智能体/队友工具面裁剪策略（Prompt 暴露 + 执行入口双重守门）。
    tool_surface_policy: ToolSurfacePolicy,
    /// 阶段 ②：注入到同步/子智能体 turn 与子进程工具的取消令牌（超时或父取消时真中止）。
    turn_cancellation: Option<Arc<pony_protocol::budget::CancellationToken>>,
    /// 阶段 ②：单 turn 最大工具 follow-up 步数上限覆盖（`None` = 沿用全局默认）。
    max_tool_followups: Option<usize>,
    /// 阶段 ②：单 turn 最大累计 Token 预算上限（`None` = 不限）。
    max_tokens: Option<u64>,
    /// 阶段 ③：为子智能体子进程开启敏感环境变量清洗。
    sanitize_env: bool,
    /// 会话级模型选择注册表句柄（`None` = 未接线，解析退回既有注册表默认行为）。
    ///
    /// 与 `graph_runs` 同款注入模式：宿主控制面把**同一个** `Arc` 注入进来，
    /// 用户在控制面写入的会话级选择才能被 turn 的 provider 解析看见。
    /// 之所以是 `Option`：`AgentRuntime` 的构造路径（含子智能体/队友的独立 runtime）
    /// 不都持有控制面，未接线时必须与接线前逐字等价，而不是伪造一个空注册表。
    model_selection: Option<Arc<crate::agent::model_selection::SessionModelSelectionRegistry>>,
    /// Wave 1a：显式注入的执行策略上限（`None` = 未显式配置，由当轮 `tool_authorization_mode` 决定 profile，保持既有宿主兼容）。
    execution_policy: Option<pony_protocol::execution_policy::ExecutionPolicy>,
    preset_persona_prompt: Option<Arc<str>>,
    /// Wave 3：经 `Recipe` / `AgentAssembler` 装配的实例级能力包（`None` = 遗留全量路径）。
    assembled_capabilities: Option<Arc<pony_tools::capabilities::AssembledCapabilities>>,
    /// 实例级团队编排状态注册表（支持多 `AgentRuntime` 完全隔离，不再强制共享全局单例）。
    team_registry: Arc<crate::agent::orchestration_registry::TeamRegistry>,
    isolation_scope: Option<Arc<crate::agent::runtime_isolation::RuntimeIsolationScope>>,
    /// 初始化阶段传入的不可变系统提示词（设置后锁定首段 prefix，禁止 Hook 改写，动态上下文一律经 `BeforeModelCall` Hook append-only 追加）。
    immutable_system_prompt: Option<Arc<str>>,
    /// 统一 Hook 调度器（支持 `InProcess` / `RemoteHttp` / `Subprocess` 传输）。
    unified_hooks: Arc<crate::agent::hook_executors::UnifiedHookDispatcher>,
    /// 本 runtime 实例通过 `tool_search` 按需提升（elevated）的延迟 MCP 工具模型名集合（子代理/新实例不继承）。
    elevated_mcp_tools: Arc<RwLock<std::collections::BTreeSet<String>>>,
}

impl std::fmt::Debug for AgentRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentRuntime").finish_non_exhaustive()
    }
}

impl Default for AgentRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl AgentRuntime {
    pub fn new() -> Self {
        DesktopRuntimePreset::build()
    }

    /// 当前运行时显式注入的执行策略（Wave 1a）。
    pub fn execution_policy(&self) -> Option<&pony_protocol::execution_policy::ExecutionPolicy> {
        self.execution_policy.as_ref()
    }

    /// 计算当前轮的时间预算快照（若本轮启用了时间预算）；用于步边界中性汇报耗时与剩余时间。
    fn turn_time_budget_snapshot(
        &self,
        governed_context: Option<&DispatchContext>,
    ) -> Option<convergence_reminder::TurnTimeBudgetSnapshot> {
        let budget = governed_context
            .and_then(|dc| dc.execution_policy.as_ref())
            .or(self.execution_policy.as_ref())
            .map(|p| p.budget)?;
        let now_ms = runtime_now_ms();
        if let Some(rem_ms) = budget.remaining_ms_at(now_ms) {
            let remaining_secs = rem_ms.div_ceil(1_000);
            let total_secs = budget.timeout_secs.filter(|&s| s > 0).unwrap_or(remaining_secs);
            if total_secs == 0 {
                return None;
            }
            let elapsed_secs = total_secs.saturating_sub(remaining_secs);
            return Some(convergence_reminder::TurnTimeBudgetSnapshot {
                elapsed: elapsed_secs,
                total: total_secs,
                remaining: remaining_secs,
            });
        }
        None
    }

    /// 当前运行时经 `Recipe` / `AgentAssembler` 装配的实例级能力包（Wave 3）。
    pub fn assembled_capabilities(
        &self,
    ) -> Option<&Arc<pony_tools::capabilities::AssembledCapabilities>> {
        self.assembled_capabilities.as_ref()
    }

    /// 当前运行时绑定的实例级 `TeamRegistry`。
    #[must_use]
    pub fn team_registry(&self) -> &Arc<crate::agent::orchestration_registry::TeamRegistry> {
        &self.team_registry
    }

    /// 在本运行时的 `TeamRegistry` 隔离作用域内执行编排闭包。
    pub fn with_team_registry<R>(&self, f: impl FnOnce() -> R) -> R {
        crate::agent::orchestration_registry::with_team_registry(Arc::clone(&self.team_registry), f)
    }

    #[must_use]
    pub fn isolation_scope(
        &self,
    ) -> Option<&Arc<crate::agent::runtime_isolation::RuntimeIsolationScope>> {
        self.isolation_scope.as_ref()
    }

    /// 在当前线程激活本实例的隔离作用域（若已显式配置 `RuntimeIsolationScope` 则进入全量隔离，
    /// 否则回退到仅绑定 `team_registry` 以保持既有单体兼容行为）。
    pub fn with_isolation_scope<R>(&self, f: impl FnOnce() -> R) -> R {
        if let Some(scope) = self.isolation_scope.as_ref() {
            scope.enter_arc(f)
        } else {
            self.with_team_registry(f)
        }
    }

    /// 当前运行时锁定的不可变系统提示词（若已通过 `AgentRuntimeBuilder::system_prompt` 注入）。
    #[must_use]
    pub fn immutable_system_prompt(&self) -> Option<&str> {
        self.immutable_system_prompt.as_deref()
    }

    /// 当前运行时挂载的统一 Hook 调度器。
    #[must_use]
    pub fn unified_hooks(&self) -> &Arc<crate::agent::hook_executors::UnifiedHookDispatcher> {
        &self.unified_hooks
    }

    /// Wave 4a：结合 `ExecutionPolicy.budget.max_tool_hops` 与进程环境上限计算生效的 tool hop 上限（单调取小）。
    #[must_use]
    pub(super) fn effective_max_tool_hops(&self) -> usize {
        let env_cap = max_tool_hops_per_turn();
        match self
            .execution_policy
            .as_ref()
            .and_then(|policy| policy.budget.max_tool_hops)
        {
            Some(policy_cap) => env_cap.min(policy_cap),
            None => env_cap,
        }
    }

    /// 当前 workspace root（PA-078 宿主 `get_workspace_root` 读取）。
    pub fn workspace_root(&self) -> Option<&str> {
        self.workspace_root.as_deref()
    }

    /// 以自有会话存储建 runtime（行为与既有调用方完全一致）：内部包成 `Arc<RwLock<_>>` 后
    /// 委托 [`AgentRuntime::with_shared_sessions`]。
    pub fn with_dependencies(
        sessions: SessionStore,
        provider_resolver: Box<dyn ProviderSelectionResolver>,
        tool_executor: Box<dyn ToolExecutor>,
        planner: Box<dyn TurnPlanner>,
        context_builder: Box<dyn TurnContextBuilder>,
        telemetry_builder: Box<dyn TurnTelemetryBuilder>,
    ) -> Self {
        Self::with_shared_sessions(
            Arc::new(RwLock::new(sessions)),
            provider_resolver,
            tool_executor,
            planner,
            context_builder,
            telemetry_builder,
        )
    }

    /// W3b：以**共享**会话存储建 runtime。
    ///
    /// 宿主与队友引擎传入同一个 `Arc<RwLock<SessionStore>>` 时，队友 turn 的落库直接写进宿主
    /// control plane 读取的同一份表 ⇒ 队友会话立刻出现在 `list_sessions()`，`/agents` 的
    /// Enter 才具备 `hydrate` 前置条件（此前的独立 store 永远不可加载）。
    pub fn with_shared_sessions(
        sessions: Arc<RwLock<SessionStore>>,
        provider_resolver: Box<dyn ProviderSelectionResolver>,
        tool_executor: Box<dyn ToolExecutor>,
        planner: Box<dyn TurnPlanner>,
        context_builder: Box<dyn TurnContextBuilder>,
        telemetry_builder: Box<dyn TurnTelemetryBuilder>,
    ) -> Self {
        let (persisted_mcp_snapshots, persisted_skill_snapshots) = {
            let store = sessions.read().unwrap_or_else(|e| {
                tracing::warn!(target: "control_plane", error = %e, "[pony-agent] sessions rwlock poisoned");
                e.into_inner()
            });
            (
                store.list_persisted_mcp_source_snapshots(),
                store.list_persisted_skill_source_snapshots(),
            )
        };
        let mut capability_registry = CapabilityRegistry::new();
        for snapshot in persisted_mcp_snapshots {
            capability_registry.replace_mcp_source_snapshot(snapshot);
        }
        for snapshot in persisted_skill_snapshots {
            let _ = capability_registry.replace_skill_source_snapshot(snapshot);
        }
        // W30a：钩子注册表与执行器必须同时构建——只给执行器不给描述符会导致钩子点永远不触发。
        let (hook_registry, hook_executor) =
            crate::agent::hook_commands::build_default_hooks();
        let trace_persistence = Some(spawn_trace_persistence_worker(Arc::clone(&sessions)));
        Self {
            graph: GraphEngine::new("state-machine-v1"),
            sessions,
            provider_resolver,
            capability_registry: Arc::new(RwLock::new(capability_registry)),
            hook_registry,
            hook_executor,
            tool_executor,
            planner,
            context_builder,
            telemetry_builder,
            trace_persistence,
            graph_runs: None,
            workspace_root: None,
            parent_traceparent: None,
            governed_dispatcher: OnceLock::new(),
            host_approval_resume: false,
            cooldown_registry: Arc::new(crate::agent::provider::ProviderCooldownRegistry::new()),
            allowed_write_scopes: None,
            tool_surface_policy: ToolSurfacePolicy::default(),
            turn_cancellation: None,
            max_tool_followups: None,
            max_tokens: None,
            sanitize_env: false,
            model_selection: None,
            execution_policy: None,
            preset_persona_prompt: None,
            assembled_capabilities: None,
            team_registry: Arc::new(crate::agent::orchestration_registry::TeamRegistry::new()),
            isolation_scope: None,
            immutable_system_prompt: None,
            unified_hooks: Arc::new(crate::agent::hook_executors::UnifiedHookDispatcher::new()),
            elevated_mcp_tools: Arc::new(RwLock::new(std::collections::BTreeSet::new())),
        }
    }

    /// 返回当前 runtime 实例已按需提升的延迟 MCP 工具模型名（稳定排序）。
    pub fn elevated_mcp_tools(&self) -> Vec<String> {
        self.elevated_mcp_tools
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .cloned()
            .collect()
    }

    /// 将延迟 MCP 工具模型名提升到当前 runtime 实例的模型可见集合，返回本次新增提升的名称。
    pub(crate) fn elevate_mcp_tools(
        &self,
        model_names: impl IntoIterator<Item = String>,
    ) -> Vec<String> {
        let mut guard = self
            .elevated_mcp_tools
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut newly_elevated = Vec::new();
        for name in model_names {
            if guard.insert(name.clone()) {
                newly_elevated.push(name);
            }
        }
        newly_elevated
    }

    pub fn sessions_handle(&self) -> Arc<RwLock<SessionStore>> {
        Arc::clone(&self.sessions)
    }

    /// W3 trace：注入本 runtime 各 turn 要继承的宿主 `traceparent`（`None` = 保持 root trace）。
    ///
    /// 语义：写入后**每一次** turn 的 `agent.turn` span 都以该父上下文起建（同一 trace id）。
    /// 仅在队友/子代理引擎的独立 runtime 上调用；宿主 runtime 保持 `None`（原有行为不变）。
    pub fn set_parent_traceparent(&mut self, parent_traceparent: Option<String>) {
        self.parent_traceparent = parent_traceparent;
    }

    /// P1-7：把默认 hooks 的 cwd 基准与默认配置路径绑定到会话 workspace_root
    /// （不再依赖进程 cwd / 运行期 `PONY_WORKSPACE_ROOT` 漂移）。
    pub(crate) fn rebind_default_hooks_workspace_root(&mut self, workspace_root: &Path) {
        let (hook_registry, hook_executor) = crate::agent::hook_commands::
            build_default_hooks_with_workspace_root(Some(workspace_root));
        self.hook_registry = hook_registry;
        self.hook_executor = hook_executor;
    }

    pub fn allowed_write_scopes(&self) -> Option<&[String]> {
        self.allowed_write_scopes.as_deref()
    }

    pub fn tool_surface_policy(&self) -> &ToolSurfacePolicy {
        &self.tool_surface_policy
    }

    pub(crate) fn is_turn_cancelled(&self) -> bool {
        self.turn_cancellation
            .as_deref()
            .is_some_and(pony_protocol::budget::CancellationToken::is_cancelled)
    }

    pub(crate) fn effective_max_tool_followups(&self) -> usize {
        self.max_tool_followups
            .filter(|limit| *limit > 0)
            .unwrap_or_else(max_tool_followups_per_turn)
    }

    pub(crate) fn token_budget_exceeded(
        &self,
        usage: Option<&crate::agent::provider::TokenUsage>,
    ) -> Option<(u64, u64)> {
        let limit = self.max_tokens.filter(|limit| *limit > 0)?;
        let usage = usage?;
        let used = usage.total_tokens.unwrap_or_else(|| {
            usage.input_tokens.unwrap_or(0).saturating_add(usage.output_tokens.unwrap_or(0))
        });
        if used >= limit {
            Some((used, limit))
        } else {
            None
        }
    }

    /// Share the graph run store used for Ask-wait suspension binding (design.md Decision 5).
    /// The host control plane injects the same `Arc<Mutex<GraphRunStore>>` it reads/writes for
    /// `graph_bind_ask_wait` / `graph_resume_ask`, so a binding the runtime creates during a turn
    /// is immediately visible to the host surface.
    pub fn set_graph_run_store(&mut self, store: Arc<Mutex<GraphRunStore>>) {
        self.graph_runs = Some(store);
    }

    /// 注入会话级模型选择注册表（与 [`Self::set_graph_run_store`] 同款共享 `Arc` 模式）。
    ///
    /// 宿主控制面持有唯一的 `Arc<SessionModelSelectionRegistry>`，用户在 UI 上切换模型时
    /// 写进它；注入后同一份 `Arc` 被 turn 的 provider 解析读取，切换才真正生效。
    /// 未接线时字段保持 `None`，解析退回「显式入参 → 注册表默认选中项」的既有行为，零变更。
    pub fn set_model_selection_registry(
        &mut self,
        registry: Arc<crate::agent::model_selection::SessionModelSelectionRegistry>,
    ) {
        self.model_selection = Some(registry);
    }

    pub fn graph_run_store(&self) -> Option<Arc<Mutex<GraphRunStore>>> {
        self.graph_runs.clone()
    }

    /// Peek (do **not** consume) the one-shot Ask resume injection for this turn.
    ///
    /// Contract §5: injection consumption is `peek → provider turn → ack on a successful terminal
    /// state`. A destructive take here would lose the answer whenever prepare/provider fails
    /// (L3-P `inject-drop`). Run-scoped injections (bound graph wait) win over session-scoped ones.
    fn peek_pending_ask_injection(
        &self,
        run_id: Option<&str>,
        session_id: Option<&str>,
    ) -> Option<AskInjectionLease> {
        let store_arc = self.graph_run_store()?;
        let store = store_arc.lock().unwrap_or_else(|e| {
            tracing::warn!(target: "control_plane", error = %e, "[pony-agent] graph run store poisoned");
            e.into_inner()
        });
        if let Some(run_id) = run_id {
            if let Some(injection) = store.peek_ask_injection(run_id) {
                return Some(AskInjectionLease {
                    key: AskInjectionKey::Run(run_id.to_string()),
                    request_id: injection.request_id.clone(),
                    call_id: injection.call_id.clone(),
                    injection,
                });
            }
        }
        let session_id = session_id?;
        let injection = store.peek_ask_injection_for_session(session_id)?;
        runtime_log(format!(
            "turn:ask-injection source=session request={} call={}",
            injection.request_id, injection.call_id
        ));
        Some(AskInjectionLease {
            key: AskInjectionKey::Session(session_id.to_string()),
            request_id: injection.request_id.clone(),
            call_id: injection.call_id.clone(),
            injection,
        })
    }

    /// Ack a peeked Ask injection: only called on a **successful terminal** state
    /// (`completed` / `suspended`). Failed/cancelled turns keep the injection for the next turn.
    fn ack_pending_ask_injection(&self, lease: &AskInjectionLease, reason: &str) {
        let Some(store_arc) = self.graph_run_store() else {
            return;
        };
        let mut store = store_arc.lock().unwrap_or_else(|e| {
            tracing::warn!(target: "control_plane", error = %e, "[pony-agent] graph run store poisoned");
            e.into_inner()
        });
        let acked = match &lease.key {
            AskInjectionKey::Run(run_id) => {
                store.ack_ask_injection(run_id, &lease.request_id)
            }
            AskInjectionKey::Session(session_id) => {
                store.ack_ask_injection_for_session(session_id, &lease.request_id)
            }
        };
        if acked {
            runtime_log(format!(
                "turn:ask-injection-acked request={} call={} reason={reason}",
                lease.request_id, lease.call_id
            ));
        }
    }

    /// The governed dispatcher the default tool executor executes through, if the runtime's
    /// `ToolExecutor` is the governed adapter. The host control plane shares this exact `Arc` so
    /// `ask_answer` / `ask_cancel` hit the same pending-request store the runtime persists Ask
    /// control requests into (design.md Decision 5, P1-1). Cached on first use; the same `Arc`
    /// is returned for the lifetime of the runtime.
    pub fn governed_dispatcher(&self) -> Option<Arc<GovernedDispatcher>> {
        self.governed_dispatcher
            .get_or_init(|| {
                self.tool_executor
                    .as_any()?
                    .downcast_ref::<GovernedToolExecutor>()
                    .map(|governed| Arc::new(governed.dispatcher().clone()))
            })
            .clone()
    }

    /// 解析本 turn 的治理事实（session/run/turn/workspace/授权模式/审批证据），作为
    /// `ToolExecutionContext.dispatch_context` 的载荷随**每次工具调用**显式下传（T2-1）。
    ///
    /// 返回值 `None` 表示本 runtime 的工具执行器不是治理适配器（无需注入）。本函数顺带完成
    /// 会话的 workspace 归属盖章（每 turn 一次）；它**不再**把事实写进 executor 的共享槽位 ——
    /// 那正是并发 turn 互相覆盖的根源。
    ///
    /// `None` run/turn 事实（plain `run_turn`）仍绑定会话；`host_control_available` 保持 `true`，
    /// 以便交互式宿主可以应答控制请求。
    pub(crate) fn resolve_governed_turn_context(
        &self,
        input: &TurnInput,
        facts: &RunTurnFacts,
    ) -> Option<DispatchContext> {
        // 三级树 #3（确定性根解析）：先按 input 盖章/归一（未注册 id 由 stamp
        // 归一为 default），随后一律以"盖章后的会话权威归属"解析工具根——
        // 前端 id 漂移/旧列表快照对后端免疫，杜绝"会话在新工作区、工具在默认 root"。
        let stamped_owner: Option<String> = 'stamp: {
            let Some(session_id) = input.session_id.as_deref() else {
                break 'stamp None;
            };
            let mut sessions = self.sessions.write().unwrap_or_else(|e| {
                tracing::warn!(target: "control_plane", error = %e, "[pony-agent] sessions rwlock poisoned");
                e.into_inner()
            });
            if let Some(workspace_id) = input
                .workspace_id
                .as_deref()
                .filter(|value| !value.trim().is_empty())
            {
                sessions.stamp_workspace_id(session_id, workspace_id);
            }
            break 'stamp sessions.read_workspace_owner(session_id);
        };
        let governed = self
            .tool_executor
            .as_any()
            .and_then(|any| any.downcast_ref::<GovernedToolExecutor>());
        governed?;
        // PA-096 Phase 1：会话级 workspace root 解析——严格 Fail-closed 边界。
        // 若 stamped_owner 显式存在但无法解析（已删除/未注册），严禁回退宿主 root，
        // 传递 None 使下游工具层严格阻断。
        let resolved_workspace_root = if let Some(root) = facts.workspace_root.clone() {
            Some(root)
        } else if let Some(owner) = stamped_owner.as_deref() {
            let sessions = self.sessions.read().unwrap_or_else(|e| {
                tracing::warn!(target: "control_plane", error = %e, "[pony-agent] sessions rwlock poisoned");
                e.into_inner()
            });
            // W1（PA-114 workspace-cwd 第二轮）：死 id 归属按归一后的 default id 解析 root
            // （与 env note 的 session_workspace_cwd 同源），不再 fail-closed；仅当 default
            // 本身也未注册时保持既有 fail-closed（None → 工具层阻断，PA-080 边界不变）。
            let normalized_owner = crate::agent::workspace::normalize_session_workspace_id(
                &sessions.list_workspaces(),
                owner,
            );
            match sessions.resolve_workspace_root(Some(&normalized_owner)) {
                Ok(root) => Some(root),
                Err(error) => {
                    eprintln!("[pony-agent] workspace root 解析失败（Fail-closed 禁止回退默认 root）：{error}");
                    None
                }
            }
        } else {
            self.workspace_root.clone()
        };
        // O4（2026-11-27）：权威类别优先——宿主显式声明时不再做文案嗅探。
        //
        // 旧实现在这里无条件 `is_goal_round_prompt(&input.message)`，于是 Ask/审批恢复轮
        // （输入是用户原文，不是 `<goal_round ...>` 模板）被判成 `DirectHuman`，模型在恢复轮
        // 里拿到 `create_goal` / `pause` / `edit` / `resume` 的权威（审核报告 P1-1）。
        // 现在：宿主声明 ⇒ 用它；未声明 ⇒ 回落嗅探（保持既有调用方行为不变）。
        let turn_kind = facts.turn_kind.unwrap_or_else(|| {
            if crate::agent::goal::is_goal_round_prompt(&input.message) {
                crate::agent::dispatcher::TurnKind::GoalRound
            } else {
                crate::agent::dispatcher::TurnKind::DirectHuman
            }
        });
        let mode_profile = input
            .tool_authorization_mode
            .as_deref()
            .and_then(pony_protocol::execution_policy::PermissionProfile::from_authorization_mode);
        let effective_policy = if let Some(runtime_policy) = &self.execution_policy {
            let mut narrowed = runtime_policy.clone();
            if let Some(p) = mode_profile {
                narrowed.profile = narrowed.profile.narrow(p);
            }
            narrowed.budget = narrowed.budget.with_anchored_deadline(runtime_now_ms());
            narrowed
        } else {
            let mut policy = pony_protocol::execution_policy::ExecutionPolicy::interactive_default();
            if let Some(p) = mode_profile {
                policy.profile = p;
            }
            policy
        };
        let host_control_available = effective_policy.is_interactive();
        let acp_permission: Option<Arc<dyn crate::acp::client::PermissionHandler>> =
            if host_control_available {
                self.governed_dispatcher().map(|dispatcher| {
                    let handler: Arc<dyn crate::acp::client::PermissionHandler> = Arc::new(
                        crate::acp::session::DispatcherPermissionHandler::without_pinned_authorization(
                            dispatcher,
                        ),
                    );
                    handler
                })
            } else {
                let handler: Arc<dyn crate::acp::client::PermissionHandler> =
                    Arc::new(pony_protocol::acp_protocol::FailClosedPermissionHandler);
                Some(handler)
            };
        let dispatch_context = DispatchContext {
            session_id: input.session_id.clone(),
            run_id: facts.run_id.clone(),
            turn_id: facts.turn_id.clone(),
            workspace_root: resolved_workspace_root,
            host_control_available,
            tool_authorization_mode: input.tool_authorization_mode.clone(),
            turn_cancellation: self.turn_cancellation.clone(),
            steer_signal: None,
            acp_permission,
            turn_kind,
            allowed_write_scopes: self.allowed_write_scopes.clone(),
            sanitize_env: self.sanitize_env,
            harness_mode: crate::agent::minimal_mode::resolve_turn_harness_mode(input.session_id.as_deref(), input.harness_mode),
            vision_input_support: pony_protocol::harness_mode::VisionInputSupport::from(self.resolve_provider(input).supports_image_input()),
            execution_policy: Some(effective_policy),
        };
        #[cfg(test)]
        record_observed_dispatch_turn_kind(
            dispatch_context.session_id.clone(),
            dispatch_context.turn_kind,
        );
        Some(dispatch_context)
    }

    pub(crate) fn resolve_session_workspace_root(
        &self,
        session_id: Option<&str>,
    ) -> Option<PathBuf> {
        let Some(sid) = session_id else {
            return self.workspace_root.as_ref().map(PathBuf::from);
        };
        let sessions = self.sessions.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        let owner = sessions.read_workspace_owner(sid);
        sessions
            .resolve_workspace_root(owner.as_deref())
            .ok()
            .map(PathBuf::from)
            .or_else(|| self.workspace_root.as_ref().map(PathBuf::from))
    }

    #[expect(clippy::too_many_arguments, reason = "explicit parameter list preserves stable internal/public call-site contract")]
    pub fn annotate_turn_trace_terminal_event(
        &self,
        session_id: Option<&str>,
        turn_id: &str,
        event_id: Option<String>,
        event_type: Option<String>,
        event_version: Option<String>,
        sequence: Option<u64>,
        emitted_at_ms: Option<u64>,
    ) -> bool {
        let outcome = self
            .sessions
            .write()
            .unwrap_or_else(|e| {
                tracing::warn!(target: "control_plane", error = %e, "[pony-agent] sessions rwlock poisoned");
                e.into_inner()
            })
            .annotate_turn_trace_terminal_event_in_memory(
                session_id,
                turn_id,
                event_id,
                event_type,
                event_version,
                sequence,
                emitted_at_ms,
            );
        match outcome {
            Some((session_key, mutation)) => {
                self.enqueue_trace_persistence(session_key, mutation);
                true
            }
            None => false,
        }
    }

    pub fn append_turn_trace_hook_records(
        &self,
        session_id: Option<&str>,
        turn_id: &str,
        hook_trace_records: Vec<HookTraceRecord>,
    ) -> bool {
        let outcome = self
            .sessions
            .write()
            .unwrap_or_else(|e| {
                tracing::warn!(target: "control_plane", error = %e, "[pony-agent] sessions rwlock poisoned");
                e.into_inner()
            })
            .append_turn_trace_hook_records_in_memory(session_id, turn_id, hook_trace_records);
        match outcome {
            Some((session_key, mutation)) => {
                self.enqueue_trace_persistence(session_key, mutation);
                true
            }
            None => false,
        }
    }

    /// 将 trace 变更交给后台持久化队列；队列不可用时回退同步落库（尽力而为）。
    fn enqueue_trace_persistence(&self, session_id: String, mutation: SessionTraceMutation) {
        let Some(handle) = &self.trace_persistence else {
            self.sync_persist_trace(session_id, mutation);
            return;
        };
        let command = TracePersistenceCommand {
            session_id,
            mutation,
        };
        if let Err(command) = handle.try_enqueue(command) {
            self.sync_persist_trace(command.session_id, command.mutation);
        }
    }

    #[expect(clippy::needless_pass_by_value, reason = "保持既有参数值传递签名以维持跨模块与调用点兼容")]
    fn sync_persist_trace(&self, session_id: String, mutation: SessionTraceMutation) {
        self.sessions
            .write()
            .unwrap_or_else(|e| {
                tracing::warn!(target: "control_plane", error = %e, "[pony-agent] sessions rwlock poisoned");
                e.into_inner()
            })
            .persist_trace_mutation_from_worker(&session_id, mutation);
    }

    pub fn name(&self) -> &'static str {
        "rust-core"
    }

    pub fn graph_engine(&self) -> &str {
        self.graph.name()
    }

    pub fn graph_contract_version(&self) -> &str {
        self.graph.contract_version()
    }

    /// turn 入口的共用登记：本轮会话轮次序号（ADR 0055 P0-3 的 `agent.turn` span 序号），
    /// 以及 B214 的 `(session_id, turn_id)` 上下文——后者供库层深处的 provider 重试循环把
    /// `llm/retry` 写回**既有** turn 事件缓冲（不新增第二套持久化通道）。
    ///
    /// 前提与 `agent::retry::install_retry_observer` 完全相同：一次 turn（含其 provider 重试）
    /// 在同一线程同步执行。返回的守卫必须活到本轮结束（绑定到本轮作用域），
    /// 嵌套 turn（子代理/兜底）由守卫 Drop 恢复上一层上下文。
    pub(crate) fn enter_turn(
        &self,
        session_id: Option<&str>,
        turn_id: &str,
    ) -> (u64, crate::agent::retry::RetryEventContextGuard) {
        if let Some(sid) = session_id.map(str::trim).filter(|s| !s.is_empty()) {
            let needs = self
                .sessions
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .needs_hydration(sid);
            if needs {
                let mut store = self
                    .sessions
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let _ = store.hydrate_session(sid);
            }
        }
        let sequence = self.session_turn_sequence(session_id);
        let context = crate::agent::retry::install_retry_event_context_with_emitter(
            session_id,
            turn_id,
            Some(Arc::new(crate::agent::turn_flow::dispatch_event_persist)),
        );
        (sequence, context)
    }
}

#[cfg(test)]
// 供养注记：此导入供本模块历史绑定与 tests.rs（经 use super::* 链）解析 AtomicUsize/AtomicOrdering；
// limits.rs 三个 *_override_registry 亦经 glob 链借用。清理前须先解除双消费方（reviewer-b P2-2）。
use std::sync::atomic::Ordering as AtomicOrdering;
#[cfg(test)]
pub(crate) mod tests;

#[cfg(test)]
thread_local! {
    #[expect(clippy::type_complexity, reason = "explicit nested type preserves test/internal callback or tuple clarity")]
    static OBSERVED_DISPATCH_TURN_KINDS: std::cell::RefCell<
        Option<Vec<(Option<String>, crate::agent::dispatcher::TurnKind)>>,
    > = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn record_observed_dispatch_turn_kind(
    session_id: Option<String>,
    turn_kind: crate::agent::dispatcher::TurnKind,
) {
    OBSERVED_DISPATCH_TURN_KINDS.with(|slot| {
        if let Some(records) = slot.borrow_mut().as_mut() {
            records.push((session_id, turn_kind));
        }
    });
}

#[cfg(test)]
pub(crate) struct ObservedDispatchTurnKindsGuard;

#[cfg(test)]
impl ObservedDispatchTurnKindsGuard {
    pub(crate) fn install() -> Self {
        OBSERVED_DISPATCH_TURN_KINDS.with(|slot| {
            *slot.borrow_mut() = Some(Vec::new());
        });
        Self
    }

    pub(crate) fn snapshot(&self) -> Vec<(Option<String>, crate::agent::dispatcher::TurnKind)> {
        OBSERVED_DISPATCH_TURN_KINDS.with(|slot| slot.borrow().clone().unwrap_or_default())
    }
}

#[cfg(test)]
impl Drop for ObservedDispatchTurnKindsGuard {
    fn drop(&mut self) {
        OBSERVED_DISPATCH_TURN_KINDS.with(|slot| {
            *slot.borrow_mut() = None;
        });
    }
}

#[cfg(test)]
mod effective_hop_budget_tests {
    use super::*;
    use pony_protocol::execution_policy::{ExecutionBudget, ExecutionPolicy};

    #[test]
    fn effective_max_tool_hops_is_monotonically_narrowed_including_zero() {
        let env_cap = max_tool_hops_per_turn();

        let default_rt = AgentRuntimeBuilder::new().build();
        assert_eq!(default_rt.effective_max_tool_hops(), env_cap);

        let zero_policy = ExecutionPolicy {
            budget: ExecutionBudget {
                max_tool_hops: Some(0),
                ..ExecutionBudget::default()
            },
            ..ExecutionPolicy::default()
        };
        let zero_rt = AgentRuntimeBuilder::new()
            .execution_policy(zero_policy)
            .build();
        assert_eq!(zero_rt.effective_max_tool_hops(), 0);

        let smaller_policy = ExecutionPolicy {
            budget: ExecutionBudget {
                max_tool_hops: Some(8),
                ..ExecutionBudget::default()
            },
            ..ExecutionPolicy::default()
        };
        let smaller_rt = AgentRuntimeBuilder::new()
            .execution_policy(smaller_policy)
            .build();
        assert_eq!(smaller_rt.effective_max_tool_hops(), env_cap.min(8));

        let huge_policy = ExecutionPolicy {
            budget: ExecutionBudget {
                max_tool_hops: Some(usize::MAX),
                ..ExecutionBudget::default()
            },
            ..ExecutionPolicy::default()
        };
        let huge_rt = AgentRuntimeBuilder::new()
            .execution_policy(huge_policy)
            .build();
        assert_eq!(huge_rt.effective_max_tool_hops(), env_cap);
    }
}
